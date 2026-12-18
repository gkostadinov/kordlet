//! Step completion and artifact metadata (`controller.py:1305-1475, 2926-2984`).
//!
//! A completion is idempotent on (step, worker, token, result hash): the same body under the same lease answers
//! `{"ok": true, "idempotent": true}` and changes nothing, a different body under that lease finds the step no
//! longer running and is refused. The result hash is v1's: the SHA-256 of `json.dumps(redact(result),
//! sort_keys=True)`, so it equals the hash v1 wrote into imported rows.
//!
//! Artifact bytes go to the content store before the decision, after the facade checked the lease; the decision gets
//! their facts through [`artifact_body`] and validates them in v1's order, after the lease check. The metadata v1 kept in
//! `<id>.json` is an `artifact` document here.

use kordlet_types::hash::sha256_hex;
use kordlet_types::{EntityKind, NewEvent};
use serde_json::{Map, Value, json};

use crate::claim::after_completion;
use crate::engine::{Ctx, Decision, Outbound, Rejection};
use crate::entities::run::{Run, truthy};
use crate::entities::step::Step;
use crate::lease::{
    BrainstormInvalid, Invalid, Seams, TRANSCRIPT_SERVICE, Wired, Work, adapters_redact, check_body, clip, dict,
    identifier, is_set, obj, object, py_dumps, py_dumps_len_unicode, py_str, redact_v1, settle_steering, status_of,
    text, token_matches, v1_now,
};
use crate::reply::Reply;
use crate::view::fields_set;

/// The kind of an artifact's metadata document (v1's `artifacts/<id>.json`).
pub const ARTIFACT_KIND: EntityKind = EntityKind::new("artifact");
/// v1's limit on the JSON text of a result (`controller.py:1309`).
pub const MAX_RESULT_CHARS: usize = 100_000;
/// v1 `MAX_ARTIFACT` (`controller.py:27`).
pub const MAX_ARTIFACT: u64 = 20 * 1024 * 1024;
/// v1's limit on a text artifact (`controller.py:2961`).
pub const MAX_TEXT_ARTIFACT: u64 = 256 * 1024;
/// The prefix of v1's completion receipts (`controller.py:1318-1321`).
pub const COMPLETION_PREFIX: &str = "publication-completion:";

fn ok_reply(extra: &[(&str, Value)]) -> Reply {
    let mut body = obj([("ok", Value::Bool(true))]);
    for (k, v) in extra {
        body.insert((*k).to_string(), v.clone());
    }
    Reply::V1(Value::Object(body))
}

/// v1 `complete` (`controller.py:1305-1475`): then `pipeline::advance` or `failure_routing::on_failure`.
pub fn complete(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    complete_with(ctx, worker_id, body, &Wired)
}

/// The result hash v1 stores: the SHA-256 of the redacted result as `json.dumps(..., sort_keys=True)`.
pub fn result_hash(redacted: &Value) -> String {
    sha256_hex(py_dumps(redacted).as_bytes())
}

/// v1's completion receipt key for (step, worker, token, result hash).
pub fn completion_key(job_id: &str, worker_id: &str, token: &str, result_hash: &str) -> String {
    let parts = Value::Array(vec![
        Value::from(job_id),
        Value::from(worker_id),
        Value::from(sha256_hex(token.as_bytes())),
        Value::from(result_hash),
    ]);
    format!("{COMPLETION_PREFIX}{}", sha256_hex(py_dumps(&parts).as_bytes()))
}

/// What the validation chain leaves (`controller.py:1339-1418`).
struct Chain {
    result: Map<String, Value>,
    publication_pending: bool,
    ci_failed: bool,
    destination_moved: bool,
    format_validated: bool,
}

fn data_of(result: &Map<String, Value>) -> Map<String, Value> {
    object(result, "data")
}

fn is_sha1(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() == 40 && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)))
}

/// The metadata of a stored artifact, as v1's `_artifact_meta` (`controller.py:2926-2931`).
pub fn artifact_meta(view: &dyn crate::view::View, id: &Value) -> Result<Map<String, Value>, Invalid> {
    let id = identifier(Some(id), "artifact id").map_err(|_| Invalid::Evidence("Invalid artifact id".into()))?;
    view.entity(ARTIFACT_KIND, id)
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| Invalid::Evidence("'Unknown artifact'".into()))
}

/// v1 `review_evidence.MAX_CONTEXT`.
pub const MAX_CONTEXT_CHARS: usize = 24_000;
/// COMPUTER-USE-EVIDENCE-01: bounded allowance for intact session receipts, outside the ordinary text budget.
const SESSION_CONTEXT_CHARS: usize = 96_000;

/// Session images remain advisory. Only intact receipts bound to this step's own reported head can annotate
/// review inputs; a later checkpoint cannot silently reuse them as current evidence.
fn session_receipts(step: &Step, result: &Map<String, Value>) -> Vec<kordlet_types::receipt::EvidenceReceipt> {
    let data = data_of(result);
    let job = dict(step);
    let requested = job
        .get("computer_use_request")
        .and_then(|r| r.get("level"))
        .and_then(Value::as_str)
        .or_else(|| (job.get("computer_use") == Some(&Value::Bool(true))).then_some("desktop"));
    let head = data.get("git").and_then(|g| g.get("head")).and_then(Value::as_str);
    if !is_sha1(data.get("git").and_then(|g| g.get("head"))) {
        return Vec::new();
    }
    let mut receipts: Vec<_> = data
        .get("session_screenshots")
        .and_then(|s| s.get("receipts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(24)
        .filter_map(|raw| serde_json::from_value::<kordlet_types::receipt::EvidenceReceipt>(raw.clone()).ok())
        .filter(|r| {
            r.kind == "screenshot"
                && r.status == "captured"
                && r.subject == step.id()
                && r.id == r.content_id()
                && head.is_some()
                && r.scope.get("commit").and_then(Value::as_str) == head
                && r.scope.get("attempt").and_then(Value::as_i64) == Some(step.attempt())
                && requested
                    .is_none_or(|level| r.observed.get("requested_level").and_then(Value::as_str) == Some(level))
                && r.observed.get("label").and_then(Value::as_str) == Some("live_capture")
                && r.observed.get("source").and_then(Value::as_str) == Some("agent_session")
                && r.artifacts.len() == 1
        })
        .collect();
    receipts.sort_by_key(|r| r.at_us);
    receipts
}

/// The items of a list (Python's `value[:n]` of a list or, for a string, of its characters); anything else, which
/// v1 would fail on, is empty.
fn first_items(value: Option<&Value>, n: usize) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.iter().take(n).cloned().collect(),
        Some(Value::String(text)) => text.chars().take(n).map(|c| Value::from(c.to_string())).collect(),
        _ => Vec::new(),
    }
}

/// v1 `review_evidence.recorded_context(jobs, self._artifact_meta)` (`swarmhub/review_evidence.py:42-87`): the
/// recorded outcomes of the run's steps (`steps` oldest first), newest kept first within 24,000 characters and 24
/// items, returned oldest first. Summaries and argv pass [`adapters_redact`]; artifacts are listed only when their
/// metadata names this step, the same sha256 and a `.png` or `.json` suffix. A malformed artifact reference, which
/// v1 would fail on, is skipped.
pub fn recorded_context(view: &dyn crate::view::View, steps: &[Step]) -> Value {
    let mut selected: Vec<Value> = Vec::new();
    let mut attempts = Vec::new();
    for step in steps {
        let job = dict(step);
        for prior in job
            .get("attempt_history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .take(24)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if prior.pointer("/result/data/session_screenshots").is_none() {
                continue;
            }
            let mut historical = job.clone();
            historical.remove("attempt_history");
            historical.insert("result".into(), prior["result"].clone());
            historical.insert("status".into(), json!("cancelled"));
            historical.insert("attempt".into(), prior["attempt"].clone());
            if let Ok(step) = Step::from_v1(&Value::Object(historical)) {
                attempts.push(step);
            }
        }
        // A screen stop copies its result to history while leaving the same result on the queued step. Keep the
        // historical attempt once, even when a new claim has already incremented the current attempt number.
        let historical_result = job.get("result").is_some_and(|result| {
            result.pointer("/data/session_screenshots").is_some()
                && job
                    .get("attempt_history")
                    .and_then(Value::as_array)
                    .is_some_and(|history| history.iter().any(|prior| prior.get("result") == Some(result)))
        });
        if !historical_result {
            attempts.push(step.clone());
        }
    }
    for step in attempts.iter().rev() {
        let job = dict(step);
        let Some(result) = job.get("result").and_then(Value::as_object).filter(|r| !r.is_empty()) else {
            continue;
        };
        let data = data_of(result);
        let mut item: Map<String, Value> = ["id", "stage", "status", "cycle"]
            .iter()
            .map(|k| ((*k).to_string(), job.get(*k).cloned().unwrap_or(Value::Null)))
            .collect();
        let title = job.get("title").map_or(String::new(), py_str);
        item.insert("title".into(), Value::from(clip(&title, 240)));
        let summary = result.get("summary").map_or(String::new(), py_str);
        item.insert("summary".into(), Value::from(clip(&adapters_redact(&summary), 1500)));
        match data.get("git") {
            None => {
                item.insert("git".into(), Value::Object(Map::new()));
            }
            Some(Value::Object(git)) => {
                let picked: Map<String, Value> = ["base_commit", "head"]
                    .iter()
                    .filter(|k| git.get(**k).is_some_and(Value::is_string))
                    .map(|k| ((*k).to_string(), git[*k].clone()))
                    .collect();
                item.insert("git".into(), Value::Object(picked));
            }
            Some(_) => {}
        }
        for key in ["commands", "evidence_commands"] {
            let Some(records) = data.get(key).and_then(Value::as_array) else {
                continue;
            };
            let mut kept = Vec::new();
            for record in records.iter().take(30).filter_map(Value::as_object) {
                let mut safe: Map<String, Value> = ["returncode", "duration_s", "error"]
                    .iter()
                    .filter_map(|k| record.get(*k).map(|v| ((*k).to_string(), v.clone())))
                    .collect();
                let argv: Vec<Value> = first_items(record.get("argv"), 30)
                    .iter()
                    .map(|arg| Value::from(clip(&adapters_redact(&py_str(arg)), 512)))
                    .collect();
                safe.insert("argv".into(), Value::Array(argv));
                kept.push(Value::Object(safe));
            }
            item.insert(key.into(), Value::Array(kept));
        }
        let receipts = session_receipts(step, result);
        let mut artifacts = Vec::new();
        let mut regular = 0;
        for reference in first_items(result.get("artifacts"), 36) {
            let Some(reference) = reference.as_object() else {
                continue;
            };
            let id = reference.get("id").cloned().unwrap_or(Value::from(""));
            let Ok(meta) = artifact_meta(view, &id) else {
                continue;
            };
            let null = Value::Null;
            if meta.get("job_id").and_then(Value::as_str) != Some(step.id())
                || meta.get("sha256").unwrap_or(&null) != reference.get("sha256").unwrap_or(&null)
            {
                continue;
            }
            if !matches!(meta.get("suffix").and_then(Value::as_str), Some(".png" | ".json")) {
                continue;
            }
            let receipt = receipts.iter().find(|r| {
                meta.get("sha256").and_then(Value::as_str) == Some(r.artifacts[0].as_str())
                    && r.observed.get("file") == meta.get("name")
            });
            if receipt.is_some()
                && (meta.get("run_id").and_then(Value::as_str) != Some(step.run_id())
                    || meta.get("project") != job.get("project"))
            {
                continue;
            }
            if receipt.is_none() {
                // Session files without their intact receipt are never promoted to independent captures.
                if regular >= 12
                    || (data.contains_key("session_screenshots")
                        && meta
                            .get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.starts_with("session-screenshot-")))
                {
                    continue;
                }
                regular += 1;
            }
            let mut picked: Map<String, Value> = [
                "id", "name", "sha256", "job_id", "run_id", "project", "suffix", "size", "machine",
            ]
            .iter()
            .filter_map(|k| meta.get(*k).map(|v| ((*k).to_string(), v.clone())))
            .collect();
            if let Some(receipt) = receipt {
                picked.insert("source".into(), json!("agent_session"));
                picked.insert("receipt_id".into(), json!(receipt.id));
            }
            artifacts.push(Value::Object(picked));
        }
        let receipts: Vec<_> = receipts
            .into_iter()
            .filter(|r| {
                artifacts
                    .iter()
                    .any(|a| a.get("receipt_id").and_then(Value::as_str) == Some(r.id.as_str()))
            })
            .collect();
        if let Some(counts) = data.get("session_screenshots") {
            let mut session = Map::new();
            for key in ["seen", "kept", "skipped"] {
                if let Some(count) = counts.get(key).and_then(Value::as_u64) {
                    session.insert(key.into(), json!(count));
                }
            }
            session.insert("receipts".into(), json!(receipts));
            item.insert("session_screenshots".into(), Value::Object(session));
        }
        if !artifacts.is_empty() {
            item.insert("artifacts".into(), Value::Array(artifacts));
        }
        let mut candidate = Vec::with_capacity(selected.len() + 1);
        candidate.push(Value::Object(item));
        candidate.extend(selected.iter().cloned());
        let candidate = Value::Array(candidate);
        let session_budget = if candidate
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i.get("session_screenshots").is_some()))
        {
            SESSION_CONTEXT_CHARS
        } else {
            0
        };
        if py_dumps_len_unicode(&candidate) > MAX_CONTEXT_CHARS + session_budget {
            // Oversized older results cannot displace newer verification.
            continue;
        }
        if let Value::Array(items) = candidate {
            selected = items;
        }
        if selected.len() >= 24 {
            break;
        }
    }
    Value::Array(selected)
}

