//! Lease expiry and the rest of v1's recovery pass (`controller.py:895-989`).
//!
//! The pass runs at the start of every claim and in every tick. It reads lease deadlines through `View::lease`, so
//! a restart in parity mode expires exactly what v1 would have expired: the deadline of the last renewal, not the
//! one the grant wrote into the document.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::Ctx;
use crate::entities::run::{BlockCause, RunStatus, truthy};
use crate::entities::step::Step;
use crate::lease::{
    Seams, Wired, Work, all_runs, all_steps, deadline_us, dict, float, is_set, number, obj, object, status_of, text,
    v1_now,
};

/// v1 `brainstorm.BRAINSTORM_WAIT_SECONDS` (`swarmhub/brainstorm.py:14`): how long a brainstorm round waits for its
/// main brain to become available.
pub const BRAINSTORM_WAIT_SECONDS: f64 = 15.0 * 60.0;

/// The statuses v1 treats as a finished failure.
const FAILED: [&str; 3] = ["failed", "blocked", "lost"];

/// v1 `_recover` (`controller.py:895-989`): brainstorm wait expiry, lease expiry with fencing, publication
/// deadlines, the recovery queue, CI recovery, deferred recoveries and unavailable answers.
pub fn recover(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    recover_with(ctx, &Wired)
}

/// The run of a step as it is now, or `None` for an orphaned step (v1 would raise on it).
fn run_of(work: &mut Work<'_, '_>, step: &Step) -> Option<crate::entities::run::Run> {
    work.run(step.run_id())
}

fn lease_expired(work: &mut Work<'_, '_>, step_id: &str, run_id: &str, worker: &Value) {
    work.event(
        "job.lease_expired",
        obj([("job_id", Value::from(step_id)), ("worker_id", worker.clone())]),
        Some(run_id),
    );
}

