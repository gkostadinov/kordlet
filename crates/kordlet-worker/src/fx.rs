//! The `fx` process: custody of signing keys and credentials, away from agent sessions (`ARCHITECTURE.md` 5.4, 8.5,
//! P8-02).
//!
//! `kordlet fx --config <file>` reads the custody directory layout (intent records, receipts), the controller's
//! permit public key and the epoch, opens the intent store (0700) and reports that it is ready. Effects are performed
//! by `kordlet_targets::effects::executor::perform`, each on a permit checked here; the serving loop over the local IPC
//! of `kordlet_net::ipc` (one peer: the worker) arrives with the drivers that use it. Target and publication
//! credentials stay in slots only this process reads.
//!
//! The credential broker's sessions live here too ([`BrokerHost`]): `fx`, the controller and the eval role run as one
//! dedicated OS user on the controller's host, and the controller opens, relays and ends brokered sessions through
//! the control service ([`FxControl`], served to the controller process itself only) with sealed `KeyLease` frames.
//! A worker's session sends its turns up its worker channel; the key never leaves this host.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kordlet_net::LiveGrant;

/// The custody configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct FxConfig {
    pub intent_dir: PathBuf,
    pub receipts_dir: PathBuf,
    /// The controller's permit public key, 64 hex characters.
    pub permit_key: String,
    pub epoch: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    intent_dir: PathBuf,
    receipts_dir: PathBuf,
    permit_key: String,
    epoch: u64,
}

/// Parses the configuration: absolute directories and a well-formed key.
pub fn parse_config(text: &str) -> Result<FxConfig, String> {
    let raw: Raw = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if !raw.intent_dir.is_absolute() || !raw.receipts_dir.is_absolute() {
        return Err("the custody directories are absolute paths".into());
    }
    if kordlet_secrets::sign::PublicKey::from_hex(&raw.permit_key).is_none() {
        return Err("permit_key is not a public key".into());
    }
    Ok(FxConfig {
        intent_dir: raw.intent_dir,
        receipts_dir: raw.receipts_dir,
        permit_key: raw.permit_key,
        epoch: raw.epoch,
    })
}

/// Runs the `fx` process with a grant issued by the binary.
pub fn run(grant: LiveGrant, config: &Path) -> ExitCode {
    let _ = grant.reason();
    let parsed = match std::fs::read_to_string(config)
        .map_err(|e| format!("{:?}", e.kind()))
        .and_then(|t| parse_config(&t))
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kordlet fx: bad configuration: {e}");
            return ExitCode::FAILURE;
        }
    };
    match kordlet_targets::effects::intent::IntentStore::open(&parsed.intent_dir) {
        Ok(_) => {
            println!("{}", serde_json::json!({"custody": "ready", "epoch": parsed.epoch}));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kordlet fx: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The broker's sessions in the `fx` process (P5-04). `fx`, the controller and the eval role run as one dedicated OS
/// user on the controller's host, and a brokered session's turns are relayed by the controller: a worker's session
/// sends a turn up its authenticated worker channel (bound to the attempt's lease token), the controller hands it to
/// `fx` over the control socket, and `fx` attaches the key, enforces the lease, calls the provider and answers. The key
/// never leaves this host, and a worker needs no egress to the provider for brokered turns. A session ends when the
/// controller ends it, and on its own once its lease has expired ([`BrokerHost::reap`]).
pub struct BrokerHost {
    broker: std::sync::Arc<std::sync::Mutex<kordlet_exec::broker::Broker>>,
    sessions: std::collections::BTreeMap<String, OpenSession>,
}

struct OpenSession {
    service: std::sync::Arc<kordlet_exec::broker::TurnService>,
    /// The attempt the lease was issued for: only its turns are carried.
    attempt: kordlet_types::link::AttemptRef,
    expires_at_us: i64,
}

/// Why a session was not opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("a session id is 1 to 64 letters, digits, `-` or `_`")]
    BadSession,
    #[error("the session is already open")]
    AlreadyOpen,
    #[error("the broker refused the lease: {0}")]
    Refused(#[from] kordlet_exec::broker::BrokerRefusal),
}

impl Default for BrokerHost {
    fn default() -> Self {
        BrokerHost::new()
    }
}

impl BrokerHost {
    pub fn new() -> BrokerHost {
        BrokerHost {
            broker: Default::default(),
            sessions: Default::default(),
        }
    }

    /// Takes `lease` for `attempt` and opens its session, sending its turns to `provider`. A lease the broker refuses
    /// (no price, a cap that is not a number) or one for another provider than `provider` opens nothing and keeps no
    /// key.
    pub fn open(
        &mut self,
        lease: kordlet_exec::broker::KeyLease,
        provider: kordlet_exec::apiloop::transport::HttpModel,
        attempt: kordlet_types::link::AttemptRef,
    ) -> Result<(), OpenError> {
        let id = lease.session_id.clone();
        let safe =
            !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !safe {
            return Err(OpenError::BadSession);
        }
        if self.sessions.contains_key(&id) {
            return Err(OpenError::AlreadyOpen);
        }
        let expires_at_us = lease.expires_at_us;
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).lease(lease)?;
        match kordlet_exec::broker::TurnService::new(self.broker.clone(), &id, provider) {
            Ok(service) => {
                self.sessions.insert(
                    id,
                    OpenSession {
                        service: std::sync::Arc::new(service),
                        attempt,
                        expires_at_us,
                    },
                );
                Ok(())
            }
            Err(e) => {
                self.broker.lock().unwrap_or_else(|p| p.into_inner()).end(&id);
                Err(e.into())
            }
        }
    }

    /// The service carrying `session`'s turns for `attempt`; `None` for a session that is not open or was opened for
    /// another attempt.
    fn service(
        &self,
        session: &str,
        attempt: &kordlet_types::link::AttemptRef,
    ) -> Option<std::sync::Arc<kordlet_exec::broker::TurnService>> {
        self.sessions
            .get(session)
            .filter(|s| &s.attempt == attempt)
            .map(|s| s.service.clone())
    }

    /// Ends a session: its key is dropped and what it used is answered for the controller. `None` for a session that
    /// is not open.
    pub fn end(&mut self, session: &str) -> Option<kordlet_exec::broker::SessionUsage> {
        self.sessions.remove(session)?;
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).end(session)
    }

    /// Ends every session whose lease has expired at `now_us`, answering each one's usage.
    pub fn reap(&mut self, now_us: i64) -> Vec<(String, kordlet_exec::broker::SessionUsage)> {
        let done: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| now_us >= s.expires_at_us)
            .map(|(id, _)| id.clone())
            .collect();
        done.into_iter()
            .filter_map(|id| self.end(&id).map(|usage| (id, usage)))
            .collect()
    }

    /// Sessions open now.
    pub fn active(&self) -> usize {
        self.sessions.len()
    }
}

