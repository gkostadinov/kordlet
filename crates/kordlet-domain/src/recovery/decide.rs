//! The recovery decision: v1's `decide_recovery` (`swarmhub/recovery.py:231-390`), unchanged.
//!
//! One decision from trusted facts; inputs are never changed. Each applied history entry is a decision plus
//! `applied: true`; a wait is `applied: false` and is reconsidered with new fleet and transport facts. Costs are
//! observed billed costs only; a missing cost stays explicitly unknown. Execution identities are public step and
//! attempt identifiers, never lease tokens.

use serde_json::{Map, Value, json};

use super::budget::{RecoveryPolicy, billed_cost_v1, parse_policy};
use super::candidates::{self, harness_text};
use super::checkpoint;
use super::classify::py::{
    PyError, PyNum, digest, eq, eq_opt, execution_pattern, hashable, head, identity, in_strs, iso_timestamp, number,
    str_of, truthy,
};
use super::classify::{Classified, RETRYABLE_INTEGRITY, classify_failure};

/// v1 `_STAGES` (`recovery.py:32`).
pub const STAGES: [&str; 7] = ["plan", "implement", "test", "review", "answer", "merge", "deploy"];
/// v1 `_APPLIED` (`recovery.py:33`): the actions that consume a budget.
pub const APPLIED: [&str; 4] = ["retry", "failover", "repair", "replan"];

/// What recovery does about one failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecoveryAction {
    /// Nothing: already handled, not failed, superseded, or a success.
    None,
    /// Reconsider later; consumes no budget.
    Wait,
    /// Run the same stage again on the same worker and harness.
    Retry,
    /// Run the same stage again elsewhere.
    Failover,
    /// Repair the code from a verified checkpoint.
    Repair,
    /// Plan again.
    Replan,
    /// Stop for the owner.
    Stop,
}

impl RecoveryAction {
    /// The v1 text.
    pub fn as_str(self) -> &'static str {
        match self {
            RecoveryAction::None => "none",
            RecoveryAction::Wait => "wait",
            RecoveryAction::Retry => "retry",
            RecoveryAction::Failover => "failover",
            RecoveryAction::Repair => "repair",
            RecoveryAction::Replan => "replan",
            RecoveryAction::Stop => "stop",
        }
    }

    /// Parses the v1 text.
    pub fn parse(text: &str) -> Option<RecoveryAction> {
        [
            RecoveryAction::None,
            RecoveryAction::Wait,
            RecoveryAction::Retry,
            RecoveryAction::Failover,
            RecoveryAction::Repair,
            RecoveryAction::Replan,
            RecoveryAction::Stop,
        ]
        .into_iter()
        .find(|a| a.as_str() == text)
    }

    /// Whether the action consumes a budget (v1 `_APPLIED`).
    pub fn is_applied(self) -> bool {
        matches!(
            self,
            RecoveryAction::Retry | RecoveryAction::Failover | RecoveryAction::Repair | RecoveryAction::Replan
        )
    }
}

/// Where a retried, failed-over or repaired stage goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub worker_id: String,
    /// `None` for a trusted-command test stage.
    pub harness: Option<String>,
    pub stage: String,
}

impl Target {
    /// The v1 dict.
    pub fn to_v1(&self) -> Value {
        json!({"worker_id": self.worker_id, "harness": self.harness, "stage": self.stage})
    }
}

/// The budget counts a decision saw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Counts {
    pub infrastructure: i64,
    /// At least the run's repair cycle (a float cycle stays a float, as in v1).
    pub code: PyNum,
    pub replan: i64,
}

/// v1's decision dict.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryDecision {
    pub run_id: String,
    pub job_id: String,
    pub execution_identity: String,
    pub failure_id: String,
    pub fingerprint: String,
    pub source_head: Option<String>,
    pub category: String,
    pub action: RecoveryAction,
    pub reason: String,
    /// `infrastructure`, `code` or `replan`, for an applied action.
    pub budget: Option<String>,
    pub at: PyNum,
    pub attempt_cost_usd: Option<PyNum>,
    pub origin_worker_id: Option<String>,
    pub origin_harness: Option<String>,
    pub stage: String,
    pub counts: Counts,
    pub elapsed_s: PyNum,
    pub observed_cost_usd: Option<PyNum>,
    pub cost_complete: bool,
    /// Present on a wait.
    pub retry_after_s: Option<PyNum>,
    pub target: Option<Target>,
    /// The safe fields of the verified checkpoint a repair starts from.
    pub checkpoint: Option<Value>,
}

/// The flagged departures from v1 a decision applies (`ARCHITECTURE.md` 16 item 9). The default is v1.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Behaviour {
    /// `ActiveTimeBudget`: the run's active time since its recovery clock started, used for the elapsed budget
    /// instead of wall-clock time.
    pub active_elapsed_s: Option<PyNum>,
    /// `R2UnknownCostBlocks`: when the observed cost is incomplete, the cap is checked against the larger of the
    /// observed total and the attempts' known billed costs, so an unknown share never keeps metered spend going
    /// past the cap. v1 checks the observed total only (`recovery.py:323`).
    pub unknown_cost_blocks: bool,
}

impl RecoveryDecision {
    /// The v1 dict, `applied: false`.
    pub fn to_v1(&self) -> Value {
        let opt = |n: Option<PyNum>| n.map_or(Value::Null, PyNum::to_value);
        let mut out = json!({"version": 1, "run_id": self.run_id, "job_id": self.job_id,
            "execution_identity": self.execution_identity, "failure_id": self.failure_id,
            "fingerprint": self.fingerprint, "source_head": self.source_head, "category": self.category,
            "action": self.action.as_str(), "reason": self.reason, "budget": self.budget, "applied": false,
            "at": self.at.to_value(), "attempt_cost_usd": opt(self.attempt_cost_usd),
            "origin": {"worker_id": self.origin_worker_id, "harness": self.origin_harness},
            "evidence": {"stage": self.stage, "counts": {"infrastructure": self.counts.infrastructure,
                    "code": self.counts.code.to_value(), "replan": self.counts.replan},
                "elapsed_s": self.elapsed_s.to_value(), "observed_cost_usd": opt(self.observed_cost_usd),
                "cost_known": self.observed_cost_usd.is_some(), "cost_complete": self.cost_complete}});
        if let Value::Object(map) = &mut out {
            if let Some(retry) = self.retry_after_s {
                map.insert("retry_after_s".to_string(), retry.to_value());
            }
            if let Some(target) = &self.target {
                map.insert("target".to_string(), target.to_v1());
            }
            if let Some(point) = &self.checkpoint {
                map.insert("checkpoint".to_string(), point.clone());
            }
        }
        out
    }

    fn finish(&self, action: RecoveryAction, reason: &str, budget: Option<&str>) -> RecoveryDecision {
        RecoveryDecision {
            action,
            reason: reason.to_string(),
            budget: budget.map(str::to_string),
            ..self.clone()
        }
    }
}

/// Insertion-ordered dict with Python key equality, as v1 dedupes entries by `failure_id`.
fn dedupe_by<'v>(entries: impl Iterator<Item = &'v Value>, key: &str) -> Result<Vec<&'v Value>, PyError> {
    let mut out: Vec<(Value, &Value)> = Vec::new();
    for entry in entries {
        let k = entry.get(key).cloned().unwrap_or(Value::Null);
        if !hashable(&k) {
            return Err(PyError::type_error("unhashable type"));
        }
        match out.iter_mut().find(|(seen, _)| eq(seen, &k)) {
            Some(slot) => slot.1 = entry,
            None => out.push((k, entry)),
        }
    }
    Ok(out.into_iter().map(|(_, e)| e).collect())
}

fn harness_pair(c: &Value) -> (Value, Value) {
    (
        c.get("worker_id").cloned().unwrap_or(Value::Null),
        c.get("harness").cloned().unwrap_or(Value::Null),
    )
}

fn pair_eq(a: &(Value, Value), b: &(Value, Value)) -> bool {
    eq(&a.0, &b.0) && eq(&a.1, &b.1)
}

/// v1 `decide_recovery(run, job, now=, history=, candidates=, checkpoints=, policy=)` on JSON documents.
pub fn decide_recovery(
    run: &Value,
    job: &Value,
    now: &Value,
    history: &[Value],
    candidates: &[Value],
    checkpoints: &[Value],
    policy: &Value,
) -> Result<RecoveryDecision, PyError> {
    decide_recovery_with(
        run,
        job,
        now,
        history,
        candidates,
        checkpoints,
        policy,
        &Behaviour::default(),
    )
}

