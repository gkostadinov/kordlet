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
//! failure of the work. First of all, an agent step the owner restarted on the current settings goes back to the queue
//! from the checkpoint its worker kept ([`requeue_for_restart`]).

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

/// v1's `REPAIR_CYCLE_CEILING`.
pub const REPAIR_CYCLE_CEILING: i64 = crate::operator::REPAIR_CYCLE_CEILING;
/// v1's `DEFAULT_POLICY["max_code_repairs"]`: the default `max_repairs`.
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
                .filter(|h| {
                    matches!(
                        h.get("reason").and_then(Value::as_str),
                        Some("screen_unavailable" | crate::command::system::COMPUTER_USE_UNSETTLED)
                    )
                })
                .map(|h| 1 + h.get("repeats").and_then(Value::as_i64).unwrap_or(0).max(0))
                .sum::<i64>()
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

/// COMPUTER-USE-REQUEST-01: set on a running step whose card's computer use the owner revoked while it ran
/// (`board::card`'s copy of the request takes `computer_use` away from it). Its session still took the screen, so a
/// screen stop it reports is requeued as one ([`requeue_for_screen`]), without a hold: the next run needs no screen.
pub const COMPUTER_USE_REVOKED: &str = "computer_use_revoked";

/// The most held steps one beat gives back.
const SCREEN_RELEASES_PER_BEAT: usize = 16;

