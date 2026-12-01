use std::pin::Pin;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use bytes::Buf;
use bytes::Bytes;
use dashmap::{DashMap, Entry};
use futures::FutureExt;
use futures::future::Shared;
use h3::client::Connection;
use h3::client::RequestStream;
use http::Response;
use http::Uri;
use http::Version;
use http_body_util::BodyExt;
use iroh::{Endpoint, EndpointId};
use iroh_h3::BidiStream;
use iroh_h3::{Connection as IrohH3Connection, OpenStreams};
use n0_future::task; // unifies wasm/tokio task spawning.
use tokio::sync::broadcast;
use tracing::instrument;
use tracing::trace;
use tracing::warn;

use crate::body::Body;
use crate::cancel::PendingRequest;
use crate::error::Error;
use crate::error::RequestValidationError;
use crate::middleware::Service;
use crate::response::IrohH3ResponseBody;

type Sender = h3::client::SendRequest<OpenStreams, Bytes>;
type SenderFuture =
    Pin<Box<dyn futures::Future<Output = Result<(Sender, RequestConnection), Arc<Error>>> + Send>>;
type CachedSender = Shared<SenderFuture>;

/// Current state of one transport cache entry. This is not peer/business availability.
#[derive(Debug, Clone)]
pub enum ConnectionState {
    /// QUIC/H3 setup is being driven independently of request waiters.
    Connecting,
    /// The shared H3 sender is ready.
    Ready,
    /// Setup terminated, including its own deadline (not an outer RPC timeout).
    Failed(Arc<Error>),
    /// The H3 driver terminated. Normal closure does not imply peer unavailability.
    Closed(Arc<h3::error::ConnectionError>),
}

/// Local identity of the connection selected for one HTTP request attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestConnection {
    /// Remote endpoint.
    pub peer_id: EndpointId,
    /// Process-unique transport cache entry.
    pub entry_id: u64,
    /// Iroh stable identity of the selected connection.
    pub connection_id: usize,
}

#[derive(Clone)]
pub(crate) struct ConnectionObserver(pub(crate) Arc<dyn Fn(RequestConnection) + Send + Sync>);

/// Snapshot of the latest entry for a peer, retained after termination until replacement.
#[derive(Debug, Clone)]
pub struct ConnectionSnapshot {
    /// Remote endpoint.
    pub peer_id: EndpointId,
    /// Process-unique cache entry identity; never persisted or sent on the wire.
    pub entry_id: u64,
    /// Iroh stable connection identity, available after QUIC setup.
    pub connection_id: Option<usize>,
    /// Latest state committed by this entry's owner.
    pub state: ConnectionState,
}

struct CacheEntry {
    snapshot: ConnectionSnapshot,
    sender: Option<CachedSender>,
}

type Cache = DashMap<EndpointId, CacheEntry>;
static NEXT_ENTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Shared transport owner for one Endpoint/ALPN and its per-peer sender cache.
#[derive(Clone)]
pub struct ConnectionManager {
    endpoint: Endpoint,
    alpn: Vec<u8>,
    sender_cache: Arc<Cache>,
    changes: broadcast::Sender<ConnectionSnapshot>,
    setup_timeout: Duration,
    disconnect_tx: Option<broadcast::Sender<EndpointId>>,
}

impl std::fmt::Debug for ConnectionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohH3Transport")
            .field("alpn", &self.alpn)
            .field("entries", &self.sender_cache.len())
            .finish()
    }
}

impl ConnectionManager {
    /// Create a transport with a three-second setup budget.
    pub fn new(endpoint: Endpoint, alpn: Vec<u8>) -> Self {
        Self::with_setup_timeout(endpoint, alpn, Duration::from_secs(3))
    }

