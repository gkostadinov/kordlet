//! Recovery budgets: v1's default policy, its bounds and ceiling, the project enrollment that narrows it, and the
//! observed-cost rules (`swarmhub/recovery.py:23-31, 140-167`; `controller.py:1573-1596, 1676-1705`).
//!
//! This is a frozen safety surface: the limits here bound every automatic retry, repair and replan, and only billed
//! spend counts against the cost limit.

use serde_json::{Map, Value, json};

use super::classify::py::{PyError, PyNum, eq, number, set_of};

/// v1 `REPAIR_CYCLE_CEILING` (`recovery.py:31`): no project or owner goes past ten repair rounds.
pub const REPAIR_CYCLE_CEILING: i64 = 10;

/// The keys of v1's `DEFAULT_POLICY` (`recovery.py:23-28`).
pub const POLICY_KEYS: [&str; 11] = [
    "max_infrastructure_retries",
    "max_code_repairs",
    "max_replans",
    "max_integrity_retries",
    "max_identical_failures",
    "max_elapsed_s",
    "max_cost_usd",
    "max_wait_s",
    "retry_after_s",
    "allowed_harnesses",
    "failover_harnesses",
];

/// v1 `DEFAULT_POLICY` as JSON.
pub fn default_policy() -> Value {
    json!({
        "max_infrastructure_retries": 8, "max_code_repairs": 6, "max_replans": 1, "max_integrity_retries": 2,
        "max_identical_failures": 3, "max_elapsed_s": 72 * 3600, "max_cost_usd": 25,
        "max_wait_s": 300, "retry_after_s": 15,
        "allowed_harnesses": ["codex", "claude"], "failover_harnesses": ["codex", "claude"],
    })
}

/// A validated recovery policy (v1 `_policy`).
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryPolicy {
    pub max_infrastructure_retries: i64,
    pub max_code_repairs: i64,
    pub max_replans: i64,
    pub max_integrity_retries: i64,
    pub max_identical_failures: i64,
    pub max_elapsed_s: PyNum,
    pub max_cost_usd: PyNum,
    pub max_wait_s: PyNum,
    pub retry_after_s: PyNum,
    pub allowed_harnesses: Vec<String>,
    pub failover_harnesses: Vec<String>,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        parse_policy(&Value::Null).unwrap_or_else(|_| unreachable!("the default policy is valid"))
    }
}

fn harness_list(value: &Value) -> Result<Vec<String>, PyError> {
    let invalid = || PyError::value("Invalid recovery harness policy");
    if !value.is_array() {
        return Err(invalid());
    }
    let members = set_of(value)?;
    let mut out = Vec::new();
    for member in members {
        match member.as_str() {
            Some(h) if crate::worker_reg::HARNESSES.contains(&h) => out.push(h.to_string()),
            _ => return Err(invalid()),
        }
    }
    Ok(out)
}

/// v1 `_policy(values)`: the defaults overlaid with `values`, every bound checked. A falsy value is the defaults;
/// another non-object, an unknown key or a value out of bounds is v1's `ValueError`.
pub fn parse_policy(values: &Value) -> Result<RecoveryPolicy, PyError> {
    let values = if crate::entities::run::truthy(values) {
        values.clone()
    } else {
        Value::Object(Map::new())
    };
    let Value::Object(values) = values else {
        return Err(PyError::value("Unknown recovery policy field"));
    };
    if values.keys().any(|k| !POLICY_KEYS.contains(&k.as_str())) {
        return Err(PyError::value("Unknown recovery policy field"));
    }
    let mut policy = match default_policy() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    policy.extend(values);
    let bound = |key: &str| -> Result<i64, PyError> {
        match policy.get(key) {
            Some(Value::Number(n)) => n
                .as_i64()
                .filter(|v| (0..=100).contains(v))
                .ok_or_else(|| PyError::value("Invalid recovery retry bound")),
            _ => Err(PyError::value("Invalid recovery retry bound")),
        }
    };
    let max_infrastructure_retries = bound("max_infrastructure_retries")?;
    let max_code_repairs = bound("max_code_repairs")?;
    let max_replans = bound("max_replans")?;
    let max_integrity_retries = bound("max_integrity_retries")?;
    let max_identical_failures = bound("max_identical_failures")?;
    let max_elapsed_s = number(policy.get("max_elapsed_s"), "max_elapsed_s")?;
    let max_cost_usd = number(policy.get("max_cost_usd"), "max_cost_usd")?;
    let max_wait_s = number(policy.get("max_wait_s"), "max_wait_s")?;
    let retry_after_s = number(policy.get("retry_after_s"), "retry_after_s")?;
    let allowed_harnesses = harness_list(&policy["allowed_harnesses"])?;
    let failover_harnesses = harness_list(&policy["failover_harnesses"])?;
    Ok(RecoveryPolicy {
        max_infrastructure_retries,
        max_code_repairs,
        max_replans,
        max_integrity_retries,
        max_identical_failures,
        max_elapsed_s,
        max_cost_usd,
        max_wait_s,
        retry_after_s,
        allowed_harnesses,
        failover_harnesses,
    })
}