/// The step's screen hold while it still holds the step: [`SCREEN_WAIT`] has an `until` that is still the step's
/// `recovery_not_before` (a later recovery or quota wait is never released by a screen report).
pub(crate) fn own_screen_hold(doc: &Value) -> Option<&Value> {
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
    let granted = job.get("computer_use") == &Value::Bool(true);
    if g(&prior, "error").as_str() != Some(SCREEN_UNAVAILABLE)
        || !(granted || job.truthy(COMPUTER_USE_REVOKED))
        || may_have_published(job)
    {
        return None;
    }
    job.pop(COMPUTER_USE_REVOKED);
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
    if granted && own.is_none_or(|o| o < until) {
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

/// The step field a requeue for computer use writes while app approvals wait (COMPUTER-USE-REQUEST-01): `{"reason",
/// "message", "names", "worker_id", "at", "until", "prior_not_before"}` of the last time the machine that claimed the
/// step could not settle its request because an app waits for the owner's approval ([`requeue_for_computer_use`]).
/// The same pattern as [`SCREEN_WAIT`]: the step is held while `until` is still its `recovery_not_before`.
pub const COMPUTER_USE_WAIT: &str = "computer_use_wait";

/// The step field listing the machines a step that asks for computer use must not go to again
/// (COMPUTER-USE-REQUEST-01): `[{"worker_id", "reason", "names", "at"}]`, `reason` being `app_declined` (the owner
/// declined a listed app there) or `cannot_settle` (its agent cannot approve a listed app or site ahead of time).
pub const COMPUTER_USE_REFUSED: &str = "computer_use_refused";

/// How long a step requeued while app approvals wait is held back at most, in seconds; an app decision gives it back
/// early ([`release_computer_use_holds`]).
pub const COMPUTER_USE_HOLD_S: i64 = 3600;

/// How long a step is held back when its worker could not learn which apps wait (the controller's settlement did not
/// answer), in seconds: long enough that the worker that gave it back does not claim it again at once.
pub const COMPUTER_USE_RETRY_S: i64 = 60;

/// The most entries [`COMPUTER_USE_REFUSED`] keeps (the oldest go first).
const MAX_REFUSED: usize = 32;

/// The reasons a worker gives for a computer-use request it could not settle (`result.data.failure.reason` of the
/// error `computer_use_unsettled`).
/// `request_changed`: the card's request changed after the claim, so the claim's copy may grant what the owner no
/// longer allows; the step goes back with no hold and no refusal and is claimed again with the request in force.
pub const COMPUTER_USE_UNSETTLED_REASONS: [&str; 4] =
    ["apps_pending", "app_declined", "cannot_settle", "request_changed"];

/// The step's computer-use hold while it still holds the step: [`COMPUTER_USE_WAIT`] has an `until` that is still the
/// step's `recovery_not_before`.
pub fn own_computer_use_hold(doc: &Value) -> Option<&Value> {
    let wait = doc.get(COMPUTER_USE_WAIT).filter(|w| w.is_object())?;
    let until = wait.get("until").and_then(Value::as_f64)?;
    (doc.get("recovery_not_before").and_then(Value::as_f64) == Some(until)).then_some(wait)
}

/// The name the owner reads for a worker's machine: its `machine`, else its id.
pub fn machine_label(view: &dyn crate::view::View, worker_id: &str) -> String {
    view.worker(worker_id)
        .map(|w| w.to_v1())
        .and_then(|w| w.get("machine").and_then(Value::as_str).map(str::to_string))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| worker_id.to_string())
}

/// The controller's words for a computer-use request a machine could not settle (COMPUTER-USE-REQUEST-01).
pub fn computer_use_message(reason: &str, names: &[String], machine: &str, harness: &str) -> String {
    let named = names.join(", ");
    match reason {
        "apps_pending" if named.is_empty() => format!("Waiting for your approval to use apps on {machine}"),
        "apps_pending" => format!("Waiting for your approval to use {named} on {machine}"),
        "app_declined" if named.is_empty() => {
            format!("You declined an app on {machine}, so this step runs on another machine")
        }
        "app_declined" => format!("You declined {named} on {machine}, so this step runs on another machine"),
        "request_changed" => "The card's computer use changed; this step starts again with the new request".to_string(),
        _ => {
            let agent = crate::sched::fallback::agent_label(harness);
            if named.is_empty() {
                format!("{agent} on {machine} cannot approve the listed apps and sites ahead of time")
            } else {
                format!("{agent} on {machine} cannot approve {named} ahead of time")
            }
        }
    }
}

/// Adds `{worker_id, reason, names, at}` to a step's [`COMPUTER_USE_REFUSED`], replacing an earlier entry for the same
/// worker and reason.
fn add_refused(doc: &mut Map<String, Value>, worker_id: &str, reason: &str, names: &[String], at: &str) {
    let mut list = doc
        .get(COMPUTER_USE_REFUSED)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    list.retain(|e| {
        !(e.get("worker_id").and_then(Value::as_str) == Some(worker_id)
            && e.get("reason").and_then(Value::as_str) == Some(reason))
    });
    list.push(json!({"worker_id": worker_id, "reason": reason, "names": names, "at": at}));
    if list.len() > MAX_REFUSED {
        list.drain(..list.len() - MAX_REFUSED);
    }
    doc.insert(COMPUTER_USE_REFUSED.into(), Value::Array(list));
}

/// COMPUTER-USE-REQUEST-01: an app decision (accepted, declined or expired) for `worker_id` gives back early the queued
/// steps of `run_id` that a requeue for computer use holds for that worker: each gets its own not-before time back
/// (the one it had before the hold, else none). With `declined_app`, the steps held there and every queued step whose
/// request lists that app also must not go to that machine again ([`COMPUTER_USE_REFUSED`], `app_declined`).
pub fn release_computer_use_holds(
    view: &dyn crate::view::View,
    run_id: &str,
    worker_id: &str,
    declined_app: Option<&str>,
    now: TsUs,
) -> Vec<NewEvent> {
    use kordlet_types::link::ComputerUseRequest;
    let mut events = Vec::new();
    for step in view.steps_of_run(run_id) {
        let doc = step.to_v1();
        if doc.get("status").and_then(Value::as_str) != Some("queued") {
            continue;
        }
        let Some(request) = ComputerUseRequest::of_step(&doc) else {
            continue;
        };
        let held = own_computer_use_hold(&doc)
            .filter(|w| w.get("worker_id").and_then(Value::as_str) == Some(worker_id))
            .cloned();
        let lists = declined_app.is_some_and(|app| request.allows_app(app));
        if held.is_none() && !lists {
            continue;
        }
        let mut after = doc.as_object().cloned().unwrap_or_default();
        if let Some(wait) = &held {
            match wait.get("prior_not_before").and_then(Value::as_f64) {
                Some(prior) => {
                    after.insert("recovery_not_before".into(), json!(prior));
                }
                None => {
                    after.remove("recovery_not_before");
                }
            }
        }
        if let Some(app) = declined_app {
            add_refused(&mut after, worker_id, "app_declined", &[app.to_string()], &v1_now(now));
        }
        let before = doc.as_object().cloned().unwrap_or_default();
        events.extend(crate::board::card::json_put(
            step::KIND,
            step.id(),
            Some(&before),
            &after,
        ));
    }
    events
}

/// COMPUTER-USE-REQUEST-01: a step that asks for computer use ([`kordlet_types::link::ComputerUseRequest::of_step`])
/// whose worker reports `computer_use_unsettled` (it could not settle the request before anything started: an app
/// waits for the owner's approval, an app was declined there, or its agent cannot approve a listed app or site ahead of
/// time) goes back to the queue instead of failing, exactly as [`requeue_for_screen`] does: the attempt is recorded in
/// `attempt_history` with the reason `computer_use_unsettled` and does not count against `max_attempts`, which rises by
/// one; the lease, routing and dispatch block are cleared; the run's `summary` becomes the message (but for a follow-up
/// answer's step); `job.computer_use_requeued` shows it on the timeline.
///
/// The names and the message are the controller's own: for `apps_pending` and `app_declined` the apps are recomputed
/// from its approvals and the machine's allow-list, for `cannot_settle` only the reported names that the step's own
/// request lists are kept. `apps_pending` holds the step back up to [`COMPUTER_USE_HOLD_S`] ([`COMPUTER_USE_WAIT`]),
/// released early by an app decision; `app_declined` and `cannot_settle` add the machine to [`COMPUTER_USE_REFUSED`],
/// so the step goes to another machine.
///
/// `None` for any other failure, for a step that asks for no computer use, and for a step whose outcome may be outside
/// already ([`may_have_published`]).
pub fn requeue_for_computer_use(ctx: &mut Ctx<'_>, run: &mut Row, job: &mut Row) -> Option<Vec<NewEvent>> {
    use crate::command::system::COMPUTER_USE_UNSETTLED;
    use kordlet_types::link::{ComputerUseRequest, app_matches, normalize_site};
    let prior = job.get("result").as_object().cloned().unwrap_or_default();
    if g(&prior, "error").as_str() != Some(COMPUTER_USE_UNSETTLED) || may_have_published(job) {
        return None;
    }
    // A step whose request the owner revoked after the claim asks for none now; it still goes back, not to failure.
    let request = ComputerUseRequest::of_step(&job.value()).unwrap_or_default();
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let reason = Some(text(g(&failure, "reason")))
        .filter(|r| COMPUTER_USE_UNSETTLED_REASONS.contains(r))
        .unwrap_or("cannot_settle")
        .to_string();
    let worker_id = job.str("worker_id").to_string();
    let harness = job.str("harness").to_string();
    let machine = machine_label(ctx.view, &worker_id);
    let card_id = run.str("card_id").to_string();
    let card_id = if card_id.is_empty() {
        run.id().to_string()
    } else {
        card_id
    };
    let names: Vec<String> = match reason.as_str() {
        "cannot_settle" => g(&failure, "names")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|name| {
                if let Some(app) = request.apps.iter().find(|a| app_matches(a, name)) {
                    return Some(app.clone());
                }
                let site = normalize_site(name).ok()?;
                request.sites.iter().find(|s| **s == site).cloned()
            })
            .fold(Vec::new(), |mut kept, name| {
                if !kept.contains(&name) {
                    kept.push(name);
                }
                kept
            }),
        "request_changed" => Vec::new(),
        wanted => {
            let state = if wanted == "apps_pending" {
                "pending"
            } else {
                "declined"
            };
            let allowed = crate::command::system::machine_apps(ctx.view, &worker_id);
            request
                .apps
                .iter()
                .filter(|app| !allowed.iter().any(|a| app_matches(a, app)))
                .filter(|app| {
                    crate::board::card::app_approval_state(ctx.view, &card_id, &worker_id, app)
                        .is_some_and(|(s, _)| s == state)
                })
                .cloned()
                .collect()
        }
    };
    let message = computer_use_message(&reason, &names, &machine, &harness);
    let mut out = Vec::new();
    let mut previous = Map::new();
    for key in ["worker_id", "machine", "harness", "attempt"] {
        previous.insert(key.into(), job.get(key).clone());
    }
    previous.insert("reason".into(), json!(COMPUTER_USE_UNSETTLED));
    previous.insert("computer_use_reason".into(), json!(reason));
    previous.insert("message".into(), json!(message));
    previous.insert("names".into(), json!(names));
    previous.insert("summary".into(), json!(py::clip(&py::str(g(&prior, "summary")), 4000)));
    previous.insert("session_id".into(), g(&prior, "session_id").clone());
    let checkpoint = prior.get("data").and_then(|d| d.get("git")).cloned();
    previous.insert("checkpoint".into(), checkpoint.unwrap_or(json!({})));
    previous.insert("result".into(), Value::Object(prior));
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    // An app can wait for the owner for days, and each hold that ends brings one more identical requeue: it counts in
    // the last entry's `repeats` (see `operator::free_requeues`) rather than growing the history by a whole result.
    let same = |last: &Value| {
        ["reason", "computer_use_reason", "worker_id", "names"]
            .iter()
            .all(|k| last.get(*k) == previous.get(*k))
    };
    match history.last_mut() {
        Some(last) if same(last) => {
            let repeats = last.get("repeats").and_then(Value::as_i64).unwrap_or(0) + 1;
            let first = last.get("first_attempt").or(last.get("attempt")).cloned();
            previous.insert("repeats".into(), json!(repeats));
            previous.insert("first_attempt".into(), first.unwrap_or(Value::Null));
            *last = Value::Object(previous);
        }
        _ => history.push(Value::Object(previous)),
    }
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
    let at = v1_now(ctx.now);
    if reason == "apps_pending" && !request.is_none() {
        let mut wait = json!({"reason": reason, "message": message, "names": names, "worker_id": worker_id,
            "at": at});
        {
            // With no app named the worker could not learn which wait (the settlement did not answer): a short hold,
            // so the worker that gave the step back does not take it again at once.
            let hold = if names.is_empty() {
                COMPUTER_USE_RETRY_S
            } else {
                COMPUTER_USE_HOLD_S
            };
            let until = (ctx.now.0.div_euclid(TsUs::SECOND) + hold) as f64;
            let own = job.get("recovery_not_before").as_f64();
            if own.is_none_or(|o| o < until) {
                wait["until"] = json!(until);
                wait["prior_not_before"] = own.map_or(Value::Null, |o| json!(o));
                job.set("recovery_not_before", json!(until));
            }
        }
        job.set(COMPUTER_USE_WAIT, wait);
    } else if reason != "request_changed" && (reason == "cannot_settle" || !names.is_empty()) {
        add_refused(&mut job.cur, &worker_id, &reason, &names, &at);
    }
    job.put(&mut out);
    let stage = job.str("stage").to_string();
    if stage != "answer" {
        run.set("summary", json!(message));
        run.set("updated_at", json!(v1_now(ctx.now)));
        run.put(&mut out);
    }
    event(
        &mut out,
        "job.computer_use_requeued",
        json!({"job_id": job.id(), "stage": stage, "reason": reason, "message": message, "names": names,
               "worker_id": worker_id, "attempt": job.get("attempt")}),
        Some(run.id()),
    );
    Some(out)
}

/// RESTART-STEP-01: the step field the owner's restart writes on a running agent step (`operator::restart_step`):
/// `{"attempt", "at", "actor", "worker_id", "harness", "next_harness"}`, and `from`, the checkpoint an implementation
/// was given ([`checkpoint_of`]). It applies only to the attempt it names ([`restart_pending`]), so one left on the
/// step never touches a later attempt; the requeue it leads to removes it.
pub const RESTART_REQUESTED: &str = "restart_requested";

/// RESTART-STEP-01: the checkpoint an implementation's next claim continues from (`sched::workspace`): the `data.git`
/// of its failed result when that carries a bundle. `None` for another stage, a success or a result with no bundle.
pub fn checkpoint_of(job: &Row) -> Option<Value> {
    let result = job.get("result").as_object()?;
    let git = result.get("data").and_then(|d| d.get("git"))?;
    let bundle = git.get("bundle").filter(|b| crate::entities::run::truthy(b));
    (job.str("stage") == "implement" && result.get("ok") == Some(&Value::Bool(false)) && bundle.is_some())
        .then(|| git.clone())
}

