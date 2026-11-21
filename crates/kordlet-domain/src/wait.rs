//! Waits and stops: command family `wait` (`ARCHITECTURE.md` 4.9, 4.10). Flag `WaitsStops`.
//!
//! With the flag on, every one of v1's 13 `blocked` sites (`BlockCause`) parks the run instead: the run's status is
//! `parked` and a `wait` document records what clears it. A wait either names a party that clears it without the owner
//! (a timer, a poll, a capacity change) with the time it is looked at again, or carries a [`Stop`]: one of the six
//! owner classes, one sentence and one primary button. [`parking_for`] is the table from cause to wait or stop.
//!
//! Clearing a wait (by its timer, a poll, or the owner's primary action) reopens the run the way the owner would have
//! in v1: the step that blocked is retried (`operator::retry_step`), which keeps finished work. "Start over" is never
//! a primary action. With the flag off nothing here runs and v1's `blocked` stays exactly as it was.
//!
//! This file is a frozen safety surface (`frozen.d/`): the stop classes and the primary-action rule live here.

use kordlet_types::events::wait::{
    ClearingParty, Stop, StopAction, StopClass, WaitActed, WaitCleared, WaitEscalated, WaitEvent, WaitKind, WaitOpened,
};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, NewEvent, TsUs, new_id};
use serde_json::{Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::run::BlockCause;
use crate::view::View;

/// The stream prefix of a wait, which is also its entity kind.
pub const STREAM: &str = "wait";
/// Owner reminders: 15 minutes, then 2 hours, then the daily digest.
pub const ESCALATIONS_S: [i64; 3] = [15 * 60, 2 * 3600, 24 * 3600];

/// What a cause parks a run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parking {
    /// A wait that clears without the owner, looked at again after `after_s`.
    Wait {
        kind: WaitKind,
        clears_by: ClearingParty,
        after_s: i64,
    },
    /// An owner stop.
    Stop {
        class: StopClass,
        code: &'static str,
        headline: &'static str,
        primary: (&'static str, &'static str),
        blocks: &'static str,
    },
}

/// The table from each of v1's 13 `blocked` sites to a wait or a stop.
pub fn parking_for(cause: BlockCause) -> Parking {
    use BlockCause as C;
    let wait = |kind, clears_by, after_s| Parking::Wait {
        kind,
        clears_by,
        after_s,
    };
    let decision = |code, headline| Parking::Stop {
        class: StopClass::Decision,
        code,
        headline,
        primary: ("retry", "Retry the step"),
        blocks: "This card",
    };
    let unverifiable = |code, headline| Parking::Stop {
        class: StopClass::Unverifiable,
        code,
        headline,
        primary: ("check_again", "Check again"),
        blocks: "This card's publication",
    };
    match cause {
        C::MergeProofMissing => wait(WaitKind::Publication, ClearingParty::Poll, 300),
        C::LeaseExpired => wait(WaitKind::Timer, ClearingParty::Timer, 300),
        C::RecoveryTargetTimeout => wait(WaitKind::Capacity, ClearingParty::Timer, 900),
        C::MergeInterrupted => wait(WaitKind::Timer, ClearingParty::Timer, 600),
        C::ReviewEvidenceUnavailable => wait(WaitKind::ExternalCheck, ClearingParty::Poll, 600),
        C::DeployCannotProceed => decision("deploy_cannot_proceed", "The deploy cannot go ahead"),
        C::WorkspacePolicy => decision("workspace_policy", "The workspace policy refused this step"),
        C::RecoveryStopped => decision("recovery_stopped", "Automatic recovery stopped"),
        C::CiRecoveryRefused => decision("ci_recovery_refused", "CI recovery was refused"),
        C::WorkBlocked => decision("work_blocked", "The work is blocked"),
        C::DeployProofMissing => unverifiable("deploy_unverified", "The deploy could not be verified"),
        C::PublicationStopped => unverifiable("publication_stopped", "Publication polling stopped"),
        C::OutcomeUnconfirmed => unverifiable("outcome_unconfirmed", "The merge or deploy did not confirm"),
    }
}

