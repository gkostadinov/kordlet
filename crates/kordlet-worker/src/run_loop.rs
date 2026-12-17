//! The run loop and the job types it hands to the stage modules.
//!
//! Ported from v1's `Worker.run` and `Worker._run_job`
//! (`swarmhub/worker.py:2165-2287`):
//!
//! - startup takes the private state lock (waiting at most 5 s), opens the receipts and registers;
//! - each idle loop re-posts waiting receipts, heartbeats, then claims a job when the disk check passes (a job handed
//!   over by the interactive lane goes first), runs it, and waits the poll interval (3 s, clamped to 1..60 s);
//! - a 403 or 404 stops the worker (revoked or unknown credentials); a 400 or 409 waits ten poll intervals (at most
//!   60 s); anything else waits one;
//! - while a job runs, one thread heartbeats every 5 s ([`crate::lease`]) and another posts progress events and
//!   flushes the transcript every 0.4 s; the result is written as a receipt before `complete` is posted
//!   ([`crate::receipts`]).
//!
//! The `release` a heartbeat advertises is logged and never acted on (see [`crate::v1_client`]).
//!
//! With link v2 (`LinkV2`, [`LinkDeps`]) the worker registers with its real capacity (one slot per runner) and takes
//! work from offers: a down-link thread reads the controller's frames (event stream, else long poll), the idle loop
//! accepts an offer while a slot is free and still within the offer's second, claims it and runs the job on its own
//! thread, and one lease keeper beats every 5 s for every lease the worker holds. Events, transcript batches and the
//! completion are journaled frames: spooled on disk, sent until acknowledged ([`crate::spool`]). When the
//! controller answers 404 on a link route or sends `use_v1` (a controller without link v2, or one that handed back
//! to v1), the worker registers again with capacity 1, renews every job it still holds with its own v1 heartbeat,
//! sends what is spooled over the v1 routes, and claims nothing until it holds no job; from then on it is a v1
//! worker. A job keeps its partition grace and suspension limit only while it is held over link v2: the first v1
//! heartbeat of each held job drops them, and a job claimed over v1 never has them, because a v1 controller expires a
//! lease at its deadline. Every link deadline (the beat period, an offer's second) is measured on
//! `Clock::continuous_us`.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_proc::{LockBusy, StateLock};
use kordlet_types::Clock;
use serde_json::{Map, Value, json};

use crate::config::{ConfigError, WorkerConfig, identifier_ok};
use crate::interactive::{self, Handoff, Lane};
use crate::lease::{CancelCause, CancelSignal, HEARTBEAT_INTERVAL, Lease, absorb_heartbeat};
use crate::link::{Acked, BEAT_EVERY, DownFrame, LONG_POLL, LinkClient, LinkError, offer_standing};
use crate::receipts::Receipts;
use crate::steer_inbox::{STEERABLE_STAGES, Steer, SteerInbox, steer_entry};
use crate::transcript_buf::{BATCH_BYTES, BATCH_ENTRIES, TranscriptBuffer, transcript_batches, ts_secs};
use crate::v1_client::{ControllerError, V1Client, reported_release};

/// How often the reporter flushes the transcript (v1 `TRANSCRIPT_FLUSH_S`).
pub const TRANSCRIPT_FLUSH: Duration = Duration::from_millis(400);
/// Progress events waiting to be posted; more are dropped so slow monitoring never delays a lease.
pub const PROGRESS_QUEUE: usize = 100;
/// The longest wait for the state lock at startup.
pub const STARTUP_LOCK_WAIT: Duration = Duration::from_secs(5);

/// A job leased from the controller.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub stage: String,
    /// The job object as the controller sent it.
    pub spec: serde_json::Value,
}

impl Job {
    /// Accepts a claimed job: an identifier id, a lease token and a stage.
    pub fn from_claim(spec: Value) -> Result<Job, ControllerError> {
        let id = spec.get("id").and_then(Value::as_str).filter(|id| identifier_ok(id));
        let token = spec.get("lease_token").and_then(Value::as_str);
        let (Some(id), Some(_)) = (id, token) else {
            return Err(ControllerError::invalid());
        };
        Ok(Job {
            id: id.to_string(),
            stage: spec
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            spec,
        })
    }

