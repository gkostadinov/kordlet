//! The run loop and the job types it hands to the stage modules.
//!
//! Ported from v1's `Worker.run` (`swarmhub/worker.py:2369-2458`) and `Worker._run_job`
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

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_proc::{LockBusy, StateLock};
use kordlet_types::Clock;
use serde_json::{Map, Value, json};

use crate::config::{ConfigError, WorkerConfig, identifier_ok};
use crate::interactive::{self, Handoff, Lane};
use crate::lease::{CancelCause, CancelSignal, HEARTBEAT_INTERVAL, Lease, absorb_heartbeat};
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

/// Publishes what a running job produces: transcript entries go to the coalescing buffer, everything else to the
/// bounded progress queue.
#[derive(Clone)]
pub struct Emitter {
    transcript: Arc<TranscriptBuffer>,
    posting: Arc<AtomicBool>,
    events: SyncSender<(String, Value)>,
}

impl Emitter {
    pub fn emit(&self, kind: &str, data: Value) {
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

/// What a stage module may use while it runs a job.
pub struct JobCtx {
    pub runtime: tokio::runtime::Handle,
    pub cancel: CancelSignal,
    pub emitter: Emitter,
    /// Present only for stages that take steers.
    pub steering: Option<Arc<SteerInbox>>,
}

impl JobCtx {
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
    pub link: Option<crate::link::LinkClient>,
}

/// The registration body (v1 `_advertise`, `swarmhub/worker.py:641-684`). `available` are the harnesses whose
/// executables resolved; `evidence` those of them that can answer from evidence.
pub fn advertise(
    cfg: &WorkerConfig,
    available: &[String],
    evidence: &[String],
    version: &str,
    hub_ready: bool,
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
    json!({
        "id": cfg.id, "machine": cfg.machine, "harnesses": available,
        "local_harness_profiles": {},
        "evidence_answers": cfg.evidence_answers(),
        "interactive_lane": cfg.interactive_lane(),
        "version": version,
        "private_history": cfg.private_history.get("enabled") == Some(&Value::Bool(true)),
        "private_history_node": Value::Null,
        "evidence_harnesses": evidence,
        "project_enrollment": {},
        "publication_scopes": [],
        "projects": projects,
        "capacity": 1,
        "capabilities": ["git-bundle-v1", "trusted-commands-v1", hub],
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
    pub fn new(sup: &'a Supervisor, job: &Job) -> Self {
        JobState {
            sup,
            lease: job.lease(),
            cancel: CancelSignal::new(sup.clock.clone(), job.lease_until(), sup.stop.clone()).with_partition_grace(
                Duration::from_secs(job.spec.get("partition_grace_s").and_then(Value::as_u64).unwrap_or(0)),
            ),
            transcript: Arc::new(TranscriptBuffer::default()),
            inbox: Arc::new(SteerInbox::new()),
            posting_enabled: Arc::new(AtomicBool::new(true)),
            posting: Mutex::new(Posting::default()),
            refusal: steer_refusal(job),
        }
    }

    fn secret_refs(&self) -> Vec<&str> {
        self.sup.secrets.iter().map(String::as_str).collect()
    }

    /// Absorbs `cancelled` and `steer` from a transcript reply.
    fn absorb(&self, reply: &Value) {
        if reply.get("cancelled").is_some_and(|v| v == &Value::Bool(true)) {
            self.cancel.cancel(CancelCause::Controller);
        }
        self.inbox.offer(reply.get("steer"));
    }

    /// One lease heartbeat.
    pub fn beat(&self) {
        let mut body = (self.sup.heartbeat_fields)();
        body.extend(self.lease.body());
        let result = self.sup.client.heartbeat(&Value::Object(body));
        if let Ok(reply) = &result {
            self.inbox.offer(reply.get("steer"));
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
            match self.sup.client.transcript(&self.lease.with(json!({"entries": batch}))) {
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
        let _ = self
            .sup
            .client
            .event(&self.lease.with(json!({"kind": kind, "data": data})));
    }
}

impl Supervisor {
    fn now_ns(&self) -> i64 {
        self.clock.now().0.saturating_mul(1000)
    }

    /// Runs one leased job to completion: heartbeat and reporter threads around the runner, then the receipt and
    /// `complete`. An error from `complete` leaves the receipt for the next loop.
    pub fn run_job(&self, raw: Value, runner: &mut dyn JobRunner) -> Result<(), ControllerError> {
        let job = Job::from_claim(raw)?;
        let state = JobState::new(self, &job);
        let (tx, rx) = sync_channel::<(String, Value)>(PROGRESS_QUEUE);
        let emitter = Emitter {
            transcript: state.transcript.clone(),
            posting: state.posting_enabled.clone(),
            events: tx,
        };
        let steering = state.refusal.is_none().then(|| state.inbox.clone());
        let done = AtomicBool::new(false);
        let closing = AtomicBool::new(false);
        let drained = AtomicBool::new(false);
        self.receipts.set_inflight(&job.id, true);
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                loop {
                    self.waiter.wait(HEARTBEAT_INTERVAL, &|| done.load(Ordering::SeqCst));
                    if done.load(Ordering::SeqCst) {
                        break;
                    }
                    state.beat();
                }
            });
            scope.spawn(|| report(self, &state, rx, &done, &closing, &drained));
            let ctx = JobCtx {
                runtime: self.runtime.clone(),
                cancel: state.cancel.clone(),
                emitter,
                steering,
            };
            let result = catch_unwind(AssertUnwindSafe(|| runner.execute(job.clone(), ctx)))
                .unwrap_or_else(|_| JobResult::failure("The worker failed while running the job.", "runtime"));
            // v1 posts every event before the job completes; the reporter posts what is still queued first.
            closing.store(true, Ordering::SeqCst);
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
        state.flush(true);
        let body = state.lease.with(json!({"result": result.to_json()}));
        if self.receipts.write(&job.id, &body).is_err() {
            tracing::warn!("the completion receipt could not be written");
            return Err(ControllerError::invalid());
        }
        self.client.complete(&body)?;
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
        register_body,
        secrets,
        once,
        lock_wait: _,
        mut link,
    } = deps;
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
        let reason = idle_loop(&sup, runner.as_mut(), &disk_ok, poll, once, &handoff, &mut link);
        lane_done.store(true, Ordering::SeqCst);
        reason
    })
}

/// With link v2: flushes the spool, beats, and waits up to `poll` for an offer. Answers whether to claim now: an
/// accepted offer, or the link failing this round (the v1 claim then decides). A controller without link v2 drops
/// the link for good.
fn link_round(link: &mut Option<crate::link::LinkClient>, poll: Duration) -> bool {
    use crate::link::LinkError;
    let Some(client) = link.as_mut() else {
        return true;
    };
    let round = (|| -> Result<bool, LinkError> {
        let _ = client.flush()?;
        client.beat(1, Value::Null, &[])?;
        for frame in client.poll(poll.min(Duration::from_secs(20)))? {
            if frame.kind == "offer"
                && let Some(offer) = frame.data.get("offer_id").and_then(Value::as_str)
                && client.accept(offer)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    match round {
        Ok(claim) => claim,
        Err(LinkError::UseV1) => {
            tracing::info!("the controller has no link v2; keeping the v1 protocol");
            *link = None;
            true
        }
        Err(_) => true,
    }
}

fn idle_loop(
    sup: &Supervisor,
    runner: &mut dyn JobRunner,
    disk_ok: &Arc<dyn Fn() -> bool + Send + Sync>,
    poll: Duration,
    once: bool,
    handoff: &Handoff,
    link: &mut Option<crate::link::LinkClient>,
) -> ExitReason {
    let mut announced: Option<String> = None;
    while !sup.stop.load(Ordering::SeqCst) {
        let step = (|| -> Result<(), ControllerError> {
            sup.receipts.flush(&sup.client, sup.now_ns())?;
            let beat = sup.client.heartbeat(&Value::Object((sup.heartbeat_fields)()))?;
            if let Some(release) = reported_release(&beat)
                && announced.as_deref() != Some(release)
            {
                // Reported only: a Rust worker updates through signed manifests, never from a heartbeat.
                tracing::info!("the controller advertises another release; not following it");
                announced = Some(release.to_string());
            }
            let handed = handoff.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
            let job = match handed {
                Some(job) => Some(job),
                None if disk_ok() && link_round(link, poll) => sup.client.claim(None)?,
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
                tracing::warn!(status = e.status, "worker API request did not complete");
                // A rejected optional observation must not crash-loop the worker; revoked or unknown credentials
                // still stop it.
                if once || matches!(e.status, Some(403 | 404)) {
                    return ExitReason::Rejected(e);
                }
                if matches!(e.status, Some(400 | 409)) {
                    idle(sup, (poll * 10).min(Duration::from_secs(60)), handoff);
                }
            }
        }
        idle(sup, poll, handoff);
    }
    ExitReason::Stopped
}

fn idle(sup: &Supervisor, d: Duration, handoff: &Handoff) {
    sup.waiter.wait(d, &|| {
        sup.stop.load(Ordering::SeqCst) || !handoff.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::lease::tests::ManualClock;
    use crate::v1_client::fake::FakeController;

    /// Advances the manual clock instead of sleeping.
    pub struct ManualWaiter(pub Arc<ManualClock>);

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
            register_body: json!({"id": "worker-1"}),
            secrets: vec!["secret-token-value".into()],
            once,
            lock_wait: Duration::ZERO,
            link: None,
        }
    }

    pub fn runtime() -> &'static tokio::runtime::Runtime {
        static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        RT.get_or_init(|| tokio::runtime::Builder::new_current_thread().build().unwrap())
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
        assert!(matches!(
            run(&cfg, deps(&fake, &clock, runner, true)),
            ExitReason::StateLocked(_)
        ));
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
}
