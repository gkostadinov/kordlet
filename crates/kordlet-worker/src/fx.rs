//! The `fx` process: custody of signing keys and credentials, away from agent sessions (`ARCHITECTURE.md` 5.4, 8.5,
//! P8-02).
//!
//! `kordlet fx --config <file>` reads the custody directory layout (intent records, receipts), the controller's
//! permit public key and the epoch, opens the intent store (0700) and reports that it is ready. With a `[custody]`
//! table it serves effects to the controller process ([`EffectHost`], ops `targets`, `effect` and `effect-status`):
//! each is performed by `kordlet_targets::effects::executor::perform` through the driver of a target enrolled in
//! `[[custody.targets]]`, on a permit checked here, and answered with a receipt signed by this process's receipt key.
//! Target credentials stay with this process's OS user and its custody store; no target, no effect.
//!
//! The credential broker's sessions live here too ([`BrokerHost`]): `fx`, the controller and the eval role run as one
//! dedicated OS user on the controller's host, and the controller opens, relays and ends brokered sessions through
//! the control service ([`FxControl`], served to the controller process itself only) with sealed `KeyLease` frames.
//! A worker's session sends its turns up its worker channel; the key never leaves this host.
//!
//! With a `[custody]` table ([`FxCustody`]) the process serves that control service until its parent goes: the
//! controller starts `kordlet fx` as its child, naming itself (`--parent-pid`, `--parent-start`), and restarts it when
//! it dies. `fx` refuses to start unless that process is its parent (`kordlet_proc::tree::tie_to_parent`), serves it
//! only (`kordlet_net::ipc::PeerRule::process_of`), and exits once it has gone: on Linux the kernel sends it `SIGTERM`
//! (`PR_SET_PDEATHSIG`), on macOS a kqueue `NOTE_EXIT` event stops it (`kordlet_proc::tree::wait_exit`). So a
//! restarted controller always finds the socket free. Each start has its own boot id ([`FxControl::boot`]): the
//! controller notices a restart by it, since every session ends with the process. Its X25519 key (the one the controller seals leases to) is made once in its custody store
//! and read afterwards; its public half is printed at start for the controller's `custody.fx_seal_key`. Live sessions
//! end with the process; their frames stay spent ([`SpentFrames`]).
//!
//! The same control service holds the controller's two signing keys in that custody store ([`SigningKeys`]): the
//! fleet release key ([`FLEET_KEY_SLOT`], `kordlet/release/v1`) and the permit key ([`PERMIT_KEY_SLOT`],
//! `kordlet/permit/v1`). Each is made inside this process once, on the owner's command relayed by the controller
//! (`key-init`), and only its public half ever leaves it. `fx` signs a permit the controller's approvals service built
//! after the domain authorized it (`sign-permit`), and signs a fleet release manifest only on such a permit for exactly
//! that manifest (`sign-release`, checked by `kordlet_targets::effects::permit::check` and spent once).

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
    /// The credential broker's settings; without them `fx` serves no broker.
    pub custody: Option<FxCustody>,
}

/// `[custody]`: where `fx` serves the credential broker, and what it sends where.
#[derive(Debug, Clone, PartialEq)]
pub struct FxCustody {
    /// The control socket, in a private directory; the controller's `custody.fx_socket` names the same path.
    pub socket: PathBuf,
    /// The spent-lease store's directory ([`SpentFrames`]).
    pub spent_dir: PathBuf,
    /// The custody store (`kordlet_secrets::file::FileStore`) that holds `fx`'s X25519 key.
    pub store_dir: PathBuf,
    /// The slot of that key, made on the first start.
    pub key_slot: String,
    /// The providers `fx` sends to, by id: each one's model-provider settings and the slot its key comes from.
    pub providers: serde_json::Value,
    /// The targets `fx` performs effects on (`[[custody.targets]]`, `kordlet_targets::driver::configured`), as JSON.
    pub targets: Vec<serde_json::Value>,
    /// The private directory hash-pinned artifacts are staged in; required with targets.
    pub stage_dir: Option<PathBuf>,
    /// The intent records and receipts of effects (the configuration's own `intent_dir` and `receipts_dir`).
    pub intent_dir: PathBuf,
    pub receipts_dir: PathBuf,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    intent_dir: PathBuf,
    receipts_dir: PathBuf,
    permit_key: String,
    epoch: u64,
    custody: Option<RawCustody>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCustody {
    socket: PathBuf,
    spent_dir: PathBuf,
    store_dir: PathBuf,
    key_slot: String,
    #[serde(default)]
    providers: toml::Table,
    #[serde(default)]
    targets: Vec<toml::Table>,
    #[serde(default)]
    stage_dir: Option<PathBuf>,
}

/// Parses the configuration: absolute directories and a well-formed key, and with `[custody]` absolute paths, a slot
/// name, and each provider with a `slot` and settings `kordlet_exec::apiloop::transport::ApiProviders` accepts.
pub fn parse_config(text: &str) -> Result<FxConfig, String> {
    let raw: Raw = toml::from_str(text).map_err(|e| e.message().to_string())?;
    if !raw.intent_dir.is_absolute() || !raw.receipts_dir.is_absolute() {
        return Err("the custody directories are absolute paths".into());
    }
    if kordlet_secrets::sign::PublicKey::from_hex(&raw.permit_key).is_none() {
        return Err("permit_key is not a public key".into());
    }
    let custody = match raw.custody {
        None => None,
        Some(c) => {
            if ![&c.socket, &c.spent_dir, &c.store_dir].iter().all(|p| p.is_absolute()) {
                return Err("custody.socket, spent_dir and store_dir are absolute paths".into());
            }
            c.key_slot
                .parse::<kordlet_secrets::Slot>()
                .map_err(|_| "custody.key_slot is not a slot name".to_string())?;
            let providers = serde_json::to_value(&c.providers).map_err(|e| e.to_string())?;
            provider_routes(&providers)?;
            let targets = c
                .targets
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let stage = match (&c.stage_dir, targets.is_empty()) {
                (Some(dir), _) if dir.is_absolute() => dir.clone(),
                (Some(_), _) => return Err("custody.stage_dir is an absolute path".into()),
                (None, true) => c.store_dir.join("stage"),
                (None, false) => return Err("custody.stage_dir names where fx stages artifacts for its targets".into()),
            };
            kordlet_targets::driver::configured(
                &targets,
                std::sync::Arc::new(kordlet_proc::run::SystemRunner),
                &stage,
                std::sync::Arc::new(kordlet_secrets::file::FileStore::new(&c.store_dir)),
            )?;
            Some(FxCustody {
                socket: c.socket,
                spent_dir: c.spent_dir,
                store_dir: c.store_dir,
                key_slot: c.key_slot,
                providers,
                targets,
                stage_dir: c.stage_dir,
                intent_dir: raw.intent_dir.clone(),
                receipts_dir: raw.receipts_dir.clone(),
            })
        }
    };
    Ok(FxConfig {
        intent_dir: raw.intent_dir,
        receipts_dir: raw.receipts_dir,
        permit_key: raw.permit_key,
        epoch: raw.epoch,
        custody,
    })
}

/// Each configured provider's settings and the slot its key comes from: `{"<id>": {"slot", ...settings}}`.
fn provider_routes(
    providers: &serde_json::Value,
) -> Result<std::collections::BTreeMap<String, (kordlet_exec::apiloop::transport::ApiProvider, String)>, String> {
    let mut out = std::collections::BTreeMap::new();
    let Some(table) = providers.as_object() else {
        return Ok(out);
    };
    for (id, entry) in table {
        let mut entry = entry.clone();
        let slot = entry
            .as_object_mut()
            .and_then(|e| e.remove("slot"))
            .and_then(|s| s.as_str().map(str::to_string))
            .ok_or_else(|| format!("custody.providers.{id}.slot names the slot of its key"))?;
        slot.parse::<kordlet_secrets::Slot>()
            .map_err(|_| format!("custody.providers.{id}.slot is not a slot name"))?;
        let section = serde_json::json!({ id: entry });
        let parsed = kordlet_exec::apiloop::transport::ApiProviders::from_section(Some(&section))?;
        let provider = parsed
            .get(id)
            .cloned()
            .ok_or_else(|| format!("custody.providers.{id} is not a provider"))?;
        out.insert(id.clone(), (provider, slot));
    }
    Ok(out)
}

/// Runs the `fx` process with a grant issued by the binary. `parent` is the process that started it, as that process
/// named itself; custody is served only for it.
pub fn run(grant: LiveGrant, config: &Path, parent: Option<kordlet_proc::tree::ProcIdentity>) -> ExitCode {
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
    if let Err(e) = kordlet_targets::effects::intent::IntentStore::open(&parsed.intent_dir) {
        eprintln!("kordlet fx: {e}");
        return ExitCode::FAILURE;
    }
    let Some(custody) = parsed.custody else {
        println!("{}", serde_json::json!({"custody": "ready", "epoch": parsed.epoch}));
        return ExitCode::SUCCESS;
    };
    let Some(parent) = parent else {
        eprintln!("kordlet fx: custody is served only for the parent named by --parent-pid and --parent-start");
        return ExitCode::FAILURE;
    };
    match serve_custody(grant, &custody, parsed.epoch, parent) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kordlet fx: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `fx`'s X25519 key in the custody store's `slot`: read, or made on the first start.
pub fn open_key(
    store: &dyn kordlet_secrets::SecretStore,
    grant: &LiveGrant,
    slot: &kordlet_secrets::Slot,
) -> Result<kordlet_secrets::seal::OpenKey, String> {
    match kordlet_secrets::seal::OpenKey::from_store(store, grant, slot) {
        Ok(key) => Ok(key),
        Err(kordlet_secrets::SecretError::NotFound) => {
            kordlet_secrets::seal::OpenKey::create_in(store, grant, slot, &mut kordlet_secrets::sign::OsEntropy)
                .map_err(|e| format!("fx's key cannot be made: {e}"))
        }
        Err(e) => Err(format!("fx's key cannot be read: {e}")),
    }
}

/// The control service of `custody`, for `parent`.
pub fn custody_control(
    grant: &LiveGrant,
    custody: &FxCustody,
    epoch: u64,
    parent: kordlet_proc::tree::ProcIdentity,
) -> Result<(FxControl, kordlet_secrets::seal::SealKey), String> {
    let store = kordlet_secrets::file::FileStore::new(&custody.store_dir);
    let slot: kordlet_secrets::Slot = custody
        .key_slot
        .parse()
        .map_err(|_| "custody.key_slot is not a slot name")?;
    let key = open_key(&store, grant, &slot)?;
    let seal_key = key.seal_key();
    let spent = SpentFrames::open(&custody.spent_dir).map_err(|e| format!("the spent-lease store: {e}"))?;
    let routes = provider_routes(&custody.providers)?;
    let grant_keys = grant.clone();
    let grant = grant.clone();
    let models: ProviderModels = Box::new(move |id: &str| {
        let (provider, slot) = routes.get(id)?;
        let model = kordlet_exec::apiloop::transport::HttpModel::new(provider.clone(), grant.clone(), None).ok()?;
        Some(ProviderRoute {
            model,
            slot: slot.clone(),
        })
    });
    let stage = custody
        .stage_dir
        .clone()
        .unwrap_or_else(|| custody.store_dir.join("stage"));
    if !custody.targets.is_empty() {
        kordlet_proc::private_dir(&stage).map_err(|e| format!("the stage directory: {e}"))?;
    }
    // A target's credentials (a git remote's or the forge's token, a deploy's) come from this process's own custody
    // store, read only when its driver runs the one command that needs them.
    let (targets, described) = kordlet_targets::driver::configured(
        &custody.targets,
        std::sync::Arc::new(kordlet_proc::run::SystemRunner),
        &stage,
        std::sync::Arc::new(kordlet_secrets::file::FileStore::new(&custody.store_dir)),
    )?;
    let effects = EffectHost::new(
        targets,
        described,
        kordlet_targets::effects::intent::IntentStore::open(&custody.intent_dir)
            .map_err(|e| format!("the intent store: {e}"))?,
        custody.receipts_dir.clone(),
        kordlet_secrets::file::FileStore::new(&custody.store_dir),
        grant_keys.clone(),
        epoch,
    )?;
    let control = FxControl::new(
        BrokerHost::new(),
        Box::new(SealedLeases::new(key)),
        models,
        parent,
        spent,
    )
    .with_keys(SigningKeys::new(store, grant_keys, epoch))
    .with_effects(effects);
    Ok((control, seal_key))
}

/// Serves the credential broker for `parent` (the controller that started `fx`, as it named itself) until it has
/// gone; refused unless it is this process's parent.
fn serve_custody(
    grant: LiveGrant,
    custody: &FxCustody,
    epoch: u64,
    parent: kordlet_proc::tree::ProcIdentity,
) -> Result<(), String> {
    kordlet_proc::tree::tie_to_parent(&parent).map_err(|_| "fx's parent is not the process named".to_string())?;
    let (control, seal_key) = custody_control(&grant, custody, epoch, parent)?;
    let endpoint = kordlet_net::ipc::Endpoint::Unix(custody.socket.clone());
    let listener = kordlet_net::ipc::bind(&endpoint).map_err(|e| format!("the control socket: {e}"))?;
    let stopper = listener.stopper();
    // Once the parent has gone fx exits, so the controller that starts the next one finds the socket free. How it
    // learns of that is printed (`parent_watch`): the kernel's parent-death signal on Linux, a kqueue event on macOS,
    // and only where neither is had, a look every second.
    // On Linux the parent-death signal (set by `tie_to_parent`) is the only watch: no thread looks. Elsewhere a kqueue
    // event, with no look-every-second behind it; only where no event can be registered does fx look every second
    // (`poll`).
    let parent_watch = if cfg!(any(target_os = "linux", target_os = "android")) {
        drop(stopper);
        "pdeathsig"
    } else {
        let watch = kordlet_proc::tree::watch_exit(&parent);
        let kind = watch.kind();
        std::thread::Builder::new()
            .name("kordlet-fx-parent".into())
            .spawn(move || {
                watch.wait_without_fallback();
                stopper.stop();
            })
            .map_err(|e| e.to_string())?;
        kind
    };
    println!(
        "{}",
        serde_json::json!({"custody": "serving", "epoch": epoch, "seal_key": seal_key.to_hex(),
            "parent": parent.pid, "boot": control.boot(), "parent_watch": parent_watch})
    );
    serve_control(listener, std::sync::Arc::new(control)).map_err(|e| e.to_string())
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

/// The longest a key lease may run: a frame expiring later is refused, which also bounds how long `fx` keeps a spent
/// frame.
pub const MAX_LEASE_US: i64 = 12 * 3_600 * 1_000_000;

/// The most spent frames `fx` keeps at once; past it every open is refused until frames expire.
pub const MAX_SPENT: usize = 65_536;

/// How long `fx` keeps the usage of a session that ended on its own for the controller's `end`, and how many.
pub const REAPED_KEEP_US: i64 = 24 * 3_600 * 1_000_000;
pub const MAX_REAPED: usize = 4_096;

/// How long past its expiry, by the latest time `fx` has seen, a spent frame is kept: a wall clock stepped back by up
/// to this much cannot make a purged frame open again.
pub const SPENT_MARGIN_US: i64 = 24 * 3_600 * 1_000_000;

/// The lease frames `fx` has opened, kept in `fx`'s private store (a 0700 directory, the file 0600, written
/// atomically: the file is synced before it is renamed, which on macOS is `F_FULLFSYNC`, and the directory after), so a
/// frame opens once even across a restart of `fx` or of the controller. A frame is named by the SHA-256 of its
/// attempt, slot and expiry (the seal's associated data). A frame stays spent for as long as it is kept, whatever the
/// clock says; it is purged only once it expired [`SPENT_MARGIN_US`] before the latest time `fx` has seen (kept with
/// the frames), so a wall clock stepped back never purges. A store that cannot be read is refused rather than started
/// empty, and a spend that cannot be written opens nothing.
pub struct SpentFrames {
    path: PathBuf,
    store: SpentStore,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SpentStore {
    /// The latest wall-clock time a spend was made at.
    max_seen_us: i64,
    spent: std::collections::BTreeMap<String, i64>,
}

impl SpentFrames {
    /// The store in `dir` (made private), with what an earlier run spent.
    pub fn open(dir: &Path) -> std::io::Result<SpentFrames> {
        kordlet_proc::private_dir(dir)?;
        let path = dir.join("spent-leases.json");
        let store = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "the spent-lease store is corrupt")
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SpentStore::default(),
            Err(e) => return Err(e),
        };
        Ok(SpentFrames { path, store })
    }

    /// The name of `frame` in the store.
    pub fn id_of(frame: &kordlet_types::link::KeyLease) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(kordlet_secrets::seal::lease_aad(
            &frame.attempt,
            &frame.slot,
            frame.expires_at_us,
        )))
    }

