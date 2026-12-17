//! The lease discipline of a running job.
//!
//! Ported from v1's job wrapper (`swarmhub/worker.py:2165-2287`). While a job runs the worker heartbeats every 5 s
//! and absorbs `cancelled`, `lease_until` and `steer` from each reply. It stops the job at once when the controller
//! answers 400, 403, 404 or 409 (the lease is gone) or when something unexpected happens while absorbing a reply,
//! but it tolerates transport errors and other statuses (`swarmhub/worker.py:2190-2197`, `swarmhub/worker.py:569-574`).
//! Whatever the controller says, the job cancels itself 10 s before the lease deadline
//! (`swarmhub/worker.py:2198-2199`), so an unreachable controller can never leave a job running past its lease.
//!
//! The lease deadline is wall-clock seconds, as the controller sends it.
//!
//! Over link v2 a job may keep working past the deadline for its partition grace (`PartitionGrace`) or while its
//! machine slept (`Slots`). Those holds exist only between a Rust worker and a Rust controller: a job claimed over the
//! v1 protocol never gets them, and a worker that goes back to v1 (a handback) drops them with
//! [`CancelSignal::drop_holds`].
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use kordlet_types::{Clock, TsUs};
use serde_json::{Value, json};

use crate::v1_client::ControllerError;

/// The heartbeat period of a running job (v1 `HEARTBEAT_INTERVAL_S`).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// How long before the lease deadline a job cancels itself.
pub const SELF_CANCEL_MARGIN: Duration = Duration::from_secs(10);

/// Statuses that mean the lease is gone.
pub const FENCED_STATUSES: [u16; 4] = [400, 403, 404, 409];

/// The identity of a lease, as every lease-bound request carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub job_id: String,
    pub lease_token: String,
}

impl Lease {
    /// The lease fields of a request body.
    pub fn body(&self) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("job_id".into(), json!(self.job_id));
        m.insert("lease_token".into(), json!(self.lease_token));
        m
    }

    /// The lease fields plus `extra`.
    pub fn with(&self, extra: Value) -> Value {
        let mut m = self.body();
        if let Value::Object(e) = extra {
            m.extend(e);
        }
        Value::Object(m)
    }
}

/// Why a job was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelCause {
    /// The controller reported the job cancelled.
    Controller,
    /// The controller rejected the lease (400, 403, 404, 409).
    Fenced(u16),
    /// A reply could not be absorbed.
    Unexpected,
    /// The lease deadline minus the margin passed.
    Deadline,
    /// The worker is stopping.
    Stopping,
    /// RESTART-STEP-01: the owner restarted the attempt on the current settings (`restart` in an answer, or in a
    /// `cancel` frame down the link). The job stops as for a cancel, but keeps its work and reports it, so the step
    /// goes back to the queue from where it stopped.
    Restart,
}

