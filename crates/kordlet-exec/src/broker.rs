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

/// One session's model turns, carried by the broker: the session sends a turn's body without any credential over its
/// own socket ([`crate::apiloop::transport::BrokeredModel`]), and the broker checks it against the session's lease
/// (the model on its allowlist, the spend so far within its cap), attaches the key in the wire's header for as long as
/// the request is built, sends it to the provider, records what the provider says the turn used, and answers the
/// provider's JSON. The key is never in an answer, an error or a log line.
pub struct TurnService {
    broker: std::sync::Arc<std::sync::Mutex<Broker>>,
    session: String,
    provider: crate::apiloop::transport::HttpModel,
}

impl TurnService {
    /// The service of `session`, sending to `provider` (its address, wire and bounds; its `key_file` is not read: the
    /// key comes from the lease).
    pub fn new(
        broker: std::sync::Arc<std::sync::Mutex<Broker>>,
        session: &str,
        provider: crate::apiloop::transport::HttpModel,
    ) -> TurnService {
        TurnService {
            broker,
            session: session.to_string(),
            provider,
        }
    }

    /// Answers one turn request `{"session", "body"}`: `{"ok": true, "response": <the provider's JSON>}`, or
    /// `{"ok": false, "error": <why>}`. A request for another session than the one this socket serves is refused.
    pub fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        match self.turn(req) {
            Ok(response) => serde_json::json!({"ok": true, "response": response}),
            Err(error) => serde_json::json!({"ok": false, "error": error}),
        }
    }

    fn turn(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        if req.get("session").and_then(serde_json::Value::as_str) != Some(self.session.as_str()) {
            return Err("this socket serves another session".into());
        }
        let body = req
            .get("body")
            .filter(|b| b.is_object())
            .ok_or("the turn has no body")?;
        let model = body
            .get("model")
            .and_then(serde_json::Value::as_str)
            .ok_or("the turn names no model")?;
        let request = {
            let broker = self.broker.lock().unwrap_or_else(|p| p.into_inner());
            let key = broker
                .authorize(&self.session, model, 0.0)
                .map_err(|refusal| refusal.to_string())?;
            let key = std::str::from_utf8(key.expose()).map_err(|_| "the leased key is not text".to_string())?;
            self.provider.request_with_key(body, Some(key))?
        };
        let response = self.provider.send_blocking(request)?;
        let wire = self.provider.provider().wire;
        let usage = crate::apiloop::transport::usage_of(wire, &response).unwrap_or_default();
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).record(
            &self.session,
            usage.input_tokens,
            usage.output_tokens,
            usage.cost_usd.unwrap_or(0.0),
            &[],
        );
        Ok(response)
    }
}

