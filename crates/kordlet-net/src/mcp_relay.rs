//! AGENT-KORDLET-01: a card session's own loopback relay to Kordlet's MCP endpoint.
//!
//! A card's agent session reaches Kordlet's tools through this relay, never with a credential of Kordlet's: the worker
//! registers a participant bound to the card's running step and keeps its token in its own memory; the relay listens on
//! a loopback port of its own and asks every request for a credential only this session's environment carries
//! (`Authorization: Bearer <relay credential>`, compared in constant time). A request that has it is forwarded to the
//! controller's `/api/v2/mcp` with the participant's token in place of the relay credential, its JSON-RPC body bounded
//! and only the headers MCP needs passed on (`Content-Type`, `Accept`, `Mcp-Session-Id`, `MCP-Protocol-Version`). The
//! answer comes back with its status, its type and its `Mcp-Session-Id`, nothing else.
//!
//! The relay serves `POST` and `DELETE` on `/mcp` alone (`GET`: 405, as the controller answers: there is no
//! server-initiated stream), at most [`MAX_IN_FLIGHT`] requests at once, and stops when its [`RelayHandle`] is
//! dropped, which the worker does when the session ends: what it still serves gets [`SHUTDOWN_GRACE`], then its thread
//! drops its runtime with every connection. A body must arrive within [`BODY_TIMEOUT`], and a connection whose read
//! waits [`READ_IDLE`] without a byte (one that sends nothing, or stalls in its headers) is closed. The participant itself dies with the step: the controller
//! accepts its token only while that step runs on that worker.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode};
use tokio::sync::{Semaphore, oneshot};

use crate::client::{Client, Request};
use crate::grant::LiveGrant;
use crate::listen::{Bound, Listener};

/// The largest request body the relay forwards (the controller's own limit is larger).
pub const MAX_REQUEST: usize = 256 * 1024;
/// The largest answer the relay passes back.
pub const MAX_ANSWER: usize = 2 * 1024 * 1024;
/// How long one forwarded request may take: a bounded wait for a message runs up to a minute.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
/// The most requests forwarded at once; more are answered 503.
pub const MAX_IN_FLIGHT: usize = 8;
/// The path the relay serves.
pub const PATH: &str = "/mcp";
/// How long a request's body may take to arrive.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a connection's read may wait: past it the connection is closed (a client that connects and sends nothing,
/// or stalls within its headers, or an idle kept-alive connection). Longer than any forwarded request.
pub const READ_IDLE: Duration = Duration::from_secs(120);
/// How long a stopped relay lets its open requests finish before it drops them with its runtime.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// What the relay forwards to: the controller's MCP endpoint, the client that reaches it and the participant's token.
#[derive(Clone)]
pub struct Upstream {
    pub client: Client,
    pub grant: LiveGrant,
    /// The controller's MCP endpoint (`https://controller/api/v2/mcp`).
    pub url: String,
    /// The participant's token, sent as the bearer of every forwarded request.
    pub token: String,
}

impl std::fmt::Debug for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upstream")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// A running relay; dropping it stops it.
pub struct RelayHandle {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RelayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayHandle").field("addr", &self.addr).finish()
    }
}

impl RelayHandle {
    /// The loopback address the relay listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The URL a CLI connects to as its MCP server.
    pub fn url(&self) -> String {
        format!("http://{}{PATH}", self.addr)
    }