    /// Whether `id` was spent: kept frames are spent whatever the clock says now.
    pub fn is_spent(&self, id: &str) -> bool {
        self.store.spent.contains_key(id)
    }

    /// Spends `id` (expiring at `expires_at_us`) at `now_us`: `Ok(false)` when it was spent already, an error when the
    /// store is full or cannot be written (then nothing is spent).
    pub fn spend(&mut self, id: &str, expires_at_us: i64, now_us: i64) -> Result<bool, String> {
        if self.store.spent.contains_key(id) {
            return Ok(false);
        }
        let before = (self.store.max_seen_us, self.store.spent.clone());
        self.store.max_seen_us = self.store.max_seen_us.max(now_us);
        let horizon = self.store.max_seen_us.saturating_sub(SPENT_MARGIN_US);
        self.store.spent.retain(|_, expires| *expires > horizon);
        if self.store.spent.len() >= MAX_SPENT {
            (self.store.max_seen_us, self.store.spent) = before;
            return Err("fx holds as many spent leases as it keeps; retry once some expire".into());
        }
        self.store.spent.insert(id.to_string(), expires_at_us);
        let written = serde_json::to_vec(&self.store)
            .map_err(|_| "the spent-lease store cannot be written".to_string())
            .and_then(|bytes| {
                kordlet_proc::atomic_write(&self.path, &bytes, true)
                    .map_err(|_| "the spent-lease store cannot be written".to_string())
            });
        if let Err(e) = written {
            (self.store.max_seen_us, self.store.spent) = before;
            return Err(e);
        }
        Ok(true)
    }

    /// Frames kept now.
    pub fn len(&self) -> usize {
        self.store.spent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.spent.is_empty()
    }
}

/// The `fx` control service the controller opens, carries and ends broker sessions through (P5-04): served to the
/// controller process itself only, by user and exact process ([`serve_control`]). Requests:
///
/// - `{"op": "open", "lease": <KeyLease frame>, "boot"?}` unseals the frame and opens its session: `{"ok": true,
///   "session"}`. An open naming another start's `boot` id is refused before the frame is spent. An expired frame, one running longer than [`MAX_LEASE_US`], a frame opened before (even if its session has ended,
///   and across restarts: [`SpentFrames`]), a seal that does not open, a lease whose slot or expiry is not the
///   frame's, a provider `fx` does not send to or whose key is of another slot, and a lease the broker refuses open
///   nothing.
/// - `{"op": "turn", "session", "attempt": {"step_id", "attempt"}, "body"}` carries one turn of the session opened for
///   that attempt: the broker's answer (`{"ok": true, "response"}` or `{"ok": false, "error"}`) with the session's
///   `usage` so far.
/// - `{"op": "end", "session"}` ends it: `{"ok": true, "usage": {"requests", "input_tokens", "output_tokens",
///   "cost_usd"}}`. A session that ended on its own (its lease expired) is answered from what the sweep kept, for
///   [`REAPED_KEEP_US`].
/// - `{"op": "boot"}` answers this start's boot id: `{"ok": true, "boot"}`. A restart has another, and holds none of
///   the sessions before it.
/// - `{"op": "keys"}`, `{"op": "key-init", "key": "fleet"|"permit"}`, `{"op": "sign-permit", "permit"}` and
///   `{"op": "sign-release", "manifest", "permit", "signature"}` are the signing keys' ([`SigningKeys::handle`]).
/// - `{"op": "targets"}`, `{"op": "effect", "permit", "signature", "payload", "fences"?}` and
///   `{"op": "effect-status", "nonce"}` are the effect serving's ([`EffectHost`]).
///
/// Every refusal is `{"ok": false, "error"}`; no answer or error carries the key.
///
/// The controller and the eval role run as `fx`'s OS user, so the exact-process rule is a gate on this socket, not a
/// boundary between them: nothing running as that user may execute agent-influenced code. The eval role's improver
/// uses in-process, read-only typed tools only (`kordlet_eval::improver::may_call`), and candidate replays run on
/// workers, whose model turns this service carries without the worker ever holding a key.
pub struct FxControl {
    host: std::sync::Mutex<BrokerHost>,
    unseal: Box<dyn Unseal>,
    models: ProviderModels,
    controller: std::sync::Mutex<kordlet_proc::tree::ProcIdentity>,
    spent: std::sync::Mutex<SpentFrames>,
    /// The usage of sessions that ended on their own, with when, until the controller ends them.
    reaped: std::sync::Mutex<std::collections::BTreeMap<String, (kordlet_exec::broker::SessionUsage, i64)>>,
    boot: String,
    /// The signing keys of the custody store; without them every signing op is refused.
    keys: Option<SigningKeys>,
    /// The targets effects are performed on; without them every effect op is refused.
    effects: Option<EffectHost>,
}

/// Tells apart two control services started in one process within the same microsecond.
static BOOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn usage_json(usage: &kordlet_exec::broker::SessionUsage) -> serde_json::Value {
    serde_json::json!({"ok": true, "usage": kordlet_exec::broker::usage_json(usage)})
}

impl FxControl {
    /// The control service of `host` for the controller process `controller`, keeping spent frames in `spent`.
    pub fn new(
        host: BrokerHost,
        unseal: Box<dyn Unseal>,
        models: ProviderModels,
        controller: kordlet_proc::tree::ProcIdentity,
        spent: SpentFrames,
    ) -> FxControl {
        FxControl {
            host: std::sync::Mutex::new(host),
            unseal,
            models,
            controller: std::sync::Mutex::new(controller),
            spent: std::sync::Mutex::new(spent),
            reaped: Default::default(),
            boot: format!(
                "{:x}-{:x}-{:x}",
                std::process::id(),
                kordlet_proc::clock::wall_us().0,
                BOOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            keys: None,
            effects: None,
        }
    }

    /// This service holding `keys`: it then answers `keys`, `key-init`, `sign-permit` and `sign-release`.
    pub fn with_keys(mut self, keys: SigningKeys) -> FxControl {
        self.keys = Some(keys);
        self
    }

    /// This service performing effects on `effects`' targets: it then answers `targets`, `effect` and
    /// `effect-status`.
    pub fn with_effects(mut self, effects: EffectHost) -> FxControl {
        self.effects = Some(effects);
        self
    }

    /// This start's boot id: another for every start, so the controller can tell that the sessions it opened are gone.
    pub fn boot(&self) -> &str {
        &self.boot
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

    /// Ends the sessions whose lease has expired at `now_us`, keeping their usage for the controller's `end` for
    /// [`REAPED_KEEP_US`] (at most [`MAX_REAPED`], the oldest dropped first).
    pub fn sweep(&self, now_us: i64) {
        let done = self.host.lock().unwrap_or_else(|p| p.into_inner()).reap(now_us);
        let mut reaped = self.reaped.lock().unwrap_or_else(|p| p.into_inner());
        reaped.extend(done.into_iter().map(|(id, usage)| (id, (usage, now_us))));
        reaped.retain(|_, (_, at)| now_us - *at < REAPED_KEEP_US);
        while reaped.len() > MAX_REAPED {
            let oldest = reaped.iter().min_by_key(|(_, (_, at))| *at).map(|(id, _)| id.clone());
            match oldest {
                Some(id) => reaped.remove(&id),
                None => break,
            };
        }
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
                Some("boot") => Ok(serde_json::json!({"ok": true, "boot": self.boot})),
                Some(op @ ("keys" | "key-init" | "sign-permit" | "sign-release")) => match &self.keys {
                    Some(keys) => keys.handle(op, req),
                    None => Err("this fx holds no signing keys".to_string()),
                },
                Some(op @ ("targets" | "effect" | "effect-status")) => match &self.effects {
                    Some(effects) => effects.handle(op, req, &self.boot),
                    None => Err("this fx performs no effects".to_string()),
                },
                _ => Err("the request names no operation `fx` knows".to_string()),
            }
        };
        answer.unwrap_or_else(|error| serde_json::json!({"ok": false, "error": error}))
    }

    fn open(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let frame: kordlet_types::link::KeyLease = req
            .get("lease")
            .cloned()
            .and_then(|f| serde_json::from_value(f).ok())
            .ok_or("the request carries no key lease")?;
        // An open that names the start of fx its sender checked is refused by any other start, before the frame is
        // spent: a controller that read one boot id never opens a session in a later fx that it has not accounted for.
        if let Some(boot) = req.get("boot")
            && boot.as_str() != Some(self.boot.as_str())
        {
            return Err("the open names another start of fx".into());
        }
        let now = kordlet_proc::clock::wall_us().0;
        if frame.expires_at_us <= now {
            return Err("the key lease has expired".into());
        }
        if frame.expires_at_us > now.saturating_add(MAX_LEASE_US) {
            return Err("the key lease runs longer than fx lends a key".into());
        }
        let id = SpentFrames::id_of(&frame);
        let mut spent = self.spent.lock().unwrap_or_else(|p| p.into_inner());
        if spent.is_spent(&id) {
            return Err("the key lease was used already".into());
        }
        let lease = self
            .unseal
            .unseal(&frame)
            .map_err(|_| "the key lease does not open".to_string())?;
        // The frame is spent once it opened, whatever follows, and durably before its key is lent: a second open, also
        // after a restart, never leases its key again.
        if !spent.spend(&id, frame.expires_at_us, now)? {
            return Err("the key lease was used already".into());
        }
        drop(spent);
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
        Ok(serde_json::json!({"ok": true, "session": session, "boot": self.boot}))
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
        let (usage, _) = self
            .reaped
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session)
            .ok_or("the session is not open")?;
        Ok(usage_json(&usage))
    }
}