/// RESTART-STEP-01: the `attempt_history` reason of an attempt stopped for the owner's restart; such an attempt spends
/// none of the step's attempts (`operator::free_requeues`).
pub const OWNER_RESTART: &str = "owner_restart";

/// RESTART-STEP-01: the stages the owner may restart: the agent steps, which publish nothing. A test, a merge, a deploy
/// and an answer are not restarted.
pub const RESTARTABLE_STAGES: [&str; 3] = kordlet_types::link::RESTARTABLE_STAGES;

/// RESTART-STEP-01: whether the owner asked the step's current attempt to restart: [`RESTART_REQUESTED`] names that
/// attempt. The step's status is not read: a heartbeat asks for it only on a running step, a completion after it.
pub fn restart_requested(job: &Value) -> bool {
    let attempt = job.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    attempt > 0
        && job
            .get(RESTART_REQUESTED)
            .and_then(|r| r.get("attempt"))
            .and_then(Value::as_i64)
            == Some(attempt)
}

/// RESTART-STEP-01: whether a worker holding the step must stop its attempt for a restart: the step runs and the owner
/// asked its current attempt to restart ([`restart_requested`]). Heartbeat and transcript answers carry it as
/// `kordlet_types::link::RESTART_KEY`.
pub fn restart_pending(job: &Value) -> bool {
    job.get("status").and_then(Value::as_str) == Some("running") && restart_requested(job)
}

/// RESTART-STEP-01: the summary a run gets back when its step keeps its result although the owner asked its attempt
/// to restart (it finished, or failed on its own, before its worker stopped it; `complete` then drops the request):
/// the one it had before the request, while the run still says the step restarts. Otherwise none.
pub fn summary_after_kept_result(run: &Map<String, Value>, stage: &str, request: &Value) -> Option<Value> {
    (g(run, "summary").as_str() == Some(restart_message(stage).as_str())).then(|| {
        request
            .get("summary")
            .filter(|s| s.is_string())
            .cloned()
            .unwrap_or_else(|| json!(""))
    })
}

/// RESTART-STEP-01: what the card says while a restarted step waits to run again.
pub fn restart_message(stage: &str) -> String {
    let name = match stage {
        "plan" => "the plan",
        "implement" => "the implementation",
        "review" => "the review",
        _ => "the step",
    };
    if stage == "implement" {
        format!("Restarting {name} on the current settings; its work is kept")
    } else {
        format!("Restarting {name} on the current settings")
    }
}

/// RESTART-STEP-01: an agent step the owner restarted (`operator::restart_step`) whose worker stopped the attempt and
/// kept its work (`kordlet_types::link::RESTART_ERROR`: an implementation's unfinished work committed and uploaded as
/// the result's `data.git` checkpoint) goes back to the queue without spending an attempt, so its next claim reads the
/// current effective profile (a machine's model the owner changed on the Machines page, say).
///
/// As [`requeue_for_screen`]: the result, and with it the checkpoint, is kept (an implementation's next attempt
/// continues on top of it, as after a timeout: `sched::workspace`); dependencies are kept; the lease, routing and
/// dispatch block are cleared; the attempt is recorded in `attempt_history` with the reason [`OWNER_RESTART`], the
/// profile it ran on and its checkpoint, and does not count against `max_attempts`, which rises by one (its number is
/// not reused). The harness stays the step's unless the request named the one the owner pinned on the card since. No
/// recovery and no repair run; the run keeps its status and its summary says the step restarts; `job.restart_queued`
/// shows it on the timeline.
///
/// `None` (routed as before) when the request is not for this attempt, when the worker answered anything else (the
/// session ended on its own, or the work could not be kept), and for a step whose outcome may be outside already
/// ([`may_have_published`]) or that is not an agent step ([`RESTARTABLE_STAGES`]): such a step is never restarted.
pub fn requeue_for_restart(ctx: &mut Ctx<'_>, run: &mut Row, job: &mut Row) -> Option<Vec<NewEvent>> {
    let request = job.get(RESTART_REQUESTED).as_object().cloned()?;
    let prior = job.get("result").as_object().cloned().unwrap_or_default();
    let stage = job.str("stage").to_string();
    if !restart_requested(&job.value())
        || g(&prior, "error").as_str() != Some(kordlet_types::link::RESTART_ERROR)
        || !RESTARTABLE_STAGES.contains(&stage.as_str())
        || may_have_published(job)
    {
        return None;
    }
    // An implementation whose worker could not keep every change (a merge in progress, conflict markers) says so.
    let message = match g(&prior, "data").pointer("/restart") {
        Some(r)
            if stage == "implement"
                && r.get("kept") == Some(&json!(false))
                && r.get("before_session") != Some(&json!(true)) =>
        {
            "Restarting the implementation on the current settings from its last commit; changes of an unfinished \
             merge or with conflict markers were not kept"
                .to_string()
        }
        _ => restart_message(&stage),
    };
    // An implementation stopped before it had work of its own to keep continues from the checkpoint it was given.
    let mut kept = prior.clone();
    if checkpoint_of(job).is_none()
        && let Some(from) = request
            .get("from")
            .filter(|f| f.get("bundle").is_some_and(crate::entities::run::truthy))
    {
        let mut data = g(&kept, "data").as_object().cloned().unwrap_or_default();
        data.insert("git".into(), from.clone());
        kept.insert("data".into(), Value::Object(data));
    }
    let mut previous = Map::new();
    for key in ["worker_id", "machine", "harness", "attempt"] {
        previous.insert(key.into(), job.get(key).clone());
    }
    previous.insert("reason".into(), json!(OWNER_RESTART));
    previous.insert("message".into(), json!(message));
    previous.insert("requested_at".into(), g(&request, "at").clone());
    // What the stopped attempt ran on: the next claim reads the profile in force then.
    previous.insert("profile".into(), job.get("harness_profile").clone());
    previous.insert("summary".into(), json!(py::clip(&py::str(g(&prior, "summary")), 4000)));
    previous.insert("session_id".into(), g(&prior, "session_id").clone());
    let checkpoint = kept.get("data").and_then(|d| d.get("git")).cloned();
    let head = checkpoint
        .as_ref()
        .and_then(|c| c.get("head"))
        .cloned()
        .unwrap_or(Value::Null);
    previous.insert("checkpoint".into(), checkpoint.unwrap_or(json!({})));
    previous.insert("result".into(), Value::Object(prior.clone()));
    let mut history = job.get("attempt_history").as_array().cloned().unwrap_or_default();
    history.push(Value::Object(previous));
    job.set("attempt_history", Value::Array(history));
    if let Some(max) = job.get("max_attempts").as_i64() {
        job.set("max_attempts", json!(max + 1));
    }
    let harness = job.get("harness").clone();
    if let Some(next) = request
        .get("next_harness")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
    {
        job.set("harness", json!(next));
    }
    if kept != prior {
        job.set("result", Value::Object(kept));
    }
    job.pop("result_hash");
    job.pop(RESTART_REQUESTED);
    crate::operator::requeue(job);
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
    let mut out = Vec::new();
    job.put(&mut out);
    run.set("summary", json!(message));
    run.set("updated_at", json!(v1_now(ctx.now)));
    run.put(&mut out);
    event(
        &mut out,
        "job.restart_queued",
        json!({"job_id": job.id(), "stage": stage, "attempt": job.get("attempt"), "reason": OWNER_RESTART,
               "message": message, "harness": harness, "next_harness": job.get("harness"), "checkpoint_head": head}),
        Some(run.id()),
    );
    Some(out)
}