impl RecoveryPolicy {
    /// The limit of a budget class, as the public recovery state shows it (`controller.py:1886-1890`).
    pub fn limit_of(&self, budget: &str) -> i64 {
        match budget {
            "code" => self.max_code_repairs,
            "replan" => self.max_replans,
            _ => self.max_infrastructure_retries,
        }
    }
}

/// v1 `billed_cost(usage)` (`recovery.py:140-151`), returning v1's value as is: `usage["billed_cost_usd"]` when the
/// key is present (whatever it holds), `0` when only the API-price estimate `total_cost_usd` is present (a
/// subscription bills nothing per token), else `None`. The caller validates the number.
pub fn billed_cost_v1(usage: &Value) -> Option<Value> {
    let usage = usage.as_object()?;
    if let Some(value) = usage.get("billed_cost_usd") {
        return Some(value.clone());
    }
    usage.contains_key("total_cost_usd").then(|| Value::from(0))
}

/// The billed spend of one attempt in dollars, or `None` when the provider reported no cost (or a non-number).
pub fn billed_cost(usage: &Value) -> Option<f64> {
    billed_cost_v1(usage).and_then(|v| match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    })
}

/// v1 `_recovery_policy(project)` (`controller.py:1573-1596`): the project's `recovery` enrollment narrowed by its
/// harness permissions and repair limit, as the JSON `policy` that `decide_recovery` validates. `Err` is v1's
/// `ValueError` text.
pub fn project_policy(project: &Value) -> Result<Value, String> {
    let empty = Value::Object(Map::new());
    let settings = project.get("recovery").unwrap_or(&empty);
    let Some(settings) = settings.as_object() else {
        return Err("Invalid recovery enrollment".to_string());
    };
    if settings
        .keys()
        .any(|k| k != "enabled" && !POLICY_KEYS.contains(&k.as_str()))
    {
        return Err("Invalid recovery enrollment".to_string());
    }
    let mut policy: Map<String, Value> = settings
        .iter()
        .filter(|(k, _)| k.as_str() != "enabled")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if settings.get("enabled").is_some_and(|v| !v.is_boolean()) {
        return Err("Invalid recovery enable flag".to_string());
    }
    let both = json!(["codex", "claude"]);
    let permitted = project.get("allowed_harnesses").cloned().unwrap_or(both);
    let requested = policy
        .get("allowed_harnesses")
        .cloned()
        .unwrap_or_else(|| permitted.clone());
    if !only_known_harnesses(&requested)? {
        return Err("Invalid recovery harness enrollment".to_string());
    }
    let allowed = filter_in(&requested, &permitted)?;
    policy.insert("allowed_harnesses".to_string(), Value::Array(allowed));
    let failover = project
        .get("failover_harnesses")
        .cloned()
        .unwrap_or_else(|| permitted.clone());
    let chosen = policy
        .get("failover_harnesses")
        .cloned()
        .unwrap_or_else(|| failover.clone());
    if !only_known_harnesses(&chosen)? {
        return Err("Invalid recovery failover enrollment".to_string());
    }
    let chosen = filter_in(&filter_in(&chosen, &failover)?.into(), &permitted)?;
    policy.insert("failover_harnesses".to_string(), Value::Array(chosen));
    let maximum = project.get("max_repairs").cloned().unwrap_or(Value::from(6));
    let requested = policy.get("max_code_repairs").cloned().unwrap_or(Value::from(6));
    let int = |v: &Value| v.as_i64().filter(|n| *n >= 0 && (v.is_i64() || v.is_u64()));
    let (Some(maximum), Some(requested)) = (int(&maximum), int(&requested)) else {
        return Err("Invalid repair enrollment".to_string());
    };
    policy.insert(
        "max_code_repairs".to_string(),
        Value::from(maximum.min(requested).min(REPAIR_CYCLE_CEILING)),
    );
    Ok(Value::Object(policy))
}

