//! The network policy: HTTPS or loopback only unless an endpoint allows plain HTTP.
//!
//! Ported from v1's address checks (`swarmhub/routing.py:51-56`, `swarmhub/__main__.py:26-37`): a URL is `http` or
//! `https`, has a host, carries no user name or password and no fragment, and plain HTTP goes only to a loopback
//! host (`127.0.0.1`, `localhost`, `::1`) unless that endpoint was allowed by name (v1's `allow_http` and
//! `allow_insecure_http`). Redirects are never followed and no proxy is used unless one is configured
//! (`swarmhub/private_history.py:136-160`). Errors never carry the URL.

use std::time::Duration;

use url::{Host, Url};

use crate::body::DEFAULT_MAX_BODY;
use crate::client::{NetError, PolicyViolation};

/// The hosts v1 treats as trusted loopback (`swarmhub/routing.py:52`).
pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// A host, and optionally a port, that may be reached over plain HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpEndpoint {
    host: String,
    port: Option<u16>,
}

impl HttpEndpoint {
    fn matches(&self, host: &str, port: Option<u16>) -> bool {
        self.host == host && (self.port.is_none() || self.port == port)
    }
}

/// The rules a client or listener follows.
#[derive(Clone)]
pub struct NetPolicy {
    http_allowed: Vec<HttpEndpoint>,
    proxy: Option<Url>,
    ca_pem: Vec<Vec<u8>>,
    connect_timeout: Duration,
    timeout: Duration,
    sse_idle_timeout: Duration,
    max_body: usize,
    listen_beyond_loopback: bool,
    user_agent: String,
}

impl Default for NetPolicy {
    fn default() -> Self {
        NetPolicy {
            http_allowed: Vec::new(),
            proxy: None,
            ca_pem: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            timeout: Duration::from_secs(30),
            sse_idle_timeout: Duration::from_secs(120),
            max_body: DEFAULT_MAX_BODY,
            listen_beyond_loopback: false,
            user_agent: concat!("kordlet/", env!("CARGO_PKG_VERSION")).to_string(),
        }
    }
}

impl std::fmt::Debug for NetPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetPolicy")
            .field("http_allowed", &self.http_allowed)
            .field("proxy", &self.proxy.as_ref().map(|_| "configured"))
            .field("ca_roots", &self.ca_pem.len())
            .field("connect_timeout", &self.connect_timeout)
            .field("timeout", &self.timeout)
            .field("sse_idle_timeout", &self.sse_idle_timeout)
            .field("max_body", &self.max_body)
            .field("listen_beyond_loopback", &self.listen_beyond_loopback)
            .finish()
    }
}

impl NetPolicy {
    /// The default policy: HTTPS anywhere, plain HTTP to loopback only, no proxy, 1 MiB bodies.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allows plain HTTP to `host` (any port when `port` is `None`). This is v1's per-endpoint `allow_http`.
    pub fn allow_http(mut self, host: &str, port: Option<u16>) -> Self {
        self.http_allowed.push(HttpEndpoint {
            host: normalise_host(host),
            port,
        });
        self
    }

    /// Sends every request through this proxy. The proxy URL follows the same rules as a request URL, except that it
    /// may not have a path, a query or a fragment. Without this call no proxy is used, whatever the environment says.
    ///
    /// The rules that do not depend on the rest of the policy (scheme, host, credentials, path, query, fragment) are
    /// checked here. Whether plain HTTP may reach the proxy's host depends on [`NetPolicy::allow_http`], which may come
    /// later in the builder chain, so it is checked by [`NetPolicy::validate`], which [`crate::Client::try_new`] calls.
    pub fn with_proxy(mut self, proxy: &str) -> Result<Self, NetError> {
        let url = Url::parse(proxy).map_err(|_| NetError::InvalidUrl)?;
        match NetPolicy::check_url_shape(&url) {
            Ok(()) | Err(NetError::Policy(PolicyViolation::PlainHttp)) => {}
            Err(error) => return Err(error),
        }
        if url.query().is_some() || !matches!(url.path(), "" | "/") {
            return Err(NetError::Policy(PolicyViolation::Proxy));
        }
        self.proxy = Some(url);
        Ok(self)
    }

