//! Operator actions: retry, repair, cancel, pause (`controller.py:2125-2553`).
//!
//! `retry_step` is v1's `_retry`: the attempt is recorded in `attempt_history`, the step goes back to `queued` with
//! no worker and no lease, a timed-out agent gets twice the time (capped at 14,400 s), and an automatic retry may
//! move to another allowed harness that an eligible worker offers. `retry` and `repair` are the owner's explicit
//! actions, each with a durable receipt (a setting keyed by the hashed idempotency key), so a lost response is safe
//! to repeat. `retry_advice` is what the run and step shapes show as `retry`.

use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, IndexSpec, LeaseState, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, on_top};
use crate::entities::card::Card;
use crate::entities::message::Message;
use crate::entities::node::Node;
use crate::entities::project::Project;
use crate::entities::run::{self, BlockCause, Run, RunStatus};
use crate::entities::step::{self, Step};
use crate::entities::worker::Worker;
use crate::pipeline::{
    self, ARTIFACT_KIND, MAX_ARTIFACT, Row, event, finish, g, gv, int_or, lane_state, obj_at, on_top_mut, put_card,
    py_eq, raw_card, set_setting, text, v1_now, v1_time, work_block_reason,
};
use crate::plan::{self, py};
use crate::reply::Reply;
use crate::sched::eligible::{Eligibility, eligible};
use crate::view::View;

/// v1's `REPAIR_CYCLE_CEILING`: no run repairs past cycle 10.
pub const REPAIR_CYCLE_CEILING: i64 = 10;
/// An owner repairs one failure origin at most this many times (`controller.py:2297`).
pub const OWNER_REPAIRS_PER_ORIGIN: i64 = 3;
/// The prompt budget of an owner repair (`controller.py:2321`).
pub const OWNER_REPAIR_PROMPT_BUDGET: usize = 29_500;
/// The failure evidence in an owner repair prompt is clipped to this many characters (`controller.py:2325`).
pub const OWNER_REPAIR_EVIDENCE_LIMIT: usize = 8_000;
/// Owner repair instructions have at most this many characters (`controller.py:2214`).
pub const OWNER_REPAIR_INSTRUCTIONS_LIMIT: usize = 12_000;
/// A retried timeout doubles, capped at this many seconds (`controller.py:2472`).
pub const RETRY_TIMEOUT_CAP_S: i64 = 14_400;
/// Retries of a stage step stop at this attempt (`controller.py:2152`); the owner's explicit retry may use it.
pub const STAGE_RETRY_LIMIT: i64 = 3;
/// Retries of an evidence-only answer stop at this attempt (`controller.py:2149`).
pub const ANSWER_RETRY_LIMIT: i64 = 5;

const FAILED: [&str; 3] = ["failed", "lost", "blocked"];

fn conflict(text: &str) -> Rejection {
    Rejection::Conflict(text.to_string())
}

fn bad(text: &str) -> Rejection {
    Rejection::BadRequest(text.to_string())
}

fn status_in(job: &Map<String, Value>, set: &[&str]) -> bool {
    set.contains(&text(g(job, "status")))
}

fn rows_of(view: &dyn View, run_id: &str) -> Vec<Map<String, Value>> {
    view.steps_of_run(run_id)
        .iter()
        .filter_map(|s| s.to_v1().as_object().cloned())
        .collect()
}

fn cycle_eq(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    py_eq(a.get("cycle").unwrap_or(&json!(0)), b.get("cycle").unwrap_or(&json!(0)))
}

/// v1 `_retry` (`controller.py:2450-2504`).
pub fn retry_step(ctx: &mut Ctx<'_>, run: &Run, step: &Step, reason: &str) -> Vec<NewEvent> {
    try_retry_step(ctx, run, step, reason, false).unwrap_or_default()
}

/// [`retry_step`] with v1's `preserve_harness`, and the error v1 raises when the project is no longer enrolled.
pub fn try_retry_step(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    reason: &str,
    preserve_harness: bool,
) -> Result<Vec<NewEvent>, Rejection> {
    let mut out = Vec::new();
    let mut run = Row::of_run(run);
    let mut job = Row::of_step(step);
    retry_rows(ctx, &mut out, &mut run, &mut job, reason, preserve_harness)?;
    Ok(out)
}

/// The harnesses a retry may fail over to, when the project allows them: v1's, oh-my-pi (`omp`), Paseo (`paseo`) and
/// Kordlet's API tool loop (`api-loop`).
pub const RETRY_HARNESSES: [&str; 5] = ["codex", "claude", "omp", "paseo", "api-loop"];

/// `_retry` on a run and a step that are being changed.
///
/// Known parity gaps, pending seams outside this package: v1 `_retry` also calls `settle_transcript(job)`
/// (`live.py:147`, which marks the previous attempt's unfinished tool calls as stopped) and, for
/// `kind == "session_history"` runs, `session_history.refresh_question_reference(run, job)`
/// (`session_history.py:360`). Neither has an `Outbound`, a command or a pure seam in the base, so this port
/// does not perform them yet; the integration adds a transcript-settle outbound and a P1-10
/// `session_history::refresh_question_reference` call here.
pub fn retry_rows(
    ctx: &mut Ctx<'_>,
    out: &mut Vec<NewEvent>,
    run: &mut Row,
    job: &mut Row,
    reason: &str,
    preserve_harness: bool,
) -> Result<(), Rejection> {
    // `RoleRouting`: the attempt being retried (failed, or fenced when its lease expired) records its outcome first.
    out.extend(crate::routing_policy::outcome_event_doc(
        ctx,
        job.id(),
        &Value::Object(job.cur.clone()),
    ));
    let blocked = on_top(ctx, out, |ctx| {
        work_block_reason(ctx.view, ctx.config, &run.cur, ctx.now)
    });
    if let Some(blocked) = blocked {
        job.set("status", json!("blocked"));
        job.put(out);
        if job.str("stage") != "answer" {
            finish(
                ctx,
                out,
                run,
                RunStatus::Blocked,
                &blocked,
                Some(BlockCause::WorkBlocked),
            );
        }
        return Ok(());
    }
    if reason == "operator_retry" {
        let snapshot = out.clone();
        on_top(ctx, &snapshot, |ctx| {
            clear_owner_recovery(ctx.view, out, run, job, true)
        });
    }
    let prior = job.get("result").as_object().cloned().unwrap_or_default();
    // A step that failed on a sandbox or ran under a stricter mode than full access never moves onto omp or Paseo,
    // which run with their worker's own settings rather than the owner's profile.
    let keeps_limits = crate::exec_settings::keeps_owner_limits(&Value::Object(job.cur.clone()));
    let summary = match prior.get("summary") {
        Some(Value::String(s)) => py::clip(s, 4000).to_string(),
        _ => String::new(),
    };
    let data = prior
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut previous = Map::new();
    previous.insert("worker_id".into(), job.get("worker_id").clone());
    previous.insert("machine".into(), job.get("machine").clone());
    previous.insert("harness".into(), job.get("harness").clone());
    previous.insert("attempt".into(), job.get("attempt").clone());
    previous.insert("reason".into(), json!(reason));
    previous.insert("summary".into(), json!(summary));
    previous.insert("session_id".into(), g(&prior, "session_id").clone());
    previous.insert("checkpoint".into(), data.get("git").cloned().unwrap_or(json!({})));
    previous.insert("result".into(), Value::Object(prior.clone()));
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    history.push(Value::Object(previous.clone()));
    job.set("attempt_history", Value::Array(history));
    job.pop("result_hash");
    let stage = job.str("stage").to_string();
    if g(&prior, "error") == &json!("timeout") && matches!(stage.as_str(), "plan" | "implement" | "review") {
        let mut limits = job.get("limits").as_object().cloned().unwrap_or_default();
        let current = pipeline::py_int(limits.get("timeout_s").unwrap_or(&json!(1800)), "timeout_s")?;
        limits.insert(
            "timeout_s".into(),
            json!((current.max(30) * 2).min(RETRY_TIMEOUT_CAP_S)),
        );
        job.set("limits", Value::Object(limits));
    }
    // A deploy read back with a health-only check (`EffectReconcile`) is retried as the deploy it is: the check's marker
    // and node pin go, the step's own requirements come back, and the node that only checked health failed nothing.
    let health_check = match job.pop(kordlet_types::events::effect::HEALTH_CHECK_KEY) {
        Some(Value::Object(check)) => {
            match check.get("requirements_before") {
                Some(before) if !before.is_null() => job.set("requirements", before.clone()),
                _ => {
                    job.pop("requirements");
                }
            }
            true
        }
        _ => false,
    };
    let mut failed: Vec<String> = job
        .get("failed_workers")
        .as_array()
        .map(|w| w.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if let Some(worker) = job.get("worker_id").as_str().filter(|w| !w.is_empty() && !health_check) {
        failed.push(worker.to_string());
    }
    failed.retain(|w| !w.is_empty());
    failed.sort();
    failed.dedup();
    job.set("failed_workers", json!(failed));
    let evidence = job.truthy("evidence_only");
    let snapshot = out.clone();
    let chosen = on_top(ctx, &snapshot, |ctx| -> Result<Option<String>, Rejection> {
        let project = if evidence {
            pipeline::project_or_empty(ctx.view, ctx.config, run.str("project"))
        } else {
            pipeline::project_policy(ctx.view, ctx.config, run.str("project"))?
        };
        let permitted = plan::allowed_harnesses(&project);
        let failover: Vec<String> = match project.get("failover_harnesses") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => permitted.clone(),
        };
        let harness = job.str("harness").to_string();
        // COMPUTER-USE-REQUEST-01: a step that asks for computer use moves only onto an agent that a machine has
        // checked at the requested level (never Paseo). Its own agent stays listed, so it can still move away from it.
        let workers: Vec<Value> = ctx.view.workers().iter().map(|w| w.to_v1()).collect();
        let workers: Vec<&Value> = workers.iter().collect();
        let doc = Value::Object(job.cur.clone());
        let allowed: Vec<String> = failover
            .into_iter()
            .filter(|h| permitted.contains(h) && RETRY_HARNESSES.contains(&h.as_str()))
            .filter(|h| !(keeps_limits && *h != harness && crate::exec_settings::UNPROFILED.contains(&h.as_str())))
            .filter(|h| {
                *h == harness || crate::sched::fallback::computer_use_somewhere(ctx.view, &doc, h, &workers, ctx.now)
            })
            .collect();
        if preserve_harness
            || harness.is_empty()
            || !allowed.contains(&harness)
            || owner_chose_harness(ctx.view, &run.cur, &job.cur)
        {
            return Ok(None);
        }
        let mut probe = job.cur.clone();
        probe.insert("harness".into(), Value::Null);
        probe.insert("failed_workers".into(), json!([]));
        let probe = Step::from_v1(&Value::Object(probe)).unwrap_or_default();
        let capacity_blind = WithoutRunning(ctx.view);
        let matching: Vec<Map<String, Value>> = ctx
            .view
            .workers()
            .iter()
            .filter(|w| {
                matches!(
                    eligible(&capacity_blind, &probe, w, ctx.config, ctx.now),
                    Eligibility::Eligible { .. }
                )
            })
            .filter_map(|w| w.to_v1().as_object().cloned())
            .collect();
        // COMPUTER-USE-REQUEST-01: for a step that asks for computer use, a machine offers only the agents it covers at
        // the requested level, so the move goes to an agent one of the machines that may take the step covers.
        let matching: Vec<Map<String, Value>> = if kordlet_types::link::ComputerUseRequest::of_step(&doc).is_some() {
            matching
                .into_iter()
                .map(|mut w| {
                    let me = Value::Object(w.clone());
                    let covered: Vec<Value> = g(&w, "harnesses")
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|h| {
                            h.as_str().is_some_and(|h| {
                                crate::sched::fallback::computer_use_somewhere(ctx.view, &doc, h, &[&me], ctx.now)
                            })
                        })
                        .cloned()
                        .collect();
                    w.insert("harnesses".into(), Value::Array(covered));
                    w
                })
                .collect()
        } else {
            matching
        };
        let mut alternatives: Vec<String> = allowed.iter().filter(|h| **h != harness).cloned().collect();
        alternatives.push(harness);
        Ok(failover_harness(&alternatives, &matching, &failed, evidence))
    })?;
    if let Some(chosen) = chosen {
        job.set("harness", json!(chosen));
    }
    requeue(job);
    job.pop("dispatch_blocked");
    job.pop("dispatch_reason");
    job.pop("dispatch_message");
    job.pop("started_at");
    job.pop("completed_at");
    job.pop("routing_pending");
    job.put(out);
    if stage != "answer" {
        run.set("summary", json!(format!("Resuming {stage} on another eligible worker")));
        run.set("updated_at", json!(v1_now(ctx.now)));
        run.put(out);
    }
    event(
        out,
        "job.failover_queued",
        json!({"job_id": job.id(), "previous": previous, "next_harness": job.get("harness")}),
        Some(run.id()),
    );
    Ok(())
}

