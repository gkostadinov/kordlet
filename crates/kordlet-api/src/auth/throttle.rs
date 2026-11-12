//! The login throttle (frozen surface F10).
//!
//! v1 (`swarmhub/auth.py:81-94`) allows 12 attempts per client address and action in any 60 seconds and keeps at most
//! 1,024 keys, refusing a new key when full. The window and the limits are ported exactly. The key differs on
//! purpose (`ARCHITECTURE.md` 10.2): v1 keys on the TCP peer, which behind a reverse proxy is the proxy for every
//! client; here it is the real client address when the peer is a declared trusted proxy.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;

use axum::extract::ConnectInfo;
use http::{Extensions, HeaderMap};
use sha2::{Digest, Sha256};

/// Attempts allowed per key in one window.
pub const MAX_ATTEMPTS: usize = 12;
/// The window, in microseconds.
pub const WINDOW_US: u64 = 60 * 1_000_000;
/// Keys kept at most.
pub const MAX_KEYS: usize = 1024;

/// Why the throttle refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Throttled(pub &'static str);

/// Sliding-window attempt counters, in memory.
#[derive(Debug, Default)]
pub struct Throttle {
    rates: Mutex<HashMap<(String, String), VecDeque<u64>>>,
}

impl Throttle {
    /// An empty throttle.
    pub fn new() -> Throttle {
        Throttle::default()
    }

    /// Records one attempt by `client` at `action` at monotonic time `now_us`, or refuses it.
    pub fn check(&self, client: &str, action: &str, now_us: u64) -> Result<(), Throttled> {
        let client: String = client.chars().take(256).collect();
        let key = (
            hex::encode(Sha256::digest(client.as_bytes())),
            action.chars().take(50).collect::<String>(),
        );
        let horizon = now_us.saturating_sub(WINDOW_US);
        let mut rates = self.rates.lock().unwrap_or_else(|p| p.into_inner());
        rates.retain(|_, stamps| stamps.back().is_some_and(|last| *last >= horizon));
        if !rates.contains_key(&key) && rates.len() >= MAX_KEYS {
            return Err(Throttled("Authentication is busy; retry later"));
        }
        let stamps = rates.entry(key).or_default();
        while stamps.front().is_some_and(|first| *first < horizon) {
            stamps.pop_front();
        }
        if stamps.len() >= MAX_ATTEMPTS {
            return Err(Throttled("Too many authentication attempts; retry later"));
        }
        stamps.push_back(now_us);
        Ok(())
    }

    /// How many keys are held (for tests and diagnostics).
    pub fn keys(&self) -> usize {
        self.rates.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

/// The address the throttle keys on.
///
/// Without a peer address (a Unix socket) it is `local`. When the TCP peer is one of `trusted` proxies, it is the
/// right-most `X-Forwarded-For` entry that is not itself a trusted proxy, so a client cannot choose its own key by
/// prepending entries; when the header is missing or unusable it is the peer.
pub fn client_address(extensions: &Extensions, headers: &HeaderMap, trusted: &[IpAddr]) -> String {
    let Some(ConnectInfo(peer)) = extensions.get::<ConnectInfo<SocketAddr>>() else {
        return "local".to_string();
    };
    let peer = peer.ip();
    if !trusted.contains(&peer) {
        return peer.to_string();
    }
    let forwarded: Vec<IpAddr> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
        .collect();
    forwarded
        .iter()
        .rev()
        .find(|ip| !trusted.contains(ip))
        .map_or_else(|| peer.to_string(), ToString::to_string)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000;

    #[test]
    fn twelve_attempts_per_window_then_refused() {
        let t = Throttle::new();
        for _ in 0..12 {
            t.check("127.0.0.1", "login", 10 * S).unwrap();
        }
        assert_eq!(
            t.check("127.0.0.1", "login", 10 * S).unwrap_err().0,
            "Too many authentication attempts; retry later"
        );
        t.check("127.0.0.2", "login", 10 * S).unwrap();
        t.check("127.0.0.1", "register", 10 * S).unwrap();
        // The window slides: after 60 s the old attempts no longer count.
        t.check("127.0.0.1", "login", 71 * S).unwrap();
    }

    #[test]
    fn key_table_is_bounded() {
        let t = Throttle::new();
        for i in 0..MAX_KEYS {
            t.check(&format!("10.0.{}.{}", i / 256, i % 256), "login", S).unwrap();
        }
        assert_eq!(t.keys(), MAX_KEYS);
        assert_eq!(
            t.check("192.0.2.1", "login", S).unwrap_err().0,
            "Authentication is busy; retry later"
        );
        // Expired keys are dropped, which makes room again.
        t.check("192.0.2.1", "login", 62 * S).unwrap();
        assert_eq!(t.keys(), 1);
    }

    #[test]
    fn client_address_uses_forwarded_for_only_behind_a_trusted_proxy() {
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();
        let mut ext = Extensions::new();
        let mut headers = HeaderMap::new();
        assert_eq!(client_address(&ext, &headers, &[proxy]), "local");
        ext.insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        headers.insert("x-forwarded-for", "198.51.100.7, 203.0.113.9".parse().unwrap());
        assert_eq!(client_address(&ext, &headers, &[]), "127.0.0.1");
        assert_eq!(client_address(&ext, &headers, &[proxy]), "203.0.113.9");
        let inner: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(client_address(&ext, &headers, &[proxy, inner]), "198.51.100.7");
        headers.insert("x-forwarded-for", "garbage".parse().unwrap());
        assert_eq!(client_address(&ext, &headers, &[proxy]), "127.0.0.1");
    }
}