/// v1 `_recover` with its seams passed in.
pub(crate) fn recover_with(ctx: &mut Ctx<'_>, seams: &dyn Seams) -> Vec<NewEvent> {
    let now = ctx.now;
    let mut work = Work::new(ctx);
    let ids: Vec<String> = all_steps(work.ctx.view).iter().map(|s| s.id().to_string()).collect();
    for id in &ids {
        let Some(step) = work.step(id) else {
            continue;
        };
        let mut job = dict(&step);
        if step.stage() == "brainstorm" && !job.contains_key("brainstorm_wait_deadline") {
            let created = job
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|c| kordlet_types::parse_rfc3339(&c.replace('Z', "+00:00")));
            let deadline = match created {
                Some(at) => float(at.0 as f64 / 1e6 + BRAINSTORM_WAIT_SECONDS),
                None => Value::from(0),
            };
            job.insert("brainstorm_wait_deadline".into(), deadline);
            work.put::<Step>(id, &job);
        }
        let projects = crate::config::effective_projects(work.ctx.view, work.ctx.config);
        let policy = projects
            .get(text(&job, "project"))
            .and_then(|p| p.get("recovery"))
            .cloned()
            .unwrap_or(Value::Null);
        let brain_disabled = job.get("attempt").is_some_and(truthy)
            && policy
                .as_object()
                .is_some_and(|p| p.get("enabled") == Some(&Value::Bool(false)));
        let status = status_of(&step);
        let waited_out = number(&job, "brainstorm_wait_deadline", f64::INFINITY) <= crate::lease::v1_time(now);
        if step.stage() == "brainstorm" && status == "queued" && (waited_out || brain_disabled) {
            let summary = if brain_disabled {
                "Automatic main-brain retry is disabled for this project. Your questions, answers and plan are retained."
            } else {
                "The selected main brain did not become available within the bounded wait. Your questions, answers and plan are retained."
            };
            job.insert("status".into(), Value::from("blocked"));
            job.insert("completed_at".into(), Value::from(v1_now(now)));
            job.insert(
                "result".into(),
                Value::Object(obj([
                    ("ok", Value::Bool(false)),
                    ("error", Value::from("brainstorm_wait_expired")),
                    ("summary", Value::from(summary)),
                    (
                        "data",
                        serde_json::json!({"failure": {"category": "runtime", "reason": "worker_unavailable"}}),
                    ),
                ])),
            );
            work.put::<Step>(id, &job);
            if let (Some(run), Some(fresh)) = (run_of(&mut work, &step), work.step(id)) {
                work.part(|c| seams.brainstorm_failure(c, &run, &fresh));
            }
            continue;
        }
        // `PartitionGrace`: a workspace-confined attempt is held disconnected for its grace before it expires and
        // the fence rises.
        if status == "running"
            && deadline_us(work.ctx.view, &step).saturating_add(crate::lease::grace_us(&step)) < now.0
        {
            expire(&mut work, seams, &step, job);
        }
    }
    let paused = work.setting("paused").is_some_and(|p| truthy(&p));
    if !paused {
        for step in work.with(|c| all_steps(c.view)) {
            let job = dict(&step);
            if status_of(&step) != "queued" || !is_set(&job, "publication_pending") {
                continue;
            }
            let Some(run) = run_of(&mut work, &step) else {
                continue;
            };
            if run.status() == Some(RunStatus::Cancelled) {
                continue;
            }
            let at = crate::lease::v1_time(now);
            if is_set(&job, "publication_verification_only") {
                if at >= number(&job, "operator_verification_until", 0.0) {
                    let summary =
                        "The bounded owner verification window expired; inspect the existing PR before further action";
                    work.part(|c| seams.publication_stop(c, &run, &step, summary));
                }
                continue;
            }
            let polling = work.with(|c| crate::publication::state::polling(c.view, &step));
            let deadline = polling
                .as_ref()
                .and_then(Value::as_object)
                .map_or(0.0, |p| number(p, "deadline", 0.0));
            if at >= deadline {
                let summary = "GitHub check waiting reached its time limit; owner reconciliation can verify an already merged PR, but cannot restart automatic polling";
                work.part(|c| seams.publication_stop(c, &run, &step, summary));
            }
        }
        work.part(|c| seams.refresh_recovery_queue(c));
        work.part(|c| seams.ci_tick(c));
        for run in work.with(|c| all_runs(c.view)) {
            let state = work.setting(&format!("recovery:{}", run.id())).unwrap_or(Value::Null);
            let waiting: Map<String, Value> = state
                .get("waiting")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (job_id, deferred) in waiting {
                let not_before = deferred.get("not_before").and_then(Value::as_f64).unwrap_or(0.0);
                if not_before > crate::lease::v1_time(now) || run.status() == Some(RunStatus::Cancelled) {
                    continue;
                }
                let Some(step) = work.step(&job_id) else {
                    continue;
                };
                if FAILED.contains(&status_of(&step).as_str())
                    && let Some(fresh_run) = work.run(run.id())
                {
                    work.part(|c| seams.recover_failure(c, &fresh_run, &step).unwrap_or_default());
                }
            }
        }
    }
    work.part(|c| seams.settle_unavailable_answers(c));
    // Repair silent failures written by older controllers, once, without changing the historical workflow or
    // reopening execution scope.
    for step in work.with(|c| all_steps(c.view)) {
        let job = dict(&step);
        if step.stage() != "answer" || !FAILED.contains(&status_of(&step).as_str()) || is_set(&job, "answer_message_id")
        {
            continue;
        }
        let recovery = work
            .setting(&format!("recovery:{}", step.run_id()))
            .unwrap_or(Value::Null);
        if recovery
            .get("waiting")
            .and_then(Value::as_object)
            .is_some_and(|w| w.contains_key(step.id()))
        {
            continue;
        }
        let Some(run) = run_of(&mut work, &step) else {
            continue;
        };
        let summary = object(&job, "result")
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("The worker did not return a result.")
            .to_string();
        let text = format!("Could not answer: {summary}");
        work.part(|c| seams.answer_message(c, &run, &step, &text, "failed", "agent"));
    }
    work.events
}