/// `isinstance(x, list) and set(x) <= {"codex", "claude"}`, omp and Paseo known too (a project allows them only when
/// the owner chose them); an unhashable member is v1's `TypeError`, reported as the same refusal text.
fn only_known_harnesses(value: &Value) -> Result<bool, String> {
    if !value.is_array() {
        return Ok(false);
    }
    let members = set_of(value).map_err(|e| e.message)?;
    Ok(members
        .iter()
        .all(|m| m.as_str().is_some_and(|h| crate::worker_reg::HARNESSES.contains(&h))))
}

/// `[h for h in items if h in allowed]` with Python's `in` on the allowed container.
fn filter_in(items: &Value, allowed: &Value) -> Result<Vec<Value>, String> {
    let items = items.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for item in items {
        if super::classify::py::contains(allowed, &item).map_err(|e| e.message)? {
            out.push(item);
        }
    }
    Ok(out)
}

/// v1 `_recovery_cost(job, jobs, history)` (`controller.py:1676-1705`): the observed billed cost of the attempts of
/// the workflow (or of this question alone) and whether every attempt reported one. `Err` is v1's `ValueError`
/// for a recorded cost that is not a finite non-negative number.
pub fn observed_cost(job: &Value, jobs: &[Value], history: &[Value]) -> Result<(Option<PyNum>, bool), String> {
    let answer = job.get("stage").and_then(Value::as_str) == Some("answer");
    let selected: Vec<&Value> = if answer {
        jobs.iter().filter(|item| eq_opt_id(item, job)).collect()
    } else {
        jobs.iter()
            .filter(|item| item.get("stage").and_then(Value::as_str) != Some("answer"))
            .collect()
    };
    let ids: Vec<&Value> = selected.iter().filter_map(|item| item.get("id")).collect();
    // Insertion-ordered dict keyed by execution identity, as v1's `costs`.
    let mut costs: Vec<(Value, Value)> = Vec::new();
    let mut put = |key: Value, value: Value| match costs.iter_mut().find(|(k, _)| eq(k, &key)) {
        Some(slot) => slot.1 = value,
        None => costs.push((key, value)),
    };
    for record in history {
        let value = record.get("attempt_cost_usd");
        let job_id = record.get("job_id").unwrap_or(&Value::Null);
        if ids.iter().any(|id| eq(id, job_id)) && value.is_some_and(|v| !v.is_null()) {
            let key = record.get("execution_identity").cloned().unwrap_or(Value::Null);
            put(key, value.cloned().unwrap_or(Value::Null));
        }
    }
    let mut expected: Vec<String> = Vec::new();
    for item in &selected {
        if !item.get("harness").is_some_and(crate::entities::run::truthy) {
            continue;
        }
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let empty = Value::Object(Map::new());
        for previous in item
            .get("attempt_history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let attempt = previous.get("attempt").cloned().unwrap_or(Value::from(0));
            let key = format!("{id}:{}", super::classify::py::str_of(&attempt));
            expected.push(key.clone());
            let usage = previous.get("result").and_then(|r| r.get("usage")).unwrap_or(&empty);
            if let Some(value) = billed_cost_v1(usage) {
                put(Value::String(key), value);
            }
        }
        let attempt = item.get("attempt").cloned().unwrap_or(Value::from(0));
        if crate::entities::run::truthy(&attempt) {
            let key = format!("{id}:{}", super::classify::py::str_of(&attempt));
            expected.push(key.clone());
            let status = item.get("status").and_then(Value::as_str).unwrap_or_default();
            if ["succeeded", "failed", "blocked", "lost"].contains(&status) {
                let usage = item.get("result").and_then(|r| r.get("usage")).unwrap_or(&empty);
                if let Some(value) = billed_cost_v1(usage) {
                    put(Value::String(key), value);
                }
            }
        }
    }
    let mut total: Option<PyNum> = None;
    for (_, value) in &costs {
        let n = number(Some(value), "observed cost").map_err(|_| "Invalid observed provider cost".to_string())?;
        total = Some(total.unwrap_or(PyNum::Int(0)).plus(n));
    }
    let complete = !expected.is_empty()
        && expected
            .iter()
            .all(|key| costs.iter().any(|(k, _)| k.as_str() == Some(key.as_str())));
    Ok((total, complete))
}

