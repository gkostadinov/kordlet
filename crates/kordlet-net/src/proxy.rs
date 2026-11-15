//! The egress proxy: a loopback HTTP CONNECT proxy with a host allowlist (`ARCHITECTURE.md` 10.1).
//!
//! No OS sandbox here can express a host allowlist (Seatbelt has no hostname rules, Landlock filters TCP by port only,
//! a Job Object filters nothing), and a CLI session always needs its model API. So a sandboxed session gets loopback
//! only, its environment points `HTTPS_PROXY` at this proxy, and the proxy decides where a tunnel may go:
//!
//! * Only `CONNECT host:port` is served. Any other method is answered `405` and the connection is closed.
//! * The host and port must be on the [`Allowlist`] exactly (names compare case-insensitively, a trailing dot is
//!   ignored). Otherwise `403`, and the name is never resolved.
//! * The proxy resolves the name itself and connects to the addresses it checked, so the client cannot pick another
//!   address. If any resolved address is in a private, loopback, link-local or otherwise non-public range, the tunnel
//!   is refused with `403` unless the list names that entry as private ([`AllowEntry::private`]) or names an address
//!   literal.
//! * The log and [`ProxyHandle::records`] carry the host, the port, the outcome and byte counts. Never a request line,
//!   a header or a byte of tunnel content.
//!
//! The proxy runs on its own thread with its own runtime, so a synchronous caller and an async one can both start it,
//! and dropping the [`ProxyHandle`] stops it. Outbound connections are network calls, so starting the proxy takes a
//! [`LiveGrant`].
//!
//! Residual risk: on Linux, Landlock lets a `LoopbackOnly` session connect to the proxy's port on any address, not
//! only on loopback. The proxy port is ephemeral, so this matters only where a remote host listens on the same port.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, oneshot};

use crate::grant::LiveGrant;
use crate::listen::{Bound, Listener};

/// The longest request head the proxy reads before it gives up on a client.
const MAX_HEAD: usize = 8 * 1024;
/// How long a client has to send its request head, and the proxy to resolve and connect.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// How many tunnels may be open at once; further clients are dropped.
const MAX_TUNNELS: usize = 256;
/// How many records the handle keeps.
const MAX_RECORDS: usize = 1024;

/// One host and port a tunnel may go to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowEntry {
    host: String,
    port: u16,
    /// The name may resolve to a private address (a mirror on the local network, a test fake).
    #[serde(default)]
    private: bool,
}

impl AllowEntry {
    /// A public host. A name that resolves to a private address is refused. An address literal names itself, so it
    /// is allowed whatever its range.
    pub fn new(host: &str, port: u16) -> Self {
        let host = normalize_host(host);
        let private = host.parse::<IpAddr>().is_ok();
        AllowEntry { host, port, private }
    }

    /// A host that may resolve to a private address.
    pub fn private(host: &str, port: u16) -> Self {
        AllowEntry {
            host: normalize_host(host),
            port,
            private: true,
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether the entry may resolve to a private address.
    pub fn allows_private(&self) -> bool {
        self.private
    }
}

/// The hosts and ports a phase may reach through the proxy. Empty means nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowlist {
    entries: Vec<AllowEntry>,
}

impl Allowlist {
    /// The empty list: every tunnel is refused.
    pub fn new() -> Self {
        Allowlist::default()
    }

    /// Adds an entry; a duplicate of an existing host and port widens nothing but `private`.
    pub fn with(mut self, entry: AllowEntry) -> Self {
        self.add(entry);
        self
    }

    /// Adds an entry.
    pub fn add(&mut self, entry: AllowEntry) {
        match self
            .entries
            .iter_mut()
            .find(|e| e.host == entry.host && e.port == entry.port)
        {
            Some(existing) => existing.private |= entry.private,
            None => self.entries.push(entry),
        }
    }

