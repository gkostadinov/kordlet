//! Pending pull requests: waiting on a known PR and stopping.
//!
//! - [`wait`] is `_publication_wait` (`controller.py:1206-1255`): it queues the same step again for the same known
//!   PR, without inference. It polls every 120 s, at most 90 polls and for at most 3 hours from the first pending
//!   answer, and at most 100 attempts; past any of those it stops for the owner. The anchor never changes after the
//!   first pending answer, and an attempted merge whose outcome is unknown is never queued again (nothing here
//!   requeues a step that has no exact pending anchor).
//! - [`stop`] is `_publication_stop` (`controller.py:1197-1204`): the step is blocked, the run waits for the owner.
//!
//! The poll counters are written to the `volatile` table (see `state.rs`); everything else is a field change of the
//! step and the run, plus v1's `publication.waiting` and `publication.wait_stopped` events.
//!
//! # Integration contract
//!
//! What P1-02 (claim, complete, expiry) and P1-12 must meet when they call this module:
//!
//! - **The volatile key.** The counters are the volatile row `publication_polling` under the merge step, read
//!   through `state::polling`, never a step field. P1-02's `expiry::recover` (v1 `controller.py:958-968`) and
//!   claim (v1 736, 817-848) read them there.
//! - **The lease.** A [`WaitOutcome`] that queues the step again does not drop the step's lease. The caller drops
//!   it in the same decision, as v1's requeue leaves the job without a worker.
//! - **The base of the field diff.** [`wait_with`] diffs against the `step` it is given and [`stop_with`] against
//!   the stored step. A caller that holds an in-memory, changed step (v1 1411-1429, 1442, 1465) first applies its
//!   own events with `engine::on_top` and passes the step as stored after them; otherwise its changes are lost.
//! - **What stays with the caller.** The anchor's completion update (`pending: false, phase: "completed"`, v1
//!   1456-1459) and the `publication-completion:*` receipt (v1 1431, `state::completion_receipt_key`) are written by
//!   P1-02's complete, not here.

use kordlet_types::NewEvent;
use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, Rejection, VolatileOp, on_top};
use crate::entities::run::{BlockCause, Run, RunStatus, truthy};
use crate::entities::settings;
use crate::entities::step::{self, Step};
use crate::publication::state::{
    ATTEMPT_CEILING, DomainSeams, MAX_POLLS, MAX_WAIT_SECONDS, POLL_SECONDS, POLLING_KEY, Seams,
    VERIFICATION_WINDOW_SECONDS, bad, float, get, get_or_empty, polling, seconds, v1_now,
};
use crate::publication::validate::validate_with;
use crate::view::{fields_set, put, v1_event};

/// The summary of a stop when the poll budget is spent (`controller.py:1228`).
pub const EXHAUSTED_SUMMARY: &str = "GitHub check waiting reached its limit; owner reconciliation can verify an already merged PR, but cannot restart automatic polling";

/// What `_publication_wait` did.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitOutcome {
    /// v1 returned `False`: an owner's answer that does not validate, a cancelled run, or an owner's answer past the
    /// budget. Nothing changes.
    NotResumed,
    /// v1 returned `True` after queuing the step again.
    Waiting(Decision),
    /// v1 returned `True` after stopping for the owner (the budget was spent).
    Stopped(Decision),
}

impl WaitOutcome {
    /// v1's return value.
    pub fn resumed(&self) -> bool {
        !matches!(self, WaitOutcome::NotResumed)
    }

    /// The decision; empty for [`WaitOutcome::NotResumed`].
    pub fn into_decision(self) -> Decision {
        match self {
            WaitOutcome::NotResumed => Decision::empty(),
            WaitOutcome::Waiting(d) | WaitOutcome::Stopped(d) => d,
        }
    }
}

/// v1 `_publication_wait(run, job, result, operator=...)`: queue the same known PR again under the caller's
/// transaction. `result` defaults to the step's stored result. A decision with no events is v1's `False` (see
/// [`wait_outcome`] for the typed answer); a worker's answer that does not validate is v1's `ValueError`.
pub fn wait(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    result: Option<&Map<String, Value>>,
    operator: bool,
) -> Result<Decision, Rejection> {
    wait_outcome(ctx, run, step, result, operator).map(WaitOutcome::into_decision)
}

/// [`wait`] with the typed outcome.
pub fn wait_outcome(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    result: Option<&Map<String, Value>>,
    operator: bool,
) -> Result<WaitOutcome, Rejection> {
    wait_with(&DomainSeams, ctx, run, step, result, operator)
}

