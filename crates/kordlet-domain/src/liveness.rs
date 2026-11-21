//! The liveness invariant: no run is silently stalled (`ARCHITECTURE.md` 4.9).
//!
//! For every run that is not terminal, at least one holds:
//!
//! - **L1** a step has a live attempt: a running step whose lease has not passed and whose worker was seen within the
//!   freshness window, or one inside its partition grace (`PartitionGrace`: the worker is unseen on purpose, and
//!   expiry fences it when the grace ends);
//! - **L2** something will re-evaluate the run: a recovery or publication wait with a time (v1 keeps these in the
//!   run's `recovery` and `publication_wait` sub-objects, which the two-second clock looks at);
//! - **L3** an open `wait` exists whose clearing party is known (every wait names one, `crate::wait`);
//! - **L4** a step of the run is queued for the scheduler.
//!
//! [`check_liveness`] lists the runs where none holds. The watchdog repairs and records them; the simulator asserts
//! there are none.

use kordlet_types::{IndexArg, TsUs};
use serde::Serialize;
use serde_json::Value;

use crate::entities::run::RunStatus;
use crate::view::View;

/// v1's worker freshness window.
pub const FRESH_S: i64 = 45;

/// A run that holds none of L1 to L4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub run_id: String,
    pub status: String,
}

fn live_attempt(view: &dyn View, run_id: &str, now: TsUs) -> bool {
    view.steps_of_run(run_id).iter().any(|s| {
        let doc = s.to_v1();
        if doc.get("status").and_then(Value::as_str) != Some("running") {
            return false;
        }
        if matches!(crate::lease::attempt_state(view, s, now), "disconnected" | "suspended") {
            return true;
        }
        let id = doc.get("id").and_then(Value::as_str).unwrap_or_default();
        let leased = view.lease(id).is_some_and(|l| l.lease_until_us as i64 > now.0);
        let fresh = doc
            .get("worker_id")
            .and_then(Value::as_str)
            .and_then(|w| view.worker_seen(w))
            .is_some_and(|seen| now.0 - seen.0 <= FRESH_S * TsUs::SECOND);
        leased && fresh
    })
}

fn scheduled(run: &Value) -> bool {
    let waiting = |key: &str| {
        run.get(key)
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "waiting" | "queued" | "running"))
    };
    waiting("recovery") || waiting("publication_wait") || waiting("ci_recovery")
}

fn open_wait(view: &dyn View, run_id: &str) -> bool {
    view.query(crate::entities::wait::RUN_INDEX, &[IndexArg::from(run_id)])
        .iter()
        .any(|w| w.doc.get("status").and_then(Value::as_str) == Some("open") && w.doc.get("clears_by").is_some())
}

fn queued(view: &dyn View, run_id: &str) -> bool {
    view.steps_of_run(run_id)
        .iter()
        .any(|s| s.to_v1().get("status").and_then(Value::as_str) == Some("queued"))
}

/// The non-terminal runs that hold none of L1 to L4. Runs v1 finishes in a status that waits for the owner by design
/// (`verified`, `planned`, `implemented`, `tested`, `brainstorm_ready`) are not stalls: the owner's next move is what
/// they wait for, and their card shows it.
pub fn check_liveness(view: &dyn View, now: TsUs) -> Vec<Violation> {
    view.nonterminal_runs()
        .into_iter()
        .filter_map(|run| {
            let doc = run.to_v1();
            let id = doc.get("id").and_then(Value::as_str)?.to_string();
            let status = run.status();
            if matches!(
                status,
                Some(
                    RunStatus::Verified
                        | RunStatus::Planned
                        | RunStatus::Implemented
                        | RunStatus::Tested
                        | RunStatus::BrainstormReady
                )
            ) {
                return None;
            }
            let holds = live_attempt(view, &id, now) || scheduled(&doc) || open_wait(view, &id) || queued(view, &id);
            (!holds).then(|| Violation {
                run_id: id,
                status: status.map(|s| s.as_str().to_string()).unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::entities::run::{BlockCause, Run};
    use crate::entities::step::Step;
    use crate::pipeline::testing::World;

    #[test]
    fn a_parked_run_lives_by_its_wait_and_a_run_with_nothing_is_a_violation() {
        let mut world = World::new();
        world.flags.set(kordlet_types::Flag::WaitsStops, true);
        let run = Run::from_v1(&json!({"id": "run-1", "status": "implementing", "project": "demo"})).unwrap();
        world.view.put(&run);
        // Implementing with no step at all: nothing will move it.
        assert_eq!(
            check_liveness(&world.view, world.now),
            vec![Violation {
                run_id: "run-1".into(),
                status: "implementing".into()
            }]
        );
        // A queued step is L4.
        let step = Step::from_v1(&json!({"id": "job-1", "run_id": "run-1", "status": "queued", "stage": "implement"}))
            .unwrap();
        world.view.put(&step);
        assert!(check_liveness(&world.view, world.now).is_empty());
        // Parked by a blocked finish: its open wait is L3.
        let blocked =
            Step::from_v1(&json!({"id": "job-1", "run_id": "run-1", "status": "blocked", "stage": "implement"}))
                .unwrap();
        world.view.put(&blocked);
        let events = crate::pipeline::finish_run(
            &mut world.ctx(),
            &run,
            RunStatus::Blocked,
            "x",
            Some(BlockCause::LeaseExpired),
        );
        world.apply(&events);
        assert_eq!(world.run("run-1").status(), Some(RunStatus::Parked));
        assert!(check_liveness(&world.view, world.now).is_empty());
        // A run waiting for the owner by design is not a stall.
        let verified = Run::from_v1(&json!({"id": "run-2", "status": "verified", "project": "demo"})).unwrap();
        world.view.put(&verified);
        assert!(check_liveness(&world.view, world.now).is_empty());
    }
}
