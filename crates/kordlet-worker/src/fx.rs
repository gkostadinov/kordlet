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
//! service ([`FxControl`], served to the worker's process tree only) with the controller's sealed `KeyLease` frames,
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

/// The broker's sessions in the `fx` process (P5-04): each leased session gets its own directory (0700) under the
/// broker's root, holding the one socket it reaches the broker through, served only to the session's own process tree
/// (`kordlet_exec::broker::serve_session`). The key stays in the broker's memory; the directory holds nothing but the
/// socket, and is removed when the session ends, with the key.
pub struct BrokerHost {
    broker: std::sync::Arc<std::sync::Mutex<kordlet_exec::broker::Broker>>,
    root: PathBuf,
    sessions: std::collections::BTreeMap<String, OpenSession>,
}

struct OpenSession {
    dir: PathBuf,
    stopper: kordlet_net::ipc::Stopper,
    serving: std::thread::JoinHandle<()>,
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

impl BrokerHost {
    /// The broker's sessions under `root`, which is made private (0700).
    pub fn new(root: &Path) -> std::io::Result<BrokerHost> {
        kordlet_proc::private_dir(root)?;
        Ok(BrokerHost {
            broker: Default::default(),
            root: root.to_path_buf(),
            sessions: Default::default(),
        })
    }