/// Converts wall-clock seconds to microseconds; a value that is not finite gives `None`.
pub fn secs_to_us(secs: f64) -> Option<i64> {
    if !secs.is_finite() {
        return None;
    }
    Some((secs * 1_000_000.0).clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

#[derive(Debug)]
struct Shared {
    cause: Mutex<Option<CancelCause>>,
    cancelled: AtomicBool,
    /// RESTART-STEP-01: a cause other than the owner's restart was recorded, whenever it came (the first cause is kept
    /// in `cause`, so a cancel after a restart shows only here).
    beyond_restart: AtomicBool,
    deadline_us: AtomicI64,
    /// `PartitionGrace`: how long a workspace-confined job keeps working past its deadline when beats are lost.
    grace_us: AtomicI64,
    /// `Slots`: the most time asleep (or a forward wall-clock jump) that does not count against the deadline: the
    /// attempt's suspension limit. Zero: every second counts, as in v1.
    suspend_us: AtomicI64,
    /// The wall clock and the awake-only clock when the deadline was last set.
    anchor: Mutex<(i64, u64)>,
    stop: Arc<AtomicBool>,
    wake: Condvar,
}

/// The cancel signal of one job, shared by the heartbeat, the reporter and the stage that runs the job.
///
/// [`CancelSignal::is_cancelled`] is true once the job was cancelled, once the worker is stopping, or once the clock
/// reaches the lease deadline minus [`SELF_CANCEL_MARGIN`], even if no heartbeat ever ran.
#[derive(Clone)]
pub struct CancelSignal {
    shared: Arc<Shared>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for CancelSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelSignal")
            .field("cause", &self.cause())
            .finish_non_exhaustive()
    }
}

impl CancelSignal {
    /// A signal for a lease that ends at `lease_until` (wall-clock seconds); `stop` is the worker's stop flag.
    pub fn new(clock: Arc<dyn Clock>, lease_until: f64, stop: Arc<AtomicBool>) -> Self {
        CancelSignal {
            shared: Arc::new(Shared {
                cause: Mutex::new(None),
                cancelled: AtomicBool::new(false),
                beyond_restart: AtomicBool::new(false),
                deadline_us: AtomicI64::new(secs_to_us(lease_until).unwrap_or(0)),
                grace_us: AtomicI64::new(0),
                suspend_us: AtomicI64::new(0),
                anchor: Mutex::new((clock.now().0, clock.monotonic_us())),
                stop,
                wake: Condvar::new(),
            }),
            clock,
        }
    }

    /// `Slots`: time the machine spends asleep, or a forward jump of its wall clock, since the deadline was last set
    /// does not count against the deadline, up to `limit` (the attempt's suspension limit; the controller holds the
    /// attempt suspended for the limit plus 120 s, so the worker always stops first). Only time awake counts, measured
    /// as the wall clock's advance less the awake-only clock's: a machine that slept 20 minutes past its deadline keeps
    /// the job when it wakes, and its first beat resumes the lease. Time awake past the deadline still stops it.
    pub fn with_suspension(self, limit: Duration) -> Self {
        self.shared
            .suspend_us
            .store(i64::try_from(limit.as_micros()).unwrap_or(i64::MAX), Ordering::SeqCst);
        self
    }

    /// The time asleep (or jumped) since the deadline was set that does not count against it, at wall time `now`.
    fn asleep_allowance(&self, now: i64) -> i64 {
        let limit = self.shared.suspend_us.load(Ordering::SeqCst);
        if limit <= 0 {
            return 0;
        }
        let (wall0, awake0) = *self.shared.anchor.lock().unwrap_or_else(|e| e.into_inner());
        let awake = i64::try_from(self.clock.monotonic_us().saturating_sub(awake0)).unwrap_or(i64::MAX);
        now.saturating_sub(wall0).saturating_sub(awake).clamp(0, limit)
    }

    /// Cancels the job; the first cause is kept.
    pub fn cancel(&self, cause: CancelCause) {
        let mut slot = self.shared.cause.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(cause);
        }
        if cause != CancelCause::Restart {
            self.shared.beyond_restart.store(true, Ordering::SeqCst);
        }
        self.shared.cancelled.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }

    /// `PartitionGrace`: the job keeps working this long past the deadline of its last successful heartbeat before
    /// it cancels itself (the controller holds the attempt disconnected for the grace plus 120 s, so the worker
    /// always stops first). The wall clock counts time asleep, so a machine that wakes past the grace stops at once.
    pub fn with_partition_grace(self, grace: Duration) -> Self {
        self.shared
            .grace_us
            .store(i64::try_from(grace.as_micros()).unwrap_or(i64::MAX), Ordering::SeqCst);
        self
    }

    /// Drops the partition grace and the suspension: from now on the job keeps v1's lease, cancelling itself 10 s
    /// before its deadline however its beats fare and however long the machine slept. A worker that went back to the
    /// v1 protocol (a handback) calls it after the first v1 heartbeat of each held job, because a v1 controller knows
    /// only its own lease and expires the job at its deadline. Answers whether the job must stop now.
    pub fn drop_holds(&self) -> bool {
        self.shared.grace_us.store(0, Ordering::SeqCst);
        self.shared.suspend_us.store(0, Ordering::SeqCst);
        self.is_cancelled()
    }

    /// Whether the job still keeps a partition grace or a suspension past its deadline.
    pub fn holds(&self) -> bool {
        self.shared.grace_us.load(Ordering::SeqCst) > 0 || self.shared.suspend_us.load(Ordering::SeqCst) > 0
    }

    /// The lease deadline in wall-clock microseconds.
    pub fn deadline(&self) -> TsUs {
        TsUs(self.shared.deadline_us.load(Ordering::SeqCst))
    }

    fn set_deadline_us(&self, us: i64) {
        *self.shared.anchor.lock().unwrap_or_else(|e| e.into_inner()) = (self.clock.now().0, self.clock.monotonic_us());
        self.shared.deadline_us.store(us, Ordering::SeqCst);
    }

    /// True once the clock reached the deadline minus the margin (less the time asleep a suspension allows).
    pub fn past_margin(&self) -> bool {
        let margin = SELF_CANCEL_MARGIN.as_micros() as i64;
        let grace = self.shared.grace_us.load(Ordering::SeqCst);
        let now = self.clock.now().0;
        // Past the deadline the job works at most the longer of the grace and the suspension limit, which the
        // controller holds for that plus 120 s: a grace and a sleep never add up past it.
        let limit = self.shared.suspend_us.load(Ordering::SeqCst);
        let extension = grace.saturating_add(self.asleep_allowance(now)).min(grace.max(limit));
        now >= self.deadline().0.saturating_add(extension).saturating_sub(margin)
    }

    /// Whether the job must stop now. Reaching the deadline margin records the cancellation.
    pub fn is_cancelled(&self) -> bool {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        if self.shared.stop.load(Ordering::SeqCst) {
            self.cancel(CancelCause::Stopping);
            return true;
        }
        if self.past_margin() {
            self.cancel(CancelCause::Deadline);
            return true;
        }
        false
    }

    /// RESTART-STEP-01: whether the job must stop for a reason other than the owner's restart: a cancel for any other
    /// cause, also one that came after the restart, a stopping worker, or the deadline margin. A step whose agent
    /// session already finished keeps its result, so what it still runs (its evidence commands) stops only for these.
    /// Without a restart it answers as [`CancelSignal::is_cancelled`] does.
    pub fn must_stop_beyond_restart(&self) -> bool {
        if self.shared.beyond_restart.load(Ordering::SeqCst) {
            return true;
        }
        if self.shared.stop.load(Ordering::SeqCst) {
            self.cancel(CancelCause::Stopping);
            return true;
        }
        if self.past_margin() {
            self.cancel(CancelCause::Deadline);
            return true;
        }
        false
    }

    /// Why the job was cancelled, if it was.
    pub fn cause(&self) -> Option<CancelCause> {
        *self.shared.cause.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Blocks until the job is cancelled or `timeout` passes on the real clock; returns whether it is cancelled. For
    /// stage code that has nothing else to wait on.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let guard = self.shared.cause.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return true;
        }
        let _unused = self.shared.wake.wait_timeout(guard, timeout);
        self.is_cancelled()
    }
}