    /// Adds every entry.
    pub fn extend<'a>(&mut self, entries: impl IntoIterator<Item = &'a AllowEntry>) {
        for e in entries {
            self.add(e.clone());
        }
    }

    pub fn entries(&self) -> &[AllowEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry that allows this host and port, if any.
    pub fn find(&self, host: &str, port: u16) -> Option<&AllowEntry> {
        let host = normalize_host(host);
        self.entries.iter().find(|e| e.port == port && e.host == host)
    }
}

fn normalize_host(host: &str) -> String {
    let h = host.trim();
    let h = h.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(h);
    h.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether an address is outside the public unicast ranges: loopback, private, shared (carrier-grade NAT),
/// link-local, unspecified, broadcast, multicast, benchmarking, documentation, the `0.0.0.0/8` block, IPv6 unique
/// local and link-local, and IPv4-mapped or -compatible forms of any of those.
pub fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => private_v4(v4),
        IpAddr::V6(v6) => private_v6(v6),
    }
}

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 192 && b == 0 && c == 0)
        || a >= 240
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4() {
        // Mapped (::ffff:a.b.c.d) and compatible (::a.b.c.d) forms, which also covers :: and ::1.
        if ip.segments()[..5].iter().all(|s| *s == 0) {
            return private_v4(v4) || ip.is_loopback() || ip.is_unspecified();
        }
    }
    let first = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
        || (first & 0xffc0) == 0xfec0
        || (first == 0x2001 && ip.segments()[1] == 0x0db8)
}

/// How a client's request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The tunnel was open and has closed.
    Tunnelled,
    /// The host and port are not on the list.
    NotAllowed,
    /// The name resolved to a private address the list does not allow.
    PrivateAddress,
    /// The name did not resolve.
    ResolveFailed,
    /// The upstream did not accept the connection.
    ConnectFailed,
    /// The request was not a well-formed `CONNECT` within the limits.
    BadRequest,
    /// The request used another method than `CONNECT`.
    MethodNotAllowed,
    /// The proxy is one session's ([`serve_authenticated`]) and the request did not carry its credential.
    Unauthenticated,
}

/// What the proxy records about one client: host, port, outcome and byte counts, never content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRecord {
    /// Empty when the request named no usable host.
    pub host: String,
    pub port: u16,
    pub outcome: Outcome,
    /// Bytes from the client to the upstream.
    pub bytes_up: u64,
    /// Bytes from the upstream to the client.
    pub bytes_down: u64,
}

/// Resolves a host name to the addresses the proxy may connect to.
pub type Resolver = Arc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// The system resolver.
pub fn system_resolver() -> Resolver {
    Arc::new(|host: &str, port: u16| Ok((host, port).to_socket_addrs()?.collect()))
}

#[derive(Default)]
struct Records {
    list: Mutex<(VecDeque<TunnelRecord>, u64)>,
    changed: Condvar,
}

impl Records {
    fn push(&self, record: TunnelRecord) {
        let mut guard = self.list.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0.len() == MAX_RECORDS {
            guard.0.pop_front();
        }
        guard.0.push_back(record);
        guard.1 += 1;
        self.changed.notify_all();
    }
}

/// A running proxy. Dropping it stops the proxy and closes open tunnels.
pub struct ProxyHandle {
    addr: SocketAddr,
    /// The session's credential, when the proxy serves one session only.
    token: Option<String>,
    allowlist: Allowlist,
    records: Arc<Records>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ProxyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyHandle").field("addr", &self.addr).finish()
    }
}

impl ProxyHandle {
    /// The loopback address the proxy listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The proxy URL for `HTTPS_PROXY` and `HTTP_PROXY`: with the session's credential as its userinfo when the proxy
    /// serves one session only, so a client sends it as `Proxy-Authorization: Basic`.
    pub fn url(&self) -> String {
        match &self.token {
            Some(token) => format!("http://{PROXY_USER}:{token}@{}", self.addr),
            None => format!("http://{}", self.addr),
        }
    }

