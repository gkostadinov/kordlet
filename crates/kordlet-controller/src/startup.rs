//! Starting the controller: configuration, extensions, the handle and the services.
//!
//! Start-up is crash-only: it is the recovery path. It rebuilds `LiveState` and the catalog from the entity
//! documents and the non-journaled tables, verifies the tail of the hash chain, starts the ingress thread and the
//! post-commit stage, registers the projections, drives each `AsyncProjection` from its own watermark, submits
//! `System::Started { last_alive }` (which parity mode ignores and `RestartGrace` uses), starts the clock driver and
//! the disk guard, and finally every service through its `service()` function.
//!
//! [`start`] needs a tokio runtime (it spawns tasks) and panics when the journal cannot be read;
//! [`try_start_with`] answers the error instead and lets a test or the simulator plant its own decider.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::engine::Outbound;
use kordlet_domain::{Actor, Command, Prompts, Rejection, Reply, Submission};
use kordlet_journal::{AsyncProjection, Journal, JournalError, Projection, ReadPool, TxError};
use kordlet_kit::Kit;
use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, Clock, Entropy};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::bus::{Bus, BusLimits, EphemeralBus, EventStream};
use crate::disk_guard::{DiskGuard, FreeBytes};
use crate::ingress::Ingress;
use crate::live_state::LiveState;
use crate::reactor::{Outbox, Reactor, ViolationLimiter};
use crate::timers::TimerRoute;
use crate::tx_view::Catalog;
use crate::writer_loop::{Decider, Engine, JobOutput, SubmitError};

/// Listeners, data paths and limits of the shell. P1-23 builds them from `kordlet.toml`.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Ring, lag and catch-up sizes of the event bus.
    pub bus: BusLimits,
    /// Ephemeral frames kept for a slow subscriber before it skips some.
    pub ephemeral: usize,
    /// Run the clock driver (a pass every `tick_seconds`). Tests turn it off and call `clock_driver::pass`.
    pub clock_driver: bool,
    /// The free-space floor of the data directory (1 GiB).
    pub disk_floor_bytes: u64,
    /// Answers free bytes on the data directory.
    pub free_bytes: FreeBytes,
    /// How often the disk guard checks whether a full disk has space again; zero turns the loop off.
    pub disk_check_interval: Duration,
    /// How often the custody isolation fact is checked again after start ([`Handle::check_custody`]); zero turns the
    /// loop off.
    pub custody_check_interval: Duration,
    /// How long the writer keeps the receipt of a submission's idempotency key; `None` keeps it forever.
    pub idem_ttl_us: Option<i64>,
    /// Events at the head of the chain that start-up verifies.
    pub tail_check: usize,
    /// Caller submissions that may wait for the writer at once before `SubmitError::Overloaded` (see `ingress.rs`).
    pub ingress_queue: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            bus: BusLimits::default(),
            ephemeral: 1024,
            clock_driver: true,
            disk_floor_bytes: kordlet_journal::reserve::MIN_FREE_BYTES,
            free_bytes: kordlet_proc::sysfacts::free_disk,
            disk_check_interval: Duration::from_secs(5),
            custody_check_interval: Duration::from_secs(600),
            idem_ttl_us: Some(7 * 24 * 3600 * 1_000_000),
            tail_check: 1024,
            ingress_queue: 4096,
        }
    }
}

/// Controller configuration: the domain configuration plus listeners, data paths and limits.
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub domain: kordlet_domain::config::Config,
    /// The flags that are on; empty is parity mode.
    pub flags: kordlet_types::Flags,
    /// The private run directory that holds the admin socket; `None` serves no admin socket.
    pub run_dir: Option<PathBuf>,
    pub limits: Limits,
    /// The custody process the controller opens candidate replays' broker sessions in (`crate::fx_sessions`); `None`
    /// opens none.
    pub custody: Option<crate::fx_sessions::CustodyConfig>,
    /// The custody process's control socket (`[custody] fx_socket`): fleet releases and permits are signed through it
    /// (`crate::release`, `crate::approvals_svc`); `None` signs neither.
    pub fx_socket: Option<PathBuf>,
    /// The owner's retention settings (`[retention]`): transcripts are kept in full unless the owner set a compaction
    /// window (`crate::retention_svc::compact_transcripts`).
    pub retention: kordlet_journal::retention::RetentionPolicy,
    /// Where transcript compaction reads which runs eval cases reference; `None` when this controller knows of no
    /// eval plane.
    pub eval_refs: Option<crate::retention_svc::EvalRefs>,
}