/// v1 `_failure` (`controller.py:2033-2123`). The view must already hold the step's failure.
///
/// `RoleRouting`: a routed step's outcome is recorded last (`routing_policy::outcome_event`), except for a step the
/// owner restarted ([`requeue_for_restart`]), a carried step requeued after a flip ([`requeue_after_flip`]), a step
/// requeued for the screen ([`requeue_for_screen`]) and a step requeued because its computer-use request was not
/// settled ([`requeue_for_computer_use`]): the owner, the flip, the owner's use of the screen or a waiting app approval,
/// not the route, ended that attempt.
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    if let Some(events) = requeue_for_restart(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
        return events;
    }
    if let Some(events) = requeue_after_flip(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
        return events;
    }
    if let Some(events) = requeue_for_screen(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
        return events;
    }
    if let Some(events) = requeue_for_computer_use(ctx, &mut Row::of_run(run), &mut Row::of_step(step)) {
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
    // IDEAS-01: a failed merge step of an idea's finish run: an idea that is no longer live publishes nothing more,
    // and a live idea records what the worker showed of its pull request before the failure is routed as usual.
    if stage == "merge" {
        if let Some(events) = crate::idea_finish::publication_failed(ctx, run, step) {
            return Ok(events);
        }
        let noted = crate::idea_finish::finish_lineage(ctx.view, &run.to_v1())
            .map(|idea| crate::idea_finish::noted_pull_request(ctx, &idea.draft_id, step))
            .unwrap_or_default();
        if !noted.is_empty() {
            let routed = crate::engine::on_top(ctx, &noted, |c| try_on_failure(c, run, step))?;
            let mut out = noted;
            out.extend(routed);
            return Ok(out);
        }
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
    // DESKTOP-AGENTS-01: the repair stays where the implementation was pinned, with an agent that has computer use.
    let meant = harness.as_str().unwrap_or_default().to_string();
    let pin = on_top(ctx, out, |c| {
        crate::sched::fallback::implementation_pin(c.view, run.id(), &meant)
    });
    let opts = StepOptions {
        title: Some(format!("Repair {stage} findings")),
        harness: pin
            .as_ref()
            .and_then(|p| p.harness.clone())
            .or_else(|| harness.as_str().map(str::to_string)),
        requirements: pin.as_ref().map(|p| p.requirements.clone()).unwrap_or_default(),
        ..StepOptions::default()
    };
    let mut repair = on_top_mut(ctx, out, |ctx, out| {
        pipeline::job(ctx, out, run, "implement", &prompt, opts)
    })?;
    if let Some(agents) = pin.and_then(|p| p.desktop) {
        repair.set(crate::sched::fallback::STEP_DESKTOP_AGENTS, agents);
    }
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

    /// COMPUTER-USE-REQUEST-01: the worker `id` passed a desktop check for Codex and Claude a minute ago and settles
    /// their computer-use requests, apps and sites included.
    fn checked_desktop(world: &mut World, id: &str) {
        let now_s = world.now.0 / 1_000_000;
        let mut doc = world.view.worker(id).unwrap().to_v1();
        let passed = json!({"level": "desktop", "verified_at": now_s - 60, "checked_at": now_s - 60, "reason": null});
        doc["computer_use"] = json!({"codex": passed, "claude": passed});
        doc["computer_use_settle"] =
            json!({"codex": {"apps": true, "sites": true}, "claude": {"apps": true, "sites": true}});
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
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
        complete_as(world, "alpha", job, result)
    }

    fn complete_as(world: &mut World, worker: &str, job: &Value, result: Value) -> Vec<NewEvent> {
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result});
        let cmd = crate::command::worker::Cmd::Complete {
            worker_id: worker.into(),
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
        checked_desktop(&mut world, "alpha");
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
        // COMPUTER-USE-REQUEST-01: the owner revoked computer use while the session ran with the screen: its screen stop
        // still goes back for free, with no hold, since the next run needs no screen.
        let events = requeue(&mut world, json!({"computer_use": false, "computer_use_revoked": true})).unwrap();
        world.apply(&events);
        let doc = world.view.step(&test).unwrap().to_v1();
        assert_eq!(doc["status"], json!("queued"));
        assert!(doc[SCREEN_WAIT].get("until").is_none(), "no screen hold: {doc}");
        assert!(doc.get(COMPUTER_USE_REVOKED).is_none(), "{doc}");
    }

    /// COMPUTER-USE-REQUEST-01: a run whose card asks for `request`, planned to one Codex task, and the worker `alpha`
    /// (host-a) online without any computer-use check yet; answers the run and its implement step.
    fn asking_run(world: &mut World, request: Value) -> (String, String) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        let mut run = world.run(&run_id).to_v1();
        run["computer_use_request"] = request;
        world.view.put(&Run::from_v1(&run).unwrap());
        world.plan(&run_id, one_task());
        put_worker(world, "alpha", "host-a");
        let code = world.step_of(&run_id, "implement");
        (run_id, code.id().to_string())
    }

    fn put_worker(world: &mut World, id: &str, machine: &str) {
        let doc = json!({"id": id, "machine": machine, "harnesses": ["codex", "claude"], "projects": ["demo"],
            "capacity": 1, "registered_at": "2023-11-14T22:00:00+00:00"});
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        world.view.seen.insert(id.to_string(), world.now);
    }

    /// `worker` claims; an agent step is routed first, and the router names `worker` with the step's own agent.
    fn claim_as(world: &mut World, worker: &str) -> Option<Value> {
        let take = |world: &mut World, ticket: Option<String>| {
            let cmd = crate::command::worker::Cmd::Claim {
                worker_id: worker.into(),
                interactive: false,
                ticket,
            };
            world.decide(crate::engine::Command::Worker(cmd)).expect("claim").reply
        };
        match take(world, None) {
            crate::reply::Reply::Claim { job } => job,
            crate::reply::Reply::ClaimPending { ticket } => {
                let answer = json!({"worker_id": worker, "harness": "codex", "source": "router", "usage": {}});
                let answered = crate::claim::route_answered(&mut world.ctx(), &ticket, &answer).unwrap();
                world.commit(&answered);
                match take(world, Some(ticket)) {
                    crate::reply::Reply::Claim { job } => job,
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
    }

    fn settle(world: &mut World, worker: &str, job: &str) -> Value {
        let cmd = crate::command::system::Cmd::SettleComputerUse {
            worker_id: worker.into(),
            job_id: job.into(),
        };
        match world.decide(crate::engine::Command::System(cmd)).expect("settle").reply {
            crate::reply::Reply::V1(answer) => answer,
            other => panic!("{other:?}"),
        }
    }

    fn unsettled(reason: &str, names: Value) -> Value {
        json!({"ok": false, "error": "computer_use_unsettled", "summary": "Free text from the worker",
               "data": {"failure": {"category": "computer_use", "reason": reason, "names": names},
                        "git": {"base_commit": A40, "head": A40}}})
    }

    /// The owner decides an app approval as on the approvals inbox, and the card family's reaction to the decision
    /// runs, as the writer runs it after the decision commits.
    fn decide_app(world: &mut World, id: &str, accepted: bool) {
        world
            .decide(crate::engine::Command::System(
                crate::command::system::Cmd::DecideComputerUseApp {
                    approval_id: id.into(),
                    accepted,
                    allow_on_machine: false,
                    channel: crate::approval::Channel::Web,
                },
            ))
            .expect("decided");
        let envelope = kordlet_types::Envelope {
            seq: 1,
            v1_cursor: None,
            id: "e1".into(),
            ts: world.now,
            stream: format!("approval:{id}"),
            stream_rev: 2,
            kind: "approval.decided".into(),
            ver: 1,
            actor: "owner".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"id": id}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        let (flags, config) = (world.flags.clone(), world.config.clone());
        let subs = crate::command::card::react(&world.view, &[envelope], world.now, &flags, &config);
        assert_eq!(subs.len(), 1, "one reaction to the app decision");
        for sub in subs {
            let d = crate::engine::decide(&mut world.ctx(), sub).expect("reaction");
            world.commit(&d);
        }
    }

    // COMPUTER-USE-REQUEST-01: a step that asks for Desktop with apps goes only to a machine whose checked level for its
    // agent covers it and that settles apps ahead of time. The machine that claims it settles the request before
    // anything starts: an app on the owner's allow-list is allowed, every other one gets one app approval. When the
    // worker reports that approvals wait, the step goes back to the queue without spending an attempt, the controller
    // names the apps from its own approvals (not the worker's words) and holds the step; the owner's decision gives it
    // back at once, and the next claim settles with the app approved.
    #[test]
    fn a_step_waiting_for_app_approvals_is_held_without_spending_an_attempt_until_the_owner_decides() {
        let mut world = World::new();
        let request = json!({"level": "desktop", "apps": ["Safari", "Notes"], "sites": []});
        let (run_id, code) = asking_run(&mut world, request.clone());
        let doc = world.view.step(&code).unwrap().to_v1();
        assert_eq!(
            (&doc["computer_use_request"], &doc["computer_use"]),
            (&request, &json!(true)),
            "the run's request reaches its steps with the screen guard's grant"
        );
        assert_eq!(
            claim_as(&mut world, "alpha"),
            None,
            "no checked level, no computer-use step"
        );
        checked_desktop(&mut world, "alpha");
        world
            .decide(crate::engine::Command::System(
                crate::command::system::Cmd::SetMachineApps {
                    worker_id: "alpha".into(),
                    change: crate::command::system::AppsChange::Add(vec!["notes".into()]),
                    key: None,
                },
            ))
            .unwrap();
        let job = claim_as(&mut world, "alpha").expect("a covering machine claims it");
        assert_eq!(job["id"], json!(code));

        let answer = settle(&mut world, "alpha", &code);
        assert_eq!((&answer["status"], &answer["request"]), (&json!("waiting"), &request));
        let apps = answer["apps"].as_array().unwrap();
        assert_eq!(
            (&apps[0]["app"], &apps[0]["state"]),
            (&json!("Safari"), &json!("pending"))
        );
        assert_eq!(
            (&apps[1]["app"], &apps[1]["state"], &apps[1]["approval_id"]),
            (&json!("Notes"), &json!("allowed"), &Value::Null)
        );
        let approval = apps[0]["approval_id"].as_str().unwrap().to_string();
        let doc = world.view.entity(crate::entities::approval::KIND, &approval).unwrap();
        assert_eq!(
            (
                &doc["kind"],
                &doc["subject"],
                &doc["payload"]["params"]["app"],
                &doc["payload"]["params"]["machine"]
            ),
            (
                &json!("computer_use_app"),
                &json!(format!("computer_use_app:{run_id}:alpha:safari")),
                &json!("Safari"),
                &json!("host-a")
            )
        );
        let again = settle(&mut world, "alpha", &code);
        assert_eq!(
            again["apps"][0]["approval_id"],
            json!(approval),
            "one approval per app, not one per settle"
        );

        // The worker reports that it waits; it names Notes too, but the controller names only what waits.
        let events = complete(
            &mut world,
            &job,
            unsettled("apps_pending", json!(["Safari", "Notes", "Mail"])),
        );
        let message = "Waiting for your approval to use Safari on host-a";
        let requeued = events
            .iter()
            .find(|e| e.event.kind_name() == "job.computer_use_requeued")
            .unwrap_or_else(|| panic!("{:?}", kinds(&events)));
        assert_eq!(requeued.event.payload()["data"]["names"], json!(["Safari"]));
        assert!(
            !kinds(&events)
                .iter()
                .any(|k| k.starts_with("recovery.") || k.starts_with("repair.")),
            "{:?}",
            kinds(&events)
        );
        let doc = world.view.step(&code).unwrap().to_v1();
        let until = (world.now.0.div_euclid(TsUs::SECOND) + COMPUTER_USE_HOLD_S) as f64;
        assert_eq!(
            (&doc["status"], &doc["max_attempts"], &doc["recovery_not_before"]),
            (
                &json!("queued"),
                &json!(job["max_attempts"].as_i64().unwrap() + 1),
                &json!(until)
            ),
            "the attempt does not count, and the step is held"
        );
        assert_eq!(
            (
                &doc[COMPUTER_USE_WAIT]["reason"],
                &doc[COMPUTER_USE_WAIT]["message"],
                &doc[COMPUTER_USE_WAIT]["names"]
            ),
            (&json!("apps_pending"), &json!(message), &json!(["Safari"]))
        );
        let last = doc["attempt_history"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (&last["reason"], &last["computer_use_reason"]),
            (&json!("computer_use_unsettled"), &json!("apps_pending"))
        );
        assert_eq!(world.run(&run_id).to_v1()["summary"], json!(message));
        assert_eq!(claim_as(&mut world, "alpha"), None, "held while the approval waits");

        // The owner approves; the reaction gives the step back and the next claim settles.
        decide_app(&mut world, &approval, true);
        let doc = world.view.step(&code).unwrap().to_v1();
        assert!(doc.get("recovery_not_before").is_none_or(Value::is_null), "{doc}");
        let again = claim_as(&mut world, "alpha").expect("given back");
        assert_eq!((&again["id"], &again["attempt"]), (&json!(code), &json!(2)));
        let answer = settle(&mut world, "alpha", &code);
        assert_eq!(answer["status"], json!("settled"));
        assert_eq!(answer["apps"][0]["state"], json!("approved"));
    }

    // COMPUTER-USE-REQUEST-01: identical app waits fold into one history entry that counts its repeats, and none of them
    // counts against the owner's retry limit; a wait the controller cannot name an app for (the settlement never
    // answered) holds the step only briefly; a request that changed after the claim goes back with no hold and no
    // refusal, to be claimed again with the request in force.
    #[test]
    fn app_waits_fold_into_one_entry_and_a_changed_request_goes_back_untouched() {
        let mut world = World::new();
        let request = json!({"level": "desktop", "apps": ["Safari"], "sites": []});
        let (_run_id, code) = asking_run(&mut world, request);
        checked_desktop(&mut world, "alpha");
        let release = |world: &mut World| {
            let mut doc = world.view.step(&code).unwrap().to_v1();
            doc.as_object_mut().unwrap().remove("recovery_not_before");
            world.view.put(&crate::entities::step::Step::from_v1(&doc).unwrap());
        };
        for round in 0..3_i64 {
            let job = claim_as(&mut world, "alpha").expect("claimed");
            complete(&mut world, &job, unsettled("apps_pending", json!(["Safari"])));
            let doc = world.view.step(&code).unwrap().to_v1();
            let until = (world.now.0.div_euclid(TsUs::SECOND) + COMPUTER_USE_RETRY_S) as f64;
            assert_eq!(
                doc["recovery_not_before"],
                json!(until),
                "no approval exists: a short hold"
            );
            let history = doc["attempt_history"].as_array().unwrap();
            assert_eq!(history.len(), 1, "round {round}");
            let repeats = if round == 0 { Value::Null } else { json!(round) };
            assert_eq!(history[0]["repeats"], repeats, "round {round}");
            assert_eq!(crate::operator::free_requeues(doc.as_object().unwrap()), round + 1);
            release(&mut world);
        }
        let job = claim_as(&mut world, "alpha").expect("claimed");
        complete(&mut world, &job, unsettled("request_changed", json!([])));
        let doc = world.view.step(&code).unwrap().to_v1();
        assert_eq!(doc["status"], json!("queued"));
        assert!(doc.get("recovery_not_before").is_none_or(Value::is_null), "{doc}");
        assert!(
            doc.get(COMPUTER_USE_REFUSED)
                .is_none_or(|r| r.as_array().is_some_and(Vec::is_empty)),
            "{doc}"
        );
        assert_eq!(doc["attempt_history"].as_array().unwrap().len(), 2);
        assert_eq!(crate::operator::free_requeues(doc.as_object().unwrap()), 4);
    }

    // COMPUTER-USE-REQUEST-01: a retry or a rehome moves a computer-use step only onto an agent a machine has checked at
    // the requested level, never onto Paseo; any other step moves freely.
    #[test]
    fn a_computer_use_step_moves_only_onto_an_agent_a_machine_covers() {
        use crate::sched::fallback::computer_use_somewhere;
        let mut world = World::new();
        let (_run_id, code) = asking_run(&mut world, json!({"level": "desktop", "apps": [], "sites": []}));
        checked_desktop(&mut world, "alpha");
        let mut doc = world.view.worker("alpha").unwrap().to_v1();
        doc["computer_use"]["claude"]["level"] = json!("browser");
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        let alpha = world.view.worker("alpha").unwrap().to_v1();
        let job = world.view.step(&code).unwrap().to_v1();
        let now = world.now;
        assert!(computer_use_somewhere(&world.view, &job, "codex", &[&alpha], now));
        assert!(
            !computer_use_somewhere(&world.view, &job, "claude", &[&alpha], now),
            "only Browser is checked"
        );
        assert!(!computer_use_somewhere(&world.view, &job, "paseo", &[&alpha], now));
        assert!(!computer_use_somewhere(&world.view, &job, "codex", &[], now));
        let plain = json!({"id": "job-plain", "stage": "implement", "harness": "codex"});
        assert!(computer_use_somewhere(&world.view, &plain, "paseo", &[], now));
    }

    // COMPUTER-USE-REQUEST-01: an app the owner declines on a machine keeps the step off that machine: the reaction to
    // the decline gives the held step back and records the machine as refused, so only another covering machine takes
    // it. A worker's `app_declined` report records the same; `cannot_settle` keeps only names the request lists, and
    // an unknown reason reads as `cannot_settle`. Neither spends an attempt.
    #[test]
    fn a_declined_app_or_an_unsettleable_request_sends_the_step_to_another_machine() {
        let mut world = World::new();
        let request = json!({"level": "desktop", "apps": ["Safari"], "sites": ["example.com"]});
        let (run_id, code) = asking_run(&mut world, request);
        checked_desktop(&mut world, "alpha");
        let job = claim_as(&mut world, "alpha").unwrap();
        let answer = settle(&mut world, "alpha", &code);
        let approval = answer["apps"][0]["approval_id"].as_str().unwrap().to_string();
        complete(&mut world, &job, unsettled("apps_pending", json!(["Safari"])));
        decide_app(&mut world, &approval, false);
        let doc = world.view.step(&code).unwrap().to_v1();
        assert!(doc.get("recovery_not_before").is_none_or(Value::is_null), "{doc}");
        assert_eq!(
            (
                &doc[COMPUTER_USE_REFUSED][0]["worker_id"],
                &doc[COMPUTER_USE_REFUSED][0]["reason"],
                &doc[COMPUTER_USE_REFUSED][0]["names"]
            ),
            (&json!("alpha"), &json!("app_declined"), &json!(["Safari"]))
        );
        assert_eq!(
            claim_as(&mut world, "alpha"),
            None,
            "never again on the machine where Safari was declined"
        );

        // Another machine covers it and takes it; it reports the decline it found there too.
        put_worker(&mut world, "beta", "host-b");
        checked_desktop(&mut world, "beta");
        let job = claim_as(&mut world, "beta").expect("another machine");
        let settled = settle(&mut world, "beta", &code);
        let other = settled["apps"][0]["approval_id"].as_str().unwrap().to_string();
        assert_ne!(other, approval, "an app approval is per machine");
        decide_app(&mut world, &other, false);
        let events = complete_as(&mut world, "beta", &job, unsettled("app_declined", json!(["Safari"])));
        let requeued = events
            .iter()
            .find(|e| e.event.kind_name() == "job.computer_use_requeued")
            .unwrap();
        assert_eq!(
            requeued.event.payload()["data"]["message"],
            json!("You declined Safari on host-b, so this step runs on another machine")
        );

        // A third machine whose agent cannot settle what the request lists: only the request's own names are kept.
        put_worker(&mut world, "gamma", "host-c");
        checked_desktop(&mut world, "gamma");
        let job = claim_as(&mut world, "gamma").expect("a third machine");
        let max = job["max_attempts"].as_i64().unwrap();
        let events = complete_as(
            &mut world,
            "gamma",
            &job,
            unsettled(
                "cat_on_keyboard",
                json!(["safari", "Example.com", "evil.example", "Mail"]),
            ),
        );
        let requeued = events
            .iter()
            .find(|e| e.event.kind_name() == "job.computer_use_requeued")
            .unwrap();
        assert_eq!(
            (
                &requeued.event.payload()["data"]["reason"],
                &requeued.event.payload()["data"]["names"]
            ),
            (&json!("cannot_settle"), &json!(["Safari", "example.com"]))
        );
        let doc = world.view.step(&code).unwrap().to_v1();
        assert_eq!(doc["max_attempts"], json!(max + 1));
        let refused: Vec<_> = doc[COMPUTER_USE_REFUSED]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["worker_id"].as_str().unwrap(), e["reason"].as_str().unwrap()))
            .collect();
        assert_eq!(
            refused,
            [
                ("alpha", "app_declined"),
                ("beta", "app_declined"),
                ("gamma", "cannot_settle")
            ]
        );
        assert_eq!(claim_as(&mut world, "gamma"), None);
        assert!(
            world.run(&run_id).to_v1()["summary"]
                .as_str()
                .unwrap()
                .starts_with("Codex on host-c cannot approve")
        );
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

    // ------------------------------------------------------------------------------------- RESTART-STEP-01

    const SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    /// A run at its implementation, and the worker `alpha` that may take it and registered the restart capability.
    fn at_implement(world: &mut World) -> (String, String) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let doc = json!({"id": "alpha", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
            "capacity": 1, "registered_at": "2023-11-14T22:00:00+00:00",
            "capabilities": ["git-bundle-v1", kordlet_types::link::RESTART_CAPABILITY]});
        world.view.put(&crate::entities::worker::Worker::from_v1(&doc).unwrap());
        world.view.seen.insert("alpha".to_string(), world.now);
        let code = world.step_of(&run_id, "implement");
        (run_id, code.id().to_string())
    }

    /// `alpha` claims an agent step: the router is asked through a ticket and answers `alpha` with the step's harness.
    fn claim_routed(world: &mut World) -> Value {
        let take = |world: &mut World, ticket: Option<String>| {
            let cmd = crate::command::worker::Cmd::Claim {
                worker_id: "alpha".into(),
                interactive: false,
                ticket,
            };
            world.decide(crate::engine::Command::Worker(cmd)).expect("claim").reply
        };
        let ticket = match take(world, None) {
            crate::reply::Reply::Claim { job: Some(job) } => return job,
            crate::reply::Reply::ClaimPending { ticket } => ticket,
            other => panic!("no job claimed: {other:?}"),
        };
        let answer = json!({"worker_id": "alpha", "harness": "codex", "source": "router", "usage": {}});
        world
            .decide(crate::engine::Command::Worker(
                crate::command::worker::Cmd::RouteAnswered {
                    ticket: ticket.clone(),
                    answer,
                },
            ))
            .expect("route answered");
        match take(world, Some(ticket)) {
            crate::reply::Reply::Claim { job: Some(job) } => job,
            other => panic!("no job claimed: {other:?}"),
        }
    }

    /// The owner sets the Codex model of `alpha` on the Machines page.
    fn codex_model(world: &mut World, model: &str) {
        let body = json!({"profiles": {"codex": {"model": model}}});
        world
            .decide(crate::engine::Command::Operator(
                crate::command::operator::Cmd::SetNodeProfile {
                    node_id: "alpha".into(),
                    body: body.as_object().cloned().unwrap(),
                },
            ))
            .expect("node profile");
    }

    fn restart(world: &mut World, run_id: &str, body: Value) -> Result<Value, Rejection> {
        let decision = world.decide(crate::engine::Command::Operator(
            crate::command::operator::Cmd::RestartStep {
                run_id: run_id.into(),
                body: body.as_object().cloned().unwrap(),
            },
        ))?;
        match decision.reply {
            crate::reply::Reply::V1(value) => Ok(value),
            other => panic!("{other:?}"),
        }
    }

    /// The worker's heartbeat for its claimed `job`; answers the controller's reply.
    fn heartbeat(world: &mut World, job: &Value) -> Value {
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"]});
        let decision = world
            .decide(crate::engine::Command::Worker(crate::command::worker::Cmd::Heartbeat {
                worker_id: "alpha".into(),
                body: body.as_object().cloned().unwrap(),
            }))
            .expect("heartbeat");
        match decision.reply {
            crate::reply::Reply::V1(value) => value,
            other => panic!("{other:?}"),
        }
    }

    /// The worker's transcript post for its claimed `job`; answers the controller's reply.
    fn transcript(world: &mut World, job: &Value) -> Value {
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"],
                          "entries": [{"id": "e-1", "kind": "message", "text": "working"}]});
        let decision = world
            .decide(crate::engine::Command::Worker(
                crate::command::worker::Cmd::Transcript {
                    worker_id: "alpha".into(),
                    body: body.as_object().cloned().unwrap(),
                },
            ))
            .expect("transcript");
        match decision.reply {
            crate::reply::Reply::V1(value) => value,
            other => panic!("{other:?}"),
        }
    }

    /// What a worker answers for an implementation the owner's restart stopped: its unfinished work committed at
    /// `head` and uploaded as the bundle artifact `art-<n>` (recorded as the upload route records it).
    fn restarted(world: &mut World, run_id: &str, n: u32, head: &str) -> Value {
        let id = format!("art-{n}");
        let meta = json!({"id": id, "run_id": run_id, "sha256": SHA, "kind": "git_bundle"});
        world.apply(&[crate::view::fields_set(
            crate::pipeline::ARTIFACT_KIND,
            &id,
            meta.as_object().cloned().unwrap(),
            Vec::new(),
        )]);
        json!({"ok": false, "error": kordlet_types::link::RESTART_ERROR,
               "summary": "Stopped to restart on the current settings; the unfinished work is kept.",
               "data": {"git": {"base_commit": A40, "head": head,
                                "bundle": {"id": id, "sha256": SHA, "head": head, "base_commit": A40}},
                        "restart": {"kept": true}}})
    }

    /// The attempts a step has used: its claims but the ones given back for free (`operator::free_requeues`).
    fn spent(doc: &Value) -> i64 {
        doc["attempt"].as_i64().unwrap_or(0) - crate::operator::free_requeues(doc.as_object().unwrap())
    }

    // RESTART-STEP-01: the owner changed the machine's Codex model while an implementation ran on the old one. The
    // owner's restart keeps the step running and asks its worker (in the heartbeat's answer) to stop; the worker keeps
    // the unfinished work as a checkpoint and answers the restart. The step goes back to the queue without spending an
    // attempt, with no recovery or repair, and its next claim runs on the new model, with the same harness, on top of
    // the checkpoint, having used as many attempts as the stopped one had.
    #[test]
    fn a_restarted_implementation_comes_back_from_its_checkpoint_on_the_new_profile_without_spending_an_attempt() {
        let mut world = World::new();
        let (run_id, code) = at_implement(&mut world);
        codex_model(&mut world, "gpt-6.1-sol");
        let job = claim_routed(&mut world);
        assert_eq!((job["id"].as_str(), &job["attempt"]), (Some(code.as_str()), &json!(1)));
        assert_eq!(job["harness_profile"]["model"], json!("gpt-6.1-sol"));
        let before = world.view.step(&code).unwrap().to_v1();
        assert_eq!(spent(&before), 1);
        assert!(
            heartbeat(&mut world, &job).get("restart").is_none(),
            "nothing asked yet"
        );
        assert!(
            transcript(&mut world, &job).get("restart").is_none(),
            "nothing asked yet"
        );

        codex_model(&mut world, "gpt-6.3-astra");
        let reply = restart(&mut world, &run_id, json!({})).expect("restart");
        assert_eq!(
            (
                &reply["ok"],
                &reply["job_id"],
                &reply["next_harness"],
                &reply["attempt"]
            ),
            (&json!(true), &json!(code), &json!("codex"), &json!(1))
        );
        let asked = world.view.step(&code).unwrap().to_v1();
        assert_eq!(
            asked["status"],
            json!("running"),
            "the step runs until its worker stops it"
        );
        assert_eq!(asked[RESTART_REQUESTED]["attempt"], json!(1));
        let beat = heartbeat(&mut world, &job);
        assert_eq!((&beat["restart"], &beat["cancelled"]), (&json!(true), &json!(false)));
        let posted = transcript(&mut world, &job);
        assert_eq!(
            (&posted["ok"], &posted["restart"], &posted["cancelled"]),
            (&json!(true), &json!(true), &json!(false)),
            "a transcript answer asks too"
        );
        assert_eq!(
            restart(&mut world, &run_id, json!({"job_id": code})).unwrap()["already"],
            json!(true),
            "a repeat changes nothing"
        );

        let status = world.run(&run_id).to_v1()["status"].clone();
        let answer = restarted(&mut world, &run_id, 1, B40);
        let events = complete(&mut world, &job, answer);
        let queued = events
            .iter()
            .find(|e| e.event.kind_name() == "job.restart_queued")
            .unwrap_or_else(|| panic!("{:?}", kinds(&events)));
        assert_eq!(
            queued.event.payload()["data"],
            json!({"job_id": code, "stage": "implement", "attempt": 1, "reason": OWNER_RESTART,
                   "message": "Restarting the implementation on the current settings; its work is kept",
                   "harness": "codex", "next_harness": "codex", "checkpoint_head": B40})
        );
        assert!(
            !kinds(&events)
                .iter()
                .any(|k| k.starts_with("recovery.") || k.starts_with("repair.") || k == "job.failover_queued"),
            "no recovery, repair or failover: {:?}",
            kinds(&events)
        );
        let requeued = world.view.step(&code).unwrap().to_v1();
        assert_eq!(requeued["status"], json!("queued"));
        assert_eq!(requeued["harness"], json!("codex"), "the same harness");
        assert_eq!(
            requeued["max_attempts"],
            json!(before["max_attempts"].as_i64().unwrap() + 1)
        );
        assert!(requeued.get(RESTART_REQUESTED).is_none(), "the request is spent");
        assert_eq!(
            (
                &requeued["worker_id"],
                &requeued["lease_token"],
                &requeued["lease_until"]
            ),
            (&Value::Null, &Value::Null, &Value::Null)
        );
        let last = requeued["attempt_history"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (
                &last["reason"],
                &last["attempt"],
                &last["profile"]["model"],
                &last["checkpoint"]["head"]
            ),
            (&json!(OWNER_RESTART), &json!(1), &json!("gpt-6.1-sol"), &json!(B40))
        );
        let run = world.run(&run_id).to_v1();
        assert_eq!(
            (&run["status"], &run["summary"]),
            (
                &status,
                &json!("Restarting the implementation on the current settings; its work is kept")
            )
        );

        // The next claim reads the profile in force now and continues on top of the checkpoint.
        let again = claim_routed(&mut world);
        assert_eq!(
            (again["id"].as_str(), &again["attempt"]),
            (Some(code.as_str()), &json!(2))
        );
        assert_eq!(again["harness"], json!("codex"));
        assert_eq!(again["harness_profile"]["model"], json!("gpt-6.3-astra"));
        let bundles = again["dispatch_workspace"]["bundles"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            bundles.iter().any(|b| b["id"] == "art-1" && b["head"] == B40),
            "the checkpoint: {}",
            again["dispatch_workspace"]
        );
        let after = world.view.step(&code).unwrap().to_v1();
        assert_eq!(spent(&after), spent(&before), "the same attempt count");
        assert!(
            heartbeat(&mut world, &again).get("restart").is_none(),
            "the new attempt is not asked to stop"
        );
        assert!(
            transcript(&mut world, &again).get("restart").is_none(),
            "the new attempt is not asked to stop"
        );
    }

    // RESTART-STEP-01: an implementation whose worker stopped it for a restart but did not see its agent's process end
    // kept nothing and answered a failure of its own (`restart_unkept`, a session whose cleanup failed): the step is
    // not requeued at once, since a leftover process may still write to its worktree, but waits for its outcome to be
    // reconciled, as an implementation that timed out without its worker confirming the stop.
    #[test]
    fn a_restart_whose_agent_was_not_seen_to_stop_waits_for_reconciliation() {
        let mut world = World::new();
        world.project_mut().insert("recovery".into(), json!({"enabled": true}));
        let (run_id, code) = at_implement(&mut world);
        let job = claim_routed(&mut world);
        restart(&mut world, &run_id, json!({})).expect("restart");
        let answer = json!({"ok": false, "error": "restart_unkept",
            "summary": "Stopped to restart on the current settings, but the agent's process was not seen to end.",
            "data": {"failure": {"category": "infrastructure", "reason": "completed_cleanup_failed",
                                 "restart": "agent_not_stopped"}}});
        let events = complete(&mut world, &job, answer);
        assert!(
            !kinds(&events).iter().any(|k| k == "job.restart_queued"),
            "{:?}",
            kinds(&events)
        );
        let step = world.view.step(&code).unwrap().to_v1();
        assert_ne!(step["status"], json!("queued"), "{step}");
        assert!(step.get("outcome_reconciled").is_none(), "{step}");
        let wait = events
            .iter()
            .find(|e| e.event.kind_name() == "recovery.wait")
            .unwrap_or_else(|| panic!("{:?}", kinds(&events)));
        assert!(
            wait.event
                .payload()
                .to_string()
                .contains("source_outcome_reconciliation_required"),
            "{:?}",
            wait.event.payload()
        );
    }

    // RESTART-STEP-01: a step whose outcome may be outside already (a merge, a deploy, one holding a publication) is
    // never restarted: the owner's request is refused, and a request and a restart answer found on such a step anyway
    // route it as before. A test, which is not an agent step, is refused too, as is a worker without the capability.
    #[test]
    fn a_step_that_may_have_published_is_never_restarted() {
        let mut world = World::new();
        let (run_id, code) = at_implement(&mut world);
        let job = claim_routed(&mut world);
        let mut doc = world.view.step(&code).unwrap().to_v1();
        doc["publication_pending"] = json!({"pending": true});
        world.view.put(&Step::from_v1(&doc).unwrap());
        assert_eq!(
            restart(&mut world, &run_id, json!({})),
            Err(Rejection::Conflict(
                "This step may have published its result, so it cannot restart before that is reconciled".into()
            ))
        );
        assert!(world.view.step(&code).unwrap().to_v1().get(RESTART_REQUESTED).is_none());

        // Even with a request and a restart answer on it, the step is routed as any failure, never requeued for free.
        doc[RESTART_REQUESTED] = json!({"attempt": 1});
        doc["result"] = restarted(&mut world, &run_id, 1, B40);
        doc["status"] = json!("failed");
        world.view.put(&Step::from_v1(&doc).unwrap());
        let step = world.view.step(&code).unwrap();
        let run = world.run(&run_id);
        assert!(requeue_for_restart(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step)).is_none());
        for stage in ["merge", "deploy"] {
            let mut merge = doc.clone();
            merge.as_object_mut().unwrap().remove("publication_pending");
            merge["stage"] = json!(stage);
            world.view.put(&Step::from_v1(&merge).unwrap());
            let step = world.view.step(&code).unwrap();
            assert!(
                requeue_for_restart(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step)).is_none(),
                "{stage}"
            );
            merge["status"] = json!("running");
            world.view.put(&Step::from_v1(&merge).unwrap());
            assert!(
                restart(&mut world, &run_id, json!({"job_id": code})).is_err(),
                "{stage}"
            );
        }
        let _ = job;

        // A test is not an agent step; and a worker that cannot keep the work is never asked.
        let mut test = doc.clone();
        test["stage"] = json!("test");
        test["status"] = json!("running");
        test.as_object_mut().unwrap().remove("publication_pending");
        test.as_object_mut().unwrap().remove(RESTART_REQUESTED);
        world.view.put(&Step::from_v1(&test).unwrap());
        assert_eq!(
            restart(&mut world, &run_id, json!({"job_id": code})),
            Err(Rejection::Conflict(
                "Only a running plan, implementation or review can restart; tests and publication cannot".into()
            ))
        );
        test["stage"] = json!("implement");
        world.view.put(&Step::from_v1(&test).unwrap());
        let mut worker = world.view.worker("alpha").unwrap().to_v1();
        worker["capabilities"] = json!(["git-bundle-v1"]);
        world
            .view
            .put(&crate::entities::worker::Worker::from_v1(&worker).unwrap());
        assert_eq!(
            restart(&mut world, &run_id, json!({})),
            Err(Rejection::Conflict(
                "The worker on host-a cannot restart a step and keep its work; update it, or wait for the step to finish"
                    .into()
            ))
        );
    }

    // RESTART-STEP-01: a restart applies only to the attempt it was asked for. An attempt that finished before its
    // worker saw the request keeps its result, and one that answered anything but the restart (it failed on its own,
    // or could not keep the work) is routed as before; a request left on the step never stops a later attempt.
    #[test]
    fn a_restart_applies_only_to_the_attempt_it_names() {
        let mut world = World::new();
        let (run_id, code) = at_implement(&mut world);
        let job = claim_routed(&mut world);
        restart(&mut world, &run_id, json!({})).expect("restart");
        let mut doc = world.view.step(&code).unwrap().to_v1();
        let run = world.run(&run_id);
        for answer in [
            json!({"ok": false, "error": "restart_unkept", "summary": "The restart could not keep the unfinished work"}),
            json!({"ok": false, "error": "timeout", "summary": "timed out"}),
        ] {
            doc["result"] = answer;
            doc["status"] = json!("failed");
            world.view.put(&Step::from_v1(&doc).unwrap());
            let step = world.view.step(&code).unwrap();
            assert!(requeue_for_restart(&mut world.ctx(), &mut Row::of_run(&run), &mut Row::of_step(&step)).is_none());
        }
        doc["status"] = json!("running");
        doc["attempt"] = json!(2);
        assert!(!restart_pending(&doc), "a request for attempt 1 is not attempt 2's");
        doc["attempt"] = json!(1);
        assert!(restart_pending(&doc));
        doc["result"] = json!({});
        world.view.put(&Step::from_v1(&doc).unwrap());

        // It finished first: the success stands and the pipeline goes on.
        complete(
            &mut world,
            &job,
            json!({"ok": true, "summary": "Implemented",
            "data": {"git": {"base_commit": A40, "head": A40}}}),
        );
        let done = world.view.step(&code).unwrap();
        assert_eq!(done.status(), Some(StepStatus::Succeeded));
        assert!(
            done.to_v1().get(RESTART_REQUESTED).is_none(),
            "the request is dropped with the result kept"
        );
        assert_ne!(
            world.run(&run_id).to_v1()["summary"],
            json!(restart_message("implement")),
            "the run no longer says the step restarts"
        );
        assert!(
            world.steps(&run_id).iter().any(|s| s.stage() == "test"),
            "the run went on to its test"
        );
    }

    // RESTART-STEP-01: an implementation that continued from a checkpoint and is restarted before its session kept any
    // work of its own (the worker answers the restart with no bundle) keeps that checkpoint: the next attempt starts
    // from it again, still without spending an attempt.
    #[test]
    fn a_restart_before_the_session_kept_work_keeps_the_checkpoint_it_started_from() {
        let mut world = World::new();
        let (run_id, code) = at_implement(&mut world);
        let job = claim_routed(&mut world);
        restart(&mut world, &run_id, json!({})).expect("restart");
        let answer = restarted(&mut world, &run_id, 1, B40);
        complete(&mut world, &job, answer);
        let again = claim_routed(&mut world);
        assert_eq!(again["attempt"], json!(2));
        restart(&mut world, &run_id, json!({})).expect("restart again");
        assert_eq!(
            world.view.step(&code).unwrap().to_v1()[RESTART_REQUESTED]["from"]["bundle"]["id"],
            json!("art-1")
        );
        let events = complete(
            &mut world,
            &again,
            json!({"ok": false, "error": kordlet_types::link::RESTART_ERROR,
                   "summary": "Stopped to restart on the current settings; the unfinished work is kept.",
                   "data": {"restart": {"kept": false, "before_session": true}}}),
        );
        let queued = events
            .iter()
            .find(|e| e.event.kind_name() == "job.restart_queued")
            .unwrap_or_else(|| panic!("{:?}", kinds(&events)));
        assert_eq!(queued.event.payload()["data"]["checkpoint_head"], json!(B40));
        let requeued = world.view.step(&code).unwrap().to_v1();
        assert_eq!(requeued["result"]["data"]["git"]["bundle"]["id"], json!("art-1"));
        assert_eq!(requeued["result"]["data"]["restart"]["before_session"], json!(true));
        let third = claim_routed(&mut world);
        assert_eq!(third["attempt"], json!(3));
        let bundles = third["dispatch_workspace"]["bundles"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            bundles.iter().any(|b| b["id"] == "art-1"),
            "{}",
            third["dispatch_workspace"]
        );
        assert_eq!(spent(&world.view.step(&code).unwrap().to_v1()), 1);
    }
}
