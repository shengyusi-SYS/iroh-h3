# Iroh HTTP/3 Client

`iroh-h3-client` is a Rust library for building and sending HTTP/3 requests using the QUIC-based HTTP/3 protocol over Iroh. It provides a high-level, ergonomic API for constructing requests, managing state, and receiving responses asynchronously.

## Features

- **HTTP/3 Requests:** Build requests with custom headers, extensions, and bodies.
- **Connection Reuse:** Connections are automatically reused across multiple requests to the same server, improving performance.
- **Flexible Body Types:** Send plain text, binary data, or JSON-serialized payloads.
- **Streaming Responses:** Read response bodies incrementally without buffering the entire content.
- **Full Body Consumption:** Convenient methods to read response bodies as `Bytes` or `String`.
- **JSON Integration:** (Optional) Serialize request bodies and deserialize response bodies using `serde`.
- **Server-Sent Events (SSE):** Native support for consuming real-time event streams.
- **Middleware & Interceptors:** Inject custom logic to modify requests and responses in the lifecycle.
- **Redirect Handling:** Automatic support for following HTTP redirect jumps.
- **Cookie Jar:** Stateful cookie management for handling sessions across requests.
- **Cooperative request cancellation:** Concrete `IrohH3Client` requests can use `send_cancellable()` to obtain a `PendingRequest` and `RequestCancelHandle`. A+B support covers pending request setup, fixed-size request bodies, response headers, and response body streams. Streaming request body cancellation is outside this release scope and returns `Error::RequestBodyNotCancellable` from `send_cancellable()`.

## Optional Features

- **`json`**: Enables `RequestBuilder::json` and `Response::json` for working with JSON payloads.

## Error Handling

All operations return a crate-specific `Error` type that represents connection, stream, serialization, or protocol-level errors.

## License

This project is licensed under the **MIT License**.

## Shared transport and observation

Create one `IrohH3Transport` per Endpoint/ALPN in the network runtime, then build
short-lived wrappers with `IrohH3Client::from_transport(transport.clone())` or
`from_transport_with_middleware`. Each wrapper has its own middleware pipeline,
but shares the same per-peer H3 sender cache. `client.transport()` also returns
that shared handle. Existing `new` and `with_middleware` constructors continue to
create independent transports; cloning a client shares its existing transport.

`IrohH3Transport::with_setup_timeout(endpoint, alpn, duration)` configures the
transport-owned QUIC + H3 setup budget; `new` uses three seconds. Setup runs
independently of request waiters. Cancelling or timing out one request does not
cancel other waiters, and abandoned setup still reaches a terminal result.
`TransportError::SetupTimeout` is distinct from `MiddlewareError::Timeout`.
A waiter that joined a failed setup may acquire one replacement before sending
HTTP, preserving its original body without replaying an operation.

Call `transport.subscribe()` **before** reading `snapshot(peer)` or `snapshots()`.
Notifications are hints to reread current state, including after broadcast lag.
A snapshot includes the peer, a process-unique entry ID, Iroh's `stable_id` once
connected, and `Connecting`, `Ready`, `Failed(Arc<Error>)` or
`Closed(Arc<h3::error::ConnectionError>)`. The latest terminal reason remains
queryable until the next attempt replaces that peer's entry. No historical event
log is retained. IDs are runtime identities, not wire or database identifiers.
Old setup/driver completion cannot overwrite a replacement entry. `Ready` means
an outbound H3 sender exists; neither it nor `Closed` establishes permission,
resource availability, or whole-peer business availability. Legacy peer-only
`with_disconnect_notify` is retained for migration; new consumers should use
identity-bearing snapshots.

The runtime holds the transport; response bodies also retain their sender.
Dropping a wrapper does not close shared connections, and a response can outlive
its last client. Setup and drivers hold only weak references to the cache;
drivers retain the Endpoint for response lifetime. On network shutdown, finish
owned operations and then call `Endpoint::close().await`. Old wrappers and
transport handles cannot reconnect through that closed Endpoint. Dropping an
individual client never closes an externally shared Endpoint.

## Explicit read replay

`RetryFailures` now requires a `ReplayableRead` request extension. It retries only
typed connection/setup/stream failures within its configured attempt budget,
with the identical fixed request body on every attempt. An HTTP method alone is
not evidence that replay is safe: a POST read may opt in, while mutations should
remain unmarked. `DisableRetry` always wins, even if both markers are present.
Streaming bodies are sent once and never collected into memory for replay.
All HTTP responses, including 403/404/503, are returned unchanged. Cancellation,
request timeout, local Endpoint shutdown and validation failures are not retried.
Cache repair does not imply that an already-sent business operation was undone.
