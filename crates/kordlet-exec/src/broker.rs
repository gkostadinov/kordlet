//! The credential broker (`ARCHITECTURE.md` 5.4, P5-04). This file is a frozen safety surface (`frozen.d/`).
//!
//! The broker runs in the `fx` custody process, never as a child of a session. The controller releases a metered key
//! for one session as a `KeyLease`; the broker holds it in memory only, injects it into the session's requests,
//! enforces the lease's model allowlist and spend cap, records exact usage and rate-limit headers, and drops the key
//! when the session ends. Each session reaches the broker through its own socket in its private directory, served only
//! to a peer inside that session's process tree (`kordlet_net::ipc::PeerRule::in_tree`); no loopback TCP port is
//! opened. Nothing reusable reaches a session: the key is never in an environment, an argv or a file, and
//! [`child_env`] strips key-shaped variables from every environment the broker hands out. In v2.0 the broker serves
//! API-loop sessions only.
//!
//! [`Broker`] is the session state: pure, so the rules are tested apart from the socket.

use std::collections::BTreeMap;

/// A provider key, held in memory only: never printed, zeroed when dropped.
pub struct SecretKey(Vec<u8>);

impl SecretKey {
    pub fn new(key: &str) -> SecretKey {
        SecretKey(key.as_bytes().to_vec())
    }

    /// The key for one request header, borrowed for as long as the request is built.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey([redacted])")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            *b = 0;
        }
    }
}

/// A key released for one session.
#[derive(Debug)]
pub struct KeyLease {
    pub session_id: String,
    pub provider: String,
    pub key: SecretKey,
    /// The models the session may call.
    pub models: Vec<String>,
    pub spend_cap_usd: f64,
}

/// What a session used, exactly as the endpoint reported it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionUsage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    /// The last rate-limit headers seen.
    pub rate_limit: Vec<(String, String)>,
}

/// Why the broker refused a request.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BrokerRefusal {
    #[error("no key is leased for this session")]
    NoLease,
    #[error("the session may not call model `{0}`")]
    Model(String),
    #[error("the session's spend cap of ${cap:.2} is reached (${spent:.2} spent, ${asked:.2} more asked)")]
    SpendCap { cap: f64, spent: f64, asked: f64 },
}

#[derive(Debug)]
struct Session {
    lease: KeyLease,
    usage: SessionUsage,
}

/// The broker's sessions.
#[derive(Debug, Default)]
pub struct Broker {
    sessions: BTreeMap<String, Session>,
}

impl Broker {
    pub fn new() -> Broker {
        Broker::default()
    }

    /// Takes a lease; a second lease for the same session replaces the first key (dropping it) but keeps what the
    /// session already used, and its cap never rises above the first lease's: a re-lease is not a fresh budget.
    pub fn lease(&mut self, mut lease: KeyLease) {
        let usage = match self.sessions.remove(&lease.session_id) {
            Some(prev) => {
                lease.spend_cap_usd = lease.spend_cap_usd.min(prev.lease.spend_cap_usd);
                prev.usage
            }
            None => SessionUsage::default(),
        };
        self.sessions.insert(lease.session_id.clone(), Session { lease, usage });
    }

    /// The key for one request of `session` to `model`, if the lease allows it: the model is on the allowlist and the
    /// estimated cost stays within the cap.
    pub fn authorize(&self, session: &str, model: &str, estimated_usd: f64) -> Result<&SecretKey, BrokerRefusal> {
        let s = self.sessions.get(session).ok_or(BrokerRefusal::NoLease)?;
        if !s.lease.models.iter().any(|m| m == model) {
            return Err(BrokerRefusal::Model(model.to_string()));
        }
        if s.usage.cost_usd + estimated_usd.max(0.0) > s.lease.spend_cap_usd {
            return Err(BrokerRefusal::SpendCap {
                cap: s.lease.spend_cap_usd,
                spent: s.usage.cost_usd,
                asked: estimated_usd,
            });
        }
        Ok(&s.lease.key)
    }

