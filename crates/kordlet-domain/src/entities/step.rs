//! Entity `step`: v1's job, one phase instance of a run. Its attempts are the leases it was granted.

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::entities::run::{text_of, v1_entity};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("step");

/// A step's status: v1's six written job statuses plus `parked` and `superseded` (written only with flags on).
///
/// v1 tests for `lost` in about ten places and never writes it; an imported `lost` stays verbatim in `ext`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Blocked,
    Cancelled,
    Parked,
    Superseded,
}

impl StepStatus {
    /// Every status, v1's first.
    pub const ALL: [StepStatus; 8] = [
        StepStatus::Queued,
        StepStatus::Running,
        StepStatus::Succeeded,
        StepStatus::Failed,
        StepStatus::Blocked,
        StepStatus::Cancelled,
        StepStatus::Parked,
        StepStatus::Superseded,
    ];

    /// The stored text.
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Queued => "queued",
            StepStatus::Running => "running",
            StepStatus::Succeeded => "succeeded",
            StepStatus::Failed => "failed",
            StepStatus::Blocked => "blocked",
            StepStatus::Cancelled => "cancelled",
            StepStatus::Parked => "parked",
            StepStatus::Superseded => "superseded",
        }
    }

    /// Parses the stored text.
    pub fn parse(text: &str) -> Option<StepStatus> {
        StepStatus::ALL.into_iter().find(|s| s.as_str() == text)
    }

    /// Whether v1 ever writes it.
    pub fn is_v1(self) -> bool {
        !matches!(self, StepStatus::Parked | StepStatus::Superseded)
    }
}

v1_entity! {
    /// A `jobs.data` row (R:kordlet-core-state section 3; shape of `_job`, `controller.py:181-214`).
    ///
    /// `lease_token` is typed so the importer can move it out: the journal holds only its hash (`ARCHITECTURE.md`
    /// 10.2) and the plaintext lives in the private token file.
    pub struct Step [KIND] {
        id: String,
        run_id: String,
        project: String,
        stage: String,
        title: String,
        prompt: String,
        harness: String,
        requested_harness: String,
        status: StepStatus,
        depends_on: Vec<String>,
        result: Map<String, Value>,
        attempt: i64,
        max_attempts: i64,
        worker_id: String,
        machine: String,
        lease_token: String,
        lease_until: Number,
        started_at: String,
        completed_at: String,
        created_at: String,
        cycle: i64,
        requirements: Map<String, Value>,
        limits: Map<String, Value>,
        source_context: Value,
        evidence_only: bool,
        evidence_workers: Vec<String>,
        evidence_context_sha256: String,
        environment: String,
        deploy_head: String,
        lease_fenced: bool,
        outcome_reconciled: bool,
        outcome_reconciled_by: String,
        recovery_target: Map<String, Value>,
        recovery_failure_id: String,
        recovery_action: String,
        recovery_not_before: Number,
        recovery_queue_since: Number,
        recovery_original_prompt: String,
        attempt_history: Vec<Value>,
        failed_workers: Vec<String>,
        routing: Value,
        routing_pending: Value,
        harness_fallback: Value,
        harness_profile: Value,
        dispatch_blocked: bool,
        dispatch_reason: String,
        dispatch_message: String,
        dispatch_workspace: Value,
        context: Vec<Value>,
        steering: Vec<Value>,
        result_hash: String,
        repair_bundle: Value,
        merge_bundles: Vec<Value>,
        repair_from_job_id: String,
        repair_checkpoint_job_id: String,
        repair_checkpoint_head: String,
        operator_repair: Value,
        publication_pending: Value,
        publication_polling: Value,
        publication_not_before: Number,
        publication_verification_only: bool,
        operator_verification_until: Number,
        publication_lease_context: Value,
        observed_publication: Value,
        ci_source_repair_required: bool,
        ci_autofix: bool,
        publication_title: String,
        request_message_id: String,
        answer_message_id: String,
        brainstorm_wait_deadline: Number,
        session_id: String,
        external: bool,
    }
}

impl Step {
    /// The status, when it is one this binary knows.
    pub fn status(&self) -> Option<StepStatus> {
        self.status.get().copied()
    }

    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    /// The run id, or the empty string.
    pub fn run_id(&self) -> &str {
        self.run_id.as_deref().unwrap_or_default()
    }

    /// The stage (v1's phase name), or the empty string.
    pub fn stage(&self) -> &str {
        self.stage.as_deref().unwrap_or_default()
    }

    /// The attempt number; v1 starts at 0 and adds one per lease.
    pub fn attempt(&self) -> i64 {
        self.attempt.value_or(0)
    }
}

fn by_run(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "run_id")
}

fn by_status(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "status")
}

fn by_worker(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "worker_id")
}

/// Registration point: the indexes this entity declares. `step_run` is v1's `jobs_run`.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: "step_run",
            kind: KIND,
            columns: &["run_id"],
            extract: by_run,
        },
        IndexSpec {
            name: "step_status",
            kind: KIND,
            columns: &["status"],
            extract: by_status,
        },
        IndexSpec {
            name: "step_worker",
            kind: KIND,
            columns: &["worker_id"],
            extract: by_worker,
        },
    ]
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::entities::run::V1Entity;
    use crate::entities::run::testing::{assert_round_trip, v1_row};

    #[test]
    fn statuses_round_trip() {
        for status in StepStatus::ALL {
            assert_eq!(StepStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(StepStatus::ALL.into_iter().filter(|s| s.is_v1()).count(), 6);
        assert_eq!(StepStatus::parse("lost"), None);
    }

    #[test]
    fn a_fresh_v1_job_round_trips() {
        // The shape `_job` writes (controller.py:189-199), with Python's nulls and a float deadline.
        let row = json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan", "title": "Plan",
            "prompt": "p", "harness": "codex", "status": "queued", "depends_on": [], "result": {}, "attempt": 0,
            "requested_harness": "codex", "max_attempts": 2, "worker_id": null, "lease_token": null,
            "lease_until": null, "created_at": "2026-01-01T00:00:00Z", "cycle": 0, "requirements": {},
            "limits": {"timeout_s": 1800}});
        let step = Step::from_v1(&row).unwrap();
        assert_eq!(step.status(), Some(StepStatus::Queued));
        assert!(step.worker_id.is_null());
        assert_eq!(step.attempt(), 0);
        assert_eq!(step.stage(), "plan");
        assert!(step.ext.is_empty());
        assert_round_trip::<Step>(&row);
        let running = Step::from_v1(&json!({"status": "lost", "lease_until": 1700000090.25})).unwrap();
        assert_eq!(running.ext.get("status"), Some(&json!("lost")));
        assert_eq!(
            running.lease_until.get().and_then(Number::as_f64),
            Some(1_700_000_090.25)
        );
    }

    #[test]
    fn indexes_follow_run_status_and_worker() {
        let doc = json!({"run_id": "run-1", "status": "running", "worker_id": null});
        let specs = indexes();
        assert_eq!(specs[0].key(&doc), Some(vec![IndexArg::from("run-1")]));
        assert_eq!(specs[1].key(&doc), Some(vec![IndexArg::from("running")]));
        assert_eq!(specs[2].key(&doc), None);
    }

    proptest! {
        #[test]
        fn synthetic_jobs_round_trip(row in v1_row(<Step as V1Entity>::FIELDS)) {
            assert_round_trip::<Step>(&row);
        }
    }
}