    /// Checks the parts of the policy that depend on each other, once it is complete: the proxy must be reachable
    /// under the policy's own plain-HTTP rule.
    pub fn validate(&self) -> Result<(), NetError> {
        match &self.proxy {
            Some(url) => self.check_url(url),
            None => Ok(()),
        }
    }

    /// Trusts this certificate authority, as PEM (v1's `ca_file`). Once any authority is named, the client trusts the
    /// named ones only and drops its bundled webpki roots, as v1's `ca_file` replaced the default roots.
    pub fn with_ca_pem(mut self, pem: Vec<u8>) -> Self {
        self.ca_pem.push(pem);
        self
    }

    /// The time allowed to open a connection.
    pub fn with_connect_timeout(mut self, d: Duration) -> Self {
        self.connect_timeout = d;
        self
    }

    /// The time allowed for a whole request when the request names none. For an event stream it bounds the
    /// connection and the response headers only.
    pub fn with_timeout(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }

    /// The longest gap between two chunks of an event stream (keep-alive comments count) before the stream ends with
    /// [`NetError::Timeout`]. Two minutes by default.
    pub fn with_sse_idle_timeout(mut self, d: Duration) -> Self {
        self.sse_idle_timeout = d;
        self
    }

    /// The largest response body read when the request names no limit.
    pub fn with_max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    /// Lets `listen::tcp` bind an address that is not loopback. Off by default: a plain listener serves loopback and
    /// anything wider goes through TLS or a reverse proxy.
    pub fn allow_listen_beyond_loopback(mut self) -> Self {
        self.listen_beyond_loopback = true;
        self
    }

    /// The `User-Agent` header the client sends.
    pub fn with_user_agent(mut self, agent: &str) -> Self {
        self.user_agent = agent.to_string();
        self
    }

    pub fn proxy(&self) -> Option<&Url> {
        self.proxy.as_ref()
    }

    pub fn ca_pem(&self) -> &[Vec<u8>] {
        &self.ca_pem
    }

    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn sse_idle_timeout(&self) -> Duration {
        self.sse_idle_timeout
    }

    pub fn max_body(&self) -> usize {
        self.max_body
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    pub fn listens_beyond_loopback(&self) -> bool {
        self.listen_beyond_loopback
    }

    /// Checks a request URL against the policy. The error names the rule, never the URL.
    pub fn check_url(&self, url: &Url) -> Result<(), NetError> {
        match Self::check_url_shape(url) {
            Err(NetError::Policy(PolicyViolation::PlainHttp)) => {
                let name = url.host().map(|h| host_text(&h)).unwrap_or_default();
                if self.http_allowed.iter().any(|e| e.matches(&name, url.port())) {
                    Ok(())
                } else {
                    Err(NetError::Policy(PolicyViolation::PlainHttp))
                }
            }
            other => other,
        }
    }

    /// The rules that hold whatever the policy allows; plain HTTP to a host that is not loopback is reported as
    /// [`PolicyViolation::PlainHttp`], and that check comes last.
    fn check_url_shape(url: &Url) -> Result<(), NetError> {
        let scheme = url.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(NetError::Policy(PolicyViolation::Scheme));
        }
        let Some(host) = url.host() else {
            return Err(NetError::Policy(PolicyViolation::NoHost));
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(NetError::Policy(PolicyViolation::Credentials));
        }
        if url.fragment().is_some() {
            return Err(NetError::Policy(PolicyViolation::Fragment));
        }
        if scheme == "http" && !is_loopback_host(&host) {
            return Err(NetError::Policy(PolicyViolation::PlainHttp));
        }
        Ok(())
    }

    /// Whether a listener may bind this address.
    pub fn check_listen(&self, addr: &std::net::SocketAddr) -> Result<(), NetError> {
        if addr.ip().is_loopback() || self.listen_beyond_loopback {
            Ok(())
        } else {
            Err(NetError::Policy(PolicyViolation::Listen))
        }
    }
}

/// Whether a URL host is one of v1's trusted loopback hosts.
pub fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.octets() == [127, 0, 0, 1],
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn host_text(host: &Host<&str>) -> String {
    match host {
        Host::Domain(d) => normalise_host(d),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    }
}

