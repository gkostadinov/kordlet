//! The lead session's workflow rules (`ARCHITECTURE.md` 4.6, P4-12). Flags `LeadSession`, `ParallelGates`.
//!
//! * One warm session per card across implement, repair and integration: repair and integration are turns in it
//!   (`command::session`).
//! * The plan shares the lead session only when the executor's attestation has `per_turn_permission`; otherwise it
//!   is a separate read-only session. Either way the plan's permission is read-only ([`plan_arrangement`]).
//! * Gates (tests and review) start in parallel, unless the project has review evidence globs: the review then reads
//!   the test evidence, so tests run first ([`gate_order`]).
//! * Test failures and review findings are merged into one repair turn ([`merged_repair`]), and the re-review covers
//!   only the delta since the reviewed checkpoint, with the earlier findings attached ([`rereview`]).

use serde_json::{Map, Value, json};

/// Where the plan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanArrangement {
    /// A plan turn in the lead session, with the turn's permission set to read-only.
    SharedReadOnlyTurn,
    /// A separate read-only session.
    SeparateReadOnlySession,
}

impl PlanArrangement {
    /// The plan's permission, in both arrangements.
    pub fn permission(self) -> &'static str {
        "read_only"
    }
}

/// The arrangement for an executor's attestation.
pub fn plan_arrangement(attestation: &Value) -> PlanArrangement {
    if attestation.get("per_turn_permission").and_then(Value::as_bool) == Some(true) {
        PlanArrangement::SharedReadOnlyTurn
    } else {
        PlanArrangement::SeparateReadOnlySession
    }
}

/// How the gates start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOrder {
    Parallel,
    TestsFirst,
}

/// The project keys that make a review read test-produced evidence: `review_evidence_globs`, and v1's
/// `evidence_globs` (`swarmhub/projects.py`, a managed project's default `["*.png", "*.json"]`), under which every
/// stage but a brainstorm uploads the files it wrote and the review downloads those of the test at its head
/// (`swarmhub/review_evidence.py`).
pub const EVIDENCE_KEYS: [&str; 2] = ["review_evidence_globs", "evidence_globs"];

/// The gate order of a project (its policy document): sequential when it has review evidence globs or when
/// `ParallelGates` is off, parallel otherwise.
pub fn gate_order(project: &Value, parallel_gates: bool) -> GateOrder {
    let globs = EVIDENCE_KEYS.iter().any(|key| {
        project
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|g| !g.is_empty())
    });
    if parallel_gates && !globs {
        GateOrder::Parallel
    } else {
        GateOrder::TestsFirst
    }
}

/// The step field of a review started beside its cycle's test (`ParallelGates`): `{"test_job_id", "head",
/// "bundle"}`, the test it joins and the implementation it reviews, and `"stale": true` once its test checked out
/// another head. The flag decides only whether such a review is started; the join (`pipeline::try_advance`), the
/// workspace and expected commit, and the v1 mirror read this field, so they hold for a review started while the flag
/// was on after it is turned off. The mirror's rendering (`kordlet_compat_v1::mirror_map::gates`) runs on every
/// mirror build and handback, whatever the flags. The field lives until the join: a review its test joined is
/// rewritten as the review v1 would have queued, without it.
pub const PARALLEL_GATE: &str = "parallel_gate";

/// The test step field naming the review its parallel join settled on (`ParallelGates`): a test that is advanced again
/// (a CI-recovery resume, a re-evaluation) after its join queues nothing more.
pub const PARALLEL_JOINED: &str = "parallel_joined";

/// Whether a parallel review was found stale: its test checked out another head than the one it reviewed. Its outcome
/// is dropped (a failure never counts against `max_repairs`) and a fresh review of the tested head runs instead.
pub fn is_stale(gate: &Map<String, Value>) -> bool {
    gate.get("stale") == Some(&Value::Bool(true))
}

/// Whether a v1 job dict is a review whose parallel gate is still open (not joined): v1 would run it on its own terms,
/// so a mirror shows it cancelled while it has not started (`kordlet_compat_v1::mirror_map::gates`).
pub fn open_parallel_review(job: &Map<String, Value>) -> bool {
    job.get("stage").and_then(Value::as_str) == Some("review") && parallel_gate(job).is_some()
}

fn git_of<'v>(job: &'v Map<String, Value>, key: &str) -> &'v Value {
    job.get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("git"))
        .and_then(|g| g.get(key))
        .unwrap_or(&Value::Null)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The head and bundle a review started beside the test checks out, or `None` when the gates run in sequence: a
/// cycle whose succeeded implementations (`implementations`, v1 job dicts) end in more than one leaf is integrated by
/// the test (the worker applies every leaf bundle and the test's head is new), so its review must wait for the test's
/// head, as v1's does. A single leaf's head is what the test checks out and tests.
pub fn parallel_source(implementations: &[&Map<String, Value>]) -> Option<(Value, Value)> {
    let depended: Vec<&Value> = implementations
        .iter()
        .flat_map(|j| j.get("depends_on").and_then(Value::as_array).into_iter().flatten())
        .collect();
    let leaves: Vec<&&Map<String, Value>> = implementations
        .iter()
        .filter(|j| !depended.contains(&j.get("id").unwrap_or(&Value::Null)))
        .collect();
    let [leaf] = leaves.as_slice() else {
        return None;
    };
    let head = git_of(leaf, "head");
    if !matches!(head, Value::String(h) if !h.is_empty()) {
        return None;
    }
    let bundle = git_of(leaf, "bundle");
    Some((head.clone(), if truthy(bundle) { bundle.clone() } else { Value::Null }))
}

