//! Recovery targets: v1's `_candidates`, which keeps the controller-attested
//! candidates that may take the recovered stage, and the controller's `_recovery_candidates`
//! (`controller.py:1643-1674`), which builds those facts from the fleet.

use std::cmp::Ordering;

use serde_json::{Map, Value, json};

use super::budget::RecoveryPolicy;
use super::classify::Classified;
use super::classify::py::{PyError, contains, eq, eq_opt, identity, subset, truthy};

/// The sort key of one candidate (v1's tuple): busy last, then not the failed worker, then not its harness, then by
/// worker id and harness.
fn key_cmp(a: &Value, b: &Value, job: &Value) -> Ordering {
    let busy = |c: &Value| c.get("busy") == Some(&Value::Bool(true));
    let same_worker = |c: &Value| eq_opt(c.get("worker_id"), job.get("worker_id"));
    let same_harness = |c: &Value| eq_opt(c.get("harness"), job.get("harness"));
    busy(a)
        .cmp(&busy(b))
        .then(same_worker(a).cmp(&same_worker(b)))
        .then(same_harness(a).cmp(&same_harness(b)))
        .then(text(a, "worker_id").cmp(text(b, "worker_id")))
        .then(harness_text(a).cmp(harness_text(b)))
}

fn text<'v>(c: &'v Value, key: &str) -> &'v str {
    c.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `item.get("harness") or ""`.
pub(crate) fn harness_text(c: &Value) -> &str {
    c.get("harness").and_then(Value::as_str).unwrap_or_default()
}

/// v1 `_candidates(run, job, candidates, policy, stage)`: eligible, healthy candidates of the step's project that
/// serve `stage`, within the policy's harnesses (none for a test), the step's worker pin, machines and capabilities,
/// in v1's preference order.
pub fn filter(job: &Value, candidates: &[Value], policy: &RecoveryPolicy, stage: &str) -> Result<Vec<Value>, PyError> {
    let empty = Value::Object(Map::new());
    let requirements = job.get("requirements").unwrap_or(&empty);
    let Some(req) = requirements.as_object() else {
        return Err(PyError::attribute("'requirements' object has no attribute 'get'"));
    };
    let stage_value = Value::String(stage.to_string());
    let mut eligible = Vec::new();
    for candidate in candidates {
        let Some(c) = candidate.as_object() else {
            continue;
        };
        if c.get("eligible") != Some(&Value::Bool(true))
            || c.get("healthy") != Some(&Value::Bool(true))
            || !eq_opt(c.get("project"), job.get("project"))
        {
            continue;
        }
        let stages = c.get("stages").cloned().unwrap_or(json!([]));
        if !contains(&stages, &stage_value)? || !identity(c.get("worker_id")) {
            continue;
        }
        let harness = c.get("harness").cloned().unwrap_or(Value::Null);
        if stage != "test" {
            let allowed = policy.allowed_harnesses.iter().any(|h| eq(&harness, &json!(h)));
            if !allowed
                || !harness
                    .as_str()
                    .is_some_and(|h| crate::worker_reg::HARNESSES.contains(&h))
            {
                continue;
            }
        }
        if stage == "test" && !harness.is_null() {
            continue;
        }
        if truthy(req.get("worker_id")) && !eq_opt(c.get("worker_id"), req.get("worker_id")) {
            continue;
        }
        if truthy(req.get("machines")) {
            let machine = c.get("machine").cloned().unwrap_or(Value::Null);
            if !contains(&req["machines"], &machine)? {
                continue;
            }
        }
        let needed = req.get("capabilities").cloned().unwrap_or(json!([]));
        let offered = c.get("capabilities").cloned().unwrap_or(json!([]));
        if !subset(&needed, &offered)? {
            continue;
        }
        eligible.push(candidate.clone());
    }
    eligible.sort_by(|a, b| key_cmp(a, b, job));
    Ok(eligible)
}