fn validate(
    work: &mut Work<'_, '_>,
    seams: &dyn Seams,
    run: &Run,
    step: &Step,
    chain: &mut Chain,
) -> Result<(), Invalid> {
    let result = chain.result.clone();
    let data = data_of(&result);
    let error = text(&result, "error").to_string();
    work.with(|c| seams.check_evidence(c.view, c.config, step, &result, c.now))?;
    work.with(|c| seams.validate_git(c.view, c.config, step, &result))?;
    if error == "publication_pending" || data.contains_key("publication_pending") {
        work.with(|c| seams.publication_validate(c.view, c.config, run, step, &result, c.now))
            .map_err(Invalid::of)?;
        chain.publication_pending = true;
    }
    if error == "ci_failed" || data.contains_key("ci_failure") {
        work.with(|c| seams.ci_validate_failure(c.view, c.config, run, step, &result, c.now))?;
        chain.ci_failed = true;
    }
    if step.stage() == "merge" && (error == "destination_changed" || data.contains_key("destination")) {
        work.with(|c| seams.ci_validate_destination(c.view, c.config, run, step, &result, c.now))?;
        chain.destination_moved = true;
    }
    let ok = result.get("ok") == Some(&Value::Bool(true));
    if ok && step.ci_source_repair_required.get() == Some(&true) {
        let progress = data
            .get("ci_source_progress")
            .cloned()
            .unwrap_or(Value::Object(Map::new()));
        let genuine = progress.as_object().is_some_and(|p| {
            p.get("changed") == Some(&Value::Bool(true))
                && is_sha1(p.get("starting_tree"))
                && is_sha1(p.get("final_tree"))
                && p.get("starting_tree") != p.get("final_tree")
        });
        if !genuine {
            return Err(Invalid::Evidence(
                "CI source repair lacks genuine source-tree progress".into(),
            ));
        }
    }
    match result.get("artifacts") {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(item) = item.as_object() else {
                    return Err(Invalid::Refused(Rejection::BadRequest(
                        "Invalid result artifacts".into(),
                    )));
                };
                let id = item.get("id").cloned().unwrap_or(Value::from(""));
                let meta = work.with(|c| artifact_meta(c.view, &id))?;
                if meta.get("job_id").and_then(Value::as_str) != Some(step.id())
                    || meta.get("sha256") != item.get("sha256")
                {
                    return Err(Invalid::Evidence("Result artifact does not belong to this job".into()));
                }
            }
        }
        Some(_) => {
            return Err(Invalid::Refused(Rejection::BadRequest(
                "Invalid result artifacts".into(),
            )));
        }
    }
    if ok && step.stage() == "plan" {
        let valid = work
            .with(|c| crate::config::effective_project(c.view, c.config, run.project()))
            .and_then(|project| {
                let plan = seams.structured(&result)?;
                seams.validate_plan(&plan, &project.allowed_harnesses())?;
                Ok(plan)
            });
        // PLAN-MACHINES-01: a task may require only machines that can take the project's work (or an OS word for
        // them); any other name would keep its step queued forever. The refusal says which name and lists the
        // machines, and goes back to the planner as every invalid plan does.
        let reason = match &valid {
            Ok(plan) => work
                .with(|c| {
                    crate::plan::resolve_machines(
                        plan,
                        &crate::nodes::project_machines(c.view, c.config, run.project()),
                    )
                })
                .err(),
            // Why it was refused, in fixed words of `plan::validate_plan`, so the card and the planner asked again
            // can tell.
            Err(Rejection::BadRequest(reason) | Rejection::Forbidden(reason) | Rejection::Conflict(reason)) => {
                Some(reason.clone())
            }
            Err(_) => None,
        };
        if valid.is_err() || reason.is_some() {
            let mut data = data.clone();
            data.insert(
                "failure".into(),
                serde_json::json!({"category": "plan", "reason": "invalid_plan"}),
            );
            chain.result.insert("ok".into(), Value::Bool(false));
            chain.result.insert("error".into(), Value::from("invalid_plan"));
            let summary = match &reason {
                Some(reason) => format!("Planner returned an invalid bounded task DAG: {reason}"),
                None => "Planner returned an invalid bounded task DAG".to_string(),
            };
            chain.result.insert("summary".into(), Value::from(summary));
            chain.result.insert("data".into(), Value::Object(data));
        }
    }
    if ok
        && step.stage() == "brainstorm"
        && let Err(BrainstormInvalid { format }) = work.with(|c| seams.brainstorm_validate(c.view, run, &result))
    {
        let mut run_doc = dict(run);
        if !run_doc.get("base_commit").is_some_and(truthy) {
            let base = data
                .get("git")
                .and_then(|g| g.get("base_commit"))
                .cloned()
                .unwrap_or(Value::Null);
            run_doc.insert("base_commit".into(), base);
            work.put::<Run>(run.id(), &run_doc);
        }
        let mut data: Map<String, Value> = data
            .iter()
            .filter(|(k, _)| *k != "brainstorm")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let (reason, error, summary) = if format {
            (
                "structured_response_invalid",
                "brainstorm_response_format",
                "The main brain did not return a valid structured planning response.",
            )
        } else {
            (
                "planning_schema_invalid",
                "brainstorm_response_invalid",
                "The main brain returned a planning response that did not match the required question and task schema.",
            )
        };
        data.insert(
            "failure".into(),
            Value::Object(obj([
                ("category", Value::from("response_format")),
                ("reason", Value::from(reason)),
            ])),
        );
        chain.result.insert("ok".into(), Value::Bool(false));
        chain.result.insert("error".into(), Value::from(error));
        chain.result.insert("summary".into(), Value::from(summary));
        chain.result.insert("data".into(), Value::Object(data));
        if format {
            chain.format_validated = true;
        }
    }
    if ok && step.stage() == "review" {
        let verdict = seams
            .structured(&result)
            .ok()
            .and_then(|review| review.get("approved").and_then(Value::as_bool).map(|a| (a, review)));
        match verdict {
            Some((true, _)) => {}
            Some((false, review)) => {
                let summary = review
                    .get("summary")
                    .map_or("Review requested changes".to_string(), py_str);
                chain.result.insert("ok".into(), Value::Bool(false));
                chain
                    .result
                    .insert("summary".into(), Value::from(clip(&summary, 12_000)));
            }
            None => {
                // Never an approval; the review runs again automatically.
                let answer = clip(text(&result, "summary"), 4000);
                let mut data = data.clone();
                data.insert(
                    "failure".into(),
                    serde_json::json!({"category": "response_format", "reason": "review_verdict_unreadable"}),
                );
                chain.result.insert("ok".into(), Value::Bool(false));
                chain
                    .result
                    .insert("error".into(), Value::from("review_verdict_unreadable"));
                chain.result.insert(
                    "summary".into(),
                    Value::from(format!(
                        "The reviewer's answer had no verdict Kordlet could read. Its answer:\n{answer}"
                    )),
                );
                chain.result.insert("data".into(), Value::Object(data));
            }
        }
    }
    Ok(())
}