fn normalise_host(host: &str) -> String {
    host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(policy: &NetPolicy, url: &str) -> Result<(), NetError> {
        policy.check_url(&Url::parse(url).expect("url"))
    }

    #[test]
    fn https_anywhere_and_http_to_loopback_are_allowed() {
        let p = NetPolicy::new();
        assert!(check(&p, "https://api.example.com/v1/x?page=2").is_ok());
        assert!(check(&p, "http://127.0.0.1:8787/api").is_ok());
        assert!(check(&p, "http://localhost:8787/").is_ok());
        assert!(check(&p, "http://[::1]:8787/").is_ok());
    }

    #[test]
    fn plain_http_to_another_host_needs_allow_http() {
        let p = NetPolicy::new();
        assert!(matches!(
            check(&p, "http://router.example.com/route"),
            Err(NetError::Policy(PolicyViolation::PlainHttp))
        ));
        assert!(matches!(
            check(&p, "http://127.0.0.2/"),
            Err(NetError::Policy(PolicyViolation::PlainHttp))
        ));
        let p = p.allow_http("Router.Example.com", Some(8080));
        assert!(check(&p, "http://router.example.com:8080/route").is_ok());
        assert!(check(&p, "http://router.example.com:9090/route").is_err());
        let any_port = NetPolicy::new().allow_http("192.0.2.5", None);
        assert!(check(&any_port, "http://192.0.2.5:1234/").is_ok());
    }

    #[test]
    fn credentials_fragments_and_other_schemes_are_refused() {
        let p = NetPolicy::new();
        assert!(matches!(
            check(&p, "https://user:hunter2@api.example.com/"),
            Err(NetError::Policy(PolicyViolation::Credentials))
        ));
        assert!(matches!(
            check(&p, "https://user@api.example.com/"),
            Err(NetError::Policy(PolicyViolation::Credentials))
        ));
        assert!(matches!(
            check(&p, "https://api.example.com/#frag"),
            Err(NetError::Policy(PolicyViolation::Fragment))
        ));
        assert!(matches!(
            check(&p, "ftp://api.example.com/"),
            Err(NetError::Policy(PolicyViolation::Scheme))
        ));
        assert!(matches!(
            check(&p, "file:///etc/passwd"),
            Err(NetError::Policy(PolicyViolation::Scheme))
        ));
    }

    #[test]
    fn a_policy_error_never_repeats_the_url() {
        let p = NetPolicy::new();
        let error = check(&p, "https://user:s3cret-canary@api.example.com/").expect_err("refused");
        let text = format!("{error} {error:?}");
        assert!(!text.contains("s3cret-canary"));
        assert!(!text.contains("api.example.com"));
    }

    #[test]
    fn a_proxy_must_be_bare_and_follow_the_rules() {
        assert!(NetPolicy::new().with_proxy("http://127.0.0.1:3128").is_ok());
        let plain = NetPolicy::new()
            .with_proxy("http://proxy.example.com:3128")
            .expect("bare");
        assert!(matches!(
            plain.validate(),
            Err(NetError::Policy(PolicyViolation::PlainHttp))
        ));
        assert!(
            plain
                .clone()
                .allow_http("proxy.example.com", Some(3128))
                .validate()
                .is_ok()
        );
        assert!(
            NetPolicy::new()
                .allow_http("proxy.example.com", None)
                .with_proxy("http://proxy.example.com:3128")
                .expect("bare")
                .validate()
                .is_ok(),
            "the order of the builder calls does not matter"
        );
        assert!(NetPolicy::new().with_proxy("http://u:p@localhost:3128").is_err());
        assert!(NetPolicy::new().with_proxy("http://127.0.0.1:3128/path").is_err());
        let p = NetPolicy::new().with_proxy("https://proxy.example.com").expect("proxy");
        assert!(!format!("{p:?}").contains("proxy.example.com"));
    }

    #[test]
    fn listeners_stay_on_loopback_unless_allowed() {
        let p = NetPolicy::new();
        assert!(p.check_listen(&"127.0.0.1:0".parse().expect("addr")).is_ok());
        assert!(p.check_listen(&"[::1]:0".parse().expect("addr")).is_ok());
        assert!(p.check_listen(&"0.0.0.0:0".parse().expect("addr")).is_err());
        let p = p.allow_listen_beyond_loopback();
        assert!(p.check_listen(&"0.0.0.0:0".parse().expect("addr")).is_ok());
    }
}