/// [`wait_outcome`] with explicit collaborators.
pub fn wait_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    result: Option<&Map<String, Value>>,
    operator: bool,
) -> Result<WaitOutcome, Rejection> {
    let stored = step.result.get().cloned().unwrap_or_default();
    let result = result.cloned().unwrap_or(stored);
    let anchor = match validate_with(seams, ctx.view, ctx.config, run, step, &result, operator, ctx.now) {
        Ok(anchor) => anchor,
        Err(_) if operator => return Ok(WaitOutcome::NotResumed),
        Err(e) => return Err(e),
    };
    if run.status() == Some(RunStatus::Cancelled) {
        return Ok(WaitOutcome::NotResumed);
    }
    let now_s = seconds(ctx.now);
    let counters = polling(ctx.view, step).unwrap_or_else(|| json!({}));
    let number = |key: &str| -> Result<Option<f64>, Rejection> {
        match get(&counters, key) {
            None => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|_| !v.is_boolean())
                .map(Some)
                .ok_or_else(|| bad("Invalid publication polling state")),
        }
    };
    if !counters.is_object() {
        return Err(bad("Invalid publication polling state"));
    }
    let first = number("first_pending_at")?.unwrap_or(now_s);
    let polls_value = get(&counters, "polls").cloned().unwrap_or(json!(0));
    let polls = number("polls")?.unwrap_or(0.0);
    let deadline = number("deadline")?.unwrap_or(first + MAX_WAIT_SECONDS);
    let attempt = step.attempt();
    let exhausted = polls >= MAX_POLLS as f64 || now_s >= deadline || attempt >= ATTEMPT_CEILING;
    let confirmed_merged = get(
        get_or_empty(
            get_or_empty(&Value::Object(result.clone()), "data"),
            "publication_pending",
        ),
        "confirmed_merged",
    ) == Some(&Value::Bool(true));
    let used = step.ext.get("operator_verification_used").is_some_and(truthy);
    let verification_only = exhausted && operator && confirmed_merged && !used && attempt < ATTEMPT_CEILING;
    if (exhausted && !verification_only) || step.publication_verification_only.get() == Some(&true) {
        if operator {
            return Ok(WaitOutcome::NotResumed);
        }
        let mut job = step.clone();
        job.publication_pending.set(anchor);
        let events = stop_with(seams, ctx, run, &job, step, EXHAUSTED_SUMMARY);
        return Ok(WaitOutcome::Stopped(Decision::events(events)));
    }

    let mut events = Vec::new();
    let mut new_run = run.clone();
    events.extend(clear_owner_recovery(ctx, &mut new_run, step));

    let mut job = step.clone();
    let job_doc = step.to_v1();
    let summary_text: String = get_or_empty(&job_doc, "result")
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(4000)
        .collect();
    let previous = json!({
        "worker_id": get(&job_doc, "worker_id").cloned().unwrap_or(Value::Null),
        "machine": get(&job_doc, "machine").cloned().unwrap_or(Value::Null),
        "harness": get(&job_doc, "harness").cloned().unwrap_or(Value::Null),
        "attempt": get(&job_doc, "attempt").cloned().ok_or_else(|| bad("attempt"))?,
        "reason": if operator { "operator_publication_reconcile" } else { "publication_pending" },
        "summary": summary_text,
        "result": get(&job_doc, "result").cloned().unwrap_or_else(|| json!({})),
    });
    let mut history = job.attempt_history.get().cloned().unwrap_or_default();
    history.push(previous);
    job.attempt_history.set(history);
    let not_before = if operator { now_s } else { now_s + POLL_SECONDS };
    let next_polls = if verification_only {
        polls_value
    } else if let Some(n) = polls_value.as_i64() {
        json!(n + 1)
    } else {
        float(polls + 1.0)
    };
    job.status.set(step::StepStatus::Queued);
    job.worker_id.set_null();
    job.lease_token.set_null();
    job.lease_until.set_null();
    job.routing.set(json!({}));
    job.publication_pending.set(anchor.clone());
    match serde_json::Number::from_f64(not_before) {
        Some(n) => job.publication_not_before.set(n),
        None => return Err(bad("Invalid publication time")),
    }
    if verification_only {
        job.publication_verification_only.set(true);
        job.ext
            .insert("operator_verification_used".to_string(), Value::Bool(true));
        match serde_json::Number::from_f64(now_s + VERIFICATION_WINDOW_SECONDS) {
            Some(n) => job.operator_verification_until.set(n),
            None => return Err(bad("Invalid publication time")),
        }
    }
    for key in [
        "routing_pending",
        "started_at",
        "completed_at",
        "result_hash",
        "lease_token_sha256",
    ] {
        job.unset(key);
    }
    // The counters live in the volatile table; an imported document's copy is dropped.
    job.unset(POLLING_KEY);
    events.extend(put(Some(step), &job));
    let counters = json!({"first_pending_at": float(first), "deadline": float(deadline), "polls": next_polls});
    let volatile = vec![VolatileOp {
        kind: step::KIND,
        id: step.id().to_string(),
        key: POLLING_KEY.to_string(),
        value: Some(counters),
    }];

    let summary = if operator {
        "Verifying the known GitHub PR"
    } else {
        "Waiting for GitHub checks on the existing PR"
    };
    let pr_number = get(&anchor, "pr_number").cloned().unwrap_or(Value::Null);
    let updated_at = v1_now(ctx.now);
    new_run.status.set(RunStatus::Merging);
    new_run.summary.set(summary.to_string());
    new_run.updated_at.set(updated_at.clone());
    new_run.publication_wait.set(json!({
        "status": "waiting", "job_id": step.id(), "pr_number": pr_number, "summary": summary,
        "not_before": float(not_before), "attempt": next_polls.clone(), "limit": MAX_POLLS,
        "updated_at": updated_at,
    }));
    // One field change against the stored run, so the cleared recovery notice is part of it.
    events.extend(put(Some(run), &new_run));
    let mut data = Map::new();
    data.insert("job_id".into(), json!(step.id()));
    data.insert("pr_number".into(), pr_number);
    data.insert("not_before".into(), float(not_before));
    data.insert("poll".into(), next_polls.clone());
    data.insert("limit".into(), json!(MAX_POLLS));
    data.insert("operator".into(), json!(operator));
    data.insert("verification_only".into(), json!(verification_only));
    events.extend(v1_event("publication.waiting", data, Some(run.id())));
    Ok(WaitOutcome::Waiting(Decision {
        events,
        volatile,
        ..Decision::empty()
    }))
}

