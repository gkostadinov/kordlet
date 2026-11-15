//! The `fx` process: custody of signing keys and credentials, away from agent sessions (`ARCHITECTURE.md` 5.4, 8.5,
//! P8-02).
//!
//! `kordlet fx --config <file>` reads the custody directory layout (intent records, receipts), the controller's
//! permit public key and the epoch, opens the intent store (0700) and reports that it is ready. Effects are performed
//! by `kordlet_targets::effects::executor::perform`, each on a permit checked here; the serving loop over the local IPC
//! of `kordlet_net::ipc` (one peer: the worker) arrives with the drivers that use it. Target and publication
//! credentials stay in slots only this process reads.
//!
//! The credential broker's sessions live here too ([`BrokerHost`]): the worker opens and ends them through the control
//! service ([`FxControl`], served to the worker process itself only) with the controller's sealed `KeyLease` frames,
//! and each session reaches the broker through a socket of its own.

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

/// The OS user the broker serves (the worker's), and when that is not `fx`'s own user, the group `fx` shares its
/// sockets with: `fx` runs as its own user where custody is isolated, so the worker reaches its sockets as a member
/// of that group, and the peer rules still name the worker's user and process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerUser {
    pub uid: u32,
    pub gid: Option<u32>,
}

impl WorkerUser {
    /// The user `fx` runs as itself (no isolation, or a test).
    pub fn current() -> WorkerUser {
        WorkerUser {
            uid: kordlet_proc::peer::current_uid(),
            gid: None,
        }
    }

    fn shared(&self) -> bool {
        self.uid != kordlet_proc::peer::current_uid()
    }
}

/// The broker's sessions in the `fx` process (P5-04): each leased session gets its own directory under the broker's
/// root, holding the one socket it reaches the broker through, served only to the worker's user inside the session's
/// own process tree (`kordlet_exec::broker::serve_session`). The directories are private (0700), or `0710` of the
/// shared group when the worker is another user. The key stays in the broker's memory; the directory holds nothing but
/// the socket, and is removed when the session ends, with the key. A session ends when its opener ends it, and on its
/// own ([`BrokerHost::reap`]) once its root process has gone or its lease has expired.
pub struct BrokerHost {
    broker: std::sync::Arc<std::sync::Mutex<kordlet_exec::broker::Broker>>,
    root: PathBuf,
    user: WorkerUser,
    sessions: std::collections::BTreeMap<String, OpenSession>,
}

struct OpenSession {
    dir: PathBuf,
    stopper: kordlet_net::ipc::Stopper,
    serving: std::thread::JoinHandle<()>,
    /// The process the session's tree is rooted at.
    root: kordlet_proc::tree::ProcIdentity,
    /// The worker process that opened it: only it ends the session while it lives.
    opener: kordlet_proc::tree::ProcIdentity,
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
    #[error("the session's socket cannot be made: {0}")]
    Io(#[from] std::io::Error),
}

/// Makes `dir` private, then shares it with `user`'s group when the worker is another user.
fn session_dir(dir: &Path, user: &WorkerUser) -> std::io::Result<()> {
    kordlet_proc::private_dir(dir)?;
    #[cfg(unix)]
    if let (true, Some(gid)) = (user.shared(), user.gid) {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::chown(dir, None, Some(gid))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o710))?;
    }
    Ok(())
}

