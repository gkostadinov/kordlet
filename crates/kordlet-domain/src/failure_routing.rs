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
//! planned and must not fail work.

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

/// The flip's record of the jobs it carried across (`kordlet_compat_v1::flip`, journaled with
/// `system.authority_acquired`): the epoch it took, when, until when a carried job's transport failure is the swap's
/// (`until`: the acquire plus v1's lease and the swap budget), and the carried job ids.
pub fn carried_event(epoch: i64, acquired: TsUs, until: TsUs, jobs: &[String]) -> NewEvent {
    let mut set = Map::new();
    set.insert("epoch".into(), json!(epoch));
    set.insert("acquired_at_us".into(), json!(acquired.0));
    set.insert("until_us".into(), json!(until.0));
    set.insert("jobs".into(), json!(jobs));
    crate::view::fields_set(FLIP_KIND, CARRIED_ID, set, Vec::new())
}

/// A step the last flip carried across with its lease, failed because its worker could not reach a controller
/// (category `network`, a [`TRANSPORT`] reason) while authority moved: within the record's window, and once per step,
/// it goes back to the queue instead of failing (its checkpoint, dependencies and harness kept, its lease cleared, the
/// attempt recorded in `attempt_history` with the reason `requeued_after_flip`, and [`REQUEUED_AFTER_FLIP`] set). The
/// next claim gives it the attempt number v1's next claim would. `None` for every other failure, which is routed as
/// v1 routes it.
///
/// No flag guards it: only a flip writes the record, v1 never sees one, and without a flip nothing changes. The
/// handback has no counterpart: after it v1 runs, and v1 fails such a step as it does after its own crash.
pub fn requeue_after_flip(ctx: &Ctx<'_>, run: &mut Row, job: &mut Row) -> Option<Vec<NewEvent>> {
    let record = ctx.view.entity(FLIP_KIND, CARRIED_ID)?;
    let carried = record
        .get("jobs")
        .and_then(Value::as_array)
        .is_some_and(|jobs| jobs.iter().any(|j| j.as_str() == Some(job.id())));
    let until = record.get("until_us").and_then(Value::as_i64).unwrap_or(0);
    if !carried || job.truthy(REQUEUED_AFTER_FLIP) || ctx.now.0 > until {
        return None;
    }
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let transport = text(g(&failure, "category")) == "network" && TRANSPORT.contains(&text(g(&failure, "reason")));
    if !transport {
        return None;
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
    history.push(Value::Object(previous));
    job.set("attempt_history", Value::Array(history));
    job.pop("result_hash");
    job.set("status", json!("queued"));
    job.set("worker_id", Value::Null);
    job.set("lease_token", Value::Null);
    if job.cur.contains_key("lease_token_sha256") {
        job.set("lease_token_sha256", Value::Null);
    }
    job.set("lease_until", Value::Null);
    job.set("routing", json!({}));
    for key in ["started_at", "completed_at", "routing_pending"] {
        job.pop(key);
    }
    job.set(
        REQUEUED_AFTER_FLIP,
        json!({"epoch": record.get("epoch").cloned().unwrap_or(Value::Null), "at": v1_now(ctx.now),
               "reason": text(g(&failure, "reason"))}),
    );
    let mut out = Vec::new();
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
    Some(out)
}

/// v1 `_failure` (`controller.py:2033-2123`). The view must already hold the step's failure.
///
/// `RoleRouting`: a routed step's outcome is recorded last (`routing_policy::outcome_event`).
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let mut events = try_on_failure(ctx, run, step).unwrap_or_default();
    crate::routing_policy::append_outcome(ctx, step, &mut events);
    events
}