    /// Create a transport with an explicit finite QUIC + H3 setup budget.
    pub fn with_setup_timeout(endpoint: Endpoint, alpn: Vec<u8>, setup_timeout: Duration) -> Self {
        Self {
            endpoint,
            alpn,
            sender_cache: Default::default(),
            changes: broadcast::channel(256).0,
            setup_timeout,
            disconnect_tx: None,
        }
    }

    /// Subscribe before reading snapshots. On lag, reread snapshots; events are hints.
    pub fn subscribe(&self) -> broadcast::Receiver<ConnectionSnapshot> {
        self.changes.subscribe()
    }

    /// Read the latest entry, including its terminal reason.
    pub fn snapshot(&self, peer: EndpointId) -> Option<ConnectionSnapshot> {
        self.sender_cache
            .get(&peer)
            .map(|entry| entry.snapshot.clone())
    }

    /// Read all latest peer entries. There is no cross-peer atomicity guarantee.
    pub fn snapshots(&self) -> Vec<ConnectionSnapshot> {
        self.sender_cache
            .iter()
            .map(|entry| entry.snapshot.clone())
            .collect()
    }

    /// Legacy peer-only notification. Prefer identity-bearing snapshots.
    pub fn with_disconnect_notify(mut self, tx: broadcast::Sender<EndpointId>) -> Self {
        self.disconnect_tx = Some(tx);
        self
    }

    #[instrument(skip(self, peer_id, observer))]
    pub(crate) async fn get_sender(
        &self,
        peer_id: EndpointId,
        observer: Option<&ConnectionObserver>,
    ) -> Result<Sender, Error> {
        let mut may_recover_cached_failure = true;
        loop {
            if self.endpoint.is_closed() {
                return Err(crate::error::TransportError::EndpointClosed.into());
            }
            let (shared, created) = match self.sender_cache.entry(peer_id) {
                Entry::Occupied(mut entry) => {
                    if let Some(sender) = &entry.get().sender {
                        (sender.clone(), false)
                    } else {
                        let replacement = self.create_connection(peer_id);
                        let shared = replacement.sender.as_ref().unwrap().clone();
                        entry.insert(replacement);
                        (shared, true)
                    }
                }
                Entry::Vacant(entry) => {
                    let created = self.create_connection(peer_id);
                    let shared = created.sender.as_ref().unwrap().clone();
                    entry.insert(created);
                    (shared, true)
                }
            };
            match shared.await {
                Ok((sender, connection)) => {
                    if let Some(observer) = observer {
                        (observer.0)(connection);
                    }
                    return Ok(sender);
                }
                Err(error) if created || !may_recover_cached_failure => return Err(error.into()),
                // Repair a failed setup joined by this waiter at most once,
                // before HTTP has been sent. This never replays the request.
                Err(_) => may_recover_cached_failure = false,
            }
        }
    }