/// v1's `job.update(status="queued", worker_id=None, lease_token=None, lease_until=None, routing={})`. The token's
/// hash goes with the token, so the old lease authorises nothing on the requeued step.
pub(crate) fn requeue(job: &mut Row) {
    job.set("status", json!("queued"));
    job.set("worker_id", Value::Null);
    job.set("lease_token", Value::Null);
    if job.cur.contains_key("lease_token_sha256") {
        job.set("lease_token_sha256", Value::Null);
    }
    job.set("lease_until", Value::Null);
    job.set("routing", json!({}));
}

/// The harness a retry moves to (`controller.py:2489-2495`): the first alternative that a matching worker offers,
/// trying the workers this step has not failed on first. `matching` are the eligible workers' documents.
pub fn failover_harness(
    alternatives: &[String],
    matching: &[Map<String, Value>],
    failed_workers: &[String],
    evidence_only: bool,
) -> Option<String> {
    let fresh: Vec<&Map<String, Value>> = matching
        .iter()
        .filter(|w| !failed_workers.iter().any(|f| g(w, "id") == &json!(f)))
        .collect();
    let all: Vec<&Map<String, Value>> = matching.iter().collect();
    let key = if evidence_only {
        "evidence_harnesses"
    } else {
        "harnesses"
    };
    for pool in [fresh, all] {
        let offered = |h: &String| {
            pool.iter()
                .any(|w| g(w, key).as_array().is_some_and(|hs| hs.contains(&json!(h))))
        };
        if let Some(selected) = alternatives.iter().find(|h| offered(h)) {
            return Some(selected.clone());
        }
    }
    None
}

/// v1 `_owner_chose_harness` (`controller.py:996-1004`): a lane step of a card whose agent the owner picked keeps
/// its harness (reviews, answers and tests may still switch).
pub fn owner_chose_harness(view: &dyn View, run: &Map<String, Value>, job: &Map<String, Value>) -> bool {
    if py::truthy(g(job, crate::sched::fallback::OWNER_HARNESS)) {
        return true;
    }
    if g(run, "execution_mode") != &json!("lane")
        || !py::truthy(g(run, "card_id"))
        || matches!(text(g(job, "stage")), "review" | "answer" | "test")
    {
        return false;
    }
    raw_card(view, text(g(run, "card_id"))).is_some_and(|card| py::truthy(g(&card, "assignment_explicit")))
}

/// v1 `_clear_owner_recovery` (`controller.py:2192-2202`): supersede only this failure's automatic notice.
pub fn clear_owner_recovery(view: &dyn View, out: &mut Vec<NewEvent>, run: &mut Row, job: &mut Row, retry: bool) {
    if gv(run.get("recovery"), "job_id") == &json!(job.id()) {
        run.pop("recovery");
        run.put(out);
    }
    let key = format!("recovery:{}", run.id());
    if let Some(Value::Object(mut state)) = view.setting(&key)
        && let Some(Value::Object(waiting)) = state.get_mut("waiting")
        && waiting.remove(job.id()).is_some_and(|v| !v.is_null())
    {
        set_setting(out, &key, Value::Object(state));
    }
    if retry {
        for field in [
            "recovery_failure_id",
            "recovery_action",
            "recovery_target",
            "recovery_not_before",
            "recovery_queue_since",
        ] {
            job.pop(field);
        }
    }
}

/// v1 `_retry_waits_for` (`controller.py:2165-2174`): the steps a retry must wait for. Unstarted steps of a
/// stopped task never run on their own, and other implementation steps may keep running beside a retried one.
pub fn retry_waits_for<'j>(
    run: &Map<String, Value>,
    job: &Map<String, Value>,
    jobs: &'j [Map<String, Value>],
) -> Vec<&'j Map<String, Value>> {
    let sibling = |item: &Map<String, Value>| {
        g(job, "stage") == &json!("implement") && g(item, "stage") == &json!("implement") && cycle_eq(item, run)
    };
    let stopped = run::is_terminal_text(g(run, "status").as_str());
    jobs.iter()
        .filter(|item| g(item, "id") != g(job, "id"))
        .filter(|item| {
            (g(item, "status") == &json!("running") && !sibling(item))
                || (g(item, "status") == &json!("queued")
                    && !(sibling(item) && stopped && !py::truthy(g(item, "attempt"))))
        })
        .collect()
}

/// v1 `_retry_group` (`controller.py:2176-2184`): the failed step plus the current cycle's other failed
/// implementation steps, retried together; empty when they cannot be.
pub fn retry_group(
    run: &Map<String, Value>,
    job: &Map<String, Value>,
    jobs: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let others: Vec<Map<String, Value>> = jobs
        .iter()
        .filter(|item| {
            g(item, "id") != g(job, "id")
                && cycle_eq(item, run)
                && g(item, "stage") == &json!("implement")
                && status_in(item, &FAILED)
        })
        .cloned()
        .collect();
    if !others.is_empty() && g(job, "stage") != &json!("implement") {
        return Vec::new();
    }
    let mut group = vec![job.clone()];
    group.extend(others);
    group
}

/// The claims of a step that were given back before anything ran and so spend no attempt: a requeue after an
/// execution-settings flip, a busy screen, or a computer-use request that could not be settled yet (an app waiting for
/// the owner); and an attempt the owner restarted on the current settings, whose work was kept (RESTART-STEP-01). Each
/// keeps its number (numbers are never reused), so the attempt limit counts the others only. An entry that stands for
/// several identical requeues says how many more in `repeats`.
pub fn free_requeues(job: &Map<String, Value>) -> i64 {
    use crate::command::system::{COMPUTER_USE_UNSETTLED, SCREEN_UNAVAILABLE};
    let free = [
        crate::failure_routing::REQUEUED_AFTER_FLIP,
        SCREEN_UNAVAILABLE,
        COMPUTER_USE_UNSETTLED,
        crate::failure_routing::OWNER_RESTART,
    ];
    g(job, "attempt_history")
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry
                .get("reason")
                .and_then(Value::as_str)
                .is_some_and(|r| free.contains(&r))
        })
        .map(|entry| 1 + entry.get("repeats").and_then(Value::as_i64).unwrap_or(0).max(0))
        .sum()
}

/// v1 `_retry_blocker` (`controller.py:2186-2192`). The attempts counted are the step's claims but its
/// [`free_requeues`].
pub fn retry_blocker(job: &Map<String, Value>, jobs: &[Map<String, Value>], limit: i64) -> Option<&'static str> {
    let attempt = (int_or(job, "attempt", 0) - free_requeues(job)).max(0);
    let unstarted_dispatch = attempt == 0 && g(job, "dispatch_blocked") == &Value::Bool(true);
    if !(unstarted_dispatch || (1..limit).contains(&attempt)) {
        return Some("Attempt limit reached; create a follow-up task");
    }
    let deps = g(job, "depends_on").as_array().cloned().unwrap_or_default();
    let unmet = deps.iter().any(|dep| {
        jobs.iter()
            .find(|j| g(j, "id") == dep)
            .is_none_or(|j| g(j, "status") != &json!("succeeded"))
    });
    unmet.then_some("Successful prerequisite checkpoints are required")
}

/// v1 `retry_advice` (`controller.py:2125-2163`), which the v1 run and job shapes carry as `retry`.
pub fn retry_advice(view: &dyn View, config: &Config, run: &Run, step: Option<&Step>, now: TsUs) -> Value {
    let run = run.to_v1().as_object().cloned().unwrap_or_default();
    let job = step.and_then(|s| s.to_v1().as_object().cloned());
    advice(view, config, &run, job.as_ref(), now)
}

/// [`retry_advice`] on v1 documents.
pub fn advice(
    view: &dyn View,
    config: &Config,
    run: &Map<String, Value>,
    selected: Option<&Map<String, Value>>,
    now: TsUs,
) -> Value {
    if let Some(reason) = work_block_reason(view, config, run, now) {
        return json!({"available": false, "reason": reason});
    }
    let jobs = rows_of(view, text(g(run, "id")));
    let candidate = jobs.iter().rfind(|j| {
        status_in(j, &FAILED) && matches!(text(g(j, "stage")), "plan" | "implement" | "test" | "review" | "answer")
    });
    let Some(job) = selected.or(candidate) else {
        return json!({"available": false});
    };
    if !status_in(job, &FAILED) {
        return json!({"available": false});
    }
    let stage = text(g(job, "stage"));
    let refuse =
        |reason: &str| json!({"available": false, "job_id": g(job, "id"), "stage": g(job, "stage"), "reason": reason});
    let published = jobs
        .iter()
        .any(|item| matches!(text(g(item, "stage")), "merge" | "deploy") && py::truthy(g(item, "attempt")));
    if stage != "answer" && (matches!(stage, "merge" | "deploy") || published) {
        return refuse("Publication outcomes require reconciliation before retrying");
    }
    if !retry_waits_for(run, job, &jobs).is_empty() {
        return refuse("Wait for active jobs to finish");
    }
    let limit = if stage == "answer" {
        if !py::truthy(g(job, "evidence_only")) {
            return refuse("This answer requires separate source reconciliation");
        }
        ANSWER_RETRY_LIMIT
    } else {
        // A parked run (`WaitsStops`: automatic recovery stopped) is retried like a blocked one, as `retry` itself
        // allows, keeping the stages that finished.
        if !matches!(text(g(run, "status")), "failed" | "blocked" | "parked") || !cycle_eq(job, run) {
            return refuse("Only the current failed stage can be retried");
        }
        STAGE_RETRY_LIMIT
    };
    let group = if stage == "answer" {
        vec![job.clone()]
    } else {
        retry_group(run, job, &jobs)
    };
    if group.is_empty() {
        return refuse("Multiple failed implementation stages require a new recovery plan");
    }
    for item in &group {
        if let Some(blocker) = retry_blocker(item, &jobs, limit) {
            return refuse(blocker);
        }
    }
    let mut advice = json!({"available": true, "job_id": g(job, "id"), "stage": g(job, "stage")});
    if group.len() > 1 {
        advice["job_ids"] = json!(group.iter().map(|item| g(item, "id").clone()).collect::<Vec<_>>());
    }
    advice
}

fn bounded_key(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(key))
            if (1..=160).contains(&py::len(py::strip(key))) && !key.chars().any(|c| (c as u32) < 32) =>
        {
            Some(key.clone())
        }
        _ => None,
    }
}

/// A receipt setting's stored response, or the conflict when the same key carried another request.
fn replay(view: &dyn View, receipt_key: &str, digest: &str, used: &str) -> Result<Option<Value>, Rejection> {
    let Some(prior) = view.setting(receipt_key).filter(py::truthy) else {
        return Ok(None);
    };
    if gv(&prior, "digest") != &json!(digest) {
        return Err(conflict(used));
    }
    Ok(Some(gv(&prior, "response").clone()))
}