impl Config {
    /// Parity mode with the default limits around a domain configuration.
    pub fn new(domain: kordlet_domain::config::Config) -> Config {
        Config {
            domain,
            ..Config::default()
        }
    }
}

/// What the binary hands to `start` beyond the controller's own parts.
#[derive(Default)]
pub struct Extensions {
    pub services: Vec<ServiceFactory>,
    pub projections: Vec<Box<dyn Projection>>,
    pub async_projections: Vec<Box<dyn AsyncProjection>>,
}

/// What a service may use.
pub struct ServiceDeps {
    pub handle: Handle,
    pub config: Arc<Config>,
    pub clock: Arc<dyn Clock>,
    pub grant: LiveGrant,
    pub kit: Arc<Kit>,
    /// The engine's prompts: the builtin kit overlaid per step with the card's layers, so a service reads a step's
    /// kit data files from the kit its attempt records (`Prompts::data_layered`).
    pub prompts: Arc<dyn Prompts + Send + Sync>,
}

/// Starts a service, or returns `None` when it has nothing to run.
pub type ServiceFactory = fn(&ServiceDeps) -> Option<ServiceHandle>;

/// A running service.
pub struct ServiceHandle {
    pub name: &'static str,
    /// The service's shared state, for example an index that the API reads.
    pub state: Option<Arc<dyn Any + Send + Sync>>,
    pub task: tokio::task::JoinHandle<()>,
}

/// What a test or the simulator may plant instead of the production parts.
pub struct StartOptions {
    /// `kordlet_domain::decide` by default.
    pub decider: Decider,
    /// `timers::route` by default.
    pub timer_route: TimerRoute,
    /// The operating system's random generator by default.
    pub entropy: Box<dyn Entropy>,
    /// The kit by default, overlaid per step with the card's variants from the journal's content store
    /// (`kordlet_kit::store::LayeredPrompts`).
    pub prompts: Option<Arc<dyn Prompts + Send + Sync>>,
    /// `kordlet_domain::react` by default.
    pub reactor: Reactor,
}

impl Default for StartOptions {
    fn default() -> Self {
        StartOptions {
            decider: kordlet_domain::decide,
            timer_route: crate::timers::route,
            entropy: Box::new(kordlet_secrets::sign::OsEntropy),
            prompts: None,
            reactor: kordlet_domain::react,
        }
    }
}

/// Why the controller could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the journal could not be read: {0}")]
    Journal(#[from] JournalError),
    #[error("a controller thread could not start: {0}")]
    Io(#[from] std::io::Error),
}

/// The shared parts of a running controller.
pub struct Core {
    pub(crate) cfg: Arc<Config>,
    pub(crate) journal: Journal,
    pub(crate) engine: Arc<Engine>,
    pub(crate) ingress: Ingress,
    pub(crate) live: Arc<LiveState>,
    pub(crate) bus: Bus,
    pub(crate) ephemeral: EphemeralBus,
    pub(crate) outbox: Outbox,
    pub(crate) disk: DiskGuard,
    /// Set once when the clock's tick fails (`clock_driver.rs`).
    pub(crate) clock_failed: watch::Sender<bool>,
    /// Due timers the clock driver skips until the next start: unknown kind, or a firing that failed.
    pub(crate) skipped_timers: Mutex<HashSet<(String, i64)>>,
    pub(crate) reactor: Reactor,
    pub(crate) violations: ViolationLimiter,
    stopped: AtomicBool,
    reloading: Arc<AtomicBool>,
    services: Mutex<HashMap<&'static str, Arc<dyn Any + Send + Sync>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    post_commit: Mutex<Option<JoinHandle<()>>>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    hooks: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Core {
    /// `LiveState` may no longer match the journal: rebuild it inside a writer job, so no commit lands meanwhile.
    pub(crate) fn live_doubt(&self) {
        if self.reloading.swap(true, Ordering::SeqCst) {
            return;
        }
        let live = self.live.clone();
        let readers = self.journal.readers();
        let reloading = self.reloading.clone();
        let job_flag = reloading.clone();
        let rx = self.ingress.shell(
            Box::new(move |_, _tx, _| {
                let reloaded = live.reload(&readers);
                job_flag.store(false, Ordering::SeqCst);
                reloaded.map_err(|e| TxError::Corrupt(e.to_string()))?;
                Ok(JobOutput::default())
            }),
            true,
        );
        // A job that never ran (the writer stopped) or failed must not leave the flag set forever.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if !matches!(rx.await, Ok(Ok(_))) {
                    reloading.store(false, Ordering::SeqCst);
                }
            });
        } else {
            drop(rx);
            reloading.store(false, Ordering::SeqCst);
        }
    }

    /// A background part of the controller ended unexpectedly: enter degraded mode `mode` and record it.
    pub(crate) fn part_failed(&self, mode: &str, what: &str) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        tracing::error!(mode, what, "a background part of the controller stopped");
        let mut detail = Map::new();
        detail.insert("part".into(), Value::String(what.to_string()));
        self.live.set_degraded(mode, Some(detail));
        crate::reactor::record_violation(self, mode, None);
    }

    fn spawn(&self, task: JoinHandle<()>) {
        lock(&self.tasks).push(task);
    }
}