/// The lease of a running step expired (`controller.py:924-957`): fence it, then hand it to the first owner that
/// takes it.
fn expire(work: &mut Work<'_, '_>, seams: &dyn Seams, step: &Step, mut job: Map<String, Value>) {
    let now = work.ctx.now;
    let id = step.id().to_string();
    let expired_worker = job.get("worker_id").cloned().unwrap_or(Value::Null);
    let previous = object(&job, "result");
    let owner = expired_worker
        .as_str()
        .filter(|w| !w.is_empty())
        .and_then(|w| work.with(|c| c.view.worker(w)));
    if let Some(owner) = owner {
        let registered = owner.registered_at.as_deref().unwrap_or_default().to_string();
        let started = match job.get("started_at").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => "~".to_string(),
        };
        if registered > started {
            // The worker re-registered after this attempt began, so its old process (and lease) is gone; a retry
            // runs in a fresh attempt worktree.
            job.insert("outcome_reconciled".into(), Value::Bool(true));
            job.insert("outcome_reconciled_by".into(), Value::from("worker_restart"));
        }
    }
    let mut data = obj([(
        "failure",
        serde_json::json!({"category": "lease", "reason": "lease_expired"}),
    )]);
    if let Some(git) = object(&previous, "data").get("git").filter(|g| truthy(g)) {
        data.insert("git".into(), git.clone());
    }
    job.insert("status".into(), Value::from("blocked"));
    job.insert("completed_at".into(), Value::from(v1_now(now)));
    job.insert("lease_fenced".into(), Value::Bool(true));
    job.insert(
        "result".into(),
        Value::Object(obj([
            ("ok", Value::Bool(false)),
            (
                "summary",
                Value::from("Worker lease expired. Outcome is uncertain; inspect worker before resuming."),
            ),
            ("data", Value::Object(data)),
        ])),
    );
    work.put::<Step>(&id, &job);
    let (Some(run), Some(fenced)) = (work.run(step.run_id()), work.step(&id)) else {
        lease_expired(work, &id, step.run_id(), &expired_worker);
        return;
    };
    let run_id = run.id().to_string();
    let stage = fenced.stage().to_string();
    if run.kind.as_deref() == Some("brainstorm") && stage == "brainstorm" {
        work.part(|c| seams.brainstorm_failure(c, &run, &fenced));
    } else if is_set(&job, "environment") {
        work.part(|c| seams.deploy_failed(c, &run, &fenced, true));
    } else if let Some(events) = work.with(|c| seams.recover_failure(c, &run, &fenced)) {
        work.events.extend(events);
    } else if !["deploy", "merge"].contains(&stage.as_str())
        && fenced.attempt() < fenced.max_attempts.value_or(0)
        && (!run.is_terminal() || stage == "answer")
    {
        work.part(|c| seams.retry_step(c, &run, &fenced, "lease_expired"));
    } else if stage == "answer" {
        let text = "Could not answer: the worker disconnected and the follow-up attempt limit was reached.";
        work.part(|c| seams.answer_message(c, &run, &fenced, text, "failed", "agent"));
    } else if !run.is_terminal() {
        let summary = format!(
            "Worker disconnected during {stage}. The recorded outcome requires recovery; work was not repeated."
        );
        work.part(|c| seams.finish_run(c, &run, RunStatus::Blocked, &summary, Some(BlockCause::LeaseExpired)));
    }
    lease_expired(work, &id, &run_id, &expired_worker);
}

/// How far past the downtime a restart extends a lease.
pub const RESTART_MARGIN_US: u64 = 15_000_000;
/// The partition grace of a workspace-confined phase (`ARCHITECTURE.md` 4.9), the second part of the extension cap.
pub const PARTITION_GRACE_S: u64 = 1_200;

