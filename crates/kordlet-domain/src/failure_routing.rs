//! Failure routing (`_failure`, `controller.py:2033-2123`): what a failed step does to its run.
//!
//! In v1's order: an environment deploy and a brainstorm follow-up go to their owners; a merge a stopping worker
//! never ran is retried up to three times; a CI repair refused on authority, integrity or configuration blocks; the
//! recovery engine gets its turn; a merge or deploy that did not confirm blocks for reconciliation; review evidence
//! that is unavailable blocks; a dependency setup failure fails the run; an agent that was unavailable is retried on
//! another attempt; a failed test or review is repaired while `cycle < min(10, max_repairs or 6)`; a plan or
//! implementation is retried while attempts remain; anything else fails the run and cancels its queued steps.
//!
//! Before all of that, a step the flip carried across with its lease is requeued once when its worker could not reach
//! a controller during the swap ([`requeue_after_flip`]): v1 fails such a step after its own crash too, but a flip is
//! planned and must not fail work. Then a computer-use step whose worker's screen guard stopped or refused its session
//! goes back to the queue to wait for the screen ([`requeue_for_screen`]): the owner using their own screen is not a
//! failure of the work.

use kordlet_types::{EntityKind, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Rejection, on_top};
use crate::entities::run::{BlockCause, Run, RunStatus};
use crate::entities::step::{self, Step};
use crate::operator::retry_rows;
use crate::pipeline::{
    self, Row, StepOptions, event, finish, g, int_or, lane_state, obj_at, on_top_mut, recovery_enabled, text, v1_now,
    work_block_reason,
};
use crate::plan::py;

/// v1's `REPAIR_CYCLE_CEILING` (`swarmhub/recovery.py:31`).
pub const REPAIR_CYCLE_CEILING: i64 = crate::operator::REPAIR_CYCLE_CEILING;
/// v1's `DEFAULT_POLICY["max_code_repairs"]` (`swarmhub/recovery.py:24`): the default `max_repairs`.
pub const DEFAULT_MAX_REPAIRS: i64 = 6;
/// A merge a stopping worker took and never ran is retried until this many such interruptions (`controller.py:2053`).
pub const MERGE_INTERRUPTIONS: usize = 3;
/// Failure categories that mean the agent or its provider was unavailable (`controller.py:2040, 2082`).
pub const AVAILABILITY: [&str; 6] = ["authentication", "quota", "model", "network", "sandbox", "runtime"];

/// The entity kind of a flip's record of the jobs it carried across with their leases. It is v2-only: no v1 table
/// holds it, so a handback never mirrors it.
pub const FLIP_KIND: EntityKind = EntityKind::new("flip");
/// The id of the last flip's record ([`carried_event`]).
pub const CARRIED_ID: &str = "carried";
/// The step field that records a requeue after a flip; a step is requeued so at most once.
pub const REQUEUED_AFTER_FLIP: &str = "requeued_after_flip";
/// The reasons v1 reads as a transport failure (`swarmhub/recovery.py` `_TRANSPORT`).
pub const TRANSPORT: [&str; 6] = [
    "transport",
    "transport_unavailable",
    "fetch_unavailable",
    "controller_unavailable",
    "timeout",
    "network",
];

/// How long after the acquire a carried job's transport failure is still the swap's, at least: the bind, the Rust
/// controller's start and the v1 worker's retry backoff all come after the acquire. The flip uses the longer of this
/// and v1's lease plus the swap budget.
pub const CARRIED_WINDOW_S: i64 = 300;

/// The fields that say a step holds a publication: its lease context, a publication pending or being polled, one
/// observed, or a verification of one.
const PUBLICATION_FIELDS: [&str; 5] = [
    "publication_lease_context",
    "publication_pending",
    "publication_polling",
    "observed_publication",
    "publication_verification_only",
];

/// Whether a step's outcome may be outside already: a merge, a deploy, an environment step or a step holding a
/// publication. Such a step is never requeued after a flip: v1 reconciles its outcome before anything runs it again.
pub fn may_have_published(job: &Row) -> bool {
    matches!(job.str("stage"), "merge" | "deploy")
        || job.truthy("environment")
        || PUBLICATION_FIELDS.iter().any(|k| job.truthy(k))
}

/// The attempt limit `cap` puts on a step (`min(max_attempts, cap)`, as a brainstorm's retries are counted), with the
/// attempts a requeue after a flip or for the screen added kept on top of it: those interruptions do not use up one
/// of the capped attempts.
pub fn capped_attempts(job: &Value, cap: i64) -> i64 {
    let max = job.get("max_attempts").and_then(Value::as_i64).unwrap_or(1);
    let screen = job
        .get("attempt_history")
        .and_then(Value::as_array)
        .map_or(0, |history| {
            history
                .iter()
                .filter(|h| h.get("reason").and_then(Value::as_str) == Some("screen_unavailable"))
                .count() as i64
        });
    let requeued = i64::from(job.get(REQUEUED_AFTER_FLIP).is_some_and(|r| !r.is_null())) + screen;
    (max - requeued).min(cap) + requeued
}

/// The flip's record of the jobs it carried across (`kordlet_compat_v1::flip`, journaled with
/// `system.authority_acquired`): the epoch it took, when, until when a carried job's transport failure is the swap's,
/// and each carried job id with the attempt it carried (`attempts`).
pub fn carried_event(epoch: i64, acquired: TsUs, until: TsUs, jobs: &[(String, i64)]) -> NewEvent {
    let mut set = Map::new();
    set.insert("epoch".into(), json!(epoch));
    set.insert("acquired_at_us".into(), json!(acquired.0));
    set.insert("until_us".into(), json!(until.0));
    set.insert("jobs".into(), json!(jobs.iter().map(|(id, _)| id).collect::<Vec<_>>()));
    let attempts: Map<String, Value> = jobs.iter().map(|(id, n)| (id.clone(), json!(n))).collect();
    set.insert("attempts".into(), Value::Object(attempts));
    crate::view::fields_set(FLIP_KIND, CARRIED_ID, set, Vec::new())
}