/// v1 `complete` with its seams passed in.
pub(crate) fn complete_with(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    body: &Map<String, Value>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    let now = ctx.now;
    let shape = || Rejection::BadRequest("Result requires ok:boolean and summary:string".to_string());
    let raw = body.get("result").and_then(Value::as_object).ok_or_else(shape)?;
    if !raw.get("ok").is_some_and(Value::is_boolean) || !raw.get("summary").is_some_and(Value::is_string) {
        return Err(shape());
    }
    if py_dumps(&Value::Object(raw.clone())).chars().count() > MAX_RESULT_CHARS {
        return Err(Rejection::BadRequest("Result is too large".to_string()));
    }
    if raw.get("data").is_some_and(|d| !d.is_object()) {
        return Err(Rejection::BadRequest("Result data must be an object".to_string()));
    }
    let redacted = redact_v1(&Value::Object(raw.clone()));
    let hash = result_hash(&redacted);
    let result = redacted.as_object().cloned().unwrap_or_default();
    let job_id = body.get("job_id").and_then(Value::as_str);
    let token = body.get("lease_token").and_then(Value::as_str);
    let key = match (job_id, token) {
        (Some(job_id), Some(token)) => Some(completion_key(job_id, worker_id, token, &hash)),
        _ => None,
    };
    if let Some(key) = &key
        && ctx.view.setting(key).is_some_and(|v| truthy(&v))
    {
        return Ok(Decision::reply(ok_reply(&[("idempotent", Value::Bool(true))])));
    }
    if let (Some(prior), Some(token)) = (ctx.view.step(job_id.unwrap_or_default()), token)
        && prior.result_hash.as_deref() == Some(hash.as_str())
        && prior.worker_id.as_deref() == Some(worker_id)
        && token_matches(ctx.view, &prior, token)
    {
        return Ok(Decision::reply(ok_reply(&[("idempotent", Value::Bool(true))])));
    }
    let step = check_body(ctx.view, worker_id, body, now, true)?;
    let mut work = Work::new(ctx);
    if status_of(&step) == "cancelled" {
        return cancel_acknowledged(work, seams, &step, &result);
    }
    let Some(run) = work.run(step.run_id()) else {
        return Err(Rejection::NotFound);
    };
    let mut job = dict(&step);
    job.remove("brainstorm_format_validated");
    let mut chain = Chain {
        result,
        publication_pending: false,
        ci_failed: false,
        destination_moved: false,
        format_validated: false,
    };
    match validate(&mut work, seams, &run, &step, &mut chain) {
        Ok(()) => {}
        Err(Invalid::Refused(rejection)) => return Err(rejection),
        Err(Invalid::Evidence(text)) => {
            chain.publication_pending = false;
            chain.ci_failed = false;
            chain.destination_moved = false;
            let mut result = obj([
                ("ok", Value::Bool(false)),
                (
                    "summary",
                    Value::from(format!("Invalid worker evidence: {}", clip(&text, 300))),
                ),
            ]);
            if is_set(&job, "ci_source_repair_required") {
                result.insert(
                    "data".into(),
                    serde_json::json!({"failure": {"category": "integrity", "reason": "ci_source_progress_invalid"}}),
                );
            }
            chain.result = result;
        }
    }
    let result = chain.result;
    let ok = result.get("ok") == Some(&Value::Bool(true));
    let status = if ok { "succeeded" } else { "failed" };
    job.insert("status".into(), Value::from(status));
    job.insert("result".into(), Value::Object(result.clone()));
    job.insert("result_hash".into(), Value::from(hash.as_str()));
    job.insert("completed_at".into(), Value::from(v1_now(now)));
    // RESTART-STEP-01: a step that keeps its result although the owner asked its attempt to restart (it finished, or
    // failed on its own, before its worker stopped it) drops the request, and its run no longer says it restarts.
    if text(&result, "error") != kordlet_types::link::RESTART_ERROR
        && let Some(request) = job.remove(crate::failure_routing::RESTART_REQUESTED)
        && let Some(current) = work.run(run.id())
    {
        let mut run_doc = dict(&current);
        if let Some(summary) = crate::failure_routing::summary_after_kept_result(&run_doc, step.stage(), &request) {
            run_doc.insert("summary".into(), summary);
            work.put::<Run>(run.id(), &run_doc);
        }
    }
    let data = data_of(&result);
    if !ok
        && step.stage() == "implement"
        && text(&result, "error") == "timeout"
        && data.get("agent_stopped") == Some(&Value::Bool(true))
        && !is_set(&job, "outcome_reconciled")
    {
        // The live worker itself stopped the agent and its process tree; a retry runs in a fresh attempt worktree.
        job.insert("outcome_reconciled".into(), Value::Bool(true));
        job.insert("outcome_reconciled_by".into(), Value::from("worker_stopped_agent"));
    }
    if chain.format_validated {
        job.insert("brainstorm_format_validated".into(), Value::Bool(true));
    }
    if is_set(&job, "steering") {
        settle_steering(&mut job);
    }
    work.put::<Step>(step.id(), &job);
    // RETRY-DISPLAY-01: a route that failed the step at the agent's sign-in or at the context-only safety check is
    // passed over for a while; one that succeeds again is trusted again.
    work.part(|c| crate::sched::route::route_outcome(c.view, &step, &result, c.now));
    // NEW-TARGET-BRANCH-01: a target branch the merge created, or merged into, is recorded on its project, so runs into
    // it start from it; a receipt that proves nothing is dropped and never fails the merge.
    if step.stage() == "merge" {
        work.part(|c| crate::projects::record_branch_created(c, &step, &result));
    }
    let kind = if chain.publication_pending {
        "job.publication_pending".to_string()
    } else {
        format!("job.{status}")
    };
    work.event(
        &kind,
        obj([
            ("job_id", Value::from(step.id())),
            ("stage", Value::from(step.stage())),
            ("summary", Value::from(clip(text(&result, "summary"), 4000))),
            (
                "usage",
                result.get("usage").cloned().unwrap_or(Value::Object(Map::new())),
            ),
            ("session_id", result.get("session_id").cloned().unwrap_or(Value::Null)),
            ("harness", job.get("harness").cloned().unwrap_or(Value::Null)),
            ("attempt", job.get("attempt").cloned().unwrap_or(Value::Null)),
        ]),
        Some(run.id()),
    );
    // v1 `live.settle_transcript` (controller.py:1437): tool calls still marked running in the live transcript were
    // cut off, and the owner of `transcript.db` shows them as stopped. Every path from here on carries this item.
    let mut outbox = vec![Outbound::Service {
        service: TRANSCRIPT_SERVICE.to_string(),
        payload: Value::Object(obj([
            ("op", Value::from("settle")),
            ("job_id", Value::from(step.id())),
            ("run_id", Value::from(step.run_id())),
        ])),
    }];
    if run.is_terminal() && !after_completion(&job) {
        return Ok(finish(work, outbox, None));
    }
    let Some(fresh) = work.step(step.id()) else {
        return Ok(finish(work, outbox, None));
    };
    if chain.publication_pending {
        let mut wait = work.with(|c| seams.publication_wait(c, &run, &fresh))?;
        work.events.append(&mut wait.events);
        if let Some(key) = &key {
            work.set_setting(key, serde_json::json!({"accepted": true}));
        }
        outbox.append(&mut wait.outbox);
        wait.reply = Reply::Empty;
        return Ok(finish(work, outbox, Some(wait)));
    }
    if chain.ci_failed {
        match work.with(|c| seams.ci_handle_failure(c, &run, &fresh)) {
            Ok(events) => work.events.extend(events),
            Err(_) => {
                let summary =
                    "The CI source checkpoint or recovery enrollment could not be verified; inspect the existing PR";
                work.part(|c| seams.publication_stop(c, &run, &fresh, summary));
            }
        }
        return Ok(finish(work, outbox, None));
    }
    if chain.destination_moved
        && let Ok(events) = work.with(|c| seams.ci_handle_destination_moved(c, &run, &fresh))
    {
        work.events.extend(events);
        return Ok(finish(work, outbox, None));
    }
    let (Some(run), Some(fresh)) = (work.run(run.id()), work.step(step.id())) else {
        return Ok(finish(work, outbox, None));
    };
    let mut job = dict(&fresh);
    if ok {
        if is_set(&job, "publication_pending") {
            let mut pending = object(&job, "publication_pending");
            pending.insert("pending".into(), Value::Bool(false));
            pending.insert("phase".into(), Value::from("completed"));
            job.insert("publication_pending".into(), Value::Object(pending));
            work.put::<Step>(fresh.id(), &job);
            let mut run_doc = dict(&run);
            let mut wait = object(&run_doc, "publication_wait");
            wait.insert("status".into(), Value::from("completed"));
            wait.insert("summary".into(), Value::from("GitHub confirmed the exact PR merge"));
            wait.insert("updated_at".into(), Value::from(v1_now(now)));
            run_doc.insert("publication_wait".into(), Value::Object(wait));
            work.put::<Run>(run.id(), &run_doc);
        }
        if let (Some(run), Some(step)) = (work.run(run.id()), work.step(fresh.id())) {
            work.part(|c| seams.recovery_succeeded(c, &run, &step));
        }
        // `RoutedPermissionPrompts`: commands the session asked to run that need the owner's decision park the run on
        // approvals; the implement step is retried with the grants once they are accepted.
        let decisions = permission_decisions(&result);
        if work.ctx.flags.on(kordlet_types::Flag::RoutedPermissionPrompts)
            && fresh.stage() == "implement"
            && !decisions.is_empty()
            && let (Some(run), Some(step)) = (work.run(run.id()), work.step(fresh.id()))
        {
            let mut job = dict(&step);
            let round = job.get("permission_rounds").and_then(Value::as_u64).unwrap_or(0) + 1;
            job.insert("status".into(), Value::from("blocked"));
            job.insert("permission_decisions".into(), Value::from(decisions.clone()));
            // A step that asked too often stops; the count starts again for the owner's retry.
            let kept = if round > crate::command::approval::MAX_PERMISSION_ROUNDS {
                0
            } else {
                round
            };
            job.insert("permission_rounds".into(), Value::from(kept));
            work.put::<Step>(step.id(), &job);
            let (run_id, project, step_id) = (run.id().to_string(), run.project().to_string(), step.id().to_string());
            work.part(|c| {
                crate::command::approval::request_permissions(c, &run_id, &project, &step_id, round, &decisions)
            });
            return Ok(finish(work, outbox, None));
        }
        if let (Some(run), Some(step)) = (work.run(run.id()), work.step(fresh.id())) {
            work.part(|c| seams.advance(c, &run, &step));
        }
    } else if is_set(&job, "publication_pending") {
        let summary = format!(
            "Publication stopped on the existing PR: {}",
            clip(text(&result, "summary"), 1000)
        );
        work.part(|c| seams.publication_stop(c, &run, &fresh, &summary));
    } else {
        work.part(|c| seams.on_failure(c, &run, &fresh));
        let requeued = work.step(fresh.id()).is_some_and(|s| status_of(&s) == "queued");
        if fresh.stage() == "brainstorm"
            && requeued
            && let Some(key) = &key
        {
            // The same old lease and body may be replayed after a lost response; a different body stays fenced.
            work.set_setting(key, serde_json::json!({"accepted": true}));
        }
    }
    if work
        .run(run.id())
        .is_some_and(|r| r.ci_recovery_root_run_id.get().is_some_and(|s| !s.is_empty()))
    {
        work.part(|c| seams.ci_tick(c));
    }
    Ok(finish(work, outbox, None))
}

/// The commands a session asked to run that need a decision (`data.permission_decisions`): at most ten, each a
/// command line of at most 200 characters.
fn permission_decisions(result: &Map<String, Value>) -> Vec<String> {
    data_of(result)
        .get("permission_decisions")
        .and_then(Value::as_array)
        .map(|a| {
            let mut out: Vec<String> = Vec::new();
            for c in a
                .iter()
                .filter_map(Value::as_str)
                .map(|c| c.trim().chars().take(200).collect::<String>())
            {
                if !c.is_empty() && !out.contains(&c) {
                    out.push(c);
                }
            }
            out.truncate(10);
            out
        })
        .unwrap_or_default()
}

/// The decision of a completion: its events, the outbox, and what a part handed back besides events (timers,
/// volatile writes, leases), answering `{"ok": true}`.
fn finish(work: Work<'_, '_>, outbox: Vec<Outbound>, more: Option<Decision>) -> Decision {
    let mut decision = Decision::events(work.events);
    decision.outbox = outbox;
    if let Some(more) = more {
        decision.merge(more);
    }
    decision.reply = ok_reply(&[]);
    decision
}

/// A completion of a cancelled step (`controller.py:1338-1348`): only acknowledged, except that a merge that ran
/// under a publication lease still records what it observed.
fn cancel_acknowledged(
    mut work: Work<'_, '_>,
    seams: &dyn Seams,
    step: &Step,
    result: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    let mut job = dict(step);
    // COMPUTER-USE-EVIDENCE-01: cancellation still wins, but the same fenced attempt may finish uploading its
    // advisory images. Preserve only head-bound receipts and artifact references verified against stored metadata.
    let counts = result.get("data").and_then(|d| d.get("session_screenshots"));
    let valid_counts = counts.is_some_and(|s| {
        match (
            s.get("seen").and_then(Value::as_u64),
            s.get("kept").and_then(Value::as_u64),
            s.get("skipped").and_then(Value::as_u64),
        ) {
            (Some(seen), Some(kept), Some(skipped)) => kept <= 24 && kept <= seen && skipped == seen - kept,
            _ => false,
        }
    });
    if job.get("computer_use") == Some(&Value::Bool(true)) && valid_counts {
        let mut candidate = job.clone();
        candidate.remove("attempt_history");
        candidate.insert("result".into(), json!(result));
        let candidate = Step::from_v1(&Value::Object(candidate))
            .map_err(|_| Rejection::BadRequest("Invalid session evidence".into()))?;
        if let Some(context) = recorded_context(work.ctx.view, &[candidate])
            .as_array()
            .and_then(|v| v.first())
        {
            let mut session = context.get("session_screenshots").cloned().unwrap_or(json!({}));
            // The review context keeps v1's artifact fields only; the step's result also carries each stored
            // image's validated kind and mime, which the card's evidence views need to show it.
            let artifacts: Vec<Value> = context
                .get("artifacts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|artifact| {
                    let mut artifact = artifact.clone();
                    let stored = artifact
                        .get("id")
                        .and_then(|id| artifact_meta(work.ctx.view, id).ok())
                        .filter(|meta| meta.get("sha256").is_some() && meta.get("sha256") == artifact.get("sha256"));
                    if let (Some((kind, mime)), Value::Object(map)) =
                        (stored.as_ref().and_then(stored_artifact_type), &mut artifact)
                    {
                        map.insert("kind".into(), json!(kind));
                        map.insert("mime".into(), json!(mime));
                    }
                    artifact
                })
                .collect();
            if let Some(seen) = session.get("seen").and_then(Value::as_u64) {
                let kept = session.get("receipts").and_then(Value::as_array).map_or(0, Vec::len) as u64;
                session["kept"] = json!(kept);
                session["skipped"] = json!(seen.saturating_sub(kept));
                let data = data_of(result);
                job.insert(
                    "result".into(),
                    json!({"ok": false, "summary": "Session cancelled; advisory screenshots retained",
                    "artifacts": artifacts, "data": {"git": data.get("git"), "session_screenshots": session}}),
                );
                job.insert("session_screenshots_finalized_attempt".into(), json!(step.attempt()));
                work.put::<Step>(step.id(), &job);
            }
        }
    }
    if step.stage() == "merge"
        && result.get("ok") == Some(&Value::Bool(true))
        && is_set(&job, "publication_lease_context")
    {
        let checked = work
            .with(|c| seams.check_evidence(c.view, c.config, step, result, c.now))
            .and_then(|()| work.with(|c| seams.validate_git(c.view, c.config, step, result)));
        match checked {
            Err(Invalid::Refused(rejection)) => return Err(rejection),
            Err(Invalid::Evidence(_)) => {}
            Ok(()) => {
                let merge = data_of(result)
                    .get("merge")
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()));
                if let Some(merge) = merge.as_object() {
                    let observed: Map<String, Value> = [
                        "merged",
                        "head",
                        "target_branch",
                        "pr_number",
                        "pr_url",
                        "merge_commit",
                        "tree",
                        "verified_via",
                    ]
                    .iter()
                    .filter_map(|k| merge.get(*k).map(|v| ((*k).to_string(), v.clone())))
                    .collect();
                    job.insert("observed_publication".into(), Value::Object(observed.clone()));
                    work.put::<Step>(step.id(), &job);
                    let mut data = obj([("job_id", Value::from(step.id()))]);
                    data.extend(observed);
                    work.event("publication.observed_after_cancel", data, Some(step.run_id()));
                }
            }
        }
    }
    work.event(
        "job.cancel_acknowledged",
        obj([("job_id", Value::from(step.id()))]),
        Some(step.run_id()),
    );
    let mut decision = Decision::events(work.events);
    decision.reply = ok_reply(&[("cancelled", Value::Bool(true))]);
    Ok(decision)
}

// ---------------------------------------------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------------------------------------------

