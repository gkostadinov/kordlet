//! The interactive lane: context-only answers claimed beside the serial main lane.
//!
//! Ported from v1 `_interactive_job` and `_interactive_loop` (`swarmhub/worker.py:2289-2318`). The lane claims with
//! `{"lane": "interactive"}` every poll interval. Only an older, lane-unaware controller hands it something other
//! than a context-only answer; that lease is real, so the job goes to the main lane and this lane stops polling.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::run_loop::{JobRunner, Supervisor};

/// Jobs the interactive lane hands to the main lane.
pub type Handoff = Arc<Mutex<VecDeque<Value>>>;

/// The lane's switches.
#[derive(Debug)]
pub struct Lane {
    enabled: AtomicBool,
    busy: AtomicBool,
}

impl Lane {
    pub fn new(enabled: bool) -> Self {
        Lane {
            enabled: AtomicBool::new(enabled),
            busy: AtomicBool::new(false),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Whether an interactive answer is running.
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

fn falsy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        Some(Value::Bool(true)) => false,
    }
}

/// A context-only answer: stage `answer`, `evidence_only` true, and no workspace, project configuration or context.
pub fn is_interactive_job(job: &Value) -> bool {
    job.get("stage").and_then(Value::as_str) == Some("answer")
        && job.get("evidence_only") == Some(&Value::Bool(true))
        && falsy(job.get("workspace"))
        && falsy(job.get("project_config"))
        && falsy(job.get("context"))
}

/// Runs the lane until `done`, the worker stops, or the lane disables itself.
pub fn run_lane(
    sup: &Supervisor,
    runner: &mut dyn JobRunner,
    poll: Duration,
    done: &AtomicBool,
    handoff: &Handoff,
    lane: &Lane,
) {
    loop {
        let stopping = || done.load(Ordering::SeqCst) || sup.stop.load(Ordering::SeqCst);
        sup.waiter.wait(poll, &stopping);
        if stopping() || !lane.enabled() {
            return;
        }
        let job = match sup.client.claim(Some("interactive")) {
            Ok(Some(job)) => job,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(status = e.status, "interactive lane claim did not complete");
                continue;
            }
        };
        if !is_interactive_job(&job) {
            tracing::warn!("interactive lane received a non-answer job; handing it to the main lane");
            lane.enabled.store(false, Ordering::SeqCst);
            handoff.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
            return;
        }
        lane.busy.store(true, Ordering::SeqCst);
        if let Err(e) = sup.run_job(job, runner) {
            tracing::warn!(status = e.status, "interactive answer did not complete");
        }
        lane.busy.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::lease::tests::ManualClock;
    use crate::run_loop::tests::{ManualWaiter, runtime, stub};
    use crate::v1_client::V1Client;
    use crate::v1_client::fake::FakeController;

    #[test]
    fn only_context_only_answers_are_interactive() {
        assert!(is_interactive_job(
            &json!({"stage": "answer", "evidence_only": true, "context": {}})
        ));
        assert!(!is_interactive_job(
            &json!({"stage": "answer", "evidence_only": true, "workspace": {"x": 1}})
        ));
        assert!(!is_interactive_job(
            &json!({"stage": "implement", "evidence_only": true})
        ));
        assert!(!is_interactive_job(&json!({"stage": "answer"})));
    }

    #[test]
    fn a_non_answer_job_goes_to_the_main_lane_and_the_lane_stops() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::at_secs(1_000_000);
        let fake = FakeController::new();
        fake.answer("/claim", Ok(json!({"job": null})));
        fake.answer(
            "/claim",
            Ok(json!({"job": {"id": "j9", "stage": "implement", "lease_token": "t"}})),
        );
        let sup = Supervisor {
            client: V1Client::new(fake.clone(), "worker-1"),
            clock: clock.clone(),
            waiter: Arc::new(ManualWaiter(clock.clone())),
            runtime: runtime().handle().clone(),
            receipts: Arc::new(crate::receipts::Receipts::open(dir.path()).unwrap()),
            stop: Arc::new(AtomicBool::new(false)),
            heartbeat_fields: Arc::new(serde_json::Map::new),
            computer_use: None,
            secrets: vec![],
        };
        let handoff: Handoff = Arc::default();
        let lane = Lane::new(true);
        let (mut runner, ran) = stub(true);
        run_lane(
            &sup,
            runner.as_mut(),
            Duration::from_secs(3),
            &AtomicBool::new(false),
            &handoff,
            &lane,
        );
        assert!(!lane.enabled());
        assert_eq!(handoff.lock().unwrap().front().unwrap()["id"], "j9");
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(fake.bodies("/claim")[0], json!({"lane": "interactive"}));
    }
}