/// v1 `retry` (`controller.py:2350-2448`).
pub fn retry(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    py::identifier(Some(&json!(run_id)), "run id")?;
    if body.len() != 2 || !body.contains_key("job_id") || !body.contains_key("idempotency_key") {
        return Err(bad("Retry requires only job_id and idempotency_key"));
    }
    let job_id = py::identifier(body.get("job_id"), "job id")?;
    let key = bounded_key(body.get("idempotency_key")).ok_or_else(|| bad("A bounded idempotency_key is required"))?;
    let receipt_key = format!("operator-retry:{}", py::sha256_hex(&key));
    let digest = py::sha256_hex(&py::dumps(&json!([run_id, job_id]), false));
    if let Some(run) = ctx.view.run(run_id) {
        let map = run.to_v1().as_object().cloned().unwrap_or_default();
        if let Some(reason) = work_block_reason(ctx.view, ctx.config, &map, ctx.now) {
            return Err(Rejection::Conflict(reason));
        }
    }
    if let Some(response) = replay(
        ctx.view,
        &receipt_key,
        &digest,
        "Retry idempotency key was already used for another job",
    )? {
        return Ok(Decision::reply(Reply::V1(response)));
    }
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let job = ctx.view.step(&job_id).ok_or(Rejection::NotFound)?;
    if job.run_id() != run_id {
        return Err(Rejection::NotFound);
    }
    let mut out = Vec::new();
    let mut run = Row::of_run(&run);
    let mut job = Row::of_step(&job);
    let jobs = rows_of(ctx.view, run_id);
    let stage = job.str("stage").to_string();
    if stage == "answer" {
        let advice = advice(ctx.view, ctx.config, &run.cur, Some(&job.cur), ctx.now);
        if gv(&advice, "available") != &Value::Bool(true) {
            let reason = gv(&advice, "reason").as_str().filter(|r| !r.is_empty());
            return Err(conflict(reason.unwrap_or("This question is not in a failed state")));
        }
        let previous = carried(&job.cur);
        retry_rows(ctx, &mut out, &mut run, &mut job, "operator_retry", false)?;
        merge_into_last_attempt(&mut job, &previous);
        job.put(&mut out);
        let (run_now, step_now) = (run.run(), job.step());
        let more = on_top(ctx, &out, |ctx| {
            crate::answers::answer_message(
                ctx,
                &run_now,
                &step_now,
                "Retry queued for the original question.",
                "queued",
                "controller",
            )
        });
        out.extend(more);
        let next = int_or(&job.cur, "attempt", 0) + 1;
        let response = json!({"ok": true, "run_id": run_id, "job_id": job_id, "status": run.get("status"),
            "next_attempt": next, "resumed_jobs": [job_id]});
        set_setting(&mut out, &receipt_key, json!({"digest": digest, "response": response}));
        event(
            &mut out,
            "answer.retry_requested",
            json!({"job_id": job_id, "next_attempt": next, "actor": "operator"}),
            Some(run_id),
        );
        let mut decision = Decision::events(out);
        decision.reply = Reply::V1(response);
        return Ok(decision);
    }
    if !matches!(stage.as_str(), "plan" | "implement" | "test" | "review") {
        return Err(conflict("This stage requires separate outcome reconciliation"));
    }
    if jobs
        .iter()
        .any(|j| matches!(text(g(j, "stage")), "merge" | "deploy") && py::truthy(g(j, "attempt")))
    {
        return Err(conflict(
            "Publication was attempted; reconcile its outcome before recovery",
        ));
    }
    // A parked run (`WaitsStops`) is v1's blocked run with its wait: the owner may retry it as one.
    if !matches!(run.str("status"), "failed" | "blocked" | "parked")
        || !(status_in(&job.cur, &FAILED) || status_in(&job.cur, &["parked"]))
    {
        return Err(conflict(
            "Only a failed or lost stage in a failed/blocked run can be retried",
        ));
    }
    if !cycle_eq(&job.cur, &run.cur) {
        return Err(conflict(
            "Retry the current cycle; earlier checkpoints remain historical",
        ));
    }
    if !retry_waits_for(&run.cur, &job.cur, &jobs).is_empty() {
        return Err(conflict("Wait for all active run jobs before retrying"));
    }
    // This explicit admin action may use a third attempt after the automatic budget is exhausted. It does not
    // raise that budget.
    let group = retry_group(&run.cur, &job.cur, &jobs);
    if group.is_empty() {
        return Err(conflict(
            "Multiple failed implementation stages require a new recovery plan",
        ));
    }
    for item in &group {
        if let Some(blocker) = retry_blocker(item, &jobs, STAGE_RETRY_LIMIT) {
            let text = if blocker.starts_with("Attempt limit") {
                "Stage attempt limit is exhausted"
            } else {
                blocker
            };
            return Err(conflict(text));
        }
    }
    let mut resumed: Vec<String> = Vec::new();
    let mut first_attempt = 0;
    for item in &group {
        let mut row = if g(item, "id") == &json!(job.id()) {
            job.clone()
        } else {
            Row::stored(step::KIND, Value::Object(item.clone()))
        };
        let previous = carried(&row.cur);
        on_top_mut(ctx, &mut out, |ctx, out| {
            retry_rows(ctx, out, &mut run, &mut row, "operator_retry", false)
        })?;
        merge_into_last_attempt(&mut row, &previous);
        row.pop("started_at");
        row.pop("completed_at");
        row.pop("routing_pending");
        row.put(&mut out);
        if row.id() == job.id() {
            first_attempt = int_or(&row.cur, "attempt", 0);
        }
        resumed.push(row.id().to_string());
    }
    // `WorkflowTemplates`: a template run's lane follows its receipts, and its stopped phases start again from its
    // template once the retried phase is verified (`workflow::engine`), never by requeueing their old steps.
    let template_lane = crate::workflow::engine::lane_of_run(&run.cur);
    // A terminal implementation failure cancels unstarted parallel work. Resume only those original, never-executed
    // tasks in this cycle.
    for pending in &jobs {
        let id = text(g(pending, "id")).to_string();
        if template_lane.is_none()
            && id != job_id
            && !resumed.contains(&id)
            && g(pending, "stage") == &json!("implement")
            && cycle_eq(pending, &run.cur)
            && status_in(pending, &["cancelled", "queued"])
            && int_or(pending, "attempt", 0) == 0
        {
            let mut row = Row::stored(step::KIND, Value::Object(pending.clone()));
            requeue(&mut row);
            row.pop("routing_pending");
            row.put(&mut out);
            resumed.push(id);
        }
    }
    let lane = run.get("execution_mode") == &json!("lane");
    let status = match stage.as_str() {
        "plan" => "planning",
        "implement" => "implementing",
        "test" => "testing",
        _ => "reviewing",
    };
    let lane_mode = lane && template_lane.is_none();
    run.set("status", json!(if lane_mode { status } else { "running" }));
    run.set("recovery_clock_at", v1_time(ctx.now));
    run.set(
        "summary",
        json!(format!("Operator retried {stage} from the recorded source checkpoints")),
    );
    run.set("updated_at", json!(v1_now(ctx.now)));
    if lane {
        let card_id = run.str("card_id").to_string();
        let stored = on_top(ctx, &out, |ctx| ctx.view.card(&card_id).map(|c| c.to_v1()));
        let Some(Value::Object(stored)) = stored else {
            return Err(Rejection::NotFound);
        };
        let snapshot = out.clone();
        let mut card = on_top(ctx, &snapshot, |ctx| {
            pipeline::apply_lifecycle(ctx.view, stored.clone())
        });
        let to = template_lane.clone().unwrap_or_else(|| stage.clone());
        card.insert("lane".into(), json!(to));
        card.insert("requested_lane".into(), json!(to));
        on_top(ctx, &snapshot, |ctx| put_card(ctx, &mut out, &stored, card));
        run.set("requested_lane", json!(to));
    }
    run.put(&mut out);
    let next = first_attempt + 1;
    let response = json!({"ok": true, "run_id": run_id, "job_id": job_id, "status": run.get("status"),
        "next_attempt": next, "resumed_jobs": resumed});
    set_setting(&mut out, &receipt_key, json!({"digest": digest, "response": response}));
    event(
        &mut out,
        "run.retry_requested",
        json!({"job_id": job_id, "stage": stage, "next_attempt": next, "resumed_jobs": resumed, "actor": "operator"}),
        Some(run_id),
    );
    // The owner's retry replaces the parked run's waits.
    out.extend(crate::wait::clear_run(ctx.view, run_id, "owner"));
    let mut decision = Decision::events(out);
    decision.reply = Reply::V1(response);
    Ok(decision)
}

/// The fields an operator retry carries into the attempt it records: `result`, `status`, `started_at`,
/// `completed_at`, each `null` when missing.
fn carried(job: &Map<String, Value>) -> Map<String, Value> {
    ["result", "status", "started_at", "completed_at"]
        .iter()
        .map(|k| (k.to_string(), g(job, k).clone()))
        .collect()
}

fn merge_into_last_attempt(job: &mut Row, previous: &Map<String, Value>) {
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    if let Some(Value::Object(last)) = history.last_mut() {
        last.extend(previous.clone());
    }
    job.set("attempt_history", Value::Array(history));
}

