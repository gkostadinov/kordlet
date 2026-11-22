//! The HTTP client.
//!
//! Every send takes a [`LiveGrant`], so code that was never handed one cannot open a connection:
//!
//! ```compile_fail,E0061
//! async fn without_a_grant(client: &kordlet_net::Client, req: kordlet_net::Request) {
//!     let _ = client.send(req).await;
//! }
//! ```
//!
//! while code that holds one compiles:
//!
//! ```no_run
//! async fn with_a_grant(client: &kordlet_net::Client, g: &kordlet_net::LiveGrant, req: kordlet_net::Request) {
//!     let _ = client.send(g, req).await;
//! }
//! ```
//!
//! The client follows its [`NetPolicy`]: it checks every URL before connecting, never follows a redirect (a 3xx answer
//! is an error), uses no proxy unless the policy names one (environment variables are ignored), reads bodies up to a
//! bound and checks content types exactly. Error messages name what went wrong, never the URL, a header or a body.
//!
//! Trust: the client trusts the bundled webpki roots (Mozilla's list), not the operating system's store, so a
//! machine that relies on a private authority installed in its OS store must name that authority with
//! [`NetPolicy::with_ca_pem`]. Once any authority is named the bundled roots are dropped and only the named ones are
//! trusted, as v1's `ca_file` replaced its default roots (`swarmhub/__main__.py:35-36`).
//!
//! Timeouts: [`Client::send`] bounds the whole request, body included. [`Client::sse`] bounds only the connection and
//! the response headers with that deadline, and then the gap between two chunks with
//! [`NetPolicy::sse_idle_timeout`], so a stream with keep-alive comments can last for hours.
//!
//! Retries: the client never retries. v1's router call retries a 429, 503 or 529 answer once, after `Retry-After`
//! seconds clamped to 0..5 s, or 1 s when the header is missing or not a number (`swarmhub/routing.py:107-119`); that
//! loop belongs to the router choice service of the controller (P1-20), which can read the hint with
//! [`Response::retry_after`].

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode};
use url::Url;

use crate::body::{self, Bounded};
use crate::grant::LiveGrant;
use crate::policy::NetPolicy;
use crate::sse::{SseError, SseParser, SseStream};

/// Which policy rule refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PolicyViolation {
    #[error("only http and https URLs are allowed")]
    Scheme,
    #[error("the URL has no host")]
    NoHost,
    #[error("credentials in a URL are not allowed")]
    Credentials,
    #[error("a URL fragment is not allowed")]
    Fragment,
    #[error("plain HTTP is allowed only to loopback or to an endpoint that allows it")]
    PlainHttp,
    #[error("a proxy URL must be a bare scheme, host and port")]
    Proxy,
    #[error("a plain listener may bind only a loopback address")]
    Listen,
}

/// Why a request failed. Messages never carry URLs, credentials, headers or bodies.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NetError {
    /// The URL could not be parsed.
    #[error("the URL is not valid")]
    InvalidUrl,
    /// A header name or value is not valid.
    #[error("a request header is not valid")]
    InvalidHeader,
    /// The policy refused the request before any connection was made.
    #[error("the network policy refused the request: {0}")]
    Policy(PolicyViolation),
    /// The server answered with a redirect, which is never followed.
    #[error("the server answered with a redirect ({status}), which is not followed")]
    Redirect { status: u16 },
    /// The server answered with a status the call does not accept.
    #[error("the server answered with status {status}")]
    Status { status: u16 },
    /// The body is larger than the limit.
    #[error("the response body exceeds its limit of {limit} bytes")]
    BodyTooLarge { limit: usize },
    /// The response has another content type than the one required.
    #[error("the response is not {expected}")]
    ContentType { expected: String },
    /// The body is not valid for its declared format.
    #[error("the response body could not be decoded")]
    Decode,
    /// The request took longer than its deadline.
    #[error("the request timed out")]
    Timeout,
    /// No connection could be made.
    #[error("the connection could not be made")]
    Connect,
    /// The connection failed after it was made.
    #[error("the connection failed")]
    Transport,
    /// An event stream could not be parsed.
    #[error("the event stream is not valid: {0}")]
    Sse(SseError),
    /// The client could not be built (for example a CA certificate in the policy is not valid).
    #[error("the HTTP client could not be built")]
    Setup,
    /// The operation is not available on this operating system.
    #[error("not supported on this operating system")]
    Unsupported,
}