    /// The session's credential, when the proxy serves one session only: the worker adds it to the session's
    /// redaction set, so it never reaches a transcript or a result.
    pub fn credential(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The hosts the proxy lets through.
    pub fn allowlist(&self) -> &Allowlist {
        &self.allowlist
    }

    /// The most recent records, oldest first.
    pub fn records(&self) -> Vec<TunnelRecord> {
        let guard = self.records.list.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.iter().cloned().collect()
    }

    /// Waits until at least `count` clients have been recorded since the start, or `timeout` passed. Returns whether
    /// the count was reached.
    pub fn wait_records(&self, count: u64, timeout: Duration) -> bool {
        let guard = self.records.list.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .records
            .changed
            .wait_timeout_while(guard, timeout, |g| g.1 < count)
            .unwrap_or_else(|e| e.into_inner());
        guard.1 >= count
    }

    /// Asks the proxy for a tunnel to `host:port` and returns the status code it answered, then closes the
    /// connection. The egress canary uses it to check that a host off the list is refused.
    pub fn probe_tunnel(&self, _grant: &LiveGrant, host: &str, port: u16) -> io::Result<u16> {
        let mut s = std::net::TcpStream::connect_timeout(&self.addr, STEP_TIMEOUT)?;
        s.set_read_timeout(Some(STEP_TIMEOUT))?;
        s.set_write_timeout(Some(STEP_TIMEOUT))?;
        let authority = match host.parse::<Ipv6Addr>() {
            Ok(_) => format!("[{host}]:{port}"),
            Err(_) => format!("{host}:{port}"),
        };
        let auth = match &self.token {
            Some(token) => format!("Proxy-Authorization: {}\r\n", basic_credential(token)),
            None => String::new(),
        };
        s.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth}\r\n").as_bytes())?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while head.len() < MAX_HEAD && !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut byte)? == 0 {
                break;
            }
            head.push(byte[0]);
        }
        let line = String::from_utf8_lossy(&head);
        line.split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no status line"))
    }

    /// Stops the proxy and waits for its thread.
    pub fn shutdown(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Serves the proxy on a loopback TCP listener with the system resolver.
pub fn serve(listener: Listener, allowlist: Allowlist, grant: &LiveGrant) -> io::Result<ProxyHandle> {
    serve_with(listener, allowlist, grant, system_resolver())
}

/// The user name of a session proxy's credential ([`serve_authenticated`]).
pub const PROXY_USER: &str = "kordlet";

/// Serves the proxy for one session only: every request must carry `Proxy-Authorization: Basic` of
/// [`PROXY_USER`]`:<token>` (what [`ProxyHandle::url`] names as its userinfo), else `407`. Another sandboxed session on
/// the same host reaches the port (on macOS every loopback port is open to a confined session) but not the tunnels.
/// `token` is 16 to 128 characters of `[A-Za-z0-9_-]`.
pub fn serve_authenticated(
    listener: Listener,
    allowlist: Allowlist,
    grant: &LiveGrant,
    token: &str,
) -> io::Result<ProxyHandle> {
    if !(16..=128).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the proxy credential is not a token",
        ));
    }
    serve_inner(listener, allowlist, grant, system_resolver(), Some(token.to_string()))
}

/// Serves the proxy on a loopback TCP listener with the given resolver.
pub fn serve_with(
    listener: Listener,
    allowlist: Allowlist,
    grant: &LiveGrant,
    resolver: Resolver,
) -> io::Result<ProxyHandle> {
    serve_inner(listener, allowlist, grant, resolver, None)
}

/// The `Proxy-Authorization` value a request must carry for `token`.
fn basic_credential(token: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{PROXY_USER}:{token}");
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    format!("Basic {out}")
}

