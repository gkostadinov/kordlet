//! The watchdog: a 10-second sweep that keeps the liveness invariant (`ARCHITECTURE.md` 4.9). Flag `WaitsStops`.
//!
//! Each sweep, on the live state:
//!
//! - a wait whose look-again time came is cleared by its timer (the run is reopened and its blocking step retried), and
//!   an owner stop that went unanswered is escalated (the next reminder: 15 minutes, 2 hours, then daily);
//! - a non-terminal run that holds none of L1 to L4 (`kordlet_domain::liveness`) is recorded as
//!   `system.invariant_violation` with the run as its subject, once per run per hour.
//!
//! The sweep runs only with the flag on: in parity mode v1's `blocked` is terminal and its owner-waiting statuses
//! are not stalls, and a sidecar never writes.

use std::collections::HashMap;
use std::time::Duration;

use kordlet_domain::liveness;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_types::events::system::{InvariantViolation, SystemEvent};
use kordlet_types::{Event, Flag, NewEvent, TsUs};
use serde_json::{Map, Value};

/// How often the sweep runs.
pub const SWEEP: Duration = Duration::from_secs(10);
/// A violation on the same run is recorded again after this long.
pub const REPEAT_US: i64 = 3600 * TsUs::SECOND;
/// The service's name.
pub const SERVICE: &str = "watchdog";

/// Which runs were recorded when, so a stalled run is not recorded every ten seconds.
#[derive(Debug, Default)]
pub struct Recorded(HashMap<String, i64>);

impl Recorded {
    /// The violations to record now.
    pub fn fresh(&mut self, found: Vec<liveness::Violation>, now: TsUs) -> Vec<liveness::Violation> {
        self.0.retain(|run, _| found.iter().any(|v| &v.run_id == run));
        found
            .into_iter()
            .filter(|v| match self.0.get(&v.run_id) {
                Some(at) if now.0 - at < REPEAT_US => false,
                _ => {
                    self.0.insert(v.run_id.clone(), now.0);
                    true
                }
            })
            .collect()
    }
}

/// The `system.invariant_violation` event of a stalled run.
pub fn violation_event(v: &liveness::Violation) -> NewEvent {
    let mut detail = Map::new();
    detail.insert("status".into(), Value::String(v.status.clone()));
    detail.insert("holds".into(), Value::String("none of L1-L4".into()));
    NewEvent {
        stream: "system".to_string(),
        event: Event::System(SystemEvent::InvariantViolation(InvariantViolation {
            invariant: "liveness".into(),
            subject: Some(format!("run:{}", v.run_id)),
            detail,
        })),
        actor: "controller".into(),
        cause: None,
        corr: None,
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the sweep when `WaitsStops` is on.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::WaitsStops) {
        return None;
    }
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        let mut recorded = Recorded::default();
        loop {
            tokio::time::sleep(SWEEP).await;
            let now = clock.now();
            let live = handle.live();
            for (wait_id, owner) in kordlet_domain::wait::due(&*live, now) {
                let cmd = if owner {
                    kordlet_domain::wait::Cmd::Escalate { wait_id }
                } else {
                    kordlet_domain::wait::Cmd::Clear {
                        wait_id,
                        by: "timer".into(),
                    }
                };
                let _ = handle
                    .submit(Submission::new(Command::Wait(cmd), Actor::new("system")))
                    .await;
            }
            let found = recorded.fresh(liveness::check_liveness(&*live, now), now);
            if !found.is_empty() {
                let events: Vec<NewEvent> = found.iter().map(violation_event).collect();
                let journal = handle.journal().clone();
                let _ = tokio::task::spawn_blocking(move || {
                    journal
                        .writer()
                        .submit(move |tx| tx.append(events, now).map(|_| ()))
                        .wait()
                })
                .await;
            }
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(run: &str) -> liveness::Violation {
        liveness::Violation {
            run_id: run.into(),
            status: "implementing".into(),
        }
    }

    #[test]
    fn a_stalled_run_is_recorded_once_an_hour_and_again_after_it_recovered_and_stalled() {
        let mut r = Recorded::default();
        let t = TsUs(1_000 * TsUs::SECOND);
        assert_eq!(r.fresh(vec![v("run-1")], t).len(), 1);
        assert!(r.fresh(vec![v("run-1")], TsUs(t.0 + 10 * TsUs::SECOND)).is_empty());
        assert_eq!(r.fresh(vec![v("run-1")], TsUs(t.0 + REPEAT_US)).len(), 1);
        // It recovered (not found), then stalled again: recorded at once.
        assert!(r.fresh(vec![], TsUs(t.0 + REPEAT_US + 1)).is_empty());
        assert_eq!(r.fresh(vec![v("run-1")], TsUs(t.0 + REPEAT_US + 2)).len(), 1);
        let e = violation_event(&v("run-9"));
        assert_eq!(e.event.kind(), "system.invariant_violation");
    }
}