impl NetError {
    fn from_reqwest(e: &reqwest::Error) -> Self {
        if e.is_timeout() {
            NetError::Timeout
        } else if e.is_connect() {
            NetError::Connect
        } else if e.is_redirect() {
            NetError::Redirect {
                status: e.status().map_or(0, |s| s.as_u16()),
            }
        } else if e.is_decode() {
            NetError::Decode
        } else if e.is_builder() {
            NetError::InvalidHeader
        } else {
            NetError::Transport
        }
    }
}

/// Installs rustls's ring provider as the process default, once. aws-lc-rs is denied (`deny.toml`), and the
/// explicit install keeps a second provider in the graph from making rustls guess.
pub fn install_crypto_provider() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        // An error means a provider is installed already, which is what we want.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Whether a TCP connection to `target` is accepted within `timeout`: the egress canary's probe of an address a
/// sandbox should keep a session from (nothing is sent on it).
pub fn tcp_reaches(_grant: &LiveGrant, target: std::net::SocketAddr, timeout: Duration) -> bool {
    std::net::TcpStream::connect_timeout(&target, timeout).is_ok()
}

/// Whether one UDP datagram to `target` is answered within `timeout`: the egress canary's probe of datagrams, which a
/// sandbox should keep a session from sending. One datagram is sent, a DNS query for `example.com` (so a public
/// resolver answers it); `false` when the socket cannot even be made.
pub fn udp_round_trip(_grant: &LiveGrant, target: std::net::SocketAddr, timeout: Duration) -> bool {
    let bind: std::net::SocketAddr = if target.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let Ok(socket) = std::net::UdpSocket::bind(bind) else {
        return false;
    };
    if socket.set_read_timeout(Some(timeout)).is_err() || socket.send_to(&DNS_QUERY, target).is_err() {
        return false;
    }
    let mut buf = [0u8; 512];
    matches!(socket.recv_from(&mut buf), Ok((_, from)) if from == target)
}

/// A DNS query (id 0x6b64, recursion desired) for the `A` record of `example.com`.
const DNS_QUERY: [u8; 29] = [
    0x6b, 0x64, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 7, b'e', b'x', b'a', b'm', b'p', b'l',
    b'e', 3, b'c', b'o', b'm', 0, 0x00, 0x01, 0x00, 0x01,
];

/// The first address `host` resolves to on `port`, through the system's resolver: what the egress canary connects to
/// as another host.
pub fn resolve(_grant: &LiveGrant, host: &str, port: u16) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs as _;
    (host, port).to_socket_addrs().ok()?.find(std::net::SocketAddr::is_ipv4)
}

/// Header names that always carry a credential, marked sensitive by [`Request::header`].
const SENSITIVE_HEADERS: [&str; 4] = ["authorization", "proxy-authorization", "cookie", "x-api-key"];