/// [`Unseal`] with `fx`'s static X25519 key from the custody store (`kordlet_secrets::seal`): a frame opens only with
/// that key, only for its own attempt, slot and expiry, and only before it expires. That a frame opens once is
/// [`FxControl`]'s, kept durably in [`SpentFrames`].
pub struct SealedLeases {
    key: kordlet_secrets::seal::OpenKey,
    now_us: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl SealedLeases {
    /// Frames sealed to `key`, checked against the wall clock.
    pub fn new(key: kordlet_secrets::seal::OpenKey) -> SealedLeases {
        SealedLeases::with_clock(key, Box::new(|| kordlet_proc::clock::wall_us().0))
    }

    /// [`SealedLeases::new`] with the clock `now_us` (microseconds since the epoch).
    pub fn with_clock(key: kordlet_secrets::seal::OpenKey, now_us: Box<dyn Fn() -> i64 + Send + Sync>) -> SealedLeases {
        SealedLeases { key, now_us }
    }
}

impl Unseal for SealedLeases {
    fn unseal(&self, frame: &kordlet_types::link::KeyLease) -> Result<kordlet_exec::broker::KeyLease, String> {
        let terms = kordlet_secrets::seal::open_lease(&self.key, frame, (self.now_us)()).map_err(|e| e.to_string())?;
        kordlet_exec::broker::lease_from_terms(&terms)
    }
}

/// The custody store's slot of the fleet release key.
pub const FLEET_KEY_SLOT: &str = "fx/fleet-release";
/// The custody store's slot of the permit key.
pub const PERMIT_KEY_SLOT: &str = "fx/permit";
/// The longest a permit `fx` signs may run.
pub const MAX_PERMIT_US: i64 = 60 * 60 * 1_000_000;
/// How far ahead of now a permit's start may lie.
pub const PERMIT_SKEW_US: i64 = 60 * 1_000_000;
/// The most release permits whose nonces `fx` keeps spent at once.
pub const MAX_RELEASE_NONCES: usize = 4_096;

/// Which signing key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// Signs fleet release manifests under `kordlet/release/v1`.
    Fleet,
    /// Signs permits under `kordlet/permit/v1`.
    Permit,
}

impl KeyKind {
    /// `fleet` or `permit`.
    pub fn parse(name: &str) -> Option<KeyKind> {
        match name {
            "fleet" => Some(KeyKind::Fleet),
            "permit" => Some(KeyKind::Permit),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            KeyKind::Fleet => "fleet",
            KeyKind::Permit => "permit",
        }
    }

    fn slot(self) -> &'static str {
        match self {
            KeyKind::Fleet => FLEET_KEY_SLOT,
            KeyKind::Permit => PERMIT_KEY_SLOT,
        }
    }
}

/// The fingerprint of a public key the owner compares: the first 16 bytes of its SHA-256, hex.
pub fn fingerprint(key: &kordlet_secrets::PublicKey) -> String {
    kordlet_types::hash::sha256_hex(&key.to_bytes())[..32].to_string()
}

/// The controller's signing keys in `fx`'s custody store. A key is made here once (`key-init`; a slot that holds one
/// already is never replaced) and read from the store for each signature, never kept in memory between requests, and
/// no answer carries anything but a public half or a signature.
///
/// - `sign-permit` signs a permit the controller's approvals service built after the domain's `Authorize` committed:
///   one that starts no more than [`PERMIT_SKEW_US`] ahead, runs at most [`MAX_PERMIT_US`], has not expired, and names
///   this process's epoch. Which effects need which authority is the domain's; this process only bounds the permit.
/// - `sign-release` signs a fleet release manifest with the fleet key only on a permit this process's permit key
///   signed for exactly that manifest's payload (`ReleaseManifest::sign_payload`), within its window, for this epoch,
///   with no lease fences, and whose nonce was not spent on an earlier release (kept in memory: a permit runs at most
///   [`MAX_PERMIT_US`], and signing the same manifest twice gives the same signature).
pub struct SigningKeys {
    store: kordlet_secrets::file::FileStore,
    grant: LiveGrant,
    epoch: u64,
    now_us: Box<dyn Fn() -> i64 + Send + Sync>,
    /// Held while a key is made, so two `key-init`s never both write.
    making: std::sync::Mutex<()>,
    /// Release permits' nonces spent, with their expiry.
    spent: std::sync::Mutex<std::collections::BTreeMap<String, i64>>,
}

impl SigningKeys {
    /// The keys of `store` for permits of `epoch`, on the wall clock.
    pub fn new(store: kordlet_secrets::file::FileStore, grant: LiveGrant, epoch: u64) -> SigningKeys {
        SigningKeys::with_clock(store, grant, epoch, Box::new(|| kordlet_proc::clock::wall_us().0))
    }

    /// [`SigningKeys::new`] with the clock `now_us` (microseconds since the epoch).
    pub fn with_clock(
        store: kordlet_secrets::file::FileStore,
        grant: LiveGrant,
        epoch: u64,
        now_us: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> SigningKeys {
        SigningKeys {
            store,
            grant,
            epoch,
            now_us,
            making: Default::default(),
            spent: Default::default(),
        }
    }

    fn slot(kind: KeyKind) -> kordlet_secrets::Slot {
        kind.slot().parse().expect("the key slots are valid slot names")
    }

    fn signer(&self, kind: KeyKind) -> Result<Option<kordlet_secrets::Signer>, String> {
        use kordlet_secrets::SecretStore as _;
        match self.store.read(&self.grant, &Self::slot(kind)) {
            Ok(secret) => kordlet_secrets::Signer::from_secret(&secret)
                .map(Some)
                .map_err(|_| format!("the {} key in the custody store is not a key", kind.as_str())),
            Err(kordlet_secrets::SecretError::NotFound) => Ok(None),
            Err(e) => Err(format!("the {} key cannot be read: {e}", kind.as_str())),
        }
    }

    fn held(&self, kind: KeyKind) -> Result<kordlet_secrets::Signer, String> {
        self.signer(kind)?.ok_or_else(|| {
            format!(
                "the custody store holds no {} key; the owner makes it with `kordlet admin custody {}-key init`",
                kind.as_str(),
                kind.as_str()
            )
        })
    }

    /// The public half of a key, or `None` when the store holds none.
    pub fn public(&self, kind: KeyKind) -> Result<Option<kordlet_secrets::PublicKey>, String> {
        Ok(self.signer(kind)?.map(|s| s.public_key()))
    }

    /// Makes a key in the store and answers its public half; refused when the store holds one already.
    pub fn init(&self, kind: KeyKind) -> Result<kordlet_secrets::PublicKey, String> {
        use kordlet_secrets::SecretStore as _;
        let _making = self.making.lock().unwrap_or_else(|p| p.into_inner());
        if self.signer(kind)?.is_some() {
            return Err(format!(
                "the custody store holds a {} key already; it is never replaced",
                kind.as_str()
            ));
        }
        let signer = kordlet_secrets::Signer::generate(&mut kordlet_secrets::sign::OsEntropy);
        self.store
            .write(&self.grant, &Self::slot(kind), &signer.to_secret())
            .map_err(|e| format!("the {} key cannot be stored: {e}", kind.as_str()))?;
        Ok(signer.public_key())
    }

    /// Signs `permit` with the permit key, within the bounds above.
    pub fn sign_permit(&self, permit: &kordlet_types::receipt::Permit) -> Result<String, String> {
        let now = (self.now_us)();
        if permit.effect.is_empty() || permit.nonce.is_empty() || permit.payload_sha256.len() != 64 {
            return Err("the permit names no effect, nonce or payload hash".into());
        }
        if permit.expires_at_us <= now {
            return Err("the permit has expired".into());
        }
        if permit.not_before_us > now.saturating_add(PERMIT_SKEW_US)
            || permit.expires_at_us.saturating_sub(permit.not_before_us) > MAX_PERMIT_US
        {
            return Err("the permit runs longer than fx signs one".into());
        }
        if permit.epoch != self.epoch {
            return Err(format!(
                "the permit is for epoch {}, fx serves epoch {}; the owner sets `epoch` in fx's configuration to the \
                 controller's",
                permit.epoch, self.epoch
            ));
        }
        let signer = self.held(KeyKind::Permit)?;
        Ok(signer
            .sign(
                kordlet_secrets::sign::PERMIT,
                &kordlet_types::receipt::permit_signing_bytes(permit),
            )
            .to_hex())
    }

    /// Signs `manifest` with the fleet key on `permit` (signed `signature`), as described above.
    pub fn sign_release(
        &self,
        manifest: &kordlet_types::events::release::ReleaseManifest,
        permit: &kordlet_types::receipt::Permit,
        signature: &str,
    ) -> Result<String, String> {
        let now = (self.now_us)();
        let permit_key = self.held(KeyKind::Permit)?.public_key();
        kordlet_targets::effects::permit::check(
            permit,
            signature,
            &permit_key,
            &manifest.sign_payload(),
            now,
            &std::collections::BTreeMap::new(),
            self.epoch,
        )
        .map_err(|e| format!("the release permit: {e}"))?;
        let fleet = self.held(KeyKind::Fleet)?;
        {
            let mut spent = self.spent.lock().unwrap_or_else(|p| p.into_inner());
            spent.retain(|_, expires| *expires > now);
            if spent.contains_key(&permit.nonce) {
                return Err("the release permit was used already".into());
            }
            if spent.len() >= MAX_RELEASE_NONCES {
                return Err("fx holds as many spent release permits as it keeps; retry once some expire".into());
            }
            spent.insert(permit.nonce.clone(), permit.expires_at_us);
        }
        Ok(fleet
            .sign(kordlet_secrets::sign::RELEASE, &manifest.signing_bytes())
            .to_hex())
    }

    /// Answers one signing op of the control service.
    pub fn handle(&self, op: &str, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let public = |kind| -> Result<serde_json::Value, String> {
            Ok(match self.public(kind)? {
                Some(key) => serde_json::json!({"public_key": key.to_hex(), "fingerprint": fingerprint(&key)}),
                None => serde_json::Value::Null,
            })
        };
        match op {
            "keys" => Ok(serde_json::json!({"ok": true, "epoch": self.epoch,
                "fleet": public(KeyKind::Fleet)?, "permit": public(KeyKind::Permit)?})),
            "key-init" => {
                let kind = req
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    .and_then(KeyKind::parse)
                    .ok_or("key-init names the key: fleet or permit")?;
                let key = self.init(kind)?;
                Ok(
                    serde_json::json!({"ok": true, "key": kind.as_str(), "public_key": key.to_hex(),
                    "fingerprint": fingerprint(&key)}),
                )
            }
            "sign-permit" => {
                let permit: kordlet_types::receipt::Permit = req
                    .get("permit")
                    .cloned()
                    .and_then(|p| serde_json::from_value(p).ok())
                    .ok_or("the request carries no permit")?;
                Ok(serde_json::json!({"ok": true, "signature": self.sign_permit(&permit)?}))
            }
            "sign-release" => {
                let manifest: kordlet_types::events::release::ReleaseManifest = req
                    .get("manifest")
                    .cloned()
                    .and_then(|m| serde_json::from_value(m).ok())
                    .ok_or("the request carries no release manifest")?;
                let permit: kordlet_types::receipt::Permit = req
                    .get("permit")
                    .cloned()
                    .and_then(|p| serde_json::from_value(p).ok())
                    .ok_or("the request carries no permit")?;
                let signature = req
                    .get("signature")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("the request carries no permit signature")?;
                Ok(serde_json::json!({"ok": true,
                    "signature": self.sign_release(&manifest, &permit, signature)?}))
            }
            _ => Err("the request names no operation `fx` knows".into()),
        }
    }
}

/// The custody store's slot of `fx`'s receipt key (`kordlet/receipt/v1`): made inside `fx` on its first start, read
/// for each receipt, and never let out; only its public half is answered (`targets`).
pub const RECEIPT_KEY_SLOT: &str = "fx/receipt";

/// The effect type of a custody observation: the target's facts read and signed, against the payload's expect rules.
pub const OBSERVE_EFFECT: &str = "probe.observe";

/// The effect serving of `fx` (P8-02): the targets its configuration enrolls, each with its driver
/// (`kordlet_targets::driver::configured`), the intent records, the receipts and the receipt key. The control service
/// serves it to the controller process only, as every other op ([`FxControl::handle`]):
///
/// - `{"op": "targets"}`: `{"ok": true, "targets": [{uri, kind, effects, tiers?}], "receipt_key"}`, what the
///   controller classifies effects by, and the receipt key's public half it verifies receipts with.
/// - `{"op": "effect", "permit", "signature", "payload", "fences"?}` performs the payload under the permit through
///   `kordlet_targets::effects::executor::perform`, which `fx` itself checks: the signature under the permit key of its
///   own custody store, the payload's hash, the window (again right before the intent is made), the epoch, the fences
///   (against the newest fence `fx` has seen per resource, which only moves forward), the single use (the intent
///   record, made with an exclusive create, named by the nonce), and the tier the target's own profile gives the
///   effect against what the permit's source authorizes (`kordlet_targets::effects::executor::source_ceiling`: an
///   approval only the tier its source names). One effect runs on a target at a time: another one for a busy target
///   is refused and nothing of it starts. What runs is built from the payload alone (`effect_type`,
///   its one target, `params` with an exec effect's `argv`, `expect` rules, `dry_run`), so it is exactly what the
///   hash covers. Answers `{"ok": true, "receipt"}`, the receipt sealed under `kordlet/receipt/v1` with the receipt
///   key (also when it could not be stored: `"stored": false`); `{"ok": false, "error", "performed": false}` when
///   nothing was performed; `{"ok": false, "error", "inspect": true}` when the permit's intent exists (the effect may
///   have happened: it is read back, never started again). [`OBSERVE_EFFECT`] reads the target's facts instead, under
///   the same permit rules, and answers an `observation` receipt with each expect rule and whether it holds.
/// - `{"op": "effect-status", "nonce"}`: `{"ok": true, "intent", "receipt"}`, whether the permit's intent exists and its
///   outcome receipt when it finished: the read-back of an effect whose answer the controller did not get.
///
/// Target credentials stay with `fx`: an SSH host is reached with the custody user's own ssh configuration and keys,
/// a hypervisor node (and its guests) and a device through their enrolled tools run as that user, and a git remote's,
/// the forge's and a deploy target's tokens are read from `fx`'s own custody store for the one child that uses them.
/// Nothing an effect needs is sent by the controller but the permit and its payload.
pub struct EffectHost {
    targets: kordlet_targets::driver::Targets,
    described: Vec<serde_json::Value>,
    intents: kordlet_targets::effects::intent::IntentStore,
    receipts_dir: PathBuf,
    store: kordlet_secrets::file::FileStore,
    grant: LiveGrant,
    epoch: u64,
    now_us: Box<dyn Fn() -> i64 + Send + Sync>,
    /// The targets an effect is running on now, each with its permit's nonce: one effect per target at a time.
    busy: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// The newest lease fence seen per resource, from the controller's requests and from verified permits: a fence
    /// only moves forward, so a permit whose fence is older than one already seen is refused.
    fences: std::sync::Mutex<std::collections::BTreeMap<String, u64>>,
}

/// A target marked busy for one effect, until it is dropped.
struct BusyTarget<'a> {
    busy: &'a std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    target: String,
}

