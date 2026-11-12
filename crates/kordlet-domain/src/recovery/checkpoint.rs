//! Verified source checkpoints: v1's `_checkpoint` (`swarmhub/recovery.py:176-203`), which picks the one exact
//! checkpoint a code repair may start from, and the controller's `_recovery_points` and `_recovery_verify_bundle`
//! (`controller.py:1598-1641`), which build those checkpoints from step receipts and artifact metadata.

use serde_json::{Map, Value, json};

use super::classify::py::{PyError, digest, eq, eq_opt, head, identity, is_hex};

/// v1 `MAX_ARTIFACT` (`controller.py:27`): 20 MiB.
pub const MAX_ARTIFACT: i64 = 20 * 1024 * 1024;

/// The artifact kind whose documents hold v1's artifact metadata (`artifacts/<id>.json`).
pub const ARTIFACT_KIND: kordlet_types::EntityKind = kordlet_types::EntityKind::new("artifact");

fn s<'v>(v: &'v Value, key: &str) -> Option<&'v Value> {
    v.get(key)
}

/// v1 `_checkpoint(run, job, checkpoints, source_head)`: the single verified checkpoint bound to this run, project,
/// cycle, base and exact source head that the failed stage may repair from, with only its safe fields. More than one
/// distinct match, or none, is `None`: several candidates require reconciliation, never a silent choice.
pub fn select(run: &Value, job: &Value, checkpoints: &[Value], source_head: Option<&str>) -> Option<Value> {
    let base = head(s(run, "base_commit"));
    let source = source_head.map(|h| Value::String(h.to_string()));
    let base_value = base.clone().map(Value::String);
    let stage = s(job, "stage").and_then(Value::as_str).unwrap_or_default();
    let job_cycle = s(job, "cycle").cloned().unwrap_or(Value::from(0));
    let mut matches: Vec<Value> = Vec::new();
    for point in checkpoints {
        let Some(map) = point.as_object() else {
            continue;
        };
        if map.get("verified") != Some(&Value::Bool(true))
            || !eq_opt(map.get("run_id"), s(run, "id"))
            || !eq_opt(map.get("project"), s(job, "project"))
            || !eq(map.get("cycle").unwrap_or(&Value::Null), &job_cycle)
            || !eq_opt(map.get("base_commit"), base_value.as_ref())
            || !eq_opt(map.get("head"), source.as_ref())
            || !identity(map.get("job_id"))
            || base.is_none()
            || source.is_none()
        {
            continue;
        }
        let point_stage = map.get("stage").and_then(Value::as_str);
        if stage == "review" && (point_stage != Some("test") || map.get("succeeded") != Some(&Value::Bool(true))) {
            continue;
        }
        if stage == "test" && (point_stage != Some("test") || !eq_opt(map.get("job_id"), s(job, "id"))) {
            continue;
        }
        if stage == "implement" && point_stage != Some("implement") {
            continue;
        }
        let changed = source != base_value;
        let bundle = map.get("bundle");
        if changed {
            let ok = bundle.and_then(Value::as_object).is_some_and(|b| {
                identity(b.get("id"))
                    && b.get("sha256").and_then(Value::as_str).is_some_and(|h| is_hex(h, 64))
                    && eq_opt(b.get("base_commit"), base_value.as_ref())
                    && eq_opt(b.get("head"), source.as_ref())
            });
            if !ok {
                continue;
            }
        }
        let mut safe = Map::new();
        for key in ["job_id", "stage", "cycle", "base_commit", "head"] {
            if let Some(value) = map.get(key) {
                safe.insert(key.to_string(), value.clone());
            }
        }
        if changed && let Some(Value::Object(b)) = bundle {
            let mut kept = Map::new();
            for key in ["id", "sha256", "base_commit", "head"] {
                kept.insert(key.to_string(), b.get(key).cloned().unwrap_or(Value::Null));
            }
            safe.insert("bundle".to_string(), Value::Object(kept));
        }
        matches.push(Value::Object(safe));
    }
    // Multiple different checkpoints for one source receipt require reconciliation.
    let mut unique: Vec<(String, Value)> = Vec::new();
    for point in matches {
        let key = digest(&point);
        match unique.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = point,
            None => unique.push((key, point)),
        }
    }
    if unique.len() == 1 {
        unique.pop().map(|(_, p)| p)
    } else {
        None
    }
}