/// A request.
#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// The deadline of the whole request; the policy's when `None`.
    pub timeout: Option<Duration>,
    /// The body limit; the policy's when `None`.
    pub max_body: Option<usize>,
    /// The media type a successful response must have.
    pub expect_content_type: Option<String>,
    /// Return a body cut at the limit (with `Response::truncated` set) instead of failing.
    pub allow_truncated: bool,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("scheme", &self.url.scheme())
            .field("headers", &self.headers.len())
            .field("body", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl Request {
    /// A request with no headers and no body.
    pub fn new(method: Method, url: &str) -> Result<Self, NetError> {
        Ok(Request {
            method,
            url: Url::parse(url).map_err(|_| NetError::InvalidUrl)?,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            timeout: None,
            max_body: None,
            expect_content_type: None,
            allow_truncated: false,
        })
    }

    pub fn get(url: &str) -> Result<Self, NetError> {
        Self::new(Method::GET, url)
    }

    pub fn post(url: &str) -> Result<Self, NetError> {
        Self::new(Method::POST, url)
    }

    pub fn delete(url: &str) -> Result<Self, NetError> {
        Self::new(Method::DELETE, url)
    }

    /// Adds a header. A header that carries a credential (`Authorization`, `Proxy-Authorization`, `Cookie`,
    /// `X-Api-Key`) is marked sensitive, so it is never logged; [`Request::secret_header`] does the same for any
    /// other name.
    pub fn header(self, name: &str, value: &str) -> Result<Self, NetError> {
        let sensitive = SENSITIVE_HEADERS.iter().any(|s| name.eq_ignore_ascii_case(s));
        self.add_header(name, value, sensitive)
    }

    /// Adds a header marked sensitive, so it is never logged.
    pub fn secret_header(self, name: &str, value: &str) -> Result<Self, NetError> {
        self.add_header(name, value, true)
    }

    fn add_header(mut self, name: &str, value: &str, sensitive: bool) -> Result<Self, NetError> {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| NetError::InvalidHeader)?;
        let mut value = HeaderValue::from_str(value).map_err(|_| NetError::InvalidHeader)?;
        value.set_sensitive(sensitive);
        self.headers.append(name, value);
        Ok(self)
    }

    /// Sets `Authorization: Bearer <token>`, marked sensitive so it is never logged.
    pub fn bearer(mut self, token: &str) -> Result<Self, NetError> {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| NetError::InvalidHeader)?;
        value.set_sensitive(true);
        self.headers.insert(AUTHORIZATION, value);
        Ok(self)
    }

    /// Sets a JSON body (`Content-Type: application/json`) and asks for JSON back.
    pub fn json(mut self, value: &serde_json::Value) -> Self {
        self.body = Bytes::from(serde_json::to_vec(value).unwrap_or_default());
        self.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self.headers
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
        self
    }

    /// Sets a raw body.
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = Some(bytes);
        self
    }

    /// Requires a successful response to have exactly this media type.
    pub fn expect(mut self, media_type: &str) -> Self {
        self.expect_content_type = Some(media_type.to_ascii_lowercase());
        self
    }

    /// Accepts a body cut at the limit instead of failing.
    pub fn allow_truncated(mut self) -> Self {
        self.allow_truncated = true;
        self
    }

    /// Sets `Last-Event-ID` for resuming an event stream. The id is sent as its UTF-8 bytes, so a non-ASCII id
    /// resumes too. An id with a control character cannot be a header value; it is dropped with a warning, and the
    /// server then replays from its start.
    pub fn last_event_id(mut self, id: &str) -> Self {
        match HeaderValue::from_bytes(id.as_bytes()) {
            Ok(value) => {
                self.headers.insert(HeaderName::from_static("last-event-id"), value);
            }
            Err(_) => tracing::warn!("an event id with a control character cannot be sent as Last-Event-ID"),
        }
        self
    }
}

/// A response with a bounded body.
#[derive(Clone)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// The body was cut at the limit (only with `Request::allow_truncated`).
    pub truncated: bool,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body", &self.body.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    /// Fails with [`NetError::Status`] unless the status is 2xx.
    pub fn error_for_status(self) -> Result<Self, NetError> {
        if self.is_success() {
            Ok(self)
        } else {
            Err(NetError::Status {
                status: self.status.as_u16(),
            })
        }
    }

    /// The `Retry-After` hint as a number of seconds, decimals allowed as v1 reads it (`1.5` is 1.5 s,
    /// `swarmhub/routing.py:113-117`). The HTTP-date form is not read (it needs a clock), so it gives `None`, as does
    /// a missing, negative or malformed header; v1's caller then waits 1 s.
    pub fn retry_after(&self) -> Option<Duration> {
        let text = self.headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return None;
        }
        let seconds: f64 = text.parse().ok()?;
        Duration::try_from_secs_f64(seconds).ok()
    }

    /// Decodes the body as JSON.
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, NetError> {
        serde_json::from_slice(&self.body).map_err(|_| NetError::Decode)
    }
}