/// What a heartbeat result means for the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Keep running.
    Continue,
    /// Stop the job.
    Cancel(CancelCause),
}

/// Absorbs the result of one lease heartbeat into the signal (v1 `heartbeat()` in `_run_job`) and returns what it
/// decided. Steers are offered separately by the caller.
///
/// - a reply with `cancelled` true cancels;
/// - a numeric `lease_until` moves the deadline; a present value that is not a number is unexpected and cancels;
/// - 400, 403, 404 and 409 cancel at once;
/// - transport errors, other statuses and undecodable replies are tolerated;
/// - after all of that, a clock past the deadline minus the margin cancels.
pub fn absorb_heartbeat(signal: &CancelSignal, result: &Result<Value, ControllerError>) -> Verdict {
    match result {
        Ok(reply) => {
            if reply.get("cancelled").is_some_and(truthy) {
                signal.cancel(CancelCause::Controller);
            }
            match reply.get("lease_until") {
                None | Some(Value::Null) => {}
                Some(v) => match lease_until_value(v).and_then(secs_to_us) {
                    Some(us) => signal.set_deadline_us(us),
                    None => signal.cancel(CancelCause::Unexpected),
                },
            }
        }
        Err(e) => {
            if let Some(status) = e.status
                && FENCED_STATUSES.contains(&status)
            {
                signal.cancel(CancelCause::Fenced(status));
            }
        }
    }
    if signal.past_margin() {
        signal.cancel(CancelCause::Deadline);
    }
    match signal.cause() {
        Some(cause) => Verdict::Cancel(cause),
        None => Verdict::Continue,
    }
}