fn serve_inner(
    listener: Listener,
    allowlist: Allowlist,
    grant: &LiveGrant,
    resolver: Resolver,
    token: Option<String>,
) -> io::Result<ProxyHandle> {
    let std_listener = match listener.into_bound() {
        Bound::Tcp(l) => l,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the egress proxy needs a plain TCP listener",
            ));
        }
    };
    let addr = std_listener.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the egress proxy listens on loopback only",
        ));
    }
    let records = Arc::new(Records::default());
    let (stop_tx, stop_rx) = oneshot::channel();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let dispatch = tracing::dispatcher::get_default(|d| d.clone());
    let shared = Arc::new(Shared {
        allowlist: allowlist.clone(),
        resolver,
        records: records.clone(),
        _grant: grant.clone(),
        credential: token.as_deref().map(basic_credential),
    });
    let thread = std::thread::Builder::new()
        .name("kordlet-egress-proxy".into())
        .spawn(move || {
            let _log = tracing::dispatcher::set_default(&dispatch);
            runtime.block_on(accept_loop(std_listener, shared, stop_rx));
        })?;
    tracing::info!(target: "kordlet::egress", %addr, "egress proxy started");
    Ok(ProxyHandle {
        addr,
        token,
        allowlist,
        records,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

struct Shared {
    allowlist: Allowlist,
    resolver: Resolver,
    records: Arc<Records>,
    _grant: LiveGrant,
    /// The `Proxy-Authorization` value every request must carry, for a session's own proxy.
    credential: Option<String>,
}

async fn accept_loop(listener: std::net::TcpListener, shared: Arc<Shared>, mut stop: oneshot::Receiver<()>) {
    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
        tracing::warn!(target: "kordlet::egress", "egress proxy could not start its listener");
        return;
    };
    let slots = Arc::new(Semaphore::new(MAX_TUNNELS));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else { continue };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    tracing::warn!(target: "kordlet::egress", "egress proxy is at its tunnel limit; client dropped");
                    continue;
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let record = handle(stream, &shared).await;
                    log(&record);
                    shared.records.push(record);
                    drop(permit);
                });
            }
        }
    }
}

fn log(r: &TunnelRecord) {
    if r.outcome == Outcome::Tunnelled {
        tracing::info!(
            target: "kordlet::egress",
            host = %r.host, port = r.port, bytes_up = r.bytes_up, bytes_down = r.bytes_down,
            "egress tunnel closed"
        );
    } else {
        // A refused host is attacker-chosen text (an agent can spell data into a host name), so the log line leaves
        // it out; the tunnel record keeps it for the owner's surfaces.
        tracing::warn!(
            target: "kordlet::egress",
            port = r.port, outcome = ?r.outcome,
            "egress tunnel refused"
        );
    }
}

fn record(host: &str, port: u16, outcome: Outcome) -> TunnelRecord {
    TunnelRecord {
        host: host.to_string(),
        port,
        outcome,
        bytes_up: 0,
        bytes_down: 0,
    }
}