/// Python's message for bytes that are not UTF-8 (`bytes.decode("utf-8")`).
fn utf8_error(raw: &[u8], error: std::str::Utf8Error) -> String {
    let at = error.valid_up_to();
    let byte = raw.get(at).copied().unwrap_or(0);
    match error.error_len() {
        None => format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: unexpected end of data"),
        Some(_) => {
            let start = !(0x80..=0xbf).contains(&byte) && !matches!(byte, 0xc0 | 0xc1 | 0xf5..=0xff);
            let reason = if start {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: {reason}")
        }
    }
}

/// The facts of an artifact's bytes the decision validates: `None` when the request's base64 did not decode (v1
/// `base64.b64decode(data, validate=True)` raised). The facade builds the command body with [`artifact_body`].
pub fn artifact_facts(raw: Option<&[u8]>) -> Value {
    let Some(raw) = raw else {
        return Value::Object(obj([("decoded", Value::Bool(false))]));
    };
    let utf8 = match std::str::from_utf8(raw) {
        Ok(_) => Value::Null,
        Err(error) => Value::from(utf8_error(raw, error)),
    };
    Value::Object(obj([
        ("decoded", Value::Bool(true)),
        ("size", Value::from(raw.len() as u64)),
        ("sha256", Value::from(sha256_hex(raw))),
        ("head", Value::from(hex::encode(&raw[..raw.len().min(12)]))),
        ("nul", Value::Bool(raw.contains(&0))),
        ("utf8_error", utf8),
    ]))
}

/// The body of `Cmd::UploadArtifactMeta` for a worker's request body and the bytes its `data` decoded to (`None`
/// when the base64 did not decode). The worker's `data` and any `data_facts` it sent are removed, and the facts
/// are computed from the bytes: a worker cannot state facts that do not match what was stored.
///
/// The trust boundary is the facade's (P1-16): it must call [`crate::lease::check`] on the body before it writes the
/// bytes to the content store (v1 checked the lease first, so an unauthenticated request stores nothing), and it
/// must build the command with this function. [`upload_artifact`] refuses a body that still carries `data`.
pub fn artifact_body(request: &Map<String, Value>, raw: Option<&[u8]>) -> Map<String, Value> {
    let mut body = request.clone();
    body.remove("data");
    body.insert("data_facts".into(), artifact_facts(raw));
    body
}

/// Python's `PurePosixPath(name).suffix`.
fn suffix_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[i..].to_string(),
        _ => String::new(),
    }
}

/// The `kind` and `mime` an upload stores for a lowercase name suffix; `None` for a type no upload accepts.
pub fn artifact_type(suffix: &str) -> Option<(&'static str, &'static str)> {
    Some(match suffix {
        ".bundle" => ("git_bundle", "application/octet-stream"),
        ".png" => ("image", "image/png"),
        ".jpg" | ".jpeg" => ("image", "image/jpeg"),
        ".webp" => ("image", "image/webp"),
        ".txt" => ("text", "text/plain; charset=utf-8"),
        ".json" => ("text", "application/json"),
        _ => return None,
    })
}

/// The `kind` and `mime` of a stored artifact's metadata, only when they are exactly what an upload of its suffix
/// stores (so a view never takes a forged or unbounded type from it).
pub fn stored_artifact_type(meta: &Map<String, Value>) -> Option<(&'static str, &'static str)> {
    let suffix = meta.get("suffix").and_then(Value::as_str)?;
    let (kind, mime) = artifact_type(suffix)?;
    (meta.get("kind").and_then(Value::as_str) == Some(kind) && meta.get("mime").and_then(Value::as_str) == Some(mime))
        .then_some((kind, mime))
}

/// v1 `upload_artifact` (`controller.py:2933-2984`): the metadata of an artifact whose bytes are stored.
/// COMPUTER-USE-EVIDENCE-01: after cancellation only the same attempt's bounded session PNGs may still arrive.
pub fn check_artifact_lease(
    view: &dyn crate::view::View,
    worker_id: &str,
    body: &Map<String, Value>,
    now: kordlet_types::time::TsUs,
) -> Result<Step, Rejection> {
    let step = check_body(view, worker_id, body, now, true)?;
    if status_of(&step) == "cancelled" {
        let job = dict(&step);
        let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
        if job.get("computer_use") != Some(&Value::Bool(true))
            || !name.starts_with("session-screenshot-")
            || !name.ends_with(".png")
            || name.contains(['/', '\\'])
            || name.len() > 128
            || job.get("session_screenshots_finalized_attempt").and_then(Value::as_i64) == Some(step.attempt())
            || crate::lease::deadline_us(view, &step)
                .saturating_add(crate::lease::hold_us(view, &step))
                .saturating_add(120 * 1_000_000)
                <= now.0
            || body
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() > (8 * 1024 * 1024_usize).div_ceil(3) * 4)
            || body
                .get("data_facts")
                .and_then(|f| f.get("size"))
                .and_then(Value::as_u64)
                .is_some_and(|size| size > 8 * 1024 * 1024)
        {
            return Err(Rejection::Conflict(
                "Cancelled attempts may upload only session screenshots".into(),
            ));
        }
    }
    Ok(step)
}