/// Python truthiness of a JSON value, as v1's `if response.get("cancelled")`.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// v1's `float(value)`: a number, or a string that parses as one.
fn lease_until_value(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicI64;

    use super::*;

    /// A manual clock: wall time and both OS clocks move only when a test advances it.
    #[derive(Debug, Default)]
    pub struct ManualClock(pub AtomicI64);

    impl ManualClock {
        pub fn at_secs(secs: i64) -> Arc<Self> {
            Arc::new(ManualClock(AtomicI64::new(secs * 1_000_000)))
        }
        pub fn advance(&self, d: Duration) {
            self.0.fetch_add(d.as_micros() as i64, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> TsUs {
            TsUs(self.0.load(Ordering::SeqCst))
        }
        fn monotonic_us(&self) -> u64 {
            self.0.load(Ordering::SeqCst) as u64
        }
        fn continuous_us(&self) -> u64 {
            self.0.load(Ordering::SeqCst) as u64
        }
    }

    fn signal(clock: &Arc<ManualClock>, lease_until: f64) -> CancelSignal {
        CancelSignal::new(clock.clone(), lease_until, Arc::new(AtomicBool::new(false)))
    }

    // RESTART-STEP-01: after the owner's restart the job is cancelled with the restart's cause, but what still runs
    // once its session finished stops only for another cause (also one that came after the restart, which the cause
    // does not show), a stopping worker or the deadline margin.
    #[test]
    fn a_restart_alone_never_stops_what_runs_after_the_session() {
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 2000.0);
        assert!(!s.must_stop_beyond_restart());
        s.cancel(CancelCause::Restart);
        assert!(s.is_cancelled());
        assert!(!s.must_stop_beyond_restart(), "a restart alone");
        s.cancel(CancelCause::Controller);
        assert_eq!(s.cause(), Some(CancelCause::Restart), "the first cause is kept");
        assert!(s.must_stop_beyond_restart(), "a cancel after the restart");

        let stop = Arc::new(AtomicBool::new(false));
        let s = CancelSignal::new(clock.clone(), 2000.0, stop.clone());
        s.cancel(CancelCause::Restart);
        stop.store(true, Ordering::SeqCst);
        assert!(s.must_stop_beyond_restart(), "a stopping worker");

        let s = signal(&clock, 2000.0);
        s.cancel(CancelCause::Restart);
        clock.advance(Duration::from_secs(1000));
        assert!(s.must_stop_beyond_restart(), "the deadline margin");
        assert_eq!(s.cause(), Some(CancelCause::Restart));

        let s = signal(&clock, 1.0);
        assert!(
            s.must_stop_beyond_restart(),
            "without a restart it is the deadline as before"
        );
        assert_eq!(s.cause(), Some(CancelCause::Deadline));
    }

    #[test]
    fn a_409_on_heartbeat_cancels_at_once() {
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 2000.0);
        let v = absorb_heartbeat(&s, &Err(ControllerError::rejected(409, "")));
        assert_eq!(v, Verdict::Cancel(CancelCause::Fenced(409)));
        assert!(s.is_cancelled());
        for status in [400, 403, 404] {
            let s = signal(&clock, 2000.0);
            assert_eq!(
                absorb_heartbeat(&s, &Err(ControllerError::rejected(status, ""))),
                Verdict::Cancel(CancelCause::Fenced(status))
            );
        }
    }

    #[test]
    fn transport_errors_and_server_errors_are_tolerated() {
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 2000.0);
        for e in [
            ControllerError::transport(),
            ControllerError::rejected(503, ""),
            ControllerError::invalid(),
        ] {
            assert_eq!(absorb_heartbeat(&s, &Err(e)), Verdict::Continue);
        }
        assert!(!s.is_cancelled());
    }

    #[test]
    fn an_unreachable_controller_cancels_only_past_the_deadline_margin() {
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 1100.0);
        // 60 s of failed heartbeats, every 5 s: the job keeps running.
        for _ in 0..12 {
            clock.advance(HEARTBEAT_INTERVAL);
            assert_eq!(
                absorb_heartbeat(&s, &Err(ControllerError::transport())),
                Verdict::Continue
            );
        }
        assert!(!s.is_cancelled());
        // At 1089 s it still runs; at 1090 s (deadline minus 10 s) it stops, even without a heartbeat.
        clock.advance(Duration::from_secs(29));
        assert!(!s.is_cancelled());
        clock.advance(Duration::from_secs(1));
        assert!(s.is_cancelled());
        assert_eq!(s.cause(), Some(CancelCause::Deadline));
    }

    #[test]
    fn replies_extend_cancel_or_break_the_lease() {
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 1015.0);
        assert_eq!(
            absorb_heartbeat(&s, &Ok(json!({"lease_until": 1300.5}))),
            Verdict::Continue
        );
        assert_eq!(s.deadline(), TsUs(1_300_500_000));
        clock.advance(Duration::from_secs(100));
        assert!(!s.is_cancelled());
        assert_eq!(
            absorb_heartbeat(&s, &Ok(json!({"cancelled": true}))),
            Verdict::Cancel(CancelCause::Controller)
        );
        let s = signal(&clock, 5000.0);
        assert_eq!(
            absorb_heartbeat(&s, &Ok(json!({"lease_until": [1]}))),
            Verdict::Cancel(CancelCause::Unexpected)
        );
    }

    #[test]
    fn stopping_the_worker_cancels() {
        let clock = ManualClock::at_secs(1000);
        let stop = Arc::new(AtomicBool::new(false));
        let s = CancelSignal::new(clock, 5000.0, stop.clone());
        assert!(!s.is_cancelled());
        stop.store(true, Ordering::SeqCst);
        assert!(s.is_cancelled());
        assert_eq!(s.cause(), Some(CancelCause::Stopping));
        assert!(s.wait_timeout(Duration::from_millis(1)));
    }

    #[test]
    fn lease_fields_go_into_every_lease_body() {
        let lease = Lease {
            job_id: "j1".into(),
            lease_token: "t".into(),
        };
        assert_eq!(
            lease.with(json!({"kind": "x"})),
            json!({"job_id": "j1", "lease_token": "t", "kind": "x"})
        );
    }

    /// A clock whose awake-only reading stops while the "machine" sleeps.
    #[derive(Debug, Default)]
    struct SleepyClock {
        wall: AtomicI64,
        awake: AtomicI64,
    }

    impl SleepyClock {
        fn at_secs(secs: i64) -> Arc<Self> {
            let c = SleepyClock::default();
            c.wall.store(secs * 1_000_000, Ordering::SeqCst);
            c.awake.store(secs * 1_000_000, Ordering::SeqCst);
            Arc::new(c)
        }
        fn awake_for(&self, d: Duration) {
            self.wall.fetch_add(d.as_micros() as i64, Ordering::SeqCst);
            self.awake.fetch_add(d.as_micros() as i64, Ordering::SeqCst);
        }
        fn asleep_for(&self, d: Duration) {
            self.wall.fetch_add(d.as_micros() as i64, Ordering::SeqCst);
        }
    }

    impl Clock for SleepyClock {
        fn now(&self) -> TsUs {
            TsUs(self.wall.load(Ordering::SeqCst))
        }
        fn monotonic_us(&self) -> u64 {
            self.awake.load(Ordering::SeqCst) as u64
        }
        fn continuous_us(&self) -> u64 {
            self.wall.load(Ordering::SeqCst) as u64
        }
    }

    // P4-10 `Slots`: time asleep past the deadline does not count, up to the suspension limit, so a machine that slept
    // keeps its job when it wakes and its first beat resumes the lease; time awake still counts, and a sleep longer than
    // the limit stops it. With a partition grace too, the job never works past the longer of the two. Without a limit
    // (v1, or `Slots` off) a sleep past the deadline stops the job at once.
    #[test]
    fn a_suspension_lets_a_job_survive_its_machines_sleep_up_to_the_limit() {
        let signal = |clock: &Arc<SleepyClock>, limit: u64| {
            CancelSignal::new(clock.clone(), 1090.0, Arc::new(AtomicBool::new(false)))
                .with_suspension(Duration::from_secs(limit))
        };
        let clock = SleepyClock::at_secs(1000);
        let s = signal(&clock, 1800);
        clock.awake_for(Duration::from_secs(60));
        clock.asleep_for(Duration::from_secs(1200));
        assert!(!s.is_cancelled(), "20 minutes asleep past the deadline: still held");
        // The first beat after waking renews the lease: the deadline and the anchor move.
        assert_eq!(
            absorb_heartbeat(&s, &Ok(json!({"lease_until": 2350.0}))),
            Verdict::Continue
        );
        clock.awake_for(Duration::from_secs(60));
        assert!(!s.is_cancelled());
        // Awake past the renewed deadline (less the margin): it stops.
        clock.awake_for(Duration::from_secs(30));
        assert!(s.is_cancelled());
        // Asleep longer than the limit: it stops as soon as it looks.
        let clock = SleepyClock::at_secs(1000);
        let s = signal(&clock, 1800);
        clock.asleep_for(Duration::from_secs(1900));
        assert!(s.is_cancelled());
        // No limit: v1's deadline.
        let clock = SleepyClock::at_secs(1000);
        let s = signal(&clock, 0);
        clock.asleep_for(Duration::from_secs(100));
        assert!(s.is_cancelled());
        // A grace of 1200 s and a limit of 1800 s: never past 1800 s after the deadline, however long it slept.
        let clock = SleepyClock::at_secs(1000);
        let s = signal(&clock, 1800).with_partition_grace(Duration::from_secs(1200));
        clock.asleep_for(Duration::from_secs(1500));
        clock.awake_for(Duration::from_secs(300));
        assert!(!s.is_cancelled(), "1090 + 1800 - 10 = 2880 not reached at 2800");
        clock.awake_for(Duration::from_secs(80));
        assert!(s.is_cancelled(), "the grace and the sleep do not add up to 2700 s");
    }

    #[test]
    fn a_partition_grace_keeps_a_job_working_past_lost_beats_and_then_it_stops_itself() {
        let clock = ManualClock::at_secs(1000);
        let signal = CancelSignal::new(clock.clone(), 1090.0, Arc::new(AtomicBool::new(false)))
            .with_partition_grace(Duration::from_secs(1200));
        // Every beat lost: the deadline stays at 1090, and the job keeps working through the grace.
        clock.advance(Duration::from_secs(600));
        assert!(!signal.is_cancelled());
        clock.advance(Duration::from_secs(675));
        assert!(!signal.is_cancelled(), "10 s before deadline + grace it still works");
        // Asleep past the end of the grace: it stops as soon as it looks.
        clock.advance(Duration::from_secs(3600));
        assert!(signal.is_cancelled());
        assert_eq!(signal.cause(), Some(CancelCause::Deadline));
    }

    // A handback: once the worker speaks v1 again the job keeps v1's lease only. Renewed by a v1 heartbeat it runs on to
    // the new deadline less the margin, and no lost beat or sleep keeps it past that; a job whose holds are dropped
    // past its old deadline stops at once.
    #[test]
    fn dropping_the_holds_gives_a_job_v1s_lease_again() {
        let clock = SleepyClock::at_secs(1000);
        let s = CancelSignal::new(clock.clone(), 1090.0, Arc::new(AtomicBool::new(false)))
            .with_partition_grace(Duration::from_secs(1200))
            .with_suspension(Duration::from_secs(1800));
        assert!(s.holds());
        assert_eq!(
            absorb_heartbeat(&s, &Ok(json!({"lease_until": 1100.0}))),
            Verdict::Continue
        );
        assert!(!s.drop_holds(), "renewed: it keeps running");
        assert!(!s.holds());
        clock.awake_for(Duration::from_secs(89));
        assert!(!s.is_cancelled());
        clock.awake_for(Duration::from_secs(1));
        assert!(s.is_cancelled(), "10 s before the v1 deadline, as v1");
        assert_eq!(s.cause(), Some(CancelCause::Deadline));
        // Asleep past the deadline: the suspension no longer holds it.
        let clock = SleepyClock::at_secs(1000);
        let s = CancelSignal::new(clock.clone(), 1090.0, Arc::new(AtomicBool::new(false)))
            .with_suspension(Duration::from_secs(1800));
        assert!(!s.drop_holds());
        clock.asleep_for(Duration::from_secs(300));
        assert!(s.is_cancelled());
        // Inside its grace past the old deadline: dropping the holds stops it.
        let clock = ManualClock::at_secs(1000);
        let s = signal(&clock, 1090.0).with_partition_grace(Duration::from_secs(1200));
        clock.advance(Duration::from_secs(300));
        assert!(!s.is_cancelled());
        assert!(s.drop_holds());
        assert_eq!(s.cause(), Some(CancelCause::Deadline));
    }
}
