//! The reactor and the outbox: what runs after a commit besides the bus and `LiveState`.
//!
//! The reactor calls the pure `kordlet_domain::react` on `LiveState` with the envelopes just applied and submits
//! what it returns as new commands. Nothing polls. A reactor that panics is caught: the panic is logged, recorded as
//! `system.invariant_violation` and the controller goes on. The reactor never sees `system.invariant_violation`
//! events, and the shell records at most one violation per invariant per [`VIOLATION_INTERVAL_US`] (counting the
//! ones it suppressed), so a failure driven by state rather than by one event cannot feed itself through the journal.
//!
//! The outbox routes each `Outbound` item to the service that performs it, by name: `Outbound::Service` names its
//! service, `Outbound::RouteChoice` goes to [`ROUTER_SERVICE`] and `Outbound::Worker` to [`WORKER_SERVICE`]. A
//! service takes its receiver once with `Handle::outbox`. Items for a service that has not taken its receiver yet
//! are kept (at most [`OUTBOX_BUFFER`] per service, oldest dropped first) and handed over when it does. Outbound
//! items are not durable: a decider that needs an answer keeps a timer or re-emits on the next tick.

use std::collections::{HashMap, VecDeque};

use kordlet_domain::Submission;
use kordlet_types::{Flags, TsUs};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use kordlet_domain::engine::Outbound;
use kordlet_types::events::system::{InvariantViolation, SystemEvent};
use kordlet_types::{Envelope, Event, NewEvent};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::startup::Core;

/// The service that asks the external router (`router_choice.rs`).
pub const ROUTER_SERVICE: &str = "router_choice";
/// The service that delivers messages to workers on their next contact.
pub const WORKER_SERVICE: &str = "worker_messages";
/// Items kept per service that has not taken its receiver.
pub const OUTBOX_BUFFER: usize = 1024;
/// The shortest interval between two recorded violations of one invariant (one minute).
pub const VIOLATION_INTERVAL_US: u64 = 60_000_000;
/// The event kind the reactor never reacts to.
pub const INVARIANT_VIOLATION_KIND: &str = "system.invariant_violation";

/// The pure reactor the post-commit stage calls; `kordlet_domain::react` unless a test plants another.
pub type Reactor =
    fn(&dyn kordlet_domain::View, &[Envelope], TsUs, &Flags, &kordlet_domain::config::Config) -> Vec<Submission>;

/// Rate limit of the shell's own invariant violations, per invariant.
#[derive(Default)]
pub struct ViolationLimiter {
    last: Mutex<HashMap<String, (u64, u64)>>,
}

impl ViolationLimiter {
    /// Whether a violation of `invariant` at monotonic time `now_us` is recorded; when it is, answers how many were
    /// suppressed since the last recorded one.
    pub fn admit(&self, invariant: &str, now_us: u64) -> Option<u64> {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        match last.get_mut(invariant) {
            Some((at, suppressed)) if now_us.saturating_sub(*at) < VIOLATION_INTERVAL_US => {
                *suppressed += 1;
                None
            }
            Some((at, suppressed)) => {
                let n = *suppressed;
                *at = now_us;
                *suppressed = 0;
                Some(n)
            }
            None => {
                last.insert(invariant.to_string(), (now_us, 0));
                Some(0)
            }
        }
    }
}

/// The service an outbound item goes to.
pub fn service_of(o: &Outbound) -> &str {
    match o {
        Outbound::RouteChoice { .. } => ROUTER_SERVICE,
        Outbound::Worker { .. } => WORKER_SERVICE,
        Outbound::Service { service, .. } => service,
    }
}

enum Route {
    Waiting(VecDeque<Outbound>),
    Live(mpsc::UnboundedSender<Outbound>),
}

/// Routes outbound items to services by name.
#[derive(Default)]
pub struct Outbox {
    routes: Mutex<HashMap<String, Route>>,
}

impl Outbox {
    /// An outbox with no service attached.
    pub fn new() -> Outbox {
        Outbox::default()
    }

    /// Hands an item to its service, or keeps it until the service takes its receiver.
    pub fn dispatch(&self, o: Outbound) {
        let name = service_of(&o).to_string();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let route = routes
            .entry(name.clone())
            .or_insert_with(|| Route::Waiting(VecDeque::new()));
        match route {
            Route::Live(tx) => {
                if let Err(mpsc::error::SendError(o)) = tx.send(o) {
                    // The service stopped: keep the item for a restarted one.
                    let mut q = VecDeque::new();
                    q.push_back(o);
                    *route = Route::Waiting(q);
                }
            }
            Route::Waiting(q) => {
                q.push_back(o);
                if q.len() > OUTBOX_BUFFER {
                    q.pop_front();
                    tracing::warn!(service = %name, "an outbound item was dropped: its service is not running");
                }
            }
        }
    }

