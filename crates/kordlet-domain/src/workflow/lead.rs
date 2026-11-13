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

use serde_json::{Value, json};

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

/// The gate order of a project (its policy document): sequential when it has review evidence globs or when
/// `ParallelGates` is off, parallel otherwise.
pub fn gate_order(project: &Value, parallel_gates: bool) -> GateOrder {
    let globs = project
        .get("review_evidence_globs")
        .and_then(Value::as_array)
        .is_some_and(|g| !g.is_empty());
    if parallel_gates && !globs {
        GateOrder::Parallel
    } else {
        GateOrder::TestsFirst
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