/// [`decide_recovery`] with the flagged departures of `behaviour`; the default is exactly v1.
#[allow(clippy::too_many_arguments)]
pub fn decide_recovery_with(
    run: &Value,
    job: &Value,
    now: &Value,
    history: &[Value],
    candidates: &[Value],
    checkpoints: &[Value],
    policy: &Value,
    behaviour: &Behaviour,
) -> Result<RecoveryDecision, PyError> {
    let now = number(Some(now), "time")?;
    let limits = parse_policy(policy)?;
    let (Some(r), Some(j)) = (run.as_object(), job.as_object()) else {
        return Err(PyError::value("Recovery job is outside its run"));
    };
    let outside = || PyError::value("Recovery job is outside its run");
    if !eq_opt(j.get("run_id"), r.get("id")) || !eq_opt(j.get("project"), r.get("project")) {
        return Err(outside());
    }
    if !in_strs(j.get("stage").unwrap_or(&Value::Null), &STAGES)? {
        return Err(outside());
    }
    if !(identity(r.get("id")) && identity(j.get("id")) && identity(j.get("project"))) {
        return Err(outside());
    }
    if history.len() > 4096 || candidates.len() > 512 || checkpoints.len() > 512 {
        return Err(PyError::value("Recovery facts exceed bounds"));
    }
    let classification = classify_failure(job)?;
    let run_id = r["id"].as_str().unwrap_or_default().to_string();
    let job_id = j["id"].as_str().unwrap_or_default().to_string();
    let stage = j["stage"].as_str().unwrap_or_default().to_string();
    let source_head = job_source_head(j);
    let execution = match j.get("execution_identity") {
        Some(value) if truthy(Some(value)) => value.clone(),
        _ => {
            let attempt = j.get("attempt").cloned().unwrap_or(Value::from(0));
            Value::String(format!(
                "{}:{}",
                str_of(j.get("id").unwrap_or(&Value::Null)),
                str_of(&attempt)
            ))
        }
    };
    let execution = match execution.as_str() {
        Some(text) if execution_pattern(text) => text.to_string(),
        _ => return Err(PyError::value("Invalid recovery execution identity")),
    };
    let failure_id = digest(&json!({"run": run_id, "job": job_id, "execution": execution}));
    let answer = stage == "answer";
    let mut relevant: Vec<&Value> = history
        .iter()
        .filter(|e| e.is_object() && eq_opt(e.get("run_id"), r.get("id")))
        .collect();
    if answer {
        relevant.retain(|e| eq_opt(e.get("job_id"), j.get("id")));
    }
    let mut applied_entries = Vec::new();
    for entry in &relevant {
        if entry.get("applied") == Some(&Value::Bool(true))
            && in_strs(entry.get("action").unwrap_or(&Value::Null), &APPLIED)?
        {
            applied_entries.push(*entry);
        }
    }
    let applied = dedupe_by(applied_entries.into_iter(), "failure_id")?;
    let count = |budget: &str| {
        applied
            .iter()
            .filter(|e| e.get("budget").and_then(Value::as_str) == Some(budget))
            .count() as i64
    };
    let mut counts = Counts {
        infrastructure: count("infrastructure"),
        code: PyNum::Int(count("code")),
        replan: count("replan"),
    };
    // Existing repair cycles are a floor, never reset by introducing this policy.
    if !answer {
        let cycle = number(Some(r.get("cycle").unwrap_or(&Value::from(0))), "cycle")?;
        counts.code = PyNum::max(counts.code, cycle);
    }
    let owner = if answer { j } else { r };
    let created_raw = owner.get("created_at").cloned().unwrap_or_else(|| now.to_value());
    let mut created = match &created_raw {
        Value::String(text) => Value::from(iso_timestamp(text)?),
        other => other.clone(),
    };
    // An owner retry restarts the clock: the owner chose to continue this task.
    if !answer && let Some(clock) = r.get("recovery_clock_at").and_then(PyNum::of) {
        let base = number(Some(&created), "creation time")?;
        created = PyNum::max(base, clock).to_value();
    }
    let elapsed = match behaviour.active_elapsed_s {
        Some(active) => PyNum::max(PyNum::Int(0), active),
        None => PyNum::max(PyNum::Int(0), now.minus(number(Some(&created), "creation time")?)),
    };
    let observed = owner.get("observed_cost_usd").filter(|v| !v.is_null()).cloned();
    let cost_complete = observed.is_some()
        && owner
            .get("observed_cost_complete")
            .is_none_or(|v| *v == Value::Bool(true));
    let empty = Value::Object(Map::new());
    let usage = j.get("result").and_then(|r| r.get("usage")).unwrap_or(&empty);
    let attempt_cost = match billed_cost_v1(usage) {
        Some(value) => Some(number(Some(&value), "attempt cost")?),
        None => None,
    };
    // `R2UnknownCostBlocks` only: the attempts' known billed costs, one per failure (the latest record wins), and
    // this attempt's. Not read at all otherwise, so v1's decision (and every error it raises) stays exactly v1's.
    let attempts_total = if !(behaviour.unknown_cost_blocks && !cost_complete) {
        None
    } else {
        let mut costs: Vec<(Value, PyNum)> = Vec::new();
        for entry in &relevant {
            let Some(value) = entry.get("attempt_cost_usd").filter(|v| !v.is_null()) else {
                continue;
            };
            let n = number(Some(value), "recorded attempt cost")?;
            let key = entry.get("failure_id").cloned().unwrap_or(Value::Null);
            if !hashable(&key) {
                return Err(PyError::type_error("unhashable type"));
            }
            match costs.iter_mut().find(|(k, _)| eq(k, &key)) {
                Some(slot) => slot.1 = n,
                None => costs.push((key, n)),
            }
        }
        if let Some(n) = attempt_cost {
            let key = Value::String(failure_id.clone());
            match costs.iter_mut().find(|(k, _)| eq(k, &key)) {
                Some(slot) => slot.1 = n,
                None => costs.push((key, n)),
            }
        }
        (!costs.is_empty()).then(|| costs.iter().fold(PyNum::Int(0), |sum, (_, n)| sum.plus(*n)))
    };
    let observed_cost = match observed {
        Some(value) => Some(number(Some(&value), "observed cost")?),
        None => {
            let mut costs: Vec<(Value, PyNum)> = Vec::new();
            for entry in &relevant {
                let Some(value) = entry.get("attempt_cost_usd").filter(|v| !v.is_null()) else {
                    continue;
                };
                let n = number(Some(value), "recorded attempt cost")?;
                let key = entry.get("failure_id").cloned().unwrap_or(Value::Null);
                if !hashable(&key) {
                    return Err(PyError::type_error("unhashable type"));
                }
                match costs.iter_mut().find(|(k, _)| eq(k, &key)) {
                    Some(slot) => slot.1 = n,
                    None => costs.push((key, n)),
                }
            }
            if let Some(n) = attempt_cost {
                let key = Value::String(failure_id.clone());
                match costs.iter_mut().find(|(k, _)| eq(k, &key)) {
                    Some(slot) => slot.1 = n,
                    None => costs.push((key, n)),
                }
            }
            (!costs.is_empty()).then(|| costs.iter().fold(PyNum::Int(0), |sum, (_, n)| sum.plus(*n)))
        }
    };
    let origin_harness = if in_strs(j.get("harness").unwrap_or(&Value::Null), &crate::worker_reg::HARNESSES)? {
        j.get("harness").and_then(Value::as_str).map(str::to_string)
    } else {
        None
    };
    let decision = RecoveryDecision {
        run_id: run_id.clone(),
        job_id: job_id.clone(),
        execution_identity: execution,
        failure_id: failure_id.clone(),
        fingerprint: classification.fingerprint.clone(),
        source_head: source_head.clone(),
        category: classification.category.clone(),
        action: RecoveryAction::Stop,
        reason: classification.reason.clone(),
        budget: None,
        at: now,
        attempt_cost_usd: attempt_cost,
        origin_worker_id: identity(j.get("worker_id")).then(|| {
            j.get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }),
        origin_harness,
        stage: stage.clone(),
        counts,
        elapsed_s: elapsed,
        observed_cost_usd: observed_cost,
        cost_complete,
        retry_after_s: None,
        target: None,
        checkpoint: None,
    };
    // `R2UnknownCostBlocks`: an incomplete observation never hides the attempts' known spend from the cap.
    let capped_cost = match (
        behaviour.unknown_cost_blocks && !cost_complete,
        observed_cost,
        attempts_total,
    ) {
        (true, Some(o), Some(a)) => Some(PyNum::max(o, a)),
        (true, None, a) => a,
        (_, o, _) => o,
    };
    let defer = |reason: &str, exhausted: &str| -> Result<RecoveryDecision, PyError> {
        let mut first = now;
        for entry in &relevant {
            if eq_opt(entry.get("failure_id"), Some(&json!(failure_id)))
                && entry.get("action").and_then(Value::as_str) == Some("wait")
            {
                let at = entry.get("at").cloned().unwrap_or_else(|| now.to_value());
                first = PyNum::min(first, number(Some(&at), "wait time")?);
            }
        }
        if now.minus(first).ge(limits.max_wait_s) {
            return Ok(decision.finish(RecoveryAction::Stop, exhausted, None));
        }
        let mut wait = decision.finish(RecoveryAction::Wait, reason, None);
        wait.retry_after_s = Some(limits.retry_after_s);
        Ok(wait)
    };
    let failure_value = json!(failure_id);
    if applied
        .iter()
        .any(|e| eq_opt(e.get("failure_id"), Some(&failure_value)))
    {
        return Ok(decision.finish(RecoveryAction::None, "failure_already_handled", None));
    }
    let run_status = r.get("status").and_then(Value::as_str);
    if ["success", "cancelled"].contains(&classification.category.as_str()) || run_status == Some("cancelled") {
        return Ok(decision.finish(RecoveryAction::None, &classification.reason, None));
    }
    if !in_strs(j.get("status").unwrap_or(&Value::Null), &["failed", "blocked", "lost"])? {
        return Ok(decision.finish(RecoveryAction::None, "stage_not_failed", None));
    }
    let zero = Value::from(0);
    if !answer
        && (run_status == Some("completed") || !eq(j.get("cycle").unwrap_or(&zero), r.get("cycle").unwrap_or(&zero)))
    {
        return Ok(decision.finish(RecoveryAction::None, "workflow_failure_superseded", None));
    }
    if !answer && (truthy(r.get("history_only")) || r.get("kind").and_then(Value::as_str) == Some("session_history")) {
        return Ok(decision.finish(RecoveryAction::Stop, "history_execution_not_authorized", None));
    }
    let category = classification.category.as_str();
    if category == "authority" {
        return Ok(decision);
    }
    if category == "integrity" {
        let integrity_applied = applied
            .iter()
            .filter(|e| e.get("category").and_then(Value::as_str) == Some("integrity"))
            .count() as i64;
        if !RETRYABLE_INTEGRITY.contains(&classification.reason.as_str())
            || integrity_applied >= limits.max_integrity_retries
        {
            return Ok(decision);
        }
    }
    if !answer && truthy(r.get("publication_attempted")) {
        return Ok(decision.finish(RecoveryAction::Stop, "publication_reconciliation_required", None));
    }
    if elapsed.ge(limits.max_elapsed_s) {
        return Ok(decision.finish(RecoveryAction::Stop, "elapsed_budget_exhausted", None));
    }
    if capped_cost.is_some_and(|c| c.ge(limits.max_cost_usd)) {
        return Ok(decision.finish(RecoveryAction::Stop, "cost_budget_exhausted", None));
    }
    let head_value = source_head.clone().map(Value::String);
    let identical: Vec<&Value> = applied
        .iter()
        .copied()
        .filter(|e| {
            eq_opt(e.get("fingerprint"), Some(&json!(classification.fingerprint)))
                && eq_opt(e.get("source_head"), head_value.as_ref())
        })
        .collect();
    if identical.len() as i64 >= limits.max_identical_failures && category == "code" {
        return Ok(decision.finish(RecoveryAction::Stop, "no_source_or_failure_progress", None));
    }
    let (mut action, budget, target_stage, point) = if category == "code" {
        let manual = r.get("autopilot") == Some(&Value::Bool(false))
            || (r.get("execution_mode").and_then(Value::as_str) == Some("lane")
                && r.get("autopilot") != Some(&Value::Bool(true)));
        if manual {
            return Ok(decision.finish(RecoveryAction::Stop, "manual_lane_code_action_required", None));
        }
        if stage == "plan" {
            if truthy(r.get("implementation_started")) {
                return Ok(decision.finish(RecoveryAction::Stop, "replan_requires_source_reconciliation", None));
            }
            if counts.replan >= limits.max_replans {
                return Ok(decision.finish(RecoveryAction::Stop, "replan_budget_exhausted", None));
            }
            (RecoveryAction::Replan, "replan", "plan", None)
        } else {
            if counts.code.ge(PyNum::Int(limits.max_code_repairs)) {
                return Ok(decision.finish(RecoveryAction::Stop, "code_repair_budget_exhausted", None));
            }
            if classification.reason == "dependency_merge_conflict" {
                // No combined source exists yet: Test gets a new step that merges the steps and resolves the
                // conflict; an implementation step that left it unresolved runs again.
                let action = if stage == "test" {
                    RecoveryAction::Repair
                } else {
                    RecoveryAction::Retry
                };
                (action, "code", "implement", None)
            } else {
                let Some(point) = checkpoint::select(run, job, checkpoints, source_head.as_deref()) else {
                    return Ok(decision.finish(RecoveryAction::Stop, "verified_exact_checkpoint_required", None));
                };
                (RecoveryAction::Repair, "code", "implement", Some(point))
            }
        }
    } else {
        if counts.infrastructure >= limits.max_infrastructure_retries {
            return Ok(decision.finish(RecoveryAction::Stop, "infrastructure_budget_exhausted", None));
        }
        let reason = classification.reason.as_str();
        if reason == "lease_expired"
            && (j.get("lease_fenced") != Some(&Value::Bool(true))
                || (stage == "implement" && j.get("outcome_reconciled") != Some(&Value::Bool(true))))
        {
            return defer(
                "lease_reconciliation_required",
                "lease_reconciliation_wait_budget_exhausted",
            );
        }
        if stage == "implement"
            && ["timeout", "completed_cleanup_failed"].contains(&reason)
            && j.get("outcome_reconciled") != Some(&Value::Bool(true))
        {
            return defer(
                "source_outcome_reconciliation_required",
                "source_reconciliation_wait_budget_exhausted",
            );
        }
        (RecoveryAction::Retry, "infrastructure", stage.as_str(), None)
    };
    let mut pool = candidates::filter(job, candidates, &limits, target_stage)?;
    // omp and Paseo run with their worker's own settings, not the owner's profile: a step that failed on a sandbox
    // or ran under a stricter mode never recovers onto them.
    if target_stage != "test" && crate::exec_settings::keeps_owner_limits(job) {
        pool.retain(|c| {
            !c.get("harness")
                .and_then(Value::as_str)
                .is_some_and(|h| crate::exec_settings::UNPROFILED.contains(&h))
        });
    }
    let current = (
        j.get("worker_id").cloned().unwrap_or(Value::Null),
        j.get("harness").cloned().unwrap_or(Value::Null),
    );
    let mut tried: Vec<(Value, Value)> = Vec::new();
    let infra_like = category == "infrastructure" || category == "integrity";
    if infra_like {
        pool = failover_pool(pool, &current, &classification, &limits);
        for entry in &identical {
            for key in ["origin", "target"] {
                if let Some(Value::Object(side)) = entry.get(key) {
                    let pair = (
                        side.get("worker_id").cloned().unwrap_or(Value::Null),
                        side.get("harness").cloned().unwrap_or(Value::Null),
                    );
                    add_tried(&mut tried, pair)?;
                }
            }
        }
        add_tried(&mut tried, current.clone())?;
        let in_tried = |c: &Value| tried.iter().any(|t| pair_eq(t, &harness_pair(c)));
        pool.sort_by(|a, b| {
            let busy = |c: &Value| c.get("busy") == Some(&Value::Bool(true));
            let same_worker = |c: &Value| eq_opt(c.get("worker_id"), j.get("worker_id"));
            let same_harness = |c: &Value| eq_opt(c.get("harness"), j.get("harness"));
            let id = |c: &Value| {
                c.get("worker_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            busy(a)
                .cmp(&busy(b))
                .then(in_tried(a).cmp(&in_tried(b)))
                .then(same_worker(a).cmp(&same_worker(b)))
                .then(same_harness(a).cmp(&same_harness(b)))
                .then(id(a).cmp(&id(b)))
                .then(harness_text(a).cmp(harness_text(b)))
        });
    }
    let first_busy = pool.first().is_some_and(|c| c.get("busy") == Some(&Value::Bool(true)));
    if pool.is_empty() || first_busy {
        let reason = if pool.is_empty() {
            "eligible_worker_unavailable"
        } else {
            "eligible_worker_busy"
        };
        return defer(reason, "eligible_worker_wait_budget_exhausted");
    }
    let chosen = &pool[0];
    let chosen_pair = harness_pair(chosen);
    if infra_like
        && identical.len() as i64 >= limits.max_identical_failures
        && tried.iter().any(|t| pair_eq(t, &chosen_pair))
    {
        return Ok(decision.finish(RecoveryAction::Stop, "no_worker_or_failure_progress", None));
    }
    if action == RecoveryAction::Retry && !pair_eq(&chosen_pair, &current) {
        action = RecoveryAction::Failover;
    }
    let mut out = decision.finish(action, &format!("bounded_{}", action.as_str()), Some(budget));
    out.target = Some(Target {
        worker_id: chosen_pair.0.as_str().unwrap_or_default().to_string(),
        harness: chosen_pair.1.as_str().map(str::to_string),
        stage: target_stage.to_string(),
    });
    out.checkpoint = point;
    Ok(out)
}

fn add_tried(tried: &mut Vec<(Value, Value)>, pair: (Value, Value)) -> Result<(), PyError> {
    if !hashable(&pair.0) || !hashable(&pair.1) {
        return Err(PyError::type_error("unhashable type"));
    }
    if !tried.iter().any(|t| pair_eq(t, &pair)) {
        tried.push(pair);
    }
    Ok(())
}

/// The infrastructure and integrity pool: the same harness or a failover harness, and never again the route a known
/// bad account, runtime or tool failed on.
fn failover_pool(
    pool: Vec<Value>,
    current: &(Value, Value),
    classification: &Classified,
    limits: &RecoveryPolicy,
) -> Vec<Value> {
    let mut pool: Vec<Value> = pool
        .into_iter()
        .filter(|c| {
            let harness = c.get("harness").unwrap_or(&Value::Null);
            eq(harness, &current.1) || limits.failover_harnesses.iter().any(|h| eq(harness, &json!(h)))
        })
        .collect();
    // A known bad account/runtime must not be selected again unchanged.
    if ["authentication", "quota", "model", "sandbox", "runtime"].contains(&classification.failure_kind.as_str())
        || classification.reason == "dependency_tool_missing"
    {
        pool.retain(|c| !pair_eq(&harness_pair(c), current));
    }
    pool
}

/// [`decide_recovery`] on typed documents at a controller time (v1 passes `time.time()`, a float).
pub fn decide_step(
    run: &crate::entities::run::Run,
    step: &crate::entities::step::Step,
    now: kordlet_types::TsUs,
    history: &[Value],
    candidates: &[Value],
    checkpoints: &[Value],
    policy: &Value,
) -> Result<RecoveryDecision, PyError> {
    let now = serde_json::Number::from_f64(now.0 as f64 / 1_000_000.0).map_or(Value::Null, Value::Number);
    decide_recovery(
        &run.to_v1(),
        &step.to_v1(),
        &now,
        history,
        candidates,
        checkpoints,
        policy,
    )
}

/// The source head of a failed step: its `source_head`, else its result's Git head (v1 `_source_head`).
fn job_source_head(job: &Map<String, Value>) -> Option<String> {
    let from_git = || {
        let git = job.get("result")?.get("data")?.as_object()?.get("git")?;
        head(git.as_object()?.get("head"))
    };
    head(job.get("source_head")).or_else(from_git)
}

#[cfg(test)]
mod tests {
    use super::super::classify::py::PyErrorClass;
    use super::*;

    /// The fixture of `tests/test_recovery.py`.
    struct Fx {
        run: Value,
        job: Value,
        point: Value,
        fleet: Vec<Value>,
    }

    fn candidate(worker: &str, harness: &str, changes: Value) -> Value {
        let mut c = json!({"worker_id": worker, "machine": worker, "harness": harness, "eligible": true,
            "healthy": true, "project": "demo", "stages": ["plan", "implement", "review", "answer"],
            "capabilities": []});
        for (k, v) in changes.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    }

    impl Fx {
        fn new() -> Fx {
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            Fx {
                run: json!({"id": "run-fixture", "project": "demo", "status": "failed", "created_at": 1000,
                    "base_commit": a, "cycle": 0, "execution_mode": "lane", "autopilot": true}),
                job: json!({"id": "job-review", "run_id": "run-fixture", "project": "demo", "stage": "review",
                    "status": "failed", "attempt": 1, "cycle": 0, "worker_id": "worker-a", "harness": "claude",
                    "execution_identity": "job-review:lease-1", "requirements": {}, "result": {"ok": false,
                    "summary": "Review found an actual layout problem",
                    "data": {"git": {"base_commit": a, "head": b}}}}),
                point: json!({"verified": true, "job_id": "job-test", "run_id": "run-fixture", "project": "demo",
                    "stage": "test", "cycle": 0, "succeeded": true, "base_commit": a, "head": b,
                    "bundle": {"id": "artifact-source", "sha256": "c".repeat(64), "base_commit": a, "head": b}}),
                fleet: vec![candidate("worker-b", "codex", json!({}))],
            }
        }

        fn decide_with(
            &self,
            now: Value,
            history: &[Value],
            candidates: Option<&[Value]>,
            checkpoints: Option<&[Value]>,
            policy: Value,
        ) -> Result<Value, PyError> {
            let points = [self.point.clone()];
            decide_recovery(
                &self.run,
                &self.job,
                &now,
                history,
                candidates.unwrap_or(&self.fleet),
                checkpoints.unwrap_or(&points),
                &policy,
            )
            .map(|d| d.to_v1())
        }

        fn decide(&self) -> Value {
            self.decide_with(json!(1010), &[], None, None, Value::Null).unwrap()
        }

        fn history(&self, history: &[Value]) -> Value {
            self.decide_with(json!(1010), history, None, None, Value::Null).unwrap()
        }

        fn policy(&self, history: &[Value], policy: Value) -> Value {
            self.decide_with(json!(1010), history, None, None, policy).unwrap()
        }

        fn infrastructure(&mut self, category: &str, reason: &str) {
            self.job["result"]["data"]["failure"] = json!({"category": category, "reason": reason});
        }

        fn next_attempt(&mut self) {
            let attempt = self.job["attempt"].as_i64().unwrap() + 1;
            self.job["attempt"] = json!(attempt);
            self.job["execution_identity"] = json!(format!("job-review:lease-{attempt}"));
        }
    }

    fn applied(decision: &Value) -> Value {
        let mut d = decision.clone();
        d["applied"] = json!(true);
        d
    }

    fn get(d: &Value, key: &str) -> Value {
        d.get(key).cloned().unwrap_or(Value::Null)
    }

    #[test]
    fn auto_code_repair_reuses_exact_test_checkpoint_and_never_publishes() {
        let fx = Fx::new();
        let d = fx.decide();
        assert_eq!((get(&d, "action"), get(&d, "budget")), (json!("repair"), json!("code")));
        assert_eq!(
            d["target"],
            json!({"worker_id": "worker-b", "harness": "codex", "stage": "implement"})
        );
        assert_eq!(d["checkpoint"]["job_id"], json!("job-test"));
        assert_eq!(d["checkpoint"]["bundle"], fx.point["bundle"]);
        assert!(!d.to_string().contains("prompt"));
        assert_eq!(d["applied"], json!(false));
    }

    #[test]
    fn repair_cannot_duplicate_after_restart_or_changed_polling_metadata() {
        let mut fx = Fx::new();
        let original = fx.decide();
        let restored: Vec<Value> =
            serde_json::from_str(&serde_json::to_string(&[applied(&original)]).unwrap()).unwrap();
        fx.job["result"]["summary"] = json!("A later poll includes different prose and timestamps");
        let d = fx.decide_with(json!(1020), &restored, None, None, Value::Null).unwrap();
        assert_eq!(d["action"], json!("none"));
        assert_eq!(d["reason"], json!("failure_already_handled"));
        assert_eq!(d["failure_id"], original["failure_id"]);
        fx.next_attempt();
        let replacement = fx.history(&restored);
        assert_eq!(replacement["action"], json!("repair"));
        assert_ne!(replacement["failure_id"], original["failure_id"]);
        assert_eq!(replacement["evidence"]["counts"]["code"], json!(1));
    }

    #[test]
    fn a_subscription_cost_estimate_is_not_spend() {
        let mut fx = Fx::new();
        fx.job["result"]["usage"] = json!({"total_cost_usd": 1000});
        let d = fx.decide();
        assert_eq!(d["action"], json!("repair"));
        assert_eq!(d["evidence"]["observed_cost_usd"], json!(0));
    }

    #[test]
    fn review_findings_get_six_repair_rounds_by_default() {
        let mut fx = Fx::new();
        for (cycle, want) in [(5, "bounded_repair"), (6, "code_repair_budget_exhausted")] {
            fx.run["cycle"] = json!(cycle);
            fx.job["cycle"] = json!(cycle);
            fx.point["cycle"] = json!(cycle);
            assert_eq!(fx.decide()["reason"], json!(want));
        }
    }

    #[test]
    fn parallel_steps_that_conflict_get_a_combining_step_not_an_owner_stop() {
        let mut fx = Fx::new();
        fx.job["stage"] = json!("test");
        fx.job["result"] = json!({"ok": false, "error": "authority_required",
            "summary": "Dependency merge conflict; requires repair: apps/desktop/DESIGN_SYSTEM.md",
            "data": {"failure": {"category": "configuration", "reason": "authority_required", "repair_code": false}}});
        let d = fx.decide_with(json!(1010), &[], None, Some(&[]), Value::Null).unwrap();
        assert_eq!(
            (get(&d, "action"), get(&d, "budget"), d["target"]["stage"].clone()),
            (json!("repair"), json!("code"), json!("implement"))
        );
        assert!(d.get("checkpoint").is_none());
        fx.job["stage"] = json!("implement");
        fx.job["result"] = json!({"ok": false, "error": "dependency_merge_conflict",
            "summary": "Dependency merge conflict; requires repair: conflict markers remain in a.txt",
            "data": {"failure": {"category": "code", "reason": "dependency_merge_conflict"}}});
        let d = fx.decide_with(json!(1010), &[], None, Some(&[]), Value::Null).unwrap();
        assert!(["retry", "failover"].contains(&d["action"].as_str().unwrap()));
    }

    #[test]
    fn a_step_the_worker_cancelled_itself_is_retried() {
        let mut fx = Fx::new();
        fx.job["stage"] = json!("implement");
        fx.job["result"] = json!({"ok": false, "error": "cancelled",
            "summary": "Job cancelled; any local changes are retained for inspection."});
        let d = fx.decide_with(json!(1010), &[], None, Some(&[]), Value::Null).unwrap();
        assert!(["retry", "failover"].contains(&d["action"].as_str().unwrap()));
    }

    #[test]
    fn deferred_wait_is_reconsidered_without_consuming_budget() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        let wait = fx.decide_with(json!(1010), &[], Some(&[]), None, Value::Null).unwrap();
        assert_eq!(
            (get(&wait, "action"), get(&wait, "budget")),
            (json!("wait"), Value::Null)
        );
        assert_eq!(wait["retry_after_s"], json!(15));
        let restored = vec![wait.clone(), wait];
        let retry = fx.decide_with(json!(1020), &restored, None, None, Value::Null).unwrap();
        assert_eq!(retry["action"], json!("failover"));
        assert_eq!(
            retry["evidence"]["counts"],
            json!({"code": 0, "infrastructure": 0, "replan": 0})
        );
        let mut all = restored.clone();
        all.push(applied(&retry));
        let finished = fx.decide_with(json!(1030), &all, None, None, Value::Null).unwrap();
        assert_eq!(finished["action"], json!("none"));
    }

    #[test]
    fn infrastructure_never_spends_or_resets_existing_code_repair_budget() {
        let mut fx = Fx::new();
        fx.run["cycle"] = json!(2);
        fx.job["cycle"] = json!(2);
        fx.point["cycle"] = json!(2);
        fx.infrastructure("dependency", "dependency_tool_missing");
        let policy = json!({"max_code_repairs": 2});
        let retry = fx.policy(&[], policy.clone());
        assert_eq!(
            (get(&retry, "action"), get(&retry, "budget")),
            (json!("failover"), json!("infrastructure"))
        );
        assert_eq!(retry["evidence"]["counts"]["code"], json!(2));
        fx.job["result"]["data"].as_object_mut().unwrap().remove("failure");
        assert_eq!(
            fx.policy(&[applied(&retry)], policy.clone())["reason"],
            json!("failure_already_handled")
        );
        fx.next_attempt();
        assert_eq!(
            fx.policy(&[applied(&retry)], policy)["reason"],
            json!("code_repair_budget_exhausted")
        );
    }

    #[test]
    fn repeated_fingerprint_and_source_without_progress_escalates_across_restart() {
        let mut fx = Fx::new();
        let first = applied(&fx.decide());
        fx.next_attempt();
        let second = applied(&fx.history(std::slice::from_ref(&first)));
        fx.next_attempt();
        let restored = vec![first, second];
        let policy = json!({"max_identical_failures": 2});
        assert_eq!(
            fx.policy(&restored, policy.clone())["reason"],
            json!("no_source_or_failure_progress")
        );
        let d = "d".repeat(40);
        fx.job["result"]["data"]["git"]["head"] = json!(d);
        fx.point["head"] = json!(d);
        fx.point["bundle"]["head"] = json!(d);
        let advanced = fx.policy(&restored, policy);
        assert_eq!(advanced["action"], json!("repair"));
        assert_eq!(advanced["evidence"]["counts"]["code"], json!(2));
    }

    #[test]
    fn manual_retries_infrastructure_in_current_lane_but_never_repairs_code() {
        let mut fx = Fx::new();
        fx.run["autopilot"] = json!(false);
        assert_eq!(fx.decide()["reason"], json!("manual_lane_code_action_required"));
        fx.infrastructure("evidence", "transport_unavailable");
        let d = fx.decide();
        assert_eq!(d["action"], json!("failover"));
        assert_eq!(d["target"]["stage"], json!("review"));
        assert_eq!(d["budget"], json!("infrastructure"));
    }

    #[test]
    fn authentication_and_quota_prefer_authorized_healthy_alternatives() {
        let mut fx = Fx::new();
        for category in ["authentication", "quota", "runtime", "model", "sandbox"] {
            fx.infrastructure(category, "specific_provider_code");
            let current = candidate("worker-a", "claude", json!({}));
            let forbidden = candidate("unauthorized", "codex", json!({"eligible": false}));
            let unhealthy = candidate("unhealthy", "codex", json!({"healthy": false}));
            let pool = vec![current.clone(), forbidden, unhealthy, fx.fleet[0].clone()];
            let d = fx
                .decide_with(json!(1010), &[], Some(&pool), None, Value::Null)
                .unwrap();
            assert_eq!(d["target"]["worker_id"], json!("worker-b"), "{category}");
            assert_eq!(d["action"], json!("failover"));
            let only = fx
                .decide_with(json!(1010), &[], Some(&[current]), None, Value::Null)
                .unwrap();
            assert_eq!(only["action"], json!("wait"));
        }
    }

    // omp and Paseo run with their worker's own settings: a step that failed on a sandbox, or that the owner's
    // profile ran in a stricter mode, never recovers onto them.
    #[test]
    fn a_sandboxed_or_stricter_step_never_recovers_onto_omp_or_paseo() {
        let mut fx = Fx::new();
        let policy = super::super::budget::project_policy(&json!({"allowed_harnesses": ["claude", "omp", "paseo"]}))
            .expect("a policy");
        let pool = [
            candidate("worker-o", "omp", json!({})),
            candidate("worker-p", "paseo", json!({})),
        ];
        let decide = |fx: &Fx| {
            fx.decide_with(json!(1010), &[], Some(&pool), None, policy.clone())
                .unwrap()
        };
        fx.infrastructure("network", "transport_unavailable");
        assert_eq!(decide(&fx)["target"]["harness"], json!("omp"));
        fx.job["harness_profile"] = json!({"permission_mode": "accept_edits"});
        assert_eq!(decide(&fx)["action"], json!("wait"));
        fx.job["harness_profile"] = json!({"permission_mode": "bypass_permissions"});
        assert_eq!(decide(&fx)["target"]["harness"], json!("omp"));
        fx.infrastructure("sandbox", "specific_provider_code");
        assert_eq!(decide(&fx)["action"], json!("wait"));
    }

    #[test]
    fn pins_capabilities_harness_policy_and_busy_workers_do_not_expand_scope() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        fx.job["requirements"] = json!({"worker_id": "worker-c", "machines": ["mac"], "capabilities": ["gui"]});
        for c in [
            candidate("worker-b", "codex", json!({"machine": "mac", "capabilities": ["gui"]})),
            candidate("worker-c", "codex", json!({"machine": "win", "capabilities": ["gui"]})),
            candidate("worker-c", "codex", json!({"machine": "mac"})),
        ] {
            assert_eq!(
                fx.decide_with(json!(1010), &[], Some(&[c]), None, Value::Null).unwrap()["action"],
                json!("wait")
            );
        }
        let mut matching = candidate(
            "worker-c",
            "codex",
            json!({"machine": "mac", "capabilities": ["gui"], "busy": true}),
        );
        let d = fx
            .decide_with(
                json!(1010),
                &[],
                Some(std::slice::from_ref(&matching)),
                None,
                Value::Null,
            )
            .unwrap();
        assert_eq!(d["reason"], json!("eligible_worker_busy"));
        matching["busy"] = json!(false);
        let pool = [matching];
        assert_eq!(
            fx.decide_with(json!(1010), &[], Some(&pool), None, Value::Null)
                .unwrap()["action"],
            json!("failover")
        );
        let none = json!({"failover_harnesses": []});
        assert_eq!(
            fx.decide_with(json!(1010), &[], Some(&pool), None, none).unwrap()["action"],
            json!("wait")
        );
        fx.job["status"] = json!("queued");
        assert_eq!(
            fx.decide_with(json!(1010), &[], Some(&pool), None, Value::Null)
                .unwrap()["reason"],
            json!("stage_not_failed")
        );
    }

    #[test]
    fn publication_integrity_and_authority_never_auto_repeat_or_weaken_checks() {
        let mut fx = Fx::new();
        for reason in [
            "source_mismatch",
            "reference_mismatch",
            "signature_mismatch",
            "identity_mismatch",
        ] {
            fx.infrastructure("integrity", reason);
            assert_eq!(fx.decide()["action"], json!("stop"));
        }
        fx.infrastructure("dependency", "dependency_not_authorized");
        assert_eq!(fx.decide()["category"], json!("authority"));
        fx.infrastructure("network", "transport_unavailable");
        for stage in ["merge", "deploy"] {
            fx.job["stage"] = json!(stage);
            assert_eq!(fx.decide()["reason"], json!("publication_reconciliation_required"));
        }
        fx.job["stage"] = json!("review");
        fx.run["publication_attempted"] = json!(true);
        assert_eq!(fx.decide()["reason"], json!("publication_reconciliation_required"));
    }

    #[test]
    fn expired_lease_requires_fence_and_source_outcome_reconciliation() {
        let mut fx = Fx::new();
        fx.infrastructure("lease", "lease_expired");
        assert_eq!(fx.decide()["reason"], json!("lease_reconciliation_required"));
        fx.job["lease_fenced"] = json!(true);
        assert_eq!(fx.decide()["action"], json!("failover"));
        fx.job["stage"] = json!("implement");
        assert_eq!(fx.decide()["reason"], json!("lease_reconciliation_required"));
        fx.job["outcome_reconciled"] = json!(true);
        assert_eq!(fx.decide()["action"], json!("failover"));
    }

    #[test]
    fn transient_integrity_failures_are_rechecked_twice_then_stop() {
        let mut fx = Fx::new();
        fx.infrastructure("integrity", "checksum_mismatch");
        let first = fx.decide();
        assert_eq!(
            (get(&first, "action"), get(&first, "category"), get(&first, "budget")),
            (json!("failover"), json!("integrity"), json!("infrastructure"))
        );
        fx.next_attempt();
        let second = fx.history(&[applied(&first)]);
        assert_eq!(second["action"], json!("failover"));
        fx.next_attempt();
        assert_eq!(
            fx.history(&[applied(&first), applied(&second)])["action"],
            json!("stop")
        );
    }

    // The flagged departures (ARCHITECTURE 16 item 9): with ActiveTimeBudget the elapsed budget is the active time
    // given, not the wall clock; with R2UnknownCostBlocks an incomplete observation does not hide the attempts' known
    // spend from the cap. The default Behaviour is v1.
    #[test]
    fn active_time_and_unknown_cost_change_only_their_budget_checks() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        let late = json!(1000 + 72 * 3600);
        let with = |fx: &Fx, now: &Value, history: &[Value], b: &Behaviour| {
            let points = [fx.point.clone()];
            decide_recovery_with(&fx.run, &fx.job, now, history, &fx.fleet, &points, &Value::Null, b)
                .unwrap()
                .to_v1()
        };
        assert_eq!(
            with(&fx, &late, &[], &Behaviour::default())["reason"],
            json!("elapsed_budget_exhausted"),
            "v1: wall clock"
        );
        let active = Behaviour {
            active_elapsed_s: Some(PyNum::Float(3600.0)),
            ..Behaviour::default()
        };
        let d = with(&fx, &late, &[], &active);
        assert_eq!(d["action"], json!("failover"), "an hour of active time");
        assert_eq!(d["evidence"]["elapsed_s"], json!(3600.0));
        let spent = Behaviour {
            active_elapsed_s: Some(PyNum::Float(72.0 * 3600.0)),
            ..Behaviour::default()
        };
        assert_eq!(
            with(&fx, &late, &[], &spent)["reason"],
            json!("elapsed_budget_exhausted")
        );
        // An observed $10 that is not complete, while the attempts' known billed costs reach $30.
        fx.run["observed_cost_usd"] = json!(10);
        fx.run["observed_cost_complete"] = json!(false);
        fx.job["result"]["usage"] = json!({"billed_cost_usd": 30});
        let now = json!(1010);
        assert_ne!(
            with(&fx, &now, &[], &Behaviour::default())["reason"],
            json!("cost_budget_exhausted"),
            "v1 checks the observed total only"
        );
        let r2 = Behaviour {
            unknown_cost_blocks: true,
            ..Behaviour::default()
        };
        let d = with(&fx, &now, &[], &r2);
        assert_eq!(d["reason"], json!("cost_budget_exhausted"));
        assert_eq!(d["evidence"]["observed_cost_usd"], json!(10), "the evidence stays v1's");
        // A complete observation is believed as it is.
        fx.run["observed_cost_complete"] = json!(true);
        assert_ne!(with(&fx, &now, &[], &r2)["reason"], json!("cost_budget_exhausted"));
    }

    #[test]
    fn elapsed_observed_cost_and_wait_bounds_are_finite_without_invented_cost() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        let late = json!(1000 + 72 * 3600);
        let d = fx.decide_with(late.clone(), &[], None, None, Value::Null).unwrap();
        assert_eq!(d["reason"], json!("elapsed_budget_exhausted"));
        fx.run["recovery_clock_at"] = json!(72 * 3600);
        assert_eq!(
            fx.decide_with(late, &[], None, None, Value::Null).unwrap()["action"],
            json!("failover")
        );
        fx.run.as_object_mut().unwrap().remove("recovery_clock_at");
        fx.run["observed_cost_usd"] = json!(25);
        assert_eq!(fx.decide()["reason"], json!("cost_budget_exhausted"));
        fx.run.as_object_mut().unwrap().remove("observed_cost_usd");
        let d = fx.decide();
        assert_eq!(d["evidence"]["observed_cost_usd"], Value::Null);
        assert_eq!(d["evidence"]["cost_known"], json!(false));
        let wait = fx.decide_with(json!(1010), &[], Some(&[]), None, Value::Null).unwrap();
        let d = fx
            .decide_with(json!(1310), &[wait], Some(&[]), None, Value::Null)
            .unwrap();
        assert_eq!(d["reason"], json!("eligible_worker_wait_budget_exhausted"));
    }

    #[test]
    fn plan_replans_are_bounded_and_history_never_gets_execution_authority() {
        let mut fx = Fx::new();
        fx.job["stage"] = json!("plan");
        fx.infrastructure("plan", "invalid_plan");
        let first = fx.decide();
        assert_eq!(
            (get(&first, "action"), get(&first, "budget")),
            (json!("replan"), json!("replan"))
        );
        fx.next_attempt();
        assert_eq!(
            fx.history(&[applied(&first)])["reason"],
            json!("replan_budget_exhausted")
        );
        fx.run["history_only"] = json!(true);
        assert_eq!(fx.decide()["reason"], json!("history_execution_not_authorized"));
    }

    #[test]
    fn inputs_and_private_failure_material_are_not_published() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        fx.job["result"]["summary"] = json!("PRIVATE transcript body and bearer credential");
        fx.job["result"]["data"]["failure"]["headers"] = json!({"Authorization": "PRIVATE"});
        fx.job["lease_token"] = json!("PRIVATE-bearer-lease-token");
        fx.point["path"] = json!("/private/secret-file");
        let text = fx.decide().to_string();
        assert!(!text.contains("PRIVATE") && !text.contains("secret-file"));
        for cost in [json!(-1), json!(true), json!("1")] {
            fx.run["observed_cost_usd"] = cost;
            let err = fx.decide_with(json!(1010), &[], None, None, Value::Null).unwrap_err();
            assert_eq!(err.class, PyErrorClass::ValueError);
        }
    }

    #[test]
    fn completed_and_imported_history_questions_can_only_retry_the_answer_stage() {
        let mut fx = Fx::new();
        fx.run["status"] = json!("completed");
        fx.job["stage"] = json!("answer");
        for history in [false, true] {
            if history {
                fx.run["kind"] = json!("session_history");
                fx.run["history_only"] = json!(true);
            }
            for category in ["code", "test", "review", "plan"] {
                fx.infrastructure(category, "finding");
                let d = fx.decide();
                assert_eq!(d["budget"], json!("infrastructure"));
                assert_eq!(d["target"]["stage"], json!("answer"));
                assert!(!["repair", "replan"].contains(&d["action"].as_str().unwrap()));
                assert!(d.get("checkpoint").is_none());
            }
        }
    }

    #[test]
    fn uncertain_implementation_timeout_and_cleanup_failure_require_reconciliation() {
        let mut fx = Fx::new();
        fx.job["stage"] = json!("implement");
        for reason in ["timeout", "completed_cleanup_failed"] {
            fx.infrastructure("runtime", reason);
            assert_eq!(fx.decide()["reason"], json!("source_outcome_reconciliation_required"));
            fx.job["outcome_reconciled"] = json!(true);
            assert_eq!(fx.decide()["budget"], json!("infrastructure"));
            fx.job.as_object_mut().unwrap().remove("outcome_reconciled");
        }
    }

    #[test]
    fn new_history_questions_have_independent_elapsed_retry_and_cost_bounds() {
        let mut fx = Fx::new();
        for (k, v) in [
            ("status", json!("completed")),
            ("created_at", json!(1)),
            ("cycle", json!(3)),
            ("observed_cost_usd", json!(1000)),
            ("kind", json!("session_history")),
            ("history_only", json!(true)),
        ] {
            fx.run[k] = v;
        }
        fx.job["stage"] = json!("answer");
        fx.job["created_at"] = json!(10000);
        fx.infrastructure("network", "transport_unavailable");
        let first = fx.decide_with(json!(10001), &[], None, None, Value::Null).unwrap();
        assert_eq!(first["budget"], json!("infrastructure"));
        assert_eq!(first["evidence"]["elapsed_s"], json!(1));
        assert_eq!(first["evidence"]["observed_cost_usd"], Value::Null);
        let old = applied(&first);
        fx.job["id"] = json!("job-new-question");
        fx.job["execution_identity"] = json!("job-new-question:lease-1");
        fx.job["created_at"] = json!(20000);
        let policy = json!({"max_infrastructure_retries": 1});
        let second = fx.decide_with(json!(20001), &[old], None, None, policy).unwrap();
        assert_eq!(second["budget"], json!("infrastructure"));
        assert_eq!(second["evidence"]["counts"]["infrastructure"], json!(0));
    }

    #[test]
    fn old_cycles_and_completed_workflows_cannot_repair_historical_failures() {
        let mut fx = Fx::new();
        fx.run["cycle"] = json!(1);
        assert_eq!(fx.decide()["reason"], json!("workflow_failure_superseded"));
        fx.run["cycle"] = json!(0);
        fx.run["status"] = json!("completed");
        assert_eq!(fx.decide()["action"], json!("none"));
    }

    #[test]
    fn distinct_healthy_fleet_alternative_is_tried_before_no_progress_stop() {
        let mut fx = Fx::new();
        fx.infrastructure("authentication", "login_expired");
        let first = applied(&fx.decide());
        fx.next_attempt();
        fx.job["worker_id"] = json!("worker-b");
        fx.job["harness"] = json!("codex");
        let pool = vec![fx.fleet[0].clone(), candidate("worker-c", "claude", json!({}))];
        let policy = json!({"max_identical_failures": 1});
        let d = fx
            .decide_with(json!(1010), &[first], Some(&pool), None, policy)
            .unwrap();
        assert_eq!(d["target"]["worker_id"], json!("worker-c"));
        assert_eq!(d["budget"], json!("infrastructure"));
    }

    #[test]
    fn infrastructure_budget_and_observed_attempt_costs_survive_restart_without_duplicate_counting() {
        let mut fx = Fx::new();
        fx.infrastructure("network", "transport_unavailable");
        fx.job["result"]["usage"] = json!({"total_cost_usd": 10, "billed_cost_usd": 10});
        let first = applied(&fx.decide());
        fx.next_attempt();
        fx.job["result"]["usage"]["billed_cost_usd"] = json!(20);
        let history = vec![first.clone(), first];
        let stopped = fx.history(&history);
        assert_eq!(stopped["reason"], json!("cost_budget_exhausted"));
        assert_eq!(stopped["evidence"]["observed_cost_usd"], json!(30));
        assert_eq!(stopped["evidence"]["cost_complete"], json!(false));
        assert_eq!(stopped["evidence"]["counts"]["infrastructure"], json!(1));
        fx.job["result"].as_object_mut().unwrap().remove("usage");
        let policy = json!({"max_infrastructure_retries": 1});
        assert_eq!(
            fx.policy(&history, policy)["reason"],
            json!("infrastructure_budget_exhausted")
        );
    }

    #[test]
    fn generic_review_executor_error_and_test_integrity_error_cannot_spend_code_budget() {
        let mut fx = Fx::new();
        fx.job["result"]["error"] = json!("WorkerError");
        assert_eq!(fx.decide()["budget"], json!("infrastructure"));
        fx.job["stage"] = json!("test");
        fx.job["harness"] = Value::Null;
        fx.job["result"]["error"] = json!("tests_modified_source");
        let d = fx.decide();
        assert_eq!(
            (get(&d, "action"), get(&d, "category"), get(&d, "budget")),
            (json!("stop"), json!("integrity"), Value::Null)
        );
    }

    #[test]
    fn lease_reconciliation_wait_is_bounded_and_unchanged_pinned_base_needs_no_bundle() {
        let mut fx = Fx::new();
        fx.infrastructure("lease", "lease_expired");
        let wait = fx.decide();
        let d = fx.decide_with(json!(1310), &[wait], None, None, Value::Null).unwrap();
        assert_eq!(d["reason"], json!("lease_reconciliation_wait_budget_exhausted"));
        fx.job["result"]["data"].as_object_mut().unwrap().remove("failure");
        fx.job["result"]["data"]["git"]["head"] = json!("a".repeat(40));
        fx.point["head"] = json!("a".repeat(40));
        fx.point["bundle"] = Value::Null;
        let d = fx.decide();
        assert_eq!(d["action"], json!("repair"));
        assert!(d["checkpoint"].get("bundle").is_none());
    }

    #[test]
    fn malformed_facts_raise_v1s_exception_classes() {
        let fx = Fx::new();
        let class = |run: &Value, job: &Value, now: Value, policy: Value| {
            decide_recovery(run, job, &now, &[], &fx.fleet, &[], &policy)
                .unwrap_err()
                .class
        };
        assert_eq!(
            class(&fx.run, &fx.job, json!(-1), Value::Null),
            PyErrorClass::ValueError
        );
        assert_eq!(
            class(&fx.run, &fx.job, json!(1010), json!({"x": 1})),
            PyErrorClass::ValueError
        );
        let mut other = fx.job.clone();
        other["run_id"] = json!("run-other");
        assert_eq!(
            class(&fx.run, &other, json!(1010), Value::Null),
            PyErrorClass::ValueError
        );
        let mut list_stage = fx.job.clone();
        list_stage["stage"] = json!(["review"]);
        assert_eq!(
            class(&fx.run, &list_stage, json!(1010), Value::Null),
            PyErrorClass::TypeError
        );
        let mut bad_exec = fx.job.clone();
        bad_exec["execution_identity"] = json!("lease token with spaces");
        assert_eq!(
            class(&fx.run, &bad_exec, json!(1010), Value::Null),
            PyErrorClass::ValueError
        );
        let mut iso = fx.run.clone();
        iso["created_at"] = json!("not a date");
        assert_eq!(class(&iso, &fx.job, json!(1010), Value::Null), PyErrorClass::ValueError);
        // An ISO creation time reads as v1's `fromisoformat(...).timestamp()`.
        let mut dated = fx.run.clone();
        dated["created_at"] = json!("1970-01-01T00:16:40Z");
        let d = decide_recovery(&dated, &fx.job, &json!(1010), &[], &fx.fleet, &[], &Value::Null).unwrap();
        assert_eq!(d.elapsed_s, PyNum::Float(10.0));
        // The typed entry point reads the documents and the controller time as v1 does.
        let run = crate::entities::run::Run::from_v1(&fx.run).unwrap();
        let step = crate::entities::step::Step::from_v1(&fx.job).unwrap();
        let typed = decide_step(
            &run,
            &step,
            kordlet_types::TsUs(1_010_000_000),
            &[],
            &fx.fleet,
            &[],
            &Value::Null,
        )
        .unwrap();
        assert_eq!(typed.at, PyNum::Float(1010.0));
        assert_eq!(typed.reason, "verified_exact_checkpoint_required");
        assert_eq!(super::super::classify::classify_step(&step).unwrap().category, "code");
        assert_eq!(RecoveryAction::parse("failover"), Some(RecoveryAction::Failover));
        assert!(RecoveryAction::Replan.is_applied() && !RecoveryAction::Wait.is_applied());
    }
}