/// `RestartGrace`: on `System::Started`, every lease that was live when the controller went down is extended by the
/// downtime (`now - last_alive`) plus 15 s, so a controller restart never expires a lease whose worker kept to its own
/// deadline. The extension is capped at the lease length plus the partition grace: a ten-hour downtime (a restored
/// snapshot) does not keep leases alive that ten hours. A merge or deploy is not workspace-confined, so it gets no
/// partition grace: its extension is capped at one lease length. A lease already past its deadline when the controller
/// went down is left to the expiry pass.
pub fn restart_grace(
    view: &dyn crate::view::View,
    config: &crate::config::Config,
    now: kordlet_types::TsUs,
    last_alive: kordlet_types::TsUs,
) -> Vec<crate::engine::LeaseOp> {
    let (Ok(now_us), Ok(alive_us)) = (u64::try_from(now.0), u64::try_from(last_alive.0)) else {
        return Vec::new();
    };
    let downtime = now_us.saturating_sub(alive_us);
    let lease_us = u64::try_from(config.lease_seconds.max(1)).unwrap_or(90) * 1_000_000;
    let extension = (downtime + RESTART_MARGIN_US).min(lease_us + PARTITION_GRACE_S * 1_000_000);
    let mut out = Vec::new();
    for step in view.running_steps() {
        let Some(id) = crate::entities::run::V1Entity::doc_id(&step) else {
            continue;
        };
        let extension = if matches!(step.stage(), "merge" | "deploy") {
            extension.min(lease_us)
        } else {
            extension
        };
        let Some(lease) = view.lease(&id) else { continue };
        if lease.lease_until_us <= alive_us {
            continue;
        }
        out.push(crate::engine::LeaseOp::Renew {
            step: id,
            attempt: lease.attempt,
            lease_until_us: lease.lease_until_us.saturating_add(extension),
            last_beat_us: lease.last_beat_us,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use kordlet_types::{LeaseState, TsUs};
    use serde_json::json;

    use super::*;
    use crate::lease::testing::*;
    use crate::lease::token_sha256;
    use crate::view::View;

    fn world() -> World {
        let mut w = World::new();
        w.run_1();
        w.put_worker("worker-1");
        w.running("job-1", "worker-1", "tok-1");
        w
    }

    fn pass(w: &mut World, fake: &Fake) -> Vec<NewEvent> {
        recover_with(&mut w.ctx(), fake)
    }

    fn names(events: &[NewEvent]) -> Vec<String> {
        events.iter().map(|e| e.event.kind_name().to_string()).collect()
    }

    #[test]
    fn a_live_lease_is_left_alone() {
        let mut w = world();
        let fake = Fake::default();
        let events = pass(&mut w, &fake);
        assert!(events.is_empty(), "{:?}", names(&events));
        assert!(fake.called("refresh_queue") && fake.called("ci_tick") && fake.called("settle_unavailable"));
    }

    #[test]
    fn after_a_restart_the_row_deadline_rules_80_s_live_91_s_expired() {
        let mut w = world();
        // The last renewal was 80 s ago: the row says 10 s left. The document still shows the grant's old deadline.
        w.view.leases.insert(
            "job-1".into(),
            LeaseState {
                step: "job-1".into(),
                attempt: 1,
                token_hash: token_sha256("tok-1").to_vec(),
                lease_until_us: (w.now.0 + 10_000_000) as u64,
                last_beat_us: (w.now.0 - 80_000_000) as u64,
            },
        );
        let mut step = w.view.step("job-1").unwrap();
        step.lease_until.set(serde_json::Number::from_f64(1.0).unwrap());
        w.view.put(&step);
        assert!(pass(&mut w, &Fake::default()).is_empty());
        w.advance(10.0);
        assert!(
            pass(&mut w, &Fake::default()).is_empty(),
            "v1 expires only when lease_until < now"
        );
        w.advance(1.0);
        let fake = Fake::default();
        let events = pass(&mut w, &fake);
        assert_eq!(
            names(&events),
            ["step.fields_set", "step.fields_set", "job.lease_expired"]
        );
        assert!(fake.called("retry:job-1:lease_expired"));
        w.view.apply_events(&events);
        // The retry seam requeued it; the fence and the uncertain result were written first.
        let step = w.view.step("job-1").unwrap();
        assert_eq!(step.lease_fenced.get(), Some(&true));
        assert_eq!(
            step.result.get().and_then(|r| r.get("data")).cloned(),
            Some(json!({"failure": {"category": "lease", "reason": "lease_expired"}}))
        );
    }

    #[test]
    fn an_expiry_with_no_attempt_left_blocks_the_run() {
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.attempt.set(2);
        step.result.set(body(json!({"data": {"git": {"head": "abc"}}})));
        w.view.put(&step);
        w.view.leases.get_mut("job-1").unwrap().attempt = 2;
        w.advance(91.0);
        let fake = Fake::default();
        let events = pass(&mut w, &fake);
        assert!(
            fake.called("finish:blocked:Some(LeaseExpired)"),
            "{:?}",
            fake.calls.borrow()
        );
        w.view.apply_events(&events);
        let run = w.view.run("run-1").unwrap();
        assert_eq!(
            run.summary.as_deref(),
            Some(
                "Worker disconnected during implement. The recorded outcome requires recovery; work was not repeated."
            )
        );
        let step = w.view.step("job-1").unwrap();
        assert_eq!(step.result.get().unwrap()["data"]["git"], json!({"head": "abc"}));
    }

    #[test]
    fn expiry_routes_to_the_owner_of_the_step() {
        // Recovery takes it first.
        let mut w = world();
        w.advance(91.0);
        let fake = Fake {
            recovers: true,
            ..Fake::default()
        };
        pass(&mut w, &fake);
        assert!(fake.called("recover_failure:job-1") && !fake.called("retry"));
        // A deploy to an environment.
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.environment.set("staging".into());
        w.view.put(&step);
        w.advance(91.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("deploy_failed:job-1:true") && !fake.called("recover_failure"));
        // An answer out of attempts.
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("answer".into());
        step.max_attempts.set(1);
        w.view.put(&step);
        w.advance(91.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("answer:job-1:failed:agent:Could not answer: the worker disconnected"));
        // A merge is never retried.
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("merge".into());
        w.view.put(&step);
        w.advance(91.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("finish:blocked") && !fake.called("retry"));
        // A brainstorm round of a brainstorm run.
        let mut w = world();
        w.put_run(json!({"id": "run-1", "project": "demo", "status": "brainstorming", "kind": "brainstorm"}));
        let mut step = w.view.step("job-1").unwrap();
        step.stage.set("brainstorm".into());
        step.ext.insert("brainstorm_wait_deadline".into(), json!(0));
        w.view.put(&step);
        w.advance(91.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("brainstorm_failure:job-1"));
    }

    #[test]
    fn a_worker_that_registered_after_the_start_reconciles_the_outcome() {
        let mut w = world();
        let mut worker = w.view.worker("worker-1").unwrap();
        worker.registered_at.set("2023-11-14T22:12:00+00:00".into());
        w.view.put(&worker);
        w.advance(91.0);
        let events = pass(&mut w, &Fake::default());
        w.view.apply_events(&events);
        let step = w.view.step("job-1").unwrap();
        assert_eq!(step.outcome_reconciled_by.as_deref(), Some("worker_restart"));
    }

    #[test]
    fn a_brainstorm_round_gets_its_wait_deadline_and_expires_after_it() {
        let mut w = World::new();
        w.put_run(json!({"id": "run-1", "project": "demo", "status": "brainstorming", "kind": "brainstorm"}));
        w.put_step(
            json!({"id": "job-b", "run_id": "run-1", "project": "demo", "stage": "brainstorm", "status": "queued",
            "attempt": 0, "created_at": "2023-11-14T22:13:20+00:00"}),
        );
        w.put_step(
            json!({"id": "job-c", "run_id": "run-1", "project": "demo", "stage": "brainstorm", "status": "succeeded",
            "created_at": "not a time"}),
        );
        let events = pass(&mut w, &Fake::default());
        w.view.apply_events(&events);
        assert_eq!(
            crate::lease::dict(&w.view.step("job-b").unwrap())["brainstorm_wait_deadline"],
            json!(1_700_000_900.0)
        );
        assert_eq!(
            crate::lease::dict(&w.view.step("job-c").unwrap())["brainstorm_wait_deadline"],
            json!(0)
        );
        w.advance(900.0);
        let fake = Fake::default();
        let events = pass(&mut w, &fake);
        assert!(fake.called("brainstorm_failure:job-b"));
        w.view.apply_events(&events);
        let step = w.view.step("job-b").unwrap();
        assert_eq!(status_of(&step), "blocked");
        assert_eq!(step.result.get().unwrap()["error"], "brainstorm_wait_expired");
        // A project that disabled automatic retries ends a retried round at once.
        let mut w = World::new();
        w.config = crate::config::Config::from_v1(&json!({"projects": {"demo": {"recovery": {"enabled": false}}}}));
        w.put_run(json!({"id": "run-1", "project": "demo", "status": "brainstorming"}));
        w.put_step(
            json!({"id": "job-b", "run_id": "run-1", "project": "demo", "stage": "brainstorm", "status": "queued",
            "attempt": 1, "brainstorm_wait_deadline": 9e12}),
        );
        let fake = Fake::default();
        let events = pass(&mut w, &fake);
        w.view.apply_events(&events);
        let summary = w.view.step("job-b").unwrap().result.get().unwrap()["summary"].clone();
        assert!(
            summary
                .as_str()
                .unwrap()
                .starts_with("Automatic main-brain retry is disabled")
        );
    }

    #[test]
    fn publication_waits_stop_at_their_deadline_unless_paused() {
        let mut w = World::new();
        w.run_1();
        w.put_step(
            json!({"id": "job-m", "run_id": "run-1", "stage": "merge", "status": "queued",
            "publication_pending": {"pending": true}, "publication_polling": {"deadline": 1_700_000_010.0}}),
        );
        w.put_step(
            json!({"id": "job-v", "run_id": "run-1", "stage": "merge", "status": "queued",
            "publication_pending": {"pending": true}, "publication_verification_only": true,
            "operator_verification_until": 1_699_999_000.0}),
        );
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("publication_stop:job-v:The bounded owner verification window expired"));
        assert!(!fake.called("publication_stop:job-m"));
        w.advance(10.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("publication_stop:job-m:GitHub check waiting reached its time limit"));
        w.view.put_setting("paused", json!(true));
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(!fake.called("publication_stop") && !fake.called("refresh_queue") && !fake.called("ci_tick"));
        assert!(fake.called("settle_unavailable"));
    }

    #[test]
    fn deferred_recoveries_resume_when_due_and_silent_answers_are_repaired() {
        let mut w = World::new();
        w.run_1();
        w.put_step(json!({"id": "job-f", "run_id": "run-1", "stage": "implement", "status": "failed"}));
        w.put_step(
            json!({"id": "job-a", "run_id": "run-1", "stage": "answer", "status": "failed",
            "result": {"summary": "boom"}}),
        );
        w.put_step(json!({"id": "job-w", "run_id": "run-1", "stage": "answer", "status": "blocked"}));
        w.view.put_setting(
            "recovery:run-1",
            json!({"waiting": {"job-f": {"not_before": 1_700_000_005.0}, "job-w": {"not_before": 0}}}),
        );
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(!fake.called("recover_failure:job-f"));
        assert!(fake.called("recover_failure:job-w"));
        assert!(fake.called("answer:job-a:failed:agent:Could not answer: boom"));
        assert!(!fake.called("answer:job-w"), "a waiting recovery owns that answer");
        w.advance(5.0);
        let fake = Fake::default();
        pass(&mut w, &fake);
        assert!(fake.called("recover_failure:job-f"));
        let _ = TsUs(0);
    }

    #[test]
    fn a_restart_extends_live_leases_by_its_downtime_and_never_past_the_cap() {
        use kordlet_types::{LeaseState, TsUs};

        use crate::entities::run::V1Entity;

        let mut view = crate::view::MemView::new();
        let t0: u64 = 1_800_000_000_000_000;
        for (id, until) in [("live", t0 + 20_000_000), ("dead", t0 - 1)] {
            let step = crate::entities::step::Step::from_v1(&serde_json::json!({"id": id, "run_id": "run-1",
                "project": "demo", "stage": "implement", "status": "running", "worker_id": "w1", "attempt": 1}))
            .unwrap();
            view.put(&step);
            assert!(step.doc_id().is_some());
            view.leases.insert(
                id.into(),
                LeaseState {
                    step: id.into(),
                    attempt: 1,
                    token_hash: vec![1],
                    lease_until_us: until,
                    last_beat_us: t0 - 5_000_000,
                },
            );
        }
        let config = crate::config::Config::default();
        let alive = TsUs(i64::try_from(t0).unwrap());
        // Three minutes down: the live lease moves by 180 s + 15 s; the one already dead stays dead.
        let ops = restart_grace(&view, &config, TsUs(alive.0 + 180_000_000), alive);
        assert_eq!(
            ops,
            [crate::engine::LeaseOp::Renew {
                step: "live".into(),
                attempt: 1,
                lease_until_us: t0 + 20_000_000 + 195_000_000,
                last_beat_us: t0 - 5_000_000,
            }]
        );
        // Ten hours down: capped at the lease length plus the partition grace.
        let ops = restart_grace(&view, &config, TsUs(alive.0 + 36_000_000_000), alive);
        let crate::engine::LeaseOp::Renew { lease_until_us, .. } = &ops[0] else {
            panic!("{ops:?}")
        };
        assert_eq!(*lease_until_us, t0 + 20_000_000 + (90 + PARTITION_GRACE_S) * 1_000_000);
        assert!(
            *lease_until_us < t0 + 36_000_000_000,
            "the lease is still expired after a ten-hour downtime"
        );
        // A merge gets no partition grace: one lease length at most.
        let merge = crate::entities::step::Step::from_v1(&serde_json::json!({"id": "live", "run_id": "run-1",
            "project": "demo", "stage": "merge", "status": "running", "worker_id": "w1", "attempt": 1}))
        .unwrap();
        view.put(&merge);
        let ops = restart_grace(&view, &config, TsUs(alive.0 + 36_000_000_000), alive);
        let crate::engine::LeaseOp::Renew { lease_until_us, .. } = &ops[0] else {
            panic!("{ops:?}")
        };
        assert_eq!(*lease_until_us, t0 + 20_000_000 + 90 * 1_000_000);
    }
}