    pub fn lease(&self) -> Lease {
        Lease {
            job_id: self.id.clone(),
            lease_token: self
                .spec
                .get("lease_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// The lease deadline in wall-clock seconds (0 when missing, which cancels at once).
    pub fn lease_until(&self) -> f64 {
        self.spec.get("lease_until").and_then(Value::as_f64).unwrap_or(0.0)
    }

    pub fn evidence_only(&self) -> bool {
        self.spec
            .get("evidence_only")
            .is_some_and(|v| v != &Value::Bool(false) && !v.is_null())
    }
}

/// Publishes what a running job produces: transcript entries go to the coalescing buffer, token deltas to the job's
/// [`DeltaFeed`] (dropped when it has none), everything else to the bounded progress queue.
#[derive(Clone)]
pub struct Emitter {
    pub(crate) transcript: Arc<TranscriptBuffer>,
    pub(crate) posting: Arc<AtomicBool>,
    events: SyncSender<(String, Value)>,
    deltas: Option<Arc<DeltaFeed>>,
}

impl Emitter {
    pub fn emit(&self, kind: &str, data: Value) {
        if kind == "delta" {
            if let Some(feed) = &self.deltas {
                let field = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or_default();
                feed.push(field("item_id"), field("text"));
            }
            return;
        }
        if kind == "transcript" {
            if self.posting.load(Ordering::SeqCst) {
                self.transcript.add(data);
            }
            return;
        }
        match self.events.try_send((kind.to_string(), data)) {
            Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// `TokenDeltas`: the token deltas of one running job, coalesced ([`crate::link::DeltaCoalescer`]) and posted to the
/// controller over link v2 by [`deliver_deltas`], each body naming the attempt and its lease token, which the
/// controller checks as every lease route does. A job gets one only when its claim asked for deltas
/// (`kordlet_domain::claim::TOKEN_DELTAS_KEY`), it runs over link v2, and its stage runs an agent session that streams
/// ([`DELTA_STAGES`]); the texts are the drivers' redacted pieces, redacted again by the session
/// ([`crate::execute::agent`]) before they get here.
pub struct DeltaFeed {
    step_id: String,
    attempt: u64,
    lease_token: String,
    pending: Mutex<crate::link::DeltaCoalescer>,
    /// Signalled when a delta arrives or the job's session ends: the delivery thread parks on it while idle.
    ready: std::sync::Condvar,
    closed: AtomicBool,
}

/// The stages whose sessions stream token deltas; any other job (a command stage, a candidate replay, an evidence-only
/// answer) gets no feed and no delivery thread.
pub const DELTA_STAGES: [&str; 4] = ["plan", "brainstorm", "implement", "review"];

/// How often [`deliver_deltas`] looks for deltas due while some are pending: well inside the coalescing window, so a
/// delta waits at most [`crate::link::COALESCE`] and this.
pub const DELTA_TICK: Duration = Duration::from_millis(10);
/// The longest an idle delivery thread stays parked before it looks again.
pub const DELTA_PARK: Duration = Duration::from_millis(500);

impl DeltaFeed {
    pub fn new(step_id: &str, attempt: u64, lease_token: &str) -> DeltaFeed {
        DeltaFeed {
            step_id: step_id.to_string(),
            attempt,
            lease_token: lease_token.to_string(),
            pending: Mutex::new(crate::link::DeltaCoalescer::default()),
            ready: std::sync::Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Adds a delta of `item_id`, at the time it arrived (the continuous clock: the coalescing window is real time).
    pub fn push(&self, item_id: &str, text: &str) {
        if item_id.is_empty() || self.closed.load(Ordering::SeqCst) {
            return;
        }
        let now = kordlet_proc::continuous_us();
        self.lock().push(&self.step_id, item_id, text, now);
        self.ready.notify_all();
    }

    /// The body to post now, naming the attempt and its lease: what is due, or with `all` everything pending.
    pub fn take(&self, all: bool) -> Option<Value> {
        let now = if all { u64::MAX } else { kordlet_proc::continuous_us() };
        let mut body = self.lock().take_due(now)?;
        body["attempt"] = json!(self.attempt);
        body["lease_token"] = json!(self.lease_token);
        Some(body)
    }

    /// Parks the caller while nothing is pending, until a delta arrives, [`DeltaFeed::wake`] or `most` passed.
    pub fn wait(&self, most: Duration) {
        let guard = self.lock();
        if guard.is_empty() {
            let _ = self.ready.wait_timeout(guard, most);
        }
    }

    /// Wakes a parked delivery thread (the job's session is over).
    pub fn wake(&self) {
        self.ready.notify_all();
    }

    /// Stops taking deltas: the controller refused them.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.lock().take_due(u64::MAX);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, crate::link::DeltaCoalescer> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Posts a job's coalesced deltas until `closing` (the job's session is over), then what is left. Parked while nothing
/// is pending. A transport failure drops that post (deltas are ephemeral); a refusal (the controller has no deltas
/// route, the flag is off, the lease is gone) stops the job's deltas for good.
pub fn deliver_deltas(feed: &DeltaFeed, client: &LinkClient, closing: &AtomicBool) {
    loop {
        if !closing.load(Ordering::SeqCst) {
            feed.wait(DELTA_PARK);
        }
        let last = closing.load(Ordering::SeqCst);
        if let Some(body) = feed.take(last) {
            match client.post_deltas(&body) {
                Ok(()) | Err(LinkError::Transient(_)) => {}
                Err(_) => {
                    feed.close();
                    return;
                }
            }
        }
        if last {
            return;
        }
        std::thread::sleep(DELTA_TICK);
    }
}

/// What a stage module may use while it runs a job.
pub struct JobCtx {
    pub runtime: tokio::runtime::Handle,
    pub cancel: CancelSignal,
    pub emitter: Emitter,
    /// Present only for stages that take steers.
    pub steering: Option<Arc<SteerInbox>>,
    /// The machine's run mode for this job (RUN-MODE-REVIEW-01): decided once from the job's own claim when the agent
    /// host takes it (`WorkerHost::execute`), and read by every session and Git check of the job from then on. `None`
    /// until then (a context made outside the host).
    pub run_mode: Option<crate::execute::modes::RunMode>,
}

impl JobCtx {
    /// A context whose events go nowhere, with no deadline and no steering: for a stage run outside the supervisor
    /// (a composition's own tests).
    pub fn detached(runtime: tokio::runtime::Handle) -> JobCtx {
        let (events, _) = sync_channel(1);
        JobCtx {
            runtime,
            cancel: CancelSignal::new(
                Arc::new(kordlet_proc::clock::SystemClock),
                9.0e9,
                Arc::new(AtomicBool::new(false)),
            ),
            emitter: Emitter {
                transcript: Arc::new(TranscriptBuffer::default()),
                posting: Arc::new(AtomicBool::new(false)),
                events,
                deltas: None,
            },
            steering: None,
            run_mode: None,
        }
    }

    /// COMPUTER-USE-01: a context for a session the worker starts for itself (a live computer-use check), whose
    /// transcript entries are kept in the returned buffer instead of going to a controller. It never has a deadline of
    /// its own and no steering.
    pub fn recording(runtime: tokio::runtime::Handle) -> (JobCtx, Arc<TranscriptBuffer>) {
        let (events, _) = sync_channel(1);
        let transcript = Arc::new(TranscriptBuffer::default());
        let ctx = JobCtx {
            runtime,
            cancel: CancelSignal::new(
                Arc::new(kordlet_proc::clock::SystemClock),
                9.0e9,
                Arc::new(AtomicBool::new(false)),
            ),
            emitter: Emitter {
                transcript: transcript.clone(),
                posting: Arc::new(AtomicBool::new(true)),
                events,
                deltas: None,
            },
            steering: None,
            run_mode: None,
        };
        (ctx, transcript)
    }

    /// The same context with the job's run mode decided ([`JobCtx::run_mode`]).
    pub fn with_run_mode(&self, mode: crate::execute::modes::RunMode) -> JobCtx {
        JobCtx {
            runtime: self.runtime.clone(),
            cancel: self.cancel.clone(),
            emitter: self.emitter.clone(),
            steering: self.steering.clone(),
            run_mode: Some(mode),
        }
    }

    /// Whether the job must stop now.
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn emit(&self, kind: &str, data: Value) {
        self.emitter.emit(kind, data);
    }

    /// The steers waiting for the next agent turn.
    pub fn steers(&self) -> Vec<Steer> {
        self.steering.as_ref().map(|s| s.drain()).unwrap_or_default()
    }
}

/// The outcome of a job.
#[derive(Debug, Clone, PartialEq)]
pub struct JobResult {
    pub ok: bool,
    pub summary: String,
    /// Further result fields (`data`, `error`, ...), as v1 results carry them.
    pub extra: Map<String, Value>,
}

impl JobResult {
    /// The result of a stage that is not built yet.
    pub fn not_built(stage: &str) -> JobResult {
        JobResult {
            ok: false,
            summary: format!("the {stage} stage is not built yet"),
            extra: Map::new(),
        }
    }

    /// A failed result with an error code.
    pub fn failure(summary: &str, error: &str) -> JobResult {
        let mut extra = Map::new();
        extra.insert("error".into(), json!(error));
        JobResult {
            ok: false,
            summary: summary.to_string(),
            extra,
        }
    }

    /// The result as the controller receives it.
    pub fn to_json(&self) -> Value {
        let mut m = self.extra.clone();
        m.insert("ok".into(), json!(self.ok));
        m.insert("summary".into(), json!(self.summary));
        Value::Object(m)
    }

    fn steering_turns(&self) -> i64 {
        self.extra
            .get("data")
            .and_then(|d| d.get("steering_turns"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }
}

/// Runs jobs one at a time.
pub trait JobRunner {
    fn execute(&mut self, job: Job, ctx: JobCtx) -> JobResult;
}

/// Waits between loop steps. The real waiter sleeps; tests advance a manual clock instead.
pub trait Waiter: Send + Sync {
    /// Waits `d`, returning early once `wake` is true.
    fn wait(&self, d: Duration, wake: &dyn Fn() -> bool);
}

/// Sleeps in slices of at most 50 ms on the continuous clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealWaiter;

impl Waiter for RealWaiter {
    fn wait(&self, d: Duration, wake: &dyn Fn() -> bool) {
        let deadline = kordlet_proc::continuous_us().saturating_add(d.as_micros() as u64);
        while !wake() {
            let now = kordlet_proc::continuous_us();
            if now >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_micros((deadline - now).min(50_000)));
        }
    }
}

/// Why the run loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitReason {
    /// The stop flag was set.
    Stopped,
    /// `--once` processed at most one lease.
    Once,
    /// The controller refused the worker (403, 404), or a request failed during startup or under `--once`.
    Rejected(ControllerError),
    /// Another process owns the state directory, or its lock is unavailable.
    StateLocked(String),
    /// The configuration or the state directory cannot be used.
    Config(ConfigError),
}

/// Extra heartbeat fields (accounts, hub status, enrollment observations).
pub type HeartbeatFields = Arc<dyn Fn() -> Map<String, Value> + Send + Sync>;

/// What the run loop needs besides the configuration.
pub struct Deps {
    pub client: V1Client,
    pub clock: Arc<dyn Clock>,
    pub waiter: Arc<dyn Waiter>,
    pub runtime: tokio::runtime::Handle,
    pub runner: Box<dyn JobRunner + Send>,
    /// Runs context-only answers beside the main lane when the configuration enables the interactive lane.
    pub interactive_runner: Option<Box<dyn JobRunner + Send>>,
    pub stop: Arc<AtomicBool>,
    /// The disk check; a job is claimed only when it passes.
    pub disk_ok: Arc<dyn Fn() -> bool + Send + Sync>,
    pub heartbeat_fields: HeartbeatFields,
    /// Computer-use checks are independent of whether the worker negotiated link v2.
    pub computer_use: Option<Arc<ComputerUseAttester>>,
    /// The registration body ([`advertise`]).
    pub register_body: Value,
    /// Values redacted from transcript text, the worker token among them.
    pub secrets: Vec<String>,
    /// Process at most one lease.
    pub once: bool,
    /// The longest wait for the state lock ([`STARTUP_LOCK_WAIT`]).
    pub lock_wait: Duration,
    /// Link v2, when the worker is configured for it (`LinkV2`): claims wait for an offer, and a controller without
    /// link v2 sends the worker back to the v1 protocol.
    pub link: Option<LinkDeps>,
}

/// The most jobs a worker runs at once; the controller accepts a capacity of 1 to 8.
pub const MAX_CAPACITY: usize = 8;

/// Link v2 for the run loop (`LinkV2`).
pub struct LinkDeps {
    pub client: LinkClient,
    /// A runner for every slot beyond the first: while the worker speaks link v2 it runs up to `runners.len() + 1`
    /// jobs at once (at most [`MAX_CAPACITY`]) and registers with that capacity.
    pub runners: Vec<Box<dyn JobRunner + Send>>,
    /// The health request a `probe` frame is answered with (`kordlet_targets::deploy::NetHealth`: the probed address
    /// only, no redirect). Without one the worker refuses probes.
    pub health: Option<Arc<dyn kordlet_targets::deploy::HealthGet>>,
    /// What the worker attests for candidate replays in its beats, when it is set up to run them.
    pub replay: Option<Arc<ReplayAttester>>,
    /// What the worker attests of its routes in its beats (P5-01).
    pub routes: Option<Arc<RouteAttester>>,
    /// What the worker reports per agent of whether computer use really works here (COMPUTER-USE-01).
    pub computer_use: Option<Arc<ComputerUseAttester>>,
    /// The capacity the controller should hold for this worker, shared with whatever registers the worker again
    /// later (a managed project's sync, a hub readiness change): the link's slots while it speaks link v2, 1 after a
    /// fallback. A later registration that sent its own capacity 1 would otherwise take every slot but one away.
    pub registered_capacity: Arc<AtomicUsize>,
    /// The machine governor and power assertion of `Slots` ([`crate::governor::Machine`]); they act only while the
    /// controller's beat answers say the flag is on. `None`: never.
    pub machine: Option<Arc<crate::governor::Machine>>,
    /// SCREEN-GUARD-01: the machine display's screen guard, the same one the job host asks for the screen. Each beat
    /// says what it sees (`telemetry.screen`), and after each answered beat the worker gives it the owner's lend and
    /// idle threshold (`GET /api/v2/workers/<id>/screen`). `None`: the beats say nothing about the screen.
    pub screen: Option<Arc<crate::governor::ScreenGuard>>,
}

/// How often the worker runs its canary and egress canary again: a little under a day, so the pass the controller
/// requires (`kordlet_domain::sched::eligible::REPLAY_CANARY_FRESH_US`) never lapses between two runs.
pub const ATTEST_EVERY_US: i64 = 23 * 3_600 * 1_000_000;

/// What a worker attests for candidate replays (P7-03), sent in every link beat as `{"replay": {os,
/// egress_enforced, canary_at_us, dedicated_user, uid}}` (`kordlet_domain::command::link`), which the controller's
/// dispatch and its model-turn route read (`kordlet_domain::sched::eligible::replay_allows`). The known-answer canary
/// (`crate::canary`) and the egress canary (`crate::egress::canary`) run at start and again every
/// [`ATTEST_EVERY_US`], off the beat's thread; `canary_at_us` is sent only for a pass. `dedicated_user` is asked
/// again for every beat (the configuration's account checked against this process and its environment now,
/// `crate::config::ReplaySettings::dedicated_user`), and `uid` is this process's, which the controller compares with
/// its own record of the host owner's. All of it is the worker's own word: the controller trusts an enrolled worker.
pub struct ReplayAttester {
    pub os: String,
    dedicated_user: Box<dyn Fn() -> bool + Send + Sync>,
    run_canary: Box<dyn Fn(i64) -> crate::canary::CanaryResult + Send + Sync>,
    run_egress: Box<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<AttestState>,
}

#[derive(Debug, Default)]
struct AttestState {
    canary: Option<crate::canary::CanaryResult>,
    egress_enforced: bool,
    checked_at_us: Option<i64>,
    running: bool,
}

impl ReplayAttester {
    /// An attester for this system (`std::env::consts::OS`) that runs `canary` and `egress` when due and asks
    /// `dedicated_user` for every beat.
    pub fn new(
        dedicated_user: Box<dyn Fn() -> bool + Send + Sync>,
        canary: Box<dyn Fn(i64) -> crate::canary::CanaryResult + Send + Sync>,
        egress: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<ReplayAttester> {
        Arc::new(ReplayAttester {
            os: std::env::consts::OS.to_string(),
            dedicated_user,
            run_canary: canary,
            run_egress: egress,
            state: Mutex::new(AttestState::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, AttestState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Runs both canaries now, at `now_us`.
    pub fn refresh(&self, now_us: i64) {
        let canary = (self.run_canary)(now_us);
        let egress = (self.run_egress)();
        let mut s = self.state();
        s.canary = Some(canary);
        s.egress_enforced = egress;
        s.checked_at_us = Some(now_us);
        s.running = false;
    }

    /// Runs both canaries on a thread of their own when they never ran or ran [`ATTEST_EVERY_US`] ago, unless a run
    /// is under way.
    pub fn refresh_if_due(self: &Arc<Self>, now_us: i64) {
        {
            let mut s = self.state();
            let due = s
                .checked_at_us
                .is_none_or(|at| now_us - at >= ATTEST_EVERY_US || at > now_us);
            if !due || s.running {
                return;
            }
            s.running = true;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("kordlet-replay-attest".into())
            .spawn(move || me.refresh(now_us));
        if spawned.is_err() {
            self.state().running = false;
        }
    }

    /// The last canary result.
    pub fn canary(&self) -> Option<crate::canary::CanaryResult> {
        self.state().canary.clone()
    }

    /// Whether the last egress canary passed.
    pub fn egress_enforced(&self) -> bool {
        self.state().egress_enforced
    }

    /// The beat telemetry's `replay` value.
    pub fn telemetry(&self) -> Value {
        let dedicated = (self.dedicated_user)();
        let s = self.state();
        let canary_at_us = s.canary.as_ref().filter(|c| c.passed).map(|c| c.at_us);
        json!({"os": self.os, "egress_enforced": s.egress_enforced, "canary_at_us": canary_at_us,
            "dedicated_user": dedicated, "uid": kordlet_proc::peer::current_uid()})
    }
}

/// What a worker attests of its routes (P5-01, `ARCHITECTURE.md` 5.3), sent in its link beats as `{"routes":
/// [<kordlet_exec::attest::RouteAttestation>]}`, which the controller journals as `node.route_attested` and enforces
/// in dispatch with `QuotaDispatch` (`kordlet_domain::sched::quota::route_refusal`).
///
/// It runs only while the controller asks for it: a claim reply over link v2 that carries
/// [`ATTEST_ROUTES_KEY`] (sent only with `QuotaDispatch`) turns it on, one without it turns it off. Off, it probes
/// nothing and the beat carries no `routes`, so the controller treats the node as one that never attested (v1's
/// dispatch). A route is one enrolled harness on this node with its account, model and effort (`default` when the
/// enrollment names none). `probe` answers what the node sees of the routes it is given now (the CLI runs each
/// driver's own check, `Executor::attest`, and the sandbox canary afresh for each call), and
/// [`kordlet_exec::attest::attest_projects`] decides, requiring the tools of each project's profile
/// ([`RouteAttester::project_tools_of`]): a missing tool refuses the route only for the projects that need it.
///
/// A route is attested again when [`kordlet_exec::attest::due`] says so: on enabling, when its CLI's version changed
/// (read through `versions` at most every [`VERSION_CHECK_S`]), after a job on it failed with an `auth`, `model` or
/// `env` code ([`RouteAttester::note_failure`], from [`route_failure`]), and every
/// [`kordlet_exec::attest::IDLE_REATTEST_S`]. Only the routes that are due are probed, off the beat's thread; a probe
/// that panics records those routes as failed with that reason, without lengthening their wait, and attestation
/// carries on at the next refresh. The
/// beat's `routes` stay within [`ROUTES_BUDGET`] bytes.
pub struct RouteAttester {
    routes: Vec<kordlet_exec::attest::Route>,
    probe: RouteProbeFn,
    versions: Option<RouteVersionFn>,
    tools_now: Option<RouteToolsFn>,
    credentials: Option<RouteCredentialFn>,
    project_tools: BTreeMap<String, Vec<String>>,
    state: Mutex<RouteState>,
}

/// What a [`RouteAttester`] asks to tell that a route's login changed: a stamp of each route's CLI login file, in
/// order (its modification time and size, never its contents; `None` where there is no such file or the CLI keeps its
/// login elsewhere). A changed stamp ends the route's streak of refusals, so a login fixed after a long streak is
/// attested again after the first wait ([`kordlet_exec::attest::FAILED_REATTEST_S`]), not the longest.
pub type RouteCredentialFn = Box<dyn Fn(&[kordlet_exec::attest::Route]) -> Vec<Option<String>> + Send + Sync>;

/// What a [`RouteAttester`] asks to tell that a missing tool was installed without probing a route: whether each tool
/// of the project profiles is present now (a lookup on the `PATH`, nothing run).
pub type RouteToolsFn = Box<dyn Fn() -> BTreeMap<String, bool> + Send + Sync>;

/// What a [`RouteAttester`] asks: the probes of the given routes, in order, now.
pub type RouteProbeFn =
    Box<dyn Fn(&[kordlet_exec::attest::Route]) -> Vec<kordlet_exec::attest::RouteProbe> + Send + Sync>;

/// What a [`RouteAttester`] asks to tell a changed CLI: the version each route's CLI reports now, in order (`None`
/// where it cannot tell).
pub type RouteVersionFn = Box<dyn Fn(&[kordlet_exec::attest::Route]) -> Vec<Option<String>> + Send + Sync>;

/// How often a [`RouteAttester`] reads its CLIs' versions to tell whether one changed.
pub const VERSION_CHECK_S: i64 = 600;
/// The most tools of the project profile a route attestation requires.
pub const MAX_REQUIRED_TOOLS: usize = 16;

/// The claim key that asks the worker to attest its routes (`kordlet_domain::claim::ATTEST_ROUTES_KEY`, the same
/// literal).
pub const ATTEST_ROUTES_KEY: &str = "attest_routes";
/// The claim key of an attempt's suspension limit in seconds (`Slots`; `kordlet_domain::lease::SUSPEND_LIMIT_FIELD`
/// holds the same literal): time the machine sleeps up to it does not count against the lease.
pub const SUSPEND_LIMIT_KEY: &str = "suspend_limit_s";
/// The claim key of an attempt's partition grace in seconds (`PartitionGrace`; the field `kordlet_domain::claim`
/// writes): the job keeps working that long past the deadline of its last successful beat.
pub const PARTITION_GRACE_KEY: &str = "partition_grace_s";
/// The most bytes the beat's `routes` take, so the beat's telemetry stays within the controller's cap
/// (`kordlet_domain::command::link::MAX_TELEMETRY`, 4096).
pub const ROUTES_BUDGET: usize = 2048;
/// The most characters of one reason the beat carries.
const REASON_CHARS: usize = 160;

#[derive(Debug, Default)]
struct RouteState {
    enabled: bool,
    /// The last attestation of each route that has one, in the order of the routes.
    last: Vec<kordlet_exec::attest::RouteAttestation>,
    /// The failure code of the last job on a provider since its routes were last attested, by provider, with the
    /// number it was noted under: a probe clears only the failures it saw before it ran, so one noted while it ran
    /// has the route attested again.
    failures: BTreeMap<String, (String, u64)>,
    /// How many route failures were noted.
    noted: u64,
    /// When the CLIs' versions were last read.
    versions_at_s: Option<i64>,
    /// How many attestations in a row refused each route that the last one refused.
    refusals: BTreeMap<kordlet_exec::attest::Route, u32>,
    /// The tools as `tools_now` last saw them, and when.
    tools_seen: Option<(i64, BTreeMap<String, bool>)>,
    /// The stamp of each route's login file as `credentials` last read it.
    credentials: BTreeMap<kordlet_exec::attest::Route, Option<String>>,
    running: bool,
}

/// The failure of an agent job that makes its route due for attestation again (`kordlet_exec::attest::due`): the
/// job's harness and the failure as a code of the `auth`, `model` or `env` class, from the v1 result the worker
/// reports (`data.failure.category` and its reason, or the `process_start_failed` error). `None` for a job that
/// succeeded, a job that ran no agent (no `data.harness`) and every other failure (a failed test is the project's,
/// not the route's).
pub fn route_failure(result: &JobResult) -> Option<(String, String)> {
    if result.ok {
        return None;
    }
    let data = result.extra.get("data")?;
    let harness = data.get("harness").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    let failure = data.get("failure").filter(|f| f.is_object());
    let error = result.extra.get("error").and_then(Value::as_str).unwrap_or_default();
    let reason = failure
        .and_then(|f| f.get("reason"))
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
        .unwrap_or(if error.is_empty() { "unknown" } else { error });
    let class = match failure.and_then(|f| f.get("category")).and_then(Value::as_str) {
        Some("authentication") => "auth",
        Some("model") => "model",
        Some("runtime" | "sandbox") => "env",
        _ if error == "process_start_failed" => "env",
        _ => return None,
    };
    Some((harness.to_string(), format!("{class}.{reason}")))
}

/// A route's driver check (`Executor::attest`, the micro-request of `ARCHITECTURE.md` 5.3) for the enrollment
/// `settings` of `provider`, through `drivers`, with no sandbox layer and the stripped environment: the driver resolves
/// its CLI as a session would and asks it for its version, which spends no tokens. `Err` is the failure as its full
/// code (`env.tool_missing`, ...), which the attestation names; an enrollment the drivers cannot build is
/// `env.preflight_failed`.
pub fn driver_attest(
    drivers: &dyn crate::execute::agent::DriverFactory,
    provider: &str,
    settings: &Value,
    grant: &kordlet_net::LiveGrant,
) -> Result<kordlet_exec::attest::Attestation, String> {
    let preflight = || "env.preflight_failed".to_string();
    let config = crate::execute::agent::executor_config(provider, settings).map_err(|_| preflight())?;
    let sandbox = crate::execute::modes::SessionSandbox {
        layer: kordlet_proc::sandbox::profile::SandboxLayer::None,
        profile: None,
        env: kordlet_proc::EnvSpec::InheritStripped,
        label: "none:read_only".into(),
        mode: kordlet_exec::contract::SandboxMode::ReadOnly,
        app_root: None,
    };
    let mut exec = drivers.driver(provider, config, &sandbox).map_err(|_| preflight())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|_| "internal.unclassified".to_string())?;
    runtime
        .block_on(exec.attest(grant, kordlet_exec::attest::AttestProbe))
        .map_err(|code| code.full_code())
}

impl RouteAttester {
    pub fn new(routes: Vec<kordlet_exec::attest::Route>, probe: RouteProbeFn) -> Arc<RouteAttester> {
        RouteAttester::with_checks(routes, probe, None, BTreeMap::new())
    }

    /// An attester that also reads its CLIs' versions through `versions` (a changed one is attested again) and
    /// requires, for each project, the tools in `project_tools` (its profile's, [`RouteAttester::project_tools_of`]):
    /// a missing tool makes every route ineligible for the projects that need it, and for those alone.
    pub fn with_checks(
        routes: Vec<kordlet_exec::attest::Route>,
        probe: RouteProbeFn,
        versions: Option<RouteVersionFn>,
        project_tools: BTreeMap<String, Vec<String>>,
    ) -> Arc<RouteAttester> {
        RouteAttester::with_tool_lookup(routes, probe, versions, project_tools, None)
    }

    /// [`RouteAttester::with_checks`] that also looks the profiles' tools up through `tools_now`: a route refused only
    /// for tools the node lacks is then attested again once one of them is present (looked up every
    /// [`kordlet_exec::attest::FAILED_REATTEST_S`]), not probed on a timer.
    pub fn with_tool_lookup(
        routes: Vec<kordlet_exec::attest::Route>,
        probe: RouteProbeFn,
        versions: Option<RouteVersionFn>,
        project_tools: BTreeMap<String, Vec<String>>,
        tools_now: Option<RouteToolsFn>,
    ) -> Arc<RouteAttester> {
        Arc::new(RouteAttester {
            routes,
            probe,
            versions,
            tools_now,
            credentials: None,
            project_tools,
            state: Mutex::new(RouteState::default()),
        })
    }

    /// The attester that also reads a stamp of each route's CLI login file through `read`, at the cadence of the
    /// versions ([`VERSION_CHECK_S`]): when one changes, the route's streak of refusals ends
    /// ([`RouteCredentialFn`]). Only on an attester nothing else holds yet (the one a constructor just made); otherwise
    /// it is returned as it is.
    pub fn with_credential_stamps(mut self: Arc<Self>, read: RouteCredentialFn) -> Arc<Self> {
        if let Some(me) = Arc::get_mut(&mut self) {
            me.credentials = Some(read);
        }
        self
    }

    /// Reads the login stamps and ends the streak of refusals of every route whose stamp changed since the last
    /// reading (the first reading only records them). A reader that panics or answers for other routes changes
    /// nothing.
    fn note_credentials(&self) {
        let Some(read) = &self.credentials else {
            return;
        };
        let n = self.routes.len();
        let Some(stamps) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&self.routes)))
            .ok()
            .filter(|v| v.len() == n)
        else {
            return;
        };
        let mut s = self.state();
        for (route, stamp) in self.routes.iter().zip(stamps) {
            let changed = s.credentials.get(route).is_some_and(|seen| *seen != stamp);
            if changed && s.refusals.remove(route).is_some() {
                tracing::info!(provider = %route.provider, "the route's CLI login file changed; its refusals in a row start again, so it is attested again after the first wait");
            }
            s.credentials.insert(route.clone(), stamp);
        }
    }

    /// Whether a refusing attestation `a` may be due again at `now_s` (the gate of [`RouteAttester::refresh_if_due`];
    /// [`RouteAttester::check`] asks [`kordlet_exec::attest::due`]): refused only for tools while they can be looked up,
    /// when they were last looked up [`kordlet_exec::attest::FAILED_REATTEST_S`] ago; otherwise after the backoff of
    /// its refusals in a row.
    fn refusal_due(&self, s: &RouteState, a: &kordlet_exec::attest::RouteAttestation, now_s: i64) -> bool {
        if !a.refuses() {
            return false;
        }
        if self.tools_now.is_some() && a.refused_for_tools_only() {
            let looked = s.tools_seen.as_ref().map_or(a.at, |(at, _)| *at);
            return now_s - looked >= kordlet_exec::attest::FAILED_REATTEST_S || looked > now_s;
        }
        let streak = s.refusals.get(&a.route).copied().unwrap_or(1);
        now_s - a.at >= kordlet_exec::attest::refused_reattest_s(streak)
    }

    /// Looks the tools up again when a route was refused only for tools and they were last looked up
    /// [`kordlet_exec::attest::FAILED_REATTEST_S`] ago (or never): what [`kordlet_exec::attest::due`] compares.
    fn look_up_tools(&self, last: &[kordlet_exec::attest::RouteAttestation], now_s: i64) {
        let Some(read) = &self.tools_now else {
            return;
        };
        let wanted = {
            let s = self.state();
            last.iter().any(|a| a.refused_for_tools_only())
                && s.tools_seen
                    .as_ref()
                    .is_none_or(|(at, _)| now_s - at >= kordlet_exec::attest::FAILED_REATTEST_S || *at > now_s)
        };
        if !wanted {
            return;
        }
        // A lookup that panics knows no tool; it is tried again after the same wait.
        let present = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_default();
        self.state().tools_seen = Some((now_s, present));
    }

    /// The routes of a worker's enrollment: one per enrolled harness, at most 16.
    pub fn routes_of(cfg: &WorkerConfig) -> Vec<kordlet_exec::attest::Route> {
        cfg.harnesses
            .iter()
            .take(16)
            .map(|(name, settings)| {
                let field = |k: &str| {
                    settings
                        .get(k)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && !s.contains('|'))
                        .unwrap_or("default")
                        .to_string()
                };
                kordlet_exec::attest::Route {
                    node: cfg.id.clone(),
                    account: field("account"),
                    provider: name.clone(),
                    model: field("model"),
                    effort: field("effort"),
                }
            })
            .collect()
    }

    /// The tools of the project profiles a route needs on this node, the ones the probe looks for: every tool of
    /// [`RouteAttester::project_tools_of`], by bare name, sorted, at most [`MAX_REQUIRED_TOOLS`].
    pub fn tools_of(cfg: &WorkerConfig) -> Vec<String> {
        let all: std::collections::BTreeSet<String> =
            RouteAttester::project_profiles(cfg).into_values().flatten().collect();
        all.into_iter().take(MAX_REQUIRED_TOOLS).collect()
    }

    /// The tools each enrolled project's profile needs on this node, by project: the programs its trusted commands
    /// start (test and evidence commands, through their adapters), by bare name, sorted. A command named by a path (a
    /// script in the checkout) is the project's, and the tools the runtime preflight selects itself (Node.js, its
    /// package managers, Python) are left to it. Only the tools of [`RouteAttester::tools_of`] (the ones probed) are
    /// kept; a project that needs none is left out.
    pub fn project_tools_of(cfg: &WorkerConfig) -> BTreeMap<String, Vec<String>> {
        let probed = RouteAttester::tools_of(cfg);
        RouteAttester::project_profiles(cfg)
            .into_iter()
            .map(|(id, tools)| (id, tools.into_iter().filter(|t| probed.contains(t)).collect::<Vec<_>>()))
            .filter(|(_, tools)| !tools.is_empty())
            .collect()
    }

    fn project_profiles(cfg: &WorkerConfig) -> BTreeMap<String, std::collections::BTreeSet<String>> {
        let mut out = BTreeMap::new();
        for (id, project) in &cfg.projects {
            let Ok(commands) = crate::preflight::enrolled_for("implement", project) else {
                continue;
            };
            let mut tools = std::collections::BTreeSet::new();
            for argv in commands {
                let Some(program) = argv.first() else {
                    continue;
                };
                if program.is_empty() || program.contains(['/', '\\']) || program.starts_with(['.', '@']) {
                    continue;
                }
                let tool = crate::preflight::tool(program);
                if !crate::preflight::KNOWN_TOOLS.contains(&tool.as_str()) && tool != "pytest" {
                    tools.insert(tool);
                }
            }
            out.insert(id.clone(), tools);
        }
        out
    }

    /// The tools each project's profile requires of every route, by project.
    pub fn project_tools(&self) -> &BTreeMap<String, Vec<String>> {
        &self.project_tools
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RouteState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Turns attestation on or off, as the latest claim reply says.
    pub fn set_enabled(&self, on: bool) {
        let mut s = self.state();
        if s.enabled != on {
            s.enabled = on;
            s.versions_at_s = None;
            s.failures.clear();
            s.last.clear();
            s.refusals.clear();
            s.tools_seen = None;
            s.credentials.clear();
        }
    }

    /// Whether attestation is on.
    pub fn enabled(&self) -> bool {
        self.state().enabled
    }

    /// Records that a job on `provider` failed with `code`: when the code is of the `auth`, `model` or `env` class,
    /// the provider's routes are attested again at the next refresh.
    pub fn note_failure(&self, provider: &str, code: &str) {
        let routed = self.routes.iter().any(|r| r.provider == provider);
        let class = ["auth.", "model.", "env."].iter().any(|c| code.starts_with(c));
        let mut s = self.state();
        if s.enabled && routed && class {
            s.noted += 1;
            let n = s.noted;
            s.failures.insert(provider.to_string(), (code.to_string(), n));
        }
    }

    /// How many failures of a route's job were noted ([`RouteAttester::note_failure`]) while attestation was on.
    pub fn failures_noted(&self) -> u64 {
        self.state().noted
    }

    /// Probes and attests every route now, at `now_s`. A probe that panics records every route as failed.
    pub fn refresh(&self, now_s: i64) {
        let all: Vec<usize> = (0..self.routes.len()).collect();
        let seen = self.state().failures.clone();
        let versions = self.read_versions();
        self.attest_routes(&all, versions.as_deref(), &seen, now_s);
    }

    /// Reads the versions of every route's CLI, or `None` without a reader; a reader that panics or answers for
    /// other routes knows none.
    fn read_versions(&self) -> Option<Vec<Option<String>>> {
        let read = self.versions.as_ref()?;
        let n = self.routes.len();
        let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&self.routes)));
        Some(answer.ok().filter(|v| v.len() == n).unwrap_or_else(|| vec![None; n]))
    }

    /// Attests the routes that [`kordlet_exec::attest::due`] says are due at `now_s`, if any, and records that the
    /// versions were read.
    pub fn check(&self, now_s: i64) {
        let versions = self.read_versions();
        self.note_credentials();
        let last = self.state().last.clone();
        self.look_up_tools(&last, now_s);
        let (failures, refusals, tools_seen) = {
            let s = self.state();
            (s.failures.clone(), s.refusals.clone(), s.tools_seen.clone())
        };
        let tools_now = self
            .tools_now
            .as_ref()
            .and(tools_seen.as_ref())
            .map(|(_, present)| present);
        let due: Vec<usize> = self
            .routes
            .iter()
            .enumerate()
            .filter(|(i, route)| {
                let prev = last.iter().find(|a| &a.route == *route);
                let version = versions.as_ref().and_then(|v| v[*i].as_deref());
                let failure = failures.get(&route.provider).map(|(code, _)| code.as_str());
                let refused = kordlet_exec::attest::Refusals {
                    streak: refusals.get(*route).copied().unwrap_or(1),
                    tools_now,
                };
                // A clock that went back past the last attestation attests again, as a refresh always did.
                prev.is_some_and(|p| p.at > now_s)
                    || kordlet_exec::attest::due(prev, version, failure, refused, now_s).is_some()
            })
            .map(|(i, _)| i)
            .collect();
        if due.is_empty() {
            let mut s = self.state();
            s.versions_at_s = Some(now_s);
            s.running = false;
            return;
        }
        self.attest_routes(&due, versions.as_deref(), &failures, now_s);
        if self.credentials.is_some() {
            self.state().versions_at_s = Some(now_s);
        }
    }

    /// Probes the routes at `picked` and stores their attestations in place of their last ones. An attestation whose
    /// probe named no CLI version takes the one `versions` read, so a CLI that has not changed is not due again. The
    /// failures in `seen` (read before the probe) of the probed providers are cleared; one noted since stays.
    fn attest_routes(
        &self,
        picked: &[usize],
        versions: Option<&[Option<String>]>,
        seen: &BTreeMap<String, (String, u64)>,
        now_s: i64,
    ) {
        let routes: Vec<kordlet_exec::attest::Route> = picked.iter().map(|&i| self.routes[i].clone()).collect();
        let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.probe)(&routes)));
        // A probe that panicked (or answered for other routes) says nothing of the routes: it does not lengthen their
        // wait ([`kordlet_exec::attest::refused_reattest_s`]).
        let answered = matches!(&probed, Ok(probes) if probes.len() == routes.len());
        let fresh: Vec<kordlet_exec::attest::RouteAttestation> = match probed {
            Ok(probes) if probes.len() == routes.len() => routes
                .iter()
                .zip(&probes)
                .zip(picked)
                .map(|((r, p), &i)| {
                    let mut a = kordlet_exec::attest::attest_projects(r, p, &self.project_tools, now_s);
                    if a.cli_version.is_none() {
                        a.cli_version = versions.and_then(|v| v[i].clone());
                    }
                    a
                })
                .collect(),
            _ => routes
                .iter()
                .map(|r| kordlet_exec::attest::RouteAttestation {
                    route: r.clone(),
                    eligible: false,
                    reasons: vec!["the route probe failed on this node".into()],
                    layer: kordlet_exec::attest::SandboxLayer::None,
                    egress_enforced: false,
                    net_isolation: None,
                    tools: Default::default(),
                    project_missing_tools: Default::default(),
                    cli_version: None,
                    bypass: false,
                    notes: Vec::new(),
                    at: now_s,
                })
                .collect(),
        };
        let mut s = self.state();
        s.running = false;
        if versions.is_some() {
            s.versions_at_s = Some(now_s);
        }
        if !s.enabled {
            return;
        }
        let mut merged = Vec::with_capacity(self.routes.len());
        for route in &self.routes {
            if let Some(a) = fresh.iter().find(|a| &a.route == route) {
                merged.push(a.clone());
            } else if let Some(a) = s.last.iter().find(|a| &a.route == route) {
                merged.push(a.clone());
            }
        }
        s.last = merged;
        for a in fresh.iter().filter(|_| answered) {
            if a.refuses() {
                *s.refusals.entry(a.route.clone()).or_insert(0) += 1;
            } else {
                s.refusals.remove(&a.route);
            }
        }
        for route in &routes {
            if seen
                .get(&route.provider)
                .is_some_and(|(_, n)| s.failures.get(&route.provider).map(|f| f.1) == Some(*n))
            {
                s.failures.remove(&route.provider);
            }
        }
    }

    /// Attests on a thread of its own when it is on and something may be due: it never attested a route, one's last
    /// attestation is [`kordlet_exec::attest::IDLE_REATTEST_S`] old (or refused the route and its backoff or tool lookup is
    /// due, [`RouteAttester::refusal_due`]), a job on one failed for the route, or the CLIs' versions were
    /// last read [`VERSION_CHECK_S`] ago. The thread attests only the routes that are due.
    pub fn refresh_if_due(self: &Arc<Self>, now_s: i64) {
        {
            let mut s = self.state();
            if !s.enabled || s.running {
                return;
            }
            // A refused route takes no job, so no job failure would have it attested before the idle six hours: it is due
            // again after its backoff, or, refused only for tools, when they are looked up again.
            let idle = s.last.len() < self.routes.len()
                || s.last.iter().any(|a| {
                    now_s - a.at >= kordlet_exec::attest::IDLE_REATTEST_S
                        || a.at > now_s
                        || self.refusal_due(&s, a, now_s)
                });
            let versions = (self.versions.is_some() || self.credentials.is_some())
                && s.versions_at_s
                    .is_none_or(|at| now_s - at >= VERSION_CHECK_S || at > now_s);
            if !(idle || versions || !s.failures.is_empty()) {
                return;
            }
            s.running = true;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("kordlet-route-attest".into())
            .spawn(move || me.check(now_s));
        if spawned.is_err() {
            self.state().running = false;
        }
    }

    /// The beat telemetry's `routes` value, or `None` while attestation is off: the last attestations, each reason cut
    /// to [`REASON_CHARS`], as many as fit in [`ROUTES_BUDGET`] bytes.
    pub fn telemetry(&self) -> Option<Value> {
        let s = self.state();
        if !s.enabled {
            return None;
        }
        let mut out: Vec<Value> = Vec::new();
        let mut size = 2;
        for a in &s.last {
            let mut a = a.clone();
            for r in &mut a.reasons {
                *r = r.chars().take(REASON_CHARS).collect();
            }
            a.reasons.truncate(4);
            let v = serde_json::to_value(&a).unwrap_or(Value::Null);
            let len = v.to_string().len() + 1;
            if size + len > ROUTES_BUDGET {
                break;
            }
            size += len;
            out.push(v);
        }
        Some(Value::Array(out))
    }
}

// ---- COMPUTER-USE-01: does computer use really work on this machine, per agent? --------------------------------------

/// Whether a live computer-use check may try for the screen now.
///
/// A live check's session holds the display's screen lease like a card's session granted computer use (SCREEN-GUARD-01,
/// [`crate::execute::agent::WorkerHost::computer_use_live`]): it never starts while the owner is at the machine or the
/// screen is locked, unless the owner lent it, and the owner's input stops it. This gate decides only when a check
/// tries: [`OwnerRequestOnly`] tries only when the owner asked ("Check again"), so no check runs on a schedule.
pub trait ScreenGate: Send + Sync {
    /// `Ok` when a live check may run now; `Err` is the plain reason it may not. `owner_asked` is whether the owner
    /// asked for this check.
    fn admit(&self, owner_asked: bool) -> Result<(), String>;
}

/// Only the owner's request starts a live check.
pub struct OwnerRequestOnly;

impl ScreenGate for OwnerRequestOnly {
    fn admit(&self, owner_asked: bool) -> Result<(), String> {
        if owner_asked {
            Ok(())
        } else {
            Err(kordlet_exec::probe::LIVE_NOT_RUN.to_string())
        }
    }
}

/// What a [`ComputerUseAttester`] asks: the token-free part for one agent (by v1 harness name) now, `None` for an agent
/// that is not enrolled.
pub type ComputerUseCheckFn = Box<dyn Fn(&str, i64) -> Option<kordlet_exec::probe::TokenFreeRun> + Send + Sync>;
/// What a [`ComputerUseAttester`] asks: one live check of an agent's level (a short session that takes one screenshot,
/// through the launch context and sandbox layer card sessions use). `Err` is the plain reason it failed.
pub type ComputerUseLiveFn =
    Box<dyn Fn(&str, kordlet_types::link::ComputerUseLevel) -> Result<(), String> + Send + Sync>;
/// What a [`ComputerUseAttester`] asks to tell that an agent's CLI or settings changed: the fingerprint
/// ([`kordlet_exec::probe::fingerprint`]) of an agent now.
pub type ComputerUsePrintFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The file in the worker's private state directory that keeps what the live checks found and the owner's last
/// handled request, across restarts.
pub const COMPUTER_USE_FILE: &str = "computer-use.json";

#[derive(Debug, Default)]
struct ComputerUseState {
    runs: BTreeMap<String, kordlet_exec::probe::TokenFreeRun>,
    live: BTreeMap<(String, kordlet_types::link::ComputerUseLevel), kordlet_exec::probe::LiveRecord>,
    /// The revision of the last owner request handled.
    handled: u64,
    /// The highest revision the controller's beat answers asked for.
    requested: u64,
    versions_at: Option<i64>,
    running: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredLive {
    harness: String,
    level: kordlet_types::link::ComputerUseLevel,
    record: kordlet_exec::probe::LiveRecord,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct StoredComputerUse {
    #[serde(default)]
    handled: u64,
    #[serde(default)]
    live: Vec<StoredLive>,
}

/// What the worker reports, per agent it offers, of whether computer use really works on this machine, sent in its
/// registration and every link beat as `computer_use` (`{"<harness>": {"level", "verified_at", "checked_at",
/// "reason"}}`) with the revision of the owner's last handled request as `computer_use_check`.
///
/// A level comes only from a passed check ([`kordlet_exec::probe::decide`]): the token-free part (a GUI session, the
/// macOS permissions, the agent's own report, the browser extension), and the live part (one real screenshot), both for
/// the same CLI and settings. The token-free part runs when the worker starts, when an agent's CLI version or settings
/// changed (versions are read at most every [`VERSION_CHECK_S`]), when the owner asks, and every
/// [`kordlet_types::link::COMPUTER_USE_RECHECK_S`]. The live part runs only when the [`ScreenGate`] admits it (today:
/// only on the owner's request), and its result is kept in the worker's state directory. Everything runs on a thread of
/// its own, off the beat's.
pub struct ComputerUseAttester {
    harnesses: Vec<String>,
    check: ComputerUseCheckFn,
    live: Option<ComputerUseLiveFn>,
    prints: Option<ComputerUsePrintFn>,
    gate: Box<dyn ScreenGate>,
    store: Option<std::path::PathBuf>,
    state: Mutex<ComputerUseState>,
    /// COMPUTER-USE-REQUEST-01: what the job host advertises of settling requests ahead of time, sent beside the report
    /// as `computer_use_settle` ([`ComputerUseAttester::set_settle`]).
    settle: Mutex<Option<Arc<crate::execute::agent::SettleAdvert>>>,
}

impl ComputerUseAttester {
    /// An attester for `harnesses` (the agents that have computer-use data in their spec), keeping its live results
    /// in `store` (a file in the private state directory) when given.
    pub fn new(
        harnesses: Vec<String>,
        check: ComputerUseCheckFn,
        live: Option<ComputerUseLiveFn>,
        prints: Option<ComputerUsePrintFn>,
        gate: Box<dyn ScreenGate>,
        store: Option<std::path::PathBuf>,
    ) -> Arc<ComputerUseAttester> {
        let mut state = ComputerUseState::default();
        if let Some(path) = &store
            && let Ok(bytes) = kordlet_proc::fs::read_regular(path, 1 << 20)
            && let Ok(saved) = serde_json::from_slice::<StoredComputerUse>(&bytes)
        {
            state.handled = saved.handled;
            state.requested = saved.handled;
            for item in saved.live {
                if harnesses.contains(&item.harness) {
                    state.live.insert((item.harness, item.level), item.record);
                }
            }
        }
        Arc::new(ComputerUseAttester {
            harnesses,
            check,
            live,
            prints,
            gate,
            store,
            state: Mutex::new(state),
            settle: Mutex::new(None),
        })
    }

    /// COMPUTER-USE-REQUEST-01: the job host's [`crate::execute::agent::SettleAdvert`], which every beat and legacy
    /// heartbeat that carries the report then carries as `computer_use_settle`, with its runtime downgrades.
    pub fn set_settle(&self, advert: Arc<crate::execute::agent::SettleAdvert>) {
        *self.settle.lock().unwrap_or_else(|p| p.into_inner()) = Some(advert);
    }

    /// COMPUTER-USE-REQUEST-01: the `computer_use_settle` value, when the job host's advertisement was set.
    pub fn settle_telemetry(&self) -> Option<Value> {
        self.settle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|a| a.telemetry())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ComputerUseState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The revision of the owner's last "Check again" request handled (0 when none), reported in every beat.
    pub fn handled_revision(&self) -> u64 {
        self.state().handled
    }

    /// The owner's request of this revision arrived in a beat's answer. A revision not above the handled one is an old
    /// request, already answered.
    pub fn note_request(&self, revision: u64) {
        let mut s = self.state();
        if revision > s.handled && revision > s.requested {
            s.requested = revision;
        }
    }

    /// Whether anything is due at `now_s`: an agent never checked, one checked a day ago (or in the future), the
    /// owner's request, or the versions last read [`VERSION_CHECK_S`] ago.
    fn is_due(&self, s: &ComputerUseState, now_s: i64) -> bool {
        let stale = |at: i64| now_s - at >= kordlet_types::link::COMPUTER_USE_RECHECK_S || at > now_s;
        self.harnesses.iter().any(|h| s.runs.get(h).is_none_or(|r| stale(r.at)))
            || s.requested > s.handled
            || (self.prints.is_some() && s.versions_at.is_none_or(|t| now_s - t >= VERSION_CHECK_S || t > now_s))
    }

    /// Checks on a thread of its own when something is due (see [`ComputerUseAttester::check`]).
    pub fn refresh_if_due(self: &Arc<Self>, now_s: i64) {
        {
            let mut s = self.state();
            if s.running || !self.is_due(&s, now_s) {
                return;
            }
            s.running = true;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("kordlet-computer-use".into())
            .spawn(move || me.check(now_s));
        if spawned.is_err() {
            self.state().running = false;
        }
    }

    /// Runs the checks that are due, now: the token-free part of each agent that was never checked, is a day old, whose
    /// CLI or settings changed or when the owner asked (every agent); and, when the owner asked and the gate admits it,
    /// the live check of each level that passed its token-free part. The owner's request is then handled. A check that
    /// panics counts as a failed one and never stops the others.
    pub fn check(&self, now_s: i64) {
        // `running` is set by the caller; it is released however this ends.
        struct Release<'a>(&'a ComputerUseAttester);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.state().running = false;
            }
        }
        self.state().running = true;
        let _release = Release(self);
        let (asked, request, due, read_versions) = {
            let s = self.state();
            let stale = |at: i64| now_s - at >= kordlet_types::link::COMPUTER_USE_RECHECK_S || at > now_s;
            let asked = s.requested > s.handled;
            let read_versions =
                self.prints.is_some() && s.versions_at.is_none_or(|t| now_s - t >= VERSION_CHECK_S || t > now_s);
            let due: Vec<String> = self
                .harnesses
                .iter()
                .filter(|h| asked || s.runs.get(*h).is_none_or(|r| stale(r.at)))
                .cloned()
                .collect();
            (asked, s.requested, due, read_versions)
        };
        let mut to_check = due;
        if read_versions && let Some(prints) = &self.prints {
            for h in &self.harnesses {
                if to_check.contains(h) {
                    continue;
                }
                let now_print = catch_unwind(AssertUnwindSafe(|| prints(h))).ok().flatten();
                let before = self.state().runs.get(h).map(|r| r.fingerprint.clone());
                if before.is_some() && before != now_print {
                    to_check.push(h.clone());
                }
            }
            self.state().versions_at = Some(now_s);
        }
        for h in &to_check {
            let run = catch_unwind(AssertUnwindSafe(|| (self.check)(h, now_s))).ok().flatten();
            let mut s = self.state();
            match run {
                Some(run) => {
                    s.runs.insert(h.clone(), run);
                }
                None => {
                    s.runs.insert(
                        h.clone(),
                        kordlet_exec::probe::TokenFreeRun {
                            at: now_s,
                            fingerprint: String::new(),
                            levels: vec![(
                                kordlet_types::link::ComputerUseLevel::Browser,
                                Err(format!("The {h} check could not run")),
                            )],
                        },
                    );
                }
            }
            s.versions_at.get_or_insert(now_s);
        }
        if asked {
            for h in &self.harnesses {
                let Some(run) = self.state().runs.get(h).cloned() else {
                    continue;
                };
                for (level, outcome) in &run.levels {
                    if outcome.is_err() {
                        continue;
                    }
                    let record = match (self.gate.admit(true), &self.live) {
                        (Err(reason), _) => kordlet_exec::probe::LiveRecord {
                            at: now_s,
                            fingerprint: run.fingerprint.clone(),
                            failure: Some(reason),
                        },
                        (Ok(()), None) => kordlet_exec::probe::LiveRecord {
                            at: now_s,
                            fingerprint: run.fingerprint.clone(),
                            failure: Some("The session launcher cannot run the live screenshot check".into()),
                        },
                        (Ok(()), Some(live)) => {
                            let found = catch_unwind(AssertUnwindSafe(|| live(h, *level)))
                                .unwrap_or_else(|_| Err("The live check stopped unexpectedly".to_string()));
                            kordlet_exec::probe::LiveRecord {
                                at: now_s,
                                fingerprint: run.fingerprint.clone(),
                                failure: found.err(),
                            }
                        }
                    };
                    self.state().live.insert((h.clone(), *level), record);
                }
            }
            self.state().handled = request;
        }
        self.persist();
    }

    fn persist(&self) {
        let Some(path) = &self.store else {
            return;
        };
        let saved = {
            let s = self.state();
            StoredComputerUse {
                handled: s.handled,
                live: s
                    .live
                    .iter()
                    .map(|((harness, level), record)| StoredLive {
                        harness: harness.clone(),
                        level: *level,
                        record: record.clone(),
                    })
                    .collect(),
            }
        };
        if let Ok(bytes) = serde_json::to_vec(&saved)
            && let Err(e) = kordlet_proc::fs::atomic_write(path, &bytes, true)
        {
            tracing::warn!(error = %e, "the computer-use check results could not be saved");
        }
    }

    /// The report entry of one agent now ([`kordlet_exec::probe::decide`]).
    pub fn entry(&self, harness: &str, now_s: i64) -> kordlet_exec::probe::Entry {
        let s = self.state();
        let live: Vec<_> = s
            .live
            .iter()
            .filter(|((h, _), _)| h == harness)
            .map(|((_, level), record)| (*level, record.clone()))
            .collect();
        kordlet_exec::probe::decide(s.runs.get(harness), &live, now_s)
    }

    /// The `computer_use` value of the registration and the beats: an entry per agent, within
    /// [`kordlet_types::link::COMPUTER_USE_BUDGET`] bytes and [`kordlet_types::link::COMPUTER_USE_MAX_HARNESSES`] agents.
    /// When the reasons are too long for the budget they are cut shorter before an agent is left out.
    pub fn telemetry(&self, now_s: i64) -> Value {
        use kordlet_types::link::{COMPUTER_USE_BUDGET, COMPUTER_USE_MAX_HARNESSES};
        let entries: Vec<(String, kordlet_exec::probe::Entry)> = self
            .harnesses
            .iter()
            .take(COMPUTER_USE_MAX_HARNESSES)
            .map(|h| (h.clone(), self.entry(h, now_s)))
            .collect();
        for reason_chars in [kordlet_types::link::COMPUTER_USE_REASON_CHARS, 80, 40, 0] {
            let mut out = Map::new();
            for (harness, entry) in &entries {
                let mut entry = entry.clone();
                if let Some(reason) = &mut entry.reason {
                    *reason = reason.chars().take(reason_chars).collect();
                }
                let value = serde_json::to_value(&entry).unwrap_or(Value::Null);
                let mut candidate = out.clone();
                candidate.insert(harness.clone(), value);
                if Value::Object(candidate.clone()).to_string().len() > COMPUTER_USE_BUDGET {
                    break;
                }
                out = candidate;
            }
            if out.len() == entries.len() || reason_chars == 0 {
                return Value::Object(out);
            }
        }
        json!({})
    }

    /// Blocks up to `wait` for a running check to finish: the worker waits a short time at start, so its first
    /// registration already carries the token-free result.
    pub fn wait_idle(&self, wait: Duration) {
        let end = std::time::Instant::now() + wait;
        while self.state().running && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A job the worker holds over link v2: from its claim until the controller acknowledged its completion.
struct HeldJob {
    lease: Lease,
    /// The attempt held: a `cancel` frame for another attempt of the same step is not this one's.
    attempt: i64,
    cancel: CancelSignal,
    inbox: Arc<SteerInbox>,
    posting: Arc<AtomicBool>,
}

/// What the threads of a link v2 worker share.
pub(crate) struct Linked {
    client: LinkClient,
    capacity: usize,
    /// What the beats attest for candidate replays.
    replay: Option<Arc<ReplayAttester>>,
    /// What the beats attest of the node's routes.
    routes: Option<Arc<RouteAttester>>,
    /// What the beats report of computer use per agent, and the owner's "Check again" requests they carry.
    computer_use: Option<Arc<ComputerUseAttester>>,
    /// The owner opted this worker in to model calls: the beats attest its OS user and host
    /// (`crate::execute::model_call::attestation`).
    model_calls: bool,
    /// Set, for good, once the controller answered that it has no link v2.
    v1: AtomicBool,
    held: Mutex<BTreeMap<String, HeldJob>>,
    /// Frames from the down link, each with when it arrived (`Clock::continuous_us`).
    down: Mutex<VecDeque<(u64, DownFrame)>>,
    v1_client: V1Client,
    /// The registration body with capacity 1, sent again when the worker goes back to v1.
    v1_register: Value,
    /// The registration with capacity 1 went through; the idle loop tries again until it does.
    registered_v1: AtomicBool,
    /// Held while registering with capacity 1: the fallback and the idle loop may both try at once, and the worker
    /// registers once.
    registering_v1: Mutex<()>,
    /// The capacity a later registration sends ([`LinkDeps::registered_capacity`]): 1 from the fallback on.
    registered_capacity: Arc<AtomicUsize>,
    /// This node's identifier, which an environment's `health_from` names (`node:<id>`).
    node: String,
    /// The worker's local project enrollment: a probe is made only of a health address enrolled here.
    projects: BTreeMap<String, Value>,
    health: Option<Arc<dyn kordlet_targets::deploy::HealthGet>>,
    /// Probe answers waiting to be spooled as `probe_result` frames.
    probes: Arc<Mutex<Vec<Value>>>,
    /// The machine governor and power assertion of `Slots` ([`LinkDeps::machine`]).
    machine: Option<Arc<crate::governor::Machine>>,
    /// The screen guard ([`LinkDeps::screen`]).
    screen: Option<Arc<crate::governor::ScreenGuard>>,
}

/// Whether this node may probe `url` for the controller: some locally enrolled environment (a project's own settings
/// or one of its named environments) has that health address and runs its probe here (`node:<node>`, or `worker`,
/// v1's deploying worker). Never an address enrolled nowhere, and never one whose probe runs from the controller.
pub fn probe_enrolled(projects: &BTreeMap<String, Value>, url: &str, node: &str) -> bool {
    let here = format!("node:{node}");
    projects.values().any(|project| {
        let named = project
            .get("environments")
            .and_then(Value::as_object)
            .map(|e| e.values().collect::<Vec<_>>())
            .unwrap_or_default();
        std::iter::once(project).chain(named).any(|env| {
            let from = env.get("health_from").and_then(Value::as_str).unwrap_or("worker");
            env.get("health_url").and_then(Value::as_str) == Some(url) && (from == here || from == "worker")
        })
    })
}

/// The answer to a `probe` frame (`{probe_id, effect_id, from, expect}`): `Err` with the refusal when the probe names
/// another node, an address this node does not enroll, or no health address; otherwise the expectation to observe.
pub fn probe_request(
    projects: &BTreeMap<String, Value>,
    node: &str,
    data: &Value,
) -> Result<kordlet_types::events::effect::Expect, String> {
    use kordlet_types::events::effect::Expect;
    if data.get("from").and_then(Value::as_str) != Some(format!("node:{node}").as_str()) {
        return Err("the probe names another node".into());
    }
    let expect: Expect = data
        .get("expect")
        .cloned()
        .and_then(|e| serde_json::from_value(e).ok())
        .ok_or("the probe expects nothing readable")?;
    let Expect::Health { url, .. } = &expect else {
        return Err("a node probes health addresses only".into());
    };
    if !probe_enrolled(projects, url, node) {
        return Err("this node does not enroll that health address for its own probe".into());
    }
    Ok(expect)
}

impl Linked {
    fn fell_back(&self) -> bool {
        self.v1.load(Ordering::SeqCst)
    }

    /// Goes back to the v1 protocol with capacity 1. The jobs held keep running, each renewed by its own v1
    /// heartbeat from now on, and no new work is claimed until none is held.
    fn fall_back(&self) {
        if self.v1.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("the controller has no link v2; going back to the v1 protocol with capacity 1");
        self.registered_capacity.store(1, Ordering::SeqCst);
        // `Slots` is a link v2 answer: a v1 controller never says it is on, so the governor and the power assertion
        // stop with the link.
        if let Some(machine) = &self.machine {
            machine.set_on(false);
        }
        self.down.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.register_v1();
    }

    /// Registers again with capacity 1 once, after a fallback.
    fn register_v1(&self) {
        if !self.fell_back() || self.registered_v1.load(Ordering::SeqCst) {
            return;
        }
        let _one = self.registering_v1.lock().unwrap_or_else(|p| p.into_inner());
        if self.registered_v1.load(Ordering::SeqCst) {
            return;
        }
        match self.v1_client.register(&self.v1_register) {
            Ok(_) => self.registered_v1.store(true, Ordering::SeqCst),
            Err(e) => tracing::warn!(status = e.status, "registering again with capacity 1 did not complete"),
        }
    }

    fn held_count(&self) -> usize {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    fn hold(&self, state: &JobState<'_>) {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).insert(
            state.lease.job_id.clone(),
            HeldJob {
                lease: state.lease.clone(),
                attempt: state.attempt,
                cancel: state.cancel.clone(),
                inbox: state.inbox.clone(),
                posting: state.posting_enabled.clone(),
            },
        );
    }

    fn release(&self, job_id: &str) {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).remove(job_id);
    }

    fn snapshot(&self) -> Vec<(Lease, CancelSignal, Arc<SteerInbox>)> {
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|h| (h.lease.clone(), h.cancel.clone(), h.inbox.clone()))
            .collect()
    }

    /// Applies what the controller answered for frames that left the spool: an acknowledged completion ends the
    /// hold; a transcript answer carries `cancelled` and `steer` as v1's transcript route does.
    fn absorb(&self, acked: Vec<Acked>) {
        for a in acked {
            let Some(job_id) = a.body.get("job_id").and_then(Value::as_str) else {
                continue;
            };
            match a.kind.as_str() {
                "complete" => self.release(job_id),
                "transcript" => {
                    let held = self.held.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(h) = held.get(job_id) else { continue };
                    if a.refused.is_some_and(|s| matches!(s, 403 | 404 | 409)) {
                        h.posting.store(false, Ordering::SeqCst);
                    }
                    if let Some(answer) = &a.answer {
                        absorb_restart(&h.cancel, answer);
                        if answer.get("cancelled").is_some_and(|v| v == &Value::Bool(true)) {
                            h.cancel.cancel(CancelCause::Controller);
                        }
                        h.inbox.offer(answer.get("steer"));
                    }
                }
                _ => {}
            }
        }
    }

    /// A `probe` frame: the controller asks this node to read an effect's health address back. A probe this node may
    /// not make is answered with its refusal at once; one it may make runs on a thread of its own (a request is
    /// bounded by the health timeout), and its observation is spooled as a `probe_result` frame.
    fn probe(&self, frame: &DownFrame) {
        let text = |k: &str| {
            frame
                .data
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (probe_id, effect_id) = (text("probe_id"), text("effect_id"));
        let field = frame
            .data
            .get("revision_field")
            .and_then(Value::as_str)
            .map(str::to_string);
        let url = frame.data.pointer("/expect/url").cloned().unwrap_or(Value::Null);
        // The answer names what was asked (the address and the revision field), so the controller can match it.
        let answer = |mut body: Value| {
            body["probe_id"] = json!(probe_id);
            body["effect_id"] = json!(effect_id);
            body["url"] = url.clone();
            body["revision_field"] = json!(field);
            body
        };
        let request = probe_request(&self.projects, &self.node, &frame.data).and_then(|expect| {
            self.health
                .clone()
                .map(|h| (expect, h))
                .ok_or("this worker has no health probe".into())
        });
        match request {
            Err(why) => self
                .probes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(answer(json!({"refused": why}))),
            Ok((expect, health)) => {
                let probes = self.probes.clone();
                let body = answer(json!({}));
                std::thread::spawn(move || {
                    let mut body = body;
                    match kordlet_targets::probe::observe_health(health.as_ref(), &expect, field.as_deref()) {
                        Some(o) => body["observation"] = serde_json::to_value(o).unwrap_or(Value::Null),
                        None => body["refused"] = json!("a node probes health addresses only"),
                    }
                    probes.lock().unwrap_or_else(|p| p.into_inner()).push(body);
                });
            }
        }
    }

    /// Spools the probe answers made since the last call.
    fn spool_probes(&self) {
        let answers: Vec<Value> = std::mem::take(&mut *self.probes.lock().unwrap_or_else(|p| p.into_inner()));
        for body in answers {
            if let Err(e) = self.client.send("probe_result", body) {
                tracing::warn!(error = %e, "a probe answer could not be spooled");
            }
        }
    }

    /// A frame down that concerns a held job: `cancel` (a restart when it says so, RESTART-STEP-01) and `steer`; a
    /// `probe` goes to [`Linked::probe`].
    fn apply_down(&self, frame: &DownFrame) {
        if frame.kind == "probe" {
            self.probe(frame);
            return;
        }
        let job = frame
            .data
            .get("job_id")
            .or_else(|| frame.data.get("step_id"))
            .and_then(Value::as_str);
        let held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = job.and_then(|j| held.get(j)) {
            apply_held(h, frame);
        }
    }
}

/// A frame down applied to the held job it names: `cancel` stops it, for the owner's restart when the frame says
/// `restart` (RESTART-STEP-01), and `steer` reaches its inbox. A frame that names an attempt is about that attempt
/// only.
fn apply_held(h: &HeldJob, frame: &DownFrame) {
    if frame
        .data
        .get("attempt")
        .and_then(Value::as_i64)
        .is_some_and(|attempt| attempt != h.attempt)
    {
        return;
    }
    match frame.kind.as_str() {
        // RESTART-STEP-01: a cancel that says `restart` stops the job and keeps its work.
        "cancel" if restart_asked(&frame.data) => h.cancel.cancel(CancelCause::Restart),
        "cancel" => h.cancel.cancel(CancelCause::Controller),
        "steer" => match frame.data.get("steer") {
            Some(list) => h.inbox.offer(Some(list)),
            None => h.inbox.offer(Some(&json!([frame.data]))),
        },
        _ => {}
    }
}

/// RESTART-STEP-01: a restartable job the owner's restart stopped outside its agent session (before the session ran:
/// while it waited for its turn, prepared its workspace or runtime, or set up its dependencies) answers the failure the
/// stop caused, a cancellation (`cancelled`, `dependency_cancelled`, or a failure whose reason is one): the executor
/// answers the restart itself once a session ran, with the work it kept. Such a job answers the restart here, so the
/// step goes back to the queue without spending an attempt: from what it carries in `data.git` when that holds a
/// bundle, else from the checkpoint it started from. Every other answer is left as it is: a success, a restart or a
/// failure of its own, such as one whose agent was not seen to stop.
fn restart_outside_session(job: &Job, cancel: &CancelSignal, result: JobResult) -> JobResult {
    let cancellation = |reason: Option<&Value>| {
        reason
            .and_then(Value::as_str)
            .is_some_and(|r| kordlet_types::failure::from_v1_reason(r).full_code() == "policy.operator_cancelled")
    };
    let data = result.extra.get("data");
    if result.ok
        || cancel.cause() != Some(CancelCause::Restart)
        || !kordlet_types::link::RESTARTABLE_STAGES.contains(&job.stage.as_str())
        || !(cancellation(result.extra.get("error")) || cancellation(data.and_then(|d| d.pointer("/failure/reason"))))
    {
        return result;
    }
    let git = data
        .and_then(|d| d.get("git"))
        .filter(|g| g.get("bundle").is_some_and(|b| b.is_object()))
        .cloned();
    let mut out = JobResult::failure(
        &match git {
            Some(_) => crate::execute::agent::restart_summary(&job.stage, true),
            None => crate::execute::agent::restart_before_session_summary(&job.stage),
        },
        kordlet_types::link::RESTART_ERROR,
    );
    let mut answer = serde_json::Map::new();
    answer.insert(
        "restart".into(),
        json!({"kept": git.is_some(), "before_session": git.is_none()}),
    );
    if let Some(git) = git {
        answer.insert("git".into(), git);
    }
    out.extra.insert("data".into(), Value::Object(answer));
    out
}

/// RESTART-STEP-01: whether a controller answer or a `cancel` frame asks the job to stop for the owner's restart.
fn restart_asked(answer: &Value) -> bool {
    answer.get(kordlet_types::link::RESTART_KEY) == Some(&Value::Bool(true))
}

/// RESTART-STEP-01: stops the job for the owner's restart when `answer` asks for it. The first cause is kept, so a
/// cancel or a deadline that came first stays what it was.
fn absorb_restart(cancel: &CancelSignal, answer: &Value) {
    if restart_asked(answer) {
        cancel.cancel(CancelCause::Restart);
    }
}

/// The registration body (v1 `_advertise`). `available` are the harnesses whose
/// executables resolved; `evidence` those of them that can answer from evidence.
pub fn advertise(
    cfg: &WorkerConfig,
    available: &[String],
    evidence: &[String],
    version: &str,
    hub_ready: bool,
) -> Value {
    advertise_with(cfg, available, evidence, version, hub_ready, json!({}))
}

/// [`advertise`] with the per-agent computer-use report (`computer_use`, [`ComputerUseAttester::telemetry`]) the
/// registration carries (COMPUTER-USE-01). [`advertise`] sends an empty report: an agent not named reads as none.
pub fn advertise_with(
    cfg: &WorkerConfig,
    available: &[String],
    evidence: &[String],
    version: &str,
    hub_ready: bool,
    computer_use: Value,
) -> Value {
    let projects: Vec<&String> = cfg
        .projects
        .iter()
        .filter(|(_, p)| {
            hub_ready
                || !p
                    .get("hub_resource")
                    .is_some_and(|v| v != &Value::Bool(false) && !v.is_null())
        })
        .map(|(n, _)| n)
        .collect();
    let hub = if hub_ready {
        "hub-ready"
    } else if cfg.hub_configured() {
        "hub-unavailable"
    } else {
        "hub-not-configured"
    };
    let evidence: Vec<&String> = if cfg.evidence_answers() {
        evidence.iter().collect()
    } else {
        Vec::new()
    };
    let private_history = cfg.private_history.get("enabled") == Some(&Value::Bool(true));
    // The system it runs on: a replay attestation names it too, and the controller checks they agree. A worker the
    // owner opted in to model calls says so; the controller still sends one only to a worker its allowlist names.
    let mut capabilities = vec![
        "git-bundle-v1".to_string(),
        "trusted-commands-v1".to_string(),
        hub.to_string(),
        format!("os:{}", std::env::consts::OS),
        // The deploy stage's health-only check (`execute::deploy`): the controller reads an uncertain deploy back with
        // it and never sends one to a worker without this capability.
        kordlet_types::events::effect::HEALTH_CHECK_CAPABILITY.to_string(),
        // RESTART-STEP-01: an owner's restart stops a running agent step here and keeps its work; the controller
        // restarts a step only on a worker that says so.
        kordlet_types::link::RESTART_CAPABILITY.to_string(),
    ];
    if cfg.model_calls() {
        capabilities.push(kordlet_types::model_call::CAPABILITY.to_string());
    }
    json!({
        "id": cfg.id, "machine": cfg.machine, "harnesses": available,
        "local_harness_profiles": {},
        "evidence_answers": cfg.evidence_answers(),
        "interactive_lane": cfg.interactive_lane(),
        // RUN-MODE-01: the machine's configured run mode, so the controller, the scheduler and the Machines page know it
        // before any owner override.
        "run_mode": cfg.run_mode(),
        kordlet_types::link::COMPUTER_USE_KEY: computer_use,
        "version": version,
        "private_history": private_history,
        // The owner's enrollment names the machine whose archive this worker reads; v1 sends it whenever private
        // history is on, and the controller refuses a registration whose node differs from the enrollment.
        "private_history_node": if private_history {
            cfg.private_history.get("node").filter(|n| n.is_string()).cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "evidence_harnesses": evidence,
        "project_enrollment": {},
        "publication_scopes": [],
        "projects": projects,
        "capacity": 1,
        "capabilities": capabilities,
    })
}

#[derive(Debug, Default)]
struct Posting {
    failures: u32,
    retry_at_us: u64,
}

/// What both lanes share to run a job.
pub struct Supervisor {
    pub client: V1Client,
    pub clock: Arc<dyn Clock>,
    pub waiter: Arc<dyn Waiter>,
    pub runtime: tokio::runtime::Handle,
    pub receipts: Arc<Receipts>,
    pub stop: Arc<AtomicBool>,
    pub heartbeat_fields: HeartbeatFields,
    pub computer_use: Option<Arc<ComputerUseAttester>>,
    pub secrets: Vec<String>,
}

/// The state of one running job.
pub struct JobState<'a> {
    sup: &'a Supervisor,
    lease: Lease,
    pub cancel: CancelSignal,
    transcript: Arc<TranscriptBuffer>,
    inbox: Arc<SteerInbox>,
    posting_enabled: Arc<AtomicBool>,
    posting: Mutex<Posting>,
    refusal: Option<String>,
    /// The attempt the claim handed out (0 when it named none).
    attempt: i64,
    /// Link v2: the job's events, transcript and completion are journaled frames of the link's spool.
    link: Option<&'a Linked>,
}

fn steer_refusal(job: &Job) -> Option<String> {
    let steerable = STEERABLE_STAGES.contains(&job.stage.as_str()) && !job.evidence_only();
    if steerable {
        None
    } else if job.evidence_only() {
        Some("context-only answers cannot be steered".into())
    } else if matches!(job.stage.as_str(), "test" | "deploy" | "merge") {
        Some("trusted command stages cannot be steered".into())
    } else {
        let name: String = job
            .stage
            .chars()
            .filter(|c| c.is_ascii_lowercase() || *c == '_')
            .take(24)
            .collect();
        Some(format!("the {name} stage cannot be steered"))
    }
}

impl<'a> JobState<'a> {
    /// The state of a job claimed over the v1 protocol: v1's lease alone.
    pub fn new(sup: &'a Supervisor, job: &Job) -> Self {
        Self::with_holds(sup, job, false)
    }

    /// The state of a job; `link_v2` says it was claimed over a live link v2, the only protocol on which the
    /// controller holds an attempt past its deadline. Only then does the job keep the partition grace
    /// (`PartitionGrace`) and the suspension limit (`Slots`) its claim carries. A v1 controller knows neither: a
    /// handback's mirror still carries both fields on its steps, and a step it dispatches again hands them to whoever
    /// claims it, but v1 expires the lease at its deadline, so a worker on v1 must stop before it.
    pub fn with_holds(sup: &'a Supervisor, job: &Job, link_v2: bool) -> Self {
        let held = |key: &str| {
            Duration::from_secs(
                job.spec
                    .get(key)
                    .and_then(Value::as_u64)
                    .filter(|_| link_v2)
                    .unwrap_or(0),
            )
        };
        JobState {
            sup,
            lease: job.lease(),
            cancel: CancelSignal::new(sup.clock.clone(), job.lease_until(), sup.stop.clone())
                .with_partition_grace(held(PARTITION_GRACE_KEY))
                // `Slots`: the suspension limit the controller granted this attempt (none from a v1 controller).
                .with_suspension(held(SUSPEND_LIMIT_KEY)),
            transcript: Arc::new(TranscriptBuffer::default()),
            inbox: Arc::new(SteerInbox::new()),
            posting_enabled: Arc::new(AtomicBool::new(true)),
            posting: Mutex::new(Posting::default()),
            refusal: steer_refusal(job),
            attempt: job.spec.get("attempt").and_then(Value::as_i64).unwrap_or(0),
            link: None,
        }
    }

    fn post_transcript(&self, body: &Value) -> Result<Value, ControllerError> {
        match self.link {
            // Spooled: the lease keeper sends it and hands the answer back (`Linked::absorb`).
            Some(link) => link
                .client
                .send("transcript", body.clone())
                .map(|_| Value::Null)
                .map_err(|_| ControllerError::transport()),
            None => self.sup.client.transcript(body),
        }
    }

    fn secret_refs(&self) -> Vec<&str> {
        self.sup.secrets.iter().map(String::as_str).collect()
    }

    /// Absorbs `restart`, `cancelled` and `steer` from a transcript reply.
    fn absorb(&self, reply: &Value) {
        absorb_restart(&self.cancel, reply);
        if reply.get("cancelled").is_some_and(|v| v == &Value::Bool(true)) {
            self.cancel.cancel(CancelCause::Controller);
        }
        self.inbox.offer(reply.get("steer"));
    }

    /// One lease heartbeat.
    pub fn beat(&self) {
        let mut body = self.sup.heartbeat_body();
        body.extend(self.lease.body());
        let result = self.sup.client.heartbeat(&Value::Object(body));
        if let Ok(reply) = &result {
            self.sup.heartbeat_answer(reply);
            self.inbox.offer(reply.get("steer"));
            absorb_restart(&self.cancel, reply);
        }
        absorb_heartbeat(&self.cancel, &result);
    }

    /// Posts the buffered transcript in bounded bodies; never from the harness thread.
    pub fn flush(&self, final_flush: bool) {
        let mut posting = self.posting.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.sup.clock.monotonic_us();
        if !self.posting_enabled.load(Ordering::SeqCst) || (!final_flush && now < posting.retry_at_us) {
            return;
        }
        let batches = transcript_batches(self.transcript.take(self.sup.clock.now()), BATCH_ENTRIES, BATCH_BYTES);
        for (index, batch) in batches.iter().enumerate() {
            match self.post_transcript(&self.lease.with(json!({"entries": batch}))) {
                Ok(reply) => {
                    posting.failures = 0;
                    self.absorb(&reply);
                }
                // 404: an older controller without the route; 403 and 409: the lease is gone.
                Err(e) if matches!(e.status, Some(403 | 404 | 409)) => {
                    self.posting_enabled.store(false, Ordering::SeqCst);
                    self.transcript.clear();
                    return;
                }
                Err(e) if matches!(e.status, Some(400 | 413 | 422)) => {
                    tracing::warn!(
                        status = e.status,
                        "controller rejected a transcript batch; it was dropped"
                    );
                }
                Err(_) => {
                    self.transcript
                        .restore(batches[index..].iter().flatten().cloned().collect());
                    posting.failures += 1;
                    let backoff = (0.5 * 2f64.powi(posting.failures as i32)).min(15.0);
                    posting.retry_at_us = now + (backoff * 1_000_000.0) as u64;
                    return;
                }
            }
        }
    }

    /// Answers waiting steers with a rejection when this stage cannot take them.
    fn refuse_steers(&self, turn: i64, reason: Option<&str>) {
        let ts = ts_secs(self.sup.clock.now());
        let secrets = self.secret_refs();
        for item in self.inbox.drain() {
            self.transcript.add(steer_entry(&item, turn, ts, &secrets, reason));
        }
    }

    fn post_event(&self, kind: String, data: Value) {
        let body = self.lease.with(json!({"kind": kind, "data": data}));
        match self.link {
            Some(link) => {
                let _ = link.client.send("event", body);
            }
            None => {
                let _ = self.sup.client.event(&body);
            }
        }
    }
}

impl Supervisor {
    fn heartbeat_body(&self) -> Map<String, Value> {
        let mut body = (self.heartbeat_fields)();
        if let Some(attester) = &self.computer_use {
            let now = self.clock.now().0.div_euclid(1_000_000);
            attester.refresh_if_due(now);
            body.insert(kordlet_types::link::COMPUTER_USE_KEY.into(), attester.telemetry(now));
            body.insert(
                kordlet_types::link::COMPUTER_USE_CHECK_KEY.into(),
                json!(attester.handled_revision()),
            );
            if let Some(settle) = attester.settle_telemetry() {
                body.insert(kordlet_types::link::COMPUTER_USE_SETTLE_KEY.into(), settle);
            }
        }
        body
    }

    fn heartbeat_answer(&self, reply: &Value) {
        if let (Some(attester), Some(revision)) = (
            &self.computer_use,
            reply
                .get(kordlet_types::link::COMPUTER_USE_CHECK_KEY)
                .and_then(Value::as_u64),
        ) {
            attester.note_request(revision);
            attester.refresh_if_due(self.clock.now().0.div_euclid(1_000_000));
        }
    }

    fn now_ns(&self) -> i64 {
        self.clock.now().0.saturating_mul(1000)
    }

    /// Runs one leased job to completion: heartbeat and reporter threads around the runner, then the receipt and
    /// `complete`. An error from `complete` leaves the receipt for the next loop.
    pub fn run_job(&self, raw: Value, runner: &mut dyn JobRunner) -> Result<(), ControllerError> {
        self.run_job_on(raw, runner, None)
    }

    /// [`Supervisor::run_job`], over link v2 when `link` is given: the job is held from its claim until its
    /// completion is acknowledged, the lease keeper renews its lease, and its reports are journaled frames.
    fn run_job_on(&self, raw: Value, runner: &mut dyn JobRunner, link: Option<&Linked>) -> Result<(), ControllerError> {
        let job = Job::from_claim(raw)?;
        let mut state = JobState::with_holds(self, &job, link.is_some_and(|l| !l.fell_back()));
        if let Some(link) = link {
            state.link = Some(link);
            link.hold(&state);
            // P5-01: the controller asks for route attestations in every claim reply while `QuotaDispatch` is on.
            if let Some(routes) = &link.routes {
                routes.set_enabled(job.spec.get(ATTEST_ROUTES_KEY) == Some(&Value::Bool(true)));
            }
        }
        let (tx, rx) = sync_channel::<(String, Value)>(PROGRESS_QUEUE);
        // `TokenDeltas`: only a job whose claim asked for deltas, over link v2, and never an evidence-only answer.
        let feed = (link.is_some()
            && job.spec.get(crate::execute::agent::TOKEN_DELTAS_KEY) == Some(&Value::Bool(true))
            && DELTA_STAGES.contains(&job.stage.as_str())
            && !job.evidence_only())
        .then(|| {
            let attempt = job.spec.get("attempt").and_then(Value::as_u64).unwrap_or(1);
            Arc::new(DeltaFeed::new(&job.id, attempt, &job.lease().lease_token))
        });
        let emitter = Emitter {
            transcript: state.transcript.clone(),
            posting: state.posting_enabled.clone(),
            events: tx,
            deltas: feed.clone(),
        };
        let steering = state.refusal.is_none().then(|| state.inbox.clone());
        let done = AtomicBool::new(false);
        let closing = AtomicBool::new(false);
        let drained = AtomicBool::new(false);
        self.receipts.set_inflight(&job.id, true);
        let outcome = std::thread::scope(|scope| {
            // Over link v2 the lease keeper renews every held lease (one beat, or a v1 heartbeat per job after a
            // fallback); otherwise the job heartbeats itself.
            scope.spawn(|| {
                while state.link.is_none() {
                    self.waiter.wait(HEARTBEAT_INTERVAL, &|| done.load(Ordering::SeqCst));
                    if done.load(Ordering::SeqCst) {
                        break;
                    }
                    state.beat();
                }
            });
            scope.spawn(|| report(self, &state, rx, &done, &closing, &drained));
            if let (Some(feed), Some(link)) = (&feed, state.link) {
                scope.spawn(|| deliver_deltas(feed, &link.client, &closing));
            }
            let ctx = JobCtx {
                runtime: self.runtime.clone(),
                cancel: state.cancel.clone(),
                emitter,
                steering,
                run_mode: None,
            };
            let result = catch_unwind(AssertUnwindSafe(|| runner.execute(job.clone(), ctx)))
                .unwrap_or_else(|_| JobResult::failure("The worker failed while running the job.", "runtime"));
            let result = restart_outside_session(&job, &state.cancel, result);
            // v1 posts every event before the job completes; the reporter posts what is still queued first.
            closing.store(true, Ordering::SeqCst);
            if let Some(feed) = &feed {
                feed.wake();
            }
            for _ in 0..10_000 {
                if drained.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let outcome = self.finish(&job, &state, &result);
            done.store(true, Ordering::SeqCst);
            outcome
        });
        self.receipts.set_inflight(&job.id, false);
        outcome
    }

    fn finish(&self, job: &Job, state: &JobState<'_>, result: &JobResult) -> Result<(), ControllerError> {
        // Steers that arrived after the last agent turn are answered, not lost.
        let reason = state
            .refusal
            .clone()
            .unwrap_or_else(|| "the agent already finished this job".into());
        state.refuse_steers(result.steering_turns(), Some(&reason));
        // P5-01: a job that failed for its route (auth, model, env) has the route attested again.
        if let Some(routes) = state.link.and_then(|l| l.routes.as_ref())
            && let Some((provider, code)) = route_failure(result)
        {
            routes.note_failure(&provider, &code);
        }
        state.flush(true);
        let body = state.lease.with(json!({"result": result.to_json()}));
        if let Some(link) = state.link {
            // The spooled frame is the receipt: it stays on disk until the controller acknowledged it.
            match link.client.send("complete", body.clone()) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    tracing::warn!(error = %e, "the completion could not be spooled; completing over v1");
                    link.release(&job.id);
                }
            }
        }
        if self.receipts.write(&job.id, &body).is_err() {
            tracing::warn!("the completion receipt could not be written");
            return Err(ControllerError::invalid());
        }
        match self.client.complete(&body) {
            Ok(_) => {}
            // A lease the controller no longer gives this attempt (it expired and the step went on, or it was fenced):
            // the receipt stays, and the next idle round's flush sets it aside for inspection. Only this job is
            // refused, not the worker; revoked credentials still stop it at that round's heartbeat.
            Err(e)
                if e.status
                    .is_some_and(|s| crate::receipts::FENCED_RECEIPT_STATUSES.contains(&s)) =>
            {
                tracing::warn!(
                    status = e.status,
                    "the controller refused this job's completion; receipt kept"
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        self.receipts.remove(&job.id);
        Ok(())
    }
}

fn report(
    sup: &Supervisor,
    state: &JobState<'_>,
    rx: Receiver<(String, Value)>,
    done: &AtomicBool,
    closing: &AtomicBool,
    drained: &AtomicBool,
) {
    let mut last_flush = sup.clock.monotonic_us();
    while !done.load(Ordering::SeqCst) {
        if closing.load(Ordering::SeqCst) && !drained.load(Ordering::SeqCst) {
            while let Ok((kind, data)) = rx.try_recv() {
                state.post_event(kind, data);
            }
            drained.store(true, Ordering::SeqCst);
            continue;
        }
        match rx.try_recv() {
            Ok((kind, data)) => state.post_event(kind, data),
            Err(_) => sup.waiter.wait(Duration::from_millis(100), &|| {
                done.load(Ordering::SeqCst) || (closing.load(Ordering::SeqCst) && !drained.load(Ordering::SeqCst))
            }),
        }
        if let Some(reason) = &state.refusal {
            state.refuse_steers(0, Some(reason));
        }
        let now = sup.clock.monotonic_us();
        if now.saturating_sub(last_flush) >= TRANSCRIPT_FLUSH.as_micros() as u64 {
            state.flush(false);
            last_flush = now;
        }
    }
}

/// Runs the worker until it is stopped, or for at most one lease with `deps.once`.
pub fn run(cfg: &WorkerConfig, deps: Deps) -> ExitReason {
    if let Err(e) = cfg.validate() {
        return ExitReason::Config(e);
    }
    let state_dir = match cfg.prepare_state_dir() {
        Ok(d) => d,
        Err(e) => return ExitReason::Config(e),
    };
    let stop = deps.stop.clone();
    let _lock = match StateLock::acquire_wait(&state_dir, deps.lock_wait, &|| stop.load(Ordering::SeqCst)) {
        Ok(lock) => lock,
        Err(LockBusy::Stopped) => return ExitReason::Stopped,
        Err(e) => return ExitReason::StateLocked(e.to_string()),
    };
    // Under the state lock no session of this state directory runs: what a stopped worker left of its sessions'
    // temporary directories and private CLI homes goes now.
    let swept = crate::execute::modes::sweep_session_places(&state_dir);
    if swept > 0 {
        tracing::info!(target: "kordlet::cli_home", swept, "removed leftover session directories");
    }
    let receipts = match Receipts::open(&state_dir) {
        Ok(r) => Arc::new(r),
        Err(_) => return ExitReason::Config(ConfigError("Worker receipts directory is unavailable".into())),
    };
    let Deps {
        client,
        clock,
        waiter,
        runtime,
        mut runner,
        interactive_runner,
        stop,
        disk_ok,
        heartbeat_fields,
        computer_use,
        register_body,
        secrets,
        once,
        lock_wait: _,
        link,
    } = deps;
    // Link v2 registers the worker's real capacity: one slot per runner. A fallback registers again with 1.
    let mut register_body = register_body;
    let link = link.map(|mut l| {
        l.runners.truncate(MAX_CAPACITY - 1);
        let capacity = l.runners.len() + 1;
        register_body["capacity"] = json!(capacity);
        l.registered_capacity.store(capacity, Ordering::SeqCst);
        (l, capacity)
    });
    if let Err(e) = client.register(&register_body) {
        return ExitReason::Rejected(e);
    }
    let sup = Supervisor {
        client,
        clock,
        waiter,
        runtime,
        receipts,
        stop,
        heartbeat_fields,
        computer_use,
        secrets,
    };
    let poll = cfg.poll();
    let handoff: Handoff = Arc::new(Mutex::new(VecDeque::new()));
    let lane = Lane::new(cfg.interactive_lane() && !once);
    let lane_done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        if lane.enabled()
            && let Some(mut lane_runner) = interactive_runner
        {
            let (sup, handoff, lane, lane_done) = (&sup, &handoff, &lane, &lane_done);
            scope.spawn(move || interactive::run_lane(sup, lane_runner.as_mut(), poll, lane_done, handoff, lane));
        }
        let reason = match link {
            Some((l, capacity)) => {
                let mut v1_register = register_body.clone();
                v1_register["capacity"] = json!(1);
                // The canaries run once before the first beat, so the first beat already attests what they found.
                if let Some(attester) = &l.replay {
                    attester.refresh(sup.clock.now().0);
                }
                let linked = Arc::new(Linked {
                    client: l.client,
                    capacity,
                    replay: l.replay,
                    routes: l.routes,
                    computer_use: l.computer_use,
                    model_calls: cfg.model_calls(),
                    v1: AtomicBool::new(false),
                    held: Mutex::new(BTreeMap::new()),
                    down: Mutex::new(VecDeque::new()),
                    v1_client: sup.client.clone(),
                    v1_register,
                    registered_v1: AtomicBool::new(false),
                    registering_v1: Mutex::new(()),
                    registered_capacity: l.registered_capacity,
                    node: cfg.id.clone(),
                    projects: cfg.projects.clone(),
                    health: l.health,
                    probes: Arc::new(Mutex::new(Vec::new())),
                    machine: l.machine,
                    screen: l.screen,
                });
                let mut runners = l.runners;
                runners.push(runner);
                linked_loop(&sup, &linked, runners, &disk_ok, poll, once, &handoff)
            }
            None => idle_loop(&sup, runner.as_mut(), &disk_ok, poll, once, &handoff),
        };
        lane_done.store(true, Ordering::SeqCst);
        reason
    })
}

fn idle_loop(
    sup: &Supervisor,
    runner: &mut dyn JobRunner,
    disk_ok: &Arc<dyn Fn() -> bool + Send + Sync>,
    poll: Duration,
    once: bool,
    handoff: &Handoff,
) -> ExitReason {
    let mut announced: Option<String> = None;
    while !sup.stop.load(Ordering::SeqCst) {
        let step = (|| -> Result<(), ControllerError> {
            idle_heartbeat(sup, &mut announced)?;
            let handed = handoff.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            let job = match handed {
                Some(job) => Some(job),
                None if disk_ok() => sup.client.claim(None)?,
                None => None,
            };
            if let Some(job) = job {
                sup.run_job(job, runner)?;
            }
            Ok(())
        })();
        match step {
            Ok(()) if once => return ExitReason::Once,
            Ok(()) => {}
            Err(e) => {
                if let Some(reason) = refused(sup, e, once, poll, handoff) {
                    return reason;
                }
            }
        }
        idle(sup, poll, handoff);
    }
    ExitReason::Stopped
}

/// Heartbeats the worker (no lease) and re-posts waiting receipts: v1's idle round, kept over link v2 for the
/// worker's own fields (accounts, hub status, enrollment observations) and the release report. The heartbeat goes
/// first: a worker whose credentials were revoked (403, or 404 for an unknown worker) stops on it with its receipts
/// kept, rather than having the flush set every waiting receipt aside as refused. Any other failed heartbeat (a
/// refused observation, a transport error) still lets the receipts go out before its error is answered.
fn idle_heartbeat(sup: &Supervisor, announced: &mut Option<String>) -> Result<(), ControllerError> {
    let beat = match sup.client.heartbeat(&Value::Object(sup.heartbeat_body())) {
        Ok(beat) => beat,
        Err(e) if matches!(e.status, Some(403 | 404)) => return Err(e),
        Err(e) => {
            sup.receipts.flush(&sup.client, sup.now_ns())?;
            return Err(e);
        }
    };
    sup.heartbeat_answer(&beat);
    sup.receipts.flush(&sup.client, sup.now_ns())?;
    if let Some(release) = reported_release(&beat)
        && announced.as_deref() != Some(release)
    {
        // Reported only: a Rust worker updates through signed manifests, never from a heartbeat.
        tracing::info!("the controller advertises another release; not following it");
        *announced = Some(release.to_string());
    }
    Ok(())
}

/// What a failed idle round means: the reason to stop, or `None` after backing off.
fn refused(sup: &Supervisor, e: ControllerError, once: bool, poll: Duration, handoff: &Handoff) -> Option<ExitReason> {
    tracing::warn!(status = e.status, "worker API request did not complete");
    // A rejected optional observation must not crash-loop the worker; revoked or unknown credentials still stop it.
    if once || matches!(e.status, Some(403 | 404)) {
        return Some(ExitReason::Rejected(e));
    }
    if matches!(e.status, Some(400 | 409)) {
        idle(sup, (poll * 10).min(Duration::from_secs(60)), handoff);
    }
    None
}

fn idle(sup: &Supervisor, d: Duration, handoff: &Handoff) {
    sup.waiter.wait(d, &|| {
        sup.stop.load(Ordering::SeqCst) || !handoff.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    });
}

type Pool = Mutex<Vec<Box<dyn JobRunner + Send>>>;

/// The idle loop over link v2: offers start jobs on their own threads while a slot is free; after a fallback, the v1
/// loop with capacity 1, which claims only once no job is held.
fn linked_loop(
    sup: &Supervisor,
    linked: &Arc<Linked>,
    runners: Vec<Box<dyn JobRunner + Send>>,
    disk_ok: &Arc<dyn Fn() -> bool + Send + Sync>,
    poll: Duration,
    once: bool,
    handoff: &Handoff,
) -> ExitReason {
    let slots = runners.len();
    let pool: Pool = Mutex::new(runners);
    let done = Arc::new(AtomicBool::new(false));
    {
        // Detached: a long poll in flight must not hold up the worker's exit.
        let (linked, clock, done) = (linked.clone(), sup.clock.clone(), done.clone());
        std::thread::spawn(move || read_down(&linked, clock.as_ref(), &done));
    }
    let free_runners = || pool.lock().unwrap_or_else(|p| p.into_inner()).len();
    let woken = || {
        sup.stop.load(Ordering::SeqCst)
            || !handoff.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            || !linked.down.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
    };
    std::thread::scope(|scope| {
        let keeper_done = done.clone();
        scope.spawn(move || keep_leases(sup, linked, &keeper_done));
        let mut announced: Option<String> = None;
        let mut started = 0usize;
        let mut rounds = 0usize;
        let reason = loop {
            if sup.stop.load(Ordering::SeqCst) {
                break ExitReason::Stopped;
            }
            let step = (|| -> Result<(), ControllerError> {
                idle_heartbeat(sup, &mut announced)?;
                let mut jobs: Vec<Value> = handoff.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
                if linked.fell_back() {
                    linked.register_v1();
                    // v1 with capacity 1: no new work while a job is still held.
                    if jobs.is_empty() && linked.held_count() == 0 && free_runners() == slots && disk_ok() {
                        jobs.extend(sup.client.claim(None)?);
                    }
                    let mut jobs = jobs.into_iter();
                    while let Some(job) = jobs.next() {
                        let mut runner = pool.lock().unwrap_or_else(|p| p.into_inner()).pop();
                        let Some(r) = runner.as_mut() else {
                            handoff.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
                            continue;
                        };
                        started += 1;
                        let outcome = sup.run_job(job, r.as_mut());
                        pool.lock().unwrap_or_else(|p| p.into_inner()).extend(runner);
                        if let Err(e) = outcome {
                            // The jobs not run yet still hold leases: they wait in the handoff queue.
                            handoff.lock().unwrap_or_else(|p| p.into_inner()).extend(jobs);
                            return Err(e);
                        }
                    }
                    return Ok(());
                }
                match take_offers(sup, linked, slots - free_runners() + jobs.len(), disk_ok, handoff) {
                    Ok(more) => jobs.extend(more),
                    Err(e) => {
                        // The jobs taken from the handoff queue still hold leases: put them back.
                        handoff.lock().unwrap_or_else(|p| p.into_inner()).extend(jobs);
                        return Err(e);
                    }
                }
                for job in jobs {
                    let Some(mut runner) = pool.lock().unwrap_or_else(|p| p.into_inner()).pop() else {
                        handoff.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
                        continue;
                    };
                    started += 1;
                    let pool = &pool;
                    scope.spawn(move || {
                        if let Err(e) = sup.run_job_on(job, runner.as_mut(), Some(linked)) {
                            tracing::warn!(status = e.status, "a job did not complete");
                        }
                        pool.lock().unwrap_or_else(|p| p.into_inner()).push(runner);
                    });
                }
                Ok(())
            })();
            if let Err(e) = step
                && let Some(reason) = refused(sup, e, once, poll, handoff)
            {
                break reason;
            }
            rounds += 1;
            // `--once`: at most one lease, given one poll interval to arrive.
            if once && (started > 0 || rounds > 1) {
                break ExitReason::Once;
            }
            sup.waiter.wait(poll, &woken);
        };
        // The jobs end (a stop cancels them; a refused worker stops them), then the keeper sends what they spooled
        // and stops.
        if matches!(reason, ExitReason::Rejected(_)) {
            sup.stop.store(true, Ordering::SeqCst);
        }
        while free_runners() < slots {
            sup.waiter.wait(Duration::from_millis(100), &|| free_runners() == slots);
        }
        done.store(true, Ordering::SeqCst);
        reason
    })
}

/// Accepts the offers that came down while a slot is free, each within its second, and claims a job for each one
/// accepted (the claim decides which job; routing and fencing are v1's). `busy` slots are taken already. Answers the
/// claimed jobs. `cancel` and `steer` frames go to the jobs they name.
fn take_offers(
    sup: &Supervisor,
    linked: &Linked,
    busy: usize,
    disk_ok: &Arc<dyn Fn() -> bool + Send + Sync>,
    handoff: &Handoff,
) -> Result<Vec<Value>, ControllerError> {
    let frames: Vec<(u64, DownFrame)> = linked
        .down
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain(..)
        .collect();
    let mut jobs = Vec::new();
    let mut disk: Option<bool> = None;
    let mut frames = frames.into_iter();
    while let Some((received_us, frame)) = frames.next() {
        if frame.kind != "offer" {
            linked.apply_down(&frame);
            continue;
        }
        let Some(offer) = frame.data.get("offer_id").and_then(Value::as_str) else {
            continue;
        };
        let held = linked.held_count().max(busy) + jobs.len();
        // `Slots`: while the governor has closed every batch class on this machine, no offer is taken (the controller
        // offers it elsewhere, or again later); running jobs go on. While some class is open the claim gives only
        // steps of the open classes.
        if held >= linked.capacity
            || linked.machine.as_ref().is_some_and(|m| !m.admits_batch())
            || !offer_standing(received_us, sup.clock.continuous_us(), &frame.data)
            || !*disk.get_or_insert_with(|| disk_ok())
        {
            continue;
        }
        match linked.client.accept(offer) {
            Ok(true) => match sup.client.claim(None) {
                Ok(job) => jobs.extend(job),
                Err(e) => {
                    // The jobs claimed so far hold leases: they go to the handoff queue and run next round. Of the
                    // frames not read yet, a cancel or steer is applied now; an offer is dropped, as one past its
                    // second would be (the controller offers again). Putting the frames back would wake the loop at
                    // once, and a claim that keeps failing would then spin and starve the lease keeper.
                    handoff.lock().unwrap_or_else(|p| p.into_inner()).extend(jobs);
                    for (_, frame) in frames {
                        if frame.kind != "offer" {
                            linked.apply_down(&frame);
                        }
                    }
                    return Err(e);
                }
            },
            Ok(false) => {}
            Err(LinkError::UseV1) => {
                linked.fall_back();
                break;
            }
            Err(e) => tracing::warn!(error = %e, "accepting an offer did not complete"),
        }
    }
    Ok(jobs)
}

/// The lease keeper of a link v2 worker: every 400 ms it sends what is spooled; every 5 s (on the continuous clock)
/// it renews every held lease: with one beat, or after a fallback with one v1 heartbeat per job.
fn keep_leases(sup: &Supervisor, linked: &Linked, done: &AtomicBool) {
    let mut last_beat: Option<u64> = None;
    loop {
        deliver(sup, linked);
        if let Some(machine) = &linked.machine {
            machine.keep_awake(linked.held_count() > 0);
        }
        let now = sup.clock.continuous_us();
        if last_beat.is_none_or(|t| now.saturating_sub(t) >= BEAT_EVERY.as_micros() as u64) {
            last_beat = Some(now);
            renew(sup, linked);
        }
        if done.load(Ordering::SeqCst) {
            break;
        }
        sup.waiter.wait(TRANSCRIPT_FLUSH, &|| done.load(Ordering::SeqCst));
    }
    deliver(sup, linked);
    if let Some(machine) = &linked.machine {
        machine.keep_awake(false);
    }
}

/// Sends the spooled frames (over the frames route, or the v1 routes after a fallback) and applies the answers.
fn deliver(sup: &Supervisor, linked: &Linked) {
    if !linked.fell_back() {
        linked.spool_probes();
    }
    if linked.fell_back() {
        let (acked, _) = linked.client.flush_v1(&sup.client);
        linked.absorb(acked);
        return;
    }
    match linked.client.flush() {
        Ok(acked) => linked.absorb(acked),
        Err(LinkError::UseV1) => linked.fall_back(),
        Err(_) => {}
    }
}

/// Renews every held lease. A beat names each lease with its token; a lease it did not renew is gone (fenced,
/// expired or cancelled), as v1's 409. A beat that did not get through is a transport failure: each job keeps its
/// deadline and cancels itself before it.
fn renew(sup: &Supervisor, linked: &Linked) {
    let held = linked.snapshot();
    if linked.fell_back() {
        for (lease, cancel, inbox) in held {
            let mut body = sup.heartbeat_body();
            body.extend(lease.body());
            let result = sup.client.heartbeat(&Value::Object(body));
            if let Ok(reply) = &result {
                sup.heartbeat_answer(reply);
                inbox.offer(reply.get("steer"));
                absorb_restart(&cancel, reply);
            }
            absorb_heartbeat(&cancel, &result);
            // On v1 the lease is v1's: no partition grace and no suspension past the deadline this heartbeat set (or,
            // when it did not get through, the last one link v2 set), since a v1 controller expires the job there.
            // They are dropped after the heartbeat, not at the fallback: until it the handback's mirror holds the link
            // v2 deadline as long as the Rust controller would have (`kordlet_compat_v1::handback`), so a job whose
            // controller came back inside its grace renews and goes on.
            if cancel.holds() && cancel.drop_holds() {
                tracing::info!(job = %lease.job_id, "back on v1 past the job's lease deadline: the job stops");
            }
        }
        return;
    }
    let tokens: Vec<(String, String)> = held
        .iter()
        .map(|(l, _, _)| (l.job_id.clone(), l.lease_token.clone()))
        .collect();
    if let Some(m) = &linked.machine {
        m.sample();
        m.observe_sleep(&*sup.clock);
    }
    // `Slots`: a governor that closed every batch class offers no free slot, so the controller sends no offer this way.
    let free = if linked.machine.as_ref().is_some_and(|m| !m.admits_batch()) {
        0
    } else {
        u32::try_from(linked.capacity.saturating_sub(held.len())).unwrap_or(0)
    };
    let mut telemetry = json!({"capacity": linked.capacity, "held": held.len(), "stream": linked.client.streaming()});
    if let Some(m) = linked.machine.as_ref().filter(|m| m.on()) {
        telemetry["governor"] = m.report(linked.capacity);
        if let Some(slept) = m.slept_report() {
            telemetry["slept"] = slept;
        }
    }
    // Attempt branches the worker could not put into the enrolled repository, whatever `Slots` says.
    if let Some(worktrees) = linked.machine.as_ref().and_then(|m| m.worktrees_report()) {
        telemetry["worktrees"] = worktrees;
    }
    if let Some(attester) = &linked.replay {
        attester.refresh_if_due(sup.clock.now().0);
        telemetry["replay"] = attester.telemetry();
    }
    if linked.model_calls {
        telemetry["model_calls"] = crate::execute::model_call::attestation();
    }
    if let Some(routes) = &linked.routes {
        routes.refresh_if_due(sup.clock.now().0.div_euclid(1_000_000));
        if let Some(attested) = routes.telemetry() {
            telemetry["routes"] = attested;
        }
    }
    // SCREEN-GUARD-01: what the screen guard sees, for the board; a free screen gives back steps held for it.
    if let Some(screen) = &linked.screen {
        telemetry["screen"] = screen.report();
    }
    let now_s = sup.clock.now().0.div_euclid(1_000_000);
    if let Some(cu) = &linked.computer_use {
        cu.refresh_if_due(now_s);
        telemetry[kordlet_types::link::COMPUTER_USE_KEY] = cu.telemetry(now_s);
        telemetry[kordlet_types::link::COMPUTER_USE_CHECK_KEY] = json!(cu.handled_revision());
        if let Some(settle) = cu.settle_telemetry() {
            telemetry[kordlet_types::link::COMPUTER_USE_SETTLE_KEY] = settle;
        }
    }
    match linked.client.beat(free, telemetry, &tokens) {
        Ok(reply) => {
            // SCREEN-GUARD-01: the owner's lend and idle threshold for this screen. When they cannot be read, the
            // screen is not lent until they can (the threshold stays as last read).
            if let Some(screen) = &linked.screen {
                match linked.client.screen_settings() {
                    Ok(settings) => screen.set_policy(settings.as_ref()),
                    Err(_) => screen.drop_lend(),
                }
            }
            if let Some(machine) = &linked.machine {
                machine.beat_answered();
                machine.set_on(reply.slots);
            }
            // The owner's "Check again" travels only in the beat's answer; it never wakes a conversation.
            if let (Some(cu), Some(revision)) = (&linked.computer_use, reply.computer_use_check) {
                cu.note_request(revision);
                cu.refresh_if_due(now_s);
            }
            for (lease, cancel, _) in &held {
                let result = if reply.renewed.contains(&lease.job_id) {
                    Ok(reply
                        .lease_until
                        .map_or_else(|| json!({}), |until| json!({"lease_until": until})))
                } else {
                    Err(ControllerError::rejected(409, ""))
                };
                absorb_heartbeat(cancel, &result);
            }
        }
        Err(LinkError::UseV1) => {
            linked.fall_back();
            renew(sup, linked);
        }
        Err(_) => {
            for (_, cancel, _) in &held {
                absorb_heartbeat(cancel, &Err(ControllerError::transport()));
            }
        }
    }
}

/// The down-link reader: frames go to the idle loop's queue as they arrive, until the worker stops or falls back.
fn read_down(linked: &Linked, clock: &dyn Clock, done: &AtomicBool) {
    while !done.load(Ordering::SeqCst) && !linked.fell_back() {
        let mut got = false;
        let result = linked.client.down(LONG_POLL, &mut |frame| {
            got = true;
            linked
                .down
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push_back((clock.continuous_us(), frame));
            !done.load(Ordering::SeqCst)
        });
        match result {
            Err(LinkError::UseV1) => linked.fall_back(),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
            // A link that answered at once with nothing (a test double) is not read in a busy loop.
            Ok(()) if !got => std::thread::sleep(Duration::from_millis(20)),
            Ok(()) => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::lease::tests::ManualClock;
    use crate::v1_client::fake::FakeController;

    // v1 registers with the owner-enrolled node of its private history whenever that is on; the controller refuses
    // a registration whose node differs (tests/test_private_history.py), so a node of null was refused.
    #[test]
    fn registration_names_the_private_history_node_only_when_it_is_on() {
        let toml = |on: bool| {
            format!(
                "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
                 state_dir = \"/s\"\nevidence_answers = true\n[private_history]\nenabled = {on}\nnode = \"ubuntu-vm\"\n"
            )
        };
        let on = WorkerConfig::from_toml(&toml(true)).unwrap();
        let body = advertise(&on, &[], &[], "v", false);
        assert_eq!(body["private_history"], json!(true));
        assert_eq!(body["private_history_node"], json!("ubuntu-vm"));
        let off = WorkerConfig::from_toml(&toml(false)).unwrap();
        let body = advertise(&off, &[], &[], "v", false);
        assert_eq!(body["private_history"], json!(false));
        assert_eq!(body["private_history_node"], Value::Null);
    }

    // The registration names the system the worker runs on, which a replay attestation must match.
    #[test]
    fn registration_names_the_workers_system() {
        let cfg = WorkerConfig::from_toml(
            "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
             state_dir = \"/s\"\nevidence_answers = true\n",
        )
        .unwrap();
        let body = advertise(&cfg, &[], &[], "v", false);
        let os = format!("os:{}", std::env::consts::OS);
        assert!(
            body["capabilities"].as_array().unwrap().iter().any(|c| c == &json!(os)),
            "{body}"
        );
        assert!(!body.to_string().contains(kordlet_types::model_call::CAPABILITY));
    }

    // The owner's local opt-in to model calls is an explicit boolean; it alone may enroll a worker with no project,
    // and the registration says so.
    #[test]
    fn a_worker_opted_in_to_model_calls_says_so_and_needs_no_project() {
        let base = "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
                    state_dir = \"/s\"\n";
        let cfg = WorkerConfig::from_toml(&format!("{base}model_calls = true\n")).unwrap();
        assert!(cfg.model_calls());
        let body = advertise(&cfg, &[], &[], "v", false);
        assert!(
            body["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == kordlet_types::model_call::CAPABILITY),
            "{body}"
        );
        assert!(WorkerConfig::from_toml(&format!("{base}model_calls = \"yes\"\n")).is_err());
        assert!(
            WorkerConfig::from_toml(base).is_err(),
            "nothing to do without an opt-in or a project"
        );
    }

    // P5-01: one route per enrolled harness, attested from the node's probe; the beat carries the last attestations,
    // and none before the first.
    #[test]
    fn the_route_attester_attests_each_enrolled_harness_from_the_nodes_probe() {
        use kordlet_exec::attest::{Canary, RouteProbe, SandboxLayer};
        let mut cfg = WorkerConfig::from_toml(
            "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
             state_dir = \"/s\"\nevidence_answers = true\n",
        )
        .unwrap();
        cfg.harnesses
            .insert("alpha".into(), json!({"account": "team", "model": "big"}));
        cfg.harnesses.insert("beta".into(), json!({"model": "a|b"}));
        let routes = RouteAttester::routes_of(&cfg);
        assert_eq!(routes.len(), 2);
        assert_eq!(
            (
                routes[0].node.as_str(),
                routes[0].account.as_str(),
                routes[0].model.as_str()
            ),
            ("w", "team", "big")
        );
        assert_eq!(routes[1].model, "default", "a name that cannot be keyed is the default");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let attester = RouteAttester::new(
            routes,
            Box::new(move |routes| {
                // The second probe panics: attestation records the failure and carries on.
                if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                    panic!("the probe broke");
                }
                routes
                    .iter()
                    .map(|route| RouteProbe {
                        micro_request: if route.provider == "alpha" {
                            Ok(())
                        } else {
                            Err("env.tool_missing".into())
                        },
                        tools: Default::default(),
                        canary: Canary {
                            can_write_worktree: true,
                            can_run_toolchain: true,
                            can_reach_registry: true,
                            can_read_secret_store: false,
                        },
                        layer: SandboxLayer::KordletOs,
                        egress_enforced: false,
                        net_isolation: None,
                        key_file_mode: None,
                        cli_version: None,
                        bypass: false,
                        notes: Vec::new(),
                    })
                    .collect()
            }),
        );
        assert_eq!(
            attester.telemetry(),
            None,
            "off until a claim asks: no routes in the beat"
        );
        attester.refresh_if_due(1_000);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "off, nothing is probed");
        attester.set_enabled(true);
        assert_eq!(attester.telemetry(), Some(json!([])));
        attester.refresh(1_000);
        let t = attester.telemetry().unwrap();
        assert_eq!(t[0]["route"]["provider"], "alpha");
        assert_eq!(t[0]["eligible"], true);
        assert_eq!(t[1]["eligible"], false);
        assert_eq!(t[1]["reasons"][0], "the micro-request failed: env.tool_missing");
        assert_eq!(t[0]["at"], 1_000);
        attester.refresh(1_000 + kordlet_exec::attest::IDLE_REATTEST_S);
        let t = attester.telemetry().unwrap();
        assert_eq!(t[0]["eligible"], false);
        assert_eq!(t[0]["reasons"][0], "the route probe failed on this node");
        attester.refresh(2_000 + kordlet_exec::attest::IDLE_REATTEST_S);
        assert_eq!(
            attester.telemetry().unwrap()[0]["eligible"],
            true,
            "carries on after a panic"
        );
        attester.set_enabled(false);
        assert_eq!(attester.telemetry(), None);
    }

    /// A route attester over `alpha` and `beta` whose probe records each call (the providers it was asked for, joined
    /// by commas) and passes, naming the version `versions` holds for the provider, and whose version reader answers
    /// from `versions`.
    fn counted_attester(
        versions: Arc<Mutex<BTreeMap<String, String>>>,
        required: BTreeMap<String, Vec<String>>,
        tools: BTreeMap<String, bool>,
    ) -> (Arc<RouteAttester>, Arc<Mutex<Vec<String>>>) {
        use kordlet_exec::attest::{Canary, Route, RouteProbe, SandboxLayer};
        let route = |p: &str| Route {
            node: "worker-1".into(),
            account: "default".into(),
            provider: p.into(),
            model: "default".into(),
            effort: "default".into(),
        };
        let probed = Arc::new(Mutex::new(Vec::new()));
        let (seen, probe_versions) = (probed.clone(), versions.clone());
        let attester = RouteAttester::with_checks(
            vec![route("alpha"), route("beta")],
            Box::new(move |routes| {
                let asked: Vec<&str> = routes.iter().map(|r| r.provider.as_str()).collect();
                seen.lock().unwrap().push(asked.join(","));
                routes
                    .iter()
                    .map(|r| RouteProbe {
                        micro_request: Ok(()),
                        tools: tools.clone(),
                        canary: Canary {
                            can_write_worktree: true,
                            can_run_toolchain: true,
                            can_reach_registry: true,
                            can_read_secret_store: false,
                        },
                        layer: SandboxLayer::KordletOs,
                        egress_enforced: false,
                        net_isolation: None,
                        key_file_mode: None,
                        cli_version: probe_versions.lock().unwrap().get(&r.provider).cloned(),
                        bypass: false,
                        notes: Vec::new(),
                    })
                    .collect()
            }),
            Some(Box::new(move |routes| {
                let v = versions.lock().unwrap();
                routes.iter().map(|r| v.get(&r.provider).cloned()).collect()
            })),
            required,
        );
        (attester, probed)
    }

    // P5-01: the attester attests every route on enabling, then only the route whose CLI version changed, only the
    // provider whose job failed for its route, and nothing while nothing is due; the reader runs every
    // VERSION_CHECK_S, and a failure is attested at the next refresh without waiting for it.
    #[test]
    fn a_route_is_attested_again_when_its_cli_changes_or_a_job_fails_for_it_and_only_then() {
        let versions = Arc::new(Mutex::new(BTreeMap::from([
            ("alpha".to_string(), "1.0.0".to_string()),
            ("beta".to_string(), "2.0.0".to_string()),
        ])));
        let (attester, probed) = counted_attester(versions.clone(), BTreeMap::new(), BTreeMap::new());
        let take = || std::mem::take(&mut *probed.lock().unwrap());
        attester.set_enabled(true);
        attester.check(1_000);
        assert_eq!(take(), ["alpha,beta"], "every route at enrollment");
        let t = attester.telemetry().unwrap();
        assert_eq!(
            (t[0]["cli_version"].as_str(), t[0]["eligible"].as_bool()),
            (Some("1.0.0"), Some(true))
        );

        attester.check(1_000 + VERSION_CHECK_S);
        assert_eq!(take(), Vec::<String>::new(), "nothing changed: nothing is probed");

        versions.lock().unwrap().insert("beta".into(), "2.1.0".into());
        attester.check(1_000 + 2 * VERSION_CHECK_S);
        assert_eq!(take(), ["beta"], "only the CLI that changed");
        assert_eq!(attester.telemetry().unwrap()[1]["cli_version"], "2.1.0");
        assert_eq!(
            attester.telemetry().unwrap()[0]["at"],
            1_000,
            "alpha keeps its attestation"
        );

        // A failed test is the project's; a failure of another class or of an unknown provider is ignored.
        attester.note_failure("alpha", "code.tests_failed");
        attester.note_failure("gamma", "auth.login_expired");
        attester.check(1_100 + 2 * VERSION_CHECK_S);
        assert_eq!(take(), Vec::<String>::new());
        attester.note_failure("alpha", "auth.login_expired");
        attester.check(1_200 + 2 * VERSION_CHECK_S);
        assert_eq!(take(), ["alpha"], "the route a job failed for");
        attester.check(1_300 + 2 * VERSION_CHECK_S);
        assert_eq!(take(), Vec::<String>::new(), "the failure was attested once");

        // The idle bound still holds for every route.
        attester.check(1_200 + 2 * VERSION_CHECK_S + kordlet_exec::attest::IDLE_REATTEST_S);
        assert_eq!(take(), ["alpha,beta"]);
    }

    // When a refresh spawns its thread: on enabling, at the version reader's interval, and at once after a route
    // failure; never while off.
    #[test]
    fn a_refresh_runs_its_check_at_the_version_interval_and_at_once_after_a_route_failure() {
        let versions = Arc::new(Mutex::new(BTreeMap::new()));
        let (attester, probed) = counted_attester(versions, BTreeMap::new(), BTreeMap::new());
        let count = || probed.lock().unwrap().len();
        attester.note_failure("alpha", "auth.login_expired");
        attester.refresh_if_due(1_000);
        assert_eq!(count(), 0, "off, nothing runs and no failure is kept");
        attester.set_enabled(true);
        attester.refresh_if_due(1_000);
        assert!(wait_until(10, || count() == 1 && !attester.state().running));
        attester.refresh_if_due(1_001);
        assert_eq!(attester.state().versions_at_s, Some(1_000), "not due: no thread");
        attester.note_failure("beta", "env.process_start_failed");
        attester.refresh_if_due(1_002);
        assert!(wait_until(10, || count() == 2 && !attester.state().running));
        assert_eq!(
            attester.state().versions_at_s,
            Some(1_002),
            "a check reads the versions too"
        );
        attester.refresh_if_due(1_001 + VERSION_CHECK_S);
        assert!(!attester.state().running, "not yet a full interval since the last read");
        attester.refresh_if_due(1_002 + VERSION_CHECK_S);
        assert!(wait_until(10, || attester.state().versions_at_s == Some(1_002 + VERSION_CHECK_S)));
        assert_eq!(count(), 2, "the versions were read and nothing changed");
    }

    // A failure noted while a probe runs is not cleared by that probe, which may have looked before the failure: the
    // route is attested again at the next check.
    #[test]
    fn a_failure_noted_while_a_probe_runs_has_its_route_attested_again() {
        use kordlet_exec::attest::{Canary, Route, RouteProbe, SandboxLayer};
        let me: Arc<Mutex<Option<std::sync::Weak<RouteAttester>>>> = Arc::new(Mutex::new(None));
        let fail_during = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (hook, failing, seen) = (me.clone(), fail_during.clone(), calls.clone());
        let attester = RouteAttester::new(
            vec![Route {
                node: "worker-1".into(),
                account: "default".into(),
                provider: "alpha".into(),
                model: "default".into(),
                effort: "default".into(),
            }],
            Box::new(move |routes| {
                seen.lock().unwrap().push(routes.len());
                if failing.swap(false, Ordering::SeqCst)
                    && let Some(a) = hook.lock().unwrap().as_ref().and_then(std::sync::Weak::upgrade)
                {
                    a.note_failure("alpha", "auth.login_expired");
                }
                routes
                    .iter()
                    .map(|_| RouteProbe {
                        micro_request: Ok(()),
                        tools: BTreeMap::new(),
                        canary: Canary {
                            can_write_worktree: true,
                            can_run_toolchain: true,
                            can_reach_registry: true,
                            can_read_secret_store: false,
                        },
                        layer: SandboxLayer::KordletOs,
                        egress_enforced: false,
                        net_isolation: None,
                        key_file_mode: None,
                        cli_version: None,
                        bypass: false,
                        notes: Vec::new(),
                    })
                    .collect()
            }),
        );
        *me.lock().unwrap() = Some(Arc::downgrade(&attester));
        attester.set_enabled(true);
        attester.check(1_000);
        attester.note_failure("alpha", "model.not_available_on_account");
        fail_during.store(true, Ordering::SeqCst);
        attester.check(1_001);
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(attester.failures_noted(), 2);
        assert_eq!(
            attester.state().failures.get("alpha").map(|f| f.0.as_str()),
            Some("auth.login_expired"),
            "the failure noted during the probe stays"
        );
        attester.check(1_002);
        assert_eq!(calls.lock().unwrap().len(), 3, "attested again for it");
        assert!(attester.state().failures.is_empty());
    }

    /// One route over `alpha` whose probe answers `micro` and `tools` as they stand at each call, counting its calls,
    /// requiring `make` for the project `demo`, and looking the tools up through `tools` too, counting the lookups.
    fn shared_attester(
        micro: Arc<Mutex<Result<(), String>>>,
        tools: Arc<Mutex<BTreeMap<String, bool>>>,
    ) -> (Arc<RouteAttester>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        use kordlet_exec::attest::{Canary, Route, RouteProbe, SandboxLayer};
        let (probes, lookups) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (counted, looked, seen) = (probes.clone(), lookups.clone(), tools.clone());
        let attester = RouteAttester::with_tool_lookup(
            vec![Route {
                node: "worker-1".into(),
                account: "default".into(),
                provider: "alpha".into(),
                model: "default".into(),
                effort: "default".into(),
            }],
            Box::new(move |routes| {
                counted.fetch_add(1, Ordering::SeqCst);
                routes
                    .iter()
                    .map(|_| RouteProbe {
                        micro_request: micro.lock().unwrap().clone(),
                        tools: tools.lock().unwrap().clone(),
                        canary: Canary {
                            can_write_worktree: true,
                            can_run_toolchain: true,
                            can_reach_registry: true,
                            can_read_secret_store: false,
                        },
                        layer: SandboxLayer::KordletOs,
                        egress_enforced: false,
                        net_isolation: None,
                        key_file_mode: None,
                        cli_version: None,
                        bypass: false,
                        notes: Vec::new(),
                    })
                    .collect()
            }),
            None,
            BTreeMap::from([("demo".to_string(), vec!["make".to_string()])]),
            Some(Box::new(move || {
                looked.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().clone()
            })),
        );
        attester.set_enabled(true);
        (attester, probes, lookups)
    }

    // REVIEW-FIXES-02: a route refused for a cause that stays was probed every ten minutes forever. Now the wait doubles
    // with each refusal in a row (10, 20, 40 minutes, ...), and a passing attestation ends the streak.
    #[test]
    fn a_route_refused_again_and_again_is_probed_after_a_doubling_wait() {
        let micro = Arc::new(Mutex::new(Err("auth.login_expired".to_string())));
        let tools = Arc::new(Mutex::new(BTreeMap::from([("make".to_string(), true)])));
        let (attester, probes, _) = shared_attester(micro.clone(), tools);
        let n = || probes.load(Ordering::SeqCst);
        let wait = kordlet_exec::attest::FAILED_REATTEST_S;
        attester.check(1_000);
        assert_eq!(n(), 1);
        let mut at = 1_000;
        for (streak, expected) in [(1, 2), (2, 3), (4, 4)] {
            attester.check(at + streak * wait - 1);
            assert_eq!(n(), expected - 1, "not before {streak} times the wait");
            at += streak * wait;
            attester.check(at);
            assert_eq!(n(), expected, "due after {streak} times the wait");
        }
        assert_eq!(attester.state().refusals.values().copied().collect::<Vec<_>>(), [4]);
        *micro.lock().unwrap() = Ok(());
        attester.check(at + 8 * wait);
        assert_eq!(n(), 5);
        assert!(attester.state().refusals.is_empty(), "a pass ends the streak");
        assert_eq!(attester.telemetry().unwrap()[0]["eligible"], true);
    }

    // REVIEW-FIXES-03 (Medium 2): after a long streak of refusals a route waited up to six hours even once its login
    // was fixed, and with QuotaDispatch got no job meanwhile. The wait now stops at an hour, and a changed login file
    // ends the streak: the route is attested again after the first wait.
    #[test]
    fn a_route_whose_login_file_changes_is_attested_again_after_the_first_wait() {
        let micro = Arc::new(Mutex::new(Err("auth.login_expired".to_string())));
        let tools = Arc::new(Mutex::new(BTreeMap::from([("make".to_string(), true)])));
        let (attester, probes, _) = shared_attester(micro.clone(), tools);
        let stamp = Arc::new(Mutex::new(Some("100:10".to_string())));
        let read = stamp.clone();
        let attester = attester.with_credential_stamps(Box::new(move |routes| {
            routes.iter().map(|_| read.lock().unwrap().clone()).collect()
        }));
        let n = || probes.load(Ordering::SeqCst);
        let wait = kordlet_exec::attest::FAILED_REATTEST_S;
        let mut at = 1_000;
        attester.check(at);
        for streak in [1, 2, 4] {
            at += streak * wait;
            attester.check(at);
        }
        assert_eq!(n(), 4);
        assert_eq!(attester.state().refusals.values().copied().collect::<Vec<_>>(), [4]);
        attester.check(at + wait);
        assert_eq!(n(), 4, "the longest wait, an hour, still holds");
        attester.check(at + kordlet_exec::attest::REFUSED_REATTEST_MAX_S);
        assert_eq!(n(), 5, "never more than an hour");
        at += kordlet_exec::attest::REFUSED_REATTEST_MAX_S;
        // The owner signs in again: the login file changes, and the route is attested after the first wait.
        *micro.lock().unwrap() = Ok(());
        *stamp.lock().unwrap() = Some("200:12".to_string());
        attester.check(at + wait);
        assert_eq!(n(), 6);
        assert_eq!(attester.telemetry().unwrap()[0]["eligible"], true);
    }

    // REVIEW-FIXES-03 (Medium 2): a probe that panicked counted as a refusal, so a broken probe doubled the route's wait
    // like a refused login. It now leaves the wait as it was.
    #[test]
    fn a_probe_that_panics_does_not_lengthen_the_routes_wait() {
        use kordlet_exec::attest::Route;
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let attester = RouteAttester::new(
            vec![Route {
                node: "worker-1".into(),
                account: "default".into(),
                provider: "alpha".into(),
                model: "default".into(),
                effort: "default".into(),
            }],
            Box::new(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                panic!("the probe broke");
            }),
        );
        attester.set_enabled(true);
        let wait = kordlet_exec::attest::FAILED_REATTEST_S;
        for k in 0..3 {
            attester.check(1_000 + k * wait);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3, "probed after the first wait each time");
        assert!(attester.state().refusals.is_empty());
        assert_eq!(attester.telemetry().unwrap()[0]["eligible"], false);
    }

    // REVIEW-FIXES-02: a route refused only for a missing tool is not probed on a timer: the tools are looked up every
    // ten minutes without probing, and the route is attested again once the tool is there.
    #[test]
    fn a_route_refused_only_for_a_tool_is_probed_again_once_the_tool_is_installed() {
        let micro = Arc::new(Mutex::new(Ok(())));
        let tools = Arc::new(Mutex::new(BTreeMap::from([("make".to_string(), false)])));
        let (attester, probes, lookups) = shared_attester(micro, tools.clone());
        let (n, looked) = (|| probes.load(Ordering::SeqCst), || lookups.load(Ordering::SeqCst));
        let wait = kordlet_exec::attest::FAILED_REATTEST_S;
        attester.check(1_000);
        assert_eq!((n(), looked()), (1, 0));
        assert_eq!(
            attester.telemetry().unwrap()[0]["project_missing_tools"],
            json!({"demo": ["make"]})
        );
        attester.check(1_000 + wait);
        assert_eq!((n(), looked()), (1, 1), "looked up, not probed");
        attester.check(1_000 + wait + 60);
        assert_eq!((n(), looked()), (1, 1), "not looked up again within the wait");
        attester.check(1_000 + 5 * 3600);
        assert_eq!((n(), looked()), (1, 2), "no timer probes it");
        tools.lock().unwrap().insert("make".into(), true);
        attester.check(1_000 + 5 * 3600 + wait);
        assert_eq!((n(), looked()), (2, 3), "the tool arrived: attested again");
        assert_eq!(attester.telemetry().unwrap()[0]["eligible"], true);
        assert!(attester.telemetry().unwrap()[0].get("project_missing_tools").is_none());
    }

    // The tools of the project profiles: a missing tool refuses the route for the projects whose commands start it,
    // and for those alone; the tools come from each enrolled project's trusted commands, not from paths into the
    // checkout or the tools the preflight selects.
    #[test]
    fn a_route_needs_the_tools_its_projects_commands_start() {
        let versions = Arc::new(Mutex::new(BTreeMap::new()));
        let required = BTreeMap::from([
            ("demo".to_string(), vec!["cargo".to_string(), "make".to_string()]),
            ("other".to_string(), vec!["cargo".to_string()]),
        ]);
        let tools = BTreeMap::from([("cargo".to_string(), true), ("make".to_string(), false)]);
        let (attester, _) = counted_attester(versions, required, tools);
        attester.set_enabled(true);
        attester.check(1_000);
        let t = attester.telemetry().unwrap();
        for route in t.as_array().unwrap() {
            assert_eq!(
                route["eligible"], true,
                "one project's missing tool does not refuse the route"
            );
            assert_eq!(route["reasons"], json!([]));
            assert_eq!(route["project_missing_tools"], json!({"demo": ["make"]}));
            assert_eq!(route["tools"], json!({"cargo": true, "make": false}));
        }

        let mut cfg = WorkerConfig::from_toml(
            "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
             state_dir = \"/s\"\nevidence_answers = true\n",
        )
        .unwrap();
        cfg.projects.insert(
            "demo".into(),
            json!({"path": "/srv/demo", "test_commands": [["cargo", "test"], ["./scripts/check.sh"], ["npm", "test"],
                ["python3", "-m", "pytest"], ["make", "lint"]], "evidence_commands": [["cargo", "clippy"]]}),
        );
        cfg.projects.insert(
            "other".into(),
            json!({"path": "/srv/other", "test_commands": [["/usr/bin/env", "true"], ["gradle.bat", "check"]]}),
        );
        assert_eq!(RouteAttester::tools_of(&cfg), ["cargo", "gradle", "make"]);
        cfg.projects.insert(
            "plain".into(),
            json!({"path": "/srv/plain", "test_commands": [["npm", "test"]]}),
        );
        assert_eq!(
            RouteAttester::project_tools_of(&cfg),
            BTreeMap::from([
                ("demo".to_string(), vec!["cargo".to_string(), "make".to_string()]),
                ("other".to_string(), vec!["gradle".to_string()]),
            ]),
            "each project needs its own commands' tools; one that needs none is left out"
        );
    }

    // The failure of a job that makes its route due again: an agent's auth, model or runtime failure, or a process
    // that could not start; never a success, a stage that ran no agent or a failure of the project's code.
    #[test]
    fn a_job_fails_for_its_route_only_with_an_auth_model_or_environment_failure_of_its_agent() {
        let result = |ok: bool, error: Option<&str>, data: Value| {
            let mut r = JobResult {
                ok,
                summary: String::new(),
                extra: Map::new(),
            };
            if let Some(e) = error {
                r.extra.insert("error".into(), json!(e));
            }
            r.extra.insert("data".into(), data);
            r
        };
        let failure = |category: &str, reason: &str| json!({"harness": "claude", "failure": {"category": category, "reason": reason}});
        assert_eq!(
            route_failure(&result(
                false,
                Some("authentication"),
                failure("authentication", "authentication")
            )),
            Some(("claude".into(), "auth.authentication".into()))
        );
        assert_eq!(
            route_failure(&result(
                false,
                Some("model_unavailable"),
                failure("model", "model_unavailable")
            )),
            Some(("claude".into(), "model.model_unavailable".into()))
        );
        assert_eq!(
            route_failure(&result(false, Some("tool_missing"), failure("runtime", "tool_missing"))),
            Some(("claude".into(), "env.tool_missing".into()))
        );
        assert_eq!(
            route_failure(&result(
                false,
                Some("process_start_failed"),
                json!({"harness": "codex", "failure": null})
            )),
            Some(("codex".into(), "env.process_start_failed".into()))
        );
        // A diagnosed failure carries a category and a message but no reason: the error names it.
        assert_eq!(
            route_failure(&result(
                false,
                Some("agent_failed"),
                json!({"harness": "claude", "failure": {"category": "authentication", "message": "log in again"}})
            )),
            Some(("claude".into(), "auth.agent_failed".into()))
        );
        assert_eq!(
            route_failure(&result(true, None, failure("authentication", "authentication"))),
            None
        );
        assert_eq!(
            route_failure(&result(false, Some("quota"), failure("quota", "quota"))),
            None
        );
        assert_eq!(
            route_failure(&result(false, Some("tests_failed"), failure("code", "tests_failed"))),
            None
        );
        assert_eq!(
            route_failure(&result(false, Some("process_start_failed"), json!({"commands": []}))),
            None,
            "a command stage ran no agent"
        );
    }

    // The driver's own check through the system drivers: a CLI that answers its version attests with it, an
    // enrollment the drivers cannot build is the environment's failure. The fake CLI is named by its path.
    #[cfg(unix)]
    #[test]
    fn the_drivers_own_check_reads_the_clis_version_and_spends_no_model_call() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("fake-cli");
        let calls = dir.path().join("calls");
        std::fs::write(
            &cli,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\necho '3.4.5 (fake)'\n", calls.display()),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let drivers = crate::execute::agent::SystemDrivers {
            helper: dir.path().join("no-helper"),
            broker: None,
        };
        let grant = kordlet_testkit::sut::test_grant();
        let settings = json!({"binary": cli.to_str().unwrap()});
        for provider in ["claude", "codex"] {
            let a = driver_attest(&drivers, provider, &settings, &grant).unwrap();
            assert_eq!(a.cli_version.as_deref(), Some("3.4.5 (fake)"), "{provider}");
        }
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "--version\n--version\n",
            "the version only, never a session"
        );
        assert_eq!(
            driver_attest(&drivers, "gemini", &settings, &grant).unwrap_err(),
            "env.preflight_failed"
        );
    }

    // The attestation runs both canaries at start and again once a day, off the beat's thread; it sends the canary's
    // time only for a pass, egress enforcement as found, its uid, and the dedicated user as asked for every beat.
    #[test]
    fn the_replay_attestation_runs_its_canaries_daily_and_reports_a_pass_only() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let passing = Arc::new(AtomicBool::new(true));
        let dedicated = Arc::new(AtomicBool::new(false));
        let attester = {
            let (runs, passing, dedicated) = (runs.clone(), passing.clone(), dedicated.clone());
            ReplayAttester::new(
                Box::new(move || dedicated.load(Ordering::SeqCst)),
                Box::new(move |now| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    crate::canary::CanaryResult {
                        passed: passing.load(Ordering::SeqCst),
                        at_us: now,
                        failed: None,
                    }
                }),
                Box::new(|| true),
            )
        };
        let silent = attester.telemetry();
        assert_eq!(silent["canary_at_us"], Value::Null, "never ran");
        assert_eq!(silent["egress_enforced"], false);
        attester.refresh(1_000);
        let t = attester.telemetry();
        assert_eq!(
            t,
            json!({"os": std::env::consts::OS, "egress_enforced": true, "canary_at_us": 1_000,
                "dedicated_user": false, "uid": kordlet_proc::peer::current_uid()})
        );
        dedicated.store(true, Ordering::SeqCst);
        assert_eq!(
            attester.telemetry()["dedicated_user"],
            true,
            "asked again for every beat"
        );
        attester.refresh_if_due(1_000 + ATTEST_EVERY_US - 1);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "not due yet");
        passing.store(false, Ordering::SeqCst);
        attester.refresh_if_due(1_000 + ATTEST_EVERY_US);
        assert!(wait_until(10, || runs.load(Ordering::SeqCst) == 2));
        assert!(
            wait_until(10, || attester.telemetry()["canary_at_us"].is_null()),
            "a failed canary is not sent"
        );
    }

    /// Advances the manual clock instead of sleeping.
    pub struct ManualWaiter(pub Arc<ManualClock>);

    /// A [`ManualWaiter`] that never moves the clock past `cap` (unix microseconds): at the cap a wait only yields, so
    /// the clock stands still until the test raises the cap. Every waiting thread moves the shared clock, so without
    /// a cap a loaded machine can let it run days ahead between two looks of the test (offers and leases then lapse
    /// on their own); with one, the test decides how much time passes.
    pub struct CappedWaiter {
        pub clock: Arc<ManualClock>,
        pub cap: Arc<std::sync::atomic::AtomicI64>,
    }

    impl CappedWaiter {
        /// Lets the clock run `secs` further than the cap allows now.
        pub fn allow(cap: &std::sync::atomic::AtomicI64, secs: i64) {
            cap.fetch_add(secs * 1_000_000, Ordering::SeqCst);
        }
    }

    impl Waiter for CappedWaiter {
        fn wait(&self, d: Duration, wake: &dyn Fn() -> bool) {
            if wake() {
                return;
            }
            let step = i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
            let cap = self.cap.load(Ordering::SeqCst);
            let before = self
                .clock
                .0
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |t| {
                    Some(t.saturating_add(step).min(cap).max(t))
                })
                .unwrap_or(cap);
            if before.saturating_add(step) > cap {
                // Held at the cap: park briefly instead of spinning, so the threads waiting for the test to let time
                // run on do not take the processor from the threads that have work to do.
                std::thread::park_timeout(Duration::from_millis(5));
            } else {
                std::thread::yield_now();
            }
        }
    }

    /// The time of a test whose worker runs on its own threads while the test watches it from outside: a manual clock
    /// that the worker's waits move only up to a cap ([`CappedWaiter`]), and that runs on a second at a time only while
    /// the test waits for something ([`Paced::wait_until`]) and only once the worker's waits have caught up with the
    /// cap. With a plain [`ManualWaiter`] every waiting thread moves the clock as fast as it is scheduled, so on a loaded
    /// machine the clock ran days ahead between two looks of the test and offers and leases lapsed on their own; here
    /// it moves at most a second per millisecond of the test's waiting, and never further than the worker waited.
    #[derive(Clone)]
    pub struct Paced {
        pub clock: Arc<ManualClock>,
        pub cap: Arc<std::sync::atomic::AtomicI64>,
    }

    impl Paced {
        /// A clock at `secs`, held there until the test waits.
        pub fn at_secs(secs: i64) -> Paced {
            Paced {
                clock: ManualClock::at_secs(secs),
                cap: Arc::new(std::sync::atomic::AtomicI64::new(secs * 1_000_000)),
            }
        }

        /// The waiter the worker under test runs with.
        pub fn waiter(&self) -> Arc<CappedWaiter> {
            Arc::new(CappedWaiter {
                clock: self.clock.clone(),
                cap: self.cap.clone(),
            })
        }

        /// Waits up to `secs` of real time for `cond`; answers whether it held. While it waits, each time the worker's
        /// waits have brought the clock to the cap, the cap moves a second on.
        pub fn wait_until(&self, secs: u64, cond: impl Fn() -> bool) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(secs);
            while !cond() {
                if std::time::Instant::now() > deadline {
                    return false;
                }
                if self.clock.0.load(Ordering::SeqCst) >= self.cap.load(Ordering::SeqCst) {
                    CappedWaiter::allow(&self.cap, 1);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            true
        }
    }

    impl Waiter for ManualWaiter {
        fn wait(&self, d: Duration, wake: &dyn Fn() -> bool) {
            if !wake() {
                self.0.advance(d);
                std::thread::yield_now();
            }
        }
    }

    /// A stub runner: returns its result, or waits for cancellation when `until_cancelled` is set.
    pub struct Stub {
        pub result: JobResult,
        pub ran: Arc<AtomicUsize>,
        pub emit: Vec<(String, Value)>,
    }

    impl JobRunner for Stub {
        fn execute(&mut self, _job: Job, ctx: JobCtx) -> JobResult {
            self.ran.fetch_add(1, Ordering::SeqCst);
            for (k, v) in &self.emit {
                ctx.emit(k, v.clone());
            }
            self.result.clone()
        }
    }

    pub fn stub(ok: bool) -> (Box<Stub>, Arc<AtomicUsize>) {
        let ran = Arc::new(AtomicUsize::new(0));
        let result = JobResult {
            ok,
            summary: "done".into(),
            extra: Map::new(),
        };
        (
            Box::new(Stub {
                result,
                ran: ran.clone(),
                emit: Vec::new(),
            }),
            ran,
        )
    }

    pub fn config(dir: &std::path::Path) -> WorkerConfig {
        WorkerConfig::from_v1_json(
            &json!({
                "id": "worker-1", "machine": "host-a", "controller": "http://127.0.0.1:9",
                "token_file": dir.join("token"), "state_dir": dir.join("state"),
                "projects": {"demo": {"root": "/src/demo"}},
            })
            .to_string(),
        )
        .unwrap()
    }

    pub fn deps(
        fake: &Arc<FakeController>,
        clock: &Arc<ManualClock>,
        runner: Box<dyn JobRunner + Send>,
        once: bool,
    ) -> Deps {
        Deps {
            client: V1Client::new(fake.clone(), "worker-1"),
            clock: clock.clone(),
            waiter: Arc::new(ManualWaiter(clock.clone())),
            runtime: runtime().handle().clone(),
            runner,
            interactive_runner: None,
            stop: Arc::new(AtomicBool::new(false)),
            disk_ok: Arc::new(|| true),
            heartbeat_fields: Arc::new(Map::new),
            computer_use: None,
            register_body: json!({"id": "worker-1"}),
            secrets: vec!["secret-token-value".into()],
            once,
            // A test runs the worker on the same state again right after a run released it. A child that another
            // test of this process forked keeps a copy of the lock until it execs, which a loaded machine stretches
            // past the lock's 250 ms settle: the worker waits for it as long as it may (`MAX_WAIT`, 5 s).
            lock_wait: kordlet_proc::lock::MAX_WAIT,
            link: None,
        }
    }

    pub fn runtime() -> &'static tokio::runtime::Runtime {
        static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        RT.get_or_init(|| tokio::runtime::Builder::new_current_thread().build().unwrap())
    }

    /// A job context for a stage module's tests: a lease far in the future, events dropped, no steering.
    pub(crate) fn job_ctx() -> JobCtx {
        job_ctx_with(None)
    }

    /// [`job_ctx`] whose token deltas go to `deltas`.
    pub(crate) fn job_ctx_with(deltas: Option<Arc<DeltaFeed>>) -> JobCtx {
        let (events, _) = sync_channel(PROGRESS_QUEUE);
        JobCtx {
            runtime: runtime().handle().clone(),
            cancel: CancelSignal::new(
                Arc::new(kordlet_proc::clock::SystemClock),
                9.0e9,
                Arc::new(AtomicBool::new(false)),
            ),
            emitter: Emitter {
                transcript: Arc::new(TranscriptBuffer::default()),
                posting: Arc::new(AtomicBool::new(false)),
                events,
                deltas,
            },
            steering: None,
            run_mode: None,
        }
    }

    fn job(id: &str, stage: &str) -> Value {
        json!({"id": id, "stage": stage, "lease_token": "tok", "lease_until": 2_000_000.0})
    }

    #[test]
    fn a_claimed_job_runs_and_its_receipt_is_written_before_complete() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "implement")})));
        let receipt = dir.path().join("state/receipts/j1.json");
        let seen_receipt = Arc::new(AtomicBool::new(false));
        let flag = seen_receipt.clone();
        let path = receipt.clone();
        fake.script(move |p, _| {
            if p.ends_with("/complete") {
                flag.store(path.is_file(), Ordering::SeqCst);
            }
            None
        });
        let (runner, ran) = stub(true);
        let reason = run(&config(dir.path()), deps(&fake, &clock, runner, true));
        assert_eq!(reason, ExitReason::Once);
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert!(
            seen_receipt.load(Ordering::SeqCst),
            "the receipt existed when complete was posted"
        );
        assert!(!receipt.exists(), "an accepted receipt is removed");
        let complete = fake.bodies("/complete");
        assert_eq!(complete[0]["job_id"], "j1");
        assert_eq!(complete[0]["lease_token"], "tok");
        assert_eq!(complete[0]["result"]["ok"], true);
        let paths = fake.paths();
        assert_eq!(paths[0], "/api/v1/workers/register");
        assert!(
            paths.iter().position(|p| p.ends_with("/heartbeat")) < paths.iter().position(|p| p.ends_with("/claim"))
        );
    }

    #[test]
    fn a_failed_complete_is_reposted_from_the_receipt_on_the_next_loop() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "test")})));
        fake.answer("/complete", Err(ControllerError::transport()));
        let (runner, _) = stub(true);
        let reason = run(&config(dir.path()), deps(&fake, &clock, runner, true));
        assert_eq!(reason, ExitReason::Rejected(ControllerError::transport()));
        assert!(dir.path().join("state/receipts/j1.json").is_file());
        let (runner, ran) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0, "the job is not run again");
        assert_eq!(fake.bodies("/complete").len(), 2);
        assert!(!dir.path().join("state/receipts/j1.json").exists());
    }

    #[test]
    fn a_completion_whose_lease_is_gone_refuses_the_job_not_the_worker() {
        // The live case: the lease expired while the job ran and the step went on to a new attempt, so the
        // controller answers the late completion 403. The worker used to stop on it and its supervisor restarted it.
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "test")})));
        fake.answer(
            "/complete",
            Err(ControllerError::rejected(403, "Job lease does not belong to worker")),
        );
        fake.answer(
            "/complete",
            Err(ControllerError::rejected(409, "Job is no longer running")),
        );
        let (runner, ran) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert!(
            dir.path().join("state/receipts/j1.json").is_file(),
            "the receipt is kept"
        );
        // The next round's flush posts it once more and sets it aside for inspection.
        let (runner, ran) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0, "the job is not run again");
        assert_eq!(fake.bodies("/complete").len(), 2);
        assert!(!dir.path().join("state/receipts/j1.json").exists());
        let rejected = std::fs::read_dir(dir.path().join("state/receipts/rejected"))
            .unwrap()
            .count();
        assert_eq!(rejected, 1, "the refused receipt is retained for inspection");
    }

    #[test]
    fn revoked_credentials_stop_the_worker_before_its_refused_receipt_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "test")})));
        fake.answer(
            "/complete",
            Err(ControllerError::rejected(403, "Invalid worker credential")),
        );
        let (runner, _) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        // The next round: the controller refuses the worker itself, at its heartbeat, before any receipt is posted.
        let fake = FakeController::new();
        fake.answer("/register", Ok(json!({"ok": true})));
        fake.answer(
            "/heartbeat",
            Err(ControllerError::rejected(403, "Invalid worker credential")),
        );
        let (runner, _) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Rejected(ControllerError::rejected(403, "Invalid worker credential"))
        );
        assert!(fake.bodies("/complete").is_empty(), "no receipt was posted");
        assert!(
            dir.path().join("state/receipts/j1.json").is_file(),
            "the receipt is kept"
        );
        assert!(!dir.path().join("state/receipts/rejected").exists());
    }

    #[test]
    fn a_heartbeat_refused_for_its_observations_still_lets_the_receipts_out() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "test")})));
        fake.answer("/complete", Err(ControllerError::transport()));
        let (runner, _) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Rejected(ControllerError::transport())
        );
        assert!(dir.path().join("state/receipts/j1.json").is_file());
        // The controller refuses the heartbeat's observations (400), which the worker backs off from: the waiting
        // receipt is posted all the same.
        let fake = FakeController::new();
        fake.answer("/register", Ok(json!({"ok": true})));
        fake.answer(
            "/heartbeat",
            Err(ControllerError::rejected(400, "Invalid account observations")),
        );
        let (runner, _) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Rejected(ControllerError::rejected(400, "Invalid account observations"))
        );
        assert_eq!(fake.bodies("/complete").len(), 1, "the receipt was posted");
        assert!(!dir.path().join("state/receipts/j1.json").exists());
    }

    #[test]
    fn a_heartbeat_that_advertises_another_release_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/heartbeat", Ok(json!({"release": "f".repeat(64)})));
        fake.answer("/claim", Ok(json!({"job": job("j1", "implement")})));
        let (runner, ran) = stub(true);
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1, "the worker kept working");
        assert!(
            !fake.paths().iter().any(|p| p.starts_with("/api/v1/release")),
            "no release was fetched"
        );
    }

    #[test]
    fn revoked_credentials_stop_the_worker_and_a_conflict_backs_off() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/heartbeat", Err(ControllerError::rejected(409, "")));
        fake.answer("/heartbeat", Err(ControllerError::rejected(403, "")));
        let (runner, _) = stub(true);
        let start = clock.now();
        let reason = run(&config(dir.path()), deps(&fake, &clock, runner, false));
        assert_eq!(reason, ExitReason::Rejected(ControllerError::rejected(403, "")));
        // 409: ten poll intervals of 3 s (30 s), then the ordinary 3 s.
        assert_eq!(clock.now().0 - start.0, 33_000_000);
    }

    #[test]
    fn no_job_is_claimed_while_the_disk_check_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        let (runner, _) = stub(true);
        let mut d = deps(&fake, &clock, runner, true);
        d.disk_ok = Arc::new(|| false);
        assert_eq!(run(&config(dir.path()), d), ExitReason::Once);
        assert!(!fake.paths().iter().any(|p| p.ends_with("/claim")));
    }

    #[test]
    fn a_second_process_on_the_same_state_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let state = cfg.prepare_state_dir().unwrap();
        let _held = StateLock::acquire(&state).unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        let (runner, _) = stub(true);
        let mut d = deps(&fake, &clock, runner, true);
        d.lock_wait = Duration::ZERO;
        assert!(matches!(run(&cfg, d), ExitReason::StateLocked(_)));
        assert!(fake.paths().is_empty(), "nothing was registered");
    }

    #[test]
    fn a_stage_that_cannot_be_steered_answers_steers_with_a_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        let cfg = config(dir.path());
        let state_dir = cfg.prepare_state_dir().unwrap();
        let sup = Supervisor {
            client: V1Client::new(fake.clone(), "worker-1"),
            clock: clock.clone(),
            waiter: Arc::new(ManualWaiter(clock.clone())),
            runtime: runtime().handle().clone(),
            receipts: Arc::new(Receipts::open(&state_dir).unwrap()),
            stop: Arc::new(AtomicBool::new(false)),
            heartbeat_fields: Arc::new(Map::new),
            computer_use: None,
            secrets: vec![],
        };
        let j = Job::from_claim(job("j1", "test")).unwrap();
        let state = JobState::new(&sup, &j);
        fake.answer("/heartbeat", Ok(json!({"steer": [{"id": "s1", "text": "do more"}]})));
        state.beat();
        state.refuse_steers(0, state.refusal.clone().as_deref());
        state.flush(true);
        let posted = fake.bodies("/transcript");
        assert_eq!(
            posted[0]["entries"][0]["text"],
            "Steering unavailable: trusted command stages cannot be steered"
        );
        // A lost post is requeued and sent with the next flush.
        fake.answer("/transcript", Err(ControllerError::transport()));
        state.transcript.add(json!({"id": "r", "kind": "assistant"}));
        state.flush(true);
        state.flush(true);
        assert_eq!(fake.bodies("/transcript").last().unwrap()["entries"][0]["id"], "r");
        // A 409 on the transcript route stops posting for this lease.
        fake.answer("/transcript", Err(ControllerError::rejected(409, "")));
        state.transcript.add(json!({"id": "a", "kind": "assistant"}));
        state.flush(true);
        state.transcript.add(json!({"id": "b", "kind": "assistant"}));
        state.flush(true);
        assert_eq!(fake.bodies("/transcript").len(), 4);
    }

    #[test]
    fn transcript_entries_of_a_job_reach_the_controller() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": job("j1", "implement")})));
        let (mut runner, _) = stub(true);
        runner.emit = vec![
            (
                "transcript".into(),
                json!({"id": "t1", "kind": "assistant", "text": "hello"}),
            ),
            ("progress".into(), json!({"step": 1})),
        ];
        assert_eq!(
            run(&config(dir.path()), deps(&fake, &clock, runner, true)),
            ExitReason::Once
        );
        let posted: Vec<Value> = fake.bodies("/transcript");
        let last = posted.last().unwrap();
        assert_eq!(last["entries"][0]["id"], "t1");
        assert_eq!(last["job_id"], "j1");
    }

    /// Holds every job it runs until the gate opens, counting how many run at once and how many were cancelled.
    #[derive(Clone, Default)]
    struct Gate {
        running: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
        open: Arc<AtomicBool>,
        cancelled: Arc<AtomicUsize>,
        ran: Arc<Mutex<Vec<String>>>,
        /// Jobs that started with a partition grace or a suspension past their deadline.
        held_past_deadline: Arc<AtomicUsize>,
    }

    impl JobRunner for Gate {
        fn execute(&mut self, job: Job, ctx: JobCtx) -> JobResult {
            if ctx.cancel.holds() {
                self.held_past_deadline.fetch_add(1, Ordering::SeqCst);
            }
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            self.ran.lock().unwrap().push(job.id.clone());
            ctx.emit("progress", json!({"job": job.id}));
            ctx.emit(
                "transcript",
                json!({"id": format!("t-{}", job.id), "kind": "assistant"}),
            );
            // Dropped unless the job's claim asked for token deltas.
            ctx.emit("delta", json!({"item_id": format!("m-{}", job.id), "text": "Hello "}));
            wait_until(20, || self.open.load(Ordering::SeqCst) || ctx.cancelled());
            if ctx.cancelled() {
                self.cancelled.fetch_add(1, Ordering::SeqCst);
            }
            self.running.fetch_sub(1, Ordering::SeqCst);
            JobResult {
                ok: true,
                summary: "done".into(),
                extra: Map::new(),
            }
        }
    }

    /// Waits up to `secs` of real time for `cond`; answers whether it held.
    fn wait_until(secs: u64, cond: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while !cond() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn far_job(id: &str) -> Value {
        // A deadline far beyond the manual clock, which every waiting thread moves.
        json!({"id": id, "stage": "implement", "lease_token": format!("tok-{id}"), "lease_until": 9.0e9})
    }

    /// The time of a linked worker's test: the clock starts at 1,000,000 s and runs only while the test waits.
    fn linked_time() -> Paced {
        Paced::at_secs(1_000_000)
    }

    /// A worker with link v2 and `slots` runners against `net` (link v2) and `fake` (v1), running on its own thread
    /// on `time`.
    fn linked_worker(
        dir: &std::path::Path,
        fake: &Arc<FakeController>,
        net: &Arc<crate::link::fake::FakeLink>,
        gate: &Gate,
        slots: usize,
        time: &Paced,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<ExitReason>) {
        linked_worker_sharing(dir, fake, net, gate, slots, Arc::new(AtomicUsize::new(1)), time)
    }

    /// [`linked_worker`] with a machine governor, on the paced clock `time`.
    fn governed_worker(
        dir: &std::path::Path,
        fake: &Arc<FakeController>,
        net: &Arc<crate::link::fake::FakeLink>,
        gate: &Gate,
        machine: Arc<crate::governor::Machine>,
        time: &Paced,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<ExitReason>) {
        let mut d = deps(fake, &time.clock, Box::new(gate.clone()), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.join("spool"), 1).unwrap().in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: Vec::new(),
            health: None,
            replay: None,
            routes: None,
            computer_use: None,
            registered_capacity: Arc::new(AtomicUsize::new(1)),
            machine: Some(machine),
            screen: None,
        });
        let stop = d.stop.clone();
        let cfg = config(dir);
        (stop, std::thread::spawn(move || run(&cfg, d)))
    }

    // SCREEN-GUARD-01: every beat says what the screen guard sees, and the owner's lend and idle threshold the worker
    // reads after it reach the guard the job host asks for the screen.
    #[test]
    fn the_beats_report_the_screen_and_bring_the_owners_lend() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        let owner = Arc::new(crate::governor::screen_testing::FakePresence::idle(
            Duration::from_secs(30),
        ));
        let guard = Arc::new(crate::governor::ScreenGuard::new(
            dir.path(),
            crate::governor::MAIN_DISPLAY,
            owner.clone(),
            Arc::new(kordlet_proc::clock::SystemClock),
        ));
        let gate = Gate::default();
        let time = Paced::at_secs(1_000_000);
        let mut d = deps(&fake, &time.clock, Box::new(gate.clone()), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.path().join("spool"), 1)
            .unwrap()
            .in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: Vec::new(),
            health: None,
            replay: None,
            routes: None,
            computer_use: None,
            registered_capacity: Arc::new(AtomicUsize::new(1)),
            machine: None,
            screen: Some(guard.clone()),
        });
        let stop = d.stop.clone();
        let cfg = config(dir.path());
        let worker = std::thread::spawn(move || run(&cfg, d));
        let screen_beat = |state: &str| {
            net.bodies("/beat").iter().any(|b| {
                let s = &b["telemetry"]["screen"];
                s["state"] == state && s["display"] == "main" && s["threshold_s"] == 600
            })
        };
        assert!(
            time.wait_until(10, || screen_beat("owner_active")),
            "{:?}",
            net.bodies("/beat")
        );
        *net.screen.lock().unwrap() = Some(json!({"idle_threshold_s": 900, "lent": true, "lent_until": null}));
        assert!(
            time.wait_until(10, || guard.policy().lend
                == Some(crate::governor::Lend::UntilTakenBack)),
            "the lend reached the guard"
        );
        assert_eq!(guard.policy().idle_threshold, Duration::from_secs(900));
        assert!(
            time.wait_until(10, || screen_beat_lent(&net)),
            "the next beats say it is lent and free"
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    }

    fn screen_beat_lent(net: &crate::link::fake::FakeLink) -> bool {
        net.bodies("/beat").iter().any(|b| {
            let s = &b["telemetry"]["screen"];
            s["state"] == "free" && s["lent"] == true && s["threshold_s"] == 900
        })
    }

    /// [`linked_worker`], sharing `registered` as the worker's registered capacity.
    fn linked_worker_sharing(
        dir: &std::path::Path,
        fake: &Arc<FakeController>,
        net: &Arc<crate::link::fake::FakeLink>,
        gate: &Gate,
        slots: usize,
        registered: Arc<AtomicUsize>,
        time: &Paced,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<ExitReason>) {
        let mut d = deps(fake, &time.clock, Box::new(gate.clone()), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.join("spool"), 1).unwrap().in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: (1..slots)
                .map(|_| Box::new(gate.clone()) as Box<dyn JobRunner + Send>)
                .collect(),
            health: None,
            replay: None,
            routes: None,
            computer_use: None,
            registered_capacity: registered,
            machine: None,
            screen: None,
        });
        let stop = d.stop.clone();
        let cfg = config(dir);
        (stop, std::thread::spawn(move || run(&cfg, d)))
    }

    /// A fake node's health addresses: each answers as set; every address asked is recorded.
    struct Health {
        answers: BTreeMap<String, Result<kordlet_targets::deploy::HealthReply, kordlet_targets::deploy::ProbeError>>,
        asked: Mutex<Vec<String>>,
    }

    impl kordlet_targets::deploy::HealthGet for Health {
        fn get(&self, url: &str) -> Result<kordlet_targets::deploy::HealthReply, kordlet_targets::deploy::ProbeError> {
            self.asked.lock().unwrap().push(url.to_string());
            self.answers
                .get(url)
                .cloned()
                .unwrap_or(Err(kordlet_targets::deploy::ProbeError::Failed))
        }
    }

    // A `probe` frame is answered from this node: a 403 with its status and a refused connection as unreachable,
    // each as a `probe_result` frame. A probe naming another node, an address this node does not enroll, or one
    // whose probe runs from the controller is refused without a request.
    #[test]
    fn a_probe_frame_is_answered_from_this_node_and_a_403_or_a_refusal_is_reported_as_such() {
        use kordlet_targets::deploy::{HealthReply, ProbeError};
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        let (edge, refused, ctl, stranger) = (
            "https://edge.example.com/health",
            "https://refused.example.com/health",
            "https://ctl.example.com/health",
            "https://stranger.example.com/health",
        );
        let health = Arc::new(Health {
            answers: [
                (
                    edge.to_string(),
                    Ok(HealthReply {
                        status: 403,
                        body: b"Forbidden".to_vec(),
                    }),
                ),
                (refused.to_string(), Err(ProbeError::Refused)),
            ]
            .into_iter()
            .collect(),
            asked: Mutex::new(Vec::new()),
        });
        let probe = |id: &str, url: &str, from: &str| {
            json!({"probe_id": id, "effect_id": format!("effect-{id}"), "from": from,
                "expect": {"kind": "health", "url": url, "revision": "b".repeat(40), "previous": null}})
        };
        net.queue("probe", probe("p1", edge, "node:worker-1"));
        net.queue("probe", probe("p2", refused, "node:worker-1"));
        net.queue("probe", probe("p3", stranger, "node:worker-1"));
        net.queue("probe", probe("p4", edge, "node:worker-2"));
        net.queue("probe", probe("p5", ctl, "node:worker-1"));
        let time = linked_time();
        let gate = Gate::default();
        let mut d = deps(&fake, &time.clock, Box::new(gate.clone()), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.path().join("spool"), 1)
            .unwrap()
            .in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: Vec::new(),
            health: Some(health.clone()),
            replay: None,
            routes: None,
            computer_use: None,
            registered_capacity: Arc::new(AtomicUsize::new(1)),
            machine: None,
            screen: None,
        });
        let stop = d.stop.clone();
        let mut cfg = config(dir.path());
        cfg.projects.insert(
            "demo".into(),
            json!({"root": "/src/demo", "health_url": edge, "health_from": "node:worker-1", "environments": {
                "prod": {"health_url": refused, "health_from": "node:worker-1"},
                "ctl": {"health_url": ctl, "health_from": "controller"}}}),
        );
        let worker = std::thread::spawn(move || run(&cfg, d));
        let results = || -> Vec<Value> {
            net.bodies("/frames")
                .iter()
                .flat_map(|b| b["frames"].as_array().unwrap().clone())
                .filter(|f| f["kind"] == "probe_result")
                .map(|f| f["body"].clone())
                .collect()
        };
        assert!(time.wait_until(10, || results().len() == 5), "{:?}", results());
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        let by = |id: &str| results().into_iter().find(|r| r["probe_id"] == id).unwrap();
        assert_eq!(
            by("p1")["observation"],
            json!({"kind": "health", "status": 403, "revision": null})
        );
        assert_eq!(by("p1")["effect_id"], "effect-p1");
        assert_eq!(by("p2")["observation"]["kind"], "unreachable");
        assert!(by("p3")["refused"].as_str().unwrap().contains("does not enroll"));
        assert!(by("p4")["refused"].as_str().unwrap().contains("another node"));
        assert!(
            by("p5")["refused"].as_str().unwrap().contains("does not enroll"),
            "the controller's own probe"
        );
        let mut asked = health.asked.lock().unwrap().clone();
        asked.sort();
        assert_eq!(
            asked,
            [edge, refused],
            "only the enrolled addresses of this node were asked"
        );
    }

    /// A runner whose agent on `alpha` fails because its login expired.
    struct ExpiredLogin;

    impl JobRunner for ExpiredLogin {
        fn execute(&mut self, _job: Job, _ctx: JobCtx) -> JobResult {
            let mut out = JobResult::failure("Agent failed (authentication): log in again", "authentication");
            out.extra.insert(
                "data".into(),
                json!({"harness": "alpha", "failure": {"category": "authentication", "reason": "authentication"}}),
            );
            out
        }
    }

    // P5-01 in the run loop: a link v2 job that asked for route attestations and failed for its route's login has
    // that route, and only that one, attested again on the next beat.
    #[test]
    fn over_link_v2_a_job_that_fails_for_its_login_has_its_route_attested_again() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        net.queue("offer", json!({"offer_id": "offer-0", "ttl_ms": u64::MAX}));
        let mut job = far_job("j1");
        job[ATTEST_ROUTES_KEY] = json!(true);
        fake.answer("/claim", Ok(json!({ "job": job })));
        let (attester, probed) =
            counted_attester(Arc::new(Mutex::new(BTreeMap::new())), BTreeMap::new(), BTreeMap::new());
        let time = linked_time();
        let mut d = deps(&fake, &time.clock, Box::new(ExpiredLogin), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.path().join("spool"), 1)
            .unwrap()
            .in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: Vec::new(),
            health: None,
            replay: None,
            routes: Some(attester.clone()),
            computer_use: None,
            registered_capacity: Arc::new(AtomicUsize::new(1)),
            machine: None,
            screen: None,
        });
        let stop = d.stop.clone();
        let cfg = config(dir.path());
        let worker = std::thread::spawn(move || run(&cfg, d));
        // The finished job's failure is noted for its route; the next check after it probes `alpha` (alone, or with
        // `beta` when the manual clock reached the idle bound first) and clears it.
        assert!(
            time.wait_until(10, || attester.failures_noted() == 1),
            "{:?}",
            probed.lock().unwrap()
        );
        assert!(time.wait_until(10, || attester.state().failures.is_empty() && !attester.state().running));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        assert_eq!(
            probed.lock().unwrap()[0],
            "alpha,beta",
            "every route on enabling, the failure's check perhaps with it"
        );
    }

    // P5-06: over link v2 a job whose claim asked for token deltas posts them, coalesced and ephemeral (never a
    // spooled frame), while it runs; a job that did not ask posts none.
    #[test]
    fn over_link_v2_only_a_job_that_asked_for_token_deltas_posts_them() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        for (n, id) in ["j1", "j2"].iter().enumerate() {
            net.queue(
                "offer",
                json!({"offer_id": format!("offer-{n}"), "ttl_ms": 1_000_000_000u64}),
            );
            let mut job = far_job(id);
            job[crate::execute::agent::TOKEN_DELTAS_KEY] = json!(*id == "j1");
            fake.answer("/claim", Ok(json!({ "job": job })));
        }
        let gate = Gate::default();
        let time = linked_time();
        let (stop, worker) = linked_worker(dir.path(), &fake, &net, &gate, 2, &time);
        assert!(time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 2));
        assert!(
            time.wait_until(10, || !net.bodies("/deltas").is_empty()),
            "the deltas leave while the job runs"
        );
        gate.open.store(true, Ordering::SeqCst);
        let completes = || {
            net.bodies("/frames")
                .iter()
                .flat_map(|b| b["frames"].as_array().unwrap().clone())
                .filter(|f| f["kind"] == "complete")
                .count()
                >= 2
        };
        assert!(time.wait_until(10, completes));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        let deltas: Vec<Value> = net
            .bodies("/deltas")
            .iter()
            .flat_map(|b| b["deltas"].as_array().unwrap().clone())
            .collect();
        assert_eq!(
            deltas,
            [json!({"step_id": "j1", "item_id": "m-j1", "text": "Hello "})],
            "j2 asked for none"
        );
        assert!(
            net.bodies("/deltas").iter().all(|b| b["lease_token"] == "tok-j1"),
            "each body names the attempt's lease"
        );
        let frames: Vec<Value> = net
            .bodies("/frames")
            .iter()
            .flat_map(|b| b["frames"].as_array().unwrap().clone())
            .collect();
        assert!(frames.iter().all(|f| f["kind"] != "delta"), "never a spooled frame");
    }

    // P4-10 `Slots`: with the controller's flag on, a governor that closed every batch class (low disk) takes no offer
    // and beats with no free slot and its reasons per class; reopened, it takes the next offer and keeps the machine
    // awake while the job runs. Before the controller said the flag was on, the governor did nothing. The clock runs
    // only as far as the test allows, a minute at a time (twelve beats), so no offer or lease lapses on a loaded
    // machine while the test looks elsewhere.
    #[test]
    fn a_closed_governor_takes_no_offer_and_the_machine_stays_awake_only_while_a_job_runs() {
        use crate::governor::{Gauges, Machine};
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        let gauges = Arc::new(Mutex::new(Gauges {
            free_disk_mib: 1_000,
            ..Gauges::calm()
        }));
        let awake = Arc::new(AtomicUsize::new(0));
        struct Held(Arc<AtomicUsize>);
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let machine = {
            let (gauges, awake) = (gauges.clone(), awake.clone());
            Arc::new(Machine::new(
                Box::new(move || *gauges.lock().unwrap()),
                Box::new(move || {
                    awake.fetch_add(1, Ordering::SeqCst);
                    Some(Box::new(Held(awake.clone())) as Box<dyn Send>)
                }),
            ))
        };
        let gate = Gate::default();
        // The clock moves only while the test waits and the worker's waits caught up with it ([`Paced`]): on a
        // loaded machine a minute let run at once could be used up by the worker's other waits before it beat twice.
        let time = Paced::at_secs(1_000_000);
        let wait_until = |secs: u64, cond: &dyn Fn() -> bool| time.wait_until(secs, cond);
        let (stop, worker) = governed_worker(dir.path(), &fake, &net, &gate, machine.clone(), &time);
        assert!(
            wait_until(10, &|| net.bodies("/beat").len() >= 2),
            "it beats with the flag off"
        );
        assert!(
            net.bodies("/beat")
                .iter()
                .all(|b| b["telemetry"].get("governor").is_none() && b["free_slots"] == 1),
            "off: no governor in the beats"
        );
        net.slots.store(true, Ordering::SeqCst);
        let closed_beat = || {
            net.bodies("/beat").iter().any(|b| {
                let g = &b["telemetry"]["governor"];
                g["closed"] == "capacity.disk_low"
                    && g["classes"]["landing"] == "capacity.disk_low"
                    && g["classes"].get("interactive").is_none()
                    && g["slots"]["interactive"] == 1
                    && g["sleep_watch"] == true
                    && b["free_slots"] == 0
            })
        };
        assert!(
            wait_until(10, &closed_beat),
            "on: the closed governor offers no free slot"
        );
        net.queue("offer", json!({"offer_id": "offer-0", "ttl_ms": 1_000_000_000u64}));
        fake.answer("/claim", Ok(json!({ "job": far_job("j1") })));
        let beats = net.bodies("/beat").len();
        assert!(
            wait_until(10, &|| net.bodies("/beat").len() >= beats + 2),
            "the worker went on beating past the offer"
        );
        assert!(
            !wait_until(1, &|| gate.running.load(Ordering::SeqCst) > 0),
            "no offer is taken while the governor is closed"
        );
        assert!(net.bodies("/accept").is_empty(), "the offer was not accepted");
        assert_eq!(awake.load(Ordering::SeqCst), 0, "no job held: the machine may sleep");
        // Reopened means a beat sent after the gauges calmed whose governor report closes nothing: a beat from before
        // the flag was on carries no governor at all and must not count, or the next offer could come down while the
        // governor is still closed and be dropped.
        let since = net.bodies("/beat").len();
        *gauges.lock().unwrap() = Gauges::calm();
        let reopened = || {
            net.bodies("/beat")[since..].iter().any(|b| {
                let g = &b["telemetry"]["governor"];
                g.is_object() && g["closed"].is_null() && b["free_slots"] == 1
            })
        };
        assert!(wait_until(10, &reopened), "reopened");
        net.queue("offer", json!({"offer_id": "offer-1", "ttl_ms": 1_000_000_000u64}));
        assert!(
            wait_until(10, &|| gate.running.load(Ordering::SeqCst) == 1),
            "the next offer is taken"
        );
        assert!(
            wait_until(10, &|| awake.load(Ordering::SeqCst) == 1),
            "held awake while the job runs"
        );
        gate.open.store(true, Ordering::SeqCst);
        assert!(
            wait_until(10, &|| awake.load(Ordering::SeqCst) == 0),
            "released after it"
        );
        assert!(machine.on());
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
    }

    // P5-06: a delta leaves within the coalescing window (under 100 ms on loopback, the best of up to five deliveries
    // on a loaded machine), what is left goes when the session is over, and a controller that refuses deltas stops them
    // for the job.
    #[test]
    fn deltas_leave_within_the_coalescing_window_and_a_refusal_stops_them() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        let spool = crate::spool::Spool::open(&dir.path().join("spool"), 1)
            .unwrap()
            .in_memory();
        let client = LinkClient::new("worker-1", net.clone(), spool);
        let feed = DeltaFeed::new("job-1", 1, "lease-token-0123456789");
        let closing = AtomicBool::new(false);
        // Nothing inside a scope may fail before `closing` is set: the delivery thread ends only on it, and a panic
        // there would leave the scope waiting for it for good. The checks run after the scope.
        let (arrived, latency, first) = std::thread::scope(|scope| {
            scope.spawn(|| deliver_deltas(&feed, &client, &closing));
            let began = std::time::Instant::now();
            feed.push("m:0", "Hel");
            feed.push("m:0", "lo ");
            let arrived = wait_until(5, || !net.bodies("/deltas").is_empty());
            let mut latency = began.elapsed();
            let first = net.bodies("/deltas").first().cloned();
            // A loaded machine (a Test step beside builds) can hold one delivery past the window. The window is met when
            // one of a few deliveries meets it; one that the code itself delays misses it every time.
            for n in 1..5 {
                if latency < Duration::from_millis(100) {
                    break;
                }
                let before = net.bodies("/deltas").len();
                let began = std::time::Instant::now();
                feed.push(&format!("m:{n}"), "again ");
                if wait_until(5, || net.bodies("/deltas").len() > before) {
                    latency = latency.min(began.elapsed());
                }
            }
            feed.push("m:0", "world ");
            closing.store(true, Ordering::SeqCst);
            feed.wake();
            (arrived, latency, first)
        });
        assert!(arrived);
        assert!(latency < Duration::from_millis(100), "{latency:?}");
        assert_eq!(
            first,
            Some(json!({"attempt": 1, "lease_token": "lease-token-0123456789",
                "deltas": [{"step_id": "job-1", "item_id": "m:0", "text": "Hello "}]}))
        );
        let last = net.bodies("/deltas").pop().unwrap();
        assert_eq!(last["deltas"][0]["text"], "world ", "what was left went at the end");

        net.gone.store(true, Ordering::SeqCst);
        let refused = DeltaFeed::new("job-2", 1, "lease-token-0123456789");
        refused.push("m:0", "x ");
        let open = AtomicBool::new(false);
        deliver_deltas(&refused, &client, &open);
        refused.push("m:0", "y ");
        assert_eq!(refused.take(true), None, "closed for the job");

        // Idle, the delivery thread is parked: it posts nothing and wakes for the end at once.
        net.gone.store(false, Ordering::SeqCst);
        let idle = DeltaFeed::new("job-3", 1, "lease-token-0123456789");
        let closing = AtomicBool::new(false);
        let before = net.log.lock().unwrap().len();
        let (posted_idle, woken_in) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| deliver_deltas(&idle, &client, &closing));
            std::thread::sleep(Duration::from_millis(200));
            let posted_idle = net.log.lock().unwrap().len();
            let began = std::time::Instant::now();
            closing.store(true, Ordering::SeqCst);
            idle.wake();
            worker.join().unwrap();
            (posted_idle, began.elapsed())
        });
        assert_eq!(posted_idle, before, "nothing posted while idle");
        assert!(woken_in < DELTA_PARK, "woken, not timed out");
    }

    fn held_in_beats(net: &crate::link::fake::FakeLink) -> usize {
        net.bodies("/beat")
            .iter()
            .map(|b| b["held"].as_array().map_or(0, Vec::len))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn over_link_v2_offers_start_jobs_side_by_side_and_one_beat_renews_them_all() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        for (n, id) in ["j1", "j2"].iter().enumerate() {
            net.queue(
                "offer",
                json!({"offer_id": format!("offer-{n}"), "ttl_ms": 1_000_000_000u64}),
            );
            fake.answer("/claim", Ok(json!({"job": far_job(id)})));
        }
        let gate = Gate::default();
        let time = linked_time();
        let (stop, worker) = linked_worker(dir.path(), &fake, &net, &gate, 2, &time);
        assert!(
            time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 2),
            "both offers run at once"
        );
        assert!(
            time.wait_until(10, || held_in_beats(&net) == 2),
            "one beat names both leases"
        );
        gate.open.store(true, Ordering::SeqCst);
        let completes = || {
            net.bodies("/frames")
                .iter()
                .flat_map(|b| b["frames"].as_array().unwrap().clone())
                .filter(|f| f["kind"] == "complete")
                .count()
                >= 2
        };
        assert!(
            time.wait_until(10, completes),
            "events, transcripts and completions arrive as frames"
        );
        assert!(time.wait_until(10, || held_in_beats_after_completion(&net)));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        assert_eq!(
            fake.bodies("/register")[0]["capacity"],
            2,
            "the real capacity is advertised"
        );
        assert!(fake.bodies("/complete").is_empty(), "nothing completed over v1");
        assert!(fake.bodies("/events").is_empty() && fake.bodies("/transcript").is_empty());
        let frames: Vec<Value> = net
            .bodies("/frames")
            .iter()
            .flat_map(|b| b["frames"].as_array().unwrap().clone())
            .collect();
        for job in ["j1", "j2"] {
            let kinds: Vec<&str> = frames
                .iter()
                .filter(|f| f["body"]["job_id"] == job)
                .map(|f| f["kind"].as_str().unwrap())
                .collect();
            assert_eq!(
                kinds.last(),
                Some(&"complete"),
                "{job}: the completion is the last frame"
            );
            assert!(
                kinds.contains(&"event") && kinds.contains(&"transcript"),
                "{job}: {kinds:?}"
            );
        }
        assert_eq!(gate.cancelled.load(Ordering::SeqCst), 0);
        // Every frame that left was acknowledged exactly once (the spool keeps a frame until then: its own tests).
        assert!(
            net.applied.lock().unwrap().values().all(|(_, n)| *n == 1),
            "no frame applied twice"
        );
    }

    #[test]
    fn a_failed_claim_in_a_batch_of_offers_loses_none_of_the_jobs_already_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        for n in 0..3 {
            net.queue(
                "offer",
                json!({"offer_id": format!("offer-{n}"), "ttl_ms": 1_000_000_000u64}),
            );
        }
        // The first claim gets j1, the second fails in transit; the third offer is dropped and offered again.
        fake.answer("/claim", Ok(json!({"job": far_job("j1")})));
        fake.answer("/claim", Err(ControllerError::transport()));
        fake.answer("/claim", Ok(json!({"job": far_job("j3")})));
        let gate = Gate::default();
        let time = linked_time();
        let (stop, worker) = linked_worker(dir.path(), &fake, &net, &gate, 3, &time);
        assert!(
            time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 1),
            "j1, claimed before the failure, runs"
        );
        net.queue("offer", json!({"offer_id": "offer-again", "ttl_ms": 1_000_000_000u64}));
        assert!(
            time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 2),
            "the offer the controller made again is claimed"
        );
        gate.open.store(true, Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        let mut ran = gate.ran.lock().unwrap().clone();
        ran.sort();
        assert_eq!(ran, vec!["j1".to_string(), "j3".to_string()]);
    }

    /// The last beat names no lease once every completion was acknowledged.
    fn held_in_beats_after_completion(net: &crate::link::fake::FakeLink) -> bool {
        net.bodies("/beat")
            .last()
            .is_some_and(|b| b["held"].as_array().is_some_and(Vec::is_empty))
            && net.bodies("/beat").len() > 2
    }

    #[test]
    fn handback_with_three_attempts_keeps_every_lease_on_v1_heartbeats_and_drains_to_one() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        for (n, id) in ["j1", "j2", "j3"].iter().enumerate() {
            net.queue(
                "offer",
                json!({"offer_id": format!("offer-{n}"), "ttl_ms": 1_000_000_000u64}),
            );
            fake.answer("/claim", Ok(json!({"job": far_job(id)})));
        }
        let gate = Gate::default();
        let shared = Arc::new(AtomicUsize::new(1));
        let time = linked_time();
        let (stop, worker) = linked_worker_sharing(dir.path(), &fake, &net, &gate, 3, shared.clone(), &time);
        assert!(
            time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 3),
            "three attempts held at once"
        );
        assert!(time.wait_until(10, || held_in_beats(&net) == 3));
        assert_eq!(
            shared.load(Ordering::SeqCst),
            3,
            "a later registration sends the link's capacity"
        );
        // The controller hands back to v1: every link route answers 404 from now on.
        net.gone.store(true, Ordering::SeqCst);
        let beaten = |job: &str| fake.bodies("/heartbeat").iter().any(|b| b["job_id"] == job);
        assert!(
            time.wait_until(10, || ["j1", "j2", "j3"].iter().all(|j| beaten(j))),
            "each held lease is renewed with its own v1 heartbeat"
        );
        assert!(time.wait_until(10, || fake.bodies("/register").len() == 2));
        let claims_before = fake.paths().iter().filter(|p| p.ends_with("/claim")).count();
        gate.open.store(true, Ordering::SeqCst);
        assert!(
            time.wait_until(10, || fake.bodies("/complete").len() == 3),
            "every attempt completes over v1"
        );
        let claimed_again = || fake.paths().iter().filter(|p| p.ends_with("/claim")).count() > claims_before;
        assert!(
            time.wait_until(10, claimed_again),
            "with nothing held it claims again, as a v1 worker"
        );
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);

        assert_eq!(
            shared.load(Ordering::SeqCst),
            1,
            "after the fallback a later registration sends capacity 1"
        );
        let registered = fake.bodies("/register");
        assert_eq!(
            (registered[0]["capacity"].clone(), registered[1]["capacity"].clone()),
            (json!(3), json!(1))
        );
        assert_eq!(gate.most.load(Ordering::SeqCst), 3);
        assert_eq!(
            gate.cancelled.load(Ordering::SeqCst),
            0,
            "no attempt was fenced or ran out of lease"
        );
        let mut ran = gate.ran.lock().unwrap().clone();
        ran.sort();
        assert_eq!(ran, ["j1", "j2", "j3"], "each attempt ran once");
        let mut completed: Vec<String> = fake
            .bodies("/complete")
            .iter()
            .map(|b| b["job_id"].as_str().unwrap().to_string())
            .collect();
        completed.sort();
        assert_eq!(completed, ["j1", "j2", "j3"], "each completed once");
        // No claim while any attempt was held: the first claim after the fallback follows the last completion.
        let paths = fake.paths();
        let fallback = paths.iter().rposition(|p| p.ends_with("/register")).unwrap();
        let last_complete = paths.iter().rposition(|p| p.ends_with("/complete")).unwrap();
        assert!(!paths[fallback..last_complete].iter().any(|p| p.ends_with("/claim")));
        assert_eq!(
            paths[..fallback].iter().filter(|p| p.ends_with("/claim")).count(),
            3,
            "one claim per offer"
        );
    }

    // ARCHITECTURE 11.5, "tell Rust workers to use the v1 protocol": a v1 controller knows only its own lease and
    // expires a job at its deadline. A job held over link v2 with a partition grace and a suspension limit keeps them
    // only until its first v1 heartbeat after the fallback: from then on it stops 10 s before the deadline that
    // heartbeat set, as a v1 worker, instead of working through its 20-minute grace while v1 hands the step to someone
    // else. A step v1 dispatches again still carries both fields (the mirror keeps them), and a job claimed over v1
    // never gets them.
    #[test]
    fn after_a_handback_a_job_keeps_v1s_lease_only_and_one_claimed_over_v1_never_has_a_grace() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        net.queue("offer", json!({"offer_id": "offer-0", "ttl_ms": 1_000_000_000u64}));
        let held = |id: &str, until: f64| {
            json!({"id": id, "stage": "implement", "lease_token": format!("tok-{id}"), "lease_until": until,
                PARTITION_GRACE_KEY: 1200, SUSPEND_LIMIT_KEY: 1800})
        };
        fake.answer("/claim", Ok(json!({"job": held("j1", 1_000_090.0)})));
        fake.answer("/claim", Ok(json!({"job": held("j2", 9.0e9)})));
        let time = linked_time();
        // The v1 controller renews j1 once, for 30 s; every later heartbeat of it is lost in transit.
        let renewed_until = Arc::new(std::sync::atomic::AtomicI64::new(0));
        {
            let (clock, renewed_until) = (time.clock.clone(), renewed_until.clone());
            fake.script(move |path, body| {
                if !path.ends_with("/heartbeat") || body.and_then(|b| b.get("job_id")) != Some(&json!("j1")) {
                    return None;
                }
                if renewed_until.load(Ordering::SeqCst) != 0 {
                    return Some(Err(ControllerError::transport()));
                }
                let until = clock.now().0 / 1_000_000 + 30;
                renewed_until.store(until, Ordering::SeqCst);
                Some(Ok(json!({"lease_until": until as f64})))
            });
        }
        let gate = Gate::default();
        let (stop, worker) = linked_worker(dir.path(), &fake, &net, &gate, 1, &time);
        assert!(time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 1));
        assert_eq!(
            gate.held_past_deadline.load(Ordering::SeqCst),
            1,
            "over link v2 the job keeps its grace and its suspension"
        );
        // The handback: every link route answers 404.
        net.gone.store(true, Ordering::SeqCst);
        assert!(
            time.wait_until(10, || gate.cancelled.load(Ordering::SeqCst) == 1),
            "the job stops at the v1 deadline"
        );
        let until = renewed_until.load(Ordering::SeqCst);
        assert!(until > 0, "it was renewed over v1 first");
        let now = time.clock.now().0 / 1_000_000;
        assert!(
            now < until + 60,
            "stopped at {now}, about 10 s before the v1 deadline {until}, not after a 1200 s grace"
        );
        // With j1 finished it claims over v1: the same fields, no hold.
        assert!(time.wait_until(10, || gate.running.load(Ordering::SeqCst) == 1
            && gate.ran.lock().unwrap().len() == 2));
        assert_eq!(
            gate.held_past_deadline.load(Ordering::SeqCst),
            1,
            "a job claimed over v1 keeps v1's lease"
        );
        gate.open.store(true, Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
        assert_eq!(*gate.ran.lock().unwrap(), ["j1", "j2"]);
    }

    // ---- COMPUTER-USE-01: the attester ----

    use kordlet_exec::probe::TokenFreeRun;
    use kordlet_types::link::ComputerUseLevel;

    /// Doubles for a [`ComputerUseAttester`]: the CLI's fingerprint per agent (set by the test), each agent's level
    /// results, and a log of every token-free and live check run.
    #[derive(Default)]
    struct CuRig {
        prints: Mutex<BTreeMap<String, String>>,
        failing: Mutex<BTreeMap<(String, ComputerUseLevel), String>>,
        live_failing: Mutex<BTreeMap<(String, ComputerUseLevel), String>>,
        log: Mutex<Vec<String>>,
    }

    fn cu_attester(
        rig: &Arc<CuRig>,
        harnesses: &[&str],
        store: Option<std::path::PathBuf>,
    ) -> Arc<ComputerUseAttester> {
        for h in harnesses {
            rig.prints
                .lock()
                .unwrap()
                .entry((*h).to_string())
                .or_insert_with(|| "v1".into());
        }
        let (check_rig, live_rig, print_rig) = (rig.clone(), rig.clone(), rig.clone());
        ComputerUseAttester::new(
            harnesses.iter().map(|h| (*h).to_string()).collect(),
            Box::new(move |h, now| {
                check_rig.log.lock().unwrap().push(format!("check:{h}@{now}"));
                let levels = [ComputerUseLevel::Desktop, ComputerUseLevel::Browser]
                    .into_iter()
                    .map(|l| {
                        let outcome = match check_rig.failing.lock().unwrap().get(&(h.to_string(), l)) {
                            Some(reason) => Err(reason.clone()),
                            None => Ok(()),
                        };
                        (l, outcome)
                    })
                    .collect();
                Some(TokenFreeRun {
                    at: now,
                    fingerprint: check_rig.prints.lock().unwrap()[h].clone(),
                    levels,
                })
            }),
            Some(Box::new(move |h, level| {
                live_rig
                    .log
                    .lock()
                    .unwrap()
                    .push(format!("live:{h}:{}", level.as_str()));
                match live_rig.live_failing.lock().unwrap().get(&(h.to_string(), level)) {
                    Some(reason) => Err(reason.clone()),
                    None => Ok(()),
                }
            })),
            Some(Box::new(move |h| print_rig.prints.lock().unwrap().get(h).cloned())),
            Box::new(OwnerRequestOnly),
            store,
        )
    }

    fn cu_entry(a: &ComputerUseAttester, h: &str, now: i64) -> Value {
        a.telemetry(now)[h].clone()
    }

    #[test]
    fn an_agent_is_reported_as_none_until_a_check_has_run_and_a_live_check_has_passed() {
        let rig = Arc::new(CuRig::default());
        let a = cu_attester(&rig, &["codex"], None);
        assert_eq!(
            cu_entry(&a, "codex", 100),
            json!({"level": "none", "verified_at": null, "checked_at": null, "reason": "Not checked yet"})
        );
        a.check(100);
        assert_eq!(
            cu_entry(&a, "codex", 101),
            json!({"level": "none", "verified_at": null, "checked_at": 100,
                   "reason": "The live check has not run yet; ask for Check again"})
        );
        assert_eq!(*rig.log.lock().unwrap(), ["check:codex@100"], "no live check unasked");
        assert_eq!(a.handled_revision(), 0);
    }

    #[test]
    fn the_owners_request_runs_the_live_check_once_and_is_handled_once() {
        let rig = Arc::new(CuRig::default());
        let a = cu_attester(&rig, &["codex"], None);
        a.check(100);
        a.note_request(3);
        {
            let s = a.state();
            assert!(a.is_due(&s, 101));
        }
        a.check(101);
        assert_eq!(a.handled_revision(), 3);
        assert_eq!(
            cu_entry(&a, "codex", 102),
            json!({"level": "desktop", "verified_at": 101, "checked_at": 101, "reason": null})
        );
        let live = |r: &CuRig| r.log.lock().unwrap().iter().filter(|l| l.starts_with("live:")).count();
        assert_eq!(live(&rig), 2, "desktop and browser");
        // The same revision again, and an older one, ask for nothing; a newer one does.
        a.note_request(3);
        a.note_request(2);
        assert!(!a.is_due(&a.state(), 102));
        a.note_request(4);
        a.check(103);
        assert_eq!((a.handled_revision(), live(&rig)), (4, 4));
    }

    #[test]
    fn a_failed_live_check_or_a_failed_token_free_part_gives_none_with_its_reason() {
        let rig = Arc::new(CuRig::default());
        rig.live_failing.lock().unwrap().insert(
            ("codex".into(), ComputerUseLevel::Desktop),
            "The live check's screenshot is blank".into(),
        );
        for level in [ComputerUseLevel::Desktop, ComputerUseLevel::Browser] {
            rig.failing
                .lock()
                .unwrap()
                .insert(("claude".into(), level), "Chrome extension not installed".into());
        }
        let a = cu_attester(&rig, &["claude", "codex"], None);
        a.note_request(1);
        a.check(100);
        let codex = cu_entry(&a, "codex", 101);
        assert_eq!(
            (codex["level"].as_str(), codex["reason"].as_str()),
            (Some("browser"), Some("The live check's screenshot is blank"))
        );
        let claude = cu_entry(&a, "claude", 101);
        assert_eq!(claude["level"], "none");
        assert_eq!(claude["reason"], "Chrome extension not installed");
        assert!(
            !rig.log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("live:claude:browser")),
            "no live check without the token-free part"
        );
    }

    #[test]
    fn the_token_free_part_runs_again_when_the_cli_changes_and_after_a_day_not_between() {
        let rig = Arc::new(CuRig::default());
        let a = cu_attester(&rig, &["codex", "claude"], None);
        a.check(1_000);
        let checks = |r: &CuRig| r.log.lock().unwrap().iter().filter(|l| l.starts_with("check:")).count();
        assert_eq!(checks(&rig), 2);
        // Nothing is due before the versions are looked at again.
        assert!(!a.is_due(&a.state(), 1_000 + VERSION_CHECK_S - 1));
        // The CLI of one agent changed: only it is checked again.
        rig.prints.lock().unwrap().insert("codex".into(), "v2".into());
        assert!(a.is_due(&a.state(), 1_000 + VERSION_CHECK_S));
        a.check(1_000 + VERSION_CHECK_S);
        assert_eq!(
            *rig.log.lock().unwrap().last().unwrap(),
            format!("check:codex@{}", 1_000 + VERSION_CHECK_S)
        );
        assert_eq!(checks(&rig), 3);
        // Versions unchanged: looked at, not checked.
        let t = 1_000 + 2 * VERSION_CHECK_S;
        assert!(a.is_due(&a.state(), t));
        a.check(t);
        assert_eq!(checks(&rig), 3);
        // A day after an agent's last check it is checked again.
        let day = 1_000 + kordlet_types::link::COMPUTER_USE_RECHECK_S;
        assert!(a.is_due(&a.state(), day));
        a.check(day);
        assert_eq!(
            *rig.log
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|l| l.starts_with("check:claude"))
                .unwrap(),
            format!("check:claude@{day}")
        );
        assert_eq!(cu_entry(&a, "claude", day)["checked_at"], day);
    }

    #[test]
    fn a_live_pass_survives_a_restart_and_a_changed_cli_invalidates_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(COMPUTER_USE_FILE);
        let rig = Arc::new(CuRig::default());
        let a = cu_attester(&rig, &["codex"], Some(store.clone()));
        a.note_request(5);
        a.check(100);
        assert!(store.is_file());
        // A restarted worker has the live pass and the handled revision, and runs the token-free part again.
        let b = cu_attester(&rig, &["codex"], Some(store.clone()));
        assert_eq!(b.handled_revision(), 5);
        b.note_request(5);
        {
            let s = b.state();
            assert_eq!((s.requested, s.handled), (5, 5), "an old request asks for nothing");
        }
        b.check(200);
        assert_eq!(cu_entry(&b, "codex", 201)["level"], "desktop");
        assert_eq!(
            rig.log
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("live:"))
                .count(),
            2,
            "not run again"
        );
        // The CLI changed while the worker was down.
        rig.prints.lock().unwrap().insert("codex".into(), "v9".into());
        let c = cu_attester(&rig, &["codex"], Some(store));
        c.check(300);
        let e = cu_entry(&c, "codex", 301);
        assert_eq!(e["level"], "none");
        assert_eq!(
            e["reason"],
            "The CLI or its settings changed since the last live check; ask for Check again"
        );
    }

    #[test]
    fn the_screen_gate_of_today_admits_only_the_owners_request() {
        assert!(OwnerRequestOnly.admit(true).is_ok());
        assert_eq!(
            OwnerRequestOnly.admit(false),
            Err("The live check has not run yet; ask for Check again".to_string())
        );
    }

    #[test]
    fn the_computer_use_report_stays_within_its_budget_and_agent_limit() {
        use kordlet_types::link::{COMPUTER_USE_BUDGET, COMPUTER_USE_MAX_HARNESSES};
        let rig = Arc::new(CuRig::default());
        let names: Vec<String> = (0..12).map(|i| format!("agent{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let a = cu_attester(&rig, &refs, None);
        let long = "x".repeat(400);
        for n in &names {
            for l in [ComputerUseLevel::Desktop, ComputerUseLevel::Browser] {
                rig.failing.lock().unwrap().insert((n.clone(), l), long.clone());
            }
        }
        a.check(100);
        let report = a.telemetry(101);
        assert!(
            report.to_string().len() <= COMPUTER_USE_BUDGET,
            "{}",
            report.to_string().len()
        );
        assert!(report.as_object().unwrap().len() <= COMPUTER_USE_MAX_HARNESSES);
        assert!(!report.as_object().unwrap().is_empty());
        for (_, e) in report.as_object().unwrap() {
            assert_eq!(e["level"], "none");
            assert!(e["reason"].as_str().unwrap().chars().count() <= 160);
        }
        // A few agents with ordinary reasons all fit.
        let rig = Arc::new(CuRig::default());
        let b = cu_attester(&rig, &["codex", "claude", "paseo"], None);
        b.check(100);
        assert_eq!(b.telemetry(101).as_object().unwrap().len(), 3);
    }

    #[test]
    fn legacy_heartbeats_report_computer_use_and_answer_the_owner_once() {
        let dir = tempfile::tempdir().unwrap();
        let rig = Arc::new(CuRig::default());
        let attester = cu_attester(&rig, &["codex"], None);
        let clock = ManualClock::at_secs(1_000_000);
        attester.check(1_000_000);
        let fake = FakeController::new();
        let sup = Supervisor {
            client: V1Client::new(fake.clone(), "worker-1"),
            clock: clock.clone(),
            waiter: Arc::new(ManualWaiter(clock)),
            runtime: runtime().handle().clone(),
            receipts: Arc::new(Receipts::open(dir.path()).unwrap()),
            stop: Arc::new(AtomicBool::new(false)),
            heartbeat_fields: Arc::new(Map::new),
            computer_use: Some(attester.clone()),
            secrets: vec![],
        };
        fake.answer("/heartbeat", Ok(json!({"ok": true, "computer_use_check": 2})));
        idle_heartbeat(&sup, &mut None).unwrap();
        attester.wait_idle(Duration::from_secs(3));
        assert_eq!(attester.handled_revision(), 2);
        idle_heartbeat(&sup, &mut None).unwrap();
        let bodies = fake.bodies("/heartbeat");
        assert_eq!(bodies[0]["computer_use"]["codex"]["level"], "none");
        assert_eq!(bodies[1]["computer_use"]["codex"]["level"], "desktop");
        assert_eq!(bodies[1]["computer_use_check"], 2);
        sup.heartbeat_answer(&json!({"computer_use_check": 2}));
        attester.wait_idle(Duration::from_secs(3));
        assert_eq!(
            rig.log
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("live:"))
                .count(),
            2,
            "one live check per level, no replay of the handled revision"
        );
    }

    // COMPUTER-USE-REQUEST-01: a legacy heartbeat carries, beside the report, what the job host advertises of settling
    // requests ahead of time, with what a session found it could not settle.
    #[test]
    fn legacy_heartbeats_carry_the_settle_advertisement_with_its_downgrades() {
        let dir = tempfile::tempdir().unwrap();
        let rig = Arc::new(CuRig::default());
        let attester = cu_attester(&rig, &["codex"], None);
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        let sup = Supervisor {
            client: V1Client::new(fake.clone(), "worker-1"),
            clock: clock.clone(),
            waiter: Arc::new(ManualWaiter(clock)),
            runtime: runtime().handle().clone(),
            receipts: Arc::new(Receipts::open(dir.path()).unwrap()),
            stop: Arc::new(AtomicBool::new(false)),
            heartbeat_fields: Arc::new(Map::new),
            computer_use: Some(attester.clone()),
            secrets: vec![],
        };
        fake.answer("/heartbeat", Ok(json!({"ok": true})));
        idle_heartbeat(&sup, &mut None).unwrap();
        assert!(
            fake.bodies("/heartbeat")[0].get("computer_use_settle").is_none(),
            "nothing to say before the job host's advertisement is set"
        );
        let enrolled = ["claude".to_string(), "codex".to_string(), "paseo".to_string()];
        let advert = Arc::new(crate::execute::agent::SettleAdvert::of(
            &enrolled,
            &crate::execute::agent::builtin_spec,
        ));
        attester.set_settle(advert.clone());
        idle_heartbeat(&sup, &mut None).unwrap();
        advert.withdraw("codex");
        idle_heartbeat(&sup, &mut None).unwrap();
        let bodies = fake.bodies("/heartbeat");
        assert_eq!(
            bodies[1]["computer_use_settle"],
            json!({"claude": {"apps": false, "sites": false}, "codex": {"apps": false, "sites": false}})
        );
        assert_eq!(
            bodies[2]["computer_use_settle"],
            json!({"claude": {"apps": false, "sites": false}})
        );
    }

    #[test]
    fn the_registration_carries_the_computer_use_report() {
        let rig = Arc::new(CuRig::default());
        let a = cu_attester(&rig, &["codex"], None);
        a.check(100);
        let cfg = config(std::path::Path::new("/tmp/cu-registration"));
        let body = advertise_with(&cfg, &[], &[], "v", false, a.telemetry(101));
        assert_eq!(body["computer_use"]["codex"]["checked_at"], 100);
        assert_eq!(advertise(&cfg, &[], &[], "v", false)["computer_use"], json!({}));
    }

    // The beat carries the report and the handled revision; the controller's answer carries the owner's request,
    // which runs the live check and is reported handled in the next beat.
    #[test]
    fn over_link_v2_beats_carry_the_computer_use_report_and_answer_the_owners_request() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeController::new();
        let net = Arc::new(crate::link::fake::FakeLink::new());
        let rig = Arc::new(CuRig::default());
        let attester = cu_attester(&rig, &["codex"], None);
        attester.set_settle(Arc::new(crate::execute::agent::SettleAdvert::of(
            &["codex".to_string()],
            &crate::execute::agent::builtin_spec,
        )));
        let time = linked_time();
        let gate = Gate::default();
        let mut d = deps(&fake, &time.clock, Box::new(gate), false);
        d.waiter = time.waiter();
        let spool = crate::spool::Spool::open(&dir.path().join("spool"), 1)
            .unwrap()
            .in_memory();
        d.link = Some(LinkDeps {
            client: LinkClient::new("worker-1", net.clone(), spool),
            runners: Vec::new(),
            health: None,
            replay: None,
            routes: None,
            computer_use: Some(attester.clone()),
            registered_capacity: Arc::new(AtomicUsize::new(1)),
            machine: None,
            screen: None,
        });
        let stop = d.stop.clone();
        let cfg = config(dir.path());
        let worker = std::thread::spawn(move || run(&cfg, d));
        assert!(time.wait_until(10, || {
            net.bodies("/beat")
                .iter()
                .any(|b| b["telemetry"]["computer_use"]["codex"]["checked_at"].is_i64())
        }));
        assert!(
            net.bodies("/beat")
                .iter()
                .all(|b| b["telemetry"]["computer_use_check"] == 0)
        );
        // COMPUTER-USE-REQUEST-01: each beat says which agents settle apps and sites ahead of time.
        assert!(
            net.bodies("/beat")
                .iter()
                .all(|b| b["telemetry"]["computer_use_settle"] == json!({"codex": {"apps": false, "sites": false}}))
        );
        net.computer_use_check.store(2, Ordering::SeqCst);
        assert!(time.wait_until(10, || {
            net.bodies("/beat").iter().any(|b| {
                b["telemetry"]["computer_use"]["codex"]["level"] == "desktop"
                    && b["telemetry"]["computer_use_check"] == 2
            })
        }));
        stop.store(true, Ordering::SeqCst);
        assert_eq!(worker.join().unwrap(), ExitReason::Stopped);
    }

    // RESTART-STEP-01: a controller answer that asks for a restart stops the job with the restart's cause, unless a
    // cause came first; a restartable job the restart stopped outside its session (before it ran, or while its
    // dependencies were set up) answers the restart, keeping the work it carries, and every other answer is left as it
    // is. The worker says it can restart and keep the work.
    #[test]
    fn a_restart_answer_stops_the_job_and_one_stopped_outside_its_session_answers_the_restart() {
        let clock = ManualClock::at_secs(1_000);
        let signal = || CancelSignal::new(clock.clone(), 1.0e12, Arc::new(AtomicBool::new(false)));
        let cancel = signal();
        absorb_restart(&cancel, &json!({"cancelled": false}));
        absorb_restart(&cancel, &json!({"restart": "yes"}));
        assert!(!cancel.is_cancelled(), "only `restart: true` asks");
        absorb_restart(&cancel, &json!({"cancelled": false, "restart": true}));
        assert_eq!(cancel.cause(), Some(CancelCause::Restart));
        let first = signal();
        first.cancel(CancelCause::Controller);
        absorb_restart(&first, &json!({"restart": true}));
        assert_eq!(first.cause(), Some(CancelCause::Controller), "the first cause stays");

        let job = |stage: &str| {
            Job::from_claim(json!({"id": "job-1", "stage": stage, "lease_token": "tok", "attempt": 1})).unwrap()
        };
        let cancelled = || JobResult::failure("Job cancelled", "cancelled");
        let answered = restart_outside_session(&job("implement"), &cancel, cancelled());
        assert_eq!(
            (answered.ok, answered.summary.as_str(), &answered.extra["error"]),
            (
                false,
                "Stopped to restart on the current settings before its agent started; it starts again from where \
                 its last attempt stopped.",
                &json!(kordlet_types::link::RESTART_ERROR)
            )
        );
        assert_eq!(
            answered.extra["data"],
            json!({"restart": {"kept": false, "before_session": true}})
        );
        let review = restart_outside_session(&job("review"), &cancel, cancelled());
        assert_eq!(
            review.summary,
            "Stopped to restart on the current settings before its agent started."
        );
        // The restart stopped the declared dependency setup (`dependency_failure`'s answer).
        let mut dependency = JobResult::failure("Dependency setup was cancelled", "dependency_cancelled");
        dependency.extra.insert(
            "data".into(),
            json!({"failure": {"category": "dependency", "reason": "dependency_cancelled"}}),
        );
        let setup = restart_outside_session(&job("implement"), &cancel, dependency);
        assert_eq!(setup.extra["error"], json!(kordlet_types::link::RESTART_ERROR));
        assert_eq!(setup.extra["data"]["restart"]["before_session"], true);
        // A cancelled command whose failure carries the work: the restart keeps it.
        let git = json!({"base_commit": "b", "head": "h", "bundle": {"id": "art-1", "sha256": "s", "head": "h"}});
        let mut command = JobResult::failure("Enrolled evidence command 1 failed.", "evidence_command_failed");
        command.extra.insert(
            "data".into(),
            json!({"failure": {"category": "runtime", "reason": "cancelled"}, "git": git}),
        );
        let carried = restart_outside_session(&job("implement"), &cancel, command);
        assert_eq!(
            (carried.summary.as_str(), &carried.extra["data"]),
            (
                "Stopped to restart on the current settings; the unfinished work is kept.",
                &json!({"restart": {"kept": true, "before_session": false}, "git": git})
            )
        );
        let unstopped = || {
            let mut r = JobResult::failure("not seen to end", "restart_unkept");
            r.extra.insert(
                "data".into(),
                json!({"failure": {"category": "infrastructure", "reason": "completed_cleanup_failed"}}),
            );
            r
        };
        for (stage, signal, result) in [
            ("test", &cancel, cancelled()),
            ("implement", &cancel, JobResult::failure("timed out", "timeout")),
            ("implement", &cancel, unstopped()),
            ("implement", &cancel, JobResult::failure("code", "code_findings")),
            ("implement", &first, cancelled()),
            (
                "implement",
                &cancel,
                JobResult {
                    ok: true,
                    summary: "done".into(),
                    extra: serde_json::Map::new(),
                },
            ),
        ] {
            let left = restart_outside_session(&job(stage), signal, result);
            assert_ne!(
                left.extra.get("error"),
                Some(&json!(kordlet_types::link::RESTART_ERROR)),
                "{stage}"
            );
        }

        let cfg = WorkerConfig::from_toml(
            "id = \"w\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:8080\"\ntoken_file = \"/t\"\n\
             state_dir = \"/s\"\nevidence_answers = true\n",
        )
        .unwrap();
        let body = advertise(&cfg, &[], &[], "v", false);
        assert!(
            body["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(kordlet_types::link::RESTART_CAPABILITY)),
            "{body}"
        );
    }

    // RESTART-STEP-01: a `cancel` frame down the link that says `restart` stops the held attempt with the restart's
    // cause, a plain one with the controller's, and one that names another attempt of the same step changes nothing.
    #[test]
    fn a_restart_cancel_frame_stops_only_the_attempt_it_names() {
        let clock = ManualClock::at_secs(1_000);
        let held = || HeldJob {
            lease: Lease {
                job_id: "job-1".into(),
                lease_token: "tok".into(),
            },
            attempt: 2,
            cancel: CancelSignal::new(clock.clone(), 1.0e12, Arc::new(AtomicBool::new(false))),
            inbox: Arc::new(SteerInbox::new()),
            posting: Arc::new(AtomicBool::new(true)),
        };
        let frame = |data: Value| DownFrame {
            id: 1,
            kind: "cancel".into(),
            data,
        };
        let h = held();
        apply_held(&h, &frame(json!({"job_id": "job-1", "attempt": 1, "restart": true})));
        assert!(!h.cancel.is_cancelled(), "another attempt's restart");
        apply_held(&h, &frame(json!({"job_id": "job-1", "attempt": 2, "restart": true})));
        assert_eq!(h.cancel.cause(), Some(CancelCause::Restart));
        let h = held();
        apply_held(&h, &frame(json!({"job_id": "job-1", "restart": true})));
        assert_eq!(
            h.cancel.cause(),
            Some(CancelCause::Restart),
            "a frame naming no attempt"
        );
        let h = held();
        apply_held(&h, &frame(json!({"job_id": "job-1", "attempt": 2})));
        assert_eq!(h.cancel.cause(), Some(CancelCause::Controller));
        apply_held(&h, &frame(json!({"job_id": "job-1", "attempt": 2, "restart": true})));
        assert_eq!(h.cancel.cause(), Some(CancelCause::Controller), "the first cause stays");
    }
}