fn cause_code(cause: BlockCause) -> String {
    serde_json::to_value(cause)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The step a parked run waits on: its newest blocked, failed or lost step.
pub fn blocking_step(view: &dyn View, run_id: &str) -> Option<String> {
    view.steps_of_run(run_id)
        .iter()
        .filter_map(|s| s.to_v1().as_object().cloned())
        .rfind(|s| {
            matches!(
                s.get("status").and_then(Value::as_str),
                Some("blocked" | "failed" | "lost")
            )
        })
        .and_then(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
}

/// The `wait.opened` event that parks run `run_id` for `cause`, with the summary v1 would have shown.
pub fn open(ctx: &mut Ctx<'_>, run_id: &str, cause: BlockCause, summary: &str, resume_status: &str) -> NewEvent {
    let wait_id = new_id("wait", ctx.now, ctx.entropy);
    let step_id = blocking_step(ctx.view, run_id);
    let code = cause_code(cause);
    let (kind, clears_by, after_s, stop) = match parking_for(cause) {
        Parking::Wait {
            kind,
            clears_by,
            after_s,
        } => (kind, clears_by, after_s, None),
        Parking::Stop {
            class,
            code,
            headline,
            primary,
            blocks,
        } => (
            WaitKind::Owner,
            ClearingParty::Owner,
            ESCALATIONS_S[0],
            Some(Stop {
                class,
                code: code.to_string(),
                headline: headline.to_string(),
                because: summary.chars().take(600).collect(),
                tried: Vec::new(),
                kept: "All finished work is kept; the step resumes from its last checkpoint.".to_string(),
                primary: StopAction {
                    id: primary.0.to_string(),
                    label: primary.1.to_string(),
                    tier: 0,
                },
                secondary: vec![StopAction {
                    id: "cancel".into(),
                    label: "Cancel the run".into(),
                    tier: 0,
                }],
                blocks: blocks.to_string(),
                does_not_block: "Other cards and projects".to_string(),
            }),
        ),
    };
    NewEvent {
        stream: format!("{STREAM}:{wait_id}"),
        event: Event::Wait(WaitEvent::Opened(Box::new(WaitOpened {
            wait_id,
            run_id: run_id.to_string(),
            step_id,
            kind,
            cause: code,
            clears_by,
            deadline_us: Some(ctx.now.0 + after_s * TsUs::SECOND),
            stop,
            resume_status: Some(resume_status.to_string()).filter(|s| !s.is_empty()),
        }))),
        actor: "system".to_string(),
        cause: None,
        corr: None,
    }
}

/// The cause of a read-back wait (`EffectReconcile`): a merge whose outcome is uncertain is read back before the owner
/// is asked.
pub const READ_BACK: &str = "effect_read_back";
/// How long a read-back wait holds the run: past the read-back schedule's last read (10 minutes) and the time a node
/// may take to answer it. The effect's verdict clears it first; if none came, its poll timer clears it and the run
/// stops for the owner without the merge being repeated ([`reopen_or_stop`]).
pub const READ_BACK_S: i64 = 15 * 60;

/// The `wait.opened` event that parks run `run_id` while the outcome of its merge step `step_id` is read back: a
/// publication wait cleared by the read-back's verdict (a poll), not an owner stop. `summary` is what v1 would have
/// shown; it is kept as the wait's cause text for the owner stop that may follow.
pub fn open_read_back(ctx: &mut Ctx<'_>, run_id: &str, step_id: &str, resume_status: &str) -> NewEvent {
    let wait_id = new_id("wait", ctx.now, ctx.entropy);
    NewEvent {
        stream: format!("{STREAM}:{wait_id}"),
        event: Event::Wait(WaitEvent::Opened(Box::new(WaitOpened {
            wait_id,
            run_id: run_id.to_string(),
            step_id: Some(step_id.to_string()),
            kind: WaitKind::Publication,
            cause: READ_BACK.to_string(),
            clears_by: ClearingParty::Poll,
            deadline_us: Some(ctx.now.0 + READ_BACK_S * TsUs::SECOND),
            stop: None,
            resume_status: Some(resume_status.to_string()).filter(|s| !s.is_empty()),
        }))),
        actor: "system".to_string(),
        cause: None,
        corr: None,
    }
}

/// Commands of the `wait` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// The wait's timer or poll came due, or its party cleared it: the run is re-evaluated.
    Clear { wait_id: String, by: String },
    /// The owner pressed one of the stop's buttons.
    Act {
        wait_id: String,
        action: String,
        by: String,
    },
    /// An owner wait went unanswered: remind, and look again later.
    Escalate { wait_id: String },
    /// A permission wait whose approvals were not all accepted (declined or expired): it closes without reopening the
    /// run, and an owner stop (Retry or Cancel) takes its place.
    ToStop { wait_id: String, summary: String },
}

/// Replies of the `wait` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Cleared { run_id: String },
    Acted { run_id: String, action: String },
    Escalated { level: u32 },
}

fn wait_doc(view: &dyn View, id: &str) -> Option<Value> {
    view.entity(crate::entities::wait::KIND, id)
}