/// A step the last flip carried across with its lease, whose carried attempt failed because its worker could not
/// reach a controller (category `network`, a [`TRANSPORT`] reason) while authority moved: within the record's window,
/// and once per step, it goes back to the queue instead of failing. Its checkpoint, dependencies and harness are
/// kept; its lease and dispatch block are cleared; the attempt is recorded in `attempt_history` with the reason
/// `requeued_after_flip`, [`REQUEUED_AFTER_FLIP`] is set, and `job.failover_queued` shows it on the timeline.
///
/// The requeued attempt does not count against `max_attempts`: it never ran to an outcome of its own, so
/// `max_attempts` rises by one. Its number is not reused: the next claim takes the next number, as v1's would, since a
/// v1 worker names the attempt's worktree branch by it and a reused number collides with the branch the carried
/// attempt left. The history entry keeps the number it was carried with. A run whose work is blocked blocks the step
/// and the run, as v1's `_retry` does, while the step has attempts left; without any, v1 fails it. `None` for every
/// other failure (another attempt, another reason, past the window), for a step without attempts left in a blocked
/// run, and for a step whose outcome may be outside already ([`may_have_published`]): each is routed as v1 routes it,
/// and a merge or a deploy blocks for reconciliation.
///
/// No flag guards it: only a flip writes the record, v1 never sees one, and without a flip nothing changes. The
/// handback has no counterpart: after it v1 runs, and v1 fails such a step as it does after its own crash.
pub fn requeue_after_flip(ctx: &mut Ctx<'_>, run: &mut Row, job: &mut Row) -> Option<Vec<NewEvent>> {
    let record = ctx.view.entity(FLIP_KIND, CARRIED_ID)?;
    let attempt = int_or(&job.cur, "attempt", 0);
    let carried = record
        .get("attempts")
        .and_then(|a| a.get(job.id()))
        .and_then(Value::as_i64)
        == Some(attempt);
    let until = record.get("until_us").and_then(Value::as_i64).unwrap_or(0);
    if !carried || job.truthy(REQUEUED_AFTER_FLIP) || ctx.now.0 > until || may_have_published(job) {
        return None;
    }
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let reason = text(g(&failure, "reason")).to_string();
    if text(g(&failure, "category")) != "network" || !TRANSPORT.contains(&reason.as_str()) {
        return None;
    }
    let mut out = Vec::new();
    if let Some(blocked) = work_block_reason(ctx.view, ctx.config, &run.cur, ctx.now) {
        if attempt >= int_or(&job.cur, "max_attempts", 0) {
            return None;
        }
        job.set("status", json!("blocked"));
        job.put(&mut out);
        if job.str("stage") != "answer" {
            finish(
                ctx,
                &mut out,
                run,
                RunStatus::Blocked,
                &blocked,
                Some(BlockCause::WorkBlocked),
            );
        }
        return Some(out);
    }
    let prior = job.get("result").as_object().cloned().unwrap_or_default();
    let mut previous = Map::new();
    for key in ["worker_id", "machine", "harness", "attempt"] {
        previous.insert(key.into(), job.get(key).clone());
    }
    previous.insert("reason".into(), json!(REQUEUED_AFTER_FLIP));
    previous.insert("summary".into(), json!(py::clip(&py::str(g(&prior, "summary")), 4000)));
    previous.insert("session_id".into(), g(&prior, "session_id").clone());
    let checkpoint = prior.get("data").and_then(|d| d.get("git")).cloned();
    previous.insert("checkpoint".into(), checkpoint.unwrap_or(json!({})));
    previous.insert("result".into(), Value::Object(prior));
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    history.push(Value::Object(previous.clone()));
    job.set("attempt_history", Value::Array(history));
    if let Some(max) = job.get("max_attempts").as_i64() {
        job.set("max_attempts", json!(max + 1));
    }
    job.pop("result_hash");
    job.set("status", json!("queued"));
    job.set("worker_id", Value::Null);
    job.set("lease_token", Value::Null);
    if job.cur.contains_key("lease_token_sha256") {
        job.set("lease_token_sha256", Value::Null);
    }
    job.set("lease_until", Value::Null);
    job.set("routing", json!({}));
    for key in [
        "started_at",
        "completed_at",
        "routing_pending",
        "dispatch_blocked",
        "dispatch_reason",
        "dispatch_message",
    ] {
        job.pop(key);
    }
    job.set(
        REQUEUED_AFTER_FLIP,
        json!({"epoch": record.get("epoch").cloned().unwrap_or(Value::Null), "at": v1_now(ctx.now),
               "attempt": attempt, "reason": reason}),
    );
    job.put(&mut out);
    let stage = job.str("stage").to_string();
    if stage != "answer" {
        run.set(
            "summary",
            json!(format!("Resuming {stage} after the controller change")),
        );
        run.set("updated_at", json!(v1_now(ctx.now)));
        run.put(&mut out);
    }
    event(
        &mut out,
        "job.failover_queued",
        json!({"job_id": job.id(), "previous": previous, "next_harness": job.get("harness")}),
        Some(run.id()),
    );
    Some(out)
}

/// The step field a requeue for the screen writes: `{"reason", "message", "at"}` of the last time the worker's screen
/// guard stopped or refused the step's session ([`requeue_for_screen`]), with `"until"` and `"prior_not_before"` while
/// the requeue holds the step back ([`SCREEN_HOLD_S`]).
pub const SCREEN_WAIT: &str = "screen_wait";

/// How long a step requeued for the screen is held back at most, in seconds: its `recovery_not_before`, which every
/// claim and the lane scheduler already honour, is set this far ahead, and a beat whose screen report says `free`
/// gives it back early ([`release_screen_holds`]). Without a free report the step is offered again when the hold
/// ends, and a machine whose screen is still not free refuses it again, spending no attempt: at most one refusal per
/// hold, never a loop.
pub const SCREEN_HOLD_S: i64 = 600;

/// The most held steps one beat gives back.
const SCREEN_RELEASES_PER_BEAT: usize = 16;

/// The step's screen hold while it still holds the step: [`SCREEN_WAIT`] has an `until` that is still the step's
/// `recovery_not_before` (a later recovery or quota wait is never released by a screen report).
fn own_screen_hold(doc: &Value) -> Option<&Value> {
    let wait = doc.get(SCREEN_WAIT).filter(|w| w.is_object())?;
    let until = wait.get("until").and_then(Value::as_f64)?;
    (doc.get("recovery_not_before").and_then(Value::as_f64) == Some(until)).then_some(wait)
}

/// SCREEN-GUARD-01: a beat of `worker_id` whose screen report says `free` gives back early the queued computer-use steps
/// of its projects that a requeue for the screen holds ([`SCREEN_HOLD_S`]): each gets its own not-before time back
/// (the one it had before the hold, else none). The steps go back to the queue's normal order; which machine takes one
/// is still the scheduler's, and a machine whose screen is not free refuses it again without spending an attempt.
pub fn release_screen_holds(view: &dyn crate::view::View, worker_id: &str) -> Vec<NewEvent> {
    let Some(worker) = view.worker(worker_id).map(|w| w.to_v1()) else {
        return Vec::new();
    };
    let projects = worker
        .get("projects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut events = Vec::new();
    for step in view.queued_steps() {
        if events.len() >= SCREEN_RELEASES_PER_BEAT {
            break;
        }
        let doc = step.to_v1();
        if doc.get("computer_use") != Some(&Value::Bool(true))
            || !doc.get("project").is_some_and(|p| projects.contains(p))
        {
            continue;
        }
        let Some(wait) = own_screen_hold(&doc) else { continue };
        let mut set = Map::new();
        let mut unset = Vec::new();
        match wait.get("prior_not_before").and_then(Value::as_f64) {
            Some(prior) => {
                set.insert("recovery_not_before".into(), json!(prior));
            }
            None => unset.push("recovery_not_before".to_string()),
        }
        events.push(crate::view::fields_set(step::KIND, step.id(), set, unset));
    }
    events
}

/// A computer-use step (`computer_use: true`) whose worker reports `screen_unavailable` (SCREEN-GUARD-01: the owner
/// used the screen during the session, or the screen was locked, busy or unreadable when it was to start) goes back to
/// the queue instead of failing. The guard's reason is `result.data.failure.reason`, one of
/// [`crate::command::system::SCREEN_REASONS`] (any other reads as `screen_unknown`), and its message is always the
/// controller's own words for it, never the worker's text.
///
/// As [`requeue_after_flip`]: the checkpoint, dependencies and harness are kept; the lease, routing and dispatch block
/// are cleared; the attempt is recorded in `attempt_history` with the reason `screen_unavailable`, the screen reason
/// and its message, and does not count against `max_attempts`, which rises by one (its number is not reused). No
/// recovery and no repair run: the run keeps its status, and its `summary` becomes the message (but for a follow-up
/// answer's step, which leaves the card's summary alone). The step keeps [`SCREEN_WAIT`], and `job.screen_requeued`
/// shows the requeue on the timeline. The step is held back up to [`SCREEN_HOLD_S`] (its `recovery_not_before`, unless a
/// later wait already holds it) and given back early by the first beat of one of its project's machines that reports
/// its screen `free` ([`release_screen_holds`]), so a machine whose owner is at the screen is not offered it again and
/// again.
///
/// `None` for any other failure, for a step not granted computer use, and for a step whose outcome may be outside
/// already ([`may_have_published`]: a merge, a deploy, a publication), each routed as before.
pub fn requeue_for_screen(ctx: &mut Ctx<'_>, run: &mut Row, job: &mut Row) -> Option<Vec<NewEvent>> {
    use crate::command::system::{SCREEN_UNAVAILABLE, screen_message};
    let prior = job.get("result").as_object().cloned().unwrap_or_default();
    if g(&prior, "error").as_str() != Some(SCREEN_UNAVAILABLE)
        || job.get("computer_use") != &Value::Bool(true)
        || may_have_published(job)
    {
        return None;
    }
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let reason = Some(text(g(&failure, "reason")))
        .filter(|r| screen_message(r).is_some())
        .unwrap_or("screen_unknown")
        .to_string();
    let message = screen_message(&reason).unwrap_or_default();
    let mut out = Vec::new();
    let mut previous = Map::new();
    for key in ["worker_id", "machine", "harness", "attempt"] {
        previous.insert(key.into(), job.get(key).clone());
    }
    previous.insert("reason".into(), json!(SCREEN_UNAVAILABLE));
    previous.insert("screen_reason".into(), json!(reason));
    previous.insert("message".into(), json!(message));
    previous.insert("summary".into(), json!(py::clip(&py::str(g(&prior, "summary")), 4000)));
    previous.insert("session_id".into(), g(&prior, "session_id").clone());
    let checkpoint = prior.get("data").and_then(|d| d.get("git")).cloned();
    previous.insert("checkpoint".into(), checkpoint.unwrap_or(json!({})));
    previous.insert("result".into(), Value::Object(prior));
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    history.push(Value::Object(previous));
    job.set("attempt_history", Value::Array(history));
    if let Some(max) = job.get("max_attempts").as_i64() {
        job.set("max_attempts", json!(max + 1));
    }
    job.pop("result_hash");
    job.set("status", json!("queued"));
    job.set("worker_id", Value::Null);
    job.set("lease_token", Value::Null);
    if job.cur.contains_key("lease_token_sha256") {
        job.set("lease_token_sha256", Value::Null);
    }
    job.set("lease_until", Value::Null);
    job.set("routing", json!({}));
    for key in [
        "started_at",
        "completed_at",
        "routing_pending",
        "dispatch_blocked",
        "dispatch_reason",
        "dispatch_message",
    ] {
        job.pop(key);
    }
    let mut wait = json!({"reason": reason, "message": message, "at": v1_now(ctx.now)});
    let until = (ctx.now.0.div_euclid(TsUs::SECOND) + SCREEN_HOLD_S) as f64;
    let own = job.get("recovery_not_before").as_f64();
    if own.is_none_or(|o| o < until) {
        wait["until"] = json!(until);
        wait["prior_not_before"] = own.map_or(Value::Null, |o| json!(o));
        job.set("recovery_not_before", json!(until));
    }
    job.set(SCREEN_WAIT, wait);
    job.put(&mut out);
    let stage = job.str("stage").to_string();
    if stage != "answer" {
        run.set("summary", json!(message));
        run.set("updated_at", json!(v1_now(ctx.now)));
        run.put(&mut out);
    }
    event(
        &mut out,
        "job.screen_requeued",
        json!({"job_id": job.id(), "stage": stage, "reason": reason, "message": message,
               "attempt": job.get("attempt")}),
        Some(run.id()),
    );
    Some(out)
}

/// v1 `_failure` (`controller.py:2033-2123`). The view must already hold the step's failure.
///
/// `RoleRouting`: a routed step's outcome is recorded last (`routing_policy::outcome_event`), except for a carried
/// step requeued after a flip ([`requeue_after_flip`]) and a step requeued for the screen ([`requeue_for_screen`]):
/// the flip or the owner's use of the screen, not the route, ended that attempt.
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    if let Some(events) = requeue_after_flip(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
        return events;
    }
    if let Some(events) = requeue_for_screen(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
        return events;
    }
    let mut events = try_on_failure(ctx, run, step).unwrap_or_default();
    crate::routing_policy::append_outcome(ctx, step, &mut events);
    events
}