    /// The receiver of a service's items, with everything kept for it so far. Taking it again replaces the old one.
    pub fn take(&self, service: &str) -> mpsc::UnboundedReceiver<Outbound> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(Route::Waiting(q)) = routes.remove(service) {
            for o in q {
                let _ = tx.send(o);
            }
        }
        routes.insert(service.to_string(), Route::Live(tx));
        rx
    }

    /// Items kept for a service that has not taken its receiver.
    pub fn waiting(&self, service: &str) -> usize {
        match self.routes.lock().unwrap_or_else(|p| p.into_inner()).get(service) {
            Some(Route::Waiting(q)) => q.len(),
            _ => 0,
        }
    }
}

/// Runs the pure reactor on what was just applied and submits its output.
pub(crate) fn react(core: &Arc<Core>, applied: &[Envelope]) {
    let owned: Vec<Envelope>;
    let applied = if applied.iter().any(|e| e.kind == INVARIANT_VIOLATION_KIND) {
        owned = applied
            .iter()
            .filter(|e| e.kind != INVARIANT_VIOLATION_KIND)
            .cloned()
            .collect();
        &owned[..]
    } else {
        applied
    };
    if applied.is_empty() {
        return;
    }
    let now = core.engine.clock.now();
    let live: &crate::LiveState = &core.live;
    let reactor = core.reactor;
    let reacted = catch_unwind(AssertUnwindSafe(|| {
        reactor(live, applied, now, &core.cfg.flags, &core.cfg.domain)
    }));
    match reacted {
        Ok(subs) => {
            for sub in subs {
                let below = !crate::disk_guard::starts_new_work(&sub.command);
                core.ingress.submit_detached(sub, below);
            }
        }
        Err(_) => {
            tracing::error!("the reactor panicked; its output for this commit is lost");
            record_violation(core, "reactor_panicked", applied.last().map(|e| e.seq));
        }
    }
}

/// Journals `system.invariant_violation` for a failure of the shell itself, at most once per invariant per
/// [`VIOLATION_INTERVAL_US`]; the next recorded one carries the number suppressed in between.
pub(crate) fn record_violation(core: &Core, invariant: &str, seq: Option<i64>) {
    let Some(suppressed) = core.violations.admit(invariant, core.engine.clock.monotonic_us()) else {
        tracing::warn!(
            invariant,
            "an invariant violation was not journaled: one was recorded less than a minute ago"
        );
        return;
    };
    let mut detail = Map::new();
    if let Some(seq) = seq {
        detail.insert("seq".into(), Value::from(seq));
    }
    if suppressed > 0 {
        detail.insert("suppressed".into(), Value::from(suppressed));
    }
    let event = NewEvent {
        stream: "system:invariants".into(),
        event: Event::System(SystemEvent::InvariantViolation(InvariantViolation {
            invariant: invariant.to_string(),
            subject: None,
            detail,
        })),
        actor: "system".into(),
        cause: None,
        corr: None,
    };
    let now = core.engine.clock.now();
    drop(core.ingress.shell(
        Box::new(move |_, tx, _| crate::writer_loop::append_shell_events(tx, vec![event], now)),
        true,
    ));
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn item(service: &str, n: i64) -> Outbound {
        Outbound::Service {
            service: service.into(),
            payload: json!(n),
        }
    }

    #[test]
    fn items_wait_for_their_service_and_then_flow() {
        let outbox = Outbox::new();
        outbox.dispatch(item("push", 1));
        outbox.dispatch(Outbound::Worker {
            worker_id: "worker-1".into(),
            message: json!({}),
        });
        assert_eq!(outbox.waiting("push"), 1);
        assert_eq!(outbox.waiting(WORKER_SERVICE), 1);
        let mut rx = outbox.take("push");
        outbox.dispatch(item("push", 2));
        assert_eq!(rx.try_recv().ok(), Some(item("push", 1)));
        assert_eq!(rx.try_recv().ok(), Some(item("push", 2)));
        assert_eq!(outbox.waiting("push"), 0);
        drop(rx);
        outbox.dispatch(item("push", 3));
        assert_eq!(outbox.waiting("push"), 1, "a stopped service's items are kept");
    }

    #[test]
    fn violations_are_recorded_once_a_minute_with_a_count() {
        let limiter = ViolationLimiter::default();
        assert_eq!(limiter.admit("a", 0), Some(0));
        assert_eq!(limiter.admit("a", 1_000), None);
        assert_eq!(limiter.admit("b", 1_000), Some(0), "per invariant");
        assert_eq!(limiter.admit("a", 2_000), None);
        assert_eq!(limiter.admit("a", VIOLATION_INTERVAL_US + 1), Some(2));
        assert_eq!(limiter.admit("a", VIOLATION_INTERVAL_US + 2), None);
    }

    #[test]
    fn a_service_that_never_starts_keeps_only_the_newest_items() {
        let outbox = Outbox::new();
        for n in 0..(OUTBOX_BUFFER as i64 + 5) {
            outbox.dispatch(item("probe", n));
        }
        assert_eq!(outbox.waiting("probe"), OUTBOX_BUFFER);
        let mut rx = outbox.take("probe");
        assert_eq!(rx.try_recv().ok(), Some(item("probe", 5)));
        assert_eq!(
            service_of(&Outbound::RouteChoice {
                ticket: "t".into(),
                step_id: "s".into(),
                request: json!({}),
            }),
            ROUTER_SERVICE
        );
    }
}