/// Serves one session's turns on `listener` (the socket in the session's private directory) to peers `rule` admits
/// (`kordlet_net::ipc::PeerRule::in_tree` of the session's process tree in the `fx` process), until the listener's
/// stopper is used.
pub fn serve_session(
    listener: kordlet_net::ipc::LocalListener,
    rule: kordlet_net::ipc::PeerRule,
    service: TurnService,
) {
    kordlet_net::ipc::serve(
        listener,
        rule,
        move |_peer: &kordlet_proc::PeerCred, req: serde_json::Value| service.handle(&req),
    );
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

    /// A broker serving one session's turns to an OpenAI-wire provider faked by the forge, which answers each turn
    /// with a `finish` call costing $0.004. The session's lease allows `small` up to `cap` dollars.
    struct Served {
        _dir: tempfile::TempDir,
        server: kordlet_testkit::fake_endpoint::ForgeServer,
        broker: std::sync::Arc<std::sync::Mutex<Broker>>,
        endpoint: kordlet_net::ipc::Endpoint,
        stopper: kordlet_net::ipc::Stopper,
    }

    fn served(cap: f64) -> Served {
        let dir = tempfile::tempdir().unwrap();
        let answer = serde_json::json!({"status": 200, "body": {
            "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "finish", "arguments": "{\"summary\": \"ok\"}"}}]}}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 5, "cost": 0.004}}});
        let server = kordlet_testkit::fake_endpoint::ForgeServer::start(
            &dir.path().join("forge"),
            &serde_json::json!({"script": [{"match": "POST /v1/chat/completions", "responses": vec![answer; 8]}]}),
        )
        .unwrap();
        let section: toml::Table = toml::from_str(&format!(
            "[p]\npreset = \"openai-compatible\"\nendpoint = \"{}\"\nmodel = \"small\"\ncost_basis = \"metered\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 20\nloopback_unauthenticated = true\n",
            server.url()
        ))
        .unwrap();
        let providers =
            crate::apiloop::transport::ApiProviders::from_section(Some(&serde_json::to_value(section).unwrap()))
                .unwrap();
        let provider = crate::apiloop::transport::HttpModel::new(
            providers.get("p").unwrap().clone(),
            kordlet_testkit::sut::test_grant(),
            None,
        )
        .unwrap();
        let broker = std::sync::Arc::new(std::sync::Mutex::new(Broker::new()));
        broker.lock().unwrap().lease(KeyLease {
            session_id: "sess-1".into(),
            provider: "p".into(),
            key: SecretKey::new(CANARY),
            models: vec!["small".into()],
            spend_cap_usd: cap,
        });
        let private = dir.path().join("session");
        kordlet_proc::private_dir(&private).unwrap();
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(&private, "turns");
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let service = TurnService::new(broker.clone(), "sess-1", provider);
        std::thread::spawn(move || serve_session(listener, kordlet_net::ipc::PeerRule::same_user(), service));
        Served {
            _dir: dir,
            server,
            broker,
            endpoint,
            stopper,
        }
    }

    fn session(s: &Served, id: &str, model: &str) -> crate::apiloop::transport::BrokeredModel {
        crate::apiloop::transport::BrokeredModel {
            session: id.into(),
            wire: crate::apiloop::transport::Wire::OpenAi,
            model: model.into(),
            max_tokens: 100,
            endpoint: s.endpoint.clone(),
            timeout: std::time::Duration::from_secs(20),
        }
    }

    fn turn(model: &crate::apiloop::transport::BrokeredModel) -> Result<String, String> {
        let messages = [crate::apiloop::engine::Message::User("change it".into())];
        model
            .turn("sys", &messages, crate::apiloop::transport::Tools::Loop(&[]))
            .map(|(turn, _)| turn.tool_calls[0].name.clone())
    }

    /// Every file under `dir` that holds `needle`.
    fn files_holding(dir: &std::path::Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_holding(&path, needle));
            } else if std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)) {
                found.push(path);
            }
        }
        found
    }

    // A session's turns reach the provider only through the broker: the session names the model and its socket,
    // never a key, a key file or the provider's address; the broker answers the provider's turn and records exactly
    // what the provider reported. The key is in no file, no environment variable and no answer.
    #[test]
    fn a_sessions_turns_go_through_the_broker_and_the_session_holds_no_key() {
        let s = served(1.0);
        let model = session(&s, "sess-1", "small");
        assert_eq!(turn(&model).unwrap(), "finish");
        assert_eq!(turn(&model).unwrap(), "finish");
        let requests = s.server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["model"], "small");
        assert!(
            !requests[0].body.to_string().contains(CANARY),
            "the key is a header, never in the body"
        );
        assert!(!format!("{model:?}").contains(CANARY));
        assert!(files_holding(s._dir.path(), CANARY.as_bytes()).is_empty());
        assert!(!std::env::vars().any(|(_, v)| v.contains(CANARY)));
        let usage = s.broker.lock().unwrap().end("sess-1").unwrap();
        assert_eq!((usage.requests, usage.input_tokens, usage.output_tokens), (2, 40, 10));
        assert!((usage.cost_usd - 0.008).abs() < 1e-9);
        // The session has ended: its key is gone, and the next turn is refused before anything is sent.
        let ended = turn(&model).unwrap_err();
        assert!(ended.contains("no key is leased"), "{ended}");
        assert_eq!(s.server.requests().len(), 2);
        s.stopper.stop();
    }

    // The broker refuses before anything is sent: a model the lease does not allow, a turn past the spend cap, and
    // a turn for another session on this session's socket. No refusal names the key.
    #[test]
    fn another_model_a_spent_cap_and_another_session_are_refused_before_sending() {
        let s = served(0.005);
        let other = turn(&session(&s, "sess-1", "big")).unwrap_err();
        assert!(other.contains("may not call model `big`"), "{other}");
        let stranger = turn(&session(&s, "sess-2", "small")).unwrap_err();
        assert!(stranger.contains("another session"), "{stranger}");
        assert!(s.server.requests().is_empty(), "nothing was sent");
        let model = session(&s, "sess-1", "small");
        assert_eq!(turn(&model).unwrap(), "finish");
        assert_eq!(
            turn(&model).unwrap(),
            "finish",
            "$0.004 spent of $0.005: still within the cap"
        );
        let capped = turn(&model).unwrap_err();
        assert!(capped.contains("spend cap"), "{capped}");
        assert_eq!(s.server.requests().len(), 2);
        for e in [other, stranger, capped] {
            assert!(!e.contains(CANARY));
        }
        s.stopper.stop();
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