/// Differential property tests against v1's own functions (`cargo xtask conformance --pure recovery`): generated
/// runs, steps, histories, candidates, checkpoints and policies go to `swarmhub/recovery.py` through the test kit's
/// shim and to this port, and the decisions (or the exception classes) must be equal.
#[cfg(test)]
mod differential {
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::super::budget::billed_cost_v1;
    use super::super::classify::classify_failure;
    use super::super::classify::py::digest;
    use super::decide_recovery;

    fn shim_available() -> bool {
        kordlet_testkit::pyfunc::PyFunc::start(&kordlet_testkit::pyfunc::repo_root()).is_ok()
    }

    fn pick(values: Vec<Value>) -> BoxedStrategy<Value> {
        prop::sample::select(values).boxed()
    }

    fn maybe(strategy: BoxedStrategy<Value>) -> BoxedStrategy<Option<Value>> {
        prop::option::weighted(0.6, strategy).boxed()
    }

    fn always(strategy: BoxedStrategy<Value>) -> BoxedStrategy<Option<Value>> {
        strategy.prop_map(Some).boxed()
    }

    /// An object with each named key present when its strategy yields a value.
    fn object(fields: Vec<(&'static str, BoxedStrategy<Option<Value>>)>) -> BoxedStrategy<Value> {
        let (names, strategies): (Vec<_>, Vec<_>) = fields.into_iter().unzip();
        strategies
            .prop_map(move |values| {
                let mut map = Map::new();
                for (name, value) in names.iter().zip(values) {
                    if let Some(value) = value {
                        map.insert((*name).to_string(), value);
                    }
                }
                Value::Object(map)
            })
            .boxed()
    }

    fn texts(items: &[&str]) -> Vec<Value> {
        items.iter().map(|s| json!(s)).collect()
    }

    fn head() -> BoxedStrategy<Value> {
        pick(vec![
            json!("a".repeat(40)),
            json!("b".repeat(40)),
            json!("d".repeat(40)),
            json!("not-a-head"),
        ])
    }

    fn small_number() -> BoxedStrategy<Value> {
        prop_oneof![
            12 => (0i64..40).prop_map(|n| json!(n)),
            6 => (0.0f64..40.0).prop_map(|f| json!(f)),
            1 => Just(json!(-1)),
            1 => Just(json!(true)),
            1 => Just(json!("3")),
        ]
        .boxed()
    }

    fn time() -> BoxedStrategy<Value> {
        prop_oneof![
            4 => (1000i64..400_000).prop_map(|n| json!(n)),
            2 => (1000.0f64..400_000.0).prop_map(|f| json!(f)),
            1 => Just(json!("1970-01-01T00:16:40+00:00")),
            1 => Just(json!("1970-01-02T00:00:00.500Z")),
            1 => Just(json!("1970-01-01T05:00:00.250000+02:00")),
            1 => Just(json!("not a date")),
        ]
        .boxed()
    }

    fn categories() -> Vec<Value> {
        texts(&[
            "network",
            "runtime",
            "dependency",
            "evidence",
            "review",
            "test",
            "plan",
            "code",
            "context",
            "lease",
            "authentication",
            "quota",
            "model",
            "sandbox",
            "integrity",
            "authority",
            "configuration",
            "policy",
            "unknown",
            "bad code!",
        ])
    }

    fn reasons() -> Vec<Value> {
        let mut all = texts(&[
            "transport_unavailable",
            "process_start_failed",
            "dependency_tool_missing",
            "dependency_scope",
            "checksum_mismatch",
            "source_mismatch",
            "lease_expired",
            "timeout",
            "completed_cleanup_failed",
            "cancelled",
            "dependency_cancelled",
            "dependency_merge_conflict",
            "invalid_plan",
            "command_failed",
            "findings",
            "artifact_missing",
            "worker_unavailable",
            "review_verdict_unreadable",
            "specific_code",
            "tests_modified_source",
            "permission_denied",
        ]);
        all.push(json!(null));
        all.push(json!(7));
        all
    }

    fn result() -> BoxedStrategy<Value> {
        let failure = object(vec![
            ("category", maybe(pick(categories()))),
            ("reason", maybe(pick(reasons()))),
            (
                "provider_code",
                maybe(pick(vec![json!("rate_limit_error"), json!("PRIVATE-x"), json!(3)])),
            ),
        ]);
        let git = object(vec![("base_commit", maybe(head())), ("head", maybe(head()))]);
        let commands = prop::collection::vec(
            pick(vec![
                json!({"returncode": 0}),
                json!({"returncode": 1}),
                json!({"returncode": true}),
                json!({"returncode": 1.5}),
                json!("x"),
            ]),
            0..4,
        )
        .prop_map(Value::Array)
        .boxed();
        let usage = prop_oneof![
            10 => pick(vec![
                json!({"total_cost_usd": 3}),
                json!({"billed_cost_usd": 2.5}),
                json!({"billed_cost_usd": 30}),
                json!({"input_tokens": 1}),
                json!("x"),
            ]),
            1 => Just(json!({"billed_cost_usd": -1})),
        ]
        .boxed();
        let data = object(vec![
            ("failure", maybe(failure)),
            ("git", maybe(git)),
            ("commands", maybe(commands)),
        ]);
        prop_oneof![
            40 => object(vec![
                ("ok", maybe(pick(vec![json!(false), json!(true), json!(null)]))),
                ("error", maybe(pick(reasons()))),
                ("summary", maybe(pick(vec![
                    json!("Review found a problem"),
                    json!("Dependency merge conflict; requires repair: a.txt"),
                    json!("Invalid worker evidence: hash"),
                    json!(5),
                ]))),
                ("data", maybe(data)),
                ("usage", maybe(usage)),
            ]),
            1 => Just(json!("not an object")),
        ]
        .boxed()
    }

    fn stage() -> BoxedStrategy<Value> {
        prop_oneof![
            60 => pick(texts(&["plan", "implement", "implement", "test", "review", "review", "answer", "merge", "deploy"])),
            1 => Just(json!("brainstorm")),
            1 => Just(json!(["review"])),
        ]
        .boxed()
    }

    fn mostly(common: Value, rare: Value) -> BoxedStrategy<Value> {
        prop_oneof![60 => Just(common), 1 => Just(rare)].boxed()
    }

    fn rarely(strategy: BoxedStrategy<Value>) -> BoxedStrategy<Option<Value>> {
        prop::option::weighted(0.1, strategy).boxed()
    }

    fn job() -> BoxedStrategy<Value> {
        object(vec![
            ("id", always(mostly(json!("job-1"), json!("bad id!")))),
            ("run_id", always(mostly(json!("run-1"), json!("run-2")))),
            ("project", always(mostly(json!("demo"), json!("other")))),
            ("stage", always(stage())),
            (
                "status",
                always(pick(texts(&[
                    "failed",
                    "failed",
                    "failed",
                    "failed",
                    "blocked",
                    "lost",
                    "queued",
                    "cancelled",
                ]))),
            ),
            (
                "attempt",
                maybe(pick(vec![json!(0), json!(1), json!(2), json!(1.0), json!(true)])),
            ),
            ("cycle", rarely(pick(vec![json!(0), json!(1), json!(0.0)]))),
            (
                "worker_id",
                maybe(pick(vec![
                    json!("worker-a"),
                    json!("worker-b"),
                    json!(null),
                    json!("-bad"),
                ])),
            ),
            (
                "harness",
                maybe(pick(vec![json!("codex"), json!("claude"), json!(null), json!("gpt")])),
            ),
            (
                "execution_identity",
                rarely(pick(vec![
                    json!("job-1:lease-1"),
                    json!("job-1:lease-1"),
                    json!(""),
                    json!("has space"),
                    json!(4),
                ])),
            ),
            (
                "requirements",
                maybe(pick(vec![
                    json!({}),
                    json!({}),
                    json!({}),
                    json!({"worker_id": "worker-b"}),
                    json!({"machines": ["host-b"]}),
                    json!({"capabilities": ["gui"]}),
                    json!({"capabilities": "g"}),
                ])),
            ),
            ("lease_fenced", maybe(pick(vec![json!(true), json!(false)]))),
            ("outcome_reconciled", maybe(pick(vec![json!(true), json!(1)]))),
            ("source_head", maybe(head())),
            ("dispatch_blocked", maybe(pick(vec![json!(true), json!(0)]))),
            ("created_at", maybe(time())),
            ("observed_cost_usd", rarely(small_number())),
            ("result", always(result())),
            ("dispatch_workspace", rarely(Just(json!({"x": 1})).boxed())),
        ])
    }

    fn run() -> BoxedStrategy<Value> {
        object(vec![
            ("id", always(Just(json!("run-1")).boxed())),
            ("project", always(Just(json!("demo")).boxed())),
            (
                "status",
                maybe(pick(texts(&[
                    "running",
                    "running",
                    "failed",
                    "failed",
                    "completed",
                    "cancelled",
                ]))),
            ),
            ("created_at", maybe(time())),
            (
                "base_commit",
                maybe(pick(vec![json!("a".repeat(40)), json!("a".repeat(40)), json!("")])),
            ),
            (
                "cycle",
                rarely(pick(vec![
                    json!(0),
                    json!(0),
                    json!(1),
                    json!(6),
                    json!(2.0),
                    json!(-1),
                ])),
            ),
            ("execution_mode", maybe(pick(texts(&["lane", "standard"])))),
            ("autopilot", maybe(pick(vec![json!(true), json!(false), json!(1)]))),
            ("history_only", rarely(pick(vec![json!(true), json!(false)]))),
            ("kind", rarely(pick(texts(&["session_history", "standard"])))),
            ("publication_attempted", rarely(pick(vec![json!(true), json!(false)]))),
            ("implementation_started", maybe(pick(vec![json!(true), json!(false)]))),
            ("observed_cost_usd", rarely(small_number())),
            ("observed_cost_complete", maybe(pick(vec![json!(true), json!(false)]))),
            (
                "recovery_clock_at",
                maybe(pick(vec![json!(300_000), json!(5.5), json!(true)])),
            ),
        ])
    }

    fn failure_ids() -> Vec<Value> {
        let mut ids: Vec<Value> = (0..3)
            .map(|attempt| {
                json!(digest(
                    &json!({"run": "run-1", "job": "job-1", "execution": format!("job-1:{attempt}")})
                ))
            })
            .collect();
        ids.push(json!(digest(
            &json!({"run": "run-1", "job": "job-1", "execution": "job-1:lease-1"})
        )));
        ids.push(json!("f-other"));
        ids
    }

    fn history_entry() -> BoxedStrategy<Value> {
        let side = object(vec![
            ("worker_id", maybe(pick(texts(&["worker-a", "worker-b", "worker-c"])))),
            (
                "harness",
                maybe(pick(vec![json!("codex"), json!("claude"), json!(null)])),
            ),
        ]);
        object(vec![
            (
                "run_id",
                always(prop_oneof![10 => Just(json!("run-1")), 1 => Just(json!("run-2"))].boxed()),
            ),
            ("job_id", maybe(pick(texts(&["job-1", "job-2"])))),
            ("failure_id", maybe(pick(failure_ids()))),
            (
                "action",
                maybe(pick(texts(&[
                    "retry", "failover", "repair", "replan", "wait", "stop", "none",
                ]))),
            ),
            ("applied", maybe(pick(vec![json!(true), json!(false), json!(1)]))),
            (
                "budget",
                maybe(pick(vec![
                    json!("infrastructure"),
                    json!("code"),
                    json!("replan"),
                    json!(null),
                ])),
            ),
            ("category", maybe(pick(texts(&["integrity", "infrastructure", "code"])))),
            ("source_head", maybe(head())),
            (
                "at",
                maybe(pick(vec![
                    json!(1000),
                    json!(1500.5),
                    json!(1200),
                    json!(-3),
                    json!("x"),
                ])),
            ),
            (
                "attempt_cost_usd",
                rarely(pick(vec![json!(1), json!(2.25), json!(null), json!(-1)])),
            ),
            ("origin", maybe(side.clone())),
            ("target", maybe(side)),
        ])
    }

    fn candidate() -> BoxedStrategy<Value> {
        object(vec![
            (
                "worker_id",
                always(pick(texts(&[
                    "worker-a", "worker-b", "worker-b", "worker-c", "worker-c", "bad id",
                ]))),
            ),
            ("machine", maybe(pick(texts(&["host-a", "host-b"])))),
            (
                "project",
                always(prop_oneof![10 => Just(json!("demo")), 1 => Just(json!("other"))].boxed()),
            ),
            (
                "harness",
                always(pick(vec![
                    json!("codex"),
                    json!("codex"),
                    json!("claude"),
                    json!("claude"),
                    json!(null),
                    json!("gpt"),
                ])),
            ),
            (
                "eligible",
                always(prop_oneof![10 => Just(json!(true)), 1 => Just(json!(false))].boxed()),
            ),
            (
                "healthy",
                always(prop_oneof![10 => Just(json!(true)), 1 => Just(json!(1))].boxed()),
            ),
            ("busy", maybe(pick(vec![json!(true), json!(false)]))),
            (
                "stages",
                always(pick(vec![
                    json!(["plan", "implement", "review", "answer"]),
                    json!(["test"]),
                    json!(["implement", "test", "review", "answer", "merge", "deploy", "plan"]),
                    json!(["implement", "test", "review", "answer", "merge", "deploy", "plan"]),
                    json!("review"),
                ])),
            ),
            ("capabilities", maybe(pick(vec![json!([]), json!(["gui"])]))),
        ])
    }

    fn checkpoint() -> BoxedStrategy<Value> {
        let bundle = object(vec![
            ("id", always(pick(texts(&["artifact-1", "bad id!"])))),
            ("sha256", always(pick(vec![json!("c".repeat(64)), json!("c")]))),
            ("base_commit", maybe(head())),
            ("head", maybe(head())),
        ]);
        object(vec![
            (
                "verified",
                always(prop_oneof![10 => Just(json!(true)), 1 => Just(json!(1))].boxed()),
            ),
            ("run_id", always(Just(json!("run-1")).boxed())),
            ("project", always(Just(json!("demo")).boxed())),
            ("job_id", always(pick(texts(&["job-1", "job-test", "job-impl"])))),
            ("stage", always(pick(texts(&["test", "implement"])))),
            ("cycle", maybe(pick(vec![json!(0), json!(0.0), json!(1)]))),
            ("succeeded", maybe(pick(vec![json!(true), json!(false)]))),
            ("base_commit", maybe(head())),
            ("head", maybe(head())),
            ("bundle", maybe(bundle)),
            ("path", maybe(Just(json!("/private/secret")).boxed())),
        ])
    }

    fn policy() -> BoxedStrategy<Value> {
        prop_oneof![
            12 => Just(json!(null)),
            6 => object(vec![
                ("max_infrastructure_retries", rarely(pick(vec![json!(0), json!(1), json!(8)]))),
                ("max_code_repairs", rarely(pick(vec![json!(0), json!(2), json!(6)]))),
                ("max_replans", rarely(pick(vec![json!(0), json!(1)]))),
                ("max_integrity_retries", rarely(pick(vec![json!(0), json!(2)]))),
                ("max_identical_failures", rarely(pick(vec![json!(1), json!(2), json!(3)]))),
                ("max_elapsed_s", rarely(pick(vec![json!(100), json!(259_200), json!(100.5)]))),
                ("max_cost_usd", rarely(pick(vec![json!(2), json!(25), json!(2.5)]))),
                ("max_wait_s", rarely(pick(vec![json!(0), json!(300), json!(1.5)]))),
                ("retry_after_s", rarely(pick(vec![json!(15), json!(2.5)]))),
                ("allowed_harnesses", rarely(pick(vec![json!(["codex"]), json!(["codex", "claude"]), json!([])]))),
                ("failover_harnesses", rarely(pick(vec![json!(["claude"]), json!([]), json!(["codex", "codex"])]))),
            ]),
            1 => pick(vec![
                json!({"unknown_field": 1}),
                json!({"max_replans": 1.0}),
                json!({"max_infrastructure_retries": 101}),
                json!({"max_elapsed_s": -1}),
                json!({"allowed_harnesses": ["gpt"]}),
                json!({"failover_harnesses": "codex"}),
                json!({"failover_harnesses": [["codex"]]}),
                json!("text"),
                json!(0),
            ]),
        ]
        .boxed()
    }

    fn request() -> BoxedStrategy<Value> {
        let now = prop_oneof![
            20 => (1000i64..400_000).prop_map(|n| json!(n)),
            10 => (1000.0f64..400_000.0).prop_map(|f| json!(f)),
            1 => Just(json!(-1)),
            1 => Just(json!(true)),
        ];
        (
            run(),
            job(),
            now,
            prop::collection::vec(history_entry(), 0..5),
            prop::collection::vec(candidate(), 0..5),
            prop::collection::vec(checkpoint(), 0..3),
            policy(),
        )
            .prop_map(|(run, job, now, history, candidates, checkpoints, policy)| {
                json!({"args": [run, job], "kwargs": {"now": now, "history": history, "candidates": candidates,
                    "checkpoints": checkpoints, "policy": policy}})
            })
            .boxed()
    }

    fn port_decide(request: &Value) -> Value {
        let args = &request["args"];
        let kwargs = &request["kwargs"];
        let list = |key: &str| kwargs[key].as_array().cloned().unwrap_or_default();
        match decide_recovery(
            &args[0],
            &args[1],
            &kwargs["now"],
            &list("history"),
            &list("candidates"),
            &list("checkpoints"),
            &kwargs["policy"],
        ) {
            Ok(decision) => json!({"value": decision.to_v1()}),
            Err(e) => json!({"raises": e.class_name()}),
        }
    }

    #[test]
    fn differential_recovery_decide_recovery() {
        if !shim_available() {
            eprintln!("python3 is not available: the differential test of decide_recovery is skipped");
            return;
        }
        kordlet_testkit::pyfunc::differential("recovery.decide_recovery", request(), port_decide);
    }

    #[test]
    fn differential_recovery_classify_failure() {
        if !shim_available() {
            eprintln!("python3 is not available: the differential test of classify_failure is skipped");
            return;
        }
        let strategy = job().prop_map(|job| json!({"args": [job]}));
        kordlet_testkit::pyfunc::differential("recovery.classify_failure", strategy, |request| match classify_failure(
            &request["args"][0],
        ) {
            Ok(c) => json!({"value": c.to_v1()}),
            Err(e) => json!({"raises": e.class_name()}),
        });
    }

    #[test]
    fn differential_recovery_billed_cost() {
        if !shim_available() {
            eprintln!("python3 is not available: the differential test of billed_cost is skipped");
            return;
        }
        let usage = object(vec![
            ("total_cost_usd", maybe(small_number())),
            ("billed_cost_usd", maybe(small_number())),
            ("input_tokens", maybe(Just(json!(3)).boxed())),
        ]);
        let strategy = prop_oneof![8 => usage, 1 => Just(json!(null)), 1 => Just(json!([1]))]
            .prop_map(|usage| json!({"args": [usage]}));
        kordlet_testkit::pyfunc::differential(
            "recovery.billed_cost",
            strategy,
            |request| json!({"value": billed_cost_v1(&request["args"][0]).unwrap_or(Value::Null)}),
        );
    }
}