/// v1 `_recovery_verify_bundle(run, owner, bundle)`: the artifact metadata matches the bundle, the run, the project
/// and the step that produced it, is a git bundle of an accepted size, and carries the bundle's hash. `artifact` is
/// the metadata document by id (`None` when unknown). The stored bytes are content addressed: the shell re-verifies
/// their hash when it serves them, so the domain checks the recorded metadata only.
pub fn verify_bundle(
    run: &Value,
    owner: &Value,
    bundle: &Value,
    artifact: &dyn Fn(&str) -> Option<Value>,
) -> Result<(), PyError> {
    let Some(b) = bundle.as_object() else {
        return Err(PyError::value("Source checkpoint is missing"));
    };
    let id = b.get("id").cloned().unwrap_or(Value::String(String::new()));
    if !identity(Some(&id)) {
        return Err(PyError::value("Invalid artifact id"));
    }
    let id = id.as_str().unwrap_or_default();
    let metadata = artifact(id).ok_or_else(|| PyError::key("Unknown artifact"))?;
    let size = metadata.get("size").and_then(Value::as_i64);
    let differs = !eq_opt(metadata.get("id"), b.get("id"))
        || !eq_opt(metadata.get("run_id"), s(run, "id"))
        || !eq_opt(metadata.get("project"), s(run, "project"))
        || !eq_opt(metadata.get("job_id"), s(owner, "id"))
        || metadata.get("kind").and_then(Value::as_str) != Some("git_bundle")
        || metadata.get("suffix").and_then(Value::as_str) != Some(".bundle")
        || !eq_opt(metadata.get("sha256"), b.get("sha256"))
        || !metadata
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(|h| is_hex(h, 64))
        || !size.is_some_and(|n| (1..=MAX_ARTIFACT).contains(&n));
    if differs {
        return Err(PyError::value("Source checkpoint integrity differs"));
    }
    Ok(())
}

fn git_of(step: &Value) -> Option<&Map<String, Value>> {
    step.get("result")?.get("data")?.get("git")?.as_object()
}

fn status_is(step: &Value, status: &str) -> bool {
    step.get("status").and_then(Value::as_str) == Some(status)
}