/// The only way other crates reach the controller. Cloneable.
#[derive(Clone)]
pub struct Handle {
    core: Arc<Core>,
}

impl Handle {
    pub(crate) fn from_core(core: Arc<Core>) -> Handle {
        Handle { core }
    }

    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// Submits a command to the single writer (the contract of plan section 3.7).
    ///
    /// `Rejection` has no variant for a failure of the shell itself, so every [`SubmitError`] other than a
    /// rejection answers `Rejection::RateLimited` (v1's 429 with `Retry-After: 60`): a decider panic or failed
    /// transaction (`Internal`), low or full disk, an overloaded queue, a failed clock, a stopped controller. An
    /// HTTP facade that must answer v1's 500 for an internal error, or show the disk numbers, calls
    /// [`Handle::submit_detailed`] and maps the cause itself.
    pub fn submit(&self, sub: Submission) -> BoxFut<'static, Result<Reply, Rejection>> {
        let fut = self.submit_detailed(sub);
        Box::pin(async move { fut.await.map_err(SubmitError::into_rejection) })
    }

    /// Submits a command to the single writer and answers after its commit and post-commit work.
    pub fn submit_detailed(&self, sub: Submission) -> BoxFut<'static, Result<Reply, SubmitError>> {
        let core = self.core.clone();
        if core.stopped.load(Ordering::SeqCst) {
            return Box::pin(async { Err(SubmitError::Unavailable) });
        }
        if *core.clock_failed.borrow() {
            return Box::pin(async { Err(SubmitError::ClockFailed) });
        }
        if core.journal.disk_full() && !core.disk.read_only() {
            crate::disk_guard::on_disk_full(&core);
        }
        if let Err(e) = core.disk.admit(&sub.command) {
            return Box::pin(async move { Err(e) });
        }
        let below_floor = !crate::disk_guard::starts_new_work(&sub.command);
        let rx = match core.ingress.submit(sub, below_floor) {
            Ok(rx) => rx,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        Box::pin(async move {
            match rx.await {
                Ok(Ok(out)) => match out.reply {
                    Some(Ok(reply)) => Ok(reply),
                    Some(Err(rejection)) => Err(SubmitError::Rejected(rejection)),
                    None => Ok(Reply::Empty),
                },
                Ok(Err(e)) => Err(e),
                Err(_) => Err(SubmitError::Unavailable),
            }
        })
    }

    /// Replaces the payload of event `seq` with a tombstone and journals `system.event_redacted` in the same
    /// transaction; answers the sequence of that event.
    pub fn redact_event(&self, seq: i64, reason: &str, by: &str) -> BoxFut<'static, Result<i64, SubmitError>> {
        let core = self.core.clone();
        if core.disk.read_only() {
            let e = SubmitError::ReadOnly {
                free: core.disk.free(),
                floor: core.disk.floor(),
            };
            return Box::pin(async move { Err(e) });
        }
        let (reason, by) = (reason.to_string(), by.to_string());
        let now = core.engine.clock.now();
        let rx = core.ingress.shell(
            Box::new(move |_, tx, _| {
                let e = tx.redact_event(seq, &reason, &by, now)?;
                // The tombstoned form, for the bus's ring (the original payload must not be served again).
                let replaced = tx
                    .events_after(seq - 1, 1)?
                    .into_iter()
                    .filter(|r| r.seq == seq)
                    .collect();
                Ok(JobOutput {
                    value: Value::from(e.seq),
                    first_seq: Some(e.seq),
                    replaced,
                    ..JobOutput::default()
                })
            }),
            true,
        );
        Box::pin(async move {
            match rx.await {
                Ok(Ok(out)) => out.value.as_i64().ok_or(SubmitError::Internal),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(SubmitError::Unavailable),
            }
        })
    }

    /// Events after a sequence number, then live; yields a resync when too far behind.
    pub fn subscribe(&self, after_seq: i64) -> EventStream {
        self.core.bus.subscribe(after_seq)
    }

    /// The derived live state; read-only.
    pub fn live(&self) -> Arc<LiveState> {
        self.core.live.clone()
    }

    /// The controller's clock now: the time its deciders see.
    pub fn now(&self) -> kordlet_types::TsUs {
        self.core.engine.clock.now()
    }

    /// The journal.
    pub fn journal(&self) -> &Journal {
        &self.core.journal
    }

    /// In-memory frames that are never written to the database.
    pub fn ephemeral(&self) -> EphemeralBus {
        self.core.ephemeral.clone()
    }

    /// A service's shared state by name.
    pub fn service_state(&self, name: &'static str) -> Option<Arc<dyn Any + Send + Sync>> {
        lock(&self.core.services).get(name).cloned()
    }

    /// The receiver of the outbound items for a named service (see `reactor.rs`).
    pub fn outbox(&self, service: &str) -> mpsc::UnboundedReceiver<Outbound> {
        self.core.outbox.take(service)
    }

    /// The controller's configuration.
    pub fn config(&self) -> Arc<Config> {
        self.core.cfg.clone()
    }

    /// Whether the disk ran full and the controller serves reads only.
    pub fn read_only(&self) -> bool {
        self.core.disk.read_only()
    }

    /// Whether the clock's tick failed. The controller then refuses commands; the binary exits, as v1 does, so the
    /// service manager restarts it.
    pub fn clock_failed(&self) -> bool {
        *self.core.clock_failed.borrow()
    }

    /// Resolves when the clock's tick fails. The binary selects on it and exits (v1 shuts its server down "rather
    /// than keep accepting work without durable recovery checks"), so the service manager restarts the controller.
    pub fn clock_failed_signal(&self) -> BoxFut<'static, ()> {
        let mut rx = self.core.clock_failed.subscribe();
        Box::pin(async move {
            let _ = rx.wait_for(|failed| *failed).await;
        })
    }

    /// Caller submissions waiting for their commit and post-commit work (bounded by `Limits::ingress_queue`).
    pub fn queued(&self) -> usize {
        self.core.ingress.queued()
    }

    /// One check of the disk guard (it also runs every `Limits::disk_check_interval`).
    pub fn check_disk(&self) -> BoxFut<'static, crate::disk_guard::DiskState> {
        let core = self.core.clone();
        Box::pin(async move { crate::disk_guard::check(&core).await })
    }

    /// One check of the custody isolation fact (it also runs every `Limits::custody_check_interval`; the release
    /// service checks it at start): the host's custody store and eval directory checked again, the fact journaled when
    /// it changed ([`Handle::record_custody`]). Only a controller that holds the write authority checks, as at start.
    pub fn check_custody(&self) -> BoxFut<'static, ()> {
        let handle = self.clone();
        Box::pin(async move {
            let journal = handle.journal().clone();
            let check = tokio::task::spawn_blocking(move || {
                (journal.readers().epoch().unwrap_or(0) != 0).then(|| crate::release::local_custody(journal.dir()))
            })
            .await;
            if let Ok(Some(check)) = check {
                handle.record_custody(check).await;
            }
        })
    }

    /// Journals the custody fact `check` when it changed, and, when it is not isolated, sends every scope in `shadow`
    /// or `auto` back to `observe` (`kit::Cmd::DemoteModes`) with the reason: those modes need isolation, and they do
    /// not come back by themselves when it returns; the owner sets them again.
    pub fn record_custody(&self, check: kordlet_secrets::custody::CustodyCheck) -> BoxFut<'static, ()> {
        let handle = self.clone();
        Box::pin(async move {
            let journal = handle.journal().clone();
            let now = journal.clock().now();
            let recorded =
                tokio::task::spawn_blocking(move || crate::release::record_custody(&journal, check, now)).await;
            let isolation = match recorded {
                Ok(Ok(isolation)) => isolation,
                Ok(Err(e)) => {
                    tracing::warn!(target: "kordlet::custody", error = %e, "the custody isolation fact could not be recorded");
                    return;
                }
                Err(_) => return,
            };
            if isolation == kordlet_secrets::custody::CustodyIsolation::Isolated {
                return;
            }
            let scopes: Vec<String> = handle
                .live()
                .docs_of(&kordlet_types::EntityKind::new(kordlet_domain::command::kit::MODE_KIND))
                .into_iter()
                .filter(|d| matches!(d.doc.get("mode").and_then(Value::as_str), Some("shadow" | "auto")))
                .map(|d| d.id)
                .collect();
            if scopes.is_empty() {
                return;
            }
            let why = check
                .reason
                .and_then(|r| serde_json::to_value(r).ok())
                .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
                .unwrap_or_else(|| "not isolated".to_string());
            let cmd = kordlet_domain::command::kit::Cmd::DemoteModes {
                scopes,
                custody: "shared_user".into(),
                reason: format!(
                    "custody isolation was lost ({why}); shadow and auto need it, and come back only when the owner \
                     sets them again on an isolated host"
                ),
                by: "controller".into(),
            };
            if let Err(e) = handle
                .submit(Submission::new(Command::Kit(cmd), Actor::new("controller")))
                .await
            {
                tracing::warn!(target: "kordlet::custody", error = ?e, "the learning modes could not be demoted");
            }
        })
    }

    /// Runs `f` when the controller shuts down (a service stopping a blocking listener).
    pub fn on_shutdown(&self, f: Box<dyn FnOnce() + Send>) {
        lock(&self.core.hooks).push(f);
    }

    /// Stops the controller: the commands already queued commit and are answered, then every task and thread
    /// stops. Later submissions answer `Unavailable`. The journal stays open; it closes when its last handle drops.
    pub fn shutdown(&self) -> BoxFut<'static, ()> {
        let core = self.core.clone();
        Box::pin(async move {
            if core.stopped.swap(true, Ordering::SeqCst) {
                return;
            }
            core.ingress.stop();
            let threads: Vec<_> = lock(&core.threads).drain(..).collect();
            for t in threads {
                let _ = tokio::task::spawn_blocking(move || t.join()).await;
            }
            let post = lock(&core.post_commit).take();
            if let Some(post) = post {
                let _ = post.await;
            }
            let hooks: Vec<_> = lock(&core.hooks).drain(..).collect();
            for hook in hooks {
                hook();
            }
            let tasks: Vec<_> = lock(&core.tasks).drain(..).collect();
            for t in &tasks {
                t.abort();
            }
            for t in tasks {
                let _ = t.await;
            }
        })
    }
}