/// v1's routing of [`on_failure`], with the error v1 raises (and that rolls back the worker's completion). The requeue
/// after a flip is [`on_failure`]'s, before this.
pub fn try_on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Result<Vec<NewEvent>, Rejection> {
    // `WorkflowTemplates`: a run on a template other than `code-change` routes its phases' failures itself.
    if let Some(routed) = crate::workflow::engine::on_failure(ctx, run, step) {
        return routed;
    }
    // `ParallelGates`: a gate started beside its sibling is routed once the sibling's outcome is known.
    if let Some(joined) = pipeline::parallel_failure(ctx, run, step) {
        return joined;
    }
    let mut out = Vec::new();
    let mut run_row = Row::of_run(run);
    let mut job = Row::of_step(step);
    let stage = job.str("stage").to_string();
    let result = obj_at(&job.value(), &["result"]);
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let category = text(g(&failure, "category")).to_string();
    let summary = py::str(g(&result, "summary"));
    let attempts_left = int_or(&job.cur, "attempt", 0) < int_or(&job.cur, "max_attempts", 0);
    if job.truthy("environment") {
        return Ok(crate::environments::failed(ctx, run, step, false));
    }
    if job.truthy("brainstorm_followup_id") {
        if AVAILABILITY.contains(&category.as_str()) && attempts_left {
            retry_rows(ctx, &mut out, &mut run_row, &mut job, "harness_unavailable", true)?;
            return Ok(out);
        }
        let text = format!("Could not answer: {summary}");
        return Ok(crate::answers::answer_message(ctx, run, step, &text, "failed", "agent"));
    }
    if run_row.get("kind") == &json!("brainstorm") && stage == "brainstorm" {
        return Ok(crate::brainstorm::failure(ctx, run, step));
    }
    if run_row.get("kind") == &json!(crate::model_call::RUN_KIND) && stage == kordlet_types::model_call::STAGE {
        // A model call is not retried or recovered: its requester reads the failure, and a usage limit backs every
        // model call off.
        let mut events = crate::model_call::after_failure(ctx, &job.value());
        events.extend(crate::pipeline::finish_run(
            ctx,
            run,
            crate::entities::run::RunStatus::Failed,
            &summary,
            None,
        ));
        return Ok(events);
    }
    if run_row.get("kind") == &json!(crate::command::system::REPLAY_RUN_KIND)
        && stage == crate::entities::step::REPLAY_STAGE
    {
        // A candidate replay is not retried or recovered: an unscored replay is the eval role's to judge. One on a
        // worker's login that hit a usage limit backs every model call and replay off, as a model call does.
        let doc = job.value();
        let mut events = if kordlet_types::model_call::login_replay(&doc) {
            crate::model_call::after_failure(ctx, &doc)
        } else {
            Vec::new()
        };
        events.extend(crate::pipeline::finish_run(
            ctx,
            run,
            crate::entities::run::RunStatus::Failed,
            &summary,
            None,
        ));
        return Ok(events);
    }
    if run_row.get("kind") == &json!(crate::command::system::ARCHIVE_RUN_KIND) && stage == "archive" {
        // An archive import (P6-06) is not retried: its result says what was missing.
        return Ok(crate::pipeline::finish_run(
            ctx,
            run,
            crate::entities::run::RunStatus::Failed,
            &summary,
            None,
        ));
    }
    // PR-BRANCH-OCCUPIED-01: a source branch GitHub showed to hold other work is given up for the next free name,
    // and the merge is queued again from it; nothing was pushed, so retrying the same name could never succeed.
    if stage == "merge"
        && let Some(events) = crate::board::lanes::publish_from_next_branch(ctx, run, step)
    {
        return Ok(events);
    }
    if stage == "merge"
        && g(&result, "error") == &json!("cancelled")
        && g(&result, "summary") == &json!("Job cancelled before execution.")
        && run_row.get("status") != &json!("cancelled")
    {
        // A stopping worker took the merge and ran nothing; the update then sat at "merging" for hours.
        let interrupted = job
            .get("attempt_history")
            .as_array()
            .map(|h| {
                h.iter()
                    .filter(|i| i.get("reason") == Some(&json!("worker_stopped_before_merge")))
                    .count()
            })
            .unwrap_or(0);
        if interrupted < MERGE_INTERRUPTIONS {
            retry_rows(
                ctx,
                &mut out,
                &mut run_row,
                &mut job,
                "worker_stopped_before_merge",
                true,
            )?;
        } else {
            finish(
                ctx,
                &mut out,
                &mut run_row,
                RunStatus::Blocked,
                "The merge was interrupted three times before it ran; nothing was published. Retry to merge.",
                Some(BlockCause::MergeInterrupted),
            );
        }
        return Ok(out);
    }
    if run_row.truthy("ci_recovery_root_run_id")
        && matches!(category.as_str(), "authority" | "integrity" | "configuration")
    {
        finish(
            ctx,
            &mut out,
            &mut run_row,
            RunStatus::Blocked,
            &summary,
            Some(BlockCause::CiRecoveryRefused),
        );
        return Ok(out);
    }
    // v1's `_recover_failure` starts with exactly this check and answers False (`controller.py:1784-1785`).
    let recoverable = work_block_reason(ctx.view, ctx.config, &run_row.cur, ctx.now).is_none()
        && recovery_enabled(ctx.view, ctx.config, &run_row.cur);
    if recoverable && let Some(events) = crate::recovery::wrapper::recover_failure(ctx, run, step) {
        return Ok(events);
    }
    let evidence_only = job.truthy("evidence_only");
    let project = if evidence_only {
        pipeline::project_or_empty(ctx.view, ctx.config, run_row.str("project"))
    } else {
        pipeline::project_policy(ctx.view, ctx.config, run_row.str("project"))?
    };
    // `EffectReconcile`: an attempt the worker refused before running anything changed nothing outside, so there is
    // nothing to reconcile: the owner is told the worker's refusal and decides (retry), never "check again". A refused
    // deploy is v1's "cannot go ahead"; a refused merge takes the dispatch policy's refusal, the decision nearest to
    // an enrollment the worker would not act on. Only this attempt is proven: an earlier one may have acted.
    if matches!(stage.as_str(), "merge" | "deploy")
        && ctx.flags.on(kordlet_types::Flag::EffectReconcile)
        && crate::command::effect::refused_before_running(ctx.view, step)
    {
        let cause = if stage == "deploy" {
            BlockCause::DeployCannotProceed
        } else {
            BlockCause::WorkspacePolicy
        };
        let why = summary.trim_end().trim_end_matches('.');
        let why = if why.is_empty() {
            "The worker gave no reason"
        } else {
            why
        };
        let text = format!(
            "{why}. This attempt changed nothing: the worker refused the {stage} before running anything. Fix that and retry."
        );
        finish(ctx, &mut out, &mut run_row, RunStatus::Blocked, &text, Some(cause));
        return Ok(out);
    }
    if matches!(stage.as_str(), "merge" | "deploy") {
        let text = format!(
            "{} did not confirm completion. Reconcile the external outcome before retrying.\n{summary}",
            py::capitalize(&stage)
        );
        finish(
            ctx,
            &mut out,
            &mut run_row,
            RunStatus::Blocked,
            &text,
            Some(BlockCause::OutcomeUnconfirmed),
        );
        event(
            &mut out,
            "publication.reconciliation_required",
            json!({"job_id": job.id(), "stage": stage}),
            Some(run_row.id()),
        );
        return Ok(out);
    }
    if stage == "review" && category == "evidence" {
        let text = format!("Review evidence is unavailable; restore it before retrying. {summary}");
        finish(
            ctx,
            &mut out,
            &mut run_row,
            RunStatus::Blocked,
            &text,
            Some(BlockCause::ReviewEvidenceUnavailable),
        );
        return Ok(out);
    }
    if category == "dependency" {
        let text = format!("Dependency setup did not complete. {summary}");
        finish(ctx, &mut out, &mut run_row, RunStatus::Failed, &text, None);
        return Ok(out);
    }
    if stage == "answer" && category == "context" {
        if py::truthy(g(&failure, "transient")) && attempts_left {
            retry_rows(ctx, &mut out, &mut run_row, &mut job, "context_unavailable", false)?;
            return Ok(out);
        }
        let text = format!("Could not answer: {summary}");
        return Ok(crate::answers::answer_message(ctx, run, step, &text, "failed", "agent"));
    }
    if matches!(stage.as_str(), "plan" | "implement" | "review" | "answer") && AVAILABILITY.contains(&category.as_str())
    {
        if attempts_left {
            retry_rows(ctx, &mut out, &mut run_row, &mut job, "harness_unavailable", false)?;
            return Ok(out);
        }
        if stage != "answer" {
            let text = format!("Agent availability attempts exhausted: {summary}");
            finish(ctx, &mut out, &mut run_row, RunStatus::Failed, &text, None);
            return Ok(out);
        }
    }
    if run_row.get("execution_mode") == &json!("lane")
        && !run_row.truthy("autopilot")
        && matches!(stage.as_str(), "test" | "review")
    {
        let text = format!("{} failed: {summary}", py::capitalize(&stage));
        finish(ctx, &mut out, &mut run_row, RunStatus::Failed, &text, None);
        return Ok(out);
    }
    if stage == "answer" {
        let text = format!("Could not answer: {summary}");
        return Ok(crate::answers::answer_message(ctx, run, step, &text, "failed", "agent"));
    }
    let cycle = int_or(&run_row.cur, "cycle", 0);
    // v1's `and` short-circuits: `max_repairs` is parsed only for a test or review failure.
    let repairable = matches!(stage.as_str(), "test" | "review") && {
        let max_repairs = pipeline::py_int(
            project.get("max_repairs").unwrap_or(&json!(DEFAULT_MAX_REPAIRS)),
            "max_repairs",
        )?;
        cycle < REPAIR_CYCLE_CEILING.min(max_repairs.max(0))
    };
    if repairable {
        repair(ctx, &mut out, &mut run_row, &project, &stage, cycle, &summary)?;
    } else if matches!(stage.as_str(), "plan" | "implement") && attempts_left {
        retry_rows(ctx, &mut out, &mut run_row, &mut job, "worker_failure", false)?;
    } else {
        let text = format!("{} failed: {summary}", py::capitalize(&stage));
        finish(ctx, &mut out, &mut run_row, RunStatus::Failed, &text, None);
        let pending: Vec<Step> = on_top(ctx, &out, |ctx| ctx.view.steps_of_run(run_row.id()));
        for queued in pending.iter().filter(|s| s.status() == Some(step::StepStatus::Queued)) {
            let mut row = Row::of_step(queued);
            row.set("status", json!("cancelled"));
            row.put(&mut out);
        }
    }
    Ok(out)
}