impl Drop for BusyTarget<'_> {
    fn drop(&mut self) {
        self.busy.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.target);
    }
}

/// An effect answer of `fx` that performed nothing, with why.
fn not_performed(error: impl std::fmt::Display) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": error.to_string(), "performed": false})
}

impl EffectHost {
    /// The effect serving of `targets` (described by `described`), keeping intents in `intents` and receipts in
    /// `receipts_dir`, with the keys of `store` (the receipt key made there now when it holds none), for permits of
    /// `epoch`, on the wall clock.
    pub fn new(
        targets: kordlet_targets::driver::Targets,
        described: Vec<serde_json::Value>,
        intents: kordlet_targets::effects::intent::IntentStore,
        receipts_dir: PathBuf,
        store: kordlet_secrets::file::FileStore,
        grant: LiveGrant,
        epoch: u64,
    ) -> Result<EffectHost, String> {
        let host = EffectHost {
            targets,
            described,
            intents,
            receipts_dir,
            store,
            grant,
            epoch,
            now_us: Box::new(|| kordlet_proc::clock::wall_us().0),
            busy: Default::default(),
            fences: Default::default(),
        };
        if host.receipt_signer()?.is_none() {
            use kordlet_secrets::SecretStore as _;
            let signer = kordlet_secrets::Signer::generate(&mut kordlet_secrets::sign::OsEntropy);
            host.store
                .write(&host.grant, &Self::slot(RECEIPT_KEY_SLOT), &signer.to_secret())
                .map_err(|e| format!("the receipt key cannot be stored: {e}"))?;
        }
        Ok(host)
    }

    /// This host on the clock `now_us` (microseconds since the epoch).
    pub fn with_clock(mut self, now_us: Box<dyn Fn() -> i64 + Send + Sync>) -> EffectHost {
        self.now_us = now_us;
        self
    }

    fn slot(name: &str) -> kordlet_secrets::Slot {
        name.parse().expect("the key slots are valid slot names")
    }

    fn read_key(&self, slot: &str) -> Result<Option<kordlet_secrets::Signer>, String> {
        use kordlet_secrets::SecretStore as _;
        match self.store.read(&self.grant, &Self::slot(slot)) {
            Ok(secret) => kordlet_secrets::Signer::from_secret(&secret)
                .map(Some)
                .map_err(|_| format!("the key in {slot} is not a key")),
            Err(kordlet_secrets::SecretError::NotFound) => Ok(None),
            Err(e) => Err(format!("the key in {slot} cannot be read: {e}")),
        }
    }

    fn receipt_signer(&self) -> Result<Option<kordlet_secrets::Signer>, String> {
        self.read_key(RECEIPT_KEY_SLOT)
    }

    /// The receipt key's public half.
    pub fn receipt_key(&self) -> Result<kordlet_secrets::PublicKey, String> {
        self.receipt_signer()?
            .map(|s| s.public_key())
            .ok_or_else(|| "the custody store holds no receipt key".to_string())
    }

    /// Answers one effect op ([`EffectHost`]) for the start `boot` of `fx`.
    pub fn handle(&self, op: &str, req: &serde_json::Value, boot: &str) -> Result<serde_json::Value, String> {
        match op {
            "targets" => Ok(serde_json::json!({"ok": true, "targets": self.described,
                "receipt_key": self.receipt_key()?.to_hex()})),
            "effect" => Ok(self.effect(req, boot)),
            "effect-status" => self.status(req),
            _ => Err("the request names no operation `fx` knows".into()),
        }
    }

    /// The fences a permit is checked against: per resource the newest fence `fx` has seen, raised by the controller's
    /// request (`asked`, from the controller process only) and by the permit itself once its signature verifies (a newer
    /// lease than any seen). A fence never moves back, so a permit for a lease already superseded is refused however the
    /// request names its fences.
    fn current_fences(
        &self,
        permit: &kordlet_types::receipt::Permit,
        signature: &str,
        permit_key: &kordlet_secrets::PublicKey,
        asked: &std::collections::BTreeMap<String, u64>,
    ) -> std::collections::BTreeMap<String, u64> {
        let signed = kordlet_secrets::sign::Signature::from_hex(signature).is_some_and(|sig| {
            kordlet_secrets::sign::verify(
                permit_key,
                kordlet_secrets::sign::PERMIT,
                &kordlet_types::receipt::permit_signing_bytes(permit),
                &sig,
            )
        });
        let mut seen = self.fences.lock().unwrap_or_else(|p| p.into_inner());
        let mut raise = |resource: &String, fence: u64| {
            let at = seen.entry(resource.clone()).or_insert(fence);
            *at = (*at).max(fence);
        };
        for (resource, fence) in asked {
            raise(resource, *fence);
        }
        if signed {
            for (resource, fence) in &permit.fences {
                raise(resource, *fence);
            }
        }
        seen.clone()
    }

