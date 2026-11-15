//! Failure routing (`_failure`, `controller.py:2033-2123`): what a failed step does to its run.
//!
//! In v1's order: an environment deploy and a brainstorm follow-up go to their owners; a merge a stopping worker
//! never ran is retried up to three times; a CI repair refused on authority, integrity or configuration blocks; the
//! recovery engine gets its turn; a merge or deploy that did not confirm blocks for reconciliation; review evidence
//! that is unavailable blocks; a dependency setup failure fails the run; an agent that was unavailable is retried on
//! another attempt; a failed test or review is repaired while `cycle < min(10, max_repairs or 6)`; a plan or
//! implementation is retried while attempts remain; anything else fails the run and cancels its queued steps.

use kordlet_types::NewEvent;
use serde_json::{Value, json};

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

/// v1 `_failure` (`controller.py:2033-2123`). The view must already hold the step's failure.
///
/// `RoleRouting`: a routed step's outcome is recorded last (`routing_policy::outcome_event`).
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let mut events = try_on_failure(ctx, run, step).unwrap_or_default();
    events.extend(crate::routing_policy::outcome_event(ctx, step));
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