    fn create_connection(&self, peer_id: EndpointId) -> CacheEntry {
        let snapshot = ConnectionSnapshot {
            peer_id,
            entry_id: NEXT_ENTRY_ID.fetch_add(1, Ordering::Relaxed),
            connection_id: None,
            state: ConnectionState::Connecting,
        };
        let entry_id = snapshot.entry_id;
        let _ = self.changes.send(snapshot.clone());
        let endpoint = self.endpoint.clone();
        let alpn = self.alpn.clone();
        let cache = Arc::downgrade(&self.sender_cache);
        let changes = self.changes.clone();
        let disconnect_tx = self.disconnect_tx.clone();
        let budget = self.setup_timeout;
        let (tx, rx) = tokio::sync::oneshot::channel();
        // The task owns setup, but only weakly references the cache. Cancelling a
        // waiter cannot cancel setup, and dropping the transport creates no cycle.
        task::spawn(async move {
            let setup = async {
                let connection = endpoint
                    .connect(peer_id, &alpn)
                    .await
                    .map_err(|e| Error::Transport(e.into()))?;
                let connection_id = connection.stable_id();
                Self::commit(
                    &cache,
                    &changes,
                    peer_id,
                    entry_id,
                    Some(connection_id),
                    ConnectionState::Connecting,
                );
                let (conn, sender) = h3::client::new(IrohH3Connection::new(connection))
                    .await
                    .map_err(|e| Error::Transport(e.into()))?;
                Ok::<_, Error>((conn, sender, connection_id))
            };
            let result = match n0_future::time::timeout(budget, setup).await {
                Ok(result) => result,
                Err(_) => Err(crate::error::TransportError::SetupTimeout.into()),
            };
            match result {
                Ok((conn, sender, connection_id)) => {
                    Self::commit(
                        &cache,
                        &changes,
                        peer_id,
                        entry_id,
                        Some(connection_id),
                        ConnectionState::Ready,
                    );
                    task::spawn(Self::run_connection(
                        conn,
                        peer_id,
                        entry_id,
                        cache,
                        changes,
                        disconnect_tx,
                        endpoint,
                    ));
                    let _ = tx.send(Ok((
                        sender,
                        RequestConnection {
                            peer_id,
                            entry_id,
                            connection_id,
                        },
                    )));
                }
                Err(error) => {
                    let error = Arc::new(error);
                    Self::commit(
                        &cache,
                        &changes,
                        peer_id,
                        entry_id,
                        None,
                        ConnectionState::Failed(error.clone()),
                    );
                    let _ = tx.send(Err(error));
                }
            }
        });
        let future: SenderFuture =
            Box::pin(async move { rx.await.unwrap_or_else(|_| Err(Arc::new(Error::Cancelled))) });
        CacheEntry {
            snapshot,
            sender: Some(future.shared()),
        }
    }

    // Commit and publish under the same per-peer guard; a stale driver cannot
    // delete or publish over a successor. Terminal entries retain only evidence.
    fn commit(
        cache: &Weak<Cache>,
        changes: &broadcast::Sender<ConnectionSnapshot>,
        peer: EndpointId,
        entry_id: u64,
        connection_id: Option<usize>,
        state: ConnectionState,
    ) {
        if let Some(cache) = cache.upgrade() {
            if let Some(mut entry) = cache.get_mut(&peer) {
                if entry.snapshot.entry_id != entry_id {
                    return;
                }
                if connection_id.is_some() {
                    entry.snapshot.connection_id = connection_id;
                }
                if matches!(
                    state,
                    ConnectionState::Failed(_) | ConnectionState::Closed(_)
                ) {
                    entry.sender = None;
                }
                entry.snapshot.state = state;
                let _ = changes.send(entry.snapshot.clone());
            }
        }
    }

    #[instrument(skip_all)]
    async fn run_connection(
        mut conn: Connection<iroh_h3::Connection, Bytes>,
        peer_id: EndpointId,
        entry_id: u64,
        cache: Weak<Cache>,
        changes: broadcast::Sender<ConnectionSnapshot>,
        disconnect_tx: Option<broadcast::Sender<EndpointId>>,
        endpoint: Endpoint,
    ) {
        let error = conn.wait_idle().await;
        trace!(
            "Connection with {} closed. Cause: {error}",
            peer_id.fmt_short()
        );
        Self::commit(
            &cache,
            &changes,
            peer_id,
            entry_id,
            None,
            ConnectionState::Closed(Arc::new(error)),
        );
        if let Some(tx) = disconnect_tx {
            let _ = tx.send(peer_id);
        }
        drop(endpoint);
    }