/// The HTTP client; every send needs a grant.
#[derive(Clone)]
pub struct Client {
    inner: Option<reqwest::Client>,
    policy: Arc<NetPolicy>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client that follows the policy. Building it opens no connection. A policy that cannot be used (an invalid
    /// CA certificate, or a proxy the policy refuses) yields a client whose every send fails with
    /// [`NetError::Setup`]; use [`Client::try_new`] to find that out at startup instead.
    pub fn new(policy: NetPolicy) -> Self {
        let inner = Self::try_build(&policy)
            .inspect_err(|_| tracing::warn!("the HTTP client could not be built from its policy"))
            .ok();
        Client {
            inner,
            policy: Arc::new(policy),
        }
    }

    /// A client that follows the policy, or the reason the policy cannot be used: [`NetError::Policy`] for a proxy
    /// the policy refuses, [`NetError::Setup`] for TLS material the stack cannot load. Opens no connection.
    pub fn try_new(policy: NetPolicy) -> Result<Self, NetError> {
        let inner = Self::try_build(&policy)?;
        Ok(Client {
            inner: Some(inner),
            policy: Arc::new(policy),
        })
    }

    fn try_build(policy: &NetPolicy) -> Result<reqwest::Client, NetError> {
        install_crypto_provider();
        policy.validate()?;
        build(policy)
    }

    pub fn policy(&self) -> &NetPolicy {
        &self.policy
    }

    /// Sends one request and reads its body up to the limit. Redirects are errors; other statuses are returned.
    ///
    /// The body limit is enforced on a successful answer to a request other than `HEAD`. Any other answer is
    /// classified by its status, as v1 does (`swarmhub/github_api.py:74-76`): its body is cut at the limit (with
    /// `truncated` set) instead of turning the status into [`NetError::BodyTooLarge`].
    pub async fn send(&self, g: &LiveGrant, req: Request) -> Result<Response, NetError> {
        let limit = req.max_body.unwrap_or(self.policy.max_body());
        let allow_truncated = req.allow_truncated;
        let expect = req.expect_content_type.clone();
        let head = req.method == Method::HEAD;
        let resp = self.start(g, req, Deadline::Whole).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let allow_truncated = allow_truncated || head || !status.is_success();
        if status.is_success()
            && let Some(expected) = &expect
            && !body::content_type_is(&headers, expected)
        {
            return Err(NetError::ContentType {
                expected: expected.clone(),
            });
        }
        if let Some(declared) = body::declared_length(&headers) {
            match declared {
                None => return Err(NetError::Decode),
                Some(n) if n > limit as u64 && !allow_truncated => return Err(NetError::BodyTooLarge { limit }),
                Some(_) => {}
            }
        }
        let stream = resp.bytes_stream().map(|r| r.map_err(|e| NetError::from_reqwest(&e)));
        let Bounded { bytes, truncated } = body::read_bounded(stream, limit).await?;
        if truncated && !allow_truncated {
            return Err(NetError::BodyTooLarge { limit });
        }
        Ok(Response {
            status,
            headers,
            body: bytes,
            truncated,
        })
    }

    /// Sends one request and reads the response as server-sent events. The status must be 200 and the content type
    /// `text/event-stream`. To resume, pass the request through [`SseStream::resume`].
    pub async fn sse(&self, g: &LiveGrant, req: Request) -> Result<SseStream, NetError> {
        let resume_from = req
            .headers
            .get("last-event-id")
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();
        let mut req = req;
        req.headers
            .insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let resp = self.start(g, req, Deadline::Headers).await?;
        if resp.status() != StatusCode::OK {
            return Err(NetError::Status {
                status: resp.status().as_u16(),
            });
        }
        if !body::content_type_is(resp.headers(), "text/event-stream") {
            return Err(NetError::ContentType {
                expected: "text/event-stream".to_string(),
            });
        }
        let stream = resp.bytes_stream().map(|r| r.map_err(|e| NetError::from_reqwest(&e)));
        Ok(SseStream::from_bytes(stream, SseParser::resuming(&resume_from))
            .with_idle_timeout(self.policy.sse_idle_timeout()))
    }

    /// Checks the policy, sends, and refuses redirects. Everything before `send` is free of I/O, so a refused
    /// request never opens a connection.
    async fn start(&self, _g: &LiveGrant, req: Request, deadline: Deadline) -> Result<reqwest::Response, NetError> {
        self.policy.check_url(&req.url)?;
        let inner = self.inner.as_ref().ok_or(NetError::Setup)?;
        let limit = req.timeout.unwrap_or(self.policy.timeout());
        let mut builder = inner.request(req.method, req.url).headers(req.headers);
        if deadline == Deadline::Whole {
            builder = builder.timeout(limit);
        }
        if !req.body.is_empty() {
            builder = builder.body(req.body);
        }
        let resp = match deadline {
            Deadline::Whole => builder.send().await,
            Deadline::Headers => tokio::time::timeout(limit, builder.send())
                .await
                .map_err(|_| NetError::Timeout)?,
        }
        .map_err(|e| NetError::from_reqwest(&e))?;
        let status = resp.status();
        if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
            return Err(NetError::Redirect {
                status: status.as_u16(),
            });
        }
        Ok(resp)
    }
}

/// What a request's deadline covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deadline {
    /// The whole request, body included.
    Whole,
    /// The connection and the response headers; a long-lived body is bounded by its own idle timeout.
    Headers,
}

