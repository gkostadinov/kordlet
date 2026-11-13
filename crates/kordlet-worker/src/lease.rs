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
    deadline_us: AtomicI64,
    /// `PartitionGrace`: how long a workspace-confined job keeps working past its deadline when beats are lost.
    grace_us: AtomicI64,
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
                deadline_us: AtomicI64::new(secs_to_us(lease_until).unwrap_or(0)),
                grace_us: AtomicI64::new(0),
                stop,
                wake: Condvar::new(),
            }),
            clock,
        }
    }

    /// Cancels the job; the first cause is kept.
    pub fn cancel(&self, cause: CancelCause) {
        let mut slot = self.shared.cause.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(cause);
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

    /// The lease deadline in wall-clock microseconds.
    pub fn deadline(&self) -> TsUs {
        TsUs(self.shared.deadline_us.load(Ordering::SeqCst))
    }

    fn set_deadline_us(&self, us: i64) {
        self.shared.deadline_us.store(us, Ordering::SeqCst);
    }

    /// True once the clock reached the deadline minus the margin.
    pub fn past_margin(&self) -> bool {
        let margin = SELF_CANCEL_MARGIN.as_micros() as i64;
        let grace = self.shared.grace_us.load(Ordering::SeqCst);
        self.clock.now().0 >= self.deadline().0.saturating_add(grace).saturating_sub(margin)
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
}