/// v1 `_clear_owner_recovery(run, job)` (`controller.py:2192-2202`, without `retry`): drop this failure's automatic
/// notice from the run and its waiting entry from the run's recovery ledger. Changes `run` in place and returns
/// the ledger's field change, if any.
fn clear_owner_recovery(ctx: &Ctx<'_>, run: &mut Run, step: &Step) -> Vec<NewEvent> {
    let mut events = Vec::new();
    let doc = run.to_v1();
    if get(get_or_empty(&doc, "recovery"), "job_id").and_then(Value::as_str) == Some(step.id()) {
        run.unset("recovery");
    }
    let key = format!("recovery:{}", run.id());
    if let Some(Value::Object(mut state)) = ctx.view.setting(&key)
        && let Some(Value::Object(waiting)) = state.get_mut("waiting")
        && waiting.remove(step.id()).is_some()
    {
        events.push(settings::put(&key, Value::Object(state)));
    }
    events
}

/// v1 `_publication_stop(run, job, summary)`: block the step, record that the run needs the owner, finish the run
/// as `blocked` (cause `PublicationStopped`) and write `publication.wait_stopped`.
pub fn stop(ctx: &mut Ctx<'_>, run: &Run, step: &Step, summary: &str) -> Vec<NewEvent> {
    stop_with(&DomainSeams, ctx, run, step, step, summary)
}

/// [`stop`] with explicit collaborators. `job` is the step as the caller changed it; `stored` is the step as the
/// view holds it, which the field change is computed against.
pub fn stop_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run: &Run,
    job: &Step,
    stored: &Step,
    summary: &str,
) -> Vec<NewEvent> {
    let now = v1_now(ctx.now);
    let mut blocked = job.clone();
    blocked.status.set(step::StepStatus::Blocked);
    blocked.completed_at.set(now.clone());
    blocked.unset("routing_pending");
    let mut events: Vec<NewEvent> = put(Some(stored), &blocked).into_iter().collect();
    let pr_number = blocked
        .publication_pending
        .get()
        .and_then(|p| get(p, "pr_number"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut waiting_run = run.clone();
    waiting_run.publication_wait.set(json!({
        "status": "needs_owner", "job_id": job.id(), "summary": summary, "pr_number": pr_number, "updated_at": now,
    }));
    let mut set = Map::new();
    set.insert(
        "publication_wait".to_string(),
        waiting_run.publication_wait.get().cloned().unwrap_or(Value::Null),
    );
    let run_change = fields_set(crate::entities::run::KIND, run.id(), set, Vec::new());
    events.push(run_change);
    let finished = on_top(ctx, &events, |c| {
        seams.finish_run(
            c,
            &waiting_run,
            RunStatus::Blocked,
            summary,
            Some(BlockCause::PublicationStopped),
        )
    });
    events.extend(finished);
    let mut data = Map::new();
    data.insert("job_id".into(), json!(job.id()));
    data.insert("reason".into(), json!(summary));
    events.extend(v1_event("publication.wait_stopped", data, Some(run.id())));
    events
}