    /// Stops the relay and waits for its thread: it takes no new connection, and what it still serves is dropped
    /// with its runtime after [`SHUTDOWN_GRACE`].
    pub fn stop_now(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RelayHandle {
    /// Stops the relay without waiting: a session that ends never waits for a request the relay still forwards. The
    /// relay's thread ends within [`SHUTDOWN_GRACE`] anyway, dropping its runtime and every connection.
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

struct Shared {
    upstream: Upstream,
    /// The `Authorization` value every request must carry.
    expected: String,
    slots: Semaphore,
}

/// Whether `token` can be a relay credential: 32 to 128 ASCII letters and digits.
fn credential_ok(token: &str) -> bool {
    (32..=128).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Serves the relay on `listener` (plain TCP on loopback only) for one session, whose requests must carry
/// `Authorization: Bearer <credential>`.
pub fn serve(listener: Listener, upstream: Upstream, credential: &str) -> io::Result<RelayHandle> {
    if !credential_ok(credential) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the relay credential is not a token",
        ));
    }
    if !(upstream.url.starts_with("https://") || upstream.url.starts_with("http://")) || upstream.token.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the relay has no upstream"));
    }
    let std_listener = match listener.into_bound() {
        Bound::Tcp(l) => l,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the relay needs a plain TCP listener",
            ));
        }
    };
    let addr = std_listener.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the relay listens on loopback only",
        ));
    }
    std_listener.set_nonblocking(true)?;
    let shared = Arc::new(Shared {
        upstream,
        expected: format!("Bearer {credential}"),
        slots: Semaphore::new(MAX_IN_FLIGHT),
    });
    let app = Router::new()
        .route(PATH, axum::routing::post(forward).delete(forward).get(no_stream))
        .fallback(not_found)
        .with_state(shared);
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let dispatch = tracing::dispatcher::get_default(|d| d.clone());
    let thread = std::thread::Builder::new()
        .name("kordlet-mcp-relay".into())
        .spawn(move || {
            let _log = tracing::dispatcher::set_default(&dispatch);
            runtime.block_on(async move {
                let server = match axum_server::from_tcp(std_listener) {
                    Ok(server) => server,
                    Err(_) => {
                        tracing::warn!(target: "kordlet::mcp_relay", "the relay could not start its listener");
                        return;
                    }
                };
                let handle = axum_server::Handle::new();
                let serving = server
                    .acceptor(IdleAcceptor)
                    .handle(handle.clone())
                    .serve(app.into_make_service());
                tokio::pin!(serving);
                tokio::select! {
                    result = &mut serving => {
                        if let Err(e) = result {
                            tracing::warn!(target: "kordlet::mcp_relay", error = %e, "the relay stopped");
                        }
                        return;
                    }
                    _ = stop_rx => {}
                }
                // Stopped (or its handle dropped): open requests get a short grace, then the runtime drops them.
                handle.graceful_shutdown(Some(SHUTDOWN_GRACE));
                let _ = tokio::time::timeout(SHUTDOWN_GRACE + Duration::from_millis(500), serving).await;
            });
            // The runtime goes with the thread, and every task and connection with it.
            drop(runtime);
        })?;
    Ok(RelayHandle {
        addr,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

/// Wraps each accepted connection in [`Idle`].
#[derive(Clone, Copy)]
struct IdleAcceptor;

impl<S> axum_server::accept::Accept<tokio::net::TcpStream, S> for IdleAcceptor {
    type Stream = Idle;
    type Service = S;
    type Future = std::future::Ready<io::Result<(Idle, S)>>;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        std::future::ready(Ok((
            Idle {
                inner: stream,
                waiting: None,
            },
            service,
        )))
    }
}

/// A connection whose read fails once it waited [`READ_IDLE`] without a byte.
struct Idle {
    inner: tokio::net::TcpStream,
    waiting: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl tokio::io::AsyncRead for Idle {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        let this = &mut *self;
        match std::pin::Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(result) => {
                this.waiting = None;
                Poll::Ready(result)
            }
            Poll::Pending => {
                let waiting = this
                    .waiting
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(READ_IDLE)));
                match waiting.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the connection sent nothing in time",
                    ))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl tokio::io::AsyncWrite for Idle {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn no_stream() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// A header the relay passes on, if it is plain visible ASCII of at most 200 bytes.
fn passed(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?;
    (value.len() <= 200 && value.bytes().all(|b| (0x20..0x7f).contains(&b))).then(|| value.to_string())
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let given = headers
        .get(http::header::AUTHORIZATION)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    // Constant time over the expected length: a wrong length is refused after the same work.
    let mut diff = u8::from(given.len() != expected.len());
    for (i, b) in expected.bytes().enumerate() {
        diff |= b ^ given.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

async fn forward(
    State(shared): State<Arc<Shared>>,
    method: http::Method,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    if !authorized(&headers, &shared.expected) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // The body is read only for an authorized request, bounded in size and in time.
    let body: Bytes = match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, MAX_REQUEST)).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let Ok(_slot) = shared.slots.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let up = &shared.upstream;
    let request = if method == http::Method::DELETE {
        Request::delete(&up.url)
    } else {
        Request::post(&up.url).map(|r| r.body(body))
    };
    let mut request = match request.and_then(|r| r.bearer(&up.token)) {
        Ok(r) => r,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    for name in ["content-type", "accept", "mcp-session-id", "mcp-protocol-version"] {
        if let Some(value) = passed(&headers, name) {
            request = match request.header(name, &value) {
                Ok(r) => r,
                Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            };
        }
    }
    let request = request.timeout(REQUEST_TIMEOUT).max_body(MAX_ANSWER);
    let answer = match up.client.send(&up.grant, request).await {
        Ok(answer) => answer,
        Err(crate::client::NetError::Timeout) => return StatusCode::GATEWAY_TIMEOUT.into_response(),
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let mut response = Response::new(axum::body::Body::from(answer.body.clone()));
    *response.status_mut() = answer.status;
    for name in [
        http::header::CONTENT_TYPE,
        http::HeaderName::from_static("mcp-session-id"),
    ] {
        if let Some(value) = passed(&answer.headers, name.as_str()).and_then(|v| HeaderValue::from_str(&v).ok()) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::NetPolicy;

    fn loopback() -> Listener {
        crate::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap()
    }

    /// A fake controller: answers what it saw (method, bearer, session header, body) as JSON with a session id.
    fn controller() -> (SocketAddr, std::thread::JoinHandle<()>, oneshot::Sender<()>) {
        let listener = loopback();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/api/v2/mcp", axum::routing::post(echo).delete(echo));
        let (tx, rx) = oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                listener
                    .serve_with_shutdown(app, async move {
                        let _ = rx.await;
                    })
                    .await
                    .unwrap();
            });
        });
        (addr, thread, tx)
    }

    async fn echo(method: http::Method, headers: HeaderMap, body: Bytes) -> Response {
        let seen = serde_json::json!({
            "method": method.as_str(),
            "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
            "session": headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
            "cookie": headers.get("cookie").and_then(|v| v.to_str().ok()),
            "body": String::from_utf8_lossy(&body),
        });
        let mut response = axum::Json(seen).into_response();
        response
            .headers_mut()
            .insert("mcp-session-id", HeaderValue::from_static("s-1"));
        response
            .headers_mut()
            .insert("set-cookie", HeaderValue::from_static("a=b"));
        response
    }

    fn relay(controller: SocketAddr, credential: &str) -> RelayHandle {
        let policy = NetPolicy::new().allow_http("127.0.0.1", Some(controller.port()));
        let upstream = Upstream {
            client: Client::try_new(policy).unwrap(),
            grant: crate::grant::test_grant(),
            url: format!("http://{controller}/api/v2/mcp"),
            token: "kpt.0123456789abcdef.secret".into(),
        };
        serve(loopback(), upstream, credential).unwrap()
    }

    async fn call(url: &str, method: http::Method, auth: Option<&str>, body: &str) -> crate::client::Response {
        let policy = NetPolicy::new().allow_http("127.0.0.1", None);
        let client = Client::try_new(policy).unwrap();
        let mut req = Request::new(method, url)
            .unwrap()
            .body(body.to_string())
            .header("content-type", "application/json")
            .unwrap()
            .header("mcp-session-id", "s-1")
            .unwrap()
            .header("cookie", "owner=1")
            .unwrap();
        if let Some(auth) = auth {
            req = req.header("authorization", auth).unwrap();
        }
        client.send(&crate::grant::test_grant(), req).await.unwrap()
    }

    // The relay forwards only a request that carries its session's credential, swaps that credential for the
    // participant's token, passes on only the MCP headers (never a cookie), and answers with the controller's status,
    // type and session id alone. A wrong or missing credential, a GET and another path are refused without reaching
    // the controller, and a dropped relay stops listening.
    #[test]
    fn the_relay_forwards_only_its_sessions_requests_with_the_participant_token() {
        let (controller, thread, stop) = controller();
        let credential = "a1".repeat(24);
        let handle = relay(controller, &credential);
        let url = handle.url();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let bearer = format!("Bearer {credential}");
            let ok = call(&url, http::Method::POST, Some(&bearer), r#"{"jsonrpc":"2.0","id":1}"#).await;
            assert_eq!(ok.status, StatusCode::OK);
            let seen: serde_json::Value = ok.json().unwrap();
            assert_eq!(seen["authorization"], "Bearer kpt.0123456789abcdef.secret");
            assert_eq!(seen["session"], "s-1");
            assert_eq!(seen["cookie"], serde_json::Value::Null);
            assert_eq!(seen["body"], r#"{"jsonrpc":"2.0","id":1}"#);
            assert_eq!(ok.headers.get("mcp-session-id").unwrap(), "s-1");
            assert!(ok.headers.get("set-cookie").is_none());
            let gone = call(&url, http::Method::DELETE, Some(&bearer), "").await;
            assert_eq!(gone.json::<serde_json::Value>().unwrap()["method"], "DELETE");
            for auth in [
                None,
                Some("Bearer wrong"),
                Some(format!("Bearer {}", "b2".repeat(24)).as_str()),
            ] {
                let refused = call(&url, http::Method::POST, auth, "{}").await;
                assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{auth:?}");
            }
            let get = call(&url, http::Method::GET, Some(&bearer), "").await;
            assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
            let other = url.replace("/mcp", "/api/v2/cards");
            assert_eq!(
                call(&other, http::Method::POST, Some(&bearer), "{}").await.status,
                StatusCode::NOT_FOUND
            );
            let big = "x".repeat(MAX_REQUEST + 1);
            assert_eq!(
                call(&url, http::Method::POST, Some(&bearer), &big).await.status,
                StatusCode::PAYLOAD_TOO_LARGE
            );
        });
        let addr = handle.addr();
        let mut handle = handle;
        handle.stop_now();
        assert!(std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
        let _ = stop.send(());
        thread.join().unwrap();
    }

    // Review of AGENT-KORDLET-01: a connection that sends nothing, or stalls within its headers or its body, never
    // keeps a stopped relay alive: it stops within its grace and its thread ends.
    #[test]
    fn a_stalled_connection_never_keeps_a_stopped_relay_alive() {
        use std::io::Write as _;
        let (controller, thread, stop) = controller();
        let credential = "c3".repeat(24);
        let mut handle = relay(controller, &credential);
        let addr = handle.addr();
        let silent = std::net::TcpStream::connect(addr).unwrap();
        let mut partial = std::net::TcpStream::connect(addr).unwrap();
        partial.write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\n").unwrap();
        let mut body = std::net::TcpStream::connect(addr).unwrap();
        body.write_all(
            format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {credential}\r\n\
                 Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{{\"jsonrpc\""
            )
            .as_bytes(),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let begun = std::time::Instant::now();
        handle.stop_now();
        assert!(
            begun.elapsed() < SHUTDOWN_GRACE + Duration::from_secs(2),
            "stopped in {:?}",
            begun.elapsed()
        );
        assert!(std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
        drop((silent, partial, body));
        let _ = stop.send(());
        thread.join().unwrap();
    }

    #[test]
    fn a_relay_needs_a_token_credential_a_loopback_listener_and_an_upstream() {
        let (controller, thread, stop) = controller();
        let policy = NetPolicy::new().allow_http("127.0.0.1", Some(controller.port()));
        let upstream = Upstream {
            client: Client::try_new(policy).unwrap(),
            grant: crate::grant::test_grant(),
            url: format!("http://{controller}/api/v2/mcp"),
            token: "kpt.x.y".into(),
        };
        for bad in ["short", &"a-".repeat(20), &"a".repeat(129)] {
            assert!(serve(loopback(), upstream.clone(), bad).is_err(), "{bad}");
        }
        let empty = Upstream {
            token: String::new(),
            ..upstream.clone()
        };
        assert!(serve(loopback(), empty, &"a".repeat(48)).is_err());
        let _ = stop.send(());
        thread.join().unwrap();
    }
}