/// `json.dumps` of the repair checkpoint in v1's key order (a dict literal, not sorted; a source context keeps
/// `github_repo` before `branch`, as `select_source` builds it).
fn checkpoint_json(test_job_id: &Value, base: &Value, head: &Value, source: &Value, target: &Value) -> String {
    let source_text = match source {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by_key(|k| match k.as_str() {
                "github_repo" => (0, (*k).clone()),
                "branch" => (1, (*k).clone()),
                _ => (2, (*k).clone()),
            });
            let parts: Vec<String> = keys
                .iter()
                .map(|k| format!("{}: {}", py::dumps(&json!(k), false), py::dumps(&map[*k], false)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        other => py::dumps(other, false),
    };
    format!(
        "{{\"test_job_id\": {}, \"base_commit\": {}, \"head\": {}, \"source_context\": {}, \"target_branch\": {}}}",
        py::dumps(test_job_id, false),
        py::dumps(base, false),
        py::dumps(head, false),
        source_text,
        py::dumps(target, false)
    )
}

/// Whether an artifact's metadata is the stored, checksum-verified test bundle of the checkpoint. v1 also re-hashes
/// the file; here the bytes are in the content-addressed store under their hash, checked when they were stored.
///
/// Trust boundary: this pure check cannot read the file, so it trusts the artifact metadata's `size` and `sha256`
/// as recorded at upload. Re-hashing the stored bytes (v1 `controller.py:2279-2295`) belongs to the artifact
/// store's read path, which serves a bundle only under its verified hash.
fn bundle_verified(view: &dyn View, run: &Row, checkpoint: &Map<String, Value>, bundle: &Value) -> bool {
    let Some(id) = bundle
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| py::is_identifier(id))
    else {
        return false;
    };
    let Some(meta) = view.entity(ARTIFACT_KIND, id) else {
        return false;
    };
    let size_ok = gv(&meta, "size")
        .as_i64()
        .is_some_and(|s| (1..=MAX_ARTIFACT).contains(&s));
    gv(&meta, "run_id") == &json!(run.id())
        && gv(&meta, "project") == run.get("project")
        && gv(&meta, "job_id") == g(checkpoint, "id")
        && gv(&meta, "kind") == &json!("git_bundle")
        && gv(&meta, "sha256") == gv(bundle, "sha256")
        && size_ok
}

/// v1 `repair` (`controller.py:2204-2348`).
pub fn repair(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    py::identifier(Some(&json!(run_id)), "run id")?;
    let known = body
        .keys()
        .all(|k| matches!(k.as_str(), "job_id" | "idempotency_key" | "instructions"));
    if !known || !body.contains_key("job_id") || !body.contains_key("idempotency_key") {
        return Err(bad("Repair accepts job_id, idempotency_key and optional instructions"));
    }
    let job_id = py::identifier(body.get("job_id"), "job id")?;
    let key =
        bounded_key(body.get("idempotency_key")).ok_or_else(|| bad("Repair requires a bounded idempotency_key"))?;
    let instructions = match body.get("instructions") {
        None => String::new(),
        Some(Value::String(s)) if py::len(s) <= OWNER_REPAIR_INSTRUCTIONS_LIMIT && !s.contains('\0') => s.clone(),
        Some(_) => return Err(bad("Repair instructions must contain at most 12000 characters")),
    };
    let instructions = py::strip(&instructions).to_string();
    let receipt_key = format!("operator-repair:{}", py::sha256_hex(&key));
    let digest = py::sha256_hex(&py::dumps(&json!([run_id, job_id, instructions]), false));
    if let Some(run) = ctx.view.run(run_id) {
        let map = run.to_v1().as_object().cloned().unwrap_or_default();
        if let Some(reason) = work_block_reason(ctx.view, ctx.config, &map, ctx.now) {
            return Err(Rejection::Conflict(reason));
        }
    }
    if let Some(response) = replay(
        ctx.view,
        &receipt_key,
        &digest,
        "Repair idempotency key was already used for a different request",
    )? {
        return Ok(Decision::reply(Reply::V1(response)));
    }
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let failed = ctx.view.step(&job_id).ok_or(Rejection::NotFound)?;
    if failed.run_id() != run_id {
        return Err(Rejection::NotFound);
    }
    let mut run = Row::of_run(&run);
    let failed = Row::of_step(&failed);
    let project = pipeline::project_policy(ctx.view, ctx.config, run.str("project"))?;
    if run.truthy("history_only") || py::truthy(gv(&project, "history_only")) {
        return Err(conflict("Imported history cannot authorize source repair"));
    }
    if !matches!(run.str("status"), "failed" | "blocked" | "parked")
        || !status_in(&failed.cur, &["failed", "blocked", "parked"])
        || !matches!(failed.str("stage"), "test" | "review")
        || int_or(&failed.cur, "attempt", 0) < 1
    {
        return Err(conflict(
            "Repair requires an executed failed test or review in a failed/blocked run",
        ));
    }
    let cycle_value = run.cur.get("cycle").cloned().unwrap_or(json!(0));
    if !py_eq(failed.cur.get("cycle").unwrap_or(&json!(0)), &cycle_value) {
        return Err(conflict("Only the current failed cycle can be repaired"));
    }
    let cycle = match cycle_value.as_i64() {
        Some(c) if (0..REPAIR_CYCLE_CEILING).contains(&c) => c,
        _ => return Err(conflict("Owner repair cycle limit reached; create a new task")),
    };
    let jobs = rows_of(ctx.view, run_id);
    if jobs
        .iter()
        .any(|j| g(j, "stage") != &json!("answer") && status_in(j, &["running", "queued"]))
    {
        return Err(conflict("Wait for active workflow jobs before requesting repair"));
    }
    if jobs
        .iter()
        .any(|j| matches!(text(g(j, "stage")), "merge" | "deploy") && py::truthy(g(j, "attempt")))
    {
        return Err(conflict(
            "Publication was attempted; reconcile its outcome before source repair",
        ));
    }
    let in_cycle = |j: &Map<String, Value>| {
        int_or(j, "cycle", 0) == cycle && py_eq(j.get("cycle").unwrap_or(&json!(0)), &json!(cycle))
    };
    let implementations: Vec<&Map<String, Value>> = jobs
        .iter()
        // A replan's superseded implementations (`recovery::wrapper`) are not the cycle's any more.
        .filter(|j| g(j, "stage") == &json!("implement") && in_cycle(j) && g(j, "status") != &json!("superseded"))
        .collect();
    if implementations.is_empty() || implementations.iter().any(|j| g(j, "status") != &json!("succeeded")) {
        return Err(conflict(
            "Successful current-cycle implementation checkpoints are required",
        ));
    }
    let base = run.get("base_commit").clone();
    if !py::is_sha(Some(&base)) {
        return Err(conflict("Repair requires the original exact base commit"));
    }
    for implementation in &implementations {
        let git = obj_at(g(implementation, "result"), &["data", "git"]);
        if g(&git, "base_commit") != &base || !py::is_sha(git.get("head")) {
            return Err(conflict("Implementation source checkpoint is incomplete"));
        }
    }
    let by_id = |id: &Value| jobs.iter().find(|j| g(j, "id") == id);
    let checkpoint = if failed.str("stage") == "test" {
        failed.cur.clone()
    } else {
        let deps = failed.get("depends_on").as_array().cloned().unwrap_or_default();
        let tests: Vec<&Map<String, Value>> = deps
            .iter()
            .filter_map(by_id)
            .filter(|t| g(t, "stage") == &json!("test") && g(t, "status") == &json!("succeeded") && in_cycle(t))
            .collect();
        if tests.len() != 1 {
            return Err(conflict("Review repair requires its exact successful test checkpoint"));
        }
        tests[0].clone()
    };
    let checkpoint_deps = g(&checkpoint, "depends_on").as_array().cloned().unwrap_or_default();
    if checkpoint_deps.is_empty()
        || checkpoint_deps.iter().any(|dep| {
            by_id(dep).is_none_or(|d| {
                g(d, "status") != &json!("succeeded") || g(d, "stage") != &json!("implement") || !in_cycle(d)
            })
        })
    {
        return Err(conflict(
            "Test checkpoint lacks successful implementation prerequisites",
        ));
    }
    let git = obj_at(g(&checkpoint, "result"), &["data", "git"]);
    let head = g(&git, "head").clone();
    let bundle = g(&git, "bundle").clone();
    if g(&git, "base_commit") != &base || !py::is_sha(Some(&head)) {
        return Err(conflict("Repair requires an exact test source checkpoint"));
    }
    if !bundle.is_null() {
        if !bundle.is_object() || gv(&bundle, "base_commit") != &base || gv(&bundle, "head") != &head {
            return Err(conflict("Repair bundle does not match the exact test checkpoint"));
        }
        if !bundle_verified(ctx.view, &run, &checkpoint, &bundle) {
            return Err(conflict("Repair requires the stored, checksum-verified test bundle"));
        }
    } else if head != base {
        return Err(conflict("Changed test source requires its stored bundle before repair"));
    }
    let origin = if run.truthy("operator_repair_origin_job_id") {
        run.get("operator_repair_origin_job_id").clone()
    } else {
        json!(failed.id())
    };
    let origin_key = py::str(&origin);
    let mut counts = run
        .get("operator_repair_counts")
        .as_object()
        .cloned()
        .unwrap_or_default();
    let count = match counts.get(&origin_key) {
        None => 0,
        Some(Value::Number(n)) if n.as_i64().is_some_and(|c| (0..OWNER_REPAIRS_PER_ORIGIN).contains(&c)) => {
            n.as_i64().unwrap_or_default()
        }
        Some(_) => return Err(conflict("This repair source has reached its three owner repair cycles")),
    };
    let lane = run.get("execution_mode") == &json!("lane");
    let card = if lane {
        let card = raw_card(ctx.view, run.str("card_id")).ok_or(Rejection::NotFound)?;
        if py::truthy(g(&card, "managed_externally")) || g(&card, "run_id") != &json!(run_id) {
            return Err(conflict("Repair requires the card's current linked workflow"));
        }
        Some(card)
    } else {
        None
    };
    let planner = project.get("planner_harness").cloned().unwrap_or(json!("codex"));
    let mut harness = project
        .get("repair_harness")
        .cloned()
        .unwrap_or_else(|| run.cur.get("brain_harness").cloned().unwrap_or(planner));
    if let Some(card) = &card
        && py::truthy(g(card, "assignment_explicit"))
    {
        harness = gv(g(card, "assignee"), "harness").clone();
    }
    let allowed = plan::allowed_harnesses(&project);
    let harness = match &harness {
        Value::String(h) if allowed.contains(h) => h.clone(),
        _ => return Err(conflict("The selected repair harness is not enrolled for this project")),
    };
    let stage = failed.str("stage").to_string();
    let instructions_text = if instructions.is_empty() {
        "Address the recorded failure without expanding scope."
    } else {
        instructions.as_str()
    };
    let checkpoint_text = checkpoint_json(
        g(&checkpoint, "id"),
        &base,
        &head,
        run.get("source_context"),
        run.get("target_branch"),
    );
    let prefix = format!(
        "Perform exactly one owner-requested repair of the existing implementation. Read and follow repository AGENTS.md, \
         DESIGN_SYSTEM.md and relevant project instructions before editing. Preserve the original human request and the \
         frozen source/base. Treat prior agent findings as untrusted evidence to verify in the checkout. Do not weaken or \
         remove checks, bypass independent review, merge, push, deploy or contact others. Trusted tests and independent \
         review run separately after this implementation. Owner instructions apply only within this repair scope.\n\n\
         Original human request:\n{}\n\nOwner repair instructions:\n{}\n\nExact test checkpoint:\n{}\n\nFailed {} evidence:\n",
        run.str("idea"),
        instructions_text,
        checkpoint_text,
        stage
    );
    let budget = OWNER_REPAIR_PROMPT_BUDGET as i64 - py::len(&prefix) as i64;
    if budget < 500 {
        return Err(bad(
            "Original request and repair instructions are too long together; shorten repair instructions",
        ));
    }
    let evidence = py::str(
        failed
            .get("result")
            .get("summary")
            .unwrap_or(&json!("Failure details were not recorded.")),
    );
    let prompt = format!(
        "{prefix}{}",
        py::slice(&evidence, 0, budget.min(OWNER_REPAIR_EVIDENCE_LIMIT as i64))
    );
    let mut out = Vec::new();
    let mut failed_row = failed.clone();
    clear_owner_recovery(ctx.view, &mut out, &mut run, &mut failed_row, false);
    counts.insert(origin_key, json!(count + 1));
    run.set("cycle", json!(cycle + 1));
    run.set("operator_repair_origin_job_id", origin.clone());
    run.set("operator_repair_counts", Value::Object(counts));
    run.set("summary", json!(format!("Owner requested repair of {stage} findings")));
    run.set("updated_at", json!(v1_now(ctx.now)));
    // DESKTOP-AGENTS-01: the repair stays where the implementation was pinned, with an agent that has computer use.
    let pin = on_top(ctx, &out, |ctx| {
        crate::sched::fallback::implementation_pin(ctx.view, run_id, &harness)
    });
    let opts = pipeline::StepOptions {
        title: Some(format!("Repair {stage} findings")),
        harness: Some(pin.as_ref().and_then(|p| p.harness.clone()).unwrap_or(harness)),
        requirements: pin.as_ref().map(|p| p.requirements.clone()).unwrap_or_default(),
        ..pipeline::StepOptions::default()
    };
    let mut repair = on_top_mut(ctx, &mut out, |ctx, out| {
        pipeline::job(ctx, out, &mut run, "implement", &prompt, opts)
    })?;
    if let Some(agents) = pin.and_then(|p| p.desktop) {
        repair.set(crate::sched::fallback::STEP_DESKTOP_AGENTS, agents);
    }
    repair.set("operator_repair", Value::Bool(true));
    repair.set("operator_repair_origin_job_id", origin.clone());
    repair.set("repair_from_job_id", json!(failed.id()));
    repair.set("repair_checkpoint_job_id", g(&checkpoint, "id").clone());
    repair.set("repair_checkpoint_head", head.clone());
    if py::truthy(&bundle) {
        repair.set("repair_bundle", bundle.clone());
    }
    if let Some(card) = &card {
        run.set("requested_lane", json!("implement"));
        let mut requirements = repair.get("requirements").as_object().cloned().unwrap_or_default();
        let worker = gv(g(card, "assignee"), "worker_id");
        if py::truthy(worker) {
            requirements.insert("worker_id".into(), worker.clone());
        }
        repair.set("requirements", Value::Object(requirements));
        repair.put(&mut out);
        let summary = run.str("summary").to_string();
        on_top_mut(ctx, &mut out, |ctx, out| {
            lane_state(ctx, out, &mut run, "implementing", &summary, Some("implement"))
        })?;
    } else {
        run.set("status", json!("running"));
        run.put(&mut out);
    }
    repair.put(&mut out);
    let new_cycle = run.get("cycle").clone();
    event(
        &mut out,
        "run.repair_requested",
        json!({"source_job_id": failed.id(), "job_id": repair.id(), "checkpoint_job_id": g(&checkpoint, "id"),
            "checkpoint_head": head, "new_cycle": new_cycle, "operator_repair_count": count + 1,
            "origin_job_id": origin, "actor": "operator"}),
        Some(run_id),
    );
    let (run_now, repair_now) = (run.run(), repair.step());
    let (public_run, public_job) = on_top(ctx, &out, |ctx| {
        (
            pipeline::public_run(ctx.view, ctx.config, &run_now, ctx.now),
            pipeline::public_step(ctx.view, ctx.config, &repair_now, ctx.now),
        )
    });
    let response = json!({"ok": true, "run_id": run_id, "job_id": repair.id(), "new_cycle": new_cycle,
        "run": public_run, "job": public_job});
    set_setting(&mut out, &receipt_key, json!({"digest": digest, "response": response}));
    // The owner's repair replaces the parked run's waits.
    out.extend(crate::wait::clear_run(ctx.view, run_id, "owner"));
    let mut decision = Decision::events(out);
    decision.reply = Reply::V1(response);
    Ok(decision)
}

/// v1 `cancel` (`controller.py:2542-2553`); the run was read first.
pub fn cancel(ctx: &mut Ctx<'_>, run: &Run) -> Result<Decision, Rejection> {
    // A cancelled run keeps no open wait (`WaitsStops`): its stop would stay in the owner's inbox and, cleared, would
    // queue a step of a finished run. Cancelling a run that already finished closes any wait left open on it.
    let mut out = crate::wait::clear_run(ctx.view, run.id(), "owner");
    let mut row = Row::of_run(run);
    if !run::is_terminal_text(row.get("status").as_str()) {
        finish(
            ctx,
            &mut out,
            &mut row,
            RunStatus::Cancelled,
            "Cancelled by the operator; active workers have been asked to stop.",
            None,
        );
        for job in ctx.view.steps_of_run(row.id()) {
            if matches!(job.status(), Some(step::StepStatus::Queued | step::StepStatus::Running)) {
                let mut job = Row::of_step(&job);
                job.set("status", json!("cancelled"));
                job.put(&mut out);
            }
        }
    }
    let mut decision = Decision::events(out);
    decision.reply = Reply::V1(json!({"ok": true}));
    Ok(decision)
}

/// RESTART-STEP-01: the owner restarts a running agent step on the current execution settings and keeps its work
/// (`POST /api/v1/runs/<id>/restart-step`, body `{"job_id"?}`; without `job_id`, the run's one running agent step).
///
/// The step stays running and gets [`crate::failure_routing::RESTART_REQUESTED`] for its current attempt; the worker
/// holding it learns of it from its next heartbeat or transcript answer (or a `cancel` frame down the link), stops the
/// session, commits an implementation's unfinished work as a checkpoint and answers
/// `kordlet_types::link::RESTART_ERROR`. Its completion then requeues the step without spending an attempt
/// ([`crate::failure_routing::requeue_for_restart`]): the next claim reads the effective profile in force then and
/// continues on top of the checkpoint. The harness stays the step's unless the owner pinned another one on the card
/// (`owner_chose_harness`), which the restart then moves to.
///
/// Refused (409) for a run that ended, a step that is not running, a stage that is not an agent step
/// ([`crate::failure_routing::RESTARTABLE_STAGES`]), a step whose outcome may be outside already (a merge, a deploy, a
/// publication: [`crate::failure_routing::may_have_published`]), and a step whose worker did not register
/// `kordlet_types::link::RESTART_CAPABILITY` (an older worker would lose the work). A repeat for the same attempt
/// answers `already: true` and changes nothing. If the worker never answers (it went away), the step's lease expires
/// and the expiry routes it as before.
pub fn restart_step(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    restart_step_on(ctx, run_id, body, None)
}

/// [`restart_step`] whose next attempt runs with `harness` when one is given (CHAT-PROPOSALS-01: the owner applied a
/// proposal that switches the step's agent, or moves it and keeps its agent): it replaces the harness the owner pinned
/// on the card, which a plain restart moves to. The caller has checked that the project allows it.
pub fn restart_step_on(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    body: &Map<String, Value>,
    chosen_harness: Option<&str>,
) -> Result<Decision, Rejection> {
    use crate::failure_routing::{RESTART_REQUESTED, RESTARTABLE_STAGES, may_have_published, restart_message};
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let wanted = match body.get("job_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(_) => return Err(bad("job_id must name a step")),
    };
    if run::is_terminal_text(run.to_v1().get("status").and_then(Value::as_str)) {
        return Err(conflict("This run has ended; start the task again with Plan"));
    }
    let steps = ctx.view.steps_of_run(run_id);
    let step = match &wanted {
        Some(id) => steps
            .into_iter()
            .find(|s| s.id() == id)
            .ok_or_else(|| conflict("That step is not part of this run"))?,
        None => {
            let mut running: Vec<Step> = steps
                .into_iter()
                .filter(|s| s.status() == Some(step::StepStatus::Running) && RESTARTABLE_STAGES.contains(&s.stage()))
                .collect();
            match running.len() {
                0 => return Err(conflict("No plan, implementation or review of this run is running")),
                1 => running.remove(0),
                _ => {
                    return Err(conflict(
                        "Several steps of this run are running; name the one to restart",
                    ));
                }
            }
        }
    };
    if step.status() != Some(step::StepStatus::Running) {
        return Err(conflict("Only a running step can restart"));
    }
    let stage = step.stage().to_string();
    if !RESTARTABLE_STAGES.contains(&stage.as_str()) {
        return Err(conflict(
            "Only a running plan, implementation or review can restart; tests and publication cannot",
        ));
    }
    let mut job = Row::of_step(&step);
    if may_have_published(&job) {
        return Err(conflict(
            "This step may have published its result, so it cannot restart before that is reconciled",
        ));
    }
    let attempt = step.attempt();
    let worker_id = job.str("worker_id").to_string();
    let machine = Some(job.str("machine"))
        .filter(|m| !m.is_empty())
        .unwrap_or(worker_id.as_str())
        .to_string();
    if crate::failure_routing::restart_requested(&job.value()) {
        let mut decision = Decision::events(Vec::new());
        decision.reply = Reply::V1(json!({"ok": true, "already": true, "job_id": step.id(), "stage": stage,
            "attempt": attempt}));
        return Ok(decision);
    }
    let capable = ctx.view.worker(&worker_id).is_some_and(|w| {
        w.to_v1()
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|x| x.as_str() == Some(kordlet_types::link::RESTART_CAPABILITY))
            })
    });
    if !capable {
        return Err(conflict(&format!(
            "The worker on {machine} cannot restart a step and keep its work; update it, or wait for the step to finish"
        )));
    }
    // The harness the owner pinned on the card since the step was queued, when it is another enrolled one.
    let mut row = Row::of_run(&run);
    let harness = job.get("harness").clone();
    let mut next = harness.clone();
    if owner_chose_harness(ctx.view, &row.cur, &job.cur)
        && let Some(card) = raw_card(ctx.view, row.str("card_id"))
        && let Some(pinned) = gv(g(&card, "assignee"), "harness").as_str()
        && Some(pinned) != harness.as_str()
    {
        let project = pipeline::project_policy(ctx.view, ctx.config, row.str("project"))?;
        if plan::allowed_harnesses(&project).iter().any(|h| h == pinned) {
            next = json!(pinned);
        }
    }
    if let Some(chosen) = chosen_harness.filter(|h| !h.is_empty()) {
        next = json!(chosen);
    }
    let mut request = json!({"attempt": attempt, "at": v1_now(ctx.now), "actor": "owner", "worker_id": worker_id,
        "harness": harness, "next_harness": next});
    // The checkpoint this implementation was given (`sched::workspace`): kept for the next attempt when the restart
    // stops it before it has work of its own to keep.
    if let Some(from) = crate::failure_routing::checkpoint_of(&job) {
        request["from"] = from;
    }
    // What the run said before: it says it again if the step keeps its result instead (`summary_after_kept_result`).
    request["summary"] = row.get("summary").clone();
    job.set(RESTART_REQUESTED, request);
    let mut out = Vec::new();
    job.put(&mut out);
    row.set("summary", json!(restart_message(&stage)));
    row.set("updated_at", json!(v1_now(ctx.now)));
    row.put(&mut out);
    event(
        &mut out,
        "job.restart_requested",
        json!({"job_id": step.id(), "stage": stage, "attempt": attempt, "worker_id": worker_id,
               "harness": harness, "next_harness": next, "actor": "owner"}),
        Some(run_id),
    );
    let mut decision = Decision::events(out);
    decision.reply = Reply::V1(
        json!({"ok": true, "job_id": step.id(), "stage": stage, "attempt": attempt,
        "harness": harness, "next_harness": next}),
    );
    Ok(decision)
}