/// One candidate fact as the controller attests it (`controller.py:1666-1668`).
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub worker_id: String,
    pub machine: Value,
    pub project: String,
    pub harness: Option<String>,
    pub busy: bool,
    pub stage: String,
    pub capabilities: Value,
}

impl Candidate {
    /// The v1 dict.
    pub fn to_v1(&self) -> Value {
        json!({"worker_id": self.worker_id, "machine": self.machine, "project": self.project,
            "harness": self.harness, "eligible": true, "healthy": true, "busy": self.busy,
            "stages": [self.stage], "capabilities": self.capabilities})
    }
}

/// What `_recovery_candidates` needs to know about the fleet: the workers eligible for the probe step, ignoring
/// capacity (v1 passes no jobs), in the fleet's order.
pub struct Fleet<'a> {
    pub eligible: &'a dyn Fn(&Value) -> Vec<Value>,
}

/// v1 `_recovery_candidates(run, job, classification, jobs)`: one candidate per eligible worker and harness for the
/// stage recovery would run (`implement` or `plan` for code, else the failed stage), marked busy when the worker is
/// at capacity or the run at its parallel cap. A lane card's assignment pins the worker (except for review) and,
/// when explicit, the harness. A code repair prefers the project's repair harness. `card` is the lane run's card;
/// `all_jobs` is every step of every run; `project` is the effective project policy. `Err` is v1's `ValueError`.
pub fn recovery_candidates(
    run: &Value,
    job: &Value,
    classification: &Classified,
    all_jobs: &[Value],
    card: Option<&Value>,
    project: &Value,
    fleet: &Fleet<'_>,
) -> Result<Vec<Candidate>, String> {
    let job_stage = job.get("stage").and_then(Value::as_str).unwrap_or_default();
    let code = classification.category == "code" && job_stage != "answer";
    let stage = if code {
        if job_stage == "plan" { "plan" } else { "implement" }
    } else {
        job_stage
    };
    let mut probe = job.as_object().cloned().unwrap_or_default();
    probe.insert("stage".to_string(), json!(stage));
    probe.insert("harness".to_string(), Value::Null);
    probe.insert("failed_workers".to_string(), json!([]));
    probe.remove("recovery_target");
    let lane = run.get("execution_mode").and_then(Value::as_str) == Some("lane");
    let card = if lane {
        let card = card.cloned().unwrap_or(Value::Null);
        if truthy(card.get("managed_externally")) || !eq_opt(card.get("run_id"), run.get("id")) {
            return Err("Card workflow authority differs".to_string());
        }
        let pinned = card.get("assignee").and_then(|a| a.get("worker_id")).cloned();
        if stage != "review" && truthy(pinned.as_ref()) {
            let mut requirements = probe
                .get("requirements")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            requirements.insert("worker_id".to_string(), pinned.unwrap_or(Value::Null));
            probe.insert("requirements".to_string(), Value::Object(requirements));
        }
        Some(card)
    } else {
        None
    };
    let explicit = card.as_ref().is_some_and(|c| truthy(c.get("assignment_explicit")));
    let max_parallel = project
        .get("max_parallel")
        .map_or(Some(2), |v| v.as_i64().or_else(|| v.as_f64().map(|f| f.trunc() as i64)));
    let Some(max_parallel) = max_parallel else {
        return Err("Invalid max_parallel".to_string());
    };
    let cap = max_parallel.clamp(1, 8);
    let running = |item: &&Value| item.get("status").and_then(Value::as_str) == Some("running");
    let run_running = all_jobs
        .iter()
        .filter(running)
        .filter(|item| eq_opt(item.get("run_id"), run.get("id")))
        .count() as i64;
    let mut result = Vec::new();
    for worker in (fleet.eligible)(&Value::Object(probe.clone())) {
        let harnesses_key = if truthy(job.get("evidence_only")) {
            "evidence_harnesses"
        } else {
            "harnesses"
        };
        let harnesses: Vec<Value> = worker
            .get(harnesses_key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let capacity = worker.get("capacity").and_then(Value::as_i64).unwrap_or(0);
        let worker_running = all_jobs
            .iter()
            .filter(running)
            .filter(|item| eq_opt(item.get("worker_id"), worker.get("id")))
            .count() as i64;
        let busy = worker_running >= capacity || run_running >= cap;
        let options: Vec<Option<String>> = if stage == "test" {
            vec![None]
        } else {
            harnesses.iter().map(|h| h.as_str().map(str::to_string)).collect()
        };
        for harness in options {
            // DESKTOP-AGENTS-01: a step that needs computer use is taken over only by an agent that has it there.
            if let Some(name) = &harness
                && stage == job_stage
                && !crate::sched::fallback::drives_desktop_on(job, name, &worker)
            {
                continue;
            }
            if let Some(card) = &card
                && explicit
                && !["review", "answer", "test"].contains(&stage)
            {
                let assigned = card.get("assignee").and_then(|a| a.get("harness"));
                if !eq_opt(harness.as_ref().map(|h| json!(h)).as_ref(), assigned) {
                    continue;
                }
            }
            result.push(Candidate {
                worker_id: worker.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                machine: worker.get("machine").cloned().unwrap_or(Value::Null),
                project: run
                    .get("project")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                harness,
                busy,
                stage: stage.to_string(),
                capabilities: worker.get("capabilities").cloned().unwrap_or(json!([])),
            });
        }
    }
    if code && !explicit {
        let desired = project
            .get("repair_harness")
            .or_else(|| run.get("brain_harness"))
            .or_else(|| project.get("planner_harness"))
            .cloned()
            .unwrap_or(json!("codex"));
        let preferred: Vec<Candidate> = result
            .iter()
            .filter(|c| eq(&json!(c.harness), &desired))
            .cloned()
            .collect();
        if !preferred.is_empty() {
            result = preferred;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(worker: &str, harness: &str, changes: Value) -> Value {
        let mut c = json!({"worker_id": worker, "machine": worker, "harness": harness, "eligible": true,
            "healthy": true, "project": "demo", "stages": ["plan", "implement", "review", "answer"],
            "capabilities": []});
        for (k, v) in changes.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    }

    #[test]
    fn pins_capabilities_and_harness_policy_do_not_expand_scope() {
        let policy = RecoveryPolicy::default();
        let job = json!({"project": "demo", "worker_id": "worker-a", "harness": "claude",
            "requirements": {"worker_id": "worker-c", "machines": ["mac"], "capabilities": ["gui"]}});
        for c in [
            candidate("worker-b", "codex", json!({"machine": "mac", "capabilities": ["gui"]})),
            candidate("worker-c", "codex", json!({"machine": "win", "capabilities": ["gui"]})),
            candidate("worker-c", "codex", json!({"machine": "mac"})),
            candidate(
                "worker-c",
                "codex",
                json!({"machine": "mac", "capabilities": ["gui"], "eligible": false}),
            ),
            candidate("worker-c", "gpt", json!({"machine": "mac", "capabilities": ["gui"]})),
        ] {
            assert!(filter(&job, &[c], &policy, "review").unwrap().is_empty());
        }
        let ok = candidate(
            "worker-c",
            "codex",
            json!({"machine": "mac", "capabilities": ["gui", "x"]}),
        );
        assert_eq!(filter(&job, &[ok], &policy, "review").unwrap().len(), 1);
    }

    #[test]
    fn tests_take_only_trusted_command_candidates_and_order_prefers_other_free_workers() {
        let policy = RecoveryPolicy::default();
        let job = json!({"project": "demo", "worker_id": "worker-a", "harness": "claude", "requirements": {}});
        let test = candidate("worker-b", "codex", json!({"stages": ["test"]}));
        assert!(filter(&job, &[test], &policy, "test").unwrap().is_empty());
        let mut none = candidate("worker-b", "codex", json!({"stages": ["test"]}));
        none["harness"] = Value::Null;
        assert_eq!(filter(&job, &[none], &policy, "test").unwrap().len(), 1);
        let pool = vec![
            candidate("worker-a", "claude", json!({})),
            candidate("worker-z", "codex", json!({"busy": true})),
            candidate("worker-b", "claude", json!({})),
            candidate("worker-b", "codex", json!({})),
        ];
        let order: Vec<(String, String)> = filter(&job, &pool, &policy, "review")
            .unwrap()
            .iter()
            .map(|c| (text(c, "worker_id").into(), harness_text(c).into()))
            .collect();
        assert_eq!(
            order,
            [
                ("worker-b".into(), "codex".into()),
                ("worker-b".into(), "claude".into()),
                ("worker-a".into(), "claude".into()),
                ("worker-z".into(), "codex".into())
            ]
        );
        // `in` on a string stage list is a substring test, as in Python.
        let odd = candidate("worker-b", "codex", json!({"stages": "reviewing"}));
        assert_eq!(filter(&job, &[odd], &policy, "review").unwrap().len(), 1);
        let bad = candidate("worker-b", "codex", json!({"stages": 3}));
        assert!(filter(&job, &[bad], &policy, "review").is_err());
    }

    #[test]
    fn candidates_cover_each_eligible_worker_and_harness_and_prefer_the_repair_harness() {
        let workers = vec![
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "capacity": 1}),
            json!({"id": "worker-2", "machine": "host-b", "harnesses": ["claude"], "capacity": 2}),
        ];
        let eligible = |_: &Value| workers.clone();
        let fleet = Fleet { eligible: &eligible };
        let run = json!({"id": "run-1", "project": "demo"});
        let job = json!({"id": "job-1", "run_id": "run-1", "stage": "review", "harness": "claude"});
        let jobs = vec![json!({"id": "job-0", "run_id": "run-2", "worker_id": "worker-1", "status": "running"})];
        let infra = Classified {
            category: "infrastructure".into(),
            reason: "network".into(),
            stage: json!("review"),
            failure_kind: "network".into(),
            provider_code: "unknown".into(),
            exit_codes: vec![],
            fingerprint: String::new(),
        };
        let all = recovery_candidates(&run, &job, &infra, &jobs, None, &json!({}), &fleet).unwrap();
        assert_eq!(all.len(), 3);
        assert!(all[0].busy && all[1].busy && !all[2].busy);
        assert_eq!(all[0].to_v1()["stages"], json!(["review"]));
        // DESKTOP-AGENTS-01: only an agent with computer use on that machine takes the step over, else nobody does and
        // the run waits or asks, instead of queueing a step no worker may claim.
        let desktop = json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "harness": "codex",
            "desktop_agents": {"host-a": ["codex"]}});
        let some = recovery_candidates(&run, &desktop, &infra, &jobs, None, &json!({}), &fleet).unwrap();
        assert_eq!(some.len(), 1);
        assert_eq!(
            (some[0].worker_id.as_str(), some[0].harness.as_deref()),
            ("worker-1", Some("codex"))
        );
        let code = Classified {
            category: "code".into(),
            ..infra.clone()
        };
        let repair = recovery_candidates(
            &run,
            &job,
            &code,
            &jobs,
            None,
            &json!({"repair_harness": "claude"}),
            &fleet,
        )
        .unwrap();
        assert!(
            repair
                .iter()
                .all(|c| c.harness.as_deref() == Some("claude") && c.stage == "implement")
        );
        // A lane run whose card belongs to another run has no authority.
        let lane = json!({"id": "run-1", "project": "demo", "execution_mode": "lane"});
        let card = json!({"run_id": "run-9"});
        assert!(recovery_candidates(&lane, &job, &infra, &jobs, Some(&card), &json!({}), &fleet).is_err());
        let card = json!({"run_id": "run-1", "assignment_explicit": true,
            "assignee": {"worker_id": "worker-1", "harness": "codex"}});
        let pinned = recovery_candidates(&lane, &job, &code, &jobs, Some(&card), &json!({}), &fleet).unwrap();
        assert!(pinned.iter().all(|c| c.harness.as_deref() == Some("codex")));
    }
}