    /// Takes `lease` and opens its session's socket, serving its turns to `provider` for the session's process tree
    /// rooted at `session_root` only. Answers the endpoint the session's executor is given (its only way to the
    /// provider). A lease the broker refuses (no price, a cap that is not a number) or one for another provider than
    /// `provider` opens nothing and keeps no key.
    pub fn open(
        &mut self,
        lease: kordlet_exec::broker::KeyLease,
        provider: kordlet_exec::apiloop::transport::HttpModel,
        session_root: kordlet_proc::tree::ProcIdentity,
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
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).lease(lease)?;
        let dir = self.root.join(&id);
        let opened = kordlet_exec::broker::TurnService::new(self.broker.clone(), &id, provider)
            .map_err(OpenError::from)
            .and_then(|service| {
                kordlet_proc::private_dir(&dir)?;
                let endpoint = kordlet_net::ipc::Endpoint::in_dir(&dir, "turns");
                let listener = kordlet_net::ipc::bind(&endpoint)?;
                let stopper = listener.stopper();
                let serving = std::thread::Builder::new()
                    .name("kordlet-fx-broker".into())
                    .spawn(move || kordlet_exec::broker::serve_session(listener, session_root, service))?;
                Ok((
                    endpoint,
                    OpenSession {
                        dir: dir.clone(),
                        stopper,
                        serving,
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

    /// Ends a session: its socket stops and its directory goes, its key is dropped, and what it used is answered for
    /// the controller. `None` for a session that is not open.
    pub fn end(&mut self, session: &str) -> Option<kordlet_exec::broker::SessionUsage> {
        let open = self.sessions.remove(session)?;
        open.stopper.stop();
        let _ = open.serving.join();
        let _ = std::fs::remove_dir_all(&open.dir);
        self.broker.lock().unwrap_or_else(|p| p.into_inner()).end(session)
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
/// terms (session, provider, models, cap, price), sealed to this `fx` process so the worker that relays the frame
/// neither reads the key nor changes the terms. An implementation answers the lease only for the frame it was sealed
/// with: the frame's attempt, slot and expiry are bound into the seal.
pub trait Unseal: Send + Sync {
    fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String>;
}

/// The model of a provider the `fx` process sends to, by the provider id a lease names; `None` for one it does not
/// know.
pub type ProviderModels = Box<dyn Fn(&str) -> Option<kordlet_exec::apiloop::transport::HttpModel> + Send + Sync>;

/// The `fx` control service the worker opens and ends broker sessions through (P5-04): served only to the worker's
/// process tree ([`serve_control`]). Requests:
///
/// - `{"op": "open", "lease": <KeyLease frame>, "session_root": {"pid", "start"}}` unseals the frame and opens the
///   session's socket for the process tree rooted at `session_root`, which must be alive and inside the worker's own
///   tree: `{"ok": true, "session", "endpoint"}`. An expired frame, a seal that does not open, a provider `fx` does not
///   know and a lease the broker refuses open nothing.
/// - `{"op": "end", "session"}` ends it: `{"ok": true, "usage": {"requests", "input_tokens", "output_tokens",
///   "cost_usd"}}`.
///
/// Every refusal is `{"ok": false, "error"}`; no answer or error carries the key.
pub struct FxControl {
    host: std::sync::Mutex<BrokerHost>,
    unseal: Box<dyn Unseal>,
    models: ProviderModels,
    worker_root: kordlet_proc::tree::ProcIdentity,
}

impl FxControl {
    /// The control service of `host` for the worker whose process tree is rooted at `worker_root`.
    pub fn new(
        host: BrokerHost,
        unseal: Box<dyn Unseal>,
        models: ProviderModels,
        worker_root: kordlet_proc::tree::ProcIdentity,
    ) -> FxControl {
        FxControl {
            host: std::sync::Mutex::new(host),
            unseal,
            models,
            worker_root,
        }
    }

    /// Answers one control request.
    pub fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        let answer = match req.get("op").and_then(serde_json::Value::as_str) {
            Some("open") => self.open(req),
            Some("end") => self.end(req),
            _ => Err("the request names no operation `fx` knows".to_string()),
        };
        answer.unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error}))
    }

    fn open(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let frame: kordlet_types::link::KeyLease = req
            .get("lease")
            .cloned()
            .and_then(|f| serde_json::from_value(f).ok())
            .ok_or("the request carries no key lease")?;
        if frame.expires_at_us <= kordlet_proc::clock::wall_us().0 {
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
        if !kordlet_proc::tree::alive(&session_root)
            || !kordlet_proc::tree::is_in_tree(session_root.pid, &self.worker_root)
        {
            return Err("the session's process is not the worker's".into());
        }
        let lease = self
            .unseal
            .unseal(&frame)
            .map_err(|_| "the key lease does not open".to_string())?;
        let model = (self.models)(&lease.provider).ok_or("the lease names a provider `fx` does not send to")?;
        let session = lease.session_id.clone();
        let endpoint = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open(lease, model, session_root)
            .map_err(|e| e.to_string())?;
        let endpoint = match endpoint {
            kordlet_net::ipc::Endpoint::Unix(path) => serde_json::json!(path.to_string_lossy()),
            kordlet_net::ipc::Endpoint::Pipe(name) => serde_json::json!(name),
        };
        Ok(serde_json::json!({"ok": true, "session": session, "endpoint": endpoint}))
    }

    fn end(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let session = req
            .get("session")
            .and_then(serde_json::Value::as_str)
            .ok_or("the request names no session")?;
        let usage = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .end(session)
            .ok_or("the session is not open")?;
        Ok(
            serde_json::json!({"ok": true, "usage": {"requests": usage.requests, "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens, "cost_usd": usage.cost_usd}}),
        )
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

/// Serves `control` on `listener` until its stopper is used, to the current user's processes inside the worker's
/// process tree only.
pub fn serve_control(listener: kordlet_net::ipc::LocalListener, control: FxControl) {
    let rule = kordlet_net::ipc::PeerRule::in_tree(control.worker_root);
    kordlet_net::ipc::serve(
        listener,
        rule,
        move |_peer: &kordlet_proc::PeerCred, req: serde_json::Value| control.handle(&req),
    );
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
        }
    }

    /// One turn of `session` through `endpoint`: the tool the model called, or why the turn failed.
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

    // Each leased session gets its own private directory with the one socket it reaches the broker through, and that
    // socket carries only its own session's turns. Ending a session removes its directory and drops its key, and
    // answers what it used. No file under the broker's root ever holds the key. A lease without a price, or for another
    // provider than the session's, opens nothing and keeps no key.
    #[test]
    fn each_session_has_its_own_socket_and_ending_it_removes_the_socket_and_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let (server, model) = provider(dir.path());
        let root = dir.path().join("broker");
        let mut host = BrokerHost::new(&root).unwrap();
        let me = || kordlet_proc::tree::current().unwrap();
        let a = host.open(lease("sess-a"), model, me()).unwrap();
        let (_, model_b) = provider(&dir.path().join("b"));
        let b = host.open(lease("sess-b"), model_b, me()).unwrap();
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
            host.open(lease("sess-a"), provider(&dir.path().join("c")).1, me()),
            Err(OpenError::AlreadyOpen)
        ));
        assert!(matches!(
            host.open(lease("../escape"), provider(&dir.path().join("d")).1, me()),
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
                host.open(refused, provider(&dir.path().join(id)).1, me()),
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

    // A process outside the session's process tree is refused before its request is read: nothing reaches the
    // provider.
    #[cfg(unix)]
    #[test]
    fn a_process_outside_the_sessions_tree_is_refused_before_its_request_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (server, model) = provider(dir.path());
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let root = kordlet_proc::tree::identity(child.id()).expect("the session's root process");
        let mut host = BrokerHost::new(&dir.path().join("broker")).unwrap();
        let endpoint = host.open(lease("sess-a"), model, root).unwrap();
        let refused = turn(&endpoint, "sess-a").unwrap_err();
        assert!(refused.contains("could not be reached"), "{refused}");
        assert!(server.requests().is_empty(), "nothing was sent");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A stand-in seal: `sealed` is `<session>/<provider>`, and it opens only for the slot `metered/p`.
    struct TestSeal;

    impl Unseal for TestSeal {
        fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String> {
            if frame.slot != "metered/p" {
                return Err("sealed for another slot".into());
            }
            let (session, provider) = frame.sealed.split_once('/').ok_or("not sealed")?;
            Ok(kordlet_exec::broker::KeyLease {
                provider: provider.into(),
                ..lease(session)
            })
        }
    }

    /// A lease frame for `sealed`, expiring `in_s` seconds from now.
    fn frame(sealed: &str, in_s: i64) -> serde_json::Value {
        serde_json::to_value(kordlet_types::link::KeyLease {
            attempt: kordlet_types::link::AttemptRef {
                step_id: "job-1".into(),
                attempt: 1,
            },
            slot: "metered/p".into(),
            sealed: sealed.into(),
            expires_at_us: kordlet_proc::clock::wall_us().0 + in_s * 1_000_000,
        })
        .unwrap()
    }

    fn identity(id: kordlet_proc::tree::ProcIdentity) -> serde_json::Value {
        serde_json::json!({"pid": id.pid, "start": id.start})
    }

    /// `fx`'s control service for the worker rooted at `worker`, sending to the forge at `url`, served on a private
    /// socket under `dir`.
    fn control(
        dir: &Path,
        url: String,
        worker: kordlet_proc::tree::ProcIdentity,
    ) -> (kordlet_net::ipc::Endpoint, kordlet_net::ipc::Stopper) {
        control_with(dir, url, worker, Box::new(TestSeal))
    }

    /// [`control`] opening frames with `unseal`.
    fn control_with(
        dir: &Path,
        url: String,
        worker: kordlet_proc::tree::ProcIdentity,
        unseal: Box<dyn Unseal>,
    ) -> (kordlet_net::ipc::Endpoint, kordlet_net::ipc::Stopper) {
        let models: ProviderModels = Box::new(move |id: &str| (id == "p").then(|| http_model(&url)));
        let control = FxControl::new(BrokerHost::new(&dir.join("broker")).unwrap(), unseal, models, worker);
        kordlet_proc::private_dir(&dir.join("control")).unwrap();
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(&dir.join("control"), "fx");
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        std::thread::spawn(move || serve_control(listener, control));
        (endpoint, stopper)
    }

    // The worker opens a session from the controller's sealed lease frame for a process of its own tree, and the
    // session's turns go through the socket `fx` answers; ending it answers its usage. An expired frame, a seal that
    // does not open, a provider `fx` does not send to, a lease the broker refuses, and a session root outside the
    // worker's tree or no longer alive open nothing, and no answer carries the key.
    #[test]
    fn the_worker_opens_and_ends_a_session_from_a_sealed_lease_through_the_control_socket() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let me = kordlet_proc::tree::current().unwrap();
        let (ctl, stopper) = control(dir.path(), server.url(), me);
        let open = |lease: serde_json::Value, root: serde_json::Value| {
            kordlet_net::ipc::call(
                &ctl,
                &serde_json::json!({"op": "open", "lease": lease, "session_root": root}),
            )
            .unwrap()
        };
        let opened = open(frame("sess-a/p", 60), identity(me));
        assert_eq!(opened["ok"], true, "{opened}");
        let endpoint = kordlet_net::ipc::Endpoint::Unix(opened["endpoint"].as_str().unwrap().into());
        assert_eq!(turn(&endpoint, "sess-a").unwrap(), "finish");
        let mut slot = frame("sess-b/p", 60);
        slot["slot"] = serde_json::json!("metered/other");
        let stale = kordlet_proc::tree::ProcIdentity {
            start: me.start + 1,
            ..me
        };
        // The test's parent: alive, and outside the tree rooted at the test.
        let parent = kordlet_proc::tree::process(me.pid).unwrap().ppid;
        let outside = kordlet_proc::tree::identity(parent).expect("the parent process");
        for (lease, root, why) in [
            (frame("sess-b/p", -1), identity(me), "expired"),
            (slot, identity(me), "does not open"),
            (frame("sess-b/q", 60), identity(me), "does not send to"),
            (frame("sess b/p", 60), identity(me), "session id"),
            (frame("sess-b/p", 60), identity(outside), "not the worker's"),
            (frame("sess-b/p", 60), identity(stale), "not the worker's"),
            (
                frame("sess-b/p", 60),
                serde_json::json!({"pid": "x"}),
                "process identity",
            ),
        ] {
            let refused = open(lease, root);
            assert_eq!(refused["ok"], false, "{why}: {refused}");
            assert!(refused["error"].as_str().unwrap().contains(why), "{why}: {refused}");
            assert!(!refused.to_string().contains(CANARY));
        }
        assert!(!dir.path().join("broker").join("sess-b").exists(), "nothing was opened");
        let unknown = kordlet_net::ipc::call(&ctl, &serde_json::json!({"op": "lease"})).unwrap();
        assert_eq!(unknown["ok"], false);
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        let ended = kordlet_net::ipc::call(&ctl, &end).unwrap();
        assert_eq!(ended["usage"]["requests"], 1, "{ended}");
        assert!(!dir.path().join("broker").join("sess-a").exists());
        assert_eq!(kordlet_net::ipc::call(&ctl, &end).unwrap()["ok"], false, "ended once");
        assert_eq!(server.requests().len(), 1);
        stopper.stop();
    }

    // Only the worker's process tree reaches the control socket: anyone else is turned away before its request is
    // read, and nothing is opened.
    #[cfg(unix)]
    #[test]
    fn a_process_outside_the_workers_tree_cannot_reach_the_control_socket() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let mut worker = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let root = kordlet_proc::tree::identity(worker.id()).unwrap();
        let (ctl, stopper) = control(dir.path(), server.url(), root);
        let me = kordlet_proc::tree::current().unwrap();
        let req = serde_json::json!({"op": "open", "lease": frame("sess-a/p", 60), "session_root": identity(me)});
        assert!(kordlet_net::ipc::call(&ctl, &req).is_err());
        assert!(!dir.path().join("broker").join("sess-a").exists());
        assert!(server.requests().is_empty());
        let _ = worker.kill();
        let _ = worker.wait();
        stopper.stop();
    }

    /// The controller's frame of `lease` for attempt `n` of `job-1`, sealed to `to`, expiring at `expires_at_us`.
    fn sealed(
        lease: &kordlet_exec::broker::KeyLease,
        to: &kordlet_secrets::seal::SealKey,
        n: i64,
        expires_at_us: i64,
    ) -> kordlet_types::link::KeyLease {
        kordlet_exec::broker::seal_for_fx(
            lease,
            to,
            kordlet_types::link::AttemptRef {
                step_id: "job-1".into(),
                attempt: n,
            },
            &"metered/p".parse().unwrap(),
            expires_at_us,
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
        let frame = sealed(&lease("sess-a"), &to, 1, NOW + 60_000_000);
        assert!(!frame.sealed.contains(CANARY) && !serde_json::to_string(&frame).unwrap().contains(CANARY));
        let mut tampered = frame.clone();
        // A character inside the tag, changed to another.
        let at = tampered.sealed.len() - 3;
        let flip = if &tampered.sealed[at..at + 1] == "A" { "B" } else { "A" };
        tampered.sealed.replace_range(at..at + 1, flip);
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
            (sealed(&lease("sess-x"), &to, 1, NOW), "expired"),
        ] {
            assert!(leases.unseal(&bad).is_err(), "{what}");
        }
        let opened = leases.unseal(&frame).unwrap();
        assert_eq!(
            (
                opened.session_id.as_str(),
                opened.provider.as_str(),
                opened.spend_cap_usd
            ),
            ("sess-a", "p", 1.0)
        );
        assert_eq!(opened.key.expose(), CANARY.as_bytes());
        assert_eq!(opened.price, lease("sess-a").price);
        let replay = leases.unseal(&frame).unwrap_err();
        assert!(replay.contains("opened already"), "{replay}");
        assert!(!replay.contains(CANARY));
    }

    // Through the control socket: the worker opens a session with the controller's sealed frame, ends it, and a
    // replay of the same frame opens nothing again, so a key is never leased twice on one frame.
    #[test]
    fn a_replayed_lease_frame_opens_no_second_session() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let me = kordlet_proc::tree::current().unwrap();
        let key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let to = key.seal_key();
        let (ctl, stopper) = control_with(dir.path(), server.url(), me, Box::new(SealedLeases::new(key)));
        let frame = sealed(&lease("sess-a"), &to, 1, kordlet_proc::clock::wall_us().0 + 60_000_000);
        let open = serde_json::json!({"op": "open", "lease": frame, "session_root": identity(me)});
        let opened = kordlet_net::ipc::call(&ctl, &open).unwrap();
        assert_eq!(opened["ok"], true, "{opened}");
        let endpoint = kordlet_net::ipc::Endpoint::Unix(opened["endpoint"].as_str().unwrap().into());
        assert_eq!(turn(&endpoint, "sess-a").unwrap(), "finish");
        let end = serde_json::json!({"op": "end", "session": "sess-a"});
        assert_eq!(kordlet_net::ipc::call(&ctl, &end).unwrap()["ok"], true);
        let replayed = kordlet_net::ipc::call(&ctl, &open).unwrap();
        assert_eq!(replayed["ok"], false, "{replayed}");
        assert!(!dir.path().join("broker").join("sess-a").exists());
        assert_eq!(server.requests().len(), 1);
        stopper.stop();
    }
}