/// [`on_failure`], with the error v1 raises (and that rolls back the worker's completion).
pub fn try_on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Result<Vec<NewEvent>, Rejection> {
    let mut out = Vec::new();
    let mut run_row = Row::of_run(run);
    let mut job = Row::of_step(step);
    let stage = job.str("stage").to_string();
    let result = obj_at(&job.value(), &["result"]);
    let failure = obj_at(&job.value(), &["result", "data", "failure"]);
    let category = text(g(&failure, "category")).to_string();
    let summary = py::str(g(&result, "summary"));
    let attempts_left = int_or(&job.cur, "attempt", 0) < int_or(&job.cur, "max_attempts", 0);
    if let Some(events) = requeue_after_flip(ctx, &mut run_row, &mut job) {
        return Ok(events);
    }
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
    let harness = project
        .get("repair_harness")
        .cloned()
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

    /// A run whose test step the last flip carried across, the flip having taken authority `ago` before now.
    fn carried_test(world: &mut World, ago_s: i64) -> (String, Step) {
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        let acquired = TsUs(world.now.0 - ago_s * 1_000_000);
        let until = TsUs(acquired.0 + (90 + 45) * 1_000_000);
        world.apply(&[carried_event(3, acquired, until, &[test.id().to_string()])]);
        (run_id, test)
    }

    fn transport_failure() -> Value {
        json!({"ok": false, "summary": "Controller transport is unavailable",
               "data": {"failure": {"category": "network", "reason": "transport_unavailable"}}})
    }

    // A step the flip carried, whose worker could not reach a controller during the swap, goes back to the queue once:
    // its attempt (the next claim gives the one v1's would), checkpoint, dependencies and harness kept, its lease
    // cleared, the reason recorded. A second transport failure of the same step is routed as v1 routes it.
    #[test]
    fn a_carried_step_that_lost_the_controller_during_the_flip_is_requeued_once() {
        let mut world = World::new();
        let (run_id, test) = carried_test(&mut world, 10);
        let events = world.finish(test.id(), transport_failure());
        assert!(
            !kinds(&events).contains(&"run.failed".to_string()),
            "{:?}",
            kinds(&events)
        );
        let requeued = world.view.step(test.id()).unwrap().to_v1();
        assert_eq!(requeued["status"], json!("queued"));
        assert_eq!(
            requeued["attempt"],
            json!(1),
            "the next claim makes it attempt 2, as v1's would"
        );
        assert_eq!(
            (requeued["worker_id"].clone(), requeued["lease_until"].clone()),
            (Value::Null, Value::Null)
        );
        assert_eq!(requeued["depends_on"], test.to_v1()["depends_on"]);
        assert_eq!(requeued[REQUEUED_AFTER_FLIP]["epoch"], json!(3));
        assert_eq!(requeued[REQUEUED_AFTER_FLIP]["reason"], json!("transport_unavailable"));
        let history = requeued["attempt_history"].as_array().unwrap();
        assert_eq!(history.last().unwrap()["reason"], json!(REQUEUED_AFTER_FLIP));
        assert_eq!(history.last().unwrap()["checkpoint"]["head"], json!(A40));
        assert_ne!(world.run(&run_id).status(), Some(RunStatus::Failed));
        // Once only: the same step failing on transport again is routed as v1 routes it.
        world.finish(test.id(), transport_failure());
        let again = world.view.step(test.id()).unwrap().to_v1();
        let history = again["attempt_history"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            history
                .iter()
                .filter(|h| h["reason"] == json!(REQUEUED_AFTER_FLIP))
                .count(),
            1
        );
    }

    /// What v1 alone makes of a failure of the test step: the step's and the run's status in the same world without a
    /// flip.
    fn v1_outcome(failure: Value) -> (Value, Value) {
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        world.finish(test.id(), failure);
        let step = world.view.step(test.id()).unwrap().to_v1();
        (step["status"].clone(), world.run(&run_id).to_v1()["status"].clone())
    }

    // Only a carried step, only a transport failure, and only inside the window: everything else is v1's routing.
    #[test]
    fn only_a_carried_steps_transport_failure_inside_the_window_is_requeued() {
        let outcome = |world: &World, run_id: &str, step: &str| {
            let doc = world.view.step(step).unwrap().to_v1();
            assert!(doc.get(REQUEUED_AFTER_FLIP).is_none(), "{doc}");
            (doc["status"].clone(), world.run(run_id).to_v1()["status"].clone())
        };
        // Past the window (the acquire, v1's lease and the swap budget).
        let mut world = World::new();
        let (run_id, test) = carried_test(&mut world, 200);
        world.finish(test.id(), transport_failure());
        assert_eq!(outcome(&world, &run_id, test.id()), v1_outcome(transport_failure()));
        // Another reason.
        let other = json!({"ok": false, "summary": "Pretend tests failed",
                           "data": {"failure": {"category": "network", "reason": "provider_overloaded"}}});
        let mut world = World::new();
        let (run_id, test) = carried_test(&mut world, 10);
        world.finish(test.id(), other.clone());
        assert_eq!(outcome(&world, &run_id, test.id()), v1_outcome(other));
        // A step the flip did not carry.
        let mut world = World::new();
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let code = world.step_of(&run_id, "implement");
        world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
        let test = world.step_of(&run_id, "test");
        world.apply(&[carried_event(
            3,
            world.now,
            TsUs(world.now.0 + 1_000_000),
            &["job-other".to_string()],
        )]);
        world.finish(test.id(), transport_failure());
        assert_eq!(outcome(&world, &run_id, test.id()), v1_outcome(transport_failure()));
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