fn build(policy: &NetPolicy) -> Result<reqwest::Client, NetError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(policy.connect_timeout())
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .user_agent(policy.user_agent())
        .referer(false);
    builder = match policy.proxy() {
        None => builder.no_proxy(),
        Some(url) => builder.proxy(reqwest::Proxy::all(url.as_str()).map_err(|_| NetError::Setup)?),
    };
    if !policy.ca_pem().is_empty() {
        // A named authority replaces the bundled roots, as v1's `ca_file` did.
        builder = builder.tls_built_in_root_certs(false);
    }
    for pem in policy.ca_pem() {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;
        let certs = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| NetError::Setup)?;
        if certs.is_empty() {
            return Err(NetError::Setup);
        }
        for der in certs {
            let cert = reqwest::Certificate::from_der(der.as_ref()).map_err(|_| NetError::Setup)?;
            builder = builder.add_root_certificate(cert);
        }
    }
    builder.build().map_err(|_| NetError::Setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_never_prints_its_url_or_headers() {
        let req = Request::get("https://api.example.com/private?token=abc")
            .expect("url")
            .bearer("canary-token-1234567890")
            .expect("header");
        let text = format!("{req:?}");
        assert!(!text.contains("canary-token"));
        assert!(!text.contains("api.example.com"));
        assert!(!text.contains("token=abc"));
        assert!(req.headers[AUTHORIZATION].is_sensitive());
    }

    #[test]
    fn credential_headers_are_sensitive() {
        let req = Request::get("https://api.example.com/")
            .expect("url")
            .header("X-Api-Key", "k")
            .and_then(|r| r.header("authorization", "Basic a"))
            .and_then(|r| r.header("Proxy-Authorization", "Basic b"))
            .and_then(|r| r.header("cookie", "c=d"))
            .and_then(|r| r.secret_header("x-custom-token", "t"))
            .and_then(|r| r.header("accept", "text/plain"))
            .expect("headers");
        for name in [
            "x-api-key",
            "authorization",
            "proxy-authorization",
            "cookie",
            "x-custom-token",
        ] {
            assert!(req.headers[name].is_sensitive(), "{name}");
        }
        assert!(!req.headers["accept"].is_sensitive());
    }

    #[test]
    fn a_non_ascii_event_id_is_sent_and_a_control_character_is_not() {
        let req = Request::get("https://api.example.com/")
            .expect("url")
            .last_event_id("évent-1");
        assert_eq!(req.headers["last-event-id"].as_bytes(), "évent-1".as_bytes());
        let req = Request::get("https://api.example.com/")
            .expect("url")
            .last_event_id("a\x01b");
        assert!(req.headers.get("last-event-id").is_none());
    }

    #[test]
    fn try_new_reports_an_unusable_policy_at_once() {
        assert!(matches!(
            Client::try_new(NetPolicy::new().with_ca_pem(b"not a certificate".to_vec())),
            Err(NetError::Setup)
        ));
        let refused = NetPolicy::new()
            .with_proxy("http://proxy.example.com:3128")
            .expect("bare");
        assert!(matches!(
            Client::try_new(refused),
            Err(NetError::Policy(PolicyViolation::PlainHttp))
        ));
        assert!(Client::try_new(NetPolicy::new()).is_ok());
    }

    #[test]
    fn invalid_input_is_reported_without_the_input() {
        assert!(matches!(Request::get("not a url"), Err(NetError::InvalidUrl)));
        let bad = Request::get("https://api.example.com/")
            .expect("url")
            .header("x", "line\nbreak");
        assert!(matches!(bad, Err(NetError::InvalidHeader)));
    }

    #[test]
    fn an_invalid_ca_makes_every_send_fail_with_setup() {
        let client = Client::new(NetPolicy::new().with_ca_pem(b"not a certificate".to_vec()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let g = crate::grant::test_grant();
        let result = rt.block_on(client.send(&g, Request::get("https://127.0.0.1:9/").expect("url")));
        assert!(matches!(result, Err(NetError::Setup)));
    }

    #[test]
    fn retry_after_reads_seconds_only() {
        let mut resp = Response {
            status: StatusCode::TOO_MANY_REQUESTS,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            truncated: false,
        };
        assert_eq!(resp.retry_after(), None);
        for (value, expected) in [
            ("3", Some(Duration::from_secs(3))),
            (" 12 ", Some(Duration::from_secs(12))),
            ("-1", None),
            ("1.5", Some(Duration::from_millis(1500))),
            ("0", Some(Duration::ZERO)),
            ("1e3", None),
            ("1.2.3", None),
            ("Wed, 21 Oct 2015 07:28:00 GMT", None),
        ] {
            resp.headers
                .insert(http::header::RETRY_AFTER, HeaderValue::from_str(value).expect("value"));
            assert_eq!(resp.retry_after(), expected, "{value}");
        }
    }

    #[test]
    fn a_policy_refusal_happens_before_setup() {
        let client = Client::new(NetPolicy::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let g = crate::grant::test_grant();
        let result = rt.block_on(client.send(&g, Request::get("http://api.example.com/").expect("url")));
        assert!(matches!(result, Err(NetError::Policy(PolicyViolation::PlainHttp))));
    }
}
