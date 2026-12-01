#![cfg(not(target_family = "wasm"))]

use axum::{Router, routing::get};
use bytes::Bytes;
use iroh::{
    Endpoint,
    address_lookup::memory::MemoryLookup,
    endpoint::presets::Minimal,
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_h3_axum::IrohAxum;
use iroh_h3_client::{
    Body, ConnectionSnapshot, ConnectionState, IrohH3Client, IrohH3Transport,
    error::{Error, MiddlewareError, TransportError},
    middleware::{
        Middleware, Service,
        retry_failures::{DisableRetry, ReplayableRead, RetryFailures},
        smart_timeout::SmartTimeout,
    },
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc};

const ALPN: &[u8] = b"iroh+h3";

#[derive(Debug)]
struct ObservedServer {
    inner: IrohAxum,
    accepted: mpsc::UnboundedSender<iroh::endpoint::Connection>,
}
impl ProtocolHandler for ObservedServer {
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        let _ = self.accepted.send(connection.clone());
        self.inner.accept(connection).await
    }
}

async fn wait_state(
    rx: &mut broadcast::Receiver<ConnectionSnapshot>,
    predicate: impl Fn(&ConnectionState) -> bool,
) -> ConnectionSnapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = rx.recv().await.unwrap();
            if predicate(&snapshot.state) {
                return snapshot;
            }
        }
    })
    .await
    .expect("transport state did not settle")
}