/// Starts the controller. Panics when the journal cannot be read (crash-only: the service manager restarts it).
pub fn start(
    cfg: Config,
    journal: Journal,
    kit: Kit,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    ext: Extensions,
) -> Handle {
    match try_start_with(cfg, journal, kit, clock, grant, ext, StartOptions::default()) {
        Ok(handle) => handle,
        Err(e) => panic!("the controller cannot start: {e}"),
    }
}

/// Starts the controller with planted parts, answering an error instead of panicking.
pub fn try_start_with(
    cfg: Config,
    journal: Journal,
    kit: Kit,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    ext: Extensions,
    opts: StartOptions,
) -> Result<Handle, StartError> {
    let cfg = Arc::new(cfg);
    let readers = journal.readers();
    let last_alive = readers.last_alive()?;
    // One read of the documents serves the catalog and the live state.
    let docs = crate::live_state::load_documents(&readers)?;
    let catalog = Arc::new(Catalog::from_documents(&docs));
    let live = LiveState::empty(crate::live_state::declared_indexes(), Some(readers.clone()));
    live.reload_with(&readers, docs)?;
    let live = Arc::new(live);
    let head = readers.head()?.map_or(0, |c| c.seq);
    let tail = verify_tail(&readers, cfg.limits.tail_check);
    let kit = Arc::new(kit);
    let prompts: Arc<dyn Prompts + Send + Sync> = match opts.prompts {
        Some(p) => p,
        None => Arc::new(kordlet_kit::store::LayeredPrompts::new(kit.clone(), journal.cas())),
    };
    let service_prompts = prompts.clone();
    let engine = Arc::new(Engine {
        cfg: cfg.clone(),
        prompts,
        clock: clock.clone(),
        entropy: Mutex::new(opts.entropy),
        catalog,
        decider: opts.decider,
        timer_route: opts.timer_route,
    });
    let (pending_tx, pending_rx) = mpsc::unbounded_channel();
    let (ingress, ingress_thread) =
        Ingress::spawn(engine.clone(), journal.writer(), pending_tx, cfg.limits.ingress_queue)?;
    let core = Arc::new(Core {
        cfg: cfg.clone(),
        journal: journal.clone(),
        engine,
        ingress,
        live,
        bus: Bus::new(readers.clone(), head, cfg.limits.bus),
        ephemeral: EphemeralBus::new(cfg.limits.ephemeral),
        outbox: Outbox::new(),
        disk: DiskGuard::new(
            journal.dir().to_path_buf(),
            cfg.limits.disk_floor_bytes,
            cfg.limits.free_bytes,
        ),
        clock_failed: watch::channel(false).0,
        skipped_timers: Mutex::new(HashSet::new()),
        reactor: opts.reactor,
        violations: ViolationLimiter::default(),
        stopped: AtomicBool::new(false),
        reloading: Arc::new(AtomicBool::new(false)),
        services: Mutex::new(HashMap::new()),
        tasks: Mutex::new(Vec::new()),
        post_commit: Mutex::new(None),
        threads: Mutex::new(vec![ingress_thread]),
        hooks: Mutex::new(Vec::new()),
    });
    for p in crate::projections().into_iter().chain(ext.projections) {
        journal.writer().register_projection(p)?;
    }
    *lock(&core.post_commit) = Some(tokio::spawn(crate::writer_loop::post_commit_loop(
        core.clone(),
        pending_rx,
    )));
    if let Err(reason) = tail {
        tracing::error!(%reason, "the tail of the event chain does not verify");
        let mut detail = Map::new();
        detail.insert("reason".into(), Value::String(reason));
        core.live.set_degraded("chain", Some(detail));
        crate::reactor::record_violation(&core, "chain_tail", Some(head));
    }
    for p in crate::async_projections().into_iter().chain(ext.async_projections) {
        core.spawn(tokio::spawn(drive_async(core.clone(), p)));
    }
    if journal.disk_full() {
        crate::disk_guard::on_disk_full(&core);
    }
    core.ingress.submit_detached(
        Submission::new(Command::System(SystemCmd::Started { last_alive }), Actor::system()),
        true,
    );
    if cfg.limits.clock_driver {
        let period = Duration::from_secs(cfg.domain.tick_seconds.max(1) as u64);
        core.spawn(tokio::spawn(crate::clock_driver::run(core.clone(), period)));
    }
    if !cfg.limits.disk_check_interval.is_zero() {
        let every = cfg.limits.disk_check_interval;
        let c = core.clone();
        core.spawn(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                crate::disk_guard::check(&c).await;
            }
        }));
    }
    let handle = Handle { core: core.clone() };
    if !cfg.limits.custody_check_interval.is_zero() {
        let every = cfg.limits.custody_check_interval;
        let h = handle.clone();
        core.spawn(tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                h.check_custody().await;
            }
        }));
    }
    let deps = ServiceDeps {
        handle: handle.clone(),
        config: cfg,
        clock,
        grant,
        kit,
        prompts: service_prompts,
    };
    for service in start_services(&deps, &ext.services) {
        if let Some(state) = service.state {
            lock(&core.services).insert(service.name, state);
        }
        core.spawn(tokio::spawn(supervise(core.clone(), service.name, service.task)));
    }
    Ok(handle)
}

