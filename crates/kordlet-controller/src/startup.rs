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
use std::collections::HashMap;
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
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::bus::{Bus, BusLimits, EphemeralBus, EventStream};
use crate::disk_guard::{DiskGuard, FreeBytes};
use crate::ingress::Ingress;
use crate::live_state::LiveState;
use crate::reactor::Outbox;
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
    /// How long the writer keeps the receipt of a submission's idempotency key; `None` keeps it forever.
    pub idem_ttl_us: Option<i64>,
    /// Events at the head of the chain that start-up verifies.
    pub tail_check: usize,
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
            idem_ttl_us: Some(7 * 24 * 3600 * 1_000_000),
            tail_check: 1024,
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
    /// The kit by default.
    pub prompts: Option<Arc<dyn Prompts + Send + Sync>>,
}

impl Default for StartOptions {
    fn default() -> Self {
        StartOptions {
            decider: kordlet_domain::decide,
            timer_route: crate::timers::route,
            entropy: Box::new(kordlet_secrets::sign::OsEntropy),
            prompts: None,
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
    pub(crate) clock_failed: AtomicBool,
    stopped: AtomicBool,
    reloading: Arc<AtomicBool>,
    services: Mutex<HashMap<&'static str, Arc<dyn Any + Send + Sync>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    post_commit: Mutex<Option<JoinHandle<()>>>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    hooks: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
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
        let rx = self.ingress.shell(
            Box::new(move |_, _tx, _| {
                let reloaded = live.reload(&readers);
                reloading.store(false, Ordering::SeqCst);
                reloaded.map_err(|e| TxError::Corrupt(e.to_string()))?;
                Ok(JobOutput::default())
            }),
            true,
        );
        drop(rx);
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

    /// Submits a command to the single writer. Failures of the shell itself (an internal error, a full disk)
    /// answer `Rejection::RateLimited`; `submit_detailed` keeps their cause.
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
        if core.journal.disk_full() && !core.disk.read_only() {
            crate::disk_guard::on_disk_full(&core);
        }
        if let Err(e) = core.disk.admit(&sub.command) {
            return Box::pin(async move { Err(e) });
        }
        let below_floor = !crate::disk_guard::starts_new_work(&sub.command);
        let rx = core.ingress.submit(sub, below_floor);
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
                Ok(JobOutput {
                    value: Value::from(e.seq),
                    first_seq: Some(e.seq),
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

    /// Whether the clock's tick failed. The binary exits then, as v1 does, so the service manager restarts it.
    pub fn clock_failed(&self) -> bool {
        self.core.clock_failed.load(Ordering::SeqCst)
    }

    /// One check of the disk guard (it also runs every `Limits::disk_check_interval`).
    pub fn check_disk(&self) -> BoxFut<'static, crate::disk_guard::DiskState> {
        let core = self.core.clone();
        Box::pin(async move { crate::disk_guard::check(&core).await })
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
    let catalog = Arc::new(Catalog::load(&readers)?);
    let live = Arc::new(LiveState::rebuild(&readers, crate::live_state::declared_indexes())?);
    let head = readers.head()?.map_or(0, |c| c.seq);
    let tail = verify_tail(&readers, cfg.limits.tail_check);
    let kit = Arc::new(kit);
    let prompts: Arc<dyn Prompts + Send + Sync> = match opts.prompts {
        Some(p) => p,
        None => kit.clone(),
    };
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
    let (ingress, ingress_thread) = Ingress::spawn(engine.clone(), journal.writer(), pending_tx)?;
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
        clock_failed: AtomicBool::new(false),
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
    let deps = ServiceDeps {
        handle: handle.clone(),
        config: cfg,
        clock,
        grant,
        kit,
    };
    for service in start_services(&deps, &ext.services) {
        if let Some(state) = service.state {
            lock(&core.services).insert(service.name, state);
        }
        core.spawn(service.task);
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
            tracing::error!("a projection with its own database panicked; it stops until the next start");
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