pub fn upload_artifact(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let bad = |text: &str| Rejection::BadRequest(text.to_string());
    let now = ctx.now;
    let step = check_artifact_lease(ctx.view, worker_id, body, now)?;
    if is_set(&dict(&step), "evidence_only") {
        return Err(Rejection::Forbidden(
            "Context-only follow-up leases may not upload artifacts".to_string(),
        ));
    }
    // A body that still carries the worker's base64 did not pass through `artifact_body`: its facts, if any, are
    // the worker's own and are not trusted.
    if body.contains_key("data") {
        return Err(bad("Invalid artifact encoding"));
    }
    let facts = object(body, "data_facts");
    if facts.get("decoded") != Some(&Value::Bool(true)) {
        return Err(bad("Invalid artifact encoding"));
    }
    let size = facts.get("size").and_then(Value::as_u64).unwrap_or(0);
    if !(1..=MAX_ARTIFACT).contains(&size) {
        return Err(bad("Artifact size exceeds limit"));
    }
    let name = body.get("name").map_or("changes.bundle".to_string(), py_str);
    let base_ok = !name.contains('/') && name != ".";
    if !base_ok || name.chars().count() > 160 || name.contains('\\') || name.chars().any(|c| (c as u32) < 32) {
        return Err(bad("Invalid artifact name"));
    }
    let suffix = suffix_of(&name).to_lowercase();
    let Some((kind, mime)) = artifact_type(&suffix) else {
        return Err(bad("Unsupported artifact type"));
    };
    let head = hex::decode(text(&facts, "head")).unwrap_or_default();
    let mismatch = match suffix.as_str() {
        ".png" => !head.starts_with(b"\x89PNG\r\n\x1a\n"),
        ".jpg" | ".jpeg" => !head.starts_with(b"\xff\xd8\xff"),
        ".webp" => !(head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP".as_slice())),
        _ => false,
    };
    if mismatch {
        return Err(bad("Image artifact signature mismatch"));
    }
    if kind == "text" {
        if size > MAX_TEXT_ARTIFACT || facts.get("nul") == Some(&Value::Bool(true)) {
            return Err(bad("Text artifact exceeds limits"));
        }
        if let Some(error) = facts.get("utf8_error").and_then(Value::as_str) {
            return Err(bad(error));
        }
    }
    let artifact_id = kordlet_types::new_id("artifact", now, &mut *ctx.entropy);
    let machine = ctx
        .view
        .worker(worker_id)
        .and_then(|w| w.machine.get().cloned())
        .map_or(Value::Null, Value::String);
    let storage_suffix = if suffix == ".json" {
        ".payload".to_string()
    } else {
        suffix.clone()
    };
    let metadata = obj([
        ("id", Value::from(artifact_id.as_str())),
        ("name", Value::from(name.as_str())),
        ("sha256", facts.get("sha256").cloned().unwrap_or(Value::Null)),
        ("size", Value::from(size)),
        ("run_id", Value::from(step.run_id())),
        ("project", dict(&step).get("project").cloned().unwrap_or(Value::Null)),
        ("job_id", Value::from(step.id())),
        ("worker_id", Value::from(worker_id)),
        ("created_at", Value::from(v1_now(now))),
        ("kind", Value::from(kind)),
        ("mime", Value::from(mime)),
        ("suffix", Value::from(suffix.as_str())),
        ("machine", machine),
        ("storage_suffix", Value::from(storage_suffix)),
    ]);
    let mut events: Vec<NewEvent> = vec![fields_set(ARTIFACT_KIND, &artifact_id, metadata.clone(), Vec::new())];
    let created: Map<String, Value> = ["id", "job_id", "size", "sha256"]
        .iter()
        .map(|k| ((*k).to_string(), metadata.get(*k).cloned().unwrap_or(Value::Null)))
        .collect();
    events.extend(crate::view::v1_event("artifact.created", created, Some(step.run_id())));
    let mut decision = Decision::events(events);
    decision.reply = Reply::V1(Value::Object(metadata));
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::lease::testing::*;
    use crate::view::View;

    fn world() -> World {
        let mut w = World::new();
        w.run_1();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        w.running("job-1", "worker-1", "tok-1");
        w
    }

    fn done(result: Value) -> Map<String, Value> {
        body(json!({"job_id": "job-1", "lease_token": "tok-1", "result": result}))
    }

    fn finish(w: &mut World, b: &Map<String, Value>, fake: &Fake) -> Result<Decision, Rejection> {
        let decision = complete_with(&mut w.ctx(), "worker-1", b, fake)?;
        w.commit(&decision);
        Ok(decision)
    }

    #[test]
    fn a_success_advances_and_records_the_v1_result_hash() {
        let mut w = world();
        let fake = Fake::default();
        let b = done(json!({"ok": true, "summary": "done", "usage": {"input_tokens": 3}, "session_id": "s-1"}));
        let decision = finish(&mut w, &b, &fake).unwrap();
        assert_eq!(decision.reply, Reply::V1(json!({"ok": true})));
        assert!(fake.called("check_evidence") && fake.called("validate_git"));
        assert!(fake.called("recovery_succeeded:job-1") && fake.called("advance:job-1"));
        assert!(kinds(&decision).contains(&"job.succeeded".to_string()));
        assert!(
            matches!(&decision.outbox[..], [Outbound::Service { service, .. }] if service == crate::lease::TRANSCRIPT_SERVICE)
        );
        let step = w.view.step("job-1").unwrap();
        assert_eq!(status_of(&step), "succeeded");
        // `json.dumps({"ok": True, "session_id": "s-1", "summary": "done", "usage": {"input_tokens": 3}}, sort_keys=True)`.
        let text = r#"{"ok": true, "session_id": "s-1", "summary": "done", "usage": {"input_tokens": 3}}"#;
        assert_eq!(step.result_hash.as_deref(), Some(sha256_hex(text.as_bytes()).as_str()));
        let started = decision
            .events
            .iter()
            .find(|e| e.event.kind_name() == "job.succeeded")
            .unwrap();
        assert_eq!(started.event.payload()["data"]["usage"], json!({"input_tokens": 3}));
        // The lease row went with the step leaving `running` (derived by the engine); the token hash stays.
        assert_eq!(step.lease_token_sha256.as_deref().map(str::len), Some(64));
    }

    #[test]
    fn completion_is_idempotent_on_the_same_body_and_fenced_for_another() {
        let mut w = world();
        let fake = Fake::default();
        let b = done(json!({"ok": true, "summary": "done"}));
        finish(&mut w, &b, &fake).unwrap();
        w.view.leases.clear();
        let again = complete_with(&mut w.ctx(), "worker-1", &b, &fake).unwrap();
        assert_eq!(again.reply, Reply::V1(json!({"ok": true, "idempotent": true})));
        assert!(again.events.is_empty());
        let other = done(json!({"ok": false, "summary": "changed my mind"}));
        assert_eq!(
            complete_with(&mut w.ctx(), "worker-1", &other, &fake),
            Err(Rejection::Conflict(
                "Job is no longer running; inspect its recorded outcome".into()
            ))
        );
        let foreign =
            body(json!({"job_id": "job-1", "lease_token": "tok-x", "result": {"ok": true, "summary": "done"}}));
        assert!(matches!(
            complete_with(&mut w.ctx(), "worker-1", &foreign, &fake),
            Err(Rejection::Forbidden(_))
        ));
    }

    #[test]
    fn an_expired_lease_cannot_complete() {
        let mut w = world();
        w.advance(90.0);
        assert_eq!(
            complete_with(
                &mut w.ctx(),
                "worker-1",
                &done(json!({"ok": true, "summary": "late"})),
                &Fake::default()
            ),
            Err(Rejection::Conflict(
                "Job lease expired; former ownership cannot be renewed or completed".into()
            ))
        );
    }

    #[test]
    fn the_result_shape_and_size_are_checked_first() {
        let mut w = world();
        let fake = Fake::default();
        for bad in [json!(null), json!({"ok": "yes", "summary": "x"}), json!({"ok": true})] {
            assert_eq!(
                complete_with(&mut w.ctx(), "worker-1", &done(bad), &fake),
                Err(Rejection::BadRequest(
                    "Result requires ok:boolean and summary:string".into()
                ))
            );
        }
        let big = done(json!({"ok": true, "summary": "x".repeat(100_000)}));
        assert_eq!(
            complete_with(&mut w.ctx(), "worker-1", &big, &fake),
            Err(Rejection::BadRequest("Result is too large".into()))
        );
        let bad_data = done(json!({"ok": true, "summary": "x", "data": []}));
        assert_eq!(
            complete_with(&mut w.ctx(), "worker-1", &bad_data, &fake),
            Err(Rejection::BadRequest("Result data must be an object".into()))
        );
    }

    #[test]
    fn invalid_evidence_fails_the_step_with_v1_text() {
        let mut w = world();
        let fake = Fake {
            bad_evidence: Some(Invalid::Evidence("Test stage ran unexpected commands".into())),
            ..Fake::default()
        };
        finish(&mut w, &done(json!({"ok": true, "summary": "done"})), &fake).unwrap();
        assert!(fake.called("on_failure:job-1"));
        let step = w.view.step("job-1").unwrap();
        assert_eq!(status_of(&step), "failed");
        assert_eq!(
            step.result.get().unwrap()["summary"],
            "Invalid worker evidence: Test stage ran unexpected commands"
        );
        let refused = Fake {
            bad_evidence: Some(Invalid::Refused(Rejection::Forbidden("nope".into()))),
            ..Fake::default()
        };
        let mut w = world();
        assert_eq!(
            complete_with(
                &mut w.ctx(),
                "worker-1",
                &done(json!({"ok": true, "summary": "d"})),
                &refused
            ),
            Err(Rejection::Forbidden("nope".into()))
        );
    }

    #[test]
    fn review_verdicts_are_read_as_v1_does() {
        let review = |summary: &str| {
            let mut w = world();
            let mut step = w.view.step("job-1").unwrap();
            step.stage.set("review".into());
            w.view.put(&step);
            let fake = Fake::default();
            finish(&mut w, &done(json!({"ok": true, "summary": summary})), &fake).unwrap();
            (w.view.step("job-1").unwrap().result.get().cloned().unwrap(), fake)
        };
        let (result, fake) = review(r#"{"approved": true, "summary": "fine"}"#);
        assert_eq!(result["ok"], true);
        assert!(fake.called("advance"));
        let (result, fake) = review(r#"{"approved": false, "summary": "[P1] crash"}"#);
        assert_eq!(result["ok"], false);
        assert_eq!(result["summary"], "[P1] crash");
        assert!(result.get("error").is_none(), "a findings verdict is not an error");
        assert!(fake.called("on_failure"));
        let (result, _) = review(r#"{"approved": false}"#);
        assert_eq!(result["summary"], "Review requested changes");
        let (result, _) = review("looks good to me");
        assert_eq!(result["error"], "review_verdict_unreadable");
        assert_eq!(
            result["summary"],
            "The reviewer's answer had no verdict Kordlet could read. Its answer:\nlooks good to me"
        );
        let (result, _) = review(r#"{"approved": "yes"}"#);
        assert_eq!(result["error"], "review_verdict_unreadable");
    }

    #[test]
    fn an_invalid_plan_and_an_unreadable_brainstorm_fail_the_step() {
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("plan".into());
        w.view.put(&step);
        finish(
            &mut w,
            &done(json!({"ok": true, "summary": "{\"tasks\": []}"})),
            &Fake::default(),
        )
        .unwrap();
        let result = w.view.step("job-1").unwrap().result.get().cloned().unwrap();
        assert_eq!(result["error"], "invalid_plan");
        assert_eq!(
            result["data"]["failure"],
            json!({"category": "plan", "reason": "invalid_plan"})
        );
        assert_eq!(
            result["summary"],
            "Planner returned an invalid bounded task DAG: Planner must return between 1 and 12 tasks"
        );
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("brainstorm".into());
        w.view.put(&step);
        let fake = Fake {
            brainstorm_invalid: Some(BrainstormInvalid { format: true }),
            ..Fake::default()
        };
        let b = done(json!({"ok": true, "summary": "?", "data": {"brainstorm": {}, "git": {"base_commit": "abc"}}}));
        finish(&mut w, &b, &fake).unwrap();
        let step = w.view.step("job-1").unwrap();
        let result = step.result.get().cloned().unwrap();
        assert_eq!(result["error"], "brainstorm_response_format");
        assert!(result["data"].get("brainstorm").is_none());
        assert_eq!(step.ext.get("brainstorm_format_validated"), Some(&json!(true)));
        assert_eq!(w.view.run("run-1").unwrap().base_commit.as_deref(), Some("abc"));
        // The brainstorm failure requeued it (the fake's failure routing retries), so the same body is receipted.
        let key = completion_key("job-1", "worker-1", "tok-1", step.result_hash.as_deref().unwrap());
        assert_eq!(w.view.setting(&key), Some(json!({"accepted": true})));
    }

    // PLAN-MACHINES-01: a plan whose task requires a machine no enrolled machine is called fails as an invalid plan,
    // with the name and the machines in its summary, so the planner asked again can fix it; one that names an
    // enrolled machine (here `host-a`, both workers' machine) goes on.
    #[test]
    fn a_plan_naming_an_unknown_machine_fails_with_the_machines_it_could_name() {
        let plan = |machines: Value| {
            let plan = json!({"summary": "s", "tasks": [{"id": "check", "title": "t", "prompt": "p",
                "harness": "codex", "depends_on": [], "requirements": {"machines": machines}}]});
            done(json!({"ok": true, "summary": plan.to_string()}))
        };
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("plan".into());
        w.view.put(&step);
        let fake = Fake::default();
        finish(&mut w, &plan(json!(["windows"])), &fake).unwrap();
        let result = w.view.step("job-1").unwrap().result.get().cloned().unwrap();
        assert_eq!(result["error"], "invalid_plan");
        assert_eq!(
            result["data"]["failure"],
            json!({"category": "plan", "reason": "invalid_plan"})
        );
        assert_eq!(
            result["summary"],
            "Planner returned an invalid bounded task DAG: Plan task check needs machine 'windows', and no machine \
             enrolled for this project has that name (their workers do not report a system). Machines: host-a. Set \
             requirements.machines to names from that list, or leave requirements out."
        );
        assert!(fake.called("on_failure:job-1") && !fake.called("advance:job-1"));
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("plan".into());
        w.view.put(&step);
        let fake = Fake::default();
        finish(&mut w, &plan(json!(["host-a"])), &fake).unwrap();
        assert_eq!(status_of(&w.view.step("job-1").unwrap()), "succeeded");
        assert!(fake.called("advance:job-1"));
    }

    #[test]
    fn a_cancelled_step_is_acknowledged_and_a_merge_records_what_it_observed() {
        let mut w = world();
        w.view.leases.clear();
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "status": "cancelled", "stage": "merge", "worker_id": "worker-1",
            "attempt": 1, "lease_token_sha256": hex::encode(crate::lease::token_sha256("tok-1")),
            "publication_lease_context": {"repo": "acme/demo"}}),
        );
        let b = done(
            json!({"ok": true, "summary": "merged", "data": {"merge": {"merged": true, "head": "abc", "extra": 1}}}),
        );
        let decision = finish(&mut w, &b, &Fake::default()).unwrap();
        assert_eq!(decision.reply, Reply::V1(json!({"ok": true, "cancelled": true})));
        assert_eq!(
            kinds(&decision),
            [
                "step.fields_set",
                "publication.observed_after_cancel",
                "job.cancel_acknowledged"
            ]
        );
        assert_eq!(
            w.view.step("job-1").unwrap().observed_publication.get().cloned(),
            Some(json!({"merged": true, "head": "abc"}))
        );
    }

    /// NEW-TARGET-BRANCH-01: `demo` is a managed project with a release branch the owner named before it existed,
    /// and `job-1` the merge step into it that may create it from `main`.
    fn creating_merge() -> World {
        let mut w = world();
        w.view.put_setting(
            crate::config::MANAGED_PROJECTS,
            json!({"demo": {"max_attempts": 2, "github_repo": "owner/repo", "default_branch": "main",
                "source_sync": {"remote": "origin", "branches": ["main", "releases/v1.8.0"], "default_branch": "main"},
                "merge_branches": ["main", "releases/v1.8.0"],
                "new_branches": {"releases/v1.8.0": {"from": "main", "created": null}}}}),
        );
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc["stage"] = json!("merge");
        doc["target_branch"] = json!("releases/v1.8.0");
        doc[kordlet_types::link::CREATE_TARGET_FROM_KEY] = json!("main");
        w.put_step(doc);
        w
    }

    fn created_receipt(w: &World, commit: &str) -> Value {
        json!({"target_branch": "releases/v1.8.0", "from_branch": "main", "commit": commit,
               "observed_at": w.now.0 as f64 / 1e6 - 5.0, "verified_via": "github_api"})
    }

    fn release_policy(w: &World) -> Map<String, Value> {
        crate::config::effective_project(&w.view, &w.config, "demo")
            .unwrap()
            .to_v1()
            .as_object()
            .cloned()
            .unwrap()
    }

    // NEW-TARGET-BRANCH-01: a merge that created its missing target proves it exactly; the controller records the
    // creation on the project, and runs into the branch then start from the branch itself.
    #[test]
    fn a_verified_branch_creation_is_recorded_and_ends_the_source_redirect() {
        let mut w = creating_merge();
        assert_eq!(
            crate::projects::new_branch_source(&release_policy(&w), "releases/v1.8.0").as_deref(),
            Some("main")
        );
        let commit = "c".repeat(40);
        let receipt = created_receipt(&w, &commit);
        let decision = finish(
            &mut w,
            &done(json!({"ok": true, "summary": "merged", "data": {"branch_created": receipt}})),
            &Fake::default(),
        )
        .unwrap();
        assert!(kinds(&decision).contains(&"project.branch_created".to_string()));
        assert_eq!(status_of(&w.view.step("job-1").unwrap()), "succeeded");
        let policy = release_policy(&w);
        let created = &policy["new_branches"]["releases/v1.8.0"]["created"];
        assert_eq!(created["commit"], json!(commit));
        assert!(created["observed_at"].is_string());
        assert_eq!(crate::projects::new_branch_source(&policy, "releases/v1.8.0"), None);
    }

    // NEW-TARGET-BRANCH-01: a creation receipt that differs in any way from the step, or was not read during the
    // step's attempt (a stale one, a worker clock that runs behind), proves nothing: it is dropped, nothing is recorded,
    // and the merge, which may have published, is never failed for it.
    #[test]
    fn an_inexact_or_stale_creation_receipt_is_dropped_and_never_fails_the_merge() {
        let commit = "c".repeat(40);
        // The step started at 22:10:00, 200 seconds before the world's now.
        let started = |w: &World| w.now.0 as f64 / 1e6 - 200.0;
        type Change = Box<dyn Fn(&World, &mut Value)>;
        let cases: Vec<(&str, Change)> = vec![
            (
                "another branch",
                Box::new(|_, r| r["target_branch"] = json!("releases/v1.9.0")),
            ),
            ("another source", Box::new(|_, r| r["from_branch"] = json!("release"))),
            ("a short commit", Box::new(|_, r| r["commit"] = json!("abc"))),
            (
                "an uppercase commit",
                Box::new(|_, r| r["commit"] = json!("C".repeat(40))),
            ),
            ("another proof", Box::new(|_, r| r["verified_via"] = json!("worker"))),
            ("an extra field", Box::new(|_, r| r["note"] = json!("x"))),
            (
                "a missing field",
                Box::new(|_, r| {
                    r.as_object_mut().unwrap().remove("observed_at");
                }),
            ),
            (
                "a stale observation",
                Box::new(|w, r| r["observed_at"] = json!(w.now.0 as f64 / 1e6 - 3600.0)),
            ),
            (
                "a worker clock two minutes behind",
                Box::new(move |w, r| r["observed_at"] = json!(started(w) - 120.0)),
            ),
            (
                "an observation from the future",
                Box::new(|w, r| r["observed_at"] = json!(w.now.0 as f64 / 1e6 + 120.0)),
            ),
        ];
        for (case, change) in cases {
            let mut w = creating_merge();
            let mut receipt = created_receipt(&w, &commit);
            change(&w, &mut receipt);
            let decision = finish(
                &mut w,
                &done(json!({"ok": true, "summary": "merged", "data": {"branch_created": receipt}})),
                &Fake::default(),
            )
            .unwrap();
            assert_eq!(status_of(&w.view.step("job-1").unwrap()), "succeeded", "{case}");
            assert!(
                !kinds(&decision).contains(&"project.branch_created".to_string()),
                "{case}"
            );
            assert!(
                release_policy(&w)["new_branches"]["releases/v1.8.0"]["created"].is_null(),
                "{case}"
            );
        }
        // A step that was not asked to create its target proves no creation.
        let mut w = creating_merge();
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc.as_object_mut()
            .unwrap()
            .remove(kordlet_types::link::CREATE_TARGET_FROM_KEY);
        w.put_step(doc);
        let receipt = created_receipt(&w, &commit);
        finish(
            &mut w,
            &done(json!({"ok": true, "summary": "merged", "data": {"branch_created": receipt}})),
            &Fake::default(),
        )
        .unwrap();
        assert_eq!(status_of(&w.view.step("job-1").unwrap()), "succeeded");
        assert!(release_policy(&w)["new_branches"]["releases/v1.8.0"]["created"].is_null());
    }

    // NEW-TARGET-BRANCH-01: the default branch moved past the tested base, so the branch was created at its newer
    // head and nothing was published: the creation is recorded and the moved destination goes to the update task. So
    // too when another merge into the new branch moved it after this one created it (or read it back): the
    // destination's head is then not the creation's commit, and the creation is still recorded.
    #[test]
    fn a_branch_created_and_then_moved_is_recorded_and_updated() {
        let created_at = "d".repeat(40);
        for (case, moved_to) in [
            ("moved default branch", created_at.clone()),
            ("moved after creation", "e".repeat(40)),
        ] {
            let mut w = creating_merge();
            let receipt = created_receipt(&w, &created_at);
            let destination = json!({"target_branch": "releases/v1.8.0", "target_head": moved_to, "observed_at": 1.0,
                "verified_via": "github_api"});
            let fake = Fake::default();
            finish(
                &mut w,
                &done(json!({"ok": false, "summary": "moved", "error": "destination_changed",
                    "data": {"destination": destination, "branch_created": receipt}})),
                &fake,
            )
            .unwrap();
            assert!(
                fake.called("ci_destination_moved") && !fake.called("on_failure"),
                "{case}"
            );
            let summary = w.view.step("job-1").unwrap().result.get().unwrap()["summary"].clone();
            assert_eq!(summary, json!("moved"), "{case}: not invalid evidence");
            assert_eq!(
                release_policy(&w)["new_branches"]["releases/v1.8.0"]["created"]["commit"],
                json!(created_at),
                "{case}"
            );
        }
    }

    // NEW-TARGET-BRANCH-01: a merge GitHub confirmed into a named branch shows the branch exists even when no creation
    // receipt came back (another attempt created it, or the creation's answer was lost): the branch is recorded at the
    // merge commit. A merge GitHub did not confirm, or a result that is not a success, records nothing.
    #[test]
    fn a_verified_merge_into_a_named_branch_records_it_without_a_creation_receipt() {
        let merged = "e".repeat(40);
        let receipt = json!({"merged": true, "method": "pull_request", "pr_number": 7,
            "pr_url": "https://github.com/owner/repo/pull/7", "target_branch": "releases/v1.8.0",
            "head": "f".repeat(40), "merge_commit": merged, "verified_via": "github_api"});
        let mut w = creating_merge();
        let decision = finish(
            &mut w,
            &done(json!({"ok": true, "summary": "merged", "data": {"merge": receipt.clone()}})),
            &Fake::default(),
        )
        .unwrap();
        assert!(kinds(&decision).contains(&"project.branch_created".to_string()));
        let policy = release_policy(&w);
        assert_eq!(
            policy["new_branches"]["releases/v1.8.0"]["created"]["commit"],
            json!(merged)
        );
        assert_eq!(crate::projects::new_branch_source(&policy, "releases/v1.8.0"), None);
        for (case, ok, change) in [
            ("not verified", true, json!({"verified_via": "worker"})),
            (
                "another repository",
                true,
                json!({"pr_url": "https://github.com/owner/other/pull/7"}),
            ),
            ("another branch", true, json!({"target_branch": "main"})),
            ("not merged", true, json!({"merged": false})),
            ("a short commit", true, json!({"merge_commit": "abc"})),
            ("a failed step", false, json!({})),
        ] {
            let mut w = creating_merge();
            let mut proof = receipt.clone();
            for (k, v) in change.as_object().unwrap() {
                proof[k] = v.clone();
            }
            finish(
                &mut w,
                &done(json!({"ok": ok, "summary": "merged", "data": {"merge": proof}})),
                &Fake::default(),
            )
            .unwrap();
            assert!(
                release_policy(&w)["new_branches"]["releases/v1.8.0"]["created"].is_null(),
                "{case}"
            );
        }
    }

    #[test]
    fn publication_ci_and_destination_results_go_to_their_owners() {
        let mut w = world();
        let fake = Fake::default();
        let b = done(
            json!({"ok": false, "summary": "waiting", "error": "publication_pending", "data": {"publication_pending": {}}}),
        );
        let decision = finish(&mut w, &b, &fake).unwrap();
        assert!(fake.called("publication_validate") && fake.called("publication_wait:job-1"));
        assert!(kinds(&decision).contains(&"job.publication_pending".to_string()));
        let hash = w.view.step("job-1").unwrap().result_hash.get().cloned().unwrap();
        let key = completion_key("job-1", "worker-1", "tok-1", &hash);
        assert_eq!(w.view.setting(&key), Some(json!({"accepted": true})));
        let replay = complete_with(&mut w.ctx(), "worker-1", &b, &fake).unwrap();
        assert_eq!(replay.reply, Reply::V1(json!({"ok": true, "idempotent": true})));
        // A CI failure whose recovery cannot be verified stops on the existing PR.
        let mut w = world();
        let fake = Fake {
            ci_refuses: true,
            ..Fake::default()
        };
        let b = done(json!({"ok": false, "summary": "ci red", "error": "ci_failed"}));
        finish(&mut w, &b, &fake).unwrap();
        assert!(fake.called("ci_handle_failure") && fake.called("publication_stop:job-1:The CI source checkpoint"));
        assert!(!fake.called("on_failure"));
        // A moved destination on a merge is handed to the destination update.
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("merge".into());
        w.view.put(&step);
        let fake = Fake::default();
        let b = done(json!({"ok": false, "summary": "moved", "error": "destination_changed"}));
        finish(&mut w, &b, &fake).unwrap();
        assert!(fake.called("ci_destination_moved") && !fake.called("on_failure"));
    }

    #[test]
    fn a_ci_source_repair_needs_genuine_tree_progress_and_a_stopped_agent_is_reconciled() {
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.ci_source_repair_required.set(true);
        w.view.put(&step);
        finish(
            &mut w,
            &done(
                json!({"ok": true, "summary": "fixed", "data": {"ci_source_progress": {"changed": true,
            "starting_tree": "a".repeat(40), "final_tree": "a".repeat(40)}}}),
            ),
            &Fake::default(),
        )
        .unwrap();
        let result = w.view.step("job-1").unwrap().result.get().cloned().unwrap();
        assert_eq!(
            result["summary"],
            "Invalid worker evidence: CI source repair lacks genuine source-tree progress"
        );
        assert_eq!(result["data"]["failure"]["reason"], "ci_source_progress_invalid");
        let mut w = world();
        finish(
            &mut w,
            &done(json!({"ok": false, "summary": "timed out", "error": "timeout", "data": {"agent_stopped": true}})),
            &Fake::default(),
        )
        .unwrap();
        assert_eq!(
            w.view.step("job-1").unwrap().outcome_reconciled_by.as_deref(),
            Some("worker_stopped_agent")
        );
    }

    #[test]
    fn result_artifacts_must_belong_to_the_step() {
        let mut w = world();
        let raw = b"\x89PNG\r\n\x1a\nrest";
        let upload = body(json!({"job_id": "job-1", "lease_token": "tok-1", "name": "shot.png",
            "data_facts": artifact_facts(Some(raw))}));
        let decision = upload_artifact(&mut w.ctx(), "worker-1", &upload).unwrap();
        assert_eq!(kinds(&decision), ["artifact.fields_set", "artifact.created"]);
        let Reply::V1(meta) = decision.reply.clone() else {
            panic!()
        };
        assert_eq!(meta["kind"], "image");
        assert_eq!(meta["machine"], "host-a");
        assert_eq!(meta["size"], 12);
        w.commit(&decision);
        let id = meta["id"].clone();
        let sha = meta["sha256"].clone();
        let good = done(json!({"ok": true, "summary": "s", "artifacts": [{"id": id, "sha256": sha}]}));
        let mut probe = world();
        probe.view = w.view.clone();
        finish(&mut probe, &good, &Fake::default()).unwrap();
        assert_eq!(status_of(&probe.view.step("job-1").unwrap()), "succeeded");
        for (artifacts, why) in [
            (
                json!([{"id": id, "sha256": "0"}]),
                "Invalid worker evidence: Result artifact does not belong to this job",
            ),
            (
                json!([{"id": "artifact-unknown", "sha256": sha}]),
                "Invalid worker evidence: 'Unknown artifact'",
            ),
            (json!([{"id": "../x"}]), "Invalid worker evidence: Invalid artifact id"),
        ] {
            let mut probe = world();
            probe.view = w.view.clone();
            finish(
                &mut probe,
                &done(json!({"ok": true, "summary": "s", "artifacts": artifacts})),
                &Fake::default(),
            )
            .unwrap();
            assert_eq!(probe.view.step("job-1").unwrap().result.get().unwrap()["summary"], why);
        }
    }

    #[test]
    fn artifact_uploads_are_validated_in_v1_order() {
        let mut w = world();
        let up = |name: Value, raw: Option<&[u8]>| {
            body(json!({"job_id": "job-1", "lease_token": "tok-1", "name": name, "data_facts": artifact_facts(raw)}))
        };
        let cases: [(Map<String, Value>, &str); 8] = [
            (up(json!("a.png"), None), "Invalid artifact encoding"),
            (up(json!("a.png"), Some(b"")), "Artifact size exceeds limit"),
            (up(json!("dir/a.png"), Some(b"x")), "Invalid artifact name"),
            (up(json!("a.exe"), Some(b"x")), "Unsupported artifact type"),
            (up(json!(".png"), Some(b"x")), "Unsupported artifact type"),
            (
                up(json!("a.png"), Some(b"not png")),
                "Image artifact signature mismatch",
            ),
            (up(json!("a.txt"), Some(b"a\0b")), "Text artifact exceeds limits"),
            (
                up(json!("a.txt"), Some(b"\xff")),
                "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte",
            ),
        ];
        for (b, want) in cases {
            assert_eq!(
                upload_artifact(&mut w.ctx(), "worker-1", &b),
                Err(Rejection::BadRequest(want.into())),
                "{want}"
            );
        }
        let ok = up(json!("notes.JSON"), Some(b"{}"));
        let decision = upload_artifact(&mut w.ctx(), "worker-1", &ok).unwrap();
        let Reply::V1(meta) = decision.reply else { panic!() };
        assert_eq!(meta["suffix"], ".json");
        assert_eq!(meta["storage_suffix"], ".payload");
        let mut step = w.view.step("job-1").unwrap();
        step.evidence_only.set(true);
        w.view.put(&step);
        assert!(matches!(
            upload_artifact(&mut w.ctx(), "worker-1", &ok),
            Err(Rejection::Forbidden(_))
        ));
        let stale = body(json!({"job_id": "job-1", "lease_token": "nope"}));
        assert!(matches!(
            upload_artifact(&mut w.ctx(), "worker-1", &stale),
            Err(Rejection::Forbidden(_))
        ));
    }

    /// One operation of the fencing property.
    #[derive(Debug, Clone)]
    enum Op {
        Claim(usize),
        Beat(usize),
        Complete(usize, bool),
        Tick,
        Wait(u32),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0usize..2).prop_map(Op::Claim),
            (0usize..8).prop_map(Op::Beat),
            ((0usize..8), any::<bool>()).prop_map(|(t, ok)| Op::Complete(t, ok)),
            Just(Op::Tick),
            (1u32..70).prop_map(Op::Wait),
        ]
    }

    /// Whether a decision changes the step's document.
    fn touches(decision: &Decision, step: &str) -> bool {
        decision.events.iter().any(|e| e.stream == format!("step:{step}"))
    }

    proptest! {
        // No interleaving of claim, heartbeat, expiry and completion lets a stale token change state, and each lease
        // increments the attempt number.
        #[test]
        fn a_stale_token_never_changes_state(ops in prop::collection::vec(op(), 1..40)) {
            let mut w = World::new();
            w.run_1();
            w.put_worker("worker-1");
            w.put_worker("worker-2");
            for id in ["job-a", "job-b"] {
                w.put_step(json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "test", "status": "queued",
                    "attempt": 0, "max_attempts": 3, "depends_on": [], "harness": null, "result": {}}));
            }
            let workers = ["worker-1", "worker-2"];
            // (step, worker, token) of every grant, oldest first.
            let mut grants: Vec<(String, String, String)> = Vec::new();
            let fake = Fake::default();
            for op in ops {
                match op {
                    Op::Wait(s) => {
                        w.advance(f64::from(s));
                        for worker in workers {
                            w.view.seen.insert(worker.to_string(), w.now);
                        }
                    }
                    Op::Tick => {
                        let events = crate::expiry::recover_with(&mut w.ctx(), &fake);
                        w.commit(&Decision::events(events));
                    }
                    Op::Claim(i) => {
                        let decision = crate::claim::claim_with(&mut w.ctx(), workers[i], false, None, &fake).unwrap();
                        w.commit(&decision);
                        if let Reply::Claim { job: Some(job) } = &decision.reply {
                            let id = job["id"].as_str().unwrap().to_string();
                            let attempt = job["attempt"].as_i64().unwrap();
                            let earlier = grants.iter().filter(|g| g.0 == id).count() as i64;
                            prop_assert!(attempt > earlier, "each lease increments the attempt");
                            grants.push((id, workers[i].to_string(), job["lease_token"].as_str().unwrap().to_string()));
                        }
                    }
                    Op::Beat(t) | Op::Complete(t, _) if grants.is_empty() => { let _ = t; }
                    Op::Beat(t) => {
                        let (step, worker, token) = grants[t % grants.len()].clone();
                        let current = grants.iter().rev().find(|g| g.0 == step).map(|g| g.2.clone());
                        let live = w.view.step(&step).is_some_and(|s| status_of(&s) == "running")
                            && crate::lease::deadline_us(&w.view, &w.view.step(&step).unwrap()) > w.now.0;
                        let b = body(json!({"job_id": step, "lease_token": token}));
                        let result = crate::lease::heartbeat_with(&mut w.ctx(), &worker, &b, &fake);
                        if let Ok(decision) = &result {
                            let renews = decision.leases.iter().any(|l| matches!(l, crate::engine::LeaseOp::Renew { .. }));
                            prop_assert!(!renews || (current.as_deref() == Some(token.as_str()) && live), "stale renewal");
                            prop_assert!(!touches(decision, &step));
                            w.commit(decision);
                        }
                    }
                    Op::Complete(t, ok) => {
                        let (step, worker, token) = grants[t % grants.len()].clone();
                        let current = grants.iter().rev().find(|g| g.0 == step).map(|g| g.2.clone());
                        let live = w.view.step(&step).is_some_and(|s| status_of(&s) == "running")
                            && crate::lease::deadline_us(&w.view, &w.view.step(&step).unwrap()) > w.now.0;
                        let b = body(json!({"job_id": step, "lease_token": token, "result": {"ok": ok, "summary": "r"}}));
                        let result = complete_with(&mut w.ctx(), &worker, &b, &fake);
                        if let Ok(decision) = &result {
                            if touches(decision, &step) {
                                prop_assert!(current.as_deref() == Some(token.as_str()) && live, "stale completion");
                            }
                            w.commit(decision);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn recorded_context_matches_v1() {
        let mut w = World::new();
        w.run_1();
        let metas = [
            json!({"id": "artifact-a1", "name": "session-screenshot-fixture.png", "sha256": "aa", "job_id": "job-1", "run_id": "run-1",
                "project": "demo", "suffix": ".png", "size": 3, "machine": "m", "kind": "image"}),
            json!({"id": "artifact-a2", "name": "x.txt", "sha256": "bb", "job_id": "job-1", "suffix": ".txt"}),
            json!({"id": "artifact-a3", "name": "r.json", "sha256": "cc", "job_id": "job-0", "suffix": ".json"}),
        ];
        for meta in metas {
            let id = meta["id"].as_str().unwrap().to_string();
            w.view
                .apply_events(&[fields_set(ARTIFACT_KIND, &id, body(meta), Vec::new())]);
        }
        // A URL with credentials and a query, assembled so the source holds no credential-shaped URL.
        let url = ["https:", "//u:p@h.example/x?token=1"].concat();
        let jobs = [
            json!({"id": "job-0", "run_id": "run-1", "stage": "plan", "status": "succeeded", "cycle": 0,
                "title": "Plan it", "result": {"ok": true, "summary": "planned api_key=abc", "data": {"git": "nope"}}}),
            json!({"id": "job-q", "run_id": "run-1", "stage": "test", "status": "queued", "cycle": 0, "title": "T",
                "result": {}}),
            json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "succeeded", "cycle": 1,
                "title": "x".repeat(300), "result": {"ok": true, "summary": "s".repeat(2000), "data": {
                "git": {"base_commit": "b", "head": "h", "other": "o", "x": 1},
                "commands": [{"argv": ["curl", url, 5], "returncode": 0,
                    "duration_s": 1.5, "stdout": "no"}, "bad", {"error": "e"}],
                "evidence_commands": [{"argv": "ab"}]},
                "artifacts": [{"id": "artifact-a1", "sha256": "aa"}, {"id": "artifact-a2", "sha256": "bb"},
                    {"id": "artifact-a3", "sha256": "cc"}, {"id": "artifact-a1", "sha256": "zz"}, {"id": "nope"},
                    {"sha256": "aa"}]}}),
            json!({"id": "job-big", "run_id": "run-1", "stage": "review", "status": "failed", "cycle": 1,
                "title": "big", "result": {"ok": false, "summary": "y",
                "data": {"commands": vec![json!({"argv": vec!["z".repeat(500); 30]}); 30]}}}),
        ];
        let steps: Vec<Step> = jobs.iter().map(|j| Step::from_v1(j).unwrap()).collect();
        // Captured from v1 `review_evidence.recorded_context` for the same jobs and artifact metadata.
        let expected = json!([
            {"cycle": 0, "id": "job-0", "stage": "plan", "status": "succeeded",
                "summary": "planned api_key=[redacted]", "title": "Plan it"},
            {"artifacts": [{"id": "artifact-a1", "job_id": "job-1", "machine": "m", "name": "session-screenshot-fixture.png",
                "project": "demo", "run_id": "run-1", "sha256": "aa", "size": 3, "suffix": ".png"}],
             "commands": [{"argv": ["curl", format!("https{}[redacted]@h.example/x?[redacted]", "://"), "5"], "duration_s": 1.5,
                "returncode": 0}, {"argv": [], "error": "e"}],
             "cycle": 1, "evidence_commands": [{"argv": ["a", "b"]}], "git": {"base_commit": "b", "head": "h"},
             "id": "job-1", "stage": "implement", "status": "succeeded", "summary": "s".repeat(1500),
             "title": "x".repeat(240)}
        ]);
        assert_eq!(recorded_context(&w.view, &steps), expected);
        assert_eq!(
            Wired.recorded_context(&w.view, &steps[..2]).as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn every_completion_settles_the_transcript_once() {
        let settles = |d: &Decision| {
            d.outbox
                .iter()
                .filter(|o| {
                    matches!(o, Outbound::Service { service, payload }
                    if service == crate::lease::TRANSCRIPT_SERVICE && payload["op"] == "settle"
                    && payload["job_id"] == "job-1")
                })
                .count()
        };
        let fake = Fake::default();
        let mut w = world();
        let d = finish(&mut w, &done(json!({"ok": true, "summary": "done"})), &fake).unwrap();
        assert_eq!(settles(&d), 1);
        // The early return of a run that finished meanwhile carries it too.
        let mut w = world();
        let mut run = w.view.run("run-1").unwrap().to_v1();
        run["status"] = json!("cancelled");
        w.put_run(run);
        let d = finish(&mut w, &done(json!({"ok": false, "summary": "no"})), &fake).unwrap();
        assert_eq!(settles(&d), 1);
        // An idempotent replay settles nothing again.
        let d = finish(&mut w, &done(json!({"ok": false, "summary": "no"})), &fake).unwrap();
        assert_eq!(settles(&d), 0);
    }

    #[test]
    fn the_artifact_facts_are_computed_never_taken_from_the_worker() {
        let request = body(
            json!({"job_id": "job-1", "lease_token": "tok-1", "name": "a.txt", "data": "aGk=",
            "data_facts": {"decoded": true, "size": 1, "sha256": "forged", "head": "", "nul": false}}),
        );
        let built = artifact_body(&request, Some(b"hi"));
        assert!(built.get("data").is_none());
        assert_eq!(built["data_facts"]["sha256"], sha256_hex(b"hi"));
        assert_eq!(built["data_facts"]["size"], 2);
        let mut w = world();
        let d = upload_artifact(&mut w.ctx(), "worker-1", &built).unwrap();
        let Reply::V1(meta) = &d.reply else { panic!() };
        assert_eq!(meta["sha256"], sha256_hex(b"hi"));
        // A body forwarded as the worker sent it is refused, whatever facts it claims.
        assert_eq!(
            upload_artifact(&mut w.ctx(), "worker-1", &request),
            Err(Rejection::BadRequest("Invalid artifact encoding".into()))
        );
    }

    #[test]
    fn an_old_holder_completing_after_re_dispatch_is_refused_and_changes_nothing() {
        // tests/test_failover.py:31-44: expiry moves the step to another worker and fences the old lease.
        let mut w = World::new();
        w.run_1();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "test",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": null,
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
        );
        let fake = Fake::default();
        let grant = |w: &mut World, worker: &str| {
            let d = crate::claim::claim_with(&mut w.ctx(), worker, false, None, &fake).unwrap();
            w.commit(&d);
            match d.reply {
                Reply::Claim { job: Some(job) } => job,
                other => panic!("{other:?}"),
            }
        };
        let old = grant(&mut w, "worker-1");
        w.advance(91.0);
        w.put_worker("worker-2");
        let new = grant(&mut w, "worker-2");
        assert_eq!(new["id"], old["id"]);
        assert_eq!(new["attempt"], 2);
        assert_ne!(new["lease_token"], old["lease_token"]);
        let before_run = w.view.run("run-1").unwrap();
        let before_step = w.view.step("job-1").unwrap();
        let late = body(json!({"job_id": "job-1", "lease_token": old["lease_token"],
            "result": {"ok": false, "summary": "Late old outcome"}}));
        let refused = complete_with(&mut w.ctx(), "worker-1", &late, &fake);
        assert!(matches!(refused, Err(Rejection::Forbidden(_))), "{refused:?}");
        assert_eq!(w.view.run("run-1").unwrap(), before_run);
        assert_eq!(w.view.step("job-1").unwrap(), before_step);
    }

    #[test]
    fn a_command_needing_a_decision_parks_the_run_and_its_approval_retries_the_step_with_the_grant() {
        use kordlet_types::events::approval::{ApprovalDecided, ApprovalEvent};
        use kordlet_types::{Envelope, Event, Flag, Flags, NewEvent, TsUs};
        // Flag off: the completion advances as in v1, whatever the result says.
        let mut w = world();
        let fake = Fake::default();
        let asks = json!({"ok": true, "summary": "done", "data": {"permission_decisions": ["git push origin main", "git push origin main"]}});
        finish(&mut w, &done(asks.clone()), &fake).unwrap();
        assert!(fake.called("advance:job-1"));
        // Flag on: the run parks on one approval, the step is blocked, the pipeline does not move on.
        let mut w = world();
        w.flags = Flags::from_iter([Flag::RoutedPermissionPrompts]);
        let fake = Fake::default();
        finish(&mut w, &done(asks), &fake).unwrap();
        assert!(!fake.called("advance:job-1"));
        assert_eq!(w.view.step("job-1").unwrap().to_v1()["status"], "blocked");
        assert_eq!(w.view.run("run-1").unwrap().to_v1()["status"], "parked");
        let pending = crate::command::approval::pending(&w.view);
        assert_eq!(pending.len(), 1, "one approval per distinct command");
        assert_eq!(pending[0].doc["tier"], "T2");
        assert_eq!(
            pending[0].doc["payload"]["params"]["argv"],
            json!(["git", "push", "origin", "main"])
        );
        let waits = crate::wait::open_approval_waits(&w.view, "run-1");
        assert_eq!(waits.len(), 1);
        assert!(
            crate::wait::due(&w.view, TsUs(w.now.0 + 30 * 86_400 * 1_000_000)).is_empty(),
            "no timer clears it"
        );
        // The owner accepts: the reaction clears the wait, which retries the step.
        let id = pending[0].id.clone();
        let decided = ApprovalDecided {
            id: id.clone(),
            accepted: true,
            channel: "web".into(),
            by: "owner".into(),
            assertion: false,
            at_us: w.now.0,
        };
        w.view.apply_events(&[NewEvent {
            stream: format!("approval:{id}"),
            event: Event::Approval(ApprovalEvent::Decided(decided)),
            actor: "owner".into(),
            cause: None,
            corr: None,
        }]);
        let envelope = Envelope {
            seq: 1,
            v1_cursor: None,
            id: "e1".into(),
            ts: w.now,
            stream: format!("approval:{id}"),
            stream_rev: 2,
            kind: "approval.decided".into(),
            ver: 1,
            actor: "owner".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"id": id, "accepted": true}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        let config = w.config.clone();
        let flags = w.flags.clone();
        let subs = crate::command::approval::react(&w.view, std::slice::from_ref(&envelope), w.now, &flags, &config);
        assert_eq!(subs.len(), 1);
        let decision = crate::engine::decide(&mut w.ctx(), subs[0].clone()).unwrap();
        w.commit(&decision);
        assert_eq!(
            w.view.step("job-1").unwrap().to_v1()["status"],
            "queued",
            "the step is retried"
        );
        assert_ne!(w.view.run("run-1").unwrap().to_v1()["status"], "parked");
        // The next session of this run gets exactly that command as granted; another run or project gets nothing.
        let decisions = vec![vec!["git".to_string(), "push".into()]];
        let granted = |w: &World, project: &str, run: &str| {
            crate::command::approval::granted_commands(&w.view, project, run, &decisions, w.now)
        };
        assert_eq!(
            granted(&w, "demo", "run-1"),
            vec![vec!["git".to_string(), "push".into(), "origin".into(), "main".into()]]
        );
        assert!(granted(&w, "other", "run-1").is_empty());
        assert!(
            granted(&w, "demo", "run-2").is_empty(),
            "a grant is for the run that asked"
        );
        assert!(
            crate::command::approval::granted_commands(&w.view, "demo", "run-1", &[], w.now).is_empty(),
            "only a command a decision class names"
        );
    }

    #[test]
    fn a_declined_permission_turns_the_wait_into_a_stop_and_a_step_asking_too_often_stops() {
        use kordlet_types::events::approval::{ApprovalDecided, ApprovalEvent};
        use kordlet_types::{Envelope, Event, Flag, Flags, NewEvent};
        let mut w = world();
        w.flags = Flags::from_iter([Flag::RoutedPermissionPrompts]);
        let fake = Fake::default();
        let asks = json!({"ok": true, "summary": "done", "data": {"permission_decisions": ["git push origin main"]}});
        finish(&mut w, &done(asks), &fake).unwrap();
        let id = crate::command::approval::pending(&w.view)[0].id.clone();
        let decided = ApprovalDecided {
            id: id.clone(),
            accepted: false,
            channel: "web".into(),
            by: "owner".into(),
            assertion: false,
            at_us: w.now.0,
        };
        w.view.apply_events(&[NewEvent {
            stream: format!("approval:{id}"),
            event: Event::Approval(ApprovalEvent::Decided(decided)),
            actor: "owner".into(),
            cause: None,
            corr: None,
        }]);
        let envelope = Envelope {
            seq: 1,
            v1_cursor: None,
            id: "e1".into(),
            ts: w.now,
            stream: format!("approval:{id}"),
            stream_rev: 2,
            kind: "approval.decided".into(),
            ver: 1,
            actor: "owner".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"id": id, "accepted": false}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        let (config, flags) = (w.config.clone(), w.flags.clone());
        let subs = crate::command::approval::react(&w.view, std::slice::from_ref(&envelope), w.now, &flags, &config);
        assert!(
            matches!(&subs[..], [s] if matches!(s.command, crate::engine::Command::Wait(crate::wait::Cmd::ToStop { .. })))
        );
        let decision = crate::engine::decide(&mut w.ctx(), subs[0].clone()).unwrap();
        w.commit(&decision);
        assert!(crate::wait::open_approval_waits(&w.view, "run-1").is_empty());
        let stop = w
            .view
            .query(
                crate::entities::wait::RUN_INDEX,
                &[kordlet_types::IndexArg::from("run-1")],
            )
            .into_iter()
            .find(|d| d.doc["status"] == "open")
            .expect("an owner stop replaces the wait");
        assert_eq!(
            stop.doc["stop"]["primary"]["id"], "retry",
            "the owner can retry or cancel"
        );
        // Asking again and again: after the third round the step stops instead of opening more approvals.
        let mut ctx = w.ctx();
        let events = crate::command::approval::request_permissions(
            &mut ctx,
            "run-1",
            "demo",
            "job-1",
            crate::command::approval::MAX_PERMISSION_ROUNDS + 1,
            &["git push origin main".to_string()],
        );
        assert!(
            events.iter().all(|e| !e.stream.starts_with("approval:")),
            "no fourth round of approvals"
        );
    }

    fn session_evidence(w: &mut World, count: usize) -> Value {
        let mut receipts = Vec::new();
        let mut artifacts = Vec::new();
        for i in 0..count {
            // Repeated identical pixels still have different session times and receipts.
            let digest = format!("{:064x}", i / 2);
            let id = format!("artifact-session-{i:032x}");
            let meta = json!({"id":id,"name":format!("session-screenshot-{i:012}.png"),"sha256":digest,
                "job_id":"job-1","run_id":"run-1","project":"demo","suffix":".png","size":100});
            w.view
                .apply_events(&[fields_set(ARTIFACT_KIND, &id, body(meta.clone()), Vec::new())]);
            artifacts.push(meta);
            let mut receipt = kordlet_types::receipt::EvidenceReceipt {
                id: String::new(),
                kind: "screenshot".into(),
                schema_ver: 1,
                subject: "job-1".into(),
                target: None,
                inputs: Vec::new(),
                observed: json!({"source":"agent_session","label":"live_capture","tool":"browser",
                    "requested_level":"browser","sequence":i,"file":format!("session-screenshot-{i:012}.png")}),
                artifacts: vec![digest],
                status: "captured".into(),
                not_established: "Advisory agent session image".into(),
                scope: body(json!({"commit":"a".repeat(40),"attempt":1})),
                produced_by: Map::new(),
                at_us: i as i64,
                signature: None,
            };
            receipt.id = receipt.content_id();
            receipts.push(serde_json::to_value(receipt).unwrap());
        }
        json!({"ok":true,"summary":"done","artifacts":artifacts,"data":{"git":{"head":"a".repeat(40)},
            "session_screenshots":{"seen":50,"kept":count,"skipped":50-count,"receipts":receipts}}})
    }

    #[test]
    fn session_review_context_keeps_all_twenty_four_receipts_and_counts_in_time_order() {
        let mut w = world();
        let result = session_evidence(&mut w, 24);
        let step = Step::from_v1(
            &json!({"id":"job-1","run_id":"run-1","project":"demo","stage":"implement","attempt":1,"computer_use_request":{"level":"browser"},"status":"succeeded","result":result}),
        )
        .unwrap();
        let context = recorded_context(&w.view, &[step]);
        let item = &context[0];
        assert_eq!(item["artifacts"].as_array().unwrap().len(), 24);
        assert_eq!(item["session_screenshots"]["seen"], 50);
        assert_eq!(item["session_screenshots"]["receipts"].as_array().unwrap().len(), 24);
        assert_eq!(item["artifacts"][23]["source"], "agent_session");
        assert_eq!(item["session_screenshots"]["receipts"][23]["at_us"], 23);
        assert!(crate::pipeline::REVIEW_PROMPT_HEAD.contains("not an independent capture"));
    }

    #[test]
    fn session_receipts_are_stale_after_a_head_change_and_altered_receipts_are_not_inputs() {
        let mut w = world();
        let mut result = session_evidence(&mut w, 1);
        for altered in [false, true] {
            if altered {
                result["data"]["git"]["head"] = json!("a".repeat(40));
                result["data"]["session_screenshots"]["receipts"][0]["observed"]["tool"] = json!("changed");
            } else {
                result["data"]["git"]["head"] = json!("b".repeat(40));
            }
            let step = Step::from_v1(
                &json!({"id":"job-1","run_id":"run-1","project":"demo","stage":"implement","attempt":1,"computer_use_request":{"level":"browser"},"status":"succeeded","result":result}),
            )
            .unwrap();
            let context = recorded_context(&w.view, &[step]);
            assert!(context[0].get("artifacts").is_none());
            assert!(
                context[0]["session_screenshots"]["receipts"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn stopped_session_attempts_remain_in_review_context() {
        let mut w = world();
        let result = session_evidence(&mut w, 1);
        let step = Step::from_v1(
            &json!({"id":"job-1","run_id":"run-1","project":"demo","stage":"implement","attempt":1,"computer_use_request":{"level":"browser"},"status":"queued","result":result,
            "attempt_history":[{"attempt":1,"reason":"screen_unavailable","result":result}]}),
        )
        .unwrap();
        let context = recorded_context(&w.view, &[step]);
        assert_eq!(context.as_array().unwrap().len(), 1);
        assert_eq!(context[0]["status"], "cancelled");
        assert_eq!(context[0]["artifacts"][0]["source"], "agent_session");
    }

    #[test]
    fn cancelled_attempt_keeps_session_evidence_and_only_its_fenced_session_uploads() {
        for count in [0, 1] {
            let mut w = world();
            let result = session_evidence(&mut w, count);
            let mut step = w.view.step("job-1").unwrap();
            step.status.set(crate::entities::step::StepStatus::Cancelled);
            step.ext.insert("computer_use".into(), json!(true));
            step.ext
                .insert("computer_use_request".into(), json!({"level":"browser"}));
            w.view.put(&step);
            let request =
                body(json!({"job_id":"job-1","lease_token":"tok-1","name":"session-screenshot-000000000001.png"}));
            assert!(check_artifact_lease(&w.view, "worker-1", &request, w.now).is_ok());
            assert!(check_artifact_lease(&w.view, "worker-2", &request, w.now).is_err());
            assert!(
                check_artifact_lease(
                    &w.view,
                    "worker-1",
                    &request,
                    kordlet_types::time::TsUs(w.now.0 + 86_400_000_000)
                )
                .is_err()
            );
            let mut other = request.clone();
            other.insert("name".into(), json!("other.png"));
            assert!(check_artifact_lease(&w.view, "worker-1", &other, w.now).is_err());
            other = request.clone();
            other.insert("data_facts".into(), json!({"size":8 * 1024 * 1024 + 1}));
            assert!(check_artifact_lease(&w.view, "worker-1", &other, w.now).is_err());
            finish(&mut w, &done(result), &Fake::default()).unwrap();
            let kept = w.view.step("job-1").unwrap().to_v1();
            assert_eq!(kept["status"], "cancelled");
            assert_eq!(kept["result"]["data"]["session_screenshots"]["kept"], count);
            assert_eq!(kept["result"]["data"]["session_screenshots"]["seen"], 50);
            assert_eq!(kept["result"]["data"]["session_screenshots"]["skipped"], 50 - count);
            if count > 0 {
                assert_eq!(kept["result"]["artifacts"][0]["source"], "agent_session");
            }
            assert!(
                check_artifact_lease(&w.view, "worker-1", &request, w.now).is_err(),
                "finalization closes uploads"
            );
        }
    }

    #[test]
    fn a_cancelled_attempt_keeps_the_validated_kind_and_mime_of_its_session_images() {
        let mut w = world();
        let result = session_evidence(&mut w, 3);
        // As an upload stores them; the second image's metadata carries a type no upload of a PNG stores.
        for (i, mime) in [(0, "image/png"), (1, "text/html"), (2, "image/png")] {
            let id = format!("artifact-session-{i:032x}");
            w.view.apply_events(&[fields_set(
                ARTIFACT_KIND,
                &id,
                body(json!({"kind": "image", "mime": mime})),
                Vec::new(),
            )]);
        }
        let mut step = w.view.step("job-1").unwrap();
        step.status.set(crate::entities::step::StepStatus::Cancelled);
        step.ext.insert("computer_use".into(), json!(true));
        step.ext
            .insert("computer_use_request".into(), json!({"level":"browser"}));
        w.view.put(&step);
        let before = Step::from_v1(
            &json!({"id":"job-1","run_id":"run-1","project":"demo","stage":"implement","attempt":1,
                "computer_use_request":{"level":"browser"},"status":"succeeded","result":result.clone()}),
        )
        .unwrap();
        let context = recorded_context(&w.view, &[before]);
        finish(&mut w, &done(result), &Fake::default()).unwrap();
        let kept = w.view.step("job-1").unwrap().to_v1();
        let artifacts = kept["result"]["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), 3);
        assert_eq!(kept["result"]["data"]["session_screenshots"]["kept"], 3);
        for i in [0, 2] {
            assert_eq!(artifacts[i]["kind"], "image");
            assert_eq!(artifacts[i]["mime"], "image/png");
            assert_eq!(artifacts[i]["source"], "agent_session");
        }
        assert!(artifacts[1].get("kind").is_none() && artifacts[1].get("mime").is_none());
        // The review context keeps v1's artifact fields only.
        assert!(
            context[0]["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a.get("kind").is_none())
        );
    }

    #[test]
    fn a_computer_use_implementation_with_no_session_images_still_passes_evidence_checks() {
        let w = world();
        let step = Step::from_v1(
            &json!({"id":"job-1","run_id":"run-1","project":"demo","stage":"implement","computer_use":true}),
        )
        .unwrap();
        let result = body(
            json!({"ok":true,"summary":"done","data":{"session_screenshots":{"seen":0,"kept":0,"skipped":0,"receipts":[]}}}),
        );
        assert!(crate::pipeline::check_evidence(&w.view, &w.config, &step, &result, w.now).is_ok());
    }
}