/// Opens a sealed key lease from the controller (`kordlet_types::link::KeyLease`): the provider key and the lease's
/// terms (session, provider, slot, models, cap, price, expiry), sealed to this `fx` process. An implementation answers
/// the lease only for the frame it was sealed with: the frame's attempt, slot and expiry are bound into the seal.
pub trait Unseal: Send + Sync {
    fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String>;
}

/// Where `fx` sends one provider's turns, and the custody slot that provider's key comes from: a lease for the
/// provider must carry a key of that slot.
pub struct ProviderRoute {
    pub model: kordlet_exec::apiloop::transport::HttpModel,
    pub slot: String,
}

/// The route of a provider `fx` sends to, by the provider id a lease names; `None` for one it does not know.
pub type ProviderModels = Box<dyn Fn(&str) -> Option<ProviderRoute> + Send + Sync>;

/// How often the control service ends sessions whose lease has expired.
pub const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// The `fx` control service the controller opens, carries and ends broker sessions through (P5-04): served to the
/// controller process itself only, by user and exact process ([`serve_control`]). Requests:
///
/// - `{"op": "open", "lease": <KeyLease frame>}` unseals the frame and opens its session: `{"ok": true, "session"}`.
///   An expired frame, a frame opened before (even if its session has ended), a seal that does not open, a lease whose
///   slot or expiry is not the frame's, a provider `fx` does not send to or whose key is of another slot, and a lease
///   the broker refuses open nothing.
/// - `{"op": "turn", "session", "attempt": {"step_id", "attempt"}, "body"}` carries one turn of the session opened for
///   that attempt: the broker's answer (`{"ok": true, "response"}` or `{"ok": false, "error"}`) with the session's
///   `usage` so far.
/// - `{"op": "end", "session"}` ends it: `{"ok": true, "usage": {"requests", "input_tokens", "output_tokens",
///   "cost_usd"}}`. A session that ended on its own (its lease expired) is answered from what the sweep kept.
///
/// Every refusal is `{"ok": false, "error"}`; no answer or error carries the key.
pub struct FxControl {
    host: std::sync::Mutex<BrokerHost>,
    unseal: Box<dyn Unseal>,
    models: ProviderModels,
    controller: std::sync::Mutex<kordlet_proc::tree::ProcIdentity>,
    /// SHA-256 of each opened frame's attempt, slot and expiry, kept until the frame expires.
    used: std::sync::Mutex<std::collections::BTreeMap<[u8; 32], i64>>,
    /// The usage of sessions that ended on their own, until the controller ends them.
    reaped: std::sync::Mutex<std::collections::BTreeMap<String, kordlet_exec::broker::SessionUsage>>,
}

fn usage_json(usage: &kordlet_exec::broker::SessionUsage) -> serde_json::Value {
    serde_json::json!({"ok": true, "usage": kordlet_exec::broker::usage_json(usage)})
}