fn event(wait_id: &str, e: WaitEvent, actor: &str) -> NewEvent {
    NewEvent {
        stream: format!("{STREAM}:{wait_id}"),
        event: Event::Wait(e),
        actor: actor.to_string(),
        cause: None,
        corr: None,
    }
}

/// Whether a step publishes (a merge or a deploy): its outcome may be on the remote already, so only the owner may
/// run it again.
fn publishes(step: &crate::entities::step::Step) -> bool {
    matches!(step.stage(), "merge" | "deploy")
        || step.to_v1().get("environment").is_some_and(|v| !v.is_null() && v != "")
}

/// A wait cleared without the owner (its timer or poll): a parked merge or deploy is not repeated, as v1 never repeats
/// one on its own; the run stays parked behind an owner stop that says the outcome is unconfirmed. Anything else
/// reopens.
fn reopen_or_stop(ctx: &mut Ctx<'_>, doc: &Value) -> Vec<NewEvent> {
    let owner_wait = doc.get("stop").is_some_and(|s| !s.is_null());
    let run_id = doc.get("run_id").and_then(Value::as_str).unwrap_or_default();
    let step = doc
        .get("step_id")
        .and_then(Value::as_str)
        .and_then(|id| ctx.view.step(id))
        .or_else(|| blocking_step(ctx.view, run_id).and_then(|id| ctx.view.step(&id)));
    let parked = ctx
        .view
        .run(run_id)
        .is_some_and(|r| r.status() == Some(crate::entities::run::RunStatus::Parked));
    if !owner_wait && parked && step.as_ref().is_some_and(publishes) {
        let resume = doc
            .get("resume_status")
            .and_then(Value::as_str)
            .unwrap_or("running")
            .to_string();
        let summary = "The merge or deploy did not confirm while it waited; it was not repeated.";
        return vec![open(ctx, run_id, BlockCause::OutcomeUnconfirmed, summary, &resume)];
    }
    reopen(ctx, doc)
}