/// The [`PARALLEL_GATE`] record of a review step (a v1 job dict), when it was started beside its test.
pub fn parallel_gate(job: &Map<String, Value>) -> Option<&Map<String, Value>> {
    job.get(PARALLEL_GATE).and_then(Value::as_object).filter(|g| {
        g.get("test_job_id")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty())
    })
}

/// The test step a parallel review joins.
pub fn joined_test(gate: &Map<String, Value>) -> &str {
    gate.get("test_job_id").and_then(Value::as_str).unwrap_or_default()
}

/// Whether a test result tested exactly the head the parallel review reviewed; a test that integrated something else
/// leaves the review to be done again on the tested head, as v1's sequence does.
pub fn same_head(gate: &Map<String, Value>, test: &Map<String, Value>) -> bool {
    let reviewed = gate.get("head").unwrap_or(&Value::Null);
    truthy(reviewed) && git_of(test, "head") == reviewed
}

/// How far a gate's sibling is, for the join of two parallel gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sibling {
    /// Queued, running, blocked or parked: its outcome is still to come.
    Pending,
    Succeeded,
    Failed,
    /// Cancelled or superseded: it has no outcome to join.
    Gone,
}

impl Sibling {
    /// The state of a step status (v1 text).
    pub fn of(status: &str) -> Sibling {
        match status {
            "succeeded" => Sibling::Succeeded,
            "failed" => Sibling::Failed,
            "cancelled" | "superseded" => Sibling::Gone,
            _ => Sibling::Pending,
        }
    }
}

/// One repair turn for everything the gates found.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairTurn {
    /// Failing test names, from the test gate's result.
    pub failures: Vec<String>,
    /// Review findings, as the review gate reported them.
    pub findings: Vec<Value>,
}

impl RepairTurn {
    pub fn is_empty(&self) -> bool {
        self.failures.is_empty() && self.findings.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({"failures": self.failures, "findings": self.findings})
    }
}

fn list<'v>(v: &'v Value, path: &[&str]) -> Vec<&'v Value> {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(next) => cur = next,
            None => return Vec::new(),
        }
    }
    cur.as_array().map(|a| a.iter().collect()).unwrap_or_default()
}

/// Merges a test gate's and a review gate's results (v1 result shapes) into one repair turn.
pub fn merged_repair(test_result: &Value, review_result: &Value) -> RepairTurn {
    let failures = list(test_result, &["data", "failures"])
        .into_iter()
        .filter_map(|f| f.get("test").or(Some(f)).and_then(Value::as_str).map(str::to_string))
        .collect();
    let findings = list(review_result, &["data", "findings"])
        .into_iter()
        .cloned()
        .collect();
    RepairTurn { failures, findings }
}

/// What a re-review covers: the delta since the reviewed checkpoint, with the earlier findings attached.
pub fn rereview(reviewed_checkpoint: &str, head: &str, earlier: &[Value]) -> Value {
    json!({"diff_base": reviewed_checkpoint, "diff_head": head, "earlier_findings": earlier})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_stays_read_only_in_both_arrangements() {
        let shared = plan_arrangement(&json!({"per_turn_permission": true}));
        let separate = plan_arrangement(&json!({}));
        assert_eq!(shared, PlanArrangement::SharedReadOnlyTurn);
        assert_eq!(separate, PlanArrangement::SeparateReadOnlySession);
        assert_eq!((shared.permission(), separate.permission()), ("read_only", "read_only"));
    }

    #[test]
    fn evidence_globs_make_the_gates_sequential() {
        assert_eq!(gate_order(&json!({}), true), GateOrder::Parallel);
        assert_eq!(
            gate_order(&json!({"review_evidence_globs": ["coverage/*.xml"]}), true),
            GateOrder::TestsFirst
        );
        assert_eq!(
            gate_order(&json!({}), false),
            GateOrder::TestsFirst,
            "parity: sequential"
        );
    }

    #[test]
    fn failures_and_findings_merge_into_one_repair_turn_and_the_rereview_covers_the_delta() {
        let repair = merged_repair(
            &json!({"data": {"failures": [{"test": "test_export"}, "test_import"]}}),
            &json!({"data": {"findings": [{"file": "a.py", "line": 3, "severity": "high"}]}}),
        );
        assert_eq!(repair.failures, ["test_export", "test_import"]);
        assert_eq!(repair.findings.len(), 1);
        assert!(merged_repair(&json!({}), &json!({})).is_empty());
        let scope = rereview("abc", "def", &repair.findings);
        assert_eq!(scope["diff_base"], "abc");
        assert_eq!(scope["earlier_findings"][0]["file"], "a.py");
    }
}