#[tokio::test]
async fn wrappers_share_connection_close_reconnect_and_endpoint_fences_old_handles() {
    let lookup = MemoryLookup::new();
    let server = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    lookup.add_endpoint_info(server.addr());
    let endpoint = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .address_lookup(lookup)
        .bind()
        .await
        .unwrap();
    let (accepted, mut connections) = mpsc::unbounded_channel();
    let router = iroh::protocol::Router::builder(server.clone())
        .accept(
            ALPN,
            ObservedServer {
                inner: IrohAxum::new(
                    Router::new()
                        .route("/", get(|| async { "ok" }).post(|_: Bytes| async { "ok" })),
                ),
                accepted,
            },
        )
        .spawn();
    let transport = IrohH3Transport::new(endpoint.clone(), ALPN.into());
    let mut changes = transport.subscribe();
    assert!(transport.snapshot(server.id()).is_none());
    let first = IrohH3Client::from_transport(transport.clone());
    let second = IrohH3Client::from_transport_with_middleware(
        transport.clone(),
        (
            RetryFailures::new(1, 0),
            FailFirstResponse(AtomicBool::new(true)),
        ),
    );
    let uri = format!("iroh+h3://{}/", server.id());
    let (bound_tx, mut bound_rx) = mpsc::unbounded_channel();
    let first_observer = bound_tx.clone();
    let a = second
        .get(&uri)
        .extension(ReplayableRead)
        .on_connection(move |id| {
            first_observer.send(id).unwrap();
        });
    let second_observer = bound_tx.clone();
    let b = first
        .get(&uri)
        .on_connection(move |id| {
            second_observer.send(id).unwrap();
        })
        .send_cancellable()
        .unwrap();
    let (a, b) = tokio::join!(a.send(), b);
    assert_eq!(a.unwrap().text().await.unwrap(), "ok");
    assert_eq!(b.unwrap().text().await.unwrap(), "ok");
    let ready = wait_state(&mut changes, |s| matches!(s, ConnectionState::Ready)).await;
    assert!(ready.connection_id.is_some());
    assert_eq!(
        transport.snapshot(server.id()).unwrap().entry_id,
        ready.entry_id
    );
    let original = bound_rx.try_recv().unwrap();
    assert_eq!(original, bound_rx.try_recv().unwrap());
    assert_eq!(
        original,
        bound_rx.try_recv().unwrap(),
        "retry must observe its selected sender"
    );
    assert_eq!(original.peer_id, server.id());
    assert_eq!(original.entry_id, ready.entry_id);
    assert_eq!(Some(original.connection_id), ready.connection_id);
    // A streaming sender can use the binding while the body is still pending.
    let (selected_tx, mut selected_rx) = mpsc::unbounded_channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let frames = futures::stream::once(async move {
        released.await.unwrap();
        Ok::<_, Error>(http_body::Frame::data(Bytes::from_static(b"audio")))
    });
    use http_body_util::{BodyExt, StreamBody};
    let post = first
        .post(&uri)
        .on_connection(move |binding| {
            selected_tx.send(binding).unwrap();
        })
        .body(Body::from(StreamBody::new(frames).boxed()))
        .unwrap()
        .send();
    let observe = async {
        let selected = tokio::time::timeout(Duration::from_secs(5), selected_rx.recv())
            .await
            .unwrap();
        assert_eq!(selected, Some(original));
        release.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(post, observe);
    assert_eq!(response.unwrap().text().await.unwrap(), "ok");
    let connection = connections.recv().await.unwrap();
    assert!(
        connections.try_recv().is_err(),
        "wrappers opened independent connections"
    );
    connection.close(0u32.into(), b"rotate");
    let closed = wait_state(&mut changes, |s| matches!(s, ConnectionState::Closed(_))).await;
    assert_eq!(closed.entry_id, ready.entry_id);
    assert_eq!(closed.connection_id, ready.connection_id);
    assert!(matches!(
        transport.snapshot(server.id()).unwrap().state,
        ConnectionState::Closed(_)
    ));
    assert_eq!(
        second
            .get(&uri)
            .on_connection(move |id| {
                bound_tx.send(id).unwrap();
            })
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    let successor = wait_state(&mut changes, |s| matches!(s, ConnectionState::Ready)).await;
    assert_ne!(successor.entry_id, ready.entry_id);
    assert_ne!(successor.connection_id, ready.connection_id);
    let next = bound_rx.try_recv().unwrap();
    assert_eq!(next.entry_id, successor.entry_id);
    assert_eq!(Some(next.connection_id), successor.connection_id);
    endpoint.close().await;
    assert!(matches!(
        first.get(&uri).send().await,
        Err(Error::Transport(TransportError::EndpointClosed))
    ));
    assert!(matches!(
        second.get(&uri).send().await,
        Err(Error::Transport(TransportError::EndpointClosed))
    ));
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn abandoned_setup_settles_and_outer_timeout_is_not_setup_failure() {
    let lookup = MemoryLookup::new();
    // No accept loop: setup cannot complete, but other peers must remain usable.
    let silent = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let healthy = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    lookup.add_endpoint_info(silent.addr());
    lookup.add_endpoint_info(healthy.addr());
    let router = iroh::protocol::Router::builder(healthy.clone())
        .accept(
            ALPN,
            IrohAxum::new(Router::new().route("/", get(|| async { "healthy" }))),
        )
        .spawn();
    let endpoint = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .address_lookup(lookup)
        .bind()
        .await
        .unwrap();
    let transport = IrohH3Transport::with_setup_timeout(
        endpoint.clone(),
        ALPN.into(),
        Duration::from_millis(500),
    );
    let mut changes = transport.subscribe();
    let client = IrohH3Client::from_transport_with_middleware(
        transport.clone(),
        SmartTimeout::new(Duration::from_millis(20)),
    );
    let result = client
        .get(format!("iroh+h3://{}/", silent.id()))
        .send()
        .await;
    assert!(matches!(
        result,
        Err(Error::Middleware(MiddlewareError::Timeout))
    ));
    assert!(matches!(
        transport.snapshot(silent.id()).unwrap().state,
        ConnectionState::Connecting
    ));
    let direct = IrohH3Client::from_transport(transport.clone());
    assert_eq!(
        direct
            .get(format!("iroh+h3://{}/", healthy.id()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "healthy"
    );
    let failed = wait_state(&mut changes, |s| matches!(s, ConnectionState::Failed(_))).await;
    assert_eq!(failed.peer_id, silent.id());
    assert!(matches!(failed.state, ConnectionState::Failed(ref error)
        if matches!(error.as_ref(), Error::Transport(TransportError::SetupTimeout))));
    // Notification may already have been consumed or lost; the terminal reason is still queryable.
    assert_eq!(
        transport.snapshot(silent.id()).unwrap().entry_id,
        failed.entry_id
    );
    assert!(matches!(
        transport.snapshot(silent.id()).unwrap().state,
        ConnectionState::Failed(_)
    ));
    endpoint.close().await;
    silent.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_one_setup_waiter_does_not_cancel_shared_setup() {
    let lookup = MemoryLookup::new();
    let server = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    lookup.add_endpoint_info(server.addr());
    let endpoint = Endpoint::builder(Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .address_lookup(lookup)
        .bind()
        .await
        .unwrap();
    let transport = IrohH3Transport::new(endpoint.clone(), ALPN.into());
    let mut changes = transport.subscribe();
    let client = IrohH3Client::from_transport(transport.clone());
    let uri = format!("iroh+h3://{}/", server.id());
    let mut first = Box::pin(client.get(&uri).send_cancellable().unwrap());
    let cancel = first.cancel_handle();
    assert!(futures::poll!(first.as_mut()).is_pending());
    let connecting = wait_state(&mut changes, |s| matches!(s, ConnectionState::Connecting)).await;
    let mut second = Box::pin(client.get(&uri).send());
    assert!(futures::poll!(second.as_mut()).is_pending());
    cancel.cancel();
    assert!(matches!(first.await, Err(Error::Cancelled)));
    let router = iroh::protocol::Router::builder(server)
        .accept(
            ALPN,
            IrohAxum::new(Router::new().route("/", get(|| async { "survivor" }))),
        )
        .spawn();
    assert_eq!(second.await.unwrap().text().await.unwrap(), "survivor");
    let ready = wait_state(&mut changes, |s| matches!(s, ConnectionState::Ready)).await;
    assert_eq!(connecting.entry_id, ready.entry_id);
    endpoint.close().await;
    router.shutdown().await.unwrap();
}

struct FailsOnce {
    bodies: Arc<Mutex<Vec<Bytes>>>,
}

/// Fail one selected sender after the real transport handles its request.
struct FailFirstResponse(AtomicBool);
impl Middleware for FailFirstResponse {
    async fn handle(
        &self,
        request: http::Request<Body>,
        next: &impl Service,
    ) -> Result<http::Response<Body>, Error> {
        let response = next.handle(request).await?;
        if self.0.swap(false, Ordering::Relaxed) {
            return Err(TransportError::SetupTimeout.into());
        }
        Ok(response)
    }
}
impl Service for FailsOnce {
    async fn handle(&self, request: http::Request<Body>) -> Result<http::Response<Body>, Error> {
        let bytes = request.into_body().into_bytes().await?;
        let mut bodies = self.bodies.lock().unwrap();
        bodies.push(bytes);
        if bodies.len() == 1 {
            Err(TransportError::SetupTimeout.into())
        } else {
            Ok(http::Response::new(Body::empty()))
        }
    }
}

#[tokio::test]
async fn explicit_read_replays_identical_body_but_mutation_and_disable_do_not() {
    for (read, disabled, expected) in [(true, false, 2), (false, false, 1), (true, true, 1)] {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let service = FailsOnce {
            bodies: bodies.clone(),
        };
        let mut request = http::Request::builder()
            .method("POST")
            .uri("/read-or-mutate")
            .body(Body::bytes(Bytes::from_static(b"original-body")))
            .unwrap();
        if read {
            request.extensions_mut().insert(ReplayableRead);
        }
        if disabled {
            request.extensions_mut().insert(DisableRetry);
        }
        let result = RetryFailures::new(2, 0).handle(request, &service).await;
        assert_eq!(result.is_ok(), expected == 2);
        assert_eq!(
            *bodies.lock().unwrap(),
            vec![Bytes::from_static(b"original-body"); expected]
        );
    }
}

#[tokio::test]
async fn streaming_read_body_is_sent_once_without_buffering_for_retry() {
    use http_body_util::{BodyExt, StreamBody};
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let service = FailsOnce {
        bodies: bodies.clone(),
    };
    let frames = futures::stream::iter([Ok::<_, Error>(http_body::Frame::data(
        Bytes::from_static(b"stream-body"),
    ))]);
    let body = Body::from(StreamBody::new(frames).boxed());
    let mut request = http::Request::new(body);
    request.extensions_mut().insert(ReplayableRead);
    let result = RetryFailures::new(2, 0).handle(request, &service).await;
    assert!(matches!(
        result,
        Err(Error::Transport(TransportError::SetupTimeout))
    ));
    assert_eq!(
        *bodies.lock().unwrap(),
        vec![Bytes::from_static(b"stream-body")]
    );
}