    /// Marks `target` busy with the permit `nonce`'s effect, or answers the nonce of the effect running on it.
    fn mark_busy(&self, target: &str, nonce: &str) -> Result<BusyTarget<'_>, String> {
        let mut busy = self.busy.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(running) = busy.get(target) {
            return Err(running.clone());
        }
        busy.insert(target.to_string(), nonce.to_string());
        Ok(BusyTarget {
            busy: &self.busy,
            target: target.to_string(),
        })
    }

    fn effect(&self, req: &serde_json::Value, boot: &str) -> serde_json::Value {
        use kordlet_targets::effects::executor::{Custody, PerformError, perform};
        use serde_json::Value;
        let Some(permit) = req
            .get("permit")
            .cloned()
            .and_then(|p| serde_json::from_value::<kordlet_types::receipt::Permit>(p).ok())
        else {
            return not_performed("the request carries no permit");
        };
        let Some(signature) = req.get("signature").and_then(Value::as_str) else {
            return not_performed("the request carries no permit signature");
        };
        let payload = req.get("payload").cloned().unwrap_or(Value::Null);
        let asked: std::collections::BTreeMap<String, u64> = match req.get("fences") {
            None | Some(Value::Null) => Default::default(),
            Some(f) => match serde_json::from_value(f.clone()) {
                Ok(f) => f,
                Err(_) => return not_performed("the fences are not resource fences"),
            },
        };
        let effect_type = payload.get("effect_type").and_then(Value::as_str).unwrap_or_default();
        let targets: Vec<&str> = payload
            .get("targets")
            .and_then(Value::as_array)
            .map(|t| t.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let [target] = targets.as_slice() else {
            return not_performed("a custody effect names exactly one target");
        };
        let params = payload.get("params").cloned().unwrap_or(Value::Null);
        let rules: Vec<kordlet_targets::facts::Expect> = match payload.get("expect") {
            None | Some(Value::Null) => Vec::new(),
            Some(e) => match serde_json::from_value(e.clone()) {
                Ok(rules) => rules,
                Err(_) => return not_performed("the expect rules are not `{key, equals}` rules"),
            },
        };
        let permit_key = match self.read_key(PERMIT_KEY_SLOT) {
            Ok(Some(key)) => key.public_key(),
            Ok(None) => {
                return not_performed(
                    "the custody store holds no permit key; the owner makes it with `kordlet admin custody permit-key \
                     init`",
                );
            }
            Err(e) => return not_performed(e),
        };
        let signer = match self.receipt_signer() {
            Ok(Some(s)) => s,
            Ok(None) => return not_performed("the custody store holds no receipt key"),
            Err(e) => return not_performed(e),
        };
        let fences = self.current_fences(&permit, signature, &permit_key, &asked);
        let now = (self.now_us)();
        let custody = Custody {
            permit_key,
            signer,
            intents: self.intents.clone(),
            receipts_dir: self.receipts_dir.clone(),
            fences,
            epoch: self.epoch,
            produced_by: serde_json::Map::from_iter([
                ("worker".to_string(), serde_json::json!("fx")),
                ("boot_id".to_string(), serde_json::json!(boot)),
            ]),
        };
        // Time and I/O: a deploy target reads its health address over the network while it settles.
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return not_performed(format!("fx could not run the effect: {e}")),
        };
        if effect_type == OBSERVE_EFFECT {
            return runtime.block_on(self.observe(&custody, &permit, signature, &payload, target, &rules, now));
        }
        let (driver, spec) = match self.targets.resolve(target, effect_type) {
            Ok(found) => found,
            Err(r) => return not_performed(r.reason),
        };
        let dry_run = payload.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        // One effect per target at a time, whatever the controller holds: a second one while the first still runs (its
        // answer may have been given up on, and its lease released) is refused, and nothing of it starts.
        let _busy = if dry_run {
            None
        } else {
            match self.mark_busy(target, &permit.nonce) {
                Ok(guard) => Some(guard),
                Err(running) => {
                    return not_performed(format!(
                        "{target} is busy with another effect (permit {running}): one effect runs on a target at a \
                         time"
                    ));
                }
            }
        };
        let request = kordlet_targets::driver::EffectRequest {
            effect_type: effect_type.to_string(),
            target: target.to_string(),
            argv: params
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            params: params.clone(),
            expect: rules,
            protected_baseline: Default::default(),
            now_us: now,
            boot_id: String::new(),
            dry_run,
        };
        let done = runtime.block_on(perform(
            &custody,
            &self.grant,
            driver,
            spec,
            &permit,
            signature,
            &payload,
            &request,
            &*self.now_us,
        ));
        match done {
            Ok(receipt) => serde_json::json!({"ok": true, "receipt": receipt}),
            // The effect ran: its sealed receipt is the answer, whatever happened to the copy on disk.
            Err(PerformError::AfterEffect(receipt)) => {
                serde_json::json!({"ok": true, "receipt": receipt, "stored": false})
            }
            Err(PerformError::InspectExisting) => serde_json::json!({"ok": false, "inspect": true,
                "error": PerformError::InspectExisting.to_string()}),
            Err(e) => not_performed(e),
        }
    }

    /// A custody observation: the permit checked as for any effect (its source authorizes tier 0 at least), its
    /// intent made once, the target's facts read, each expect rule held against them, and the receipt sealed.
    #[allow(clippy::too_many_arguments)]
    async fn observe(
        &self,
        custody: &kordlet_targets::effects::executor::Custody,
        permit: &kordlet_types::receipt::Permit,
        signature: &str,
        payload: &serde_json::Value,
        target: &str,
        rules: &[kordlet_targets::facts::Expect],
        now: i64,
    ) -> serde_json::Value {
        use kordlet_targets::effects::{catalogue, executor, intent::IntentError, permit as permits, receipt};
        let params = payload.get("params").cloned().unwrap_or(serde_json::Value::Null);
        if let Err(e) = catalogue::check_params(&permit.effect, &params) {
            return not_performed(e);
        }
        if let Err(e) = permits::check(
            permit,
            signature,
            &custody.permit_key,
            payload,
            now,
            &custody.fences,
            custody.epoch,
        ) {
            return not_performed(e);
        }
        if executor::source_ceiling(&permit.source).is_none() {
            return not_performed(format!("a permit from {} authorizes no observation", permit.source));
        }
        let (driver, spec) = match self.targets.observer(target) {
            Ok(found) => found,
            Err(r) => return not_performed(r.reason),
        };
        // No intent is made after the permit expired: the controller counts one with no intent then as never started.
        if (self.now_us)() >= permit.expires_at_us {
            return not_performed(permits::PermitError::Expired);
        }
        match custody.intents.create(
            &permit.nonce,
            &serde_json::json!({"payload_sha256": permit.payload_sha256, "effect": permit.effect, "target": target,
                "at_us": now}),
        ) {
            Ok(()) => {}
            Err(IntentError::Exists) => {
                return serde_json::json!({"ok": false, "inspect": true, "error": IntentError::Exists.to_string()});
            }
            Err(e) => return not_performed(e),
        }
        let facts = driver.observe(&self.grant, spec).await;
        let (status, observed) = match &facts {
            Ok(facts) => {
                let held: Vec<serde_json::Value> = rules
                    .iter()
                    .map(|r| serde_json::json!({"key": r.key, "equals": r.equals, "holds": r.holds(facts)}))
                    .collect();
                let all = held.iter().all(|h| h["holds"] == true);
                (
                    if all { "observed" } else { "not_matched" },
                    serde_json::json!({"facts": facts.values, "read_at_us": facts.read_at_us,
                        "boot_id": facts.boot_id, "expect": held}),
                )
            }
            Err(_) => ("unknown", serde_json::json!({"facts": null, "expect": []})),
        };
        let sealed = receipt::seal(
            &custody.signer,
            kordlet_types::receipt::EvidenceReceipt {
                id: String::new(),
                kind: "observation".into(),
                schema_ver: 1,
                subject: format!("effect:{}", permit.nonce),
                target: Some(target.to_string()),
                inputs: vec![permit.payload_sha256.clone()],
                observed,
                artifacts: vec![],
                status: status.into(),
                not_established: "anything not among the facts read; a fact holds only as of when it was read".into(),
                scope: serde_json::Map::new(),
                produced_by: custody.produced_by.clone(),
                at_us: now,
                signature: None,
            },
        );
        if receipt::store(&custody.receipts_dir, &sealed).is_err()
            || custody.intents.finish(&permit.nonce, &sealed.id).is_err()
        {
            return serde_json::json!({"ok": true, "receipt": sealed, "stored": false});
        }
        serde_json::json!({"ok": true, "receipt": sealed})
    }

    fn status(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        let nonce = req
            .get("nonce")
            .and_then(serde_json::Value::as_str)
            .ok_or("the request names no nonce")?;
        let intent = self.intents.exists(nonce);
        let receipt = self
            .intents
            .outcome(nonce)
            .map(|id| id.trim().to_string())
            .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|id| std::fs::read(self.receipts_dir.join(format!("{id}.json"))).ok())
            .and_then(|bytes| serde_json::from_slice::<kordlet_types::receipt::EvidenceReceipt>(&bytes).ok());
        Ok(serde_json::json!({"ok": true, "intent": intent, "receipt": receipt}))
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

    /// How long a test waits for fx to answer: an `open` writes the spent-lease store durably, and with many suites on
    /// the machine one such write waited behind the others' disk flushes for 30 s. Only a hung fx waits this long.
    const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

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
        assert_eq!(parse_config(&ok).unwrap().custody, None);
        let custody = custody_table("/var/kordlet/fx", "http://127.0.0.1:9");
        let c = parse_config(&format!("{ok}{custody}")).unwrap().custody.unwrap();
        assert_eq!(c.socket, PathBuf::from("/var/kordlet/fx/run/fx.sock"));
        assert_eq!(c.key_slot, "fx/lease-seal");
        for bad in [
            custody.replace("/var/kordlet/fx/run/fx.sock", "fx.sock"),
            custody.replace("slot = \"metered/p\"\n", ""),
            custody.replace("key_slot = \"fx/lease-seal\"", "key_slot = \"../x\""),
            custody.replace("preset = \"openai-compatible\"", "preset = \"unknown\""),
            format!("{custody}extra = 1\n"),
        ] {
            assert!(parse_config(&format!("{ok}{bad}")).is_err(), "{bad}");
        }
    }

    /// A `[custody]` table under `root`, sending provider `p` (slot `metered/p`) to `url`.
    fn custody_table(root: &str, url: &str) -> String {
        format!(
            "[custody]\nsocket = \"{root}/run/fx.sock\"\nspent_dir = \"{root}/spent\"\nstore_dir = \"{root}/store\"\n\
             key_slot = \"fx/lease-seal\"\n[custody.providers.p]\nslot = \"metered/p\"\npreset = \"openai-compatible\"\n\
             endpoint = \"{url}\"\nmodel = \"small\"\ncost_basis = \"metered\"\nroles_allowed = [\"implementer\"]\n\
             timeout_s = 20\nloopback_unauthenticated = true\n"
        )
    }

    // fx's key is made in its custody store on the first start and read afterwards, the same key; and the service
    // built from a `[custody]` table opens a lease the controller sealed to that key's public half, relays its turns to
    // the configured provider and ends it.
    #[test]
    fn the_custody_service_serves_leases_sealed_to_its_stored_key() {
        let dir = short_dir();
        let (server, _) = provider(dir.path());
        let root = dir.path().display().to_string();
        let key = kordlet_secrets::sign::Signer::from_seed(&[3; 32]).public_key().to_hex();
        let text = format!(
            "intent_dir = \"{root}/intents\"\nreceipts_dir = \"{root}/receipts\"\npermit_key = \"{key}\"\nepoch = 1\n{}",
            custody_table(&root, &server.url())
        );
        let custody = parse_config(&text).unwrap().custody.unwrap();
        let grant = kordlet_testkit::sut::test_grant();
        let (control, seal_key) = custody_control(&grant, &custody, 1, me()).unwrap();
        let (_, again) = custody_control(&grant, &custody, 1, me()).unwrap();
        assert_eq!(again, seal_key, "the key is made once and read afterwards");
        let control = std::sync::Arc::new(control);
        let endpoint = kordlet_net::ipc::Endpoint::Unix(custody.socket.clone());
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let served = control.clone();
        std::thread::spawn(move || serve_control(listener, served));
        let frame = sealed(&lease("sess-a"), &seal_key, 1);
        let opened = kordlet_net::ipc::call_within(
            &endpoint,
            &serde_json::json!({"op": "open", "lease": frame}),
            ANSWER_WAIT,
        )
        .unwrap();
        assert_eq!(opened["ok"], true, "{opened}");
        let turn = serde_json::json!({"op": "turn", "session": "sess-a", "attempt": attempt(1), "body": body()});
        let answered = kordlet_net::ipc::call_within(&endpoint, &turn, ANSWER_WAIT).unwrap();
        assert_eq!(answered["ok"], true, "{answered}");
        let ended = kordlet_net::ipc::call_within(
            &endpoint,
            &serde_json::json!({"op": "end", "session": "sess-a"}),
            ANSWER_WAIT,
        )
        .unwrap();
        assert_eq!(ended["usage"]["requests"], 1);
        assert_eq!(server.requests().len(), 1);
        stopper.stop();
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
    /// the request given second. It prints the answer; `closed` when it connected and the server closed the connection
    /// without answering (a refused peer); `error: <errno name>` when it could not connect or send at all. It stands in
    /// for any other process of the same user (an agent, or a session process).
    #[cfg(unix)]
    const CLIENT: &str = r#"
import errno, json, socket, struct, sys
def exact(s, n):
    data = b""
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            return None
        data += chunk
    return data
s = socket.socket(socket.AF_UNIX)
try:
    s.connect(sys.argv[1])
except OSError as e:
    print("error: " + errno.errorcode.get(e.errno, str(e.errno)))
    sys.exit(0)
try:
    body = sys.argv[2].encode()
    s.sendall(struct.pack(">I", len(body)) + body)
    head = exact(s, 4)
    out = exact(s, struct.unpack(">I", head)[0]) if head else None
    print(out.decode() if out else "closed")
except (ConnectionResetError, BrokenPipeError):
    print("closed")
except OSError as e:
    print("error: " + errno.errorcode.get(e.errno, str(e.errno)))
"#;

    /// What another process of this user gets when it sends `req` to `endpoint`, as the client prints it.
    #[cfg(unix)]
    fn from_another_process(endpoint: &kordlet_net::ipc::Endpoint, req: &serde_json::Value) -> String {
        let kordlet_net::ipc::Endpoint::Unix(path) = endpoint else {
            unreachable!()
        };
        let out = std::process::Command::new("python3")
            .args(["-I", "-c", CLIENT, &path.display().to_string(), &req.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A short private directory for sockets: a Unix socket path is limited to about a hundred bytes.
    fn short_dir() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("kfx").tempdir_in("/tmp").unwrap()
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
        // Read by the Unix-only refused-peer test.
        #[cfg_attr(not(unix), allow(dead_code))]
        stats: std::sync::Arc<kordlet_net::ipc::IpcStats>,
    }

    impl Control {
        fn call(&self, req: &serde_json::Value) -> serde_json::Value {
            kordlet_net::ipc::call_within(&self.endpoint, req, ANSWER_WAIT).unwrap()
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
        let spent = SpentFrames::open(&dir.join("spent")).unwrap();
        let control = std::sync::Arc::new(FxControl::new(BrokerHost::new(), unseal, models, me(), spent));
        kordlet_proc::private_dir(&dir.join("control")).unwrap();
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(&dir.join("control"), "fx");
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let (stopper, stats) = (listener.stopper(), listener.stats());
        let served = control.clone();
        std::thread::spawn(move || serve_control(listener, served));
        Control {
            endpoint,
            stopper,
            control,
            stats,
        }
    }

    fn control(dir: &Path, url: String) -> Control {
        control_with(dir, url, Box::new(TestSeal))
    }

    // Each start of fx answers its own boot id, and the open of a session names it: a restarted fx is told apart.
    #[cfg(unix)]
    #[test]
    fn each_start_answers_its_own_boot_id() {
        let (one, two) = (short_dir(), short_dir());
        let first = control(one.path(), "http://127.0.0.1:9".into());
        let second = control(two.path(), "http://127.0.0.1:9".into());
        let answer = first.call(&serde_json::json!({"op": "boot"}));
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["boot"], first.control.boot());
        assert_ne!(first.control.boot(), second.control.boot());
    }

    // An open naming another start's boot id is refused and does not spend its frame: the same frame opens once it
    // names this start.
    #[test]
    fn an_open_naming_another_start_is_refused_without_spending_its_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        let frame = frame_of("sess-a/p", 1, 60);
        let stale = ctl.call(&serde_json::json!({"op": "open", "lease": frame, "boot": "an-earlier-start"}));
        assert_eq!(stale["ok"], false, "{stale}");
        assert!(stale["error"].as_str().unwrap().contains("another start"), "{stale}");
        let opened = ctl.call(&serde_json::json!({"op": "open", "lease": frame, "boot": ctl.control.boot()}));
        assert_eq!(opened["ok"], true, "{opened}");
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
        assert_eq!(
            opened,
            serde_json::json!({"ok": true, "session": "sess-a", "boot": ctl.control.boot()})
        );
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
            (frame_of("sess-b/p", 8, 13 * 3_600), "runs longer"),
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
        let dir = short_dir();
        let (server, _) = provider(dir.path());
        // The positive control: the same client is answered by a server that admits its user.
        let echo = kordlet_net::ipc::Endpoint::in_dir(&dir.path().join("echo"), "e");
        let listener = kordlet_net::ipc::bind(&echo).unwrap();
        let echo_stopper = listener.stopper();
        std::thread::spawn(move || {
            kordlet_net::ipc::serve(
                listener,
                kordlet_net::ipc::PeerRule::same_user(),
                |_: &kordlet_proc::PeerCred, v: serde_json::Value| v,
            )
        });
        assert_eq!(
            from_another_process(&echo, &serde_json::json!({"echo": 1})),
            r#"{"echo":1}"#
        );
        echo_stopper.stop();
        let ctl = control(dir.path(), server.url());
        assert_eq!(ctl.open(frame_of("sess-a/p", 1, 60))["ok"], true);
        let requests = [
            serde_json::json!({"op": "end", "session": "sess-a"}),
            serde_json::json!({"op": "turn", "session": "sess-a", "attempt": attempt(1), "body": body()}),
            serde_json::json!({"op": "open", "lease": frame_of("sess-z/p", 2, 60)}),
        ];
        for req in &requests {
            assert_eq!(from_another_process(&ctl.endpoint, req), "closed", "{req}");
        }
        assert_eq!(
            ctl.stats.refused.load(std::sync::atomic::Ordering::SeqCst),
            requests.len() as u64,
            "each was refused by the peer rule, before its request was read"
        );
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

    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// Standard base64 with padding, for a test that changes a byte inside a seal.
    fn b64_encode(bytes: &[u8]) -> String {
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..4 {
                out.push(if i <= chunk.len() {
                    B64[(n >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        out
    }

    fn b64_decode(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in text.as_bytes().chunks(4) {
            let digits: Vec<u32> = chunk
                .iter()
                .filter(|c| **c != b'=')
                .map(|c| B64.iter().position(|d| d == c).unwrap() as u32)
                .collect();
            let n = digits.iter().enumerate().fold(0u32, |n, (i, d)| n | d << (18 - 6 * i));
            for i in 0..digits.len().saturating_sub(1) {
                out.push((n >> (16 - 8 * i)) as u8);
            }
        }
        out
    }

    /// The controller's frame of `lease` for attempt `n` of `job-1`, sealed to `to`.
    fn sealed(
        lease: &kordlet_exec::broker::KeyLease,
        to: &kordlet_secrets::seal::SealKey,
        n: i64,
    ) -> kordlet_types::link::KeyLease {
        kordlet_exec::broker::seal_for_fx(lease, to, attempt(n), &mut kordlet_secrets::sign::OsEntropy).unwrap()
    }

    // A frame the controller sealed to fx's key opens with that key into the same lease. A changed byte of its
    // ciphertext, another key, a frame moved to another attempt or slot (its associated data), and a frame at or past
    // its expiry do not open. That it opens once is fx's (`SpentFrames`).
    #[test]
    fn a_sealed_lease_opens_for_its_own_frame_with_fxs_key_only() {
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
        // One byte of the ciphertext, changed: the seal decoded, flipped, encoded again.
        let mut raw = b64_decode(&frame.sealed);
        assert_eq!(
            b64_encode(&raw),
            frame.sealed,
            "the codec round-trips, so only the flipped byte differs"
        );
        let last = raw.len() - 20;
        raw[last] ^= 0x01;
        let tampered = kordlet_types::link::KeyLease {
            sealed: b64_encode(&raw),
            ..frame.clone()
        };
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

    // A frame spent before fx restarts stays spent after it: the new control service reads the spent frames from fx's
    // private store and refuses the frame, while a new frame opens. Spent frames are purged only once they expired by
    // the margin before the latest time seen, so a clock stepped back purges nothing.
    #[test]
    fn a_frame_spent_before_a_restart_stays_spent_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let frame = frame_of("sess-a/p", 1, 60);
        {
            let ctl = control(dir.path(), server.url());
            assert_eq!(ctl.open(frame.clone())["ok"], true);
            assert_eq!(
                ctl.call(&serde_json::json!({"op": "end", "session": "sess-a"}))["ok"],
                true
            );
        }
        let restarted = control(&dir.path().join("again"), server.url());
        assert_eq!(
            restarted.open(frame.clone())["ok"],
            true,
            "another store knows nothing of it"
        );
        drop(restarted);
        let path = dir.path().join("control");
        std::fs::remove_dir_all(&path).unwrap();
        let restarted = control(dir.path(), server.url());
        let refused = restarted.open(frame);
        assert!(refused["error"].as_str().unwrap().contains("used already"), "{refused}");
        assert_eq!(restarted.open(frame_of("sess-b/p", 2, 60))["ok"], true);
        let mut store = SpentFrames::open(&dir.path().join("spent")).unwrap();
        assert_eq!(store.len(), 2);
        let now = kordlet_proc::clock::wall_us().0;
        // Expired, but not yet by the margin: still kept, and a frame stays spent whatever the clock says.
        assert_eq!(store.spend("soon", now + 1, now + 120_000_000), Ok(true));
        assert_eq!(store.len(), 3, "nothing is purged within the margin");
        let much_later = now + SPENT_MARGIN_US + 3_600_000_000;
        assert_eq!(store.spend("fresh", much_later + 60_000_000, much_later), Ok(true));
        assert_eq!(store.len(), 1, "frames expired by more than the margin went");
        assert_eq!(store.spend("fresh", much_later + 60_000_000, much_later), Ok(false));
        // A wall clock stepped back purges nothing: the latest time seen is kept with the frames.
        let mut reopened = SpentFrames::open(&dir.path().join("spent")).unwrap();
        assert_eq!(reopened.spend("back", now + 60_000_000, now), Ok(true));
        assert!(reopened.is_spent("fresh"));
        assert_eq!(reopened.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("spent")), 0o700);
            assert_eq!(mode(&dir.path().join("spent").join("spent-leases.json")), 0o600);
        }
        std::fs::write(dir.path().join("spent").join("spent-leases.json"), b"not json").unwrap();
        assert!(
            SpentFrames::open(&dir.path().join("spent")).is_err(),
            "a corrupt store is not started empty"
        );
    }

    // The usage of a session that ended on its own is kept for the controller's `end` for a day, then dropped.
    #[test]
    fn a_swept_sessions_usage_is_kept_for_a_while_only() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        assert_eq!(ctl.open(frame_of("sess-a/p", 1, 60))["ok"], true);
        let later = kordlet_proc::clock::wall_us().0 + 120_000_000;
        ctl.control.sweep(later);
        ctl.control.sweep(later + REAPED_KEEP_US);
        let gone = ctl.call(&serde_json::json!({"op": "end", "session": "sess-a"}));
        assert!(gone["error"].as_str().unwrap().contains("not open"), "{gone}");
    }

    // The controller's side of a brokered session: a model whose relay is fx's control socket (`FxTurns`) takes its
    // turns through fx for the attempt the session was opened for, and a relay naming another attempt is refused.
    #[test]
    fn a_brokered_model_on_the_fx_relay_takes_its_turns_through_fx() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = provider(dir.path());
        let ctl = control(dir.path(), server.url());
        assert_eq!(ctl.open(frame_of("sess-a/p", 1, 60))["ok"], true);
        let model = |n: i64| kordlet_exec::apiloop::transport::BrokeredModel {
            wire: kordlet_exec::apiloop::transport::Wire::OpenAi,
            model: "small".into(),
            max_tokens: 100,
            relay: std::sync::Arc::new(kordlet_exec::apiloop::transport::FxTurns {
                endpoint: ctl.endpoint.clone(),
                session: "sess-a".into(),
                attempt: attempt(n),
            }),
            timeout: ANSWER_WAIT,
        };
        let messages = [kordlet_exec::apiloop::engine::Message::User("change it".into())];
        let tools = kordlet_exec::apiloop::transport::Tools::Loop(&[]);
        let (turn, _, answer) = model(1).turn_with_answer("sys", &messages, tools).unwrap();
        assert_eq!(turn.tool_calls[0].name, "finish");
        assert_eq!(answer["usage"]["requests"], 1);
        let other = model(2).turn("sys", &messages, tools).unwrap_err();
        assert!(other.contains("no session is open"), "{other}");
        assert_eq!(server.requests().len(), 1);
    }

    /// The signing keys of a custody store under `dir`, for epoch 3, at the wall clock.
    fn signing_keys(dir: &Path) -> SigningKeys {
        SigningKeys::new(
            kordlet_secrets::file::FileStore::new(dir.join("store")),
            kordlet_testkit::sut::test_grant(),
            3,
        )
    }

    fn manifest(sequence: u64) -> kordlet_types::events::release::ReleaseManifest {
        serde_json::from_value(
            serde_json::json!({"version": format!("2.1.{sequence}"), "sequence": sequence,
            "targets": {"x86_64-unknown-linux-musl": {"sha256": "ab".repeat(32), "size": 9}},
            "min_launcher": "2.0.0", "protocols": [1]}),
        )
        .unwrap()
    }

    /// A permit for signing `m`, valid from now for ten minutes, with `nonce`.
    fn release_permit(
        m: &kordlet_types::events::release::ReleaseManifest,
        nonce: &str,
    ) -> kordlet_types::receipt::Permit {
        let now = kordlet_proc::clock::wall_us().0;
        kordlet_types::receipt::Permit {
            effect: kordlet_types::events::release::SIGN_EFFECT.into(),
            payload_sha256: kordlet_targets::effects::permit::payload_sha256(&m.sign_payload()),
            attempt: 0,
            fences: Default::default(),
            source: "approval:ap-1".into(),
            not_before_us: now,
            expires_at_us: now + 600_000_000,
            nonce: nonce.into(),
            epoch: 3,
        }
    }

    // Each key is made in the custody store once, inside fx, and never replaced; what fx answers about it is its public
    // half and fingerprint, never the seed the store holds.
    #[test]
    fn a_signing_key_is_made_once_in_the_store_and_only_its_public_half_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let keys = signing_keys(dir.path());
        let none = keys.handle("keys", &serde_json::json!({"op": "keys"})).unwrap();
        assert_eq!((none["fleet"].is_null(), none["permit"].is_null()), (true, true));
        assert_eq!(none["epoch"], 3);
        let made = keys
            .handle("key-init", &serde_json::json!({"op": "key-init", "key": "fleet"}))
            .unwrap();
        let public = made["public_key"].as_str().unwrap().to_string();
        assert_eq!(made["fingerprint"].as_str().unwrap().len(), 32);
        let again = keys.handle("key-init", &serde_json::json!({"op": "key-init", "key": "fleet"}));
        assert!(again.unwrap_err().contains("never replaced"));
        assert!(keys.handle("key-init", &serde_json::json!({"key": "staging"})).is_err());
        let listed = keys.handle("keys", &serde_json::json!({"op": "keys"})).unwrap();
        assert_eq!(listed["fleet"]["public_key"], public.as_str());
        assert!(listed["permit"].is_null());
        let seed = std::fs::read_to_string(dir.path().join("store/fx/fleet-release.secret")).unwrap();
        for answer in [made, listed] {
            assert!(!answer.to_string().contains(seed.trim()), "the seed never leaves fx");
        }
        // A fresh reader of the same store finds the same key: it is read from the store, not kept in memory.
        assert_eq!(
            signing_keys(dir.path())
                .public(KeyKind::Fleet)
                .unwrap()
                .unwrap()
                .to_hex(),
            public
        );
    }

    // A fleet release is signed only on a permit fx's own permit key signed for exactly that manifest, in its window,
    // of this epoch, and once; the signature verifies under the fleet key's public half, which is what workers pin.
    #[test]
    fn a_release_is_signed_only_on_a_permit_for_that_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let keys = signing_keys(dir.path());
        let m = manifest(7);
        let permit = release_permit(&m, "n-1");
        assert!(
            keys.sign_permit(&permit).unwrap_err().contains("no permit key"),
            "no key, no permit"
        );
        let permit_key = keys.init(KeyKind::Permit).unwrap();
        let signature = keys.sign_permit(&permit).unwrap();
        assert!(kordlet_secrets::verify(
            &permit_key,
            kordlet_secrets::sign::PERMIT,
            &kordlet_types::receipt::permit_signing_bytes(&permit),
            &kordlet_secrets::Signature::from_hex(&signature).unwrap()
        ));
        assert!(
            keys.sign_release(&m, &permit, &signature)
                .unwrap_err()
                .contains("no fleet key")
        );
        let fleet = keys.init(KeyKind::Fleet).unwrap();

        // Another manifest, a forged signature, another epoch or an expired permit sign nothing.
        assert!(keys.sign_release(&manifest(8), &permit, &signature).is_err());
        assert!(keys.sign_release(&m, &permit, &"00".repeat(64)).is_err());
        let mut other_epoch = release_permit(&m, "n-2");
        other_epoch.epoch = 4;
        assert!(keys.sign_permit(&other_epoch).unwrap_err().contains("epoch"));
        let mut expired = release_permit(&m, "n-3");
        expired.expires_at_us = expired.not_before_us - 1;
        assert!(keys.sign_permit(&expired).is_err());
        let mut long = release_permit(&m, "n-4");
        long.expires_at_us = long.not_before_us + MAX_PERMIT_US + 1;
        assert!(keys.sign_permit(&long).is_err());

        let signed = kordlet_types::events::release::SignedManifest {
            signature: keys.sign_release(&m, &permit, &signature).unwrap(),
            manifest: m.clone(),
        };
        assert!(crate::update::verify(&signed, &fleet));
        assert!(
            !crate::update::verify(&signed, &permit_key),
            "signed with the fleet key only"
        );
        assert!(
            keys.sign_release(&m, &permit, &signature)
                .unwrap_err()
                .contains("used already"),
            "a permit signs once"
        );
    }

    // The control service answers the signing ops only when it holds the keys, and only to the controller.
    #[test]
    fn the_control_service_answers_signing_ops_only_with_keys() {
        let dir = tempfile::tempdir().unwrap();
        let ctl = control(dir.path(), "http://127.0.0.1:9".into());
        let refused = ctl.call(&serde_json::json!({"op": "keys"}));
        assert!(
            refused["error"].as_str().unwrap().contains("no signing keys"),
            "{refused}"
        );
        let spent = SpentFrames::open(&dir.path().join("spent2")).unwrap();
        let with_keys = FxControl::new(BrokerHost::new(), Box::new(TestSeal), Box::new(|_| None), me(), spent)
            .with_keys(signing_keys(dir.path()));
        let peer = kordlet_proc::PeerCred {
            uid: kordlet_proc::peer::current_uid(),
            pid: me().pid,
        };
        let made = with_keys.handle(&peer, &serde_json::json!({"op": "key-init", "key": "permit"}));
        assert_eq!(made["ok"], true, "{made}");
        let stranger = kordlet_proc::PeerCred {
            uid: kordlet_proc::peer::current_uid(),
            pid: std::process::id().wrapping_add(1_000_000),
        };
        let other = with_keys.handle(&stranger, &serde_json::json!({"op": "keys"}));
        assert_eq!(other["ok"], false, "{other}");
    }

    // --- effects (P8-02) ------------------------------------------------------------------------------------------

    use kordlet_targets::driver::{TargetSpec, Targets};
    use serde_json::{Value, json};
    use std::sync::Arc;

    const HOST: &str = "ssh:lab:host-a";
    const NODE: &str = "hv:lab:node:n1";
    const BOARD: &str = "device:lab:board:SN42";

    fn ssh_host(runner: Arc<kordlet_testkit::fake_ssh::FakeSsh>) -> kordlet_targets::ssh::SshHost {
        kordlet_targets::ssh::SshHost::new(
            kordlet_targets::ssh::SshProfile {
                host: "host-a".into(),
                uri: HOST.into(),
                read_only: vec![vec!["uptime".into()]],
                mutating: vec![vec!["systemctl".into(), "restart".into()]],
                mutating_tier: 2,
                highest_tier: 3,
                protected_children: vec![],
                blast_radius: "host".into(),
                observe: vec![("boot_id".into(), vec!["cat".into(), "/proc/boot_id".into()])],
                facts_ttl_s: 300,
            },
            runner,
        )
    }

    /// The control service of `dir` serving effects on `targets`, with the permit key made in its store.
    fn effects_control(dir: &Path, targets: Targets) -> FxControl {
        let host = EffectHost::new(
            targets,
            vec![json!({"uri": HOST, "kind": "ssh"})],
            kordlet_targets::effects::intent::IntentStore::open(&dir.join("intents")).unwrap(),
            dir.join("receipts"),
            kordlet_secrets::file::FileStore::new(dir.join("store")),
            kordlet_testkit::sut::test_grant(),
            3,
        )
        .unwrap();
        let keys = signing_keys(dir);
        keys.init(KeyKind::Permit).unwrap();
        FxControl::new(
            BrokerHost::new(),
            Box::new(TestSeal),
            Box::new(|_| None),
            me(),
            SpentFrames::open(&dir.join("spent")).unwrap(),
        )
        .with_keys(keys)
        .with_effects(host)
    }

    fn controller() -> kordlet_proc::PeerCred {
        kordlet_proc::PeerCred {
            uid: kordlet_proc::peer::current_uid(),
            pid: me().pid,
        }
    }

    /// An effect request for `payload` under a permit from `source` that fx's own permit key signed.
    fn effect_req(dir: &Path, payload: &Value, source: &str, nonce: &str, fences: &[(&str, u64)]) -> Value {
        let now = kordlet_proc::clock::wall_us().0;
        let fences: std::collections::BTreeMap<String, u64> = fences.iter().map(|(r, f)| (r.to_string(), *f)).collect();
        let permit = kordlet_types::receipt::Permit {
            effect: payload["effect_type"].as_str().unwrap().into(),
            payload_sha256: kordlet_targets::effects::permit::payload_sha256(payload),
            attempt: 1,
            fences: fences.clone(),
            source: source.into(),
            not_before_us: now - 1_000_000,
            expires_at_us: now + 600_000_000,
            nonce: nonce.into(),
            epoch: 3,
        };
        let signature = signing_keys(dir).sign_permit(&permit).unwrap();
        json!({"op": "effect", "permit": permit, "signature": signature, "payload": payload, "fences": fences})
    }

    fn receipt_key(ctl: &FxControl) -> kordlet_secrets::PublicKey {
        let listed = ctl.handle(&controller(), &json!({"op": "targets"}));
        kordlet_secrets::PublicKey::from_hex(listed["receipt_key"].as_str().unwrap()).unwrap()
    }

    fn receipt_of(answer: &Value) -> kordlet_types::receipt::EvidenceReceipt {
        serde_json::from_value(answer["receipt"].clone()).unwrap()
    }

    // An SSH effect runs once, under a permit fx checks itself, and answers a receipt sealed with fx's receipt key: a
    // replay finds its intent and is never started again; a forged permit, one for another payload, one whose source
    // does not authorize the target's tier, an unknown target and a stale fence perform nothing; the read-back of a
    // nonce answers its intent and its receipt; and only the controller process is served.
    #[test]
    fn an_ssh_effect_runs_once_under_a_permit_fx_checks_and_answers_a_signed_receipt() {
        use kordlet_testkit::fake_ssh::{Answer, FakeSsh};
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeSsh::new([
            ("/proc/boot_id", Answer::Exit(0, "b1".into())),
            ("'cache'", Answer::Lost),
            ("'systemctl' 'restart'", Answer::Exit(0, String::new())),
        ]));
        let mut targets = Targets::new();
        targets
            .add(Arc::new(ssh_host(host.clone())), TargetSpec { uri: HOST.into() })
            .unwrap();
        let ctl = effects_control(dir.path(), targets);
        let key = receipt_key(&ctl);
        let payload = json!({"effect_type": "ssh.exec", "targets": [HOST],
            "params": {"argv": ["systemctl", "restart", "app"]}, "run": "run-1", "phase": "apply"});
        let req = effect_req(dir.path(), &payload, "grant:g-1", "n-ssh-1", &[(HOST, 3)]);
        let done = ctl.handle(&controller(), &req);
        assert_eq!(done["ok"], true, "{done}");
        let receipt = receipt_of(&done);
        assert_eq!((receipt.kind.as_str(), receipt.status.as_str()), ("effect", "passed"));
        assert_eq!(receipt.subject, "effect:n-ssh-1");
        assert!(
            receipt
                .inputs
                .contains(&kordlet_targets::effects::permit::payload_sha256(&payload))
        );
        assert!(kordlet_targets::effects::receipt::intact(&key, &receipt));
        assert_eq!(receipt.produced_by["boot_id"], ctl.boot());
        let restarts = || host.sent().iter().filter(|s| s.contains("'systemctl'")).count();
        assert_eq!(restarts(), 1);
        let again = ctl.handle(&controller(), &req);
        assert_eq!(
            (&again["ok"], &again["inspect"]),
            (&json!(false), &json!(true)),
            "{again}"
        );
        let status = ctl.handle(&controller(), &json!({"op": "effect-status", "nonce": "n-ssh-1"}));
        assert_eq!(status["intent"], true);
        assert_eq!(receipt_of(&status), receipt);
        let none = ctl.handle(&controller(), &json!({"op": "effect-status", "nonce": "n-never"}));
        assert_eq!((&none["intent"], &none["receipt"]), (&json!(false), &Value::Null));
        // A step whose answer is lost is unknown: kept unknown in the receipt and its read-back, never sent again.
        let cache = json!({"effect_type": "ssh.exec", "targets": [HOST],
            "params": {"argv": ["systemctl", "restart", "cache"]}});
        let lost = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &cache, "grant:g-1", "n-ssh-lost", &[(HOST, 3)]),
        );
        assert_eq!(receipt_of(&lost).status, "unknown", "{lost}");
        assert_eq!(receipt_of(&lost).observed["steps"][0]["exit_code"], Value::Null);
        let status = ctl.handle(&controller(), &json!({"op": "effect-status", "nonce": "n-ssh-lost"}));
        assert_eq!(receipt_of(&status).status, "unknown");
        assert_eq!(restarts(), 2);

        let mut forged = effect_req(dir.path(), &payload, "grant:g-1", "n-ssh-2", &[(HOST, 3)]);
        forged["signature"] = json!("00".repeat(64));
        let mut other = effect_req(dir.path(), &payload, "grant:g-1", "n-ssh-3", &[(HOST, 3)]);
        other["payload"]["params"]["argv"] = json!(["systemctl", "restart", "db"]);
        let automatic = effect_req(dir.path(), &payload, "enrollment", "n-ssh-4", &[(HOST, 3)]);
        let mut stale = effect_req(dir.path(), &payload, "grant:g-1", "n-ssh-5", &[(HOST, 3)]);
        stale["fences"] = json!({HOST: 4});
        let elsewhere = json!({"effect_type": "ssh.exec", "targets": ["ssh:lab:host-b"],
            "params": {"argv": ["uptime"]}});
        let unknown = effect_req(dir.path(), &elsewhere, "enrollment", "n-ssh-6", &[]);
        for (refused, why) in [
            (forged, "signature"),
            (other, "hash"),
            (automatic, "tier 2"),
            (stale, "fence"),
            (unknown, "no target"),
        ] {
            let answer = ctl.handle(&controller(), &refused);
            assert_eq!(
                (&answer["ok"], &answer["performed"]),
                (&json!(false), &json!(false)),
                "{answer}"
            );
            assert!(answer["error"].as_str().unwrap().contains(why), "{why}: {answer}");
        }
        assert_eq!(restarts(), 2, "nothing else was sent");
        let stranger = kordlet_proc::PeerCred {
            uid: kordlet_proc::peer::current_uid(),
            pid: std::process::id().wrapping_add(1_000_000),
        };
        let req = effect_req(dir.path(), &payload, "grant:g-1", "n-ssh-7", &[(HOST, 3)]);
        assert_eq!(ctl.handle(&stranger, &req)["ok"], false);
        assert_eq!(restarts(), 2);
    }

    // fx keeps its own count of each target: while an effect runs on a target, another one for it is refused and
    // nothing of it starts or spends its nonce; a permit whose lease fence is older than one fx already saw is refused
    // although the request names exactly the permit's own fences; and a tier 2 approval never reaches what the target
    // plans at tier 3 (a flag after the mutating prefix), which a tier 3 approval does.
    #[test]
    fn fx_runs_one_effect_per_target_and_trusts_no_fence_older_than_one_it_saw() {
        use kordlet_testkit::fake_ssh::{Answer, FakeSsh};
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeSsh::new([
            ("/proc/boot_id", Answer::Exit(0, "b1".into())),
            ("'systemctl' 'restart'", Answer::Exit(0, String::new())),
        ]));
        let mut targets = Targets::new();
        targets
            .add(Arc::new(ssh_host(host.clone())), TargetSpec { uri: HOST.into() })
            .unwrap();
        let ctl = effects_control(dir.path(), targets);
        let restarts = || host.sent().iter().filter(|s| s.contains("'systemctl'")).count();
        let payload = json!({"effect_type": "ssh.exec", "targets": [HOST],
            "params": {"argv": ["systemctl", "restart", "app"]}});
        let effects = ctl.effects.as_ref().unwrap();
        let running = effects.mark_busy(HOST, "n-first").unwrap();
        let busy = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &payload, "grant:g-1", "n-second", &[(HOST, 5)]),
        );
        assert_eq!(busy["performed"], false, "{busy}");
        assert!(
            busy["error"]
                .as_str()
                .unwrap()
                .contains("busy with another effect (permit n-first)"),
            "{busy}"
        );
        assert!(!effects.intents.exists("n-second"), "its nonce is not spent");
        drop(running);
        let done = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &payload, "grant:g-1", "n-second", &[(HOST, 5)]),
        );
        assert_eq!(receipt_of(&done).status, "passed", "{done}");
        assert!(effects.busy.lock().unwrap().is_empty(), "the target is free again");
        // A permit for the lease before (fence 4) is stale, though the request names its own fence.
        let stale = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &payload, "grant:g-1", "n-stale", &[(HOST, 4)]),
        );
        assert!(stale["error"].as_str().unwrap().contains("fence"), "{stale}");
        assert_eq!(restarts(), 1);
        // `systemctl restart app --now` is tier 3 on this host: a tier 2 tap does not reach it, a passkey does.
        let flagged = json!({"effect_type": "ssh.exec", "targets": [HOST],
            "params": {"argv": ["systemctl", "restart", "app", "--now"]}});
        let tapped = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &flagged, "approval:t2:ap-1", "n-tap", &[(HOST, 5)]),
        );
        assert!(tapped["error"].as_str().unwrap().contains("tier 3"), "{tapped}");
        assert_eq!(restarts(), 1, "nothing was sent on the tap");
        let asserted = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &flagged, "approval:t3:ap-2", "n-passkey", &[(HOST, 5)]),
        );
        assert_eq!(receipt_of(&asserted).status, "passed", "{asserted}");
    }

    // A custody observation whose permit expired by the time its intent would be made makes none and reads nothing.
    #[test]
    fn an_observation_whose_permit_expired_before_its_intent_makes_none() {
        use kordlet_testkit::fake_ssh::{Answer, FakeSsh};
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeSsh::new([("/proc/boot_id", Answer::Exit(0, "b1".into()))]));
        let mut targets = Targets::new();
        targets
            .add(Arc::new(ssh_host(host.clone())), TargetSpec { uri: HOST.into() })
            .unwrap();
        let mut ctl = effects_control(dir.path(), targets);
        // The clock reads now once, then an hour later: past the permit's ten minutes.
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let effects = ctl.effects.take().unwrap().with_clock(Box::new(move || {
            let now = kordlet_proc::clock::wall_us().0;
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                now
            } else {
                now + 3_600_000_000
            }
        }));
        let ctl = ctl.with_effects(effects);
        let observe = json!({"effect_type": OBSERVE_EFFECT, "targets": [HOST], "params": {"reads_back": "n-x"},
            "expect": [{"key": "boot_id"}]});
        let answer = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &observe, "enrollment", "n-late", &[]),
        );
        assert_eq!(answer["performed"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains("expired"), "{answer}");
        assert!(!ctl.effects.as_ref().unwrap().intents.exists("n-late"));
        assert!(host.sent().is_empty(), "nothing was read");
    }

    // A hypervisor effect runs once and is confirmed by its postcondition; a synced shutdown whose guest agent is dead
    // is never sent; a custody observation of the node under its own permit answers each expect rule as it holds and
    // sends nothing; and a guarded reset of a VM outside the profile's is refused before anything is sent.
    #[test]
    fn a_lost_hypervisor_answer_is_unknown_and_is_read_back_by_a_signed_observation() {
        let dir = tempfile::tempdir().unwrap();
        let hv = Arc::new(kordlet_testkit::fake_hv::FakeHv::new(&[
            (101, "running", "ok"),
            (102, "stopped", "none"),
        ]));
        hv.kill_agent(101);
        let node = kordlet_targets::hv::node::HvNode::new(
            kordlet_targets::hv::node::HvProfile {
                uri: NODE.into(),
                resettable: vec![102],
                controller_host: false,
            },
            hv.clone(),
            dir.path().join("stage"),
        );
        let mut targets = Targets::new();
        targets.add(Arc::new(node), TargetSpec { uri: NODE.into() }).unwrap();
        let ctl = effects_control(dir.path(), targets);
        let key = receipt_key(&ctl);
        let stop = json!({"effect_type": "vm.shutdown_synced", "targets": [NODE], "params": {"vmid": 101},
            "expect": [{"key": "vm:101", "equals": "stopped"}]});
        let refused = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &stop, "approval:t3:ap-1", "n-hv-1", &[(NODE, 1)]),
        );
        assert!(
            refused["error"].as_str().unwrap().contains("precondition"),
            "a dead guest agent stops a synced shutdown before it is sent: {refused}"
        );
        let shutdowns = || hv.calls().iter().filter(|c| c.starts_with("shutdown_synced")).count();
        assert_eq!(shutdowns(), 0);
        let start = json!({"effect_type": "vm.start", "targets": [NODE], "params": {"vmid": 102}});
        let done = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &start, "grant:g-1", "n-hv-0", &[(NODE, 1)]),
        );
        let receipt = receipt_of(&done);
        assert_eq!(receipt.status, "passed", "{done}");
        assert_eq!(receipt.observed["postconditions"][0]["key"], "vm:102");
        assert!(kordlet_targets::effects::receipt::intact(&key, &receipt));
        let read_back = json!({"effect_type": OBSERVE_EFFECT, "targets": [NODE], "params": {"reads_back": "n-hv-1"},
            "expect": [{"key": "vm:101", "equals": "stopped"}, {"key": "agent:101"}]});
        let seen = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &read_back, "enrollment", "n-hv-2", &[]),
        );
        let observation = receipt_of(&seen);
        assert_eq!(
            (observation.kind.as_str(), observation.status.as_str()),
            ("observation", "not_matched")
        );
        assert_eq!(observation.observed["expect"][0]["holds"], false);
        assert_eq!(observation.observed["expect"][1]["holds"], true);
        assert_eq!(observation.observed["facts"]["vm:101"], "running");
        assert!(kordlet_targets::effects::receipt::intact(&key, &observation));
        assert_eq!(shutdowns(), 0, "the read-back sent nothing");
        let reset = json!({"effect_type": "vm.reset_guarded", "targets": [NODE], "params": {"vmid": 101}});
        let refused = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &reset, "grant:g-1", "n-hv-3", &[(NODE, 1)]),
        );
        assert_eq!(refused["performed"], false, "{refused}");
        assert!(!hv.calls().iter().any(|c| c.starts_with("reset")));
    }

    // A device flash under a grant runs the enrolled tool once on the board whose serial the port reports, and is
    // confirmed by the firmware hash read back; a board that reports another serial is refused before anything is
    // written; and a dispatch (always tier 3) under a grant is refused.
    #[test]
    fn a_device_flash_is_confirmed_by_read_back_and_a_wrong_board_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("fw.bin");
        std::fs::write(&image, b"firmware v2").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware v2");
        let board = |serial: &str, device: Arc<kordlet_testkit::fake_device::FakeDevice>| {
            kordlet_targets::device::serial::DeviceTarget::new(
                kordlet_targets::device::profile::DeviceProfile {
                    uri: format!("device:lab:board:{serial}"),
                    port: "/dev/ttyUSB0".into(),
                    serial: serial.into(),
                    blast_radius: "bench".into(),
                    read_identity: vec!["devtool".into(), "id".into(), "{port}".into()],
                    flash: vec!["devtool".into(), "flash".into(), "{port}".into(), "{file}".into()],
                    dispatch: vec!["devtool".into(), "print".into(), "{port}".into(), "{file}".into()],
                    read_firmware: vec!["devtool".into(), "fw".into(), "{port}".into()],
                },
                device,
                dir.path().join("stage"),
            )
        };
        let right = Arc::new(kordlet_testkit::fake_device::FakeDevice::new("SN42"));
        let wrong = Arc::new(kordlet_testkit::fake_device::FakeDevice::new("SN99"));
        let mut targets = Targets::new();
        targets
            .add(Arc::new(board("SN42", right.clone())), TargetSpec { uri: BOARD.into() })
            .unwrap();
        targets
            .add(
                Arc::new(board("SN43", wrong.clone())),
                TargetSpec {
                    uri: "device:lab:board:SN43".into(),
                },
            )
            .unwrap();
        let ctl = effects_control(dir.path(), targets);
        let flash = |target: &str| {
            json!({"effect_type": "device.flash", "targets": [target],
                "params": {"file": image.display().to_string(), "sha256": sha}})
        };
        let done = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &flash(BOARD), "grant:g-1", "n-dev-1", &[(BOARD, 2)]),
        );
        let receipt = receipt_of(&done);
        assert_eq!(receipt.status, "passed", "{done}");
        assert_eq!(receipt.observed["postconditions"][0]["holds"], true);
        let flashes =
            |d: &kordlet_testkit::fake_device::FakeDevice| d.runs().iter().filter(|r| r[1] == "flash").count();
        assert_eq!(flashes(&right), 1);
        let refused = ctl.handle(
            &controller(),
            &effect_req(
                dir.path(),
                &flash("device:lab:board:SN43"),
                "grant:g-1",
                "n-dev-2",
                &[("device:lab:board:SN43", 1)],
            ),
        );
        assert_eq!(refused["performed"], false, "{refused}");
        assert_eq!(flashes(&wrong), 0, "a board with another serial is never written");
        let job = json!({"effect_type": "device.dispatch", "targets": [BOARD],
            "params": {"file": image.display().to_string(), "sha256": sha}});
        let dispatch = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &job, "grant:g-1", "n-dev-3", &[(BOARD, 2)]),
        );
        assert!(dispatch["error"].as_str().unwrap().contains("tier 3"), "{dispatch}");
        assert!(!right.runs().iter().any(|r| r[1] == "print"));
    }

    // `[[custody.targets]]` is checked when the configuration is read: a target needs the stage directory, and an
    // unsound target refuses the whole configuration; fx with no targets refuses every effect, naming the target.
    #[test]
    fn the_custody_targets_are_checked_with_the_configuration() {
        let key = kordlet_secrets::sign::Signer::from_seed(&[3; 32]).public_key().to_hex();
        let head = format!(
            "intent_dir = \"/var/kordlet/fx/intents\"\nreceipts_dir = \"/var/kordlet/fx/receipts\"\npermit_key = \"{key}\"\nepoch = 1\n"
        );
        let custody = custody_table("/var/kordlet/fx", "http://127.0.0.1:9");
        let target = "[[custody.targets]]\nkind = \"hv_node\"\nuri = \"hv:lab:node:n1\"\n\
                      [custody.targets.ops]\ninventory = [\"nodetool\", \"list\"]\n";
        let with_stage = custody.replace(
            "key_slot = \"fx/lease-seal\"\n",
            "key_slot = \"fx/lease-seal\"\nstage_dir = \"/var/kordlet/fx/stage\"\n",
        );
        let parsed = parse_config(&format!("{head}{with_stage}{target}")).unwrap();
        let c = parsed.custody.unwrap();
        assert_eq!((c.targets.len(), c.targets[0]["kind"].as_str()), (1, Some("hv_node")));
        assert_eq!(c.intent_dir, PathBuf::from("/var/kordlet/fx/intents"));
        assert!(
            parse_config(&format!("{head}{custody}{target}"))
                .unwrap_err()
                .contains("stage_dir")
        );
        let unsound = target.replace("inventory", "format");
        assert!(parse_config(&format!("{head}{with_stage}{unsound}")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let ctl = effects_control(dir.path(), Targets::new());
        let payload = json!({"effect_type": "vm.start", "targets": [NODE], "params": {"vmid": 101}});
        let answer = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &payload, "grant:g-1", "n-none", &[(NODE, 1)]),
        );
        assert!(
            answer["error"].as_str().unwrap().contains("no target hv:lab:node:n1"),
            "{answer}"
        );
    }

    // A forge enrolled in `[[custody.targets]]` opens a pull request with the token of fx's own custody store, never
    // one of the worker's, once under its permit, answering a signed receipt on its read-back rule; a merge whose answer
    // the forge lost (a server error) is unknown, is never started again, and its read-back (a signed observation of
    // the pull request) shows it was not merged.
    #[test]
    fn a_forge_effect_runs_with_fxs_own_token_and_a_lost_merge_is_read_back() {
        use kordlet_secrets::SecretStore as _;
        let python = kordlet_testkit::scenario::python_executable();
        assert!(
            std::process::Command::new(&python)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success()),
            "the fake forge needs a Python 3 interpreter; `{python}` does not run"
        );
        const FORGE: &str = "forge:lab:project";
        let (main, head) = ("1".repeat(40), "2".repeat(40));
        let dir = tempfile::tempdir().unwrap();
        let mut spec = kordlet_testkit::fake_endpoint::basic_spec("owner/repo", "main", &main);
        spec["repos"]["owner/repo"]["branches"]["kordlet/x"] = json!({"sha": head, "protected": false});
        spec["repos"]["owner/repo"]["commits"][&head] = json!({"parents": [main], "tree": "3".repeat(40)});
        spec["script"] = json!([{"match": "PUT /repos/owner/repo/pulls/1/merge",
            "responses": [{"status": 502, "body": {"message": "Bad Gateway"}}]}]);
        let fake = kordlet_testkit::fake_endpoint::ForgeServer::start(&dir.path().join("forge"), &spec).unwrap();
        let store = kordlet_secrets::file::FileStore::new(dir.path().join("store"));
        store
            .write(
                &kordlet_testkit::sut::test_grant(),
                &"forge/token".parse().unwrap(),
                &kordlet_secrets::Secret::from_string("fx-custody-forge-token-0123".into()),
            )
            .unwrap();
        let entry = json!({"kind": "forge", "uri": FORGE, "repo": "owner/repo", "program": fake.gh(),
            "token_slot": "forge/token", "bases": ["main"], "heads": ["kordlet/"]});
        let (targets, described) = kordlet_targets::driver::configured(
            &[entry],
            Arc::new(kordlet_proc::run::SystemRunner),
            &dir.path().join("stage"),
            Arc::new(kordlet_secrets::file::FileStore::new(dir.path().join("store"))),
        )
        .unwrap();
        assert_eq!(described[0]["effects"], json!(["forge.pr_open", "forge.pr_merge"]));
        let ctl = effects_control(dir.path(), targets);
        let key = receipt_key(&ctl);
        let pr = |effect: &str, state: &str| {
            let mut params = json!({"base": "main", "head": "kordlet/x", "revision": head});
            if effect == "forge.pr_open" {
                params["title"] = json!("Add the feature");
            }
            json!({"effect_type": effect, "targets": [FORGE], "params": params,
                "expect": [{"key": "pr:main:kordlet/x", "equals": format!("{state}@{head}")}]})
        };
        let open = ctl.handle(
            &controller(),
            &effect_req(
                dir.path(),
                &pr("forge.pr_open", "open"),
                "grant:g-1",
                "n-pr-1",
                &[(FORGE, 1)],
            ),
        );
        let receipt = receipt_of(&open);
        assert_eq!(receipt.status, "passed", "{open}");
        assert!(kordlet_targets::effects::receipt::intact(&key, &receipt));
        let merge = effect_req(
            dir.path(),
            &pr("forge.pr_merge", "merged"),
            "grant:g-1",
            "n-pr-2",
            &[(FORGE, 1)],
        );
        let lost = ctl.handle(&controller(), &merge);
        assert_eq!(receipt_of(&lost).status, "unknown", "{lost}");
        let again = ctl.handle(&controller(), &merge);
        assert_eq!(again["inspect"], true, "{again}");
        let read_back = json!({"effect_type": OBSERVE_EFFECT, "targets": [FORGE], "params": {"reads_back": "n-pr-2"},
            "expect": pr("forge.pr_merge", "merged")["expect"]});
        let seen = ctl.handle(
            &controller(),
            &effect_req(dir.path(), &read_back, "enrollment", "n-pr-3", &[]),
        );
        let observation = receipt_of(&seen);
        assert_eq!(observation.status, "not_matched", "{seen}");
        assert_eq!(
            observation.observed["facts"]["pr:main:kordlet/x"],
            format!("open@{head}")
        );
        assert!(kordlet_targets::effects::receipt::intact(&key, &observation));
        let sent: Vec<String> = fake
            .mutations()
            .iter()
            .map(|m| format!("{} {}", m.method, m.path))
            .collect();
        assert_eq!(
            sent,
            ["POST /repos/owner/repo/pulls", "PUT /repos/owner/repo/pulls/1/merge"]
        );
    }
}