impl BrokerHost {
    /// The broker's sessions under `root`, served to `user`. Refused for another user without a shared group: its
    /// sockets could not be reached.
    pub fn new(root: &Path, user: WorkerUser) -> std::io::Result<BrokerHost> {
        if user.shared() && user.gid.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the worker runs as another user and no group is shared with it",
            ));
        }
        session_dir(root, &user)?;
        Ok(BrokerHost {
            broker: Default::default(),
            root: root.to_path_buf(),
            user,
            sessions: Default::default(),
        })
    }

    /// Takes `lease` and opens its session's socket for `opener` (the worker process asking), serving its turns to
    /// `provider` for the worker's user inside the process tree rooted at `session_root` only. Answers the endpoint
    /// the session's executor is given (its only way to the provider). A lease the broker refuses (no price, a cap
    /// that is not a number) or one for another provider than `provider` opens nothing and keeps no key.
    pub fn open(
        &mut self,
        lease: kordlet_exec::broker::KeyLease,
        provider: kordlet_exec::apiloop::transport::HttpModel,
        session_root: kordlet_proc::tree::ProcIdentity,
        opener: kordlet_proc::tree::ProcIdentity,
    ) -> Result<kordlet_net::ipc::Endpoint, OpenError> {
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
        let dir = self.root.join(&id);
        let user = self.user;
        let opened = kordlet_exec::broker::TurnService::new(self.broker.clone(), &id, provider)
            .map_err(OpenError::from)
            .and_then(|service| {
                session_dir(&dir, &user)?;
                let endpoint = kordlet_net::ipc::Endpoint::in_dir(&dir, "turns");
                let listener = kordlet_net::ipc::bind(&endpoint)?;
                if let (true, Some(gid)) = (user.shared(), user.gid) {
                    kordlet_net::ipc::share_with_group(&endpoint, gid)?;
                }
                let stopper = listener.stopper();
                let serving = std::thread::Builder::new()
                    .name("kordlet-fx-broker".into())
                    .spawn(move || kordlet_exec::broker::serve_session(listener, user.uid, session_root, service))?;
                Ok((
                    endpoint,
                    OpenSession {
                        dir: dir.clone(),
                        stopper,
                        serving,
                        root: session_root,
                        opener,
                        expires_at_us,
                    },
                ))
            });
        match opened {
            Ok((endpoint, session)) => {
                self.sessions.insert(id, session);
                Ok(endpoint)
            }
            Err(e) => {
                self.broker.lock().unwrap_or_else(|p| p.into_inner()).end(&id);
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }

    /// The worker process that opened `session`.
    pub fn opener_of(&self, session: &str) -> Option<kordlet_proc::tree::ProcIdentity> {
        self.sessions.get(session).map(|s| s.opener)
    }

    /// Ends a session: its socket stops and its directory goes, its key is dropped, and what it used is answered for
    /// the controller. `None` for a session that is not open.
    pub fn end(&mut self, session: &str) -> Option<kordlet_exec::broker::SessionUsage> {
        let open = self.sessions.remove(session)?;
        open.stopper.stop();
        let _ = open.serving.join();
        let _ = std::fs::remove_dir_all(&open.dir);
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).end(session)
    }

    /// Ends every session whose root process has gone or whose lease has expired at `now_us`, answering each one's
    /// usage.
    pub fn reap(&mut self, now_us: i64) -> Vec<(String, kordlet_exec::broker::SessionUsage)> {
        let done: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| now_us >= s.expires_at_us || !kordlet_proc::tree::alive(&s.root))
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

impl Drop for BrokerHost {
    fn drop(&mut self) {
        let open: Vec<String> = self.sessions.keys().cloned().collect();
        for id in open {
            self.end(&id);
        }
    }
}

/// Opens a sealed key lease from the controller (`kordlet_types::link::KeyLease`): the provider key and the lease's
/// terms (session, provider, slot, models, cap, price, expiry), sealed to this `fx` process so the worker that relays
/// the frame neither reads the key nor changes the terms. An implementation answers the lease only for the frame it
/// was sealed with: the frame's attempt, slot and expiry are bound into the seal.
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

/// How often the control service ends sessions whose root has gone or whose lease has expired.
pub const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// The `fx` control service the worker opens and ends broker sessions through (P5-04): served to the worker process
/// itself only, never to an agent it spawned ([`serve_control`]). Requests:
///
/// - `{"op": "open", "lease": <KeyLease frame>, "session_root": {"pid", "start"}}` unseals the frame and opens the
///   session's socket for the process tree rooted at `session_root`, which must be a live direct child of the worker
///   (the session process it spawned), never the worker itself: `{"ok": true, "session", "endpoint"}`. An expired
///   frame, a frame opened before (even if its session has ended), a seal that does not open, a lease whose slot or
///   expiry is not the frame's, a provider `fx` does not send to or whose key is of another slot, and a lease the
///   broker refuses open nothing.
/// - `{"op": "end", "session"}` ends it, from the worker that opened it, or from the worker now when the opener has
///   gone (a restarted worker): `{"ok": true, "usage": {"requests", "input_tokens", "output_tokens", "cost_usd"}}`.
///   A session that ended on its own (its root gone, its lease expired) is answered from what was kept.
///
/// Every refusal is `{"ok": false, "error"}`; no answer or error carries the key.
pub struct FxControl {
    host: std::sync::Mutex<BrokerHost>,
    unseal: Box<dyn Unseal>,
    models: ProviderModels,
    worker: std::sync::Mutex<kordlet_proc::tree::ProcIdentity>,
    user: WorkerUser,
    /// SHA-256 of each opened frame's attempt, slot and expiry, kept until the frame expires.
    used: std::sync::Mutex<std::collections::BTreeMap<[u8; 32], i64>>,
    /// The usage of sessions that ended on their own, until the worker ends them.
    reaped: std::sync::Mutex<std::collections::BTreeMap<String, kordlet_exec::broker::SessionUsage>>,
}

fn usage_json(usage: &kordlet_exec::broker::SessionUsage) -> serde_json::Value {
    serde_json::json!({"ok": true, "usage": {"requests": usage.requests, "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens, "cost_usd": usage.cost_usd}})
}

impl FxControl {
    /// The control service of `host` for the worker process `worker`, running as `user`.
    pub fn new(
        host: BrokerHost,
        unseal: Box<dyn Unseal>,
        models: ProviderModels,
        worker: kordlet_proc::tree::ProcIdentity,
        user: WorkerUser,
    ) -> FxControl {
        FxControl {
            host: std::sync::Mutex::new(host),
            unseal,
            models,
            worker: std::sync::Mutex::new(worker),
            user,
            used: Default::default(),
            reaped: Default::default(),
        }
    }

    /// The worker process served now.
    pub fn worker(&self) -> kordlet_proc::tree::ProcIdentity {
        *self.worker.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Serves a restarted worker process instead (the supervisor that started it says which): it may end the
    /// sessions its predecessor opened once that process has gone.
    pub fn rebind_worker(&self, worker: kordlet_proc::tree::ProcIdentity) {
        *self.worker.lock().unwrap_or_else(|p| p.into_inner()) = worker;
    }

    /// Ends the sessions whose root has gone or whose lease has expired at `now_us`, keeping their usage for the
    /// worker's `end`.
    pub fn sweep(&self, now_us: i64) {
        let done = self.host.lock().unwrap_or_else(|p| p.into_inner()).reap(now_us);
        self.reaped.lock().unwrap_or_else(|p| p.into_inner()).extend(done);
    }

    /// Answers one control request from `peer` (the socket's rule admitted only the worker process).
    pub fn handle(&self, peer: &kordlet_proc::PeerCred, req: &serde_json::Value) -> serde_json::Value {
        let worker = self.worker();
        // The worker by identity (pid and birth time): a later process that reused its pid is not it.
        let answer = if peer.uid != self.user.uid || kordlet_proc::tree::identity(peer.pid) != Some(worker) {
            Err("only the worker process is served".to_string())
        } else {
            match req.get("op").and_then(serde_json::Value::as_str) {
                Some("open") => self.open(worker, req),
                Some("end") => self.end(worker, req),
                _ => Err("the request names no operation `fx` knows".to_string()),
            }
        };
        answer.unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error}))
    }

    fn open(
        &self,
        worker: kordlet_proc::tree::ProcIdentity,
        req: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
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
        let root = req.get("session_root").ok_or("the request names no session root")?;
        let field = |k: &str| root.get(k).and_then(serde_json::Value::as_u64);
        let (Some(pid), Some(start)) = (field("pid"), field("start")) else {
            return Err("the session root is not a process identity".into());
        };
        let session_root = kordlet_proc::tree::ProcIdentity {
            pid: u32::try_from(pid).map_err(|_| "the session root is not a process identity".to_string())?,
            start,
        };
        let child_of_worker = kordlet_proc::tree::process(session_root.pid)
            .is_some_and(|row| row.identity() == session_root && row.ppid == worker.pid);
        if session_root.pid == worker.pid || !child_of_worker {
            return Err("the session's process is not a child the worker started".into());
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
        let endpoint = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(lease, route.model, session_root, worker)
            .map_err(|e| e.to_string())?;
        let endpoint = match endpoint {
            kordlet_net::ipc::Endpoint::Unix(path) => serde_json::json!(path.to_string_lossy()),
            kordlet_net::ipc::Endpoint::Pipe(name) => serde_json::json!(name),
        };
        Ok(serde_json::json!({"ok": true, "session": session, "endpoint": endpoint}))
    }

    fn end(
        &self,
        worker: kordlet_proc::tree::ProcIdentity,
        req: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let session = req
            .get("session")
            .and_then(serde_json::Value::as_str)
            .ok_or("the request names no session")?;
        let mut host = self.host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(opener) = host.opener_of(session) {
            if opener != worker && kordlet_proc::tree::alive(&opener) {
                return Err("the session belongs to another worker process".into());
            }
            let usage = host.end(session).ok_or("the session is not open")?;
            return Ok(usage_json(&usage));
        }
        drop(host);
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

/// Serves `control` on `listener` until its stopper is used, to the worker process itself only (its user and its
/// exact process: an agent it spawned is refused before its request is read), and ends sessions on their own every
/// [`SWEEP_EVERY`] while it serves. The listener's socket is shared with the worker's group when the worker is another
/// user. After [`FxControl::rebind_worker`] the caller stops the listener and serves `control` again, so the new rule
/// names the restarted worker.
pub fn serve_control(
    listener: kordlet_net::ipc::LocalListener,
    control: std::sync::Arc<FxControl>,
) -> std::io::Result<()> {
    if let (true, Some(gid)) = (control.user.shared(), control.user.gid) {
        kordlet_net::ipc::share_with_group(listener.endpoint(), gid)?;
    }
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
    let rule = kordlet_net::ipc::PeerRule::process_of(control.user.uid, control.worker());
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

    /// One turn of `session` through `endpoint` from this process: the tool the model called, or why it failed.
    fn turn(endpoint: &kordlet_net::ipc::Endpoint, session: &str) -> Result<String, String> {
        let model = kordlet_exec::apiloop::transport::BrokeredModel {
            session: session.into(),
            wire: kordlet_exec::apiloop::transport::Wire::OpenAi,
            model: "small".into(),
            max_tokens: 100,
            endpoint: endpoint.clone(),
            timeout: std::time::Duration::from_secs(20),
        };
        let messages = [kordlet_exec::apiloop::engine::Message::User("change it".into())];
        model
            .turn("sys", &messages, kordlet_exec::apiloop::transport::Tools::Loop(&[]))
            .map(|(turn, _)| turn.tool_calls[0].name.clone())
    }

    /// A child process speaking the local IPC frame (a big-endian length, then JSON): it waits for a socket path on
    /// its stdin, sends the request given as its argument there, and prints the answer, or `refused` when the server
    /// closed without one. It stands in for a session process (or an agent) the worker spawned.
    const CLIENT: &str = r#"
import json, socket, struct, sys
path = sys.stdin.readline().strip()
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
    s.connect(path)
    body = sys.argv[1].encode()
    s.sendall(struct.pack(">I", len(body)) + body)
    head = exact(s, 4)
    out = exact(s, struct.unpack(">I", head)[0]) if head else None
    print(out.decode() if out else "refused")
except OSError:
    print("refused")
"#;

    struct Client {
        child: std::process::Child,
    }

    impl Client {
        /// A client that will send `req`.
        fn spawn(req: &serde_json::Value) -> Client {
            let child = std::process::Command::new("python3")
                .args(["-I", "-c", CLIENT, &req.to_string()])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            Client { child }
        }

        fn identity(&self) -> kordlet_proc::tree::ProcIdentity {
            kordlet_proc::tree::identity(self.child.id()).unwrap()
        }

        /// Sends the request to `endpoint` and answers what came back (`None` when the server refused).
        fn send(mut self, endpoint: &kordlet_net::ipc::Endpoint) -> Option<serde_json::Value> {
            use std::io::Write as _;
            let kordlet_net::ipc::Endpoint::Unix(path) = endpoint else {
                unreachable!()
            };
            let mut stdin = self.child.stdin.take().unwrap();
            writeln!(stdin, "{}", path.display()).unwrap();
            drop(stdin);
            let out = self.child.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (text != "refused").then(|| serde_json::from_str(&text).unwrap())
        }
    }

    /// A turn request of `session`, as `BrokeredModel` sends it.
    fn turn_request(session: &str) -> serde_json::Value {
        serde_json::json!({"session": session, "body": {"model": "small", "max_tokens": 100,
            "messages": [{"role": "user", "content": "change it"}]}})
    }

    fn holding(dir: &Path, needle: &[u8]) -> bool {
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            let p = e.path();
            if p.is_dir() {
                holding(&p, needle)
            } else {
                std::fs::read(&p).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            }
        })
    }

    fn me() -> kordlet_proc::tree::ProcIdentity {
        kordlet_proc::tree::current().unwrap()
    }

    // Each leased session gets its own private directory with the one socket it reaches the broker through, and that
    // socket carries only its own session's turns. Ending a session removes its directory and drops its key, and
    // answers what it used. No file under the broker's root ever holds the key. A lease without a price, or for another
    // provider than the session's, opens nothing and keeps no key.
    #[test]
    fn each_session_has_its_own_socket_and_ending_it_removes_the_socket_and_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let (server, model) = provider(dir.path());
        let root = dir.path().join("broker");
        let mut host = BrokerHost::new(&root, WorkerUser::current()).unwrap();
        let a = host.open(lease("sess-a"), model, me(), me()).unwrap();
        let (_, model_b) = provider(&dir.path().join("b"));
        let b = host.open(lease("sess-b"), model_b, me(), me()).unwrap();
        assert_ne!(a, b);
        assert_eq!(host.active(), 2);
        assert_eq!(turn(&a, "sess-a").unwrap(), "finish");
        let crossed = turn(&a, "sess-b").unwrap_err();
        assert!(crossed.contains("another session"), "{crossed}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(root.join("sess-a")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the session's directory is private");
        }
        assert!(!holding(&root, CANARY.as_bytes()));
        assert!(matches!(
            host.open(lease("sess-a"), provider(&dir.path().join("c")).1, me(), me()),
            Err(OpenError::AlreadyOpen)
        ));
        assert!(matches!(
            host.open(lease("../escape"), provider(&dir.path().join("d")).1, me(), me()),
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
        for (refused, id) in [(unpriced, "sess-c"), (elsewhere, "sess-d")] {
            assert!(matches!(
                host.open(refused, provider(&dir.path().join(id)).1, me(), me()),
                Err(OpenError::Refused(_))
            ));
            assert!(!root.join(id).exists(), "{id} opened nothing");
        }
        assert_eq!(host.active(), 2);
        let usage = host.end("sess-a").unwrap();
        assert_eq!((usage.requests, usage.input_tokens, usage.output_tokens), (1, 7, 3));
        assert!(!root.join("sess-a").exists(), "the session's directory is gone");
        assert!(turn(&a, "sess-a").is_err(), "nothing serves the ended session");
        assert_eq!(host.active(), 1);
        assert_eq!(server.requests().len(), 1);
        drop(host);
        assert!(!root.join("sess-b").exists(), "dropping the host ends every session");
    }

    // The worker as another OS user needs a group shared with `fx`: without one the broker refuses to start, since
    // its sockets could not be reached.
    #[cfg(unix)]
    #[test]
    fn a_worker_of_another_user_needs_a_shared_group() {
        let dir = tempfile::tempdir().unwrap();
        let other = WorkerUser {
            uid: kordlet_proc::peer::current_uid().wrapping_add(1),
            gid: None,
        };
        assert_eq!(
            BrokerHost::new(&dir.path().join("broker"), other)
                .err()
                .map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }

    // A session ends on its own once its root process has gone or its lease has expired: its socket and key go, and
    // its usage is answered. A session whose root lives and whose lease holds stays.
    #[cfg(unix)]
    #[test]
    fn a_session_whose_root_died_or_whose_lease_expired_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("broker");
        let mut host = BrokerHost::new(&root_dir, WorkerUser::current()).unwrap();
        let mut gone = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let gone_root = kordlet_proc::tree::identity(gone.id()).unwrap();
        let mut lives = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let lives_root = kordlet_proc::tree::identity(lives.id()).unwrap();
        let expiring = kordlet_exec::broker::KeyLease {
            expires_at_us: kordlet_proc::clock::wall_us().0 + 60_000_000,
            ..lease("sess-c")
        };
        host.open(lease("sess-a"), provider(dir.path()).1, gone_root, me())
            .unwrap();
        host.open(lease("sess-b"), provider(&dir.path().join("b")).1, lives_root, me())
            .unwrap();
        host.open(expiring, provider(&dir.path().join("c")).1, lives_root, me())
            .unwrap();
        let _ = gone.kill();
        let _ = gone.wait();
        let reaped = host.reap(kordlet_proc::clock::wall_us().0);
        assert_eq!(reaped.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["sess-a"]);
        assert!(!root_dir.join("sess-a").exists());
        let later = host.reap(kordlet_proc::clock::wall_us().0 + 120_000_000);
        assert_eq!(later.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["sess-c"]);
        assert_eq!(host.active(), 1, "sess-b's root lives and its lease holds");
        let _ = lives.kill();
        let _ = lives.wait();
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
            attempt: kordlet_types::link::AttemptRef {
                step_id: "job-1".into(),
                attempt: n,
            },
            slot: "metered/p".into(),
            sealed: sealed.into(),
            expires_at_us: kordlet_proc::clock::wall_us().0 + in_s * 1_000_000,
        })
        .unwrap()
    }

    fn frame(sealed: &str, in_s: i64) -> serde_json::Value {
        frame_of(sealed, 1, in_s)
    }

    fn identity(id: kordlet_proc::tree::ProcIdentity) -> serde_json::Value {
        serde_json::json!({"pid": id.pid, "start": id.start})
    }

    struct Control {
        endpoint: kordlet_net::ipc::Endpoint,
        stopper: kordlet_net::ipc::Stopper,
        control: std::sync::Arc<FxControl>,
    }

    impl Control {
        fn call(&self, req: &serde_json::Value) -> serde_json::Value {
            kordlet_net::ipc::call(&self.endpoint, req).unwrap()
        }

        fn open(&self, lease: serde_json::Value, root: serde_json::Value) -> serde_json::Value {
            self.call(&serde_json::json!({"op": "open", "lease": lease, "session_root": root}))
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            self.stopper.stop();
        }
    }

    /// `fx`'s control service for this test process as the worker, sending provider `p` (slot `metered/p`) and `p2`
    /// (slot `metered/p2`) to the forge at `url`, opening frames with `unseal`, served on a private socket under `dir`.
    fn control_with(dir: &Path, url: String, unseal: Box<dyn Unseal>) -> Control {
        let models: ProviderModels = Box::new(move |id: &str| {
            matches!(id, "p" | "p2").then(|| ProviderRoute {
                model: http_model(&url),
                slot: format!("metered/{id}"),
            })
        });
        let host = BrokerHost::new(&dir.join("broker"), WorkerUser::current()).unwrap();
        let control = std::sync::Arc::new(FxControl::new(host, unseal, models, me(), WorkerUser::current()));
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

    fn endpoint_of(opened: &serde_json::Value) -> kordlet_net::ipc::Endpoint {
        kordlet_net::ipc::Endpoint::Unix(opened["endpoint"].as_str().unwrap().into())
    }

    // The worker opens a session from the controller's lease frame for a session process it spawned (a direct child),
    // and that process's turns go through the socket `fx` answers, while the worker itself is refused on it; ending
    // the session answers its usage. A frame that expired, does not open, names a provider `fx` does not send to or a
    // key of another slot than its provider's, or a lease the broker refuses, and a session root that is the worker
    // itself, not its child, or no longer the same process, open nothing; no answer carries the key.
    #[cfg(unix)]
    #[test]
    fn the_worker_opens_a_session_for_a_process_it_spawned_and_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        let session = Client::spawn(&turn_request("sess-a"));
        let opened = ctl.open(frame("sess-a/p", 60), identity(session.identity()));
        assert_eq!(opened["ok"], true, "{opened}");
        let endpoint = endpoint_of(&opened);
        assert!(
            turn(&endpoint, "sess-a").is_err(),
            "the worker is not in the session's tree"
        );
        let answered = session.send(&endpoint).expect("the session process is served");
        assert_eq!(answered["ok"], true, "{answered}");
        let stale = kordlet_proc::tree::ProcIdentity {
            start: me().start + 1,
            ..me()
        };
        let parent = kordlet_proc::tree::process(me().pid).unwrap().ppid;
        let outside = kordlet_proc::tree::identity(parent).expect("the parent process");
        let mut sh = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        let grandchild = (0..50)
            .find_map(|_| {
                let found = kordlet_proc::tree::processes()
                    .unwrap()
                    .into_iter()
                    .find(|r| r.ppid == sh.id());
                if found.is_none() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                found
            })
            .expect("the shell's child")
            .identity();
        let child = Client::spawn(&serde_json::json!({}));
        let root = identity(child.identity());
        for (lease, root, why) in [
            (frame("sess-b/p", -1), root.clone(), "expired"),
            (
                {
                    let mut f = frame("sess-b/p", 60);
                    f["slot"] = serde_json::json!("custody/other");
                    f
                },
                root.clone(),
                "does not open",
            ),
            (frame("sess-b/q", 60), root.clone(), "does not send to"),
            (frame("sess-b/p2", 60), root.clone(), "another slot"),
            (frame_of("sess b/p", 2, 60), root.clone(), "session id"),
            (frame_of("sess-b/p", 3, 60), identity(me()), "not a child"),
            (frame_of("sess-b/p", 4, 60), identity(outside), "not a child"),
            (frame_of("sess-b/p", 5, 60), identity(grandchild), "not a child"),
            (frame_of("sess-b/p", 6, 60), identity(stale), "not a child"),
            (
                frame_of("sess-b/p", 7, 60),
                serde_json::json!({"pid": "x"}),
                "process identity",
            ),
        ] {
            let refused = ctl.open(lease, root);
            assert_eq!(refused["ok"], false, "{why}: {refused}");
            assert!(refused["error"].as_str().unwrap().contains(why), "{why}: {refused}");
            assert!(!refused.to_string().contains(CANARY));
        }
        assert!(!dir.path().join("broker").join("sess-b").exists(), "nothing was opened");
        assert_eq!(ctl.call(&serde_json::json!({"op": "lease"}))["ok"], false);
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        let ended = ctl.call(&end);
        assert_eq!(ended["usage"]["requests"], 1, "{ended}");
        assert!(!dir.path().join("broker").join("sess-a").exists());
        assert_eq!(ctl.call(&end)["ok"], false, "ended once");
        assert_eq!(server.requests().len(), 1);
        let _ = sh.kill();
        let _ = sh.wait();
        drop(child.send(&ctl.endpoint));
    }

    // An agent the worker spawned (a descendant of the worker) is refused on the control socket before its request
    // is read: it cannot end a session, nor open one.
    #[cfg(unix)]
    #[test]
    fn an_agent_of_the_worker_is_refused_on_the_control_socket() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        let session = Client::spawn(&serde_json::json!({}));
        let opened = ctl.open(frame("sess-a/p", 60), identity(session.identity()));
        assert_eq!(opened["ok"], true, "{opened}");
        let agent = Client::spawn(&serde_json::json!({"op": "end", "session": "sess-a"}));
        assert_eq!(agent.send(&ctl.endpoint), None, "the agent was refused");
        let agent = Client::spawn(&serde_json::json!({"op": "open", "lease": frame("sess-z/p", 60),
            "session_root": identity(session.identity())}));
        assert_eq!(agent.send(&ctl.endpoint), None);
        assert!(
            dir.path().join("broker").join("sess-a").exists(),
            "the session is still open"
        );
        assert!(!dir.path().join("broker").join("sess-z").exists());
        drop(session.send(&ctl.endpoint));
    }

    // A session is ended only by the worker process that opened it: another peer is refused, and so is a restarted
    // worker while the opener lives. Once the opener has gone, the restarted worker ends it; and a session that ended
    // on its own (its root gone) is answered from what the sweep kept.
    #[cfg(unix)]
    #[test]
    fn only_the_opener_ends_a_session_until_it_has_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        let uid = kordlet_proc::peer::current_uid();
        let mut opener = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let opener_id = kordlet_proc::tree::identity(opener.id()).unwrap();
        let mut root = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let root_id = kordlet_proc::tree::identity(root.id()).unwrap();
        ctl.control
            .host
            .lock()
            .unwrap()
            .open(lease("sess-a"), http_model(&server.url()), root_id, opener_id)
            .unwrap();
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        let stranger = kordlet_proc::PeerCred { uid, pid: root.id() };
        let refused = ctl.control.handle(&stranger, &end);
        assert!(
            refused["error"].as_str().unwrap().contains("only the worker"),
            "{refused}"
        );
        let refused = ctl.call(&end);
        assert!(
            refused["error"].as_str().unwrap().contains("another worker"),
            "{refused}"
        );
        let _ = opener.kill();
        let _ = opener.wait();
        let ended = ctl.call(&end);
        assert_eq!(ended["ok"], true, "the restarted worker ends it: {ended}");
        ctl.control
            .host
            .lock()
            .unwrap()
            .open(lease("sess-b"), http_model(&server.url()), root_id, me())
            .unwrap();
        let _ = root.kill();
        let _ = root.wait();
        ctl.control.sweep(kordlet_proc::clock::wall_us().0);
        assert!(!dir.path().join("broker").join("sess-b").exists(), "reaped");
        let reaped = ctl.call(&serde_json::json!({"op": "end", "session": "sess-b"}));
        assert_eq!(reaped["ok"], true, "{reaped}");
        let restarted = kordlet_proc::tree::ProcIdentity {
            start: me().start + 1,
            ..me()
        };
        ctl.control.rebind_worker(restarted);
        let old = ctl.call(&serde_json::json!({"op": "end", "session": "sess-b"}));
        assert!(old["error"].as_str().unwrap().contains("only the worker"), "{old}");
    }

    /// The controller's frame of `lease` for attempt `n` of `job-1`, sealed to `to`.
    fn sealed(
        lease: &kordlet_exec::broker::KeyLease,
        to: &kordlet_secrets::seal::SealKey,
        n: i64,
    ) -> kordlet_types::link::KeyLease {
        kordlet_exec::broker::seal_for_fx(
            lease,
            to,
            kordlet_types::link::AttemptRef {
                step_id: "job-1".into(),
                attempt: n,
            },
            &mut kordlet_secrets::sign::OsEntropy,
        )
        .unwrap()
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

    // Through the control socket: the worker opens a session with the controller's sealed frame, ends it, and a
    // replay of the same frame opens nothing again, so a key is never leased twice on one frame. `fx` keeps that
    // memory itself, whatever seal opens the frame.
    #[cfg(unix)]
    #[test]
    fn a_replayed_lease_frame_opens_no_second_session_even_after_end() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let to = key.seal_key();
        let ctl = control_with(dir.path(), server.url(), Box::new(SealedLeases::new(key)));
        let frame = serde_json::to_value(sealed(&lease("sess-a"), &to, 1)).unwrap();
        let session = Client::spawn(&turn_request("sess-a"));
        let opened = ctl.open(frame.clone(), identity(session.identity()));
        assert_eq!(opened["ok"], true, "{opened}");
        assert_eq!(session.send(&endpoint_of(&opened)).unwrap()["ok"], true);
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        assert_eq!(ctl.call(&end)["ok"], true);
        let again = Client::spawn(&serde_json::json!({}));
        let replayed = ctl.open(frame, identity(again.identity()));
        assert_eq!(replayed["ok"], false, "{replayed}");
        assert!(
            replayed["error"].as_str().unwrap().contains("used already"),
            "{replayed}"
        );
        assert!(!dir.path().join("broker").join("sess-a").exists());
        assert_eq!(server.requests().len(), 1);
        // A seal that would open the same frame twice is held back by fx itself.
        let ctl2 = control_with(&dir.path().join("two"), server.url(), Box::new(TestSeal));
        let frame = frame_of("sess-c/p", 9, 60);
        let first = Client::spawn(&serde_json::json!({}));
        assert_eq!(ctl2.open(frame.clone(), identity(first.identity()))["ok"], true);
        assert_eq!(
            ctl2.call(&serde_json::json!({"op": "end", "session": "sess-c"}))["ok"],
            true
        );
        let second = Client::spawn(&serde_json::json!({}));
        assert_eq!(ctl2.open(frame, identity(second.identity()))["ok"], false);
        for c in [again, first, second] {
            drop(c.send(&ctl.endpoint));
        }
    }
}