/// Reopens a parked run: its status goes back to what it was before it parked, and its blocking step is retried, as
/// the owner's retry of a `blocked` run does in v1.
fn reopen(ctx: &mut Ctx<'_>, doc: &Value) -> Vec<NewEvent> {
    let run_id = doc.get("run_id").and_then(Value::as_str).unwrap_or_default();
    let Some(run) = ctx.view.run(run_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if run.status() == Some(crate::entities::run::RunStatus::Parked) {
        let resume = doc.get("resume_status").and_then(Value::as_str).unwrap_or("running");
        let mut row = crate::pipeline::Row::of_run(&run);
        row.set("status", json!(resume));
        row.put(&mut out);
    }
    let reopened = crate::engine::on_top(ctx, &out, |ctx| ctx.view.run(run_id));
    let step = doc
        .get("step_id")
        .and_then(Value::as_str)
        .and_then(|id| ctx.view.step(id))
        .or_else(|| blocking_step(ctx.view, run_id).and_then(|id| ctx.view.step(&id)));
    if let (Some(run), Some(step)) = (reopened, step) {
        let more = crate::engine::on_top(ctx, &out, |ctx| {
            crate::operator::retry_step(ctx, &run, &step, "wait_cleared")
        });
        out.extend(more);
    }
    out
}

/// The cause recorded on a wait for a permission decision (`RoutedPermissionPrompts`).
pub const PERMISSION_DECISION: &str = "permission_decision";

/// Parks run `run_id` on approvals (`RoutedPermissionPrompts`): the run's status becomes `parked` and a wait of kind
/// `approval` names the step to retry when it clears. It has no timer, so nothing clears it but the approval
/// family's reaction once every permission approval of the run is decided and none is left pending; the owner's own
/// retry or cancel of the run also closes it.
pub fn park_for_approval(ctx: &mut Ctx<'_>, run_id: &str, step_id: &str, summary: &str) -> Vec<NewEvent> {
    let Some(run) = ctx.view.run(run_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let resume = run
        .status()
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|| "running".into());
    let mut row = crate::pipeline::Row::of_run(&run);
    row.set("status", json!("parked"));
    row.set("summary", json!(summary.chars().take(600).collect::<String>()));
    row.put(&mut out);
    let wait_id = new_id("wait", ctx.now, ctx.entropy);
    out.push(NewEvent {
        stream: format!("{STREAM}:{wait_id}"),
        event: Event::Wait(WaitEvent::Opened(Box::new(WaitOpened {
            wait_id,
            run_id: run_id.to_string(),
            step_id: Some(step_id.to_string()),
            kind: WaitKind::Approval,
            cause: PERMISSION_DECISION.to_string(),
            clears_by: ClearingParty::Owner,
            deadline_us: None,
            stop: None,
            resume_status: Some(resume),
        }))),
        actor: "system".to_string(),
        cause: None,
        corr: None,
    });
    out
}

/// Parks run `run_id` behind an owner stop (Retry or Cancel) with `summary`: a permission decision that was asked
/// too often.
pub fn park_with_stop(ctx: &mut Ctx<'_>, run_id: &str, summary: &str) -> Vec<NewEvent> {
    let Some(run) = ctx.view.run(run_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let resume = run
        .status()
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|| "running".into());
    let mut row = crate::pipeline::Row::of_run(&run);
    row.set("status", json!("parked"));
    row.set("summary", json!(summary.chars().take(600).collect::<String>()));
    row.put(&mut out);
    let stop = crate::engine::on_top(ctx, &out, |ctx| {
        open(ctx, run_id, BlockCause::WorkBlocked, summary, &resume)
    });
    out.push(stop);
    out
}

/// The open permission-decision waits of a run.
pub fn open_approval_waits(view: &dyn View, run_id: &str) -> Vec<String> {
    view.query(
        crate::entities::wait::RUN_INDEX,
        &[kordlet_types::IndexArg::from(run_id)],
    )
    .into_iter()
    .filter(|d| {
        d.doc.get("status").and_then(Value::as_str) == Some("open")
            && d.doc.get("cause").and_then(Value::as_str) == Some(PERMISSION_DECISION)
    })
    .map(|d| d.id)
    .collect()
}

/// The events that close every open wait of a run, `by` an owner action that moves the run on itself (a retry or a
/// repair of a parked run): the run does not resume from the wait, the owner's action replaces it.
pub fn clear_run(view: &dyn View, run_id: &str, by: &str) -> Vec<NewEvent> {
    view.query(
        crate::entities::wait::RUN_INDEX,
        &[kordlet_types::IndexArg::from(run_id)],
    )
    .into_iter()
    .filter(|d| d.doc.get("status").and_then(Value::as_str) == Some("open"))
    .map(|d| {
        event(
            &d.id,
            WaitEvent::Cleared(WaitCleared {
                wait_id: d.id.clone(),
                run_id: run_id.to_string(),
                by: by.to_string(),
            }),
            by,
        )
    })
    .collect()
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Clear { wait_id, by } => {
            let doc = wait_doc(ctx.view, &wait_id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open") {
                return Err(Rejection::Conflict("The wait is no longer open".into()));
            }
            let run_id = doc
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut out = vec![event(
                &wait_id,
                WaitEvent::Cleared(WaitCleared {
                    wait_id: wait_id.clone(),
                    run_id: run_id.clone(),
                    by: by.clone(),
                }),
                &by,
            )];
            out.extend(reopen_or_stop(ctx, &doc));
            let mut d = Decision::events(out);
            d.reply = crate::Reply::Wait(Reply::Cleared { run_id });
            Ok(d)
        }
        Cmd::Act { wait_id, action, by } => {
            let doc = wait_doc(ctx.view, &wait_id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open") {
                return Err(Rejection::Conflict("The stop is no longer open".into()));
            }
            let stop: Stop = doc
                .get("stop")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .ok_or_else(|| Rejection::Conflict("This wait asks nothing of the owner".into()))?;
            let known = std::iter::once(&stop.primary)
                .chain(&stop.secondary)
                .any(|a| a.id == action);
            if !known {
                return Err(Rejection::BadRequest(format!("The stop has no action {action:?}")));
            }
            let run_id = doc
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut out = vec![
                event(
                    &wait_id,
                    WaitEvent::Acted(WaitActed {
                        wait_id: wait_id.clone(),
                        run_id: run_id.clone(),
                        action: action.clone(),
                        by: by.clone(),
                    }),
                    &by,
                ),
                event(
                    &wait_id,
                    WaitEvent::Cleared(WaitCleared {
                        wait_id: wait_id.clone(),
                        run_id: run_id.clone(),
                        by: by.clone(),
                    }),
                    &by,
                ),
            ];
            if action != "cancel" {
                out.extend(reopen(ctx, &doc));
            }
            let mut d = Decision::events(out);
            d.reply = crate::Reply::Wait(Reply::Acted { run_id, action });
            Ok(d)
        }
        Cmd::ToStop { wait_id, summary } => {
            let doc = wait_doc(ctx.view, &wait_id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open")
                || doc.get("cause").and_then(Value::as_str) != Some(PERMISSION_DECISION)
            {
                return Err(Rejection::Conflict(
                    "Only an open permission wait becomes a stop".into(),
                ));
            }
            let run_id = doc
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let resume = doc
                .get("resume_status")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .to_string();
            let mut out = vec![event(
                &wait_id,
                WaitEvent::Cleared(WaitCleared {
                    wait_id: wait_id.clone(),
                    run_id: run_id.clone(),
                    by: "approval".into(),
                }),
                "system",
            )];
            let stop = crate::engine::on_top(ctx, &out, |ctx| {
                open(ctx, &run_id, BlockCause::WorkBlocked, &summary, &resume)
            });
            out.push(stop);
            let mut d = Decision::events(out);
            d.reply = crate::Reply::Wait(Reply::Cleared { run_id });
            Ok(d)
        }
        Cmd::Escalate { wait_id } => {
            let doc = wait_doc(ctx.view, &wait_id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open") || doc.get("stop").is_none_or(Value::is_null) {
                return Err(Rejection::Conflict("Only an open stop is escalated".into()));
            }
            let level = doc.get("escalations").and_then(Value::as_u64).unwrap_or(0) as u32 + 1;
            let next = ESCALATIONS_S
                .get(level as usize)
                .or(ESCALATIONS_S.last())
                .map(|s| ctx.now.0 + s * TsUs::SECOND);
            let run_id = doc
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut d = Decision::events(vec![event(
                &wait_id,
                WaitEvent::Escalated(WaitEscalated {
                    wait_id: wait_id.clone(),
                    run_id,
                    level,
                    next_us: next,
                }),
                "system",
            )]);
            d.reply = crate::Reply::Wait(Reply::Escalated { level });
            Ok(d)
        }
    }
}

/// Registration point: folds one event of the `WaitEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &WaitEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        WaitEvent::Opened(o) => {
            map.insert("id".into(), json!(o.wait_id));
            map.insert("run_id".into(), json!(o.run_id));
            map.insert("step_id".into(), json!(o.step_id));
            map.insert("kind".into(), serde_json::to_value(o.kind).unwrap_or(Value::Null));
            map.insert("cause".into(), json!(o.cause));
            map.insert(
                "clears_by".into(),
                serde_json::to_value(o.clears_by).unwrap_or(Value::Null),
            );
            map.insert("deadline_us".into(), json!(o.deadline_us));
            map.insert("stop".into(), serde_json::to_value(&o.stop).unwrap_or(Value::Null));
            map.insert("resume_status".into(), json!(o.resume_status));
            map.insert("status".into(), json!("open"));
            map.insert("escalations".into(), json!(0));
        }
        WaitEvent::Cleared(c) => {
            map.insert("status".into(), json!("cleared"));
            map.insert("cleared_by".into(), json!(c.by));
        }
        WaitEvent::Escalated(e) => {
            map.insert("escalations".into(), json!(e.level));
            map.insert("deadline_us".into(), json!(e.next_us));
        }
        WaitEvent::Acted(a) => {
            map.insert("action".into(), json!(a.action));
        }
    }
    doc.status = map.get("status").and_then(Value::as_str).map(str::to_string);
    doc.doc = Value::Object(map);
}

