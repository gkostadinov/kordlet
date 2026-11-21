//! Lease expiry and the rest of v1's recovery pass (`controller.py:895-989`).
//!
//! The pass runs at the start of every claim and in every tick. It reads lease deadlines through `View::lease`, so
//! a restart in parity mode expires exactly what v1 would have expired: the deadline of the last renewal, not the
//! one the grant wrote into the document.

use std::collections::BTreeSet;

use kordlet_types::{IndexArg, NewEvent};
use serde_json::{Map, Value};

use crate::engine::{Ctx, on_top};
use crate::entities::run::{BlockCause, RunStatus, truthy};
use crate::entities::settings;
use crate::entities::step::{self, Step};
use crate::lease::{
    Seams, Wired, Work, all_runs, all_steps, deadline_us, dict, float, is_set, number, obj, object, rest_after,
    runs_among, status_of, steps_among, steps_with_status, text, touches_other, v1_now,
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
///
/// v1 walks every job and every run of its tables, every pass. Here each loop reads only the documents that can make
/// it do something, through the indexes, in the same table order: the walk over jobs reads the running ones and the
/// brainstorm ones, the walk over runs reads the runs with a recovery ledger, and the repair of silent answers reads
/// the failed answer steps. When a loop's own writes reach a document it did not read, it goes on over the whole
/// table from where it stands, as v1's loop would, so the outcome is v1's either way.
pub(crate) fn recover_with(ctx: &mut Ctx<'_>, seams: &dyn Seams) -> Vec<NewEvent> {
    let now = ctx.now;
    let mut work = Work::new(ctx);
    let picked = {
        let view = work.ctx.view;
        let mut docs = view.query("step_status", &[IndexArg::from("running")]);
        // A brainstorm job needs the walk while it has no wait deadline yet, and while it is queued.
        docs.extend(view.query(step::RECOVER_INDEX, &[IndexArg::from("brainstorm")]));
        steps_among(view, docs)
    };
    let (mut ids, mut known): (Vec<String>, Option<BTreeSet<String>>) = match picked {
        Some(steps) => {
            let ids: Vec<String> = steps.iter().map(|s| s.id().to_string()).collect();
            let known = ids.iter().cloned().collect();
            (ids, Some(known))
        }
        None => (
            all_steps(work.ctx.view).iter().map(|s| s.id().to_string()).collect(),
            None,
        ),
    };
    let mut done = BTreeSet::new();
    let mut i = 0;
    while i < ids.len() {
        let id = ids[i].clone();
        i += 1;
        let mark = work.events.len();
        recover_step(&mut work, seams, &id);
        done.insert(id.clone());
        if let Some(k) = &known
            && touches_other(&work.events[mark..], &step::KIND, &|s| k.contains(s))
        {
            let all: Vec<String> = all_steps(work.ctx.view).iter().map(|s| s.id().to_string()).collect();
            ids = rest_after(all, |s| s.as_str(), &id, &done);
            i = 0;
            known = None;
        }
    }
    let paused = work.setting("paused").is_some_and(|p| truthy(&p));
    if !paused {
        // Only a queued job can be waiting for its publication.
        for step in work.with(|c| steps_with_status(c.view, "queued")) {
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
        // Only a run whose recovery ledger (`recovery:<run>`) has waiting jobs has deferred recoveries.
        let start = work.events.len();
        let ledgers: Vec<String> = work
            .with(|c| settings::pending(c.view, RECOVERY_FAMILY))
            .iter()
            .filter_map(|key| key.strip_prefix(RECOVERY_PREFIX).map(str::to_string))
            .collect();
        let (mut runs, mut known) = match work.with(|c| runs_among(c.view, &ledgers)) {
            Some(runs) => (runs, Some(ledgers.into_iter().collect::<BTreeSet<String>>())),
            None => (work.with(|c| all_runs(c.view)), None),
        };
        let mut done = BTreeSet::new();
        let mut i = 0;
        while i < runs.len() {
            let run = runs[i].clone();
            i += 1;
            let mark = work.events.len();
            deferred(&mut work, seams, &run);
            done.insert(run.id().to_string());
            // A ledger of a run this walk skips was written: v1 would read it when it reaches that run.
            if let Some(k) = &known
                && touches_other(&work.events[mark..], &settings::KIND, &|key| {
                    key.strip_prefix(RECOVERY_PREFIX)
                        .is_none_or(|r| r == run.id() || k.contains(r))
                })
            {
                let all = on_top(work.ctx, &work.events[..start], |c| all_runs(c.view));
                runs = rest_after(all, |r| r.id(), run.id(), &done);
                i = 0;
                known = None;
            }
        }
    }
    work.part(|c| seams.settle_unavailable_answers(c));
    // Repair silent failures written by older controllers, once, without changing the historical workflow or
    // reopening execution scope. Only a failed answer step without its message can need it.
    let answers = work.with(|c| {
        let unsent = c.view.query(step::RECOVER_INDEX, &[IndexArg::from("answer")]);
        steps_among(c.view, unsent).unwrap_or_else(|| all_steps(c.view))
    });
    for step in answers {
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

/// The settings family of the recovery ledgers, and the prefix of their keys.
const RECOVERY_FAMILY: &str = "recovery";
const RECOVERY_PREFIX: &str = "recovery:";

/// One job of the first walk of `_recover`: the brainstorm wait deadline, the bounded brainstorm wait, and lease
/// expiry. A job that is neither running nor a brainstorm job is left as it is.
fn recover_step(work: &mut Work<'_, '_>, seams: &dyn Seams, id: &str) {
    let now = work.ctx.now;
    let Some(step) = work.step(id) else {
        return;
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
    let status = status_of(&step);
    if step.stage() == "brainstorm" && status == "queued" {
        let waited_out = number(&job, "brainstorm_wait_deadline", f64::INFINITY) <= crate::lease::v1_time(now);
        // The project policy is read only for the job it can stop (v1 reads it for every job; reading it is pure).
        let brain_disabled = job.get("attempt").is_some_and(truthy) && {
            let projects = crate::config::effective_projects(work.ctx.view, work.ctx.config);
            projects
                .get(text(&job, "project"))
                .and_then(|p| p.get("recovery"))
                .and_then(Value::as_object)
                .is_some_and(|p| p.get("enabled") == Some(&Value::Bool(false)))
        };
        if waited_out || brain_disabled {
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
            if let (Some(run), Some(fresh)) = (run_of(work, &step), work.step(id)) {
                work.part(|c| seams.brainstorm_failure(c, &run, &fresh));
            }
            return;
        }
    }
    // `PartitionGrace`: a workspace-confined attempt is held disconnected for its grace before it expires and the
    // fence rises; `Slots`: one whose worker measures its sleep is held suspended for its phase's limit, while the
    // worker is silent or still holds it.
    let hold = crate::lease::hold_us(work.ctx.view, &step);
    if status == "running" && deadline_us(work.ctx.view, &step).saturating_add(hold) < now.0 {
        expire(work, seams, &step, job);
    }
}

/// One run of the walk over deferred recoveries: every waiting job whose time has come and that is still a failure.
fn deferred(work: &mut Work<'_, '_>, seams: &dyn Seams, run: &crate::entities::run::Run) {
    let now = work.ctx.now;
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

    // `Slots`: an attempt granted to a worker that measures its sleep carries its phase's suspension limit; while the
    // worker is silent (asleep) the expiry holds it suspended instead of fencing it, up to the limit plus 120 s. A
    // worker that beats again without the job (it restarted) lets it expire at once.
    #[test]
    fn a_suspended_attempt_is_held_up_to_its_limit_and_released_by_a_beat_without_it() {
        let link = crate::command::link::LINK;
        let suspended = || {
            let mut w = world();
            let mut step = w.view.step("job-1").unwrap();
            step.ext.insert(
                crate::lease::SUSPEND_LIMIT_FIELD.into(),
                json!(crate::lease::suspend_limit_s("implement")),
            );
            w.view.put(&step);
            w
        };
        let mut w = suspended();
        // Asleep 25 minutes: past the 90 s lease, within the 30 minute limit.
        w.advance(1_500.0);
        assert!(pass(&mut w, &Fake::default()).is_empty(), "held suspended");
        let step = w.view.step("job-1").unwrap();
        assert_eq!(crate::lease::attempt_state(&w.view, &step, w.now), "suspended");
        // Past the limit plus its margin it expires as v1 would have.
        w.advance(90.0 + 1_800.0 + 120.0 - 1_500.0 + 1.0);
        let events = pass(&mut w, &Fake::default());
        assert!(
            names(&events).contains(&"job.lease_expired".to_string()),
            "{:?}",
            names(&events)
        );
        // A beat after the deadline that does not hold the job ends the suspension.
        let mut w = suspended();
        w.advance(200.0);
        let at = w.now.0;
        w.view.volatile.insert(
            (link.as_str().into(), "worker-1".into(), "beat".into()),
            json!({"at": at}),
        );
        w.view.volatile.insert(
            (
                link.as_str().into(),
                "worker-1".into(),
                crate::command::link::HELD.into(),
            ),
            json!({"jobs": [], "at": at}),
        );
        let events = pass(&mut w, &Fake::default());
        assert!(
            names(&events).contains(&"job.lease_expired".to_string()),
            "{:?}",
            names(&events)
        );
        // One that still holds it keeps it suspended.
        let mut w = suspended();
        w.advance(200.0);
        let at = w.now.0;
        w.view.volatile.insert(
            (link.as_str().into(), "worker-1".into(), "beat".into()),
            json!({"at": at}),
        );
        w.view.volatile.insert(
            (
                link.as_str().into(),
                "worker-1".into(),
                crate::command::link::HELD.into(),
            ),
            json!({"jobs": ["job-1"], "at": at}),
        );
        assert!(pass(&mut w, &Fake::default()).is_empty());
        // Without the limit (a v1 grant, or `Slots` off) the attempt expires at its deadline, as before.
        let mut w = world();
        w.advance(91.0);
        assert!(!pass(&mut w, &Fake::default()).is_empty());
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

    /// The pass on the plain view (narrowed by the indexes) and on [`Unnarrowed`] (v1's whole-table walks): the same
    /// events, the same seam calls in the same order.
    fn both_ways(w: &mut World, fake: impl Fn() -> Fake) -> (Vec<NewEvent>, Vec<String>) {
        let narrowed = fake();
        let events = pass(w, &narrowed);
        let view = crate::view::unnarrowed::Unnarrowed(&w.view);
        let wide = fake();
        let mut entropy = Counter(w.entropy.0);
        let mut ctx = Ctx {
            view: &view,
            now: w.now,
            config: &w.config,
            flags: &w.flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let wide_events = recover_with(&mut ctx, &wide);
        assert_eq!(events, wide_events);
        assert_eq!(*narrowed.calls.borrow(), *wide.calls.borrow());
        let calls = narrowed.calls.borrow().clone();
        (events, calls)
    }

    /// A world where the documents with work are scattered among ones without: a finished job first, an expired
    /// lease, brainstorm rounds with and without a deadline, failed answers with and without their message, and a
    /// queued job whose lease row has run out (it only matters once something marks it running).
    fn scattered() -> World {
        let mut w = World::new();
        w.run_1();
        w.put_run(json!({"id": "run-2", "project": "demo", "status": "implementing"}));
        w.put_run(json!({"id": "run-3", "project": "demo", "status": "brainstorming", "kind": "brainstorm"}));
        w.put_worker("worker-1");
        w.put_step(json!({"id": "job-old", "run_id": "run-1", "stage": "implement", "status": "succeeded"}));
        w.running("job-1", "worker-1", "tok-1");
        w.put_step(
            json!({"id": "job-b", "run_id": "run-3", "project": "demo", "stage": "brainstorm", "status": "queued",
            "attempt": 0, "created_at": "2023-11-14T22:13:20+00:00"}),
        );
        w.put_step(
            json!({"id": "job-c", "run_id": "run-3", "project": "demo", "stage": "brainstorm",
            "status": "succeeded", "created_at": "not a time"}),
        );
        w.put_step(
            json!({"id": "job-d", "run_id": "run-3", "project": "demo", "stage": "brainstorm",
            "status": "succeeded", "brainstorm_wait_deadline": 0}),
        );
        w.put_step(
            json!({"id": "job-z", "run_id": "run-2", "project": "demo", "stage": "implement", "status": "queued",
            "attempt": 1, "max_attempts": 2, "worker_id": "worker-1"}),
        );
        w.view.leases.insert(
            "job-z".into(),
            LeaseState {
                step: "job-z".into(),
                attempt: 1,
                token_hash: token_sha256("tok-z").to_vec(),
                lease_until_us: (w.now.0 - 1_000_000) as u64,
                last_beat_us: (w.now.0 - 90_000_000) as u64,
            },
        );
        w.put_step(json!({"id": "job-f", "run_id": "run-1", "stage": "implement", "status": "failed"}));
        w.put_step(json!({"id": "job-g", "run_id": "run-2", "stage": "implement", "status": "failed"}));
        w.put_step(
            json!({"id": "job-a", "run_id": "run-1", "stage": "answer", "status": "failed",
            "result": {"summary": "boom"}}),
        );
        w.put_step(
            json!({"id": "job-a2", "run_id": "run-1", "stage": "answer", "status": "lost", "answer_message_id": "m-1"}),
        );
        w
    }

    #[test]
    fn the_narrowed_walks_decide_what_the_whole_table_walks_decide() {
        // Nothing has expired yet: brainstorm deadlines, the due deferral and the silent answer only.
        let mut w = scattered();
        w.view
            .put_setting("recovery:run-1", json!({"waiting": {"job-f": {"not_before": 0}}}));
        w.view.put_setting("recovery:run-2", json!({"waiting": {}}));
        let (events, calls) = both_ways(&mut w, Fake::default);
        assert!(!events.is_empty());
        assert!(calls.contains(&"recover_failure:job-f".to_string()), "{calls:?}");
        assert!(calls.iter().any(|c| c.starts_with("answer:job-a:")), "{calls:?}");
        assert!(!calls.iter().any(|c| c.starts_with("answer:job-a2")), "{calls:?}");
        // The lease of job-1 runs out and its recovery marks job-z, which the walk did not read, running: the walk
        // goes on over every job and expires job-z too, as v1's walk would.
        let mut w = scattered();
        w.advance(91.0);
        let marks_z = || Fake {
            recovers: true,
            recover_writes: vec![crate::view::fields_set(
                step::KIND,
                "job-z",
                body(json!({"status": "running"})),
                vec![],
            )],
            ..Fake::default()
        };
        let (_, calls) = both_ways(&mut w, marks_z);
        let expired: Vec<&String> = calls.iter().filter(|c| c.starts_with("recover_failure:job-")).collect();
        assert_eq!(expired, ["recover_failure:job-1", "recover_failure:job-z"], "{calls:?}");
        // A due deferral of run-1 writes run-2's ledger, which had nothing waiting when the walk began: the walk
        // goes on over every run and resumes job-g, as v1's walk would.
        let mut w = scattered();
        w.view
            .put_setting("recovery:run-1", json!({"waiting": {"job-f": {"not_before": 0}}}));
        let opens_run_2 = || Fake {
            recovers: true,
            recover_writes: vec![settings::put(
                "recovery:run-2",
                json!({"waiting": {"job-g": {"not_before": 0}}}),
            )],
            ..Fake::default()
        };
        let (_, calls) = both_ways(&mut w, opens_run_2);
        assert!(
            calls.contains(&"recover_failure:job-f".to_string())
                && calls.contains(&"recover_failure:job-g".to_string()),
            "{calls:?}"
        );
    }

    #[test]
    fn the_narrowing_indexes_hold_exactly_the_documents_with_work() {
        let mut w = scattered();
        w.view
            .put_setting("recovery:run-1", json!({"waiting": {"job-f": {"not_before": 0}}}));
        w.view.put_setting("recovery:run-2", json!({"waiting": {}}));
        w.view.put_setting(
            "ci_recovery:run-1",
            json!({"active_run_id": "run-2", "completed_run_id": null}),
        );
        w.view.put_setting(
            "ci_recovery:run-2",
            json!({"active_run_id": "run-3", "completed_run_id": "run-3"}),
        );
        let ids = |index: &str, arg: &str| -> Vec<String> {
            w.view
                .query(index, &[IndexArg::from(arg)])
                .into_iter()
                .map(|d| d.id)
                .collect()
        };
        // job-c has no deadline yet; job-d is done and has one.
        assert_eq!(ids(step::RECOVER_INDEX, "brainstorm"), ["job-b", "job-c"]);
        assert_eq!(ids(step::RECOVER_INDEX, "answer"), ["job-a"]);
        assert_eq!(ids(settings::PENDING_INDEX, "recovery"), ["recovery:run-1"]);
        assert_eq!(ids(settings::PENDING_INDEX, "ci_recovery"), ["ci_recovery:run-1"]);
        // `steps_among` keeps `all_steps`' order and answers `None` for a step that has no table position.
        let docs = w.view.query(step::RECOVER_INDEX, &[IndexArg::from("brainstorm")]);
        let mut reversed = docs.clone();
        reversed.reverse();
        let ordered: Vec<String> = crate::lease::steps_among(&w.view, reversed)
            .unwrap()
            .iter()
            .map(|s| s.id().to_string())
            .collect();
        assert_eq!(ordered, ["job-b", "job-c"]);
        let mut overlay = crate::view::Overlay::new(&w.view);
        overlay.apply_events(&[crate::view::fields_set(
            step::KIND,
            "job-new",
            body(json!({"id": "job-new", "stage": "brainstorm", "status": "queued"})),
            vec![],
        )]);
        let docs = overlay.query(step::RECOVER_INDEX, &[IndexArg::from("brainstorm")]);
        assert_eq!(docs.len(), 3);
        assert!(crate::lease::steps_among(&overlay, docs).is_none());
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