/// Verifies the newest `n` events of the chain: each row's hash and payload hash, the links between them, and that
/// the last one is the recorded head.
pub fn verify_tail(readers: &ReadPool, n: usize) -> Result<(), String> {
    let head = readers.head().map_err(|e| e.to_string())?;
    let Some(head) = head else {
        return Ok(());
    };
    let n = n.max(1) as i64;
    let from = (head.seq - n).max(0);
    let mut prev = if from > 0 {
        readers.event(from).map_err(|e| e.to_string())?.map(|e| e.hash)
    } else {
        None
    };
    let events = readers.events_after(from, n as usize).map_err(|e| e.to_string())?;
    for e in &events {
        if !e.hash_ok() {
            return Err(format!("the hash of event {} does not match its envelope", e.seq));
        }
        if !kordlet_types::event::is_tombstone(&e.payload) && !e.payload_ok() {
            return Err(format!("the payload of event {} does not match its hash", e.seq));
        }
        if let Some(p) = prev
            && e.prev_hash != p
        {
            return Err(format!("event {} does not link to the event before it", e.seq));
        }
        prev = Some(e.hash);
    }
    if prev != Some(head.hash) {
        return Err("the newest event is not the recorded head".to_string());
    }
    Ok(())
}

/// Drives one projection with its own database from its watermark: catches up from the journal, then follows the
/// bus head.
async fn drive_async(core: Arc<Core>, p: Box<dyn AsyncProjection>) {
    const BATCH: usize = 512;
    let mut head = core.bus.head();
    let readers = core.journal.readers();
    let mut slot = Some(p);
    loop {
        let Some(mut p) = slot.take() else { return };
        let rd = readers.clone();
        let stepped = tokio::task::spawn_blocking(move || {
            let r = (|| {
                let wm = p.watermark()?;
                let events = rd.events_after(wm, BATCH)?;
                if !events.is_empty() {
                    p.apply_batch(&events, &rd)?;
                }
                Ok::<_, JournalError>(events.len())
            })();
            (p, r)
        })
        .await;
        let Ok((p, outcome)) = stepped else {
            core.part_failed(PROJECTION_FAILED, "a projection with its own database panicked");
            return;
        };
        let name = p.name();
        slot = Some(p);
        match outcome {
            Ok(n) if n >= BATCH => continue,
            Ok(_) => {
                if head.changed().await.is_err() {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!(projection = name, error = %e, "a projection with its own database failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// The degraded mode a projection with its own database that stopped leaves.
pub const PROJECTION_FAILED: &str = "projection_stopped";
/// The degraded mode a service task that ended before shutdown leaves.
pub const SERVICE_FAILED: &str = "service_stopped";

/// Aborts the task it guards when dropped, so aborting the supervisor at shutdown stops the service too.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Watches a service task: one that ends before shutdown (returned or panicked) leaves the degraded mode
/// [`SERVICE_FAILED`] and an invariant violation, instead of a silent stall.
async fn supervise(core: Arc<Core>, name: &'static str, task: JoinHandle<()>) {
    let _guard = AbortOnDrop(task.abort_handle());
    let ended = task.await;
    let what = match ended {
        Err(e) if e.is_panic() => format!("service {name} panicked"),
        Err(_) => return,
        Ok(()) => format!("service {name} returned"),
    };
    core.part_failed(SERVICE_FAILED, &what);
}

/// Runs the factory of every service module of this crate and then the ones the binary handed in.
pub fn start_services(deps: &ServiceDeps, ext: &[ServiceFactory]) -> Vec<ServiceHandle> {
    crate::services()
        .into_iter()
        .chain(ext.iter().copied())
        .filter_map(|factory| factory(deps))
        .collect()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