/// The open waits whose look-again time has come: what the watchdog clears or escalates.
pub fn due(view: &dyn View, now: TsUs) -> Vec<(String, bool)> {
    view.query(
        crate::entities::wait::OPEN_INDEX,
        &[kordlet_types::IndexArg::from("open")],
    )
    .into_iter()
    .filter(|d| {
        d.doc
            .get("deadline_us")
            .and_then(Value::as_i64)
            .is_some_and(|t| t <= now.0)
    })
    .map(|d| {
        let owner = d.doc.get("stop").is_some_and(|s| !s.is_null());
        (d.id, owner)
    })
    .collect()
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_cause_parks_and_no_stop_offers_starting_over() {
        let mut waits = 0;
        let mut stops = 0;
        for cause in BlockCause::ALL {
            match parking_for(cause) {
                Parking::Wait { after_s, .. } => {
                    assert!(after_s > 0, "{cause:?}: a wait is looked at again");
                    waits += 1;
                }
                Parking::Stop { primary, .. } => {
                    assert!(
                        !primary.0.contains("start_over") && !primary.0.contains("replan"),
                        "{cause:?}"
                    );
                    stops += 1;
                }
            }
        }
        assert_eq!(waits + stops, 13);
        assert!(waits >= 5, "the causes that clear without the owner are waits");
    }
}