    /// Sends an HTTP body over the given request stream.
    ///
    /// Consumes all frames emitted by the provided [`Body`] and transmits them
    /// as HTTP/3 DATA or TRAILERS frames.
    #[instrument(skip(stream, body))]
    async fn send_body(
        stream: &mut RequestStream<BidiStream<Bytes>, Bytes>,
        body: Body,
    ) -> Result<(), Error> {
        let mut body_stream = body.into_stream();
        loop {
            match body_stream.frame().await.transpose()? {
                Some(frame) if frame.is_data() => {
                    let mut data = frame
                        .into_data()
                        .expect("Non-data frame in a branch guarded by is_data");
                    let buf = data.copy_to_bytes(data.remaining());
                    stream
                        .send_data(buf)
                        .await
                        .map_err(|err| Error::Transport(err.into()))?;
                }
                Some(frame) if frame.is_trailers() => {
                    let trailers = frame
                        .into_trailers()
                        .expect("Non-trailers frame in a branch guarded by is_trailers");
                    stream
                        .send_trailers(trailers)
                        .await
                        .map_err(|err| Error::Transport(err.into()))?;
                }
                Some(_) => warn!("Unexpected frame type"),
                None => break,
            }
        }
        Ok(())
    }

    pub(crate) fn start_cancellable_request(
        &self,
        request: http::Request<Body>,
    ) -> Result<PendingRequest, Error> {
        let peer_id = peer_id(request.uri())?;
        let (mut parts, body) = request.into_parts();
        let body = body.into_fixed_bytes_for_cancellable_request()?;
        parts.version = Version::HTTP_3;
        let request = http::Request::from_parts(parts, ());
        Ok(PendingRequest::new(self.clone(), peer_id, request, body))
    }
}

impl Service for ConnectionManager {
    #[instrument(skip(self, request))]
    async fn handle(&self, mut request: http::Request<Body>) -> Result<Response<Body>, Error> {
        let peer_id = peer_id(request.uri())?;
        let mut sender = self.get_sender(peer_id, request.extensions().get()).await?;

        *request.version_mut() = Version::HTTP_3;

        let (parts, body) = request.into_parts();
        let req = http::Request::from_parts(parts, ());

        let mut stream = sender
            .send_request(req)
            .await
            .map_err(|err| Error::Transport(err.into()))?;
        Self::send_body(&mut stream, body).await?;
        stream
            .finish()
            .await
            .map_err(|err| Error::Transport(err.into()))?;

        let response = stream
            .recv_response()
            .await
            .map_err(|err| Error::Transport(err.into()))?;
        let inner = response.into_parts().0;

        let response_body = IrohH3ResponseBody::new(stream, sender);
        let boxed_response_body = response_body.boxed();

        Ok(Response::from_parts(inner, boxed_response_body.into()))
    }
}

/// Extracts the [`EndpointId`] from the authority component of a URI.
///
/// # Errors
///
/// Returns:
/// - [`Error::MissingAuthority`] if the URI lacks an authority.
/// - [`Error::BadPeerId`] if the authority is not a valid [`EndpointId`].
#[instrument]
pub(crate) fn peer_id(uri: &Uri) -> Result<EndpointId, Error> {
    let authority = uri
        .authority()
        .ok_or_else(|| RequestValidationError::MissingAuthority)?
        .as_str();
    authority
        .parse()
        .map_err(|err| RequestValidationError::BadPeerId(err).into())
}

#[cfg(all(test, not(target_family = "wasm")))]
mod lifecycle_tests {
    use super::*;
    use iroh::endpoint::presets::Minimal;