/// v1 `_recovery_points(run, job, jobs)`: the checkpoint the failed step's source receipt offers (for a review, the
/// one succeeded test of its cycle), verified against the artifact metadata. `Ok(vec![])` when there is none; `Err`
/// is v1's `ValueError` when a receipt contradicts the run.
pub fn recovery_points(
    run: &Value,
    job: &Value,
    jobs: &[Value],
    artifact: &dyn Fn(&str) -> Option<Value>,
) -> Result<Vec<Value>, PyError> {
    let by_id = |id: &Value| jobs.iter().find(|item| eq_opt(item.get("id"), Some(id)));
    let mut source = job;
    let stage = |v: &Value| v.get("stage").and_then(Value::as_str).map(str::to_string);
    if stage(job).as_deref() == Some("review") {
        let deps = job
            .get("depends_on")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tests: Vec<&Value> = deps
            .iter()
            .filter_map(by_id)
            .filter(|dep| {
                stage(dep).as_deref() == Some("test")
                    && status_is(dep, "succeeded")
                    && eq_opt(dep.get("cycle"), job.get("cycle"))
            })
            .collect();
        if tests.len() != 1 {
            return Ok(Vec::new());
        }
        source = tests[0];
    }
    let Some(git) = git_of(source).filter(|g| !g.is_empty()) else {
        return Ok(Vec::new());
    };
    if !eq_opt(git.get("base_commit"), run.get("base_commit")) || head(git.get("head")).is_none() {
        return Err(PyError::value("Source checkpoint identity differs"));
    }
    if stage(source).as_deref() == Some("test") {
        let deps = source
            .get("depends_on")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let bad = deps.is_empty()
            || deps.iter().any(|dep| {
                by_id(dep).is_none_or(|d| {
                    stage(d).as_deref() != Some("implement")
                        || !status_is(d, "succeeded")
                        || !eq_opt(d.get("cycle"), job.get("cycle"))
                })
            });
        if bad {
            return Err(PyError::value("Test checkpoint prerequisites differ"));
        }
    }
    let bundle = git.get("bundle").cloned().unwrap_or(Value::Null);
    if crate::entities::run::truthy(&bundle) {
        if !eq_opt(bundle.get("base_commit"), git.get("base_commit")) || !eq_opt(bundle.get("head"), git.get("head")) {
            return Err(PyError::value("Source bundle revision differs"));
        }
        verify_bundle(run, source, &bundle, artifact)?;
    } else if !eq_opt(git.get("head"), git.get("base_commit")) {
        if std::ptr::eq(source, job) && !status_is(job, "succeeded") {
            // A failed step uploads no bundle; its last head is not a resumable checkpoint.
            return Ok(Vec::new());
        }
        return Err(PyError::value("Changed source checkpoint is missing"));
    }
    Ok(vec![
        json!({"verified": true, "run_id": run.get("id"), "project": run.get("project"),
        "job_id": source.get("id"), "cycle": source.get("cycle"), "stage": source.get("stage"),
        "succeeded": status_is(source, "succeeded"), "base_commit": git.get("base_commit"),
        "head": git.get("head"), "bundle": git.get("bundle")}),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Value, Value, Value) {
        let run = json!({"id": "run-fixture", "project": "demo", "base_commit": "a".repeat(40), "cycle": 0});
        let job = json!({"id": "job-review", "run_id": "run-fixture", "project": "demo", "stage": "review",
            "cycle": 0});
        let point = json!({"verified": true, "job_id": "job-test", "run_id": "run-fixture", "project": "demo",
            "stage": "test", "cycle": 0, "succeeded": true, "base_commit": "a".repeat(40), "head": "b".repeat(40),
            "bundle": {"id": "artifact-source", "sha256": "c".repeat(64), "base_commit": "a".repeat(40),
                "head": "b".repeat(40)}, "path": "/private/secret-file"});
        (run, job, point)
    }

    #[test]
    fn bad_cross_run_cycle_head_missing_or_unverified_checkpoints_are_refused() {
        // tests/test_recovery.py: test_bad_cross_run_cycle_head_missing_or_unverified_checkpoints_stop_repair
        let (run, job, point) = fixture();
        let head = "b".repeat(40);
        let chosen = select(&run, &job, std::slice::from_ref(&point), Some(&head)).unwrap();
        assert_eq!(chosen["job_id"], json!("job-test"));
        assert_eq!(chosen["bundle"], point["bundle"]);
        assert!(!chosen.to_string().contains("secret-file"));
        for change in [
            json!({"run_id": "another"}),
            json!({"project": "other"}),
            json!({"cycle": 1}),
            json!({"head": "d".repeat(40)}),
            json!({"base_commit": "d".repeat(40)}),
            json!({"verified": false}),
            json!({"succeeded": false}),
            json!({"bundle": null}),
        ] {
            let mut bad = point.clone();
            for (k, v) in change.as_object().unwrap() {
                bad[k] = v.clone();
            }
            assert_eq!(select(&run, &job, &[bad], Some(&head)), None, "{change}");
        }
        assert_eq!(select(&run, &job, &[], Some(&head)), None);
        let mut other = point.clone();
        other["job_id"] = json!("another-test");
        assert_eq!(select(&run, &job, &[point.clone(), other], Some(&head)), None);
        // The same checkpoint twice is still one.
        assert!(select(&run, &job, &[point.clone(), point], Some(&head)).is_some());
    }

    #[test]
    fn an_unchanged_pinned_base_needs_no_bundle() {
        let (run, job, mut point) = fixture();
        point["head"] = json!("a".repeat(40));
        point["bundle"] = Value::Null;
        let chosen = select(&run, &job, &[point], Some(&"a".repeat(40))).unwrap();
        assert!(chosen.get("bundle").is_none());
    }

    fn artifact(id: &str) -> Option<Value> {
        (id == "artifact-source").then(|| {
            json!({"id": "artifact-source", "run_id": "run-fixture", "project": "demo", "job_id": "job-test",
                "kind": "git_bundle", "suffix": ".bundle", "sha256": "c".repeat(64), "size": 10})
        })
    }

    #[test]
    fn points_come_from_the_one_succeeded_test_of_the_cycle_and_verify_the_bundle() {
        let (run, mut job, _) = fixture();
        job["depends_on"] = json!(["job-test"]);
        let bundle = json!({"id": "artifact-source", "sha256": "c".repeat(64), "base_commit": "a".repeat(40),
            "head": "b".repeat(40)});
        let test = json!({"id": "job-test", "stage": "test", "status": "succeeded", "cycle": 0,
            "depends_on": ["job-impl"], "result": {"data": {"git": {"base_commit": "a".repeat(40),
                "head": "b".repeat(40), "bundle": bundle}}}});
        let implement = json!({"id": "job-impl", "stage": "implement", "status": "succeeded", "cycle": 0});
        let jobs = vec![implement.clone(), test.clone(), job.clone()];
        let points = recovery_points(&run, &job, &jobs, &artifact).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["job_id"], json!("job-test"));
        assert_eq!(points[0]["succeeded"], json!(true));
        let head = "b".repeat(40);
        assert!(select(&run, &job, &points, Some(&head)).is_some());
        // A bundle whose metadata names another step is refused.
        let wrong = |id: &str| {
            artifact(id).map(|mut m| {
                m["job_id"] = json!("job-other");
                m
            })
        };
        assert_eq!(
            recovery_points(&run, &job, &jobs, &wrong),
            Err(PyError::value("Source checkpoint integrity differs"))
        );
        assert_eq!(
            recovery_points(&run, &job, &jobs, &|_| None),
            Err(PyError::key("Unknown artifact"))
        );
        // An implementation prerequisite that did not succeed is a contradiction.
        let mut failed = implement;
        failed["status"] = json!("failed");
        assert_eq!(
            recovery_points(&run, &job, &[failed, test, job.clone()], &artifact),
            Err(PyError::value("Test checkpoint prerequisites differ"))
        );
        // No single test: no checkpoint.
        assert_eq!(recovery_points(&run, &job, &[job.clone()], &artifact), Ok(vec![]));
    }

    #[test]
    fn a_failed_changed_step_without_a_bundle_offers_no_checkpoint() {
        let (run, _, _) = fixture();
        let job = json!({"id": "job-impl", "stage": "implement", "status": "failed", "cycle": 0,
            "result": {"data": {"git": {"base_commit": "a".repeat(40), "head": "b".repeat(40)}}}});
        assert_eq!(
            recovery_points(&run, &job, std::slice::from_ref(&job), &artifact),
            Ok(vec![])
        );
        let mut done = job.clone();
        done["status"] = json!("succeeded");
        assert_eq!(
            recovery_points(&run, &done, std::slice::from_ref(&done), &artifact),
            Err(PyError::value("Changed source checkpoint is missing"))
        );
        let mut moved = job;
        moved["result"]["data"]["git"]["base_commit"] = json!("d".repeat(40));
        assert_eq!(
            recovery_points(&run, &moved, std::slice::from_ref(&moved), &artifact),
            Err(PyError::value("Source checkpoint identity differs"))
        );
    }
}