impl FxControl {
    /// The control service of `host` for the controller process `controller`.
    pub fn new(
        host: BrokerHost,
        unseal: Box<dyn Unseal>,
        models: ProviderModels,
        controller: kordlet_proc::tree::ProcIdentity,
    ) -> FxControl {
        FxControl {
            host: std::sync::Mutex::new(host),
            unseal,
            models,
            controller: std::sync::Mutex::new(controller),
            used: Default::default(),
            reaped: Default::default(),
        }
    }

    /// The controller process served now.
    pub fn controller(&self) -> kordlet_proc::tree::ProcIdentity {
        *self.controller.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Serves a restarted controller process instead (the supervisor that started it says which); it takes over the
    /// sessions its predecessor opened.
    pub fn rebind_controller(&self, controller: kordlet_proc::tree::ProcIdentity) {
        *self.controller.lock().unwrap_or_else(|p| p.into_inner()) = controller;
    }

    /// Ends the sessions whose lease has expired at `now_us`, keeping their usage for the controller's `end`.
    pub fn sweep(&self, now_us: i64) {
        let done = self.host.lock().unwrap_or_else(|p| p.into_inner()).reap(now_us);
        self.reaped.lock().unwrap_or_else(|p| p.into_inner()).extend(done);
    }

    /// Answers one control request from `peer` (the socket's rule admitted only the controller process).
    pub fn handle(&self, peer: &kordlet_proc::PeerCred, req: &serde_json::Value) -> serde_json::Value {
        // The controller by identity (pid and birth time), as this process's own user: a later process that reused
        // its pid is not it.
        let controller = self.controller();
        let answer = if peer.uid != kordlet_proc::peer::current_uid()
            || kordlet_proc::tree::identity(peer.pid) != Some(controller)
        {
            Err("only the controller process is served".to_string())
        } else {
            match req.get("op").and_then(serde_json::Value::as_str) {
                Some("open") => self.open(req),
                Some("turn") => self.turn(req),
                Some("end") => self.end(req),
                _ => Err("the request names no operation `fx` knows".to_string()),
            }
        };
        answer.unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error}))
    }

    fn open(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        use sha2::Digest as _;
        let frame: kordlet_types::link::KeyLease = req
            .get("lease")
            .cloned()
            .and_then(|f| serde_json::from_value(f).ok())
            .ok_or("the request carries no key lease")?;
        let now = kordlet_proc::clock::wall_us().0;
        if frame.expires_at_us <= now {
            return Err("the key lease has expired".into());
        }
        let id: [u8; 32] = sha2::Sha256::digest(kordlet_secrets::seal::lease_aad(
            &frame.attempt,
            &frame.slot,
            frame.expires_at_us,
        ))
        .into();
        let mut used = self.used.lock().unwrap_or_else(|p| p.into_inner());
        used.retain(|_, expires| *expires > now);
        if used.contains_key(&id) {
            return Err("the key lease was used already".into());
        }
        let lease = self
            .unseal
            .unseal(&frame)
            .map_err(|_| "the key lease does not open".to_string())?;
        // The frame is spent once it opened, whatever follows: a second open never leases its key again.
        used.insert(id, frame.expires_at_us);
        drop(used);
        if lease.slot != frame.slot || lease.expires_at_us != frame.expires_at_us {
            return Err("the lease's slot or expiry is not its frame's".into());
        }
        let route = (self.models)(&lease.provider).ok_or("the lease names a provider `fx` does not send to")?;
        if route.slot != lease.slot {
            return Err("the lease's key is of another slot than its provider's".into());
        }
        let session = lease.session_id.clone();
        self.host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(lease, route.model, frame.attempt)
            .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({"ok": true, "session": session}))
    }

    fn turn(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let session = req
            .get("session")
            .and_then(serde_json::Value::as_str)
            .ok_or("the request names no session")?;
        let attempt: kordlet_types::link::AttemptRef = req
            .get("attempt")
            .cloned()
            .and_then(|a| serde_json::from_value(a).ok())
            .ok_or("the request names no attempt")?;
        // The lock is not held while the provider answers: the service is the session's own.
        let service = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .service(session, &attempt)
            .ok_or("no session is open for this attempt")?;
        let body = req.get("body").cloned().unwrap_or(serde_json::Value::Null);
        let mut answer = service.handle(&serde_json::json!({"session": session, "body": body}));
        if let Some(usage) = service.usage() {
            answer["usage"] = kordlet_exec::broker::usage_json(&usage);
        }
        Ok(answer)
    }

    fn end(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let session = req
            .get("session")
            .and_then(serde_json::Value::as_str)
            .ok_or("the request names no session")?;
        if let Some(usage) = self.host.lock().unwrap_or_else(|p| p.into_inner()).end(session) {
            return Ok(usage_json(&usage));
        }
        let usage = self
            .reaped
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session)
            .ok_or("the session is not open")?;
        Ok(usage_json(&usage))
    }
}

