//! Entity `step`: v1's job, one phase instance of a run. Its attempts are the leases it was granted.

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::entities::run::{Field, text_of, v1_entity};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("step");

/// The stage of a candidate replay step (P7-03, P7-04): offered only to a worker that attests egress enforcement and
/// a fresh canary, and only while custody is isolated (`crate::sched::eligible::replay_allows`); only its session's
/// model turns are relayed to the custody process.
pub const REPLAY_STAGE: &str = "replay";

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
    /// A `jobs.data` row (`swarmhub/store.py:37`; shape of `_job`, `controller.py:181-214`).
    ///
    /// `lease_token` is typed so the importer can move it out: the journal holds only its hash (`ARCHITECTURE.md`
    /// 10.2), in `lease_token_sha256` (lower hex, a v2 key v1 never writes), and the plaintext lives in the private
    /// token file. The grant writes the hash (P1-02); a check after the step left `running` (a cancelled
    /// acknowledgement, an idempotent completion replay) reads it here, because the `lease_state` row is gone.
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
        lease_token_sha256: String,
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

/// The keys `_public_job` (`controller.py:308-313`) never shows: the lease token, the private context reference and
/// its digest, the dispatch workspace and the publication lease context. `lease_token_sha256` is v2's and is not
/// shown either.
pub const PRIVATE_FIELDS: [&str; 6] = [
    "lease_token",
    "private_context_ref",
    "private_context_ref_sha256",
    "dispatch_workspace",
    "publication_lease_context",
    "lease_token_sha256",
];

/// v1 `_job`'s bounds (`controller.py:192, 197-198`): `max_attempts` is clamped to 1..=3 and `limits.timeout_s` to
/// 30..=14,400 seconds.
pub const MAX_ATTEMPTS_RANGE: (i64, i64) = (1, 3);
/// See [`MAX_ATTEMPTS_RANGE`].
pub const TIMEOUT_RANGE_S: (i64, i64) = (30, 14_400);

/// The inputs of a new queued step, as v1's `_job` reads them from its arguments, the run and the project policy.
/// Validation of the project policy values (v1's `int(...)`) is the caller's (`pipeline::queue_step`, P1-03).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewStep {
    pub id: String,
    pub run_id: String,
    pub project: String,
    pub stage: String,
    /// `None` or an empty title shows the stage capitalised, as Python's `str.capitalize`.
    pub title: Option<String>,
    pub prompt: String,
    /// `None` is written as `null`, as v1 does for a step no harness was chosen for yet.
    pub harness: Option<String>,
    pub depends_on: Vec<String>,
    pub cycle: i64,
    pub requirements: Map<String, Value>,
    pub created_at: String,
    /// The project's `max_attempts` (v1 default 2).
    pub max_attempts: Option<i64>,
    /// The project's `timeout_s` (v1 default 1,800).
    pub timeout_s: Option<i64>,
    /// The project's `implement_timeout_s` (v1 default `max(3600, timeout_s)`), read for `implement` steps only.
    pub implement_timeout_s: Option<i64>,
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}

impl Step {
    /// The document v1's `_job` writes (`controller.py:189-199`): queued, attempt 0, empty `depends_on`, `result`
    /// and `requirements` unless given, `null` worker and lease, and the clamped `max_attempts` and
    /// `limits.timeout_s`. The stage-specific keys v1 adds after (`source_context`, `evidence_only`,
    /// `publication_title`, `ci_autofix`, `ci_source_repair_required`) are the caller's.
    pub fn queued(new: NewStep) -> Step {
        let (lo, hi) = MAX_ATTEMPTS_RANGE;
        let max_attempts = new.max_attempts.unwrap_or(2).clamp(lo, hi);
        let timeout = new.timeout_s.unwrap_or(1800);
        let timeout = if new.stage == "implement" {
            new.implement_timeout_s.unwrap_or(timeout.max(3600))
        } else {
            timeout
        };
        let (lo, hi) = TIMEOUT_RANGE_S;
        let mut limits = Map::new();
        limits.insert("timeout_s".to_string(), Value::from(timeout.clamp(lo, hi)));
        Step {
            id: new.id.into(),
            run_id: new.run_id.into(),
            project: new.project.into(),
            // v1: `title or stage.capitalize()`, so an empty title falls back too.
            title: new
                .title
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| capitalize(&new.stage))
                .into(),
            stage: new.stage.into(),
            prompt: new.prompt.into(),
            harness: Field::from(new.harness.clone()),
            status: StepStatus::Queued.into(),
            depends_on: new.depends_on.into(),
            result: Map::new().into(),
            attempt: 0.into(),
            requested_harness: Field::from(new.harness),
            max_attempts: max_attempts.into(),
            worker_id: Field::Null,
            lease_token: Field::Null,
            lease_until: Field::Null,
            created_at: new.created_at.into(),
            cycle: new.cycle.into(),
            requirements: new.requirements.into(),
            limits: limits.into(),
            ..Step::default()
        }
    }

    /// v1 `_public_job` (`controller.py:308-313`): the document without [`PRIVATE_FIELDS`], plus `retry` (v1's
    /// `retry_advice(run, job)`) and, for an `answer` step, `dispatch` (v1's `_answer_dispatch`). Both are computed
    /// by their owners and passed in; `dispatch` is ignored for any other stage.
    pub fn public_v1(&self, retry: Value, dispatch: Option<Value>) -> Value {
        let mut public = match self.to_v1() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        for key in PRIVATE_FIELDS {
            public.remove(key);
        }
        public.insert("retry".to_string(), retry);
        if self.stage() == "answer" {
            public.insert("dispatch".to_string(), dispatch.unwrap_or(Value::Null));
        }
        Value::Object(public)
    }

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