    #[tokio::test]
    async fn stale_failure_and_driver_close_cannot_replace_successor_observation() {
        let lookup = iroh::address_lookup::memory::MemoryLookup::new();
        let server = Endpoint::builder(Minimal)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .bind()
            .await
            .unwrap();
        lookup.add_endpoint_info(server.addr());
        let router = iroh::protocol::Router::builder(server.clone())
            .accept(
                b"h3".to_vec(),
                iroh_h3_axum::IrohAxum::new(axum::Router::new()),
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
        let manager = ConnectionManager::new(endpoint.clone(), b"h3".to_vec());
        let peer = server.id();
        let sender = manager.get_sender(peer, None).await.unwrap();
        let old = manager.snapshot(peer).unwrap().entry_id;
        let mut closing = manager.subscribe();
        endpoint.close().await;
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = closing.recv().await.unwrap();
                if let ConnectionState::Closed(error) = event.state {
                    break error;
                }
            }
        })
        .await
        .unwrap();
        drop(sender);
        let mut changes = manager.subscribe();
        let successor = NEXT_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
        manager.sender_cache.insert(
            peer,
            CacheEntry {
                snapshot: ConnectionSnapshot {
                    peer_id: peer,
                    entry_id: successor,
                    connection_id: Some(42),
                    state: ConnectionState::Ready,
                },
                sender: None,
            },
        );
        let cache = Arc::downgrade(&manager.sender_cache);
        ConnectionManager::commit(
            &cache,
            &manager.changes,
            peer,
            old,
            None,
            ConnectionState::Failed(Arc::new(crate::error::TransportError::SetupTimeout.into())),
        );
        ConnectionManager::commit(
            &cache,
            &manager.changes,
            peer,
            old,
            None,
            ConnectionState::Closed(closed),
        );
        let snapshot = manager.snapshot(peer).unwrap();
        assert_eq!(snapshot.entry_id, successor);
        assert_eq!(snapshot.connection_id, Some(42));
        assert!(matches!(snapshot.state, ConnectionState::Ready));
        assert!(
            changes.try_recv().is_err(),
            "stale terminal event was published"
        );
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn joined_failed_setup_recovers_post_without_replaying_or_losing_body() {
        let lookup = iroh::address_lookup::memory::MemoryLookup::new();
        let server = Endpoint::builder(Minimal)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .bind()
            .await
            .unwrap();
        lookup.add_endpoint_info(server.addr());
        let router = iroh::protocol::Router::builder(server.clone())
            .accept(
                b"h3".to_vec(),
                iroh_h3_axum::IrohAxum::new(axum::Router::new().route(
                    "/echo",
                    axum::routing::post(|body: Bytes| async move { body }),
                )),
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
        let manager = ConnectionManager::new(endpoint.clone(), b"h3".to_vec());
        let peer = server.id();
        let id = NEXT_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
        let (release, pending) = tokio::sync::oneshot::channel();
        let future: SenderFuture = Box::pin(async move { pending.await.unwrap() });
        manager.sender_cache.insert(
            peer,
            CacheEntry {
                snapshot: ConnectionSnapshot {
                    peer_id: peer,
                    entry_id: id,
                    connection_id: None,
                    state: ConnectionState::Connecting,
                },
                sender: Some(future.shared()),
            },
        );
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("iroh+h3://{peer}/echo"))
            .body(Body::bytes(Bytes::from_static(b"complete-original-body")))
            .unwrap();
        let response = manager.handle(request);
        futures::pin_mut!(response);
        assert!(futures::poll!(response.as_mut()).is_pending());
        let error = Arc::new(Error::Transport(crate::error::TransportError::SetupTimeout));
        ConnectionManager::commit(
            &Arc::downgrade(&manager.sender_cache),
            &manager.changes,
            peer,
            id,
            None,
            ConnectionState::Failed(error.clone()),
        );
        assert!(release.send(Err(error)).is_ok());
        let response = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.into_body().into_bytes().await.unwrap(),
            b"complete-original-body"[..]
        );
        assert_ne!(manager.snapshot(peer).unwrap().entry_id, id);
        endpoint.close().await;
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_setup_does_not_retain_cache_owner() {
        let endpoint = Endpoint::builder(Minimal)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let manager = ConnectionManager::new(endpoint.clone(), b"h3".to_vec());
        let cache = Arc::downgrade(&manager.sender_cache);
        {
            let setup = manager.get_sender(endpoint.id(), None);
            futures::pin_mut!(setup);
            assert!(futures::poll!(setup).is_pending());
        }
        drop(manager);
        assert!(cache.upgrade().is_none());
        endpoint.close().await;
    }
}