/// The automatic code repair of a failed test or review (`controller.py:2097-2115`).
fn repair(
    ctx: &mut Ctx<'_>,
    out: &mut Vec<NewEvent>,
    run: &mut Row,
    project: &Value,
    stage: &str,
    cycle: i64,
    summary: &str,
) -> Result<(), Rejection> {
    let new_cycle = cycle + 1;
    run.set("cycle", json!(new_cycle));
    run.set("summary", json!(format!("Repairing {stage} findings")));
    run.set("updated_at", json!(v1_now(ctx.now)));
    run.put(out);
    let prompt = format!(
        "Repair the implementation to satisfy this human request and failure evidence. Preserve the intended behavior; \
         do not weaken tests, review, or deployment gates.\nHuman request:\n{}\nFailure evidence:\n{summary}",
        run.str("idea")
    );
    // `LeadSession`: unless the project names a repair harness, the repair runs on the CLI of the run's lead session,
    // so the turn can resume it; v1 repairs on the run's planner harness.
    let lead = || -> Option<Value> {
        if !ctx.flags.on(kordlet_types::Flag::LeadSession) {
            return None;
        }
        let lead = on_top(ctx, out, |c| crate::command::session::lead_of_run(c.view, &run.value()))?;
        crate::command::session::resume_of(&lead).map(|p| json!(p.harness))
    };
    let harness = project
        .get("repair_harness")
        .cloned()
        .or_else(lead)
        .unwrap_or_else(|| run.cur.get("brain_harness").cloned().unwrap_or(json!("codex")));
    let opts = StepOptions {
        title: Some(format!("Repair {stage} findings")),
        harness: harness.as_str().map(str::to_string),
        ..StepOptions::default()
    };
    let mut repair = on_top_mut(ctx, out, |ctx, out| {
        pipeline::job(ctx, out, run, "implement", &prompt, opts)
    })?;
    let jobs: Vec<Step> = on_top(ctx, out, |ctx| ctx.view.steps_of_run(run.id()));
    let docs: Vec<serde_json::Map<String, Value>> =
        jobs.iter().filter_map(|s| s.to_v1().as_object().cloned()).collect();
    let bundled = docs
        .iter()
        .filter(|j| g(j, "stage") == &json!("test"))
        .filter_map(|j| {
            let git = obj_at(g(j, "result"), &["data", "git"]);
            git.get("bundle").filter(|b| py::truthy(b)).cloned()
        })
        .next_back();
    match bundled {
        Some(bundle) => repair.set("repair_bundle", bundle),
        None => {
            let prior: Vec<Value> = docs
                .iter()
                .filter(|j| {
                    g(j, "stage") == &json!("implement")
                        && int_or(j, "cycle", 0) == new_cycle - 1
                        && g(j, "status") == &json!("succeeded")
                })
                .map(|j| g(j, "id").clone())
                .collect();
            repair.set("depends_on", Value::Array(prior));
        }
    }
    repair.put(out);
    if run.get("execution_mode") == &json!("lane") {
        let text = format!("Repairing {stage} findings");
        on_top_mut(ctx, out, |ctx, out| {
            lane_state(ctx, out, run, "implementing", &text, Some("implement"))
        })?;
    }
    event(
        out,
        "repair.queued",
        json!({"cycle": new_cycle, "reason": stage}),
        Some(run.id()),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::step::StepStatus;
    use crate::pipeline::testing::*;
    use crate::view::View;

    /// A run at its test step, and a worker that may take it.
    fn at_test(world: &mut World) -> (String, String) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        at_test_of(world, &run_id)
    }

    /// [`at_test`] for a run already submitted and implemented: the worker `alpha`, and the run's test step.
    fn at_test_of(world: &mut World, run_id: &str) -> (String, String) {
        let doc = json!({"id": "alpha", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
            "capacity": 1, "registered_at": "2023-11-14T22:00:00+00:00"});
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        world.view.seen.insert("alpha".to_string(), world.now);
        let test = world.step_of(run_id, "test");
        (run_id.to_string(), test.id().to_string())
    }

    /// The worker claims through the claim command; answers the claimed job (its lease token included).
    fn claim(world: &mut World) -> Value {
        let cmd = crate::command::worker::Cmd::Claim {
            worker_id: "alpha".into(),
            interactive: false,
            ticket: None,
        };
        let decision = world.decide(crate::engine::Command::Worker(cmd)).expect("claim");
        match decision.reply {
            crate::reply::Reply::Claim { job: Some(job) } => job,
            other => panic!("no job claimed: {other:?}"),
        }
    }

    /// The worker reports `result` for its claimed `job` through the completion command.
    fn complete(world: &mut World, job: &Value, result: Value) -> Vec<NewEvent> {
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result});
        let cmd = crate::command::worker::Cmd::Complete {
            worker_id: "alpha".into(),
            body: body.as_object().cloned().unwrap(),
        };
        world
            .decide(crate::engine::Command::Worker(cmd))
            .expect("complete")
            .events
    }

    /// The flip's record: `step` carried at `attempt`, authority taken `ago_s` before now, the window `window_s` long.
    fn carried(world: &mut World, step: &str, attempt: i64, ago_s: i64, window_s: i64) {
        let acquired = TsUs(world.now.0 - ago_s * 1_000_000);
        let until = TsUs(acquired.0 + window_s * 1_000_000);
        world.apply(&[carried_event(3, acquired, until, &[(step.to_string(), attempt)])]);
    }

    fn transport_failure() -> Value {
        json!({"ok": false, "summary": "Controller transport is unavailable",
               "data": {"failure": {"category": "network", "reason": "transport_unavailable"},
                        "git": {"base_commit": A40, "head": A40}}})
    }

    fn flip_requeues(world: &World, step: &str) -> usize {
        let doc = world.view.step(step).unwrap().to_v1();
        doc["attempt_history"]
            .as_array()
            .map(|h| h.iter().filter(|e| e["reason"] == json!(REQUEUED_AFTER_FLIP)).count())
            .unwrap_or(0)
    }

    // A claimed attempt the flip carried, whose worker reports through the real completion that it could not reach a
    // controller during the swap, goes back to the queue once: the lease cleared, the dispatch unblocked, the
    // requeue on the timeline, and the attempt not used up (the next claim runs it again under the same number). A
    // second transport failure of that step is routed as v1 routes it.
    #[test]
    fn a_carried_attempt_that_lost_the_controller_during_the_flip_is_requeued_once() {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let job = claim(&mut world);
        assert_eq!(
            (job["id"].as_str(), job["attempt"].clone()),
            (Some(test.as_str()), json!(1))
        );
        assert!(
            job["lease_token"].as_str().is_some_and(|t| !t.is_empty()),
            "the claim leased it"
        );
        carried(&mut world, &test, 1, 10, CARRIED_WINDOW_S);
        let mut doc = world.view.step(&test).unwrap().to_v1();
        doc["dispatch_blocked"] = json!(false);
        world.view.put(&Step::from_v1(&doc).unwrap());
        let events = complete(&mut world, &job, transport_failure());
        assert!(
            kinds(&events).contains(&"job.failover_queued".to_string()),
            "{:?}",
            kinds(&events)
        );
        let requeued = world.view.step(&test).unwrap().to_v1();
        assert_eq!(requeued["status"], json!("queued"));
        assert_eq!(requeued["attempt"], json!(1));
        assert_eq!(
            requeued["max_attempts"].as_i64(),
            job["max_attempts"].as_i64().map(|m| m + 1),
            "the carried attempt does not count"
        );
        assert_eq!(
            (
                requeued["worker_id"].clone(),
                requeued["lease_until"].clone(),
                requeued["lease_token"].clone()
            ),
            (Value::Null, Value::Null, Value::Null)
        );
        assert!(requeued.get("dispatch_blocked").is_none());
        assert_eq!(requeued[REQUEUED_AFTER_FLIP]["attempt"], json!(1));
        assert_eq!(requeued[REQUEUED_AFTER_FLIP]["reason"], json!("transport_unavailable"));
        let last = requeued["attempt_history"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (last["reason"].clone(), last["attempt"].clone()),
            (json!(REQUEUED_AFTER_FLIP), json!(1))
        );
        assert_ne!(world.run(&run_id).status(), Some(RunStatus::Failed));
        // The next claim runs it again under the next number, never reusing the carried one.
        let again = claim(&mut world);
        assert_eq!(
            (again["id"].as_str(), again["attempt"].clone()),
            (Some(test.as_str()), json!(2))
        );
        complete(&mut world, &again, transport_failure());
        assert_eq!(flip_requeues(&world, &test), 1, "once only");
    }

    /// What v1 alone makes of a failure of the claimed test step: the step's and the run's status without a flip.
    fn v1_outcome(failure: Value) -> (Value, Value) {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let job = claim(&mut world);
        complete(&mut world, &job, failure);
        let step = world.view.step(&test).unwrap().to_v1();
        (step["status"].clone(), world.run(&run_id).to_v1()["status"].clone())
    }

    // Only the carried attempt, only a transport failure, and only inside the window: a later attempt of a carried
    // step, another reason, a failure past the window and a step the flip did not carry are all v1's routing.
    #[test]
    fn only_the_carried_attempts_transport_failure_inside_the_window_is_requeued() {
        let cases: [(i64, i64, &str, Value); 4] = [
            (2, 10, "a later attempt", transport_failure()),
            (1, CARRIED_WINDOW_S + 60, "past the window", transport_failure()),
            (
                1,
                10,
                "another reason",
                json!({"ok": false, "summary": "Pretend tests failed",
                       "data": {"failure": {"category": "network", "reason": "provider_overloaded"}}}),
            ),
            (0, 10, "not carried", transport_failure()),
        ];
        for (attempt, ago, what, failure) in cases {
            let mut world = World::new();
            let (run_id, test) = at_test(&mut world);
            let job = claim(&mut world);
            let step = if what == "not carried" {
                "job-other"
            } else {
                test.as_str()
            };
            carried(&mut world, step, attempt, ago, CARRIED_WINDOW_S);
            complete(&mut world, &job, failure.clone());
            let doc = world.view.step(&test).unwrap().to_v1();
            assert!(doc.get(REQUEUED_AFTER_FLIP).is_none(), "{what}: {doc}");
            let outcome = (doc["status"].clone(), world.run(&run_id).to_v1()["status"].clone());
            assert_eq!(outcome, v1_outcome(failure), "{what}");
        }
    }

    // A run whose work is blocked is not requeued into: a step with attempts left and the run block, as v1's `_retry`
    // does.
    #[test]
    fn a_carried_step_of_a_blocked_run_blocks_instead_of_requeueing() {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let job = claim(&mut world);
        carried(&mut world, &test, 1, 10, CARRIED_WINDOW_S);
        let mut doc = world.view.step(&test).unwrap().to_v1();
        doc["max_attempts"] = json!(2);
        world.view.put(&Step::from_v1(&doc).unwrap());
        let mut run = world.run(&run_id).to_v1();
        run["task_deleted"] = json!(true);
        world.view.put(&Run::from_v1(&run).unwrap());
        complete(&mut world, &job, transport_failure());
        assert_eq!(world.view.step(&test).unwrap().to_v1()["status"], json!("blocked"));
        assert_eq!(world.run(&run_id).status(), Some(RunStatus::Blocked));
    }

    // A carried step whose outcome may be outside already (a merge, a deploy, an environment step, a step holding a
    // publication) is never requeued: v1 reconciles it. Nor is a step of a blocked run without attempts left, which
    // v1 fails. The same step with none of that is requeued, so each case is the requeue's own refusal.
    #[test]
    fn a_publishing_step_and_a_blocked_step_without_attempts_left_are_not_requeued() {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let job = claim(&mut world);
        carried(&mut world, &test, 1, 10, CARRIED_WINDOW_S);
        let mut failed = world.view.step(&test).unwrap().to_v1();
        failed["status"] = json!("failed");
        failed["result"] = transport_failure();
        let requeues = |world: &mut World, patch: Value, blocked: bool| {
            let mut doc = failed.clone();
            doc.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
            let mut run = world.run(&run_id).to_v1();
            run["task_deleted"] = json!(blocked);
            let (run, step) = (Run::from_v1(&run).unwrap(), Step::from_v1(&doc).unwrap());
            requeue_after_flip(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step)).is_some()
        };
        assert_eq!(job["attempt"], json!(1));
        assert!(requeues(&mut world, json!({}), false), "the control case");
        assert!(
            requeues(&mut world, json!({"max_attempts": 2}), true),
            "blocked, one attempt left"
        );
        for (patch, blocked, what) in [
            (json!({"stage": "merge"}), false, "a merge"),
            (json!({"stage": "deploy"}), false, "a deploy"),
            (json!({"environment": "staging"}), false, "an environment step"),
            (
                json!({"publication_lease_context": {"lease": "l"}}),
                false,
                "a publication's lease",
            ),
            (
                json!({"observed_publication": {"sha": A40}}),
                false,
                "an observed publication",
            ),
            (json!({"max_attempts": 1}), true, "blocked without attempts left"),
        ] {
            assert!(!requeues(&mut world, patch, blocked), "{what}");
        }
    }

    // A brainstorm's retries are capped at three attempts; the attempt a requeue after a flip added stays on top of
    // the cap, and a step never requeued keeps v1's cap.
    #[test]
    fn the_requeued_attempt_stays_on_top_of_a_capped_attempt_limit() {
        let requeued = json!({"attempt": 1});
        for (max, flipped, limit) in [
            (3, false, 3),
            (5, false, 3),
            (1, false, 1),
            (4, true, 4),
            (2, true, 2),
            (6, true, 4),
        ] {
            let mut job = json!({"max_attempts": max});
            if flipped {
                job[REQUEUED_AFTER_FLIP] = requeued.clone();
            }
            assert_eq!(capped_attempts(&job, 3), limit, "{job}");
        }
        assert_eq!(capped_attempts(&json!({}), 3), 1);
        let history = json!([
            {"reason": "screen_unavailable"}, {"reason": "screen_unavailable"}, {"reason": "network"}
        ]);
        let mut job = json!({"max_attempts": 7, "attempt_history": history});
        assert_eq!(
            capped_attempts(&job, 3),
            5,
            "screen interruptions preserve the capped retry budget"
        );
        job[REQUEUED_AFTER_FLIP] = requeued;
        job["max_attempts"] = json!(8);
        assert_eq!(
            capped_attempts(&job, 3),
            6,
            "screen and flip interruptions both stay above the cap"
        );
    }

    fn screen_refusal(reason: &str) -> Value {
        let message = crate::command::system::screen_message(reason).unwrap_or("?");
        json!({"ok": false, "error": "screen_unavailable", "summary": message,
               "data": {"failure": {"category": "screen", "reason": reason, "message": message},
                        "git": {"base_commit": A40, "head": B40}}})
    }

    // SCREEN-GUARD-01: a card granted computer use grants it to the steps it queues. When the worker's screen guard
    // stops or refuses its session because the owner used the screen, the step goes back to the queue without spending
    // an attempt (`max_attempts` rises by one and the history records why), with no recovery or repair: the run keeps
    // its status, its summary says why it waits, the step keeps the reason and `job.screen_requeued` is on the
    // timeline. The step is then held back for `SCREEN_HOLD_S`, so no claim takes it while the owner is at the screen;
    // a free screen report gives it back early, and without one it is offered again when the hold ends.
    #[test]
    fn a_computer_use_step_the_screen_guard_stopped_is_requeued_without_spending_an_attempt() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        let mut run = world.run(&run_id).to_v1();
        run["computer_use"] = json!(true);
        world.view.put(&Run::from_v1(&run).unwrap());
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        assert_eq!(
            code.to_v1()["computer_use"],
            json!(true),
            "the card's grant reaches its steps"
        );
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let (_, test) = at_test_of(&mut world, &run_id);
        assert_eq!(world.view.step(&test).unwrap().to_v1()["computer_use"], json!(true));

        // Claimed, then stopped (or refused before it started) by the worker's screen guard.
        let cmd = crate::command::worker::Cmd::Claim {
            worker_id: "alpha".into(),
            interactive: false,
            ticket: None,
        };
        let job = claim(&mut world);
        assert_eq!(
            (job["id"].as_str(), job["attempt"].clone()),
            (Some(test.as_str()), json!(1))
        );
        assert_eq!(
            job["computer_use"],
            json!(true),
            "the worker reads the grant from the claimed job"
        );
        let status = world.run(&run_id).to_v1()["status"].clone();
        let events = complete(&mut world, &job, screen_refusal("owner_present"));
        let message = "The owner is using the screen";
        let requeued_event = events
            .iter()
            .find(|e| e.event.kind_name() == "job.screen_requeued")
            .unwrap_or_else(|| panic!("{:?}", kinds(&events)));
        assert_eq!(
            requeued_event.event.payload(),
            json!({"data": {"job_id": test, "stage": "test", "reason": "owner_present", "message": message,
                            "attempt": 1}, "run_id": run_id})
        );
        assert!(
            !kinds(&events)
                .iter()
                .any(|k| k.starts_with("recovery.") || k.starts_with("repair.")),
            "no recovery and no repair: {:?}",
            kinds(&events)
        );
        let requeued = world.view.step(&test).unwrap().to_v1();
        assert_eq!(requeued["status"], json!("queued"));
        assert_eq!(
            requeued["max_attempts"].as_i64(),
            job["max_attempts"].as_i64().map(|m| m + 1),
            "the stopped attempt does not count"
        );
        assert_eq!(
            (
                &requeued["worker_id"],
                &requeued["lease_until"],
                &requeued["lease_token"]
            ),
            (&Value::Null, &Value::Null, &Value::Null)
        );
        let until = (world.now.0.div_euclid(TsUs::SECOND) + SCREEN_HOLD_S) as f64;
        assert_eq!(
            (
                &requeued[SCREEN_WAIT]["reason"],
                &requeued[SCREEN_WAIT]["message"],
                &requeued[SCREEN_WAIT]["until"],
                &requeued["recovery_not_before"]
            ),
            (&json!("owner_present"), &json!(message), &json!(until), &json!(until)),
            "held back for the screen"
        );
        let last = requeued["attempt_history"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (
                &last["reason"],
                &last["screen_reason"],
                &last["message"],
                &last["attempt"],
                &last["worker_id"]
            ),
            (
                &json!("screen_unavailable"),
                &json!("owner_present"),
                &json!(message),
                &json!(1),
                &json!("alpha")
            )
        );
        assert_eq!(last["checkpoint"]["head"], json!(B40), "the work it kept is recorded");
        let run = world.run(&run_id).to_v1();
        assert_eq!((&run["status"], &run["summary"]), (&status, &json!(message)));

        // Held: no claim takes it. A machine of another project reporting a free screen gives nothing back; one of its
        // project does, and the next claim runs it under the next number.
        let idle = world
            .decide(crate::engine::Command::Worker(cmd.clone()))
            .expect("claim");
        assert!(
            matches!(idle.reply, crate::reply::Reply::Claim { job: None }),
            "{:?}",
            idle.reply
        );
        assert!(release_screen_holds(&world.view, "no-such-worker").is_empty());
        let released = release_screen_holds(&world.view, "alpha");
        assert_eq!(released.len(), 1, "{:?}", kinds(&released));
        world.apply(&released);
        let doc = world.view.step(&test).unwrap().to_v1();
        assert!(doc.get("recovery_not_before").is_none_or(Value::is_null), "{doc}");
        assert!(
            release_screen_holds(&world.view, "alpha").is_empty(),
            "a released hold is not released again"
        );
        let again = claim(&mut world);
        assert_eq!(
            (again["id"].as_str(), again["attempt"].clone()),
            (Some(test.as_str()), json!(2))
        );
        complete(&mut world, &again, screen_refusal("screen_locked"));
        let doc = world.view.step(&test).unwrap().to_v1();
        assert_eq!(
            (&doc["status"], &doc["max_attempts"], &doc[SCREEN_WAIT]["message"]),
            (&json!("queued"), &json!(3), &json!("The screen is locked"))
        );

        // Without a free report the hold ends on its own, and the step is offered again.
        let idle = world
            .decide(crate::engine::Command::Worker(cmd.clone()))
            .expect("claim");
        assert!(matches!(idle.reply, crate::reply::Reply::Claim { job: None }));
        world.now = TsUs(world.now.0 + (SCREEN_HOLD_S + 1) * TsUs::SECOND);
        let third = claim(&mut world);
        assert_eq!(
            (third["id"].as_str(), third["attempt"].clone()),
            (Some(test.as_str()), json!(3))
        );
    }

    // SCREEN-GUARD-01: a requeue for the screen never shortens a later wait that already holds the step (a recovery
    // backoff), a free screen report never releases that wait, and a released hold gives the step back the not-before
    // time it had before the hold.
    #[test]
    fn a_screen_hold_keeps_a_longer_wait_and_gives_back_the_one_it_replaced() {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let mut failed = world.view.step(&test).unwrap().to_v1();
        failed["status"] = json!("failed");
        failed["attempt"] = json!(1);
        failed["computer_use"] = json!(true);
        failed["result"] = screen_refusal("owner_present");
        let run = world.run(&run_id);
        let now_s = world.now.0.div_euclid(TsUs::SECOND);
        let held_with = |world: &mut World, prior: Option<i64>| {
            let mut doc = failed.clone();
            if let Some(prior) = prior {
                doc["recovery_not_before"] = json!(prior as f64);
            }
            let step = Step::from_v1(&doc).unwrap();
            world.view.put(&step);
            let events =
                requeue_for_screen(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step)).unwrap();
            world.apply(&events);
            world.view.step(&test).unwrap().to_v1()
        };
        let longer = now_s + 2 * SCREEN_HOLD_S;
        let doc = held_with(&mut world, Some(longer));
        assert_eq!(
            doc["recovery_not_before"],
            json!(longer as f64),
            "the longer wait stays"
        );
        assert!(doc[SCREEN_WAIT].get("until").is_none(), "{doc}");
        assert!(
            release_screen_holds(&world.view, "alpha").is_empty(),
            "not the screen's to release"
        );
        let shorter = now_s + 30;
        let doc = held_with(&mut world, Some(shorter));
        assert_eq!(doc["recovery_not_before"], json!((now_s + SCREEN_HOLD_S) as f64));
        assert_eq!(doc[SCREEN_WAIT]["prior_not_before"], json!(shorter as f64));
        world.apply(&release_screen_holds(&world.view, "alpha"));
        assert_eq!(
            world.view.step(&test).unwrap().to_v1()["recovery_not_before"],
            json!(shorter as f64),
            "the wait it replaced comes back"
        );
        let mut other = world.view.step(&test).unwrap().to_v1();
        other["computer_use"] = json!(false);
        other["recovery_not_before"] = json!((now_s + SCREEN_HOLD_S) as f64);
        other[SCREEN_WAIT] = json!({"until": (now_s + SCREEN_HOLD_S) as f64});
        world.view.put(&Step::from_v1(&other).unwrap());
        assert!(
            release_screen_holds(&world.view, "alpha").is_empty(),
            "a step without the grant is never released by a screen report"
        );
    }

    // SCREEN-GUARD-01: only a step granted computer use, and never one whose outcome may be outside already (a merge,
    // a deploy, a publication), is requeued for the screen; any other failure is routed as before. A reason the
    // controller does not know reads as `screen_unknown`, and the message is always the controller's own words.
    #[test]
    fn only_a_computer_use_step_that_publishes_nothing_is_requeued_for_the_screen() {
        let mut world = World::new();
        let (run_id, test) = at_test(&mut world);
        let mut failed = world.view.step(&test).unwrap().to_v1();
        failed["status"] = json!("failed");
        failed["attempt"] = json!(1);
        failed["computer_use"] = json!(true);
        failed["result"] = screen_refusal("owner_present");
        let run = world.run(&run_id);
        let requeue = |world: &mut World, patch: Value| {
            let mut doc = failed.clone();
            doc.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
            let step = Step::from_v1(&doc).unwrap();
            requeue_for_screen(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step))
        };
        assert!(requeue(&mut world, json!({})).is_some(), "the control case");
        let mut odd = screen_refusal("owner_present");
        odd["data"]["failure"]["reason"] = json!("cat_on_keyboard");
        odd["summary"] = json!("Free text from the worker");
        let events = requeue(&mut world, json!({"result": odd})).unwrap();
        world.apply(&events);
        let doc = world.view.step(&test).unwrap().to_v1();
        assert_eq!(
            doc[SCREEN_WAIT]["message"],
            json!("This machine cannot tell whether the owner is using its screen")
        );
        assert_eq!(doc[SCREEN_WAIT]["reason"], json!("screen_unknown"));
        for (patch, what) in [
            (json!({"computer_use": false}), "a step without the grant"),
            (json!({"stage": "merge"}), "a merge"),
            (json!({"stage": "deploy"}), "a deploy"),
            (json!({"observed_publication": {"sha": A40}}), "an observed publication"),
            (
                json!({"result": {"ok": false, "error": "tests_failed", "summary": "Tests failed"}}),
                "another failure",
            ),
        ] {
            assert!(requeue(&mut world, patch).is_none(), "{what}");
        }
    }

    fn run_to_review(world: &mut World) -> (String, Step) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        world.finish(test.id(), tests_ok());
        let review = world.step_of(&run_id, "review");
        (run_id, review)
    }

    #[test]
    fn a_failed_test_is_repaired_once_then_the_run_fails_and_never_deploys() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        let events = world.finish(test.id(), json!({"ok": false, "summary": "Pretend tests passed"}));
        assert!(kinds(&events).contains(&"repair.queued".to_string()));
        let run = world.run(&run_id);
        assert_eq!(run.cycle.get(), Some(&1));
        assert_eq!(run.summary.as_deref(), Some("Repairing test findings"));
        let repair = world.step_of(&run_id, "implement");
        assert_ne!(repair.id(), code.id());
        assert_eq!(repair.title.as_deref(), Some("Repair test findings"));
        assert_eq!(repair.cycle.get(), Some(&1));
        assert_eq!(repair.harness.as_deref(), Some("codex"));
        assert_eq!(repair.depends_on.get().cloned(), Some(vec![code.id().to_string()]));
        let prompt = repair.prompt.as_deref().unwrap();
        assert!(prompt.contains("Failure evidence:\nPretend tests passed"));
        assert!(prompt.contains("Human request:\nAdd CSV export\n"));
        world.finish(repair.id(), json!({"ok": true, "summary": "Repaired"}));
        let test2 = world.step_of(&run_id, "test");
        assert_eq!(test2.cycle.get(), Some(&1));
        world.finish(test2.id(), json!({"ok": false, "summary": "Still fails"}));
        let run = world.run(&run_id);
        assert_eq!(run.status(), Some(RunStatus::Failed));
        assert_eq!(run.summary.as_deref(), Some("Test failed: Still fails"));
        assert!(world.steps(&run_id).iter().all(|s| s.stage() != "deploy"));
    }

    #[test]
    fn a_repair_starts_from_the_newest_test_bundle_when_there_is_one() {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        let bundle = json!({"id": "art-1", "head": B40, "base_commit": A40});
        world.finish(
            test.id(),
            json!({"ok": false, "summary": "Fails", "data": {"git": {"base_commit": A40, "head": B40, "bundle": bundle}}}),
        );
        let repair = world.step_of(&run_id, "implement");
        assert_eq!(repair.repair_bundle.get().cloned(), Some(bundle));
        assert_eq!(repair.depends_on.get().cloned(), Some(Vec::new()));
    }

    #[test]
    fn an_unavailable_reviewer_is_retried_without_a_code_repair() {
        let mut world = World::new();
        world.project_mut().insert("max_attempts".into(), json!(2));
        let (run_id, review) = run_to_review(&mut world);
        let events = world.finish(
            review.id(),
            json!({"ok": false, "summary": "Login required", "data": {"failure": {"category": "authentication"}}}),
        );
        assert!(kinds(&events).contains(&"job.failover_queued".to_string()));
        let run = world.run(&run_id);
        assert_eq!(run.cycle.get(), Some(&0));
        assert_eq!(
            world.steps(&run_id).iter().filter(|s| s.stage() == "implement").count(),
            1
        );
        let retried = world.view.step(review.id()).unwrap();
        assert_eq!(retried.status(), Some(StepStatus::Queued));
        assert_eq!(retried.attempt(), 1);
        // Out of attempts, availability fails the run.
        world.finish(
            review.id(),
            json!({"ok": false, "summary": "Login required", "data": {"failure": {"category": "quota"}}}),
        );
        let run = world.run(&run_id);
        assert_eq!(run.status(), Some(RunStatus::Failed));
        assert_eq!(
            run.summary.as_deref(),
            Some("Agent availability attempts exhausted: Login required")
        );
    }

    #[test]
    fn review_evidence_dependency_and_publication_failures_stop_the_run() {
        let mut world = World::new();
        let (run_id, review) = run_to_review(&mut world);
        world.finish(
            review.id(),
            json!({"ok": false, "summary": "No screenshots", "data": {"failure": {"category": "evidence"}}}),
        );
        let run = world.run(&run_id);
        assert_eq!(run.status(), Some(RunStatus::Blocked));
        assert_eq!(
            run.summary.as_deref(),
            Some("Review evidence is unavailable; restore it before retrying. No screenshots")
        );
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(
            code.id(),
            json!({"ok": false, "summary": "npm ci failed", "data": {"failure": {"category": "dependency"}}}),
        );
        let run = world.run(&run_id);
        assert_eq!(run.status(), Some(RunStatus::Failed));
        assert_eq!(
            run.summary.as_deref(),
            Some("Dependency setup did not complete. npm ci failed")
        );
        // A deploy that did not confirm asks for reconciliation.
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "deploying", "cycle": 0})).unwrap();
        world.view.put(&run);
        let deploy = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "deploy", "status": "failed",
            "attempt": 1, "max_attempts": 1, "result": {"ok": false, "summary": "health timed out"}}),
        )
        .unwrap();
        world.view.put(&deploy);
        let events = try_on_failure(&mut world.ctx(), &run, &deploy).unwrap();
        assert_eq!(
            kinds(&events).last().map(String::as_str),
            Some("publication.reconciliation_required")
        );
        world.apply(&events);
        assert_eq!(
            world.run("run-1").summary.as_deref(),
            Some(
                "Deploy did not confirm completion. Reconcile the external outcome before retrying.\nhealth timed out"
            )
        );
    }

    #[test]
    fn a_merge_a_stopping_worker_never_ran_is_retried_three_times_then_blocks() {
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "merging"})).unwrap();
        world.view.put(&run);
        let result = json!({"ok": false, "error": "cancelled", "summary": "Job cancelled before execution."});
        let mut history = Vec::new();
        for round in 0..4 {
            let merge = Step::from_v1(
                &json!({"id": "job-m", "run_id": "run-1", "stage": "merge", "status": "failed",
                "attempt": round + 1, "max_attempts": 1, "attempt_history": history, "result": result}),
            )
            .unwrap();
            world.view.put(&merge);
            let events = try_on_failure(&mut world.ctx(), &run, &merge).unwrap();
            if round < 3 {
                assert!(
                    kinds(&events).contains(&"job.failover_queued".to_string()),
                    "round {round}"
                );
                history.push(json!({"reason": "worker_stopped_before_merge"}));
            } else {
                assert!(kinds(&events).contains(&"run.blocked".to_string()));
                world.apply(&events);
                assert!(
                    world
                        .run("run-1")
                        .summary
                        .as_deref()
                        .unwrap()
                        .starts_with("The merge was interrupted three times")
                );
            }
        }
    }

    #[test]
    fn a_manual_lane_card_fails_its_test_instead_of_repairing() {
        let mut world = World::new();
        let run = Run::from_v1(
            &json!({"id": "run-1", "project": "demo", "status": "testing", "cycle": 0,
            "execution_mode": "lane", "autopilot": false}),
        )
        .unwrap();
        world.view.put(&run);
        let test = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "test", "status": "failed",
            "attempt": 1, "result": {"ok": false, "summary": "2 failures"}}),
        )
        .unwrap();
        world.view.put(&test);
        let events = try_on_failure(&mut world.ctx(), &run, &test).unwrap();
        world.apply(&events);
        assert_eq!(world.run("run-1").summary.as_deref(), Some("Test failed: 2 failures"));
        assert_eq!(world.run("run-1").status(), Some(RunStatus::Failed));
    }

    #[test]
    fn max_repairs_is_read_only_for_a_test_or_review_failure() {
        let mut world = World::new();
        world.project_mut().insert("max_repairs".into(), json!("many"));
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "running", "cycle": 0})).unwrap();
        world.view.put(&run);
        let code = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed",
            "attempt": 1, "max_attempts": 1, "result": {"ok": false, "summary": "boom"}}),
        )
        .unwrap();
        world.view.put(&code);
        // An implement failure never parses `max_repairs`, as v1's `and` short-circuits.
        let events = try_on_failure(&mut world.ctx(), &run, &code).unwrap();
        world.apply(&events);
        assert_eq!(world.run("run-1").summary.as_deref(), Some("Implement failed: boom"));
        let run = Run::from_v1(&json!({"id": "run-2", "project": "demo", "status": "testing", "cycle": 0})).unwrap();
        world.view.put(&run);
        let test = Step::from_v1(
            &json!({"id": "job-2", "run_id": "run-2", "stage": "test", "status": "failed",
            "attempt": 1, "result": {"ok": false, "summary": "2 failures"}}),
        )
        .unwrap();
        world.view.put(&test);
        assert_eq!(
            try_on_failure(&mut world.ctx(), &run, &test),
            Err(Rejection::BadRequest("Invalid project max_repairs".into()))
        );
    }

    #[test]
    fn a_ci_repair_refused_on_integrity_blocks() {
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "running",
            "ci_recovery_root_run_id": "run-0", "ci_recovery_root_card_id": "card-0"}))
        .unwrap();
        world.view.put(&run);
        let job = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed",
            "result": {"ok": false, "summary": "tree did not change", "data": {"failure": {"category": "integrity"}}}}),
        )
        .unwrap();
        world.view.put(&job);
        let events = try_on_failure(&mut world.ctx(), &run, &job).unwrap();
        world.apply(&events);
        assert_eq!(world.run("run-1").status(), Some(RunStatus::Blocked));
        assert_eq!(world.run("run-1").summary.as_deref(), Some("tree did not change"));
    }

    #[test]
    fn a_terminal_failure_cancels_queued_steps_and_an_unenrolled_project_is_an_error() {
        let mut world = World::new();
        let run = Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "running", "cycle": 0})).unwrap();
        world.view.put(&run);
        let failed = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed",
            "attempt": 1, "max_attempts": 1, "result": {"ok": false, "summary": "boom"}}),
        )
        .unwrap();
        world.view.put(&failed);
        world.view.put(
            &Step::from_v1(&json!({"id": "job-2", "run_id": "run-1", "stage": "implement", "status": "queued"}))
                .unwrap(),
        );
        world.view.put(
            &Step::from_v1(&json!({"id": "job-3", "run_id": "run-1", "stage": "answer", "status": "running"})).unwrap(),
        );
        let events = try_on_failure(&mut world.ctx(), &run, &failed).unwrap();
        world.apply(&events);
        assert_eq!(world.run("run-1").summary.as_deref(), Some("Implement failed: boom"));
        assert_eq!(world.view.step("job-2").unwrap().status(), Some(StepStatus::Cancelled));
        assert_eq!(world.view.step("job-3").unwrap().status(), Some(StepStatus::Running));
        let stray = Run::from_v1(&json!({"id": "run-2", "project": "gone", "status": "running"})).unwrap();
        let step = Step::from_v1(&json!({"id": "job-9", "run_id": "run-2", "stage": "implement", "status": "failed"}))
            .unwrap();
        assert_eq!(
            try_on_failure(&mut world.ctx(), &stray, &step),
            Err(Rejection::BadRequest("Project is not enrolled".into()))
        );
        assert!(on_failure(&mut world.ctx(), &stray, &step).is_empty());
    }
}