/// [`Unseal`] with `fx`'s static X25519 key from the custody store (`kordlet_secrets::seal`): a frame opens only with
/// that key, only for its own attempt, slot and expiry, only before it expires, and only once. A frame already opened
/// is refused until it expires (a replay would otherwise lease the same key again with a fresh budget after its
/// session ended); `fx` keeps that memory while it runs, and a restart ends every session it held.
pub struct SealedLeases {
    key: kordlet_secrets::seal::OpenKey,
    /// SHA-256 of each opened frame's attempt, slot and expiry (its associated data), with its expiry.
    opened: std::sync::Mutex<std::collections::BTreeMap<[u8; 32], i64>>,
    now_us: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl SealedLeases {
    /// Frames sealed to `key`, checked against the wall clock.
    pub fn new(key: kordlet_secrets::seal::OpenKey) -> SealedLeases {
        SealedLeases::with_clock(key, Box::new(|| kordlet_proc::clock::wall_us().0))
    }

    /// [`SealedLeases::new`] with the clock `now_us` (microseconds since the epoch).
    pub fn with_clock(key: kordlet_secrets::seal::OpenKey, now_us: Box<dyn Fn() -> i64 + Send + Sync>) -> SealedLeases {
        SealedLeases {
            key,
            opened: Default::default(),
            now_us,
        }
    }
}

impl Unseal for SealedLeases {
    fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String> {
        use sha2::Digest as _;
        let now = (self.now_us)();
        let aad = kordlet_secrets::seal::lease_aad(&frame.attempt, &frame.slot, frame.expires_at_us);
        let digest: [u8; 32] = sha2::Sha256::digest(&aad).into();
        let mut opened = self.opened.lock().unwrap_or_else(|p| p.into_inner());
        opened.retain(|_, expires| *expires > now);
        if opened.contains_key(&digest) {
            return Err("the key lease was opened already".into());
        }
        let terms = kordlet_secrets::seal::open_lease(&self.key, frame, now).map_err(|e| e.to_string())?;
        let lease = kordlet_exec::broker::lease_from_terms(&terms)?;
        opened.insert(digest, frame.expires_at_us);
        Ok(lease)
    }
}

/// Serves `control` on `listener` (a private socket, 0700, of `fx`'s own user) until its stopper is used, to the
/// controller process only: this process's user and the controller's exact process, so no other process of that user
/// is served, and every other user is refused before its request is read. Sessions whose lease has expired are ended
/// every [`SWEEP_EVERY`] while it serves. After [`FxControl::rebind_controller`] the caller stops the listener and
/// serves `control` again, so the new rule names the restarted controller.
pub fn serve_control(
    listener: kordlet_net::ipc::LocalListener,
    control: std::sync::Arc<FxControl>,
) -> std::io::Result<()> {
    let serving = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (sweeping, still) = (std::sync::Arc::downgrade(&control), serving.clone());
    std::thread::Builder::new()
        .name("kordlet-fx-sweep".into())
        .spawn(move || {
            while still.load(std::sync::atomic::Ordering::SeqCst)
                && let Some(control) = sweeping.upgrade()
            {
                control.sweep(kordlet_proc::clock::wall_us().0);
                drop(control);
                std::thread::sleep(SWEEP_EVERY);
            }
        })?;
    let rule = kordlet_net::ipc::PeerRule::process_of(kordlet_proc::peer::current_uid(), control.controller());
    kordlet_net::ipc::serve(
        listener,
        rule,
        move |peer: &kordlet_proc::PeerCred, req: serde_json::Value| control.handle(peer, &req),
    );
    serving.store(false, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_custody_configuration_is_strict() {
        let key = kordlet_secrets::sign::Signer::from_seed(&[3; 32]).public_key().to_hex();
        let ok = format!(
            "intent_dir = \"/var/kordlet/fx/intents\"\nreceipts_dir = \"/var/kordlet/fx/receipts\"\npermit_key = \"{key}\"\nepoch = 1\n"
        );
        assert_eq!(parse_config(&ok).unwrap().epoch, 1);
        assert!(parse_config(&ok.replace("/var/kordlet/fx/intents", "intents")).is_err());
        assert!(parse_config(&ok.replace(&key, "nothex")).is_err());
        assert!(parse_config(&format!("{ok}extra = 1\n")).is_err());
    }

    const CANARY: &str = "sk-fx-canary-0123456789";

    /// The forge as an OpenAI-wire provider answering every turn with a `finish` call, and the broker's model of it.
    fn provider(
        dir: &Path,
    ) -> (
        kordlet_testkit::fake_endpoint::ForgeServer,
        kordlet_exec::apiloop::transport::HttpModel,
    ) {
        let answer = serde_json::json!({"status": 200, "body": {
            "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "finish", "arguments": "{\"summary\": \"ok\"}"}}]}}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3}}});
        let server = kordlet_testkit::fake_endpoint::ForgeServer::start(
            &dir.join("forge"),
            &serde_json::json!({"script": [{"match": "POST /v1/chat/completions", "responses": vec![answer; 8]}]}),
        )
        .unwrap();
        let model = http_model(&server.url());
        (server, model)
    }

    /// The broker's model of provider `p` at `url`.
    fn http_model(url: &str) -> kordlet_exec::apiloop::transport::HttpModel {
        let section: toml::Table = toml::from_str(&format!(
            "[p]\npreset = \"openai-compatible\"\nendpoint = \"{}\"\nmodel = \"small\"\ncost_basis = \"metered\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 20\nloopback_unauthenticated = true\n",
            url
        ))
        .unwrap();
        let providers =
            kordlet_exec::apiloop::transport::ApiProviders::from_section(Some(&serde_json::to_value(section).unwrap()))
                .unwrap();
        kordlet_exec::apiloop::transport::HttpModel::new(
            providers.get("p").unwrap().clone(),
            kordlet_testkit::sut::test_grant(),
            None,
        )
        .unwrap()
    }

    fn lease(session: &str) -> kordlet_exec::broker::KeyLease {
        kordlet_exec::broker::KeyLease {
            session_id: session.into(),
            provider: "p".into(),
            key: kordlet_exec::broker::SecretKey::new(CANARY),
            models: vec!["small".into()],
            spend_cap_usd: 1.0,
            price: Some(kordlet_exec::broker::Price {
                usd_per_mtok_in: 0.1,
                usd_per_mtok_out: 0.2,
            }),
            slot: "metered/p".into(),
            expires_at_us: kordlet_proc::clock::wall_us().0 + 3_600_000_000,
        }
    }

    fn attempt(n: i64) -> kordlet_types::link::AttemptRef {
        kordlet_types::link::AttemptRef {
            step_id: "job-1".into(),
            attempt: n,
        }
    }

    /// A turn's body as a session builds it.
    fn body() -> serde_json::Value {
        serde_json::json!({"model": "small", "max_tokens": 100, "messages": [{"role": "user", "content": "change it"}]})
    }

    /// A child process speaking the local IPC frame (a big-endian length, then JSON) to the socket given first, with
    /// the request given second; it prints the answer, or `refused` when the server closed without one. It stands in
    /// for any other process of the same user (an agent, or a session process).
    const CLIENT: &str = r#"
