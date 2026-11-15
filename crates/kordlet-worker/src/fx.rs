//! The `fx` process: custody of signing keys and credentials, away from agent sessions (`ARCHITECTURE.md` 5.4, 8.5,
//! P8-02).
//!
//! `kordlet fx --config <file>` reads the custody directory layout (intent records, receipts), the controller's
//! permit public key and the epoch, opens the intent store (0700) and reports that it is ready. Effects are performed
//! by `kordlet_targets::effects::executor::perform`, each on a permit checked here; the serving loop over the local IPC
//! of `kordlet_net::ipc` (one peer: the worker) arrives with the drivers that use it. Target and publication
//! credentials stay in slots only this process reads.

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
        let section: toml::Table = toml::from_str(&format!(
            "[p]\npreset = \"openai-compatible\"\nendpoint = \"{}\"\nmodel = \"small\"\ncost_basis = \"metered\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 20\nloopback_unauthenticated = true\n",
            server.url()
        ))
        .unwrap();
        let providers =
            kordlet_exec::apiloop::transport::ApiProviders::from_section(Some(&serde_json::to_value(section).unwrap()))
                .unwrap();
        let model = kordlet_exec::apiloop::transport::HttpModel::new(
            providers.get("p").unwrap().clone(),
            kordlet_testkit::sut::test_grant(),
            None,
        )
        .unwrap();
        (server, model)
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
}