fn eq_opt_id(item: &Value, job: &Value) -> bool {
    super::classify::py::eq_opt(item.get("id"), job.get("id"))
}

#[cfg(test)]
mod tests {
    use super::super::classify::py::PyErrorClass;
    use super::*;

    #[test]
    fn the_default_policy_is_v1s() {
        let p = RecoveryPolicy::default();
        assert_eq!(p.max_infrastructure_retries, 8);
        assert_eq!(p.max_code_repairs, 6);
        assert_eq!(p.max_replans, 1);
        assert_eq!(p.max_integrity_retries, 2);
        assert_eq!(p.max_identical_failures, 3);
        assert_eq!(p.max_elapsed_s, PyNum::Int(259_200));
        assert_eq!(p.max_cost_usd, PyNum::Int(25));
        assert_eq!(p.max_wait_s, PyNum::Int(300));
        assert_eq!(p.retry_after_s, PyNum::Int(15));
        assert_eq!(p.allowed_harnesses, ["codex", "claude"]);
        assert_eq!(REPAIR_CYCLE_CEILING, 10);
        assert_eq!(p.limit_of("code"), 6);
        assert_eq!(p.limit_of("replan"), 1);
        assert_eq!(p.limit_of("infrastructure"), 8);
    }

    #[test]
    fn policy_bounds_are_checked_as_v1() {
        for falsy in [json!(null), json!({}), json!(0), json!([]), json!("")] {
            assert_eq!(parse_policy(&falsy), Ok(RecoveryPolicy::default()));
        }
        for bad in [
            json!("x"),
            json!({"nope": 1}),
            json!({"max_replans": 101}),
            json!({"max_replans": -1}),
            json!({"max_replans": 1.0}),
            json!({"max_replans": true}),
            json!({"max_cost_usd": -1}),
            json!({"max_cost_usd": false}),
            json!({"allowed_harnesses": ["gpt"]}),
            json!({"allowed_harnesses": "codex"}),
        ] {
            assert_eq!(parse_policy(&bad).unwrap_err().class, PyErrorClass::ValueError, "{bad}");
        }
        assert_eq!(
            parse_policy(&json!({"failover_harnesses": [["codex"]]}))
                .unwrap_err()
                .class,
            PyErrorClass::TypeError
        );
        let p = parse_policy(&json!({"max_cost_usd": 2.5, "failover_harnesses": []})).unwrap();
        assert_eq!(p.max_cost_usd, PyNum::Float(2.5));
        assert!(p.failover_harnesses.is_empty());
    }

    #[test]
    fn only_billed_cost_counts() {
        assert_eq!(billed_cost_v1(&json!({"total_cost_usd": 1000})), Some(json!(0)));
        assert_eq!(
            billed_cost_v1(&json!({"total_cost_usd": 10, "billed_cost_usd": 4.5})),
            Some(json!(4.5))
        );
        assert_eq!(billed_cost_v1(&json!({"input_tokens": 3})), None);
        assert_eq!(billed_cost_v1(&json!(null)), None);
        assert_eq!(billed_cost(&json!({"billed_cost_usd": "x"})), None);
        assert_eq!(billed_cost(&json!({"billed_cost_usd": 3})), Some(3.0));
    }