/// The index of the steps that `expiry`'s recovery pass, which runs on every claim and tick, may still have work for
/// apart from the running ones, by reason: `brainstorm` for a brainstorm step that has no wait deadline yet or is
/// queued, and `answer` for a failed answer step (failed, blocked or lost) whose answer message was never written.
/// The name carries a version: the index is a condition, not a field copy, and a table is rebuilt only when its
/// name or columns change, so bump the suffix whenever the condition that fills it changes.
pub const RECOVER_INDEX: &str = "step_recover_v1";

fn by_recover(doc: &Value) -> Vec<IndexArg> {
    let text = |key: &str| doc.get(key).and_then(Value::as_str);
    let reason = match text("stage") {
        Some("brainstorm") if doc.get("brainstorm_wait_deadline").is_none() || text("status") == Some("queued") => {
            "brainstorm"
        }
        Some("answer")
            if matches!(text("status"), Some("failed" | "blocked" | "lost"))
                && !doc.get("answer_message_id").is_some_and(crate::entities::run::truthy) =>
        {
            "answer"
        }
        _ => return Vec::new(),
    };
    vec![IndexArg::from(reason)]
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
        IndexSpec {
            name: RECOVER_INDEX,
            kind: KIND,
            columns: &["reason"],
            extract: by_recover,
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

    #[test]
    fn the_public_job_hides_every_private_field() {
        let canary = "lease-canary-7f3a9c";
        let mut row = json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "running"});
        for key in PRIVATE_FIELDS {
            row[key] = json!(format!("{canary}-{key}"));
        }
        row["dispatch_workspace"] = json!({"path": canary});
        let step = Step::from_v1(&row).unwrap();
        let public = step.public_v1(json!({"allowed": false}), Some(json!({"ignored": true})));
        let text = public.to_string();
        assert!(!text.contains(canary), "{text}");
        for key in PRIVATE_FIELDS {
            assert!(public.get(key).is_none(), "{key}");
        }
        assert_eq!(public["retry"], json!({"allowed": false}));
        assert!(public.get("dispatch").is_none(), "only answer steps show dispatch");
        assert_eq!(public["status"], json!("running"));
        let answer = Step::from_v1(&json!({"id": "job-2", "stage": "answer", "lease_token": canary})).unwrap();
        let public = answer.public_v1(Value::Null, Some(json!({"workers": []})));
        assert_eq!(public["dispatch"], json!({"workers": []}));
        assert!(!public.to_string().contains(canary));
    }

    #[test]
    fn a_queued_step_has_v1_defaults_and_clamps() {
        let base = NewStep {
            id: "job-1".into(),
            run_id: "run-1".into(),
            project: "demo".into(),
            stage: "plan".into(),
            prompt: "p".into(),
            harness: Some("codex".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            ..NewStep::default()
        };
        let step = Step::queued(base.clone());
        assert_eq!(
            step.to_v1(),
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan", "title": "Plan",
                "prompt": "p", "harness": "codex", "status": "queued", "depends_on": [], "result": {}, "attempt": 0,
                "requested_harness": "codex", "max_attempts": 2, "worker_id": null, "lease_token": null,
                "lease_until": null, "created_at": "2026-01-01T00:00:00Z", "cycle": 0, "requirements": {},
                "limits": {"timeout_s": 1800}})
        );
        let timeout = |stage: &str, timeout_s, implement_timeout_s| {
            let step = Step::queued(NewStep {
                stage: stage.into(),
                timeout_s,
                implement_timeout_s,
                ..base.clone()
            });
            step.limits
                .get()
                .and_then(|l| l.get("timeout_s"))
                .and_then(Value::as_i64)
        };
        let title = |title: Option<&str>| {
            Step::queued(NewStep {
                title: title.map(str::to_string),
                stage: "implement".into(),
                ..base.clone()
            })
            .title
            .get()
            .cloned()
        };
        assert_eq!(title(Some("")).as_deref(), Some("Implement"));
        assert_eq!(title(None).as_deref(), Some("Implement"));
        assert_eq!(title(Some("Fix it")).as_deref(), Some("Fix it"));
        assert_eq!(timeout("test", Some(5), None), Some(30));
        assert_eq!(timeout("test", Some(99_999), None), Some(14_400));
        assert_eq!(timeout("implement", None, None), Some(3600));
        assert_eq!(timeout("implement", Some(7200), None), Some(7200));
        assert_eq!(timeout("implement", Some(7200), Some(60)), Some(60));
        assert_eq!(timeout("implement", None, Some(1)), Some(30));
        for (given, want) in [(Some(0), 1), (Some(9), 3), (Some(3), 3), (None, 2)] {
            let step = Step::queued(NewStep {
                max_attempts: given,
                ..base.clone()
            });
            assert_eq!(step.max_attempts.get().copied(), Some(want));
        }
        let unnamed = Step::queued(NewStep {
            stage: "mERGE".into(),
            harness: None,
            ..base
        });
        assert_eq!(unnamed.title.as_deref(), Some("Merge"));
        assert!(unnamed.harness.is_null() && unnamed.requested_harness.is_null());
    }

    proptest! {
        #[test]
        fn synthetic_jobs_round_trip(row in v1_row(<Step as V1Entity>::FIELDS)) {
            assert_round_trip::<Step>(&row);
        }
    }
}