async fn reply(stream: &mut tokio::net::TcpStream, status: &str, extra: &str) {
    let text = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Reads the request head; returns it and whatever the client sent after it.
async fn read_head(stream: &mut tokio::net::TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Some((buf, rest));
        }
        if buf.len() >= MAX_HEAD {
            return None;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Splits `host:port` or `[v6]:port`.
fn parse_authority(target: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        (h, p)
    } else {
        target.rsplit_once(':')?
    };
    if host.is_empty() || host.contains(['/', '@', ' ']) || (host.contains(':') && host.parse::<Ipv6Addr>().is_err()) {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    (port != 0).then(|| (normalize_host(host), port))
}

async fn handle(mut client: tokio::net::TcpStream, shared: &Shared) -> TunnelRecord {
    let Ok(Some((head, early))) = tokio::time::timeout(STEP_TIMEOUT, read_head(&mut client)).await else {
        reply(&mut client, "400 Bad Request", "").await;
        return record("", 0, Outcome::BadRequest);
    };
    let line_end = head.iter().position(|b| *b == b'\r').unwrap_or(head.len());
    let line = String::from_utf8_lossy(&head[..line_end]).into_owned();
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next(), parts.next(), parts.next());
    if method != Some("CONNECT") {
        reply(&mut client, "405 Method Not Allowed", "Allow: CONNECT\r\n").await;
        return record("", 0, Outcome::MethodNotAllowed);
    }
    if let Some(expected) = &shared.credential {
        let text = String::from_utf8_lossy(&head);
        let carried = text.split("\r\n").skip(1).any(|h| {
            h.split_once(':').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("proxy-authorization") && value.trim() == expected
            })
        });
        if !carried {
            reply(
                &mut client,
                "407 Proxy Authentication Required",
                "Proxy-Authenticate: Basic realm=\"kordlet\"\r\n",
            )
            .await;
            return record("", 0, Outcome::Unauthenticated);
        }
    }
    let Some((host, port)) = target
        .filter(|_| version.is_some_and(|v| v.starts_with("HTTP/1.")) && parts.next().is_none())
        .and_then(parse_authority)
    else {
        reply(&mut client, "400 Bad Request", "").await;
        return record("", 0, Outcome::BadRequest);
    };
    let Some(entry) = shared.allowlist.find(&host, port) else {
        reply(&mut client, "403 Forbidden", "").await;
        return record(&host, port, Outcome::NotAllowed);
    };
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let resolver = shared.resolver.clone();
            let name = host.clone();
            let resolved =
                tokio::time::timeout(STEP_TIMEOUT, tokio::task::spawn_blocking(move || resolver(&name, port))).await;
            match resolved {
                Ok(Ok(Ok(a))) if !a.is_empty() => a.into_iter().map(|a| SocketAddr::new(a.ip(), port)).collect(),
                _ => {
                    reply(&mut client, "502 Bad Gateway", "").await;
                    return record(&host, port, Outcome::ResolveFailed);
                }
            }
        }
    };
    if !entry.allows_private() && addrs.iter().any(|a| is_private_address(a.ip())) {
        reply(&mut client, "403 Forbidden", "").await;
        return record(&host, port, Outcome::PrivateAddress);
    }
    let upstream = tokio::time::timeout(STEP_TIMEOUT, tokio::net::TcpStream::connect(&addrs[..])).await;
    let Ok(Ok(mut upstream)) = upstream else {
        reply(&mut client, "502 Bad Gateway", "").await;
        return record(&host, port, Outcome::ConnectFailed);
    };
    let mut rec = record(&host, port, Outcome::Tunnelled);
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return rec;
    }
    if !early.is_empty() {
        if upstream.write_all(&early).await.is_err() {
            return rec;
        }
        rec.bytes_up += early.len() as u64;
    }
    if let Ok((up, down)) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
        rec.bytes_up += up;
        rec.bytes_down += down;
    }
    rec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grant::test_grant;
    use crate::policy::NetPolicy;
    use std::collections::HashMap;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MARKER: &str = "kordlet-proxy-canary-marker";

    fn loopback_listener() -> Listener {
        crate::listen::tcp("127.0.0.1:0".parse().unwrap(), NetPolicy::new()).unwrap()
    }

    /// An echo server on loopback; returns its address.
    fn echo_server() -> SocketAddr {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = s.read(&mut buf) {
                        if n == 0 || s.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    fn fake_resolver(map: HashMap<&'static str, SocketAddr>, calls: Arc<AtomicUsize>) -> Resolver {
        Arc::new(move |host: &str, _port: u16| {
            calls.fetch_add(1, Ordering::SeqCst);
            map.get(host)
                .map(|a| vec![*a])
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown"))
        })
    }

    fn connect(proxy: &ProxyHandle, request: &str) -> (TcpStream, String) {
        let mut s = TcpStream::connect(proxy.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
            head.push(b[0]);
        }
        (s, String::from_utf8_lossy(&head).into_owned())
    }

    #[test]
    fn a_tunnel_to_an_allowlisted_host_works_and_another_host_is_refused() {
        let upstream = echo_server();
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = fake_resolver(
            HashMap::from([("api.example.com", upstream), ("other.example.com", upstream)]),
            calls.clone(),
        );
        let list = Allowlist::new().with(AllowEntry::private("API.Example.com.", upstream.port()));
        let proxy = serve_with(loopback_listener(), list, &test_grant(), resolver).unwrap();

        let authority = format!("api.example.com:{}", upstream.port());
        let (mut s, head) = connect(
            &proxy,
            &format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        s.write_all(b"ping").unwrap();
        let mut back = [0u8; 4];
        s.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"ping");
        drop(s);

        let other = format!("other.example.com:{}", upstream.port());
        let (_s, head) = connect(&proxy, &format!("CONNECT {other} HTTP/1.1\r\n\r\n"));
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        // The wrong port of an allowed host is another host.
        let (_s, head) = connect(&proxy, "CONNECT api.example.com:1 HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert_eq!(
            proxy.probe_tunnel(&test_grant(), "other.example.com", 443).unwrap(),
            403
        );

        assert!(proxy.wait_records(4, Duration::from_secs(10)));
        // A host off the list is never resolved.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let records = proxy.records();
        let ok = records.iter().find(|r| r.outcome == Outcome::Tunnelled).unwrap();
        assert_eq!(
            (ok.host.as_str(), ok.bytes_up, ok.bytes_down),
            ("api.example.com", 4, 4)
        );
        assert_eq!(records.iter().filter(|r| r.outcome == Outcome::NotAllowed).count(), 3);
    }

    #[test]
    fn a_name_that_resolves_to_a_private_address_is_refused() {
        let upstream = echo_server();
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = fake_resolver(HashMap::from([("internal.example.com", upstream)]), calls);
        let list = Allowlist::new().with(AllowEntry::new("internal.example.com", upstream.port()));
        let proxy = serve_with(loopback_listener(), list, &test_grant(), resolver).unwrap();
        let (_s, head) = connect(
            &proxy,
            &format!("CONNECT internal.example.com:{} HTTP/1.1\r\n\r\n", upstream.port()),
        );
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert!(proxy.wait_records(1, Duration::from_secs(10)));
        assert_eq!(proxy.records()[0].outcome, Outcome::PrivateAddress);

        let v4 = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
        for ip in [
            v4(10, 1, 2, 3),
            v4(172, 16, 0, 1),
            v4(192, 168, 1, 1),
            v4(127, 0, 0, 1),
            v4(169, 254, 1, 1),
            v4(100, 64, 0, 1),
            v4(0, 0, 0, 0),
        ] {
            assert!(is_private_address(ip), "{ip}");
        }
        let mapped = |a, b, c, d| IpAddr::V6(Ipv4Addr::new(a, b, c, d).to_ipv6_mapped());
        for ip in [
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            mapped(10, 0, 0, 1),
            mapped(127, 0, 0, 1),
        ] {
            assert!(is_private_address(ip), "{ip}");
        }
        for ip in [
            v4(93, 184, 215, 14),
            v4(8, 8, 8, 8),
            IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111)),
        ] {
            assert!(!is_private_address(ip), "{ip}");
        }
    }

    #[test]
    fn a_session_proxy_lets_through_only_the_holder_of_its_credential() {
        assert_eq!(basic_credential("aGVsbG8"), "Basic a29yZGxldDphR1ZzYkc4");
        assert_eq!(basic_credential("ab"), "Basic a29yZGxldDphYg==");
        assert_eq!(basic_credential("abc"), "Basic a29yZGxldDphYmM=");
        for bad in ["short", "has space in it 123", &"x".repeat(129), "abcdefghijklmnop@"] {
            assert!(serve_authenticated(loopback_listener(), Allowlist::new(), &test_grant(), bad).is_err());
        }

        let upstream = echo_server();
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = fake_resolver(HashMap::from([("api.example.com", upstream)]), calls);
        let list = Allowlist::new().with(AllowEntry::private("api.example.com", upstream.port()));
        let token = "0123456789abcdef0123456789abcdef";
        let proxy = serve_inner(
            loopback_listener(),
            list.clone(),
            &test_grant(),
            resolver,
            Some(token.into()),
        )
        .unwrap();
        assert_eq!(proxy.allowlist(), &list);
        let url = proxy.url();
        assert_eq!(url, format!("http://kordlet:{token}@{}", proxy.addr()));
        assert!(
            !format!("{proxy:?}").contains(token),
            "the credential is not in the debug form"
        );

        let authority = format!("api.example.com:{}", upstream.port());
        // No credential, a wrong one, and the right one under another user are refused before the list is read.
        for auth in [
            String::new(),
            format!(
                "Proxy-Authorization: {}\r\n",
                basic_credential("ffffffffffffffffffffffffffffffff")
            ),
            "Proxy-Authorization: Basic b3RoZXI6MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=\r\n".to_string(),
        ] {
            let (_s, head) = connect(&proxy, &format!("CONNECT {authority} HTTP/1.1\r\n{auth}\r\n"));
            assert!(head.starts_with("HTTP/1.1 407"), "{head}");
            assert!(head.contains("Proxy-Authenticate: Basic"), "{head}");
        }
        // The session's own credential, in any header case, opens the tunnel.
        let (mut s, head) = connect(
            &proxy,
            &format!(
                "CONNECT {authority} HTTP/1.1\r\nproxy-authorization: {}\r\n\r\n",
                basic_credential(token)
            ),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        s.write_all(b"ping").unwrap();
        let mut back = [0u8; 4];
        s.read_exact(&mut back).unwrap();
        drop(s);
        // The canary's probe carries the credential, so an off-list host is a 403, not a 407.
        assert_eq!(
            proxy.probe_tunnel(&test_grant(), "other.example.com", 443).unwrap(),
            403
        );
        assert!(proxy.wait_records(5, Duration::from_secs(10)));
        let records = proxy.records();
        assert_eq!(
            records.iter().filter(|r| r.outcome == Outcome::Unauthenticated).count(),
            3,
            "{records:?}"
        );
        assert!(records.iter().any(|r| r.outcome == Outcome::Tunnelled));
    }

    /// Collects every log message and field value.
    struct Capture(Arc<Mutex<Vec<String>>>);

    struct Fields<'a>(&'a mut String);

    impl tracing::field::Visit for Fields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={:?}", field.name(), value));
        }
    }

    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut text = String::new();
            span.record(&mut Fields(&mut text));
            self.0.lock().unwrap().push(text);
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            let mut text = String::new();
            values.record(&mut Fields(&mut text));
            self.0.lock().unwrap().push(text);
        }
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = String::new();
            event.record(&mut Fields(&mut text));
            self.0.lock().unwrap().push(text);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn the_proxy_never_logs_a_request_line_or_a_header() {
        let upstream = echo_server();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = fake_resolver(HashMap::from([("api.example.com", upstream)]), calls);
        let list = Allowlist::new().with(AllowEntry::private("api.example.com", upstream.port()));
        let proxy = tracing::subscriber::with_default(Capture(lines.clone()), || {
            serve_with(loopback_listener(), list, &test_grant(), resolver).unwrap()
        });
        let secret_header = format!("Proxy-Authorization: Basic {MARKER}\r\nUser-Agent: {MARKER}\r\n");
        let authority = format!("api.example.com:{}", upstream.port());
        // A tunnel with secret headers and content sent before the reply.
        let (mut s, head) = connect(
            &proxy,
            &format!("CONNECT {authority} HTTP/1.1\r\n{secret_header}\r\nGET /{MARKER} HTTP/1.1\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        s.write_all(MARKER.as_bytes()).unwrap();
        let mut back = vec![0u8; MARKER.len()];
        s.read_exact(&mut back).unwrap();
        drop(s);
        // A refused tunnel, a plain request and a malformed one.
        connect(
            &proxy,
            &format!("CONNECT {MARKER}.example.org:443 HTTP/1.1\r\n{secret_header}\r\n"),
        );
        connect(&proxy, &format!("GET http://{MARKER}/ HTTP/1.1\r\n{secret_header}\r\n"));
        connect(&proxy, &format!("CONNECT /{MARKER} HTTP/1.1\r\n{secret_header}\r\n"));
        assert!(proxy.wait_records(4, Duration::from_secs(10)));
        let records = proxy.records();
        drop(proxy);
        assert!(records.iter().any(|r| r.outcome == Outcome::Tunnelled), "{records:?}");
        assert!(
            records.iter().any(|r| r.host.contains(MARKER)),
            "the record keeps the refused host"
        );

        // What the proxy's thread logged can miss lines here: under the parallel test run, `tracing` may cache another
        // test's verdict for a callsite. So every record is also logged on this thread, where the capture is certain.
        tracing::subscriber::with_default(Capture(lines.clone()), || {
            tracing::callsite::rebuild_interest_cache();
            records.iter().for_each(log);
        });
        let lines = lines.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("egress tunnel closed")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("egress tunnel refused")), "{lines:?}");
        for l in lines.iter() {
            for forbidden in [
                MARKER,
                "CONNECT",
                "GET",
                "HTTP/1.1",
                "Proxy-Authorization",
                "User-Agent",
            ] {
                assert!(!l.contains(forbidden), "log line carries `{forbidden}`: {l}");
            }
        }
    }

    #[test]
    fn under_loopback_only_a_child_cannot_connect_out_directly() {
        use kordlet_proc::sandbox::exec::{direct_command, support};
        use kordlet_proc::sandbox::profile::SandboxProfile;
        use std::ffi::OsString;

        if cfg!(windows) || std::process::Command::new("curl").arg("--version").output().is_err() {
            eprintln!("skipped: no curl or no sandbox on this platform");
            return;
        }
        // A public host: Seatbelt counts the host's own interface addresses as local, so the target must be off-host.
        let target = "http://example.com/";
        let proxy = serve(loopback_listener(), Allowlist::new(), &test_grant()).unwrap();
        // A host network filter may hold the first connection to a freshly built binary's listener for seconds.
        let _ = std::net::TcpStream::connect(proxy.addr());
        let dir = tempfile::tempdir().unwrap();
        let profile = SandboxProfile::workspace_write(dir.path(), vec![]).with_loopback_port(proxy.addr().port());
        match support(&profile) {
            Ok(e) if e.net => {}
            _ => {
                eprintln!("skipped: this machine cannot enforce LoopbackOnly");
                return;
            }
        }
        let run = |p: &SandboxProfile, script: String| -> String {
            let argv: Vec<OsString> = vec!["/bin/sh".into(), "-c".into(), script.into()];
            let out = direct_command(p, &argv)
                .unwrap()
                .current_dir(dir.path())
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("ALL_PROXY")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let direct = format!("curl -s -o /dev/null --noproxy '*' --max-time 5 {target} && echo open || echo closed");
        if run(&SandboxProfile::bypass(), direct.clone()) != "open" {
            eprintln!("skipped: the target is not reachable even without the sandbox");
            return;
        }
        assert_eq!(run(&profile, direct), "closed");
        // The proxy itself is reachable from inside, and refuses a host off the list.
        let via_proxy = format!(
            "curl -s -o /dev/null --max-time 5 -w '%{{http_connect}}' -x {} https://off-list.example.com/",
            proxy.url()
        );
        assert_eq!(run(&profile, via_proxy), "403");
    }
}