import json, socket, struct, sys
def exact(s, n):
    data = b""
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            return None
        data += chunk
    return data
try:
    s = socket.socket(socket.AF_UNIX)
    s.connect(sys.argv[1])
    body = sys.argv[2].encode()
    s.sendall(struct.pack(">I", len(body)) + body)
    head = exact(s, 4)
    out = exact(s, struct.unpack(">I", head)[0]) if head else None
    print(out.decode() if out else "refused")
except OSError:
    print("refused")
"#;

    /// What another process of this user gets when it sends `req` to `endpoint`: `None` when it was refused.
    fn from_another_process(
        endpoint: &kordlet_net::ipc::Endpoint,
        req: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let kordlet_net::ipc::Endpoint::Unix(path) = endpoint else {
            unreachable!()
        };
        let out = std::process::Command::new("python3")
            .args(["-I", "-c", CLIENT, &path.display().to_string(), &req.to_string()])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (text != "refused").then(|| serde_json::from_str(&text).unwrap())
    }

    fn me() -> kordlet_proc::tree::ProcIdentity {
        kordlet_proc::tree::current().unwrap()
    }

    // A session is opened for one attempt and carries only that attempt's turns, to its own session; ending it drops
    // its key and answers what it used. A lease without a price, or for another provider than the session's, opens
    // nothing and keeps no key.
    #[test]
    fn a_session_carries_its_attempts_turns_and_ending_it_drops_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let (server, model) = provider(dir.path());
        let mut host = BrokerHost::new();
        host.open(lease("sess-a"), model, attempt(1)).unwrap();
        let service = host.service("sess-a", &attempt(1)).unwrap();
        let answer = service.handle(&serde_json::json!({"session": "sess-a", "body": body()}));
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(host.service("sess-a", &attempt(2)).is_none(), "another attempt");
        assert!(host.service("sess-b", &attempt(1)).is_none(), "another session");
        assert!(matches!(
            host.open(lease("sess-a"), provider(&dir.path().join("c")).1, attempt(1)),
            Err(OpenError::AlreadyOpen)
        ));
        assert!(matches!(
            host.open(lease("../escape"), provider(&dir.path().join("d")).1, attempt(1)),
            Err(OpenError::BadSession)
        ));
        let unpriced = kordlet_exec::broker::KeyLease {
            price: None,
            ..lease("sess-c")
        };
        let elsewhere = kordlet_exec::broker::KeyLease {
            provider: "q".into(),
            ..lease("sess-d")
        };
        for refused in [unpriced, elsewhere] {
            assert!(matches!(
                host.open(refused, provider(&dir.path().join("e")).1, attempt(1)),
                Err(OpenError::Refused(_))
            ));
        }
        assert_eq!(host.active(), 1);
        let usage = host.end("sess-a").unwrap();
        assert_eq!((usage.requests, usage.input_tokens, usage.output_tokens), (1, 7, 3));
        let after = service.handle(&serde_json::json!({"session": "sess-a", "body": body()}));
        assert!(after["error"].as_str().unwrap().contains("no key is leased"), "{after}");
        assert_eq!(host.active(), 0);
        assert_eq!(server.requests().len(), 1);
    }

    // A session ends on its own once its lease has expired; one whose lease holds stays.
    #[test]
    fn a_session_whose_lease_expired_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = BrokerHost::new();
        let now = kordlet_proc::clock::wall_us().0;
        let short = kordlet_exec::broker::KeyLease {
            expires_at_us: now + 60_000_000,
            ..lease("sess-a")
        };
        host.open(short, provider(dir.path()).1, attempt(1)).unwrap();
        host.open(lease("sess-b"), provider(&dir.path().join("b")).1, attempt(2))
            .unwrap();
        assert!(host.reap(now).is_empty());
        let reaped = host.reap(now + 120_000_000);
        assert_eq!(reaped.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["sess-a"]);
        assert_eq!(host.active(), 1);
    }

    /// A stand-in seal: `sealed` is `<session>/<provider>`; it opens any `metered/` slot into a lease of that slot,
    /// expiring with its frame.
    struct TestSeal;

    impl Unseal for TestSeal {
        fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String> {
            if !frame.slot.starts_with("metered/") {
                return Err("sealed for another slot".into());
            }
            let (session, provider) = frame.sealed.split_once('/').ok_or("not sealed")?;
            Ok(kordlet_exec::broker::KeyLease {
                provider: provider.into(),
                slot: frame.slot.clone(),
                expires_at_us: frame.expires_at_us,
                ..lease(session)
            })
        }
    }

    /// A lease frame for `sealed` of attempt `n`, expiring `in_s` seconds from now.
    fn frame_of(sealed: &str, n: i64, in_s: i64) -> serde_json::Value {
        serde_json::to_value(kordlet_types::link::KeyLease {
            attempt: attempt(n),
            slot: "metered/p".into(),
            sealed: sealed.into(),
            expires_at_us: kordlet_proc::clock::wall_us().0 + in_s * 1_000_000,
        })
        .unwrap()
    }

    struct Control {
        endpoint: kordlet_net::ipc::Endpoint,
        stopper: kordlet_net::ipc::Stopper,
        control: std::sync::Arc<FxControl>,
    }

    impl Control {
        fn call(&self, req: &serde_json::Value) -> serde_json::Value {
            kordlet_net::ipc::call_within(&self.endpoint, req, std::time::Duration::from_secs(30)).unwrap()
        }

        fn open(&self, lease: serde_json::Value) -> serde_json::Value {
            self.call(&serde_json::json!({"op": "open", "lease": lease}))
        }

        fn turn(&self, session: &str, n: i64) -> serde_json::Value {
            self.call(&serde_json::json!({"op": "turn", "session": session, "attempt": attempt(n), "body": body()}))
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            self.stopper.stop();
        }
    }

    /// `fx`'s control service for this test process as the controller, sending provider `p` (slot `metered/p`) and
    /// `p2` (slot `metered/p2`) to the forge at `url`, opening frames with `unseal`, on a private socket under `dir`.
    fn control_with(dir: &Path, url: String, unseal: Box<dyn Unseal>) -> Control {
        let models: ProviderModels = Box::new(move |id: &str| {
            matches!(id, "p" | "p2").then(|| ProviderRoute {
                model: http_model(&url),
                slot: format!("metered/{id}"),
            })
        });
        let control = std::sync::Arc::new(FxControl::new(BrokerHost::new(), unseal, models, me()));
        kordlet_proc::private_dir(&dir.join("control")).unwrap();
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(&dir.join("control"), "fx");
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let served = control.clone();
        std::thread::spawn(move || serve_control(listener, served));
        Control {
            endpoint,
            stopper,
            control,
        }
    }

    fn control(dir: &Path, url: String) -> Control {
        control_with(dir, url, Box::new(TestSeal))
    }

    // The controller opens a session from a lease frame, relays the attempt's turns through fx (which attaches the
    // key and calls the provider) and ends it, getting its usage. A turn for another attempt or another session is
    // refused. A frame that expired, does not open, names a provider fx does not send to or a key of another slot
    // than its provider's, or a lease the broker refuses, opens nothing; no answer carries the key.
    #[test]
    fn the_controller_opens_relays_and_ends_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        let opened = ctl.open(frame_of("sess-a/p", 1, 60));
        assert_eq!(opened, serde_json::json!({"ok": true, "session": "sess-a"}));
        let answered = ctl.turn("sess-a", 1);
        assert_eq!(answered["ok"], true, "{answered}");
        assert_eq!(answered["usage"]["requests"], 1, "the session's usage so far");
        assert!(answered["response"]["choices"].is_array());
        assert!(!answered.to_string().contains(CANARY));
        for (session, n) in [("sess-a", 2), ("sess-b", 1)] {
            let refused = ctl.turn(session, n);
            assert!(
                refused["error"].as_str().unwrap().contains("no session is open"),
                "{refused}"
            );
        }
        let mut other_slot = frame_of("sess-b/p", 2, 60);
        other_slot["slot"] = serde_json::json!("custody/other");
        for (lease, why) in [
            (frame_of("sess-b/p", 2, -1), "expired"),
            (other_slot, "does not open"),
            (frame_of("sess-b/q", 3, 60), "does not send to"),
            (frame_of("sess-b/p2", 4, 60), "another slot"),
            (frame_of("sess b/p", 5, 60), "session id"),
            (frame_of("sess-a/p", 6, 60), "already open"),
            (serde_json::json!({"slot": 1}), "no key lease"),
        ] {
            let refused = ctl.open(lease);
            assert_eq!(refused["ok"], false, "{why}: {refused}");
            assert!(refused["error"].as_str().unwrap().contains(why), "{why}: {refused}");
            assert!(!refused.to_string().contains(CANARY));
        }
        assert_eq!(ctl.control.host.lock().unwrap().active(), 1, "nothing else was opened");
        assert_eq!(ctl.call(&serde_json::json!({"op": "lease"}))["ok"], false);
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        let ended = ctl.call(&end);
        assert_eq!(ended["usage"]["requests"], 1, "{ended}");
        assert_eq!(ctl.call(&end)["ok"], false, "ended once");
        assert!(
            ctl.turn("sess-a", 1)["error"]
                .as_str()
                .unwrap()
                .contains("no session is open")
        );
        assert_eq!(server.requests().len(), 1);
    }

    // Any process but the controller (another process of the same user: an agent, a session) is refused on the
    // control socket before its request is read: it cannot open, relay or end. A process that reuses the controller's
    // pid is not the controller, and a restarted controller is served once fx is told which it is.
    #[cfg(unix)]
    #[test]
    fn only_the_controller_process_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        assert_eq!(ctl.open(frame_of("sess-a/p", 1, 60))["ok"], true);
        for req in [
            serde_json::json!({"op": "end", "session": "sess-a"}),
            serde_json::json!({"op": "turn", "session": "sess-a", "attempt": attempt(1), "body": body()}),
            serde_json::json!({"op": "open", "lease": frame_of("sess-z/p", 2, 60)}),
        ] {
            assert_eq!(from_another_process(&ctl.endpoint, &req), None, "{req}");
        }
        assert_eq!(
            ctl.control.host.lock().unwrap().active(),
            1,
            "sess-a is still open, nothing else"
        );
        assert!(server.requests().is_empty(), "nothing was relayed");
        let uid = kordlet_proc::peer::current_uid();
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        let parent = kordlet_proc::tree::process(me().pid).unwrap().ppid;
        let refused = ctl.control.handle(&kordlet_proc::PeerCred { uid, pid: parent }, &end);
        assert!(
            refused["error"].as_str().unwrap().contains("only the controller"),
            "{refused}"
        );
        ctl.control.rebind_controller(kordlet_proc::tree::ProcIdentity {
            start: me().start + 1,
            ..me()
        });
        let reused = ctl.control.handle(&kordlet_proc::PeerCred { uid, pid: me().pid }, &end);
        assert!(
            reused["error"].as_str().unwrap().contains("only the controller"),
            "{reused}"
        );
        ctl.control
            .rebind_controller(kordlet_proc::tree::identity(parent).unwrap());
        let restarted = ctl.control.handle(&kordlet_proc::PeerCred { uid, pid: parent }, &end);
        assert_eq!(
            restarted["ok"], true,
            "the restarted controller takes the session over: {restarted}"
        );
    }

    // A session whose lease expired is ended by the sweep, and the controller's `end` answers its usage from what the
    // sweep kept.
    #[test]
    fn an_expired_session_is_swept_and_its_usage_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        assert_eq!(ctl.open(frame_of("sess-a/p", 1, 60))["ok"], true);
        assert_eq!(ctl.turn("sess-a", 1)["ok"], true);
        ctl.control.sweep(kordlet_proc::clock::wall_us().0 + 120_000_000);
        assert!(
            ctl.turn("sess-a", 1)["error"]
                .as_str()
                .unwrap()
                .contains("no session is open")
        );
        let ended = ctl.call(&serde_json::json!({"op": "end", "session": "sess-a"}));
        assert_eq!(ended["usage"]["requests"], 1, "{ended}");
    }

    /// The controller's frame of `lease` for attempt `n` of `job-1`, sealed to `to`.
    fn sealed(
        lease: &kordlet_exec::broker::KeyLease,
        to: &kordlet_secrets::seal::SealKey,
        n: i64,
    ) -> kordlet_types::link::KeyLease {
        kordlet_exec::broker::seal_for_fx(lease, to, attempt(n), &mut kordlet_secrets::sign::OsEntropy).unwrap()
    }

    // A frame the controller sealed to fx's key opens with that key into the same lease, and only once. A changed
    // seal, another key, a frame moved to another attempt or slot (its associated data), and a frame at or past its
    // expiry do not open, and none of them uses up the frame.
    #[test]
    fn a_sealed_lease_opens_once_for_its_own_frame_with_fxs_key_only() {
        const NOW: i64 = 1_700_000_000_000_000;
        let key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let to = key.seal_key();
        let leases = SealedLeases::with_clock(key, Box::new(|| NOW));
        let at = |expires_at_us: i64| kordlet_exec::broker::KeyLease {
            expires_at_us,
            ..lease("sess-a")
        };
        let frame = sealed(&at(NOW + 60_000_000), &to, 1);
        assert!(!frame.sealed.contains(CANARY) && !serde_json::to_string(&frame).unwrap().contains(CANARY));
        let mut tampered = frame.clone();
        // A character inside the tag, changed to another.
        let i = tampered.sealed.len() - 3;
        let flip = if &tampered.sealed[i..i + 1] == "A" { "B" } else { "A" };
        tampered.sealed.replace_range(i..i + 1, flip);
        assert_ne!(tampered.sealed, frame.sealed);
        let mut moved_attempt = frame.clone();
        moved_attempt.attempt.attempt = 2;
        let mut moved_slot = frame.clone();
        moved_slot.slot = "metered/q".into();
        let mut extended = frame.clone();
        extended.expires_at_us += 1;
        let other = SealedLeases::with_clock(
            kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy),
            Box::new(|| NOW),
        );
        assert!(other.unseal(&frame).is_err(), "another key");
        for (bad, what) in [
            (tampered, "a changed seal"),
            (moved_attempt, "another attempt"),
            (moved_slot, "another slot"),
            (extended, "a later expiry"),
            (sealed(&at(NOW), &to, 1), "expired"),
        ] {
            assert!(leases.unseal(&bad).is_err(), "{what}");
        }
        let opened = leases.unseal(&frame).unwrap();
        assert_eq!(
            (
                opened.session_id.as_str(),
                opened.provider.as_str(),
                opened.slot.as_str(),
                opened.spend_cap_usd
            ),
            ("sess-a", "p", "metered/p", 1.0)
        );
        assert_eq!(opened.expires_at_us, frame.expires_at_us);
        assert_eq!(opened.key.expose(), CANARY.as_bytes());
        assert_eq!(opened.price, lease("sess-a").price);
        let replay = leases.unseal(&frame).unwrap_err();
        assert!(replay.contains("opened already"), "{replay}");
        assert!(!replay.contains(CANARY));
    }

    // The controller opens a session with a sealed frame, relays a turn and ends it; a replay of the same frame opens
    // nothing again, even after end, so a key is never leased twice on one frame. fx keeps that memory itself,
    // whatever seal opens the frame.
    #[test]
    fn a_replayed_lease_frame_opens_no_second_session_even_after_end() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let to = key.seal_key();
        let ctl = control_with(dir.path(), server.url(), Box::new(SealedLeases::new(key)));
        let frame = serde_json::to_value(sealed(&lease("sess-a"), &to, 1)).unwrap();
        assert_eq!(ctl.open(frame.clone())["ok"], true);
        assert_eq!(ctl.turn("sess-a", 1)["ok"], true);
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        assert_eq!(ctl.call(&end)["ok"], true);
        let replayed = ctl.open(frame);
        assert!(
            replayed["error"].as_str().unwrap().contains("used already"),
            "{replayed}"
        );
        assert_eq!(server.requests().len(), 1);
        let ctl2 = control(&dir.path().join("two"), server.url());
        let frame = frame_of("sess-c/p", 9, 60);
        assert_eq!(ctl2.open(frame.clone())["ok"], true);
        assert_eq!(
            ctl2.call(&serde_json::json!({"op": "end", "session": "sess-c"}))["ok"],
            true
        );
        let again = ctl2.open(frame);
        assert!(again["error"].as_str().unwrap().contains("used already"), "{again}");
    }
}