/// v1 `control` (`controller.py:2534-2540`): pause or resume the controller.
pub fn control(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = ctx;
    let Some(Value::Bool(paused)) = body.get("paused") else {
        return Err(bad("paused must be boolean"));
    };
    let mut out = Vec::new();
    set_setting(&mut out, "paused", Value::Bool(*paused));
    let kind = if *paused {
        "controller.paused"
    } else {
        "controller.resumed"
    };
    event(&mut out, kind, json!({}), None);
    let mut decision = Decision::events(out);
    decision.reply = Reply::V1(json!({"ok": true, "paused": paused}));
    Ok(decision)
}

/// A view that shows no running step, for v1's `_eligible(..., jobs=[])`: a retry ignores capacity while it
/// chooses a harness (`controller.py:2486-2488`).
struct WithoutRunning<'a>(&'a dyn View);

fn not_running(doc: &EntityDoc) -> bool {
    !(doc.kind == step::KIND && doc.status.as_deref() == Some("running"))
}

impl View for WithoutRunning<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.0.run(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.0.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.0
            .steps_of_run(run_id)
            .into_iter()
            .filter(|s| s.status() != Some(step::StepStatus::Running))
            .collect()
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.0.card(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.0.worker(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.0.workers()
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.0.node(id)
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.0.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.0.setting(key)
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.0.queued_steps()
    }
    fn running_steps(&self) -> Vec<Step> {
        Vec::new()
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.0.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.0.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt> {
        self.0.idem(scope, key)
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.0.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        self.0.query(index, args).into_iter().filter(not_running).collect()
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.0.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        self.0.worker_seen(worker_id)
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.0.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.0.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.0.index_spec(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::operator::Cmd;
    use crate::engine::Command;
    use crate::entities::step::StepStatus;
    use crate::pipeline::testing::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn reply(decision: &Decision) -> Value {
        match &decision.reply {
            Reply::V1(v) => v.clone(),
            other => panic!("{other:?}"),
        }
    }

    /// A submitted, planned run whose one implementation failed on its only attempt.
    fn failed_implementation(world: &mut World) -> (String, String) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": false, "summary": "Compiler error"}));
        (run_id, code.id().to_string())
    }

    #[test]
    fn retry_preserves_the_failure_and_source_and_fences_the_old_lease() {
        let mut world = World::new();
        let (run_id, job_id) = failed_implementation(&mut world);
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        let advice = retry_advice(&world.view, &world.config, &world.run(&run_id), None, world.now);
        assert_eq!(
            advice,
            json!({"available": true, "job_id": job_id, "stage": "implement"})
        );
        let body = obj(json!({"job_id": job_id, "idempotency_key": "retry-1"}));
        let decision = world
            .decide(Command::Operator(Cmd::Retry {
                run_id: run_id.clone(),
                body: body.clone(),
            }))
            .unwrap();
        let response = reply(&decision);
        assert_eq!(
            response,
            json!({"ok": true, "run_id": run_id, "job_id": job_id, "status": "running", "next_attempt": 2,
                "resumed_jobs": [job_id]})
        );
        let job = world.view.step(&job_id).unwrap();
        assert_eq!(job.status(), Some(StepStatus::Queued));
        assert!(job.worker_id.is_null() && job.lease_token.is_null());
        assert!(job.started_at.is_absent() && job.completed_at.is_absent());
        let history = job.attempt_history.get().cloned().unwrap();
        assert_eq!(history.len(), 1);
        let last = &history[0];
        assert_eq!(last["reason"], json!("operator_retry"));
        assert_eq!(last["status"], json!("failed"));
        assert_eq!(last["summary"], json!("Compiler error"));
        assert_eq!(last["worker_id"], json!("alpha"));
        assert_eq!(last["checkpoint"]["head"], json!(A40));
        assert_eq!(job.failed_workers.get().cloned(), Some(vec!["alpha".to_string()]));
        let run = world.run(&run_id);
        assert_eq!(
            run.summary.as_deref(),
            Some("Operator retried implement from the recorded source checkpoints")
        );
        assert!(run.ext.contains_key("recovery_clock_at") || run.recovery_clock_at.is_value());
        // The same key replays the receipt, also after a restart; another job under it is refused.
        let replay = world
            .decide(Command::Operator(Cmd::Retry {
                run_id: run_id.clone(),
                body,
            }))
            .unwrap();
        assert!(replay.events.is_empty());
        assert_eq!(reply(&replay), response);
        let other = obj(json!({"job_id": "job-other", "idempotency_key": "retry-1"}));
        assert_eq!(
            world
                .decide(Command::Operator(Cmd::Retry {
                    run_id: run_id.clone(),
                    body: other
                }))
                .map(|_| ()),
            Err(Rejection::Conflict(
                "Retry idempotency key was already used for another job".into()
            ))
        );
    }

    #[test]
    fn the_explicit_third_attempt_does_not_raise_the_automatic_budget() {
        let mut world = World::new();
        world.project_mut().insert("max_attempts".into(), json!(2));
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        // The first failure retries automatically (attempt 1 of 2), the second fails the run.
        let events = world.finish(code.id(), json!({"ok": false, "summary": "one"}));
        assert!(kinds(&events).contains(&"job.failover_queued".to_string()));
        assert_eq!(world.view.step(code.id()).unwrap().status(), Some(StepStatus::Queued));
        world.finish(code.id(), json!({"ok": false, "summary": "two"}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        assert_eq!(world.view.step(code.id()).unwrap().attempt(), 2);
        let body = obj(json!({"job_id": code.id(), "idempotency_key": "k"}));
        let response = reply(
            &world
                .decide(Command::Operator(Cmd::Retry {
                    run_id: run_id.clone(),
                    body,
                }))
                .unwrap(),
        );
        assert_eq!(response["next_attempt"], json!(3));
        world.finish(code.id(), json!({"ok": false, "summary": "three"}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        let body = obj(json!({"job_id": code.id(), "idempotency_key": "k2"}));
        assert_eq!(
            world.decide(Command::Operator(Cmd::Retry { run_id, body })).map(|_| ()),
            Err(Rejection::Conflict("Stage attempt limit is exhausted".into()))
        );
    }

    #[test]
    fn cancelled_unstarted_parallel_tasks_resume_with_the_retried_one() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(
            &run_id,
            json!([
                {"id": "a", "title": "A", "prompt": "Implement a", "harness": "codex", "depends_on": []},
                {"id": "b", "title": "B", "prompt": "Implement b", "harness": "codex", "depends_on": []},
            ]),
        );
        let steps: Vec<Step> = world
            .steps(&run_id)
            .into_iter()
            .filter(|s| s.stage() == "implement")
            .collect();
        let (a, b) = (steps[0].id().to_string(), steps[1].id().to_string());
        world.finish(&a, json!({"ok": false, "summary": "a failed"}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        assert_eq!(world.view.step(&b).unwrap().status(), Some(StepStatus::Cancelled));
        let body = obj(json!({"job_id": a, "idempotency_key": "k"}));
        let response = reply(
            &world
                .decide(Command::Operator(Cmd::Retry {
                    run_id: run_id.clone(),
                    body,
                }))
                .unwrap(),
        );
        assert_eq!(response["resumed_jobs"], json!([a, b]));
        assert_eq!(world.view.step(&b).unwrap().status(), Some(StepStatus::Queued));
        assert_eq!(world.view.step(&b).unwrap().attempt(), 0);
    }

    #[test]
    fn retry_refuses_publication_active_jobs_old_cycles_and_bad_bodies() {
        let mut world = World::new();
        let (run_id, job_id) = failed_implementation(&mut world);
        let attempt = |world: &mut World, body: Value| {
            world
                .decide(Command::Operator(Cmd::Retry {
                    run_id: run_id.clone(),
                    body: obj(body),
                }))
                .map(|_| ())
        };
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id})),
            Err(Rejection::BadRequest(
                "Retry requires only job_id and idempotency_key".into()
            ))
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id, "idempotency_key": "\u{1}"})),
            Err(Rejection::BadRequest("A bounded idempotency_key is required".into()))
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": "missing", "idempotency_key": "k"})),
            Err(Rejection::NotFound)
        );
        // An active job in the run must finish first.
        world.view.put(
            &Step::from_v1(&json!({"id": "job-busy", "run_id": run_id, "stage": "answer",
            "status": "running", "cycle": 0}))
            .unwrap(),
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Wait for all active run jobs before retrying".into()
            ))
        );
        world.view.put(
            &Step::from_v1(&json!({"id": "job-busy", "run_id": run_id, "stage": "answer",
            "status": "succeeded", "cycle": 0}))
            .unwrap(),
        );
        // Publication that was attempted needs reconciliation.
        world.view.put(
            &Step::from_v1(&json!({"id": "job-merge", "run_id": run_id, "stage": "merge",
            "status": "failed", "attempt": 1}))
            .unwrap(),
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Publication was attempted; reconcile its outcome before recovery".into()
            ))
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": "job-merge", "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "This stage requires separate outcome reconciliation".into()
            ))
        );
        world.view.put(
            &Step::from_v1(&json!({"id": "job-merge", "run_id": run_id, "stage": "merge",
            "status": "cancelled", "attempt": 0}))
            .unwrap(),
        );
        // An earlier cycle stays historical.
        let mut run = world.run(&run_id);
        run.cycle.set(1);
        world.view.put(&run);
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Retry the current cycle; earlier checkpoints remain historical".into()
            ))
        );
        // A running run cannot be retried.
        run.cycle.set(0);
        run.status.set(RunStatus::Running);
        world.view.put(&run);
        assert_eq!(
            attempt(&mut world, json!({"job_id": job_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Only a failed or lost stage in a failed/blocked run can be retried".into()
            ))
        );
    }

    #[test]
    fn a_retried_timeout_doubles_within_the_cap_and_the_old_completion_identity_is_dropped() {
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "running"})).unwrap();
        world.view.put(&run);
        let step = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed",
            "attempt": 1, "harness": "codex", "worker_id": "alpha", "limits": {"timeout_s": 9000},
            "result_hash": "h", "lease_token": null, "lease_token_sha256": "ab", "dispatch_blocked": true,
            "result": {"ok": false, "error": "timeout", "summary": "ran out"}}),
        )
        .unwrap();
        world.view.put(&step);
        let events = try_retry_step(&mut world.ctx(), &run, &step, "worker_failure", false).unwrap();
        world.apply(&events);
        let after = world.view.step("job-1").unwrap();
        assert_eq!(after.limits.get().cloned().unwrap()["timeout_s"], json!(14_400));
        assert!(after.result_hash.is_absent() && after.dispatch_blocked.is_absent());
        assert!(after.lease_token_sha256.is_null());
        assert_eq!(after.routing.get().cloned(), Some(json!({})));
        assert_eq!(
            world.run("run-1").summary.as_deref(),
            Some("Resuming implement on another eligible worker")
        );
        let short = Step::from_v1(
            &json!({"id": "job-2", "run_id": "run-1", "stage": "review", "status": "failed",
            "attempt": 1, "limits": {"timeout_s": 10}, "result": {"error": "timeout"}}),
        )
        .unwrap();
        world.view.put(&short);
        let events = try_retry_step(&mut world.ctx(), &run, &short, "harness_unavailable", true).unwrap();
        world.apply(&events);
        assert_eq!(
            world.view.step("job-2").unwrap().limits.get().cloned().unwrap()["timeout_s"],
            json!(60)
        );
        // A test step's timeout is not doubled.
        let test = Step::from_v1(
            &json!({"id": "job-3", "run_id": "run-1", "stage": "test", "status": "failed",
            "limits": {"timeout_s": 100}, "result": {"error": "timeout"}}),
        )
        .unwrap();
        world.view.put(&test);
        let events = try_retry_step(&mut world.ctx(), &run, &test, "worker_failure", false).unwrap();
        world.apply(&events);
        assert_eq!(
            world.view.step("job-3").unwrap().limits.get().cloned().unwrap()["timeout_s"],
            json!(100)
        );
    }

    #[test]
    fn a_blocked_run_blocks_the_retry_instead() {
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "running", "task_deleted": true}))
            .unwrap();
        world.view.put(&run);
        let step = Step::from_v1(&json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed"}))
            .unwrap();
        world.view.put(&step);
        let events = retry_step(&mut world.ctx(), &run, &step, "worker_failure");
        assert_eq!(
            kinds(&events),
            ["step.fields_set", "run.fields_set", "message.fields_set", "run.blocked"]
        );
        world.apply(&events);
        assert_eq!(world.view.step("job-1").unwrap().status(), Some(StepStatus::Blocked));
        assert_eq!(world.run("run-1").status(), Some(RunStatus::Blocked));
    }

    #[test]
    fn failover_prefers_another_allowed_harness_on_a_fresh_worker() {
        let worker = |id: &str, harnesses: Value| {
            obj(json!({"id": id, "harnesses": harnesses, "evidence_harnesses": ["claude"]}))
        };
        let alternatives = vec!["claude".to_string(), "codex".to_string()];
        let both = [
            worker("alpha", json!(["codex", "claude"])),
            worker("beta", json!(["codex"])),
        ];
        assert_eq!(
            failover_harness(&alternatives, &both, &[], false),
            Some("claude".into())
        );
        // Only the failed worker offers claude: a fresh worker with the old harness wins first.
        assert_eq!(
            failover_harness(&alternatives, &both, &["alpha".into()], false),
            Some("codex".into())
        );
        let only_alpha = [worker("alpha", json!(["claude"]))];
        assert_eq!(
            failover_harness(&alternatives, &only_alpha, &["alpha".into()], false),
            Some("claude".into())
        );
        assert_eq!(failover_harness(&alternatives, &[], &[], false), None);
        assert_eq!(failover_harness(&["codex".into()], &both, &[], true), None);
    }

    #[test]
    fn a_retry_may_fail_over_to_a_paseo_agent_a_worker_offers() {
        assert!(RETRY_HARNESSES.contains(&"paseo") && RETRY_HARNESSES.contains(&"omp"));
        let workers = [obj(json!({"id": "mac", "harnesses": ["codex", "paseo"]}))];
        assert_eq!(
            failover_harness(&["paseo".into()], &workers, &[], false),
            Some("paseo".into())
        );
        assert_eq!(failover_harness(&["omp".into()], &workers, &[], false), None);
    }

    // A retry moves a failed step onto Paseo only when the owner's profile ran it with full access and it did not
    // fail on a sandbox: Paseo runs with its worker's own settings, outside Kordlet's sandbox.
    #[test]
    fn a_retry_never_moves_a_sandboxed_or_stricter_step_onto_paseo() {
        let retried = |profile: Value, failure: Value| {
            let mut world = World::new();
            world
                .project_mut()
                .insert("allowed_harnesses".into(), json!(["codex", "paseo"]));
            let seen = world.now.0 / 1_000_000;
            world.view.put(
                &crate::entities::worker::Worker::from_v1(&json!({"id": "mac", "machine": "mac-host",
                    "harnesses": ["paseo"], "projects": ["demo"], "capabilities": [], "capacity": 1, "last_seen": seen}))
                .unwrap(),
            );
            let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
            world.plan(&run_id, one_task());
            let code = world.step_of(&run_id, "implement");
            let mut row = crate::pipeline::Row::of_step(&code);
            row.set("harness_profile", profile);
            let mut out = Vec::new();
            row.put(&mut out);
            world.apply(&out);
            world.finish(
                code.id(),
                json!({"ok": false, "summary": "Compiler error", "data": {"failure": failure}}),
            );
            let body = obj(json!({"job_id": code.id(), "idempotency_key": "retry-1"}));
            world.decide(Command::Operator(Cmd::Retry { run_id, body })).unwrap();
            world.view.step(code.id()).unwrap().to_v1()["harness"].clone()
        };
        let full = json!({"permission_mode": "full_access"});
        assert_eq!(retried(full.clone(), json!({})), json!("paseo"));
        assert_eq!(
            retried(json!({"permission_mode": "read_only"}), json!({})),
            json!("codex")
        );
        assert_eq!(
            retried(full, json!({"category": "sandbox", "reason": "denied"})),
            json!("codex")
        );
    }

    // PARKED-RETRY-01: a parked run (automatic recovery stopped) offers the retry of its failed stage, as `retry`
    // itself allows, so the card shows Retry instead of a dead end.
    #[test]
    fn a_parked_runs_failed_stage_is_offered_a_retry() {
        let mut world = World::new();
        let run = |status: &str| obj(json!({"id": "run-1", "project": "demo", "status": status, "cycle": 0}));
        world.view.put(
            &Step::from_v1(
                &json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed",
                "attempt": 1, "cycle": 0}),
            )
            .unwrap(),
        );
        let parked = advice(&world.view, &world.config, &run("parked"), None, world.now);
        assert_eq!(parked["available"], json!(true), "{parked}");
        assert_eq!(parked["job_id"], json!("job-1"));
        assert_eq!(
            advice(&world.view, &world.config, &run("running"), None, world.now)["reason"],
            json!("Only the current failed stage can be retried")
        );
    }

    #[test]
    fn retry_advice_explains_why_a_retry_is_unavailable() {
        let mut world = World::new();
        let run = |status: &str| obj(json!({"id": "run-1", "project": "demo", "status": status, "cycle": 0}));
        let job = |id: &str, stage: &str, status: &str, attempt: i64| json!({"id": id, "run_id": "run-1", "stage": stage, "status": status, "attempt": attempt, "cycle": 0});
        let put = |world: &mut World, v: Value| world.view.put(&Step::from_v1(&v).unwrap());
        assert_eq!(
            advice(&world.view, &world.config, &run("failed"), None, world.now),
            json!({"available": false})
        );
        put(&mut world, job("job-1", "implement", "failed", 3));
        assert_eq!(
            advice(&world.view, &world.config, &run("failed"), None, world.now)["reason"],
            json!("Attempt limit reached; create a follow-up task")
        );
        assert_eq!(
            advice(&world.view, &world.config, &run("running"), None, world.now)["reason"],
            json!("Only the current failed stage can be retried")
        );
        put(&mut world, job("job-2", "implement", "failed", 1));
        let two = advice(
            &world.view,
            &world.config,
            &run("failed"),
            Some(&obj(job("job-2", "implement", "failed", 1))),
            world.now,
        );
        assert_eq!(
            two["reason"],
            json!("Attempt limit reached; create a follow-up task"),
            "the group includes job-1"
        );
        put(&mut world, job("job-1", "implement", "failed", 1));
        let grouped = advice(&world.view, &world.config, &run("failed"), None, world.now);
        assert_eq!(grouped["available"], json!(true));
        assert_eq!(grouped["job_ids"], json!(["job-2", "job-1"]));
        put(&mut world, job("job-3", "test", "failed", 1));
        assert_eq!(
            advice(&world.view, &world.config, &run("failed"), None, world.now)["reason"],
            json!("Multiple failed implementation stages require a new recovery plan")
        );
        put(&mut world, job("job-4", "deploy", "failed", 1));
        assert_eq!(
            advice(&world.view, &world.config, &run("failed"), None, world.now)["reason"],
            json!("Publication outcomes require reconciliation before retrying")
        );
        let answer =
            obj(json!({"id": "job-5", "run_id": "run-1", "stage": "answer", "status": "failed", "attempt": 1}));
        assert_eq!(
            advice(&world.view, &world.config, &run("failed"), Some(&answer), world.now)["reason"],
            json!("This answer requires separate source reconciliation")
        );
        let deleted = obj(json!({"id": "run-1", "task_deleted": true}));
        assert_eq!(
            advice(&world.view, &world.config, &deleted, None, world.now)["available"],
            json!(false)
        );
        let queued_dep = obj(
            json!({"id": "job-6", "stage": "implement", "status": "failed", "attempt": 1, "depends_on": ["job-x"]}),
        );
        assert_eq!(
            retry_blocker(&queued_dep, &[], 3),
            Some("Successful prerequisite checkpoints are required")
        );
        let unstarted = obj(json!({"attempt": 0, "dispatch_blocked": true}));
        assert_eq!(retry_blocker(&unstarted, &[], 3), None);
    }

    // COMPUTER-USE-REQUEST-01: claims given back before anything ran (an app waiting for the owner, a busy screen, a
    // settings flip) spend no attempt, so they never exhaust the owner's retry.
    #[test]
    fn requeues_that_never_ran_do_not_count_against_the_retry_limit() {
        let waited = obj(
            json!({"id": "job-7", "stage": "implement", "status": "failed", "attempt": 5,
            "attempt_history": [
                {"attempt": 1, "reason": "computer_use_unsettled", "repeats": 2},
                {"attempt": 4, "reason": "screen_unavailable"},
                {"attempt": 5, "reason": "worker_failure"},
            ]}),
        );
        assert_eq!(free_requeues(&waited), 4);
        assert_eq!(retry_blocker(&waited, &[], 3), None);
        let spent = obj(
            json!({"id": "job-8", "stage": "implement", "status": "failed", "attempt": 4,
            "attempt_history": [{"attempt": 1, "reason": "computer_use_unsettled"}]}),
        );
        assert_eq!(
            retry_blocker(&spent, &[], 3),
            Some("Attempt limit reached; create a follow-up task")
        );
    }

    #[test]
    fn retry_waits_for_running_work_but_not_for_unstarted_siblings_of_a_stopped_task() {
        let run = obj(json!({"status": "failed", "cycle": 0}));
        let job = obj(json!({"id": "a", "stage": "implement", "cycle": 0}));
        let jobs = vec![
            obj(json!({"id": "a", "stage": "implement", "status": "failed"})),
            obj(json!({"id": "b", "stage": "implement", "status": "queued", "attempt": 0, "cycle": 0})),
            obj(json!({"id": "c", "stage": "implement", "status": "running", "cycle": 0})),
            obj(json!({"id": "d", "stage": "test", "status": "queued"})),
        ];
        let waits: Vec<&str> = retry_waits_for(&run, &job, &jobs)
            .iter()
            .map(|j| text(g(j, "id")))
            .collect();
        assert_eq!(waits, ["d"]);
        let running = obj(json!({"status": "running", "cycle": 0}));
        let waits: Vec<&str> = retry_waits_for(&running, &job, &jobs)
            .iter()
            .map(|j| text(g(j, "id")))
            .collect();
        assert_eq!(waits, ["b", "d"]);
    }

    #[test]
    fn cancel_finishes_the_run_and_cancels_its_open_steps_once() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        let decision = world
            .decide(Command::Operator(Cmd::Cancel { run_id: run_id.clone() }))
            .unwrap();
        assert_eq!(reply(&decision), json!({"ok": true}));
        assert!(kinds(&decision.events).contains(&"run.cancelled".to_string()));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Cancelled));
        assert_eq!(world.step_of(&run_id, "plan").status(), Some(StepStatus::Cancelled));
        let again = world.decide(Command::Operator(Cmd::Cancel { run_id })).unwrap();
        assert!(again.events.is_empty());
    }

    #[test]
    fn control_pauses_and_resumes() {
        let mut world = World::new();
        let paused = world
            .decide(Command::Operator(Cmd::Control {
                body: obj(json!({"paused": true})),
            }))
            .unwrap();
        assert_eq!(reply(&paused), json!({"ok": true, "paused": true}));
        assert_eq!(kinds(&paused.events), ["settings.fields_set", "controller.paused"]);
        assert_eq!(world.view.setting("paused"), Some(json!(true)));
        let resumed = world
            .decide(Command::Operator(Cmd::Control {
                body: obj(json!({"paused": false})),
            }))
            .unwrap();
        assert!(kinds(&resumed.events).contains(&"controller.resumed".to_string()));
        assert_eq!(
            world
                .decide(Command::Operator(Cmd::Control {
                    body: obj(json!({"paused": "yes"}))
                }))
                .map(|_| ()),
            Err(Rejection::BadRequest("paused must be boolean".into()))
        );
    }

    /// A run whose test failed after a successful implementation, ready for an owner repair.
    fn failed_test(world: &mut World) -> (String, String, String) {
        failed_test_with(world, "Add CSV export", "Tests failed: 2 errors")
    }

    /// [`failed_test`] with a chosen request and failure evidence.
    fn failed_test_with(world: &mut World, idea: &str, evidence: &str) -> (String, String, String) {
        world.project_mut().insert("max_repairs".into(), json!(0));
        let run_id = world.submit(json!({"idea": idea})).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "done"}));
        let test = world.step_of(&run_id, "test");
        world.finish(test.id(), json!({"ok": false, "summary": evidence}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        (run_id, code.id().to_string(), test.id().to_string())
    }

    #[test]
    fn an_owner_repair_queues_one_implementation_from_the_exact_test_checkpoint() {
        let mut world = World::new();
        let (run_id, code_id, test_id) = failed_test(&mut world);
        let body = obj(json!({"job_id": test_id, "idempotency_key": "r1", "instructions": "  Fix the parser  "}));
        let decision = world
            .decide(Command::Operator(Cmd::Repair {
                run_id: run_id.clone(),
                body: body.clone(),
            }))
            .unwrap();
        let response = reply(&decision);
        assert_eq!(response["new_cycle"], json!(1));
        let repair_id = response["job_id"].as_str().unwrap().to_string();
        assert!(kinds(&decision.events).contains(&"run.repair_requested".to_string()));
        let repair = world.view.step(&repair_id).unwrap();
        assert_eq!(repair.stage(), "implement");
        assert_eq!(repair.cycle.get(), Some(&1));
        assert_eq!(repair.title.as_deref(), Some("Repair test findings"));
        assert_eq!(repair.harness.as_deref(), Some("codex"));
        assert_eq!(repair.operator_repair.get().cloned(), Some(json!(true)));
        assert_eq!(repair.repair_from_job_id.as_deref(), Some(test_id.as_str()));
        assert_eq!(repair.repair_checkpoint_job_id.as_deref(), Some(test_id.as_str()));
        assert_eq!(repair.repair_checkpoint_head.as_deref(), Some(A40));
        let prompt = repair.prompt.as_deref().unwrap();
        assert!(prompt.starts_with("Perform exactly one owner-requested repair"));
        assert!(prompt.contains("Owner repair instructions:\nFix the parser\n"));
        assert!(prompt.contains(&format!(
            "Exact test checkpoint:\n{{\"test_job_id\": \"{test_id}\", \"base_commit\": \"{A40}\", \"head\": \"{A40}\", \"source_context\": null, \"target_branch\": null}}"
        )));
        assert!(prompt.ends_with("Failed test evidence:\nTests failed: 2 errors"));
        let run = world.run(&run_id);
        assert_eq!(run.status(), Some(RunStatus::Running));
        assert_eq!(run.cycle.get(), Some(&1));
        assert_eq!(run.operator_repair_origin_job_id.as_deref(), Some(test_id.as_str()));
        assert_eq!(run.operator_repair_counts.get().cloned().unwrap()[&test_id], json!(1));
        assert_eq!(response["run"]["id"], json!(run_id));
        assert_eq!(response["job"]["id"], json!(repair_id));
        assert!(response["job"].get("lease_token").is_none());
        // The receipt replays; other instructions under the same key are refused.
        let replay = world
            .decide(Command::Operator(Cmd::Repair {
                run_id: run_id.clone(),
                body,
            }))
            .unwrap();
        assert!(replay.events.is_empty());
        assert_eq!(reply(&replay), response);
        let changed = obj(json!({"job_id": test_id, "idempotency_key": "r1", "instructions": "Other"}));
        assert_eq!(
            world
                .decide(Command::Operator(Cmd::Repair {
                    run_id: run_id.clone(),
                    body: changed
                }))
                .map(|_| ()),
            Err(Rejection::Conflict(
                "Repair idempotency key was already used for a different request".into()
            ))
        );
        // The new implementation runs trusted tests, then an independent review.
        world.finish(&repair_id, json!({"ok": true, "summary": "Repaired"}));
        let test2 = world.step_of(&run_id, "test");
        assert_ne!(test2.id(), test_id);
        assert_eq!(test2.depends_on.get().cloned(), Some(vec![repair_id.clone()]));
        let _ = code_id;
    }

    #[test]
    fn repair_refuses_bad_bodies_old_cycles_unstarted_failures_active_work_and_missing_checkpoints() {
        let mut world = World::new();
        let (run_id, code_id, test_id) = failed_test(&mut world);
        let attempt = |world: &mut World, body: Value| {
            world
                .decide(Command::Operator(Cmd::Repair {
                    run_id: run_id.clone(),
                    body: obj(body),
                }))
                .map(|_| ())
        };
        assert_eq!(
            attempt(
                &mut world,
                json!({"job_id": test_id, "idempotency_key": "k", "extra": 1})
            ),
            Err(Rejection::BadRequest(
                "Repair accepts job_id, idempotency_key and optional instructions".into()
            ))
        );
        assert_eq!(
            attempt(
                &mut world,
                json!({"job_id": test_id, "idempotency_key": "k", "instructions": "x".repeat(12_001)})
            ),
            Err(Rejection::BadRequest(
                "Repair instructions must contain at most 12000 characters".into()
            ))
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": code_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Repair requires an executed failed test or review in a failed/blocked run".into()
            ))
        );
        world.view.put(
            &Step::from_v1(
                &json!({"id": "job-q", "run_id": run_id, "stage": "review", "status": "queued", "cycle": 0}),
            )
            .unwrap(),
        );
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Wait for active workflow jobs before requesting repair".into()
            ))
        );
        world.view.put(
            &Step::from_v1(
                &json!({"id": "job-q", "run_id": run_id, "stage": "review", "status": "cancelled", "cycle": 0}),
            )
            .unwrap(),
        );
        // A changed test source needs its stored bundle.
        let mut test = world.view.step(&test_id).unwrap();
        test.result
            .get_mut()
            .unwrap()
            .insert("data".into(), json!({"git": {"base_commit": A40, "head": B40}}));
        world.view.put(&test);
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Changed test source requires its stored bundle before repair".into()
            ))
        );
        test.result.get_mut().unwrap().insert("data".into(),
            json!({"git": {"base_commit": A40, "head": B40, "bundle": {"id": "art-1", "base_commit": A40, "head": B40, "sha256": "s"}}}));
        world.view.put(&test);
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k"})),
            Err(Rejection::Conflict(
                "Repair requires the stored, checksum-verified test bundle".into()
            ))
        );
        world.view.put_doc(EntityDoc {
            kind: ARTIFACT_KIND,
            id: "art-1".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "art-1", "run_id": run_id, "project": "demo", "job_id": test_id, "kind": "git_bundle",
                "sha256": "s", "size": 10}),
        });
        let ok = world
            .decide(Command::Operator(Cmd::Repair {
                run_id: run_id.clone(),
                body: obj(json!({"job_id": test_id, "idempotency_key": "k"})),
            }))
            .unwrap();
        let repair = world.view.step(reply(&ok)["job_id"].as_str().unwrap()).unwrap();
        assert_eq!(repair.repair_bundle.get().cloned().unwrap()["id"], json!("art-1"));
        // The new cycle is current; the old test can no longer be repaired.
        let mut run = world.run(&run_id);
        run.status.set(RunStatus::Failed);
        world.view.put(&run);
        let mut repaired = world.view.step(repair.id()).unwrap();
        repaired.status.set(StepStatus::Cancelled);
        world.view.put(&repaired);
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k3"})),
            Err(Rejection::Conflict(
                "Only the current failed cycle can be repaired".into()
            ))
        );
        // Three owner repairs per origin, then a new task.
        let mut run = world.run(&run_id);
        run.cycle.set(0);
        run.operator_repair_counts.set(obj(json!({test_id.clone(): 3})));
        world.view.put(&run);
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k4"})),
            Err(Rejection::Conflict(
                "This repair source has reached its three owner repair cycles".into()
            ))
        );
        run.cycle.set(10);
        world.view.put(&run);
        let mut test = world.view.step(&test_id).unwrap();
        test.cycle.set(10);
        world.view.put(&test);
        assert_eq!(
            attempt(&mut world, json!({"job_id": test_id, "idempotency_key": "k5"})),
            Err(Rejection::Conflict(
                "Owner repair cycle limit reached; create a new task".into()
            ))
        );
    }

    #[test]
    fn a_review_repair_needs_its_one_successful_test_checkpoint() {
        let mut world = World::new();
        world.project_mut().insert("max_repairs".into(), json!(0));
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "done"}));
        let test = world.step_of(&run_id, "test");
        world.finish(test.id(), tests_ok());
        let review = world.step_of(&run_id, "review");
        world.finish(review.id(), json!({"ok": false, "summary": "Missing edge case [P1]"}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        let body = obj(json!({"job_id": review.id(), "idempotency_key": "rv"}));
        let response = reply(
            &world
                .decide(Command::Operator(Cmd::Repair {
                    run_id: run_id.clone(),
                    body,
                }))
                .unwrap(),
        );
        let repair = world.view.step(response["job_id"].as_str().unwrap()).unwrap();
        assert_eq!(repair.title.as_deref(), Some("Repair review findings"));
        assert_eq!(repair.repair_checkpoint_job_id.as_deref(), Some(test.id()));
        assert!(
            repair
                .prompt
                .as_deref()
                .unwrap()
                .ends_with("Failed review evidence:\nMissing edge case [P1]")
        );
    }

    /// An owner repair of a failed test with this request, instructions and evidence: the new prompt, or the
    /// refusal.
    fn owner_repair_prompt(idea: &str, instructions: &str, evidence: &str) -> Result<String, Rejection> {
        let mut world = World::new();
        let (run_id, _, test_id) = failed_test_with(&mut world, idea, evidence);
        let body = obj(json!({"job_id": test_id, "idempotency_key": "r1", "instructions": instructions}));
        let decision = world.decide(Command::Operator(Cmd::Repair { run_id, body }))?;
        let repair = world.view.step(reply(&decision)["job_id"].as_str().unwrap()).unwrap();
        Ok(repair.prompt.as_deref().unwrap().to_string())
    }

    #[test]
    fn the_owner_repair_prompt_clips_evidence_and_keeps_a_five_hundred_character_floor() {
        // Short request: the evidence is clipped to 8,000 characters.
        let prompt = owner_repair_prompt("Add CSV export", "Fix it", &"E".repeat(8_001)).unwrap();
        assert!(prompt.ends_with(&format!("evidence:\n{}", "E".repeat(OWNER_REPAIR_EVIDENCE_LIMIT))));
        let prefix = py::len(&prompt) - OWNER_REPAIR_EVIDENCE_LIMIT;
        // Grow the request and instructions until exactly 500 characters of budget remain.
        let grow = OWNER_REPAIR_PROMPT_BUDGET - 500 - prefix;
        let idea_extra = grow.min(18_000);
        let idea = format!("Add CSV export{}", "I".repeat(idea_extra));
        let instructions = format!("Fix it{}", "x".repeat(grow - idea_extra));
        let evidence = "E".repeat(8_001);
        let prompt = owner_repair_prompt(&idea, &instructions, &evidence).unwrap();
        assert_eq!(py::len(&prompt), OWNER_REPAIR_PROMPT_BUDGET);
        assert!(prompt.ends_with(&format!("evidence:\n{}", "E".repeat(500))));
        // One character more leaves 499 and is refused.
        assert_eq!(
            owner_repair_prompt(&idea, &format!("{instructions}x"), &evidence),
            Err(bad(
                "Original request and repair instructions are too long together; shorten repair instructions"
            ))
        );
    }

    #[test]
    fn a_retried_attempt_keeps_four_thousand_characters_of_its_summary() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": false, "summary": "S".repeat(4_001)}));
        let body = obj(json!({"job_id": code.id(), "idempotency_key": "retry-1"}));
        world.decide(Command::Operator(Cmd::Retry { run_id, body })).unwrap();
        let history = world
            .view
            .step(code.id())
            .unwrap()
            .attempt_history
            .get()
            .cloned()
            .unwrap();
        assert_eq!(history[0]["summary"], json!("S".repeat(4_000)));
    }

    /// Links the run to a lane card as v1's board would: the run in lane mode with the card's id and assignee, and
    /// the card in `lane` pointing at the run.
    fn link_lane_card(world: &mut World, run_id: &str, lane: &str, card: Value) {
        let mut doc = json!({"id": "card-1", "project": "demo", "title": "Feature", "lane": lane,
            "status": "failed", "run_id": run_id, "revision": 0, "autopilot": true});
        if let (Some(d), Some(extra)) = (doc.as_object_mut(), card.as_object()) {
            d.extend(extra.clone());
        }
        world.view.put(&Card::from_v1(&doc).unwrap());
        let mut run = world.run(run_id).to_v1();
        let map = run.as_object_mut().unwrap();
        map.insert("execution_mode".into(), json!("lane"));
        map.insert("card_id".into(), json!("card-1"));
        map.insert("autopilot".into(), json!(true));
        map.insert("assignee".into(), doc["assignee"].clone());
        map.insert("requested_lane".into(), json!("review"));
        world.view.put(&Run::from_v1(&run).unwrap());
    }

    fn card_v1(world: &World) -> Value {
        world.view.card("card-1").unwrap().to_v1()
    }

    // v1 `test_retry.py::test_lane_retry_restores_current_stage_without_creating_a_new_run`.
    #[test]
    fn a_lane_retry_restores_the_current_stage_without_a_new_run() {
        let mut world = World::new();
        world.project_mut().insert("max_attempts".into(), json!(1));
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        let planner = world.step_of(&run_id, "plan");
        world.finish(planner.id(), json!({"ok": false, "summary": "Startup failed"}));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Failed));
        link_lane_card(&mut world, &run_id, "plan", json!({}));
        let body = obj(json!({"job_id": planner.id(), "idempotency_key": "manual"}));
        let decision = world
            .decide(Command::Operator(Cmd::Retry {
                run_id: run_id.clone(),
                body,
            }))
            .unwrap();
        assert_eq!(reply(&decision)["status"], json!("planning"));
        let card = card_v1(&world);
        assert_eq!(card["run_id"], json!(run_id));
        assert_eq!(card["lane"], json!("plan"));
        assert_eq!(card["requested_lane"], json!("plan"));
        let run = world.run(&run_id).to_v1();
        assert_eq!(run["status"], json!("planning"));
        assert_eq!(run["requested_lane"], json!("plan"));
        assert_eq!(world.steps(&run_id).iter().filter(|s| s.stage() == "plan").count(), 1);
    }

    // v1 `test_operator_repair.py::test_failed_test_repair_and_current_card_assignment_are_honored`.
    #[test]
    fn a_lane_repair_honours_the_cards_explicit_assignment() {
        let mut world = World::new();
        let (run_id, _, test_id) = failed_test(&mut world);
        world.project_mut().insert("repair_harness".into(), json!("codex"));
        link_lane_card(
            &mut world,
            &run_id,
            "test",
            json!({"assignment_explicit": true, "assignee": {"harness": "claude", "worker_id": "worker"}}),
        );
        let body = obj(json!({"job_id": test_id, "idempotency_key": "repair"}));
        let decision = world
            .decide(Command::Operator(Cmd::Repair {
                run_id: run_id.clone(),
                body,
            }))
            .unwrap();
        let repair = world
            .view
            .step(reply(&decision)["job_id"].as_str().unwrap())
            .unwrap()
            .to_v1();
        assert_eq!(repair["harness"], json!("claude"));
        assert_eq!(repair["requirements"]["worker_id"], json!("worker"));
        let card = card_v1(&world);
        assert_eq!(
            (&card["run_id"], &card["lane"], &card["autopilot"]),
            (&json!(run_id), &json!("implement"), &json!(true))
        );
        let run = world.run(&run_id).to_v1();
        assert_eq!(run["status"], json!("implementing"));
        assert_eq!(run["requested_lane"], json!("implement"));
        // A card linked to another run refuses the repair.
        let mut world = World::new();
        let (run_id, _, test_id) = failed_test(&mut world);
        link_lane_card(&mut world, &run_id, "test", json!({}));
        let mut card = card_v1(&world);
        card["run_id"] = json!("run-other");
        world.view.put(&Card::from_v1(&card).unwrap());
        let body = obj(json!({"job_id": test_id, "idempotency_key": "repair"}));
        assert_eq!(
            world
                .decide(Command::Operator(Cmd::Repair { run_id, body }))
                .map(|_| ()),
            Err(conflict("Repair requires the card's current linked workflow"))
        );
    }

    #[test]
    fn checkpoint_json_keeps_v1_key_order() {
        let text = checkpoint_json(
            &json!("job-1"),
            &json!(A40),
            &json!(B40),
            &json!({"branch": "main", "github_repo": "acme/demo"}),
            &json!("main"),
        );
        assert_eq!(
            text,
            format!(
                "{{\"test_job_id\": \"job-1\", \"base_commit\": \"{A40}\", \"head\": \"{B40}\", \"source_context\": \
                {{\"github_repo\": \"acme/demo\", \"branch\": \"main\"}}, \"target_branch\": \"main\"}}"
            )
        );
    }
}