    /// Records what one request used, from the endpoint's own counters and headers.
    pub fn record(
        &mut self,
        session: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
        headers: &[(String, String)],
    ) {
        if let Some(s) = self.sessions.get_mut(session) {
            s.usage.requests += 1;
            s.usage.input_tokens += input_tokens;
            s.usage.output_tokens += output_tokens;
            s.usage.cost_usd += cost_usd.max(0.0);
            let rate: Vec<(String, String)> = headers
                .iter()
                .filter(|(k, _)| k.to_ascii_lowercase().contains("ratelimit"))
                .cloned()
                .collect();
            if !rate.is_empty() {
                s.usage.rate_limit = rate;
            }
        }
    }

    /// Ends a session: its key is dropped (and zeroed) and its usage answered for the controller.
    pub fn end(&mut self, session: &str) -> Option<SessionUsage> {
        self.sessions.remove(session).map(|s| s.usage)
    }

    /// Sessions holding a key now.
    pub fn active(&self) -> usize {
        self.sessions.len()
    }
}

/// Whether an environment variable looks like it carries a credential.
pub fn key_shaped(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "AUTH"]
        .iter()
        .any(|w| n.contains(w))
}

/// The environment a session's child gets: the base without any key-shaped variable. The broker's key never enters
/// an environment.
pub fn child_env(base: &[(String, String)]) -> Vec<(String, String)> {
    base.iter().filter(|(k, _)| !key_shaped(k)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "sk-canary-0123456789";

    fn lease() -> KeyLease {
        KeyLease {
            session_id: "sess-1".into(),
            provider: "anthropic".into(),
            key: SecretKey::new(CANARY),
            models: vec!["model-a".into()],
            spend_cap_usd: 1.0,
        }
    }

    #[test]
    fn another_model_and_a_spent_cap_are_refused_and_usage_is_exact() {
        let mut b = Broker::new();
        assert_eq!(
            b.authorize("sess-1", "model-a", 0.1).unwrap_err(),
            BrokerRefusal::NoLease
        );
        b.lease(lease());
        assert_eq!(
            b.authorize("sess-1", "model-a", 0.1).unwrap().expose(),
            CANARY.as_bytes()
        );
        assert_eq!(
            b.authorize("sess-1", "model-b", 0.1).unwrap_err(),
            BrokerRefusal::Model("model-b".into())
        );
        b.record(
            "sess-1",
            100,
            20,
            0.6,
            &[("anthropic-ratelimit-requests-remaining".into(), "49".into())],
        );
        b.record("sess-1", 50, 10, 0.3, &[]);
        assert!(matches!(
            b.authorize("sess-1", "model-a", 0.2),
            Err(BrokerRefusal::SpendCap { .. })
        ));
        // A re-lease keeps the spend and cannot raise the cap.
        b.lease(KeyLease {
            spend_cap_usd: 50.0,
            ..lease()
        });
        assert!(matches!(
            b.authorize("sess-1", "model-a", 0.2),
            Err(BrokerRefusal::SpendCap { .. })
        ));
        let usage = b.end("sess-1").unwrap();
        assert_eq!((usage.requests, usage.input_tokens, usage.output_tokens), (2, 150, 30));
        assert!((usage.cost_usd - 0.9).abs() < 1e-9);
        assert_eq!(usage.rate_limit.len(), 1, "the last headers seen");
        assert_eq!(b.active(), 0);
        assert_eq!(
            b.authorize("sess-1", "model-a", 0.0).unwrap_err(),
            BrokerRefusal::NoLease,
            "the key is gone"
        );
    }

    #[test]
    fn the_key_never_shows_and_no_key_shaped_variable_reaches_a_child() {
        let b = {
            let mut b = Broker::new();
            b.lease(lease());
            b
        };
        let printed = format!("{b:?}");
        assert!(!printed.contains(CANARY), "{printed}");
        let base = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), CANARY.to_string()),
            ("GITHUB_TOKEN".to_string(), "t".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
        ];
        let env = child_env(&base);
        assert_eq!(
            env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["PATH", "HOME"]
        );
        assert!(!env.iter().any(|(_, v)| v.contains(CANARY)));
    }
}