    #[test]
    fn the_project_enrollment_narrows_the_policy() {
        let policy = project_policy(
            &json!({"managed": true, "allowed_harnesses": ["codex"], "max_repairs": 12,
            "recovery": {"enabled": true, "max_code_repairs": 20}}),
        )
        .unwrap();
        assert_eq!(policy["allowed_harnesses"], json!(["codex"]));
        assert_eq!(policy["failover_harnesses"], json!(["codex"]));
        assert_eq!(policy["max_code_repairs"], json!(10), "the ceiling wins");
        assert!(policy.get("enabled").is_none());
        let policy = project_policy(&json!({"max_repairs": 2})).unwrap();
        assert_eq!(policy["max_code_repairs"], json!(2));
        assert_eq!(policy["allowed_harnesses"], json!(["codex", "claude"]));
        for bad in [
            json!({"recovery": "on"}),
            json!({"recovery": {"x": 1}}),
            json!({"recovery": {"enabled": 1}}),
            json!({"recovery": {"allowed_harnesses": ["gpt"]}}),
            json!({"recovery": {"failover_harnesses": "codex"}}),
            json!({"max_repairs": -1}),
            json!({"max_repairs": 1.5}),
            json!({"recovery": {"max_code_repairs": true}}),
        ] {
            assert!(project_policy(&bad).is_err(), "{bad}");
        }
        let narrowed = project_policy(
            &json!({"allowed_harnesses": ["claude"], "failover_harnesses": ["codex", "claude"],
            "recovery": {"failover_harnesses": ["codex", "claude"]}}),
        )
        .unwrap();
        assert_eq!(narrowed["failover_harnesses"], json!(["claude"]));
        // A project that allows Paseo keeps a valid recovery policy that may fail over to it.
        let paseo = project_policy(&json!({"allowed_harnesses": ["paseo", "codex"]})).unwrap();
        assert_eq!(paseo["allowed_harnesses"], json!(["paseo", "codex"]));
        assert_eq!(paseo["failover_harnesses"], json!(["paseo", "codex"]));
        assert!(parse_policy(&paseo).is_ok());
    }

    #[test]
    fn observed_cost_counts_each_attempt_once_and_knows_when_it_is_complete() {
        let jobs = vec![
            json!({"id": "job-1", "stage": "implement", "harness": "codex", "attempt": 2, "status": "failed",
                "result": {"usage": {"billed_cost_usd": 3}},
                "attempt_history": [{"attempt": 1, "result": {"usage": {"total_cost_usd": 9}}}]}),
            json!({"id": "job-2", "stage": "test", "harness": null, "attempt": 1, "status": "succeeded"}),
            json!({"id": "job-3", "stage": "answer", "harness": "claude", "attempt": 1, "status": "failed",
                "result": {"usage": {"billed_cost_usd": 100}}}),
        ];
        let history = vec![json!({"job_id": "job-1", "execution_identity": "job-1:2", "attempt_cost_usd": 2.5})];
        let (cost, complete) = observed_cost(&jobs[0], &jobs, &history).unwrap();
        // The attempt's own receipt replaces the recorded one of the same execution; the estimate counts as 0.
        assert_eq!(cost, Some(PyNum::Int(3)));
        assert!(complete);
        let (cost, complete) = observed_cost(&jobs[2], &jobs, &[]).unwrap();
        assert_eq!(cost, Some(PyNum::Int(100)));
        assert!(complete);
        let running =
            vec![json!({"id": "job-4", "stage": "plan", "harness": "codex", "attempt": 1, "status": "running"})];
        assert_eq!(observed_cost(&running[0], &running, &[]).unwrap(), (None, false));
        let bad = vec![json!({"job_id": "job-4", "execution_identity": "x", "attempt_cost_usd": -1})];
        assert!(observed_cost(&running[0], &running, &bad).is_err());
    }
}
