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
                default: None,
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
            opened_us: Some(ctx.now.0),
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
            opened_us: Some(ctx.now.0),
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
    /// `RecoveryLadders`: nobody answered a stop that names a default ([`offer_default`]) by its time: the default is
    /// taken and reported ([`take_default`]).
    TakeDefault { wait_id: String },
}

/// The action id of a stop's default: its primary button, and what the policy presses when nobody answers.
pub const DEFAULT_ACTION: &str = "default";

/// Names on the recovery stop of run `run_id` that `events` just opened ([`open`] for
/// [`BlockCause::RecoveryStopped`]) the default a recovery ladder takes when nobody answers: the stop's primary
/// action becomes the default (`remedy`, `label`, [`DEFAULT_ACTION`]), "Retry the step" and "Cancel the run" stay as
/// the two secondary ones, and the cause says what happens at `at`. Whether such a stop was found.
pub fn offer_default(events: &mut [NewEvent], run_id: &str, remedy: &str, label: &str, at: TsUs) -> bool {
    let recovery = cause_code(BlockCause::RecoveryStopped);
    let opened = events.iter_mut().rev().find_map(|e| match &mut e.event {
        Event::Wait(WaitEvent::Opened(o)) if o.run_id == run_id && o.cause == recovery && o.stop.is_some() => Some(o),
        _ => None,
    });
    let Some(stop) = opened.and_then(|o| o.stop.as_mut()) else {
        return false;
    };
    if remedy.is_empty() || label.is_empty() {
        return false;
    }
    let retry = stop.primary.clone();
    stop.primary = StopAction {
        id: DEFAULT_ACTION.into(),
        label: format!("{label} now"),
        tier: 0,
    };
    stop.secondary.retain(|a| a.id != retry.id && a.id != DEFAULT_ACTION);
    stop.secondary.insert(0, retry);
    stop.secondary.truncate(2);
    let when = kordlet_types::rfc3339(at);
    let note = format!(" If nobody answers, Kordlet will {} at {when}.", lower_first(label));
    let room = 600usize.saturating_sub(note.chars().count());
    stop.because = format!("{}{note}", stop.because.chars().take(room).collect::<String>());
    stop.default = Some(kordlet_types::events::wait::StopDefault {
        remedy: remedy.to_string(),
        label: label.to_string(),
        at_us: at.0,
    });
    true
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The open stops whose default is due at `now` and may be taken: what the watchdog takes ([`Cmd::TakeDefault`]). A
/// default that may not be taken (a step that publishes, a landing without merge permission) is left to the owner.
pub fn defaults_due(view: &dyn View, now: TsUs) -> Vec<String> {
    view.query(
        crate::entities::wait::OPEN_INDEX,
        &[kordlet_types::IndexArg::from("open")],
    )
    .into_iter()
    .filter(|d| {
        d.doc
            .get("stop")
            .and_then(|s| s.get("default"))
            .and_then(|s| s.get("at_us"))
            .and_then(Value::as_i64)
            .is_some_and(|t| t <= now.0)
    })
    .filter(|d| default_refused(view, &d.doc).is_ok())
    .map(|d| d.id)
    .collect()
}

/// Why a stop's default may not be taken now, or `None` when it may: the stop names no known default; or the step it
/// would run again publishes (a merge or a deploy is never repeated by a default, as v1 never repeats one on its own);
/// or the default lands a change (`landing_iteration`) on a run whose card has no merge permission.
fn default_refused(view: &dyn View, doc: &Value) -> Result<crate::recovery::ladders::Remedy, String> {
    let remedy = doc
        .get("stop")
        .and_then(|s| s.get("default"))
        .and_then(|d| d.get("remedy"))
        .and_then(Value::as_str)
        .and_then(crate::recovery::ladders::Remedy::parse)
        .filter(|r| r.action().is_applied())
        .ok_or("This stop names no default")?;
    let run_id = doc.get("run_id").and_then(Value::as_str).unwrap_or_default();
    let step = doc
        .get("step_id")
        .and_then(Value::as_str)
        .and_then(|id| view.step(id))
        .or_else(|| blocking_step(view, run_id).and_then(|id| view.step(&id)))
        .ok_or("The stopped step is gone")?;
    let run = view.run(run_id).map(|r| r.to_v1()).unwrap_or(Value::Null);
    default_allowed(&run, &step.to_v1(), remedy)?;
    Ok(remedy)
}

/// Whether Kordlet may take the default `remedy` of a stop of run `run` on its step `step` by itself: never for a
/// step that publishes (a merge or a deploy is never repeated by a default, as v1 never repeats one on its own), and
/// a default that lands a change (`landing_iteration`) only on a run whose card may merge. Every other default only
/// runs workspace-confined work again; what the run publishes afterwards still passes its own permission gates.
pub fn default_allowed(run: &Value, step: &Value, remedy: crate::recovery::ladders::Remedy) -> Result<(), String> {
    let publishing = matches!(step.get("stage").and_then(Value::as_str), Some("merge" | "deploy"))
        || step.get("environment").is_some_and(|v| !v.is_null() && v != "");
    if publishing {
        return Err("A merge or deploy is never repeated by a default".into());
    }
    let may_merge = run
        .get("terminal_permissions")
        .and_then(|p| p.get("merge"))
        .and_then(Value::as_bool)
        == Some(true);
    if remedy == crate::recovery::ladders::Remedy::LandingIteration && !may_merge {
        return Err("The card has no permission to merge".into());
    }
    Ok(())
}

/// Takes the default of the open stop `doc` ([`offer_default`]), `by` the owner (its primary button) or the policy
/// when nobody answered in time: the stop closes (`wait.acted`, `wait.cleared`), the run resumes its status, and the
/// recovery transition of the stopped failure is decided again with the default in place of the owner decision
/// ([`crate::recovery::wrapper::take_default`]), so it runs through the same machinery, budgets and history as any
/// automatic recovery. The run's conversation says what was done. When recovery cannot take it now (the work is
/// blocked, recovery is off, v1 now stops for a spent budget), the run stays parked behind a stop without a default.
fn take_default(ctx: &mut Ctx<'_>, wait_id: &str, doc: &Value, by: &str) -> Result<Vec<NewEvent>, Rejection> {
    let remedy = default_refused(ctx.view, doc).map_err(Rejection::Conflict)?;
    let run_id = doc
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let label = doc
        .get("stop")
        .and_then(|s| s.get("default"))
        .and_then(|d| d.get("label"))
        .and_then(Value::as_str)
        .unwrap_or(remedy.label())
        .to_string();
    let mut out = vec![
        event(
            wait_id,
            WaitEvent::Acted(WaitActed {
                wait_id: wait_id.to_string(),
                run_id: run_id.clone(),
                action: DEFAULT_ACTION.to_string(),
                by: by.to_string(),
            }),
            by,
        ),
        event(
            wait_id,
            WaitEvent::Cleared(WaitCleared {
                wait_id: wait_id.to_string(),
                run_id: run_id.clone(),
                by: by.to_string(),
            }),
            by,
        ),
    ];
    let run = ctx.view.run(&run_id).ok_or(Rejection::NotFound)?;
    let resume = doc.get("resume_status").and_then(Value::as_str).unwrap_or("running");
    if run.status() == Some(crate::entities::run::RunStatus::Parked) {
        let mut row = crate::pipeline::Row::of_run(&run);
        row.set("status", json!(resume));
        row.put(&mut out);
    }
    let step_id = doc
        .get("step_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| blocking_step(ctx.view, &run_id))
        .ok_or(Rejection::NotFound)?;
    let taken = crate::engine::on_top(ctx, &out, |ctx| {
        let run = ctx.view.run(&run_id)?;
        let step = ctx.view.step(&step_id)?;
        crate::recovery::wrapper::take_default(ctx, &run, &step, remedy)
    });
    let who = if by == "owner" {
        "as the owner chose".to_string()
    } else {
        "because nobody answered the stop in time".to_string()
    };
    match taken {
        Some(taken) => {
            out.extend(taken.events);
            let text = if taken.taken {
                format!("Recovery default taken {who}: {}.", lower_first(&label))
            } else {
                format!(
                    "Recovery default not taken {who}: automatic recovery decided differently now ({}).",
                    lower_first(&label)
                )
            };
            // The journal holds the rest: `wait.acted` (action `default`, by the owner or the policy) and the
            // recovery transition's own `recovery.<action>` event and history entry.
            crate::pipeline::put_message(ctx, &mut out, &run_id, "assistant", &text);
        }
        None => {
            // Recovery does not handle the failure now: the run parks again behind a stop that waits for the owner.
            let summary = format!(
                "The recovery default ({}) could not be taken: automatic recovery is not available for this run now.",
                lower_first(&label)
            );
            let mut back = out[..2].to_vec();
            let stop = crate::engine::on_top(ctx, &back, |ctx| {
                open(ctx, &run_id, BlockCause::WorkBlocked, &summary, resume)
            });
            back.push(stop);
            out = back;
        }
    }
    Ok(out)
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
    // A run that finished (cancelled by the owner, or moved back to Plan) is never resumed: the wait only closes.
    if run.is_terminal() {
        return Vec::new();
    }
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
            opened_us: Some(ctx.now.0),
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
            if action == DEFAULT_ACTION && stop.default.is_some() {
                let out = take_default(ctx, &wait_id, &doc, &by)?;
                let mut d = Decision::events(out);
                d.reply = crate::Reply::Wait(Reply::Acted { run_id, action });
                return Ok(d);
            }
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
        Cmd::TakeDefault { wait_id } => {
            let doc = wait_doc(ctx.view, &wait_id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open") {
                return Err(Rejection::Conflict("The stop is no longer open".into()));
            }
            if !ctx.flags.on(kordlet_types::Flag::RecoveryLadders) {
                return Err(Rejection::Conflict(
                    "Recovery ladders are off: the stop waits for the owner".into(),
                ));
            }
            let at = doc
                .get("stop")
                .and_then(|s| s.get("default"))
                .and_then(|d| d.get("at_us"))
                .and_then(Value::as_i64)
                .ok_or_else(|| Rejection::Conflict("This stop names no default".into()))?;
            if ctx.now.0 < at {
                return Err(Rejection::Conflict("The stop's default is not due yet".into()));
            }
            let run_id = doc
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let out = take_default(ctx, &wait_id, &doc, "policy")?;
            let mut d = Decision::events(out);
            d.reply = crate::Reply::Wait(Reply::Acted {
                run_id,
                action: DEFAULT_ACTION.into(),
            });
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
            // A wait opened before the field existed keeps the document it had.
            if let Some(at) = o.opened_us {
                map.insert("opened_us".into(), json!(at));
            }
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

    mod defaults {
        use kordlet_types::Flag;

        use super::*;
        use crate::engine::Command;
        use crate::pipeline::testing::*;

        const REFUSAL: &str = "model.refusal";

        /// A recovering project with two registered workers seen now, a submitted run with its plan accepted, and
        /// `flags` on.
        fn world(flags: &[Flag]) -> (World, String) {
            let mut world = World::new();
            for flag in flags {
                world.flags.set(*flag, true);
            }
            world.project_mut().insert("recovery".into(), json!({"enabled": true}));
            for id in ["alpha", "beta"] {
                let worker =
                    crate::entities::worker::Worker::from_v1(&json!({"id": id, "machine": format!("host-{id}"),
                    "projects": ["demo"], "harnesses": ["codex", "claude"], "capacity": 1, "capabilities": []}))
                    .unwrap();
                world.view.put(&worker);
                world.view.seen.insert(id.to_string(), world.now);
            }
            let run = world.submit(json!({})).unwrap();
            let run_id = run["id"].as_str().unwrap().to_string();
            world.plan(&run_id, one_task());
            (world, run_id)
        }

        /// Fails the run's implement step as a model refusal a Rust worker reported, and answers the last recovery
        /// decision.
        fn refuse(world: &mut World, run_id: &str) -> Value {
            let step = world.step_of(run_id, "implement");
            world.finish(
                step.id(),
                json!({"ok": false, "summary": "The model refused the task",
                    "data": {"failure_code": REFUSAL, "failure": {"category": "model"}}}),
            );
            last(world, run_id)
        }

        fn last(world: &World, run_id: &str) -> Value {
            world.view.setting(&format!("recovery:{run_id}")).unwrap_or(Value::Null)["history"]
                .as_array()
                .and_then(|h| h.last())
                .cloned()
                .unwrap_or(Value::Null)
        }

        fn open_stops(world: &World) -> Vec<kordlet_types::EntityDoc> {
            world
                .view
                .query(
                    crate::entities::wait::OPEN_INDEX,
                    &[kordlet_types::IndexArg::from("open")],
                )
                .into_iter()
                .filter(|d| d.doc.get("stop").is_some_and(|s| !s.is_null()))
                .collect()
        }

        fn later(world: &mut World, seconds: i64) {
            world.now = TsUs(world.now.0 + seconds * TsUs::SECOND);
            for id in ["alpha", "beta"] {
                world.view.seen.insert(id.to_string(), world.now);
            }
        }

        // F3 (BUILD_PLAN P4-02, ARCHITECTURE 4.10): a recovery ladder that ends in an owner decision names a default.
        // The stop waits for the owner until it is due, then the policy takes it once (an automatic recovery of the
        // same failure, counted like any attempt), says so in the run's conversation and journals it. The same
        // failure stopping again waits for the owner, as v1's blocked run does.
        #[test]
        fn an_unanswered_ladder_decision_takes_its_default_once_and_reports_it() {
            let (mut world, run_id) = world(&[Flag::WaitsStops, Flag::RecoveryLadders]);
            let first = refuse(&mut world, &run_id);
            assert_eq!(first["reason"], json!("ladder:model.refusal:0"), "{first}");
            let second = refuse(&mut world, &run_id);
            assert_eq!(second["reason"], json!("ladder:model.refusal:1"), "{second}");
            let stopped = refuse(&mut world, &run_id);
            assert_eq!(stopped["action"], json!("stop"), "{stopped}");
            assert_eq!(stopped["reason"], json!("ladder:model.refusal:2"));
            assert_eq!(
                world.run(&run_id).status(),
                Some(crate::entities::run::RunStatus::Parked)
            );
            let stops = open_stops(&world);
            assert_eq!(stops.len(), 1);
            let stop: Stop = serde_json::from_value(stops[0].doc["stop"].clone()).unwrap();
            assert_eq!(crate::stop::check(&stop), Ok(()), "{stop:?}");
            assert_eq!(stop.primary.id, DEFAULT_ACTION);
            assert_eq!(stop.primary.label, "Try another provider now");
            assert_eq!(
                stop.secondary.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
                ["retry", "cancel"]
            );
            let default = stop.default.clone().expect("the stop names its default");
            assert_eq!(default.remedy, "other_provider");
            assert_eq!(default.at_us, world.now.0 + 3600 * TsUs::SECOND);
            assert!(
                stop.because
                    .contains("If nobody answers, Kordlet will try another provider at "),
                "{}",
                stop.because
            );
            let wait_id = stops[0].id.clone();
            // Before its time the stop waits for the owner: nothing is due and the policy may not take it.
            later(&mut world, 3599);
            assert!(defaults_due(&world.view, world.now).is_empty());
            assert!(matches!(
                world.decide(Command::Wait(Cmd::TakeDefault {
                    wait_id: wait_id.clone()
                })),
                Err(Rejection::Conflict(_))
            ));
            later(&mut world, 1);
            assert_eq!(defaults_due(&world.view, world.now), vec![wait_id.clone()]);
            let taken = world
                .decide(Command::Wait(Cmd::TakeDefault {
                    wait_id: wait_id.clone(),
                }))
                .unwrap();
            let kinds = kinds(&taken.events);
            for kind in ["wait.acted", "wait.cleared"] {
                assert!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
            }
            assert!(
                kinds.iter().any(|k| k == "recovery.retry" || k == "recovery.failover"),
                "{kinds:?}"
            );
            let acted = taken.events.iter().find_map(|e| match &e.event {
                Event::Wait(WaitEvent::Acted(a)) => Some(a.clone()),
                _ => None,
            });
            assert_eq!(
                acted.map(|a| (a.action, a.by)),
                Some((DEFAULT_ACTION.to_string(), "policy".to_string())),
                "the journal says the policy took the default"
            );
            assert!(open_stops(&world).is_empty());
            let decision = last(&world, &run_id);
            assert_eq!(decision["reason"], json!("ladder:model.refusal:default"), "{decision}");
            assert_eq!(decision["applied"], json!(true));
            assert!(
                ["retry", "failover"].contains(&decision["action"].as_str().unwrap()),
                "{decision}"
            );
            assert_eq!(
                decision["budget"],
                json!("infrastructure"),
                "v1's total counts the default"
            );
            let step = world.step_of(&run_id, "implement");
            assert_eq!(step.status(), Some(crate::entities::step::StepStatus::Queued));
            assert_ne!(
                world.run(&run_id).status(),
                Some(crate::entities::run::RunStatus::Parked)
            );
            let told = world.view.messages_of_run(&run_id);
            assert!(
                told.iter().any(|m| m.text.as_deref().is_some_and(|t| t.starts_with(
                    "Recovery default taken because nobody answered the stop in time: try another provider"
                ))),
                "the run's conversation says what was done"
            );
            // The same failure stopping again waits for the owner: a default is taken once per lineage.
            let again = refuse(&mut world, &run_id);
            assert_eq!(again["action"], json!("stop"), "{again}");
            let stops = open_stops(&world);
            assert_eq!(stops.len(), 1);
            assert!(
                stops[0].doc["stop"].get("default").is_none_or(Value::is_null),
                "{}",
                stops[0].doc
            );
            later(&mut world, 30 * 86_400);
            assert!(defaults_due(&world.view, world.now).is_empty());
        }

        // The owner may take the default at once with the stop's primary button; the run says it was their choice.
        #[test]
        fn the_owner_may_take_the_default_before_its_time() {
            let (mut world, run_id) = world(&[Flag::WaitsStops, Flag::RecoveryLadders]);
            for _ in 0..3 {
                refuse(&mut world, &run_id);
            }
            let wait_id = open_stops(&world)[0].id.clone();
            world
                .decide(Command::Wait(Cmd::Act {
                    wait_id,
                    action: DEFAULT_ACTION.into(),
                    by: "owner".into(),
                }))
                .unwrap();
            assert!(open_stops(&world).is_empty());
            assert_eq!(last(&world, &run_id)["reason"], json!("ladder:model.refusal:default"));
            let told = world.view.messages_of_run(&run_id);
            assert!(told.iter().any(|m| {
                m.text
                    .as_deref()
                    .is_some_and(|t| t.starts_with("Recovery default taken as the owner chose"))
            }));
        }

        // STOP-REMINDERS-01: a wait records when it opened, so a default taken later can say how long nobody
        // answered; a reminder keeps it; and a wait journaled before the field existed folds to the document it had.
        #[test]
        fn a_stop_records_when_it_opened_and_a_reminder_keeps_it() {
            let (mut world, run_id) = world(&[Flag::WaitsStops, Flag::RecoveryLadders]);
            let opened_at = world.now.0;
            for _ in 0..3 {
                refuse(&mut world, &run_id);
            }
            let stop = open_stops(&world).remove(0);
            assert_eq!(stop.doc["opened_us"], json!(opened_at), "{}", stop.doc);
            later(&mut world, 15 * 60);
            world
                .decide(Command::Wait(Cmd::Escalate {
                    wait_id: stop.id.clone(),
                }))
                .unwrap();
            let doc = world.view.entity(crate::entities::wait::KIND, &stop.id).unwrap();
            assert_eq!(doc["escalations"], json!(1));
            assert_eq!(doc["opened_us"], json!(opened_at));
            let old = json!({"wait_id": "wait-0", "run_id": "run-0", "kind": "owner", "cause": "work_blocked",
                "clears_by": "owner", "deadline_us": 1, "stop": null, "resume_status": "running"});
            let old = <WaitEvent as kordlet_types::event::EventFamily>::decode("wait.opened", 1, &old).unwrap();
            let mut folded = EntityDoc {
                kind: crate::entities::wait::KIND,
                id: "wait-0".into(),
                rev: 0,
                status: None,
                doc: json!({}),
            };
            apply(&mut folded, &old);
            assert!(folded.doc.get("opened_us").is_none(), "{}", folded.doc);
            assert_eq!(folded.status.as_deref(), Some("open"));
        }

        // With the ladders off the stop names no default and waits for the owner however long it stays open (v1).
        #[test]
        fn without_the_ladders_a_stop_waits_for_the_owner() {
            let (mut world, run_id) = world(&[Flag::WaitsStops]);
            for _ in 0..12 {
                if world.run(&run_id).status() == Some(crate::entities::run::RunStatus::Parked) {
                    break;
                }
                let d = refuse(&mut world, &run_id);
                assert!(d.get(crate::recovery::wrapper::LADDER_DEFAULT).is_none(), "{d}");
            }
            let stops = open_stops(&world);
            assert_eq!(stops.len(), 1, "v1 stops in the end");
            assert!(stops[0].doc["stop"].get("default").is_none_or(Value::is_null));
            later(&mut world, 30 * 86_400);
            assert!(defaults_due(&world.view, world.now).is_empty());
            assert!(
                world
                    .decide(Command::Wait(Cmd::TakeDefault {
                        wait_id: stops[0].id.clone()
                    }))
                    .is_err()
            );
        }

        // PARKED-RETRY-01: cancelling a parked run (or moving its card back to Plan) closes its stop, so the owner's inbox
        // keeps no stop of a finished run; and a stop left open on a run that already finished, when acted on, only
        // closes and never queues the run's step again.
        #[test]
        fn a_cancelled_run_keeps_no_open_stop() {
            let (mut world, run_id) = world(&[Flag::WaitsStops]);
            for _ in 0..12 {
                if world.run(&run_id).status() == Some(crate::entities::run::RunStatus::Parked) {
                    break;
                }
                refuse(&mut world, &run_id);
            }
            assert_eq!(open_stops(&world).len(), 1);
            world
                .decide(Command::Operator(crate::command::operator::Cmd::Cancel {
                    run_id: run_id.clone(),
                }))
                .unwrap();
            assert!(open_stops(&world).is_empty(), "the cancel closed the stop");
            assert!(world.run(&run_id).is_terminal());
        }

        // PARKED-RETRY-01: a stop journaled open on a run that had already finished (before cancels closed them),
        // when the owner acts on it, only closes and never queues the finished run's step again.
        #[test]
        fn an_old_stop_on_a_finished_run_never_resumes_it() {
            let (mut world, run_id) = world(&[Flag::WaitsStops]);
            for _ in 0..12 {
                if world.run(&run_id).status() == Some(crate::entities::run::RunStatus::Parked) {
                    break;
                }
                refuse(&mut world, &run_id);
            }
            let wait_id = open_stops(&world)[0].id.clone();
            let mut run = crate::pipeline::Row::of_run(&world.run(&run_id));
            run.set("status", json!("cancelled"));
            let mut out = Vec::new();
            run.put(&mut out);
            world.apply(&out);
            let queued_before = world.view.queued_steps().len();
            world
                .decide(Command::Wait(Cmd::Act {
                    wait_id,
                    action: "retry".into(),
                    by: "owner".into(),
                }))
                .ok();
            assert_eq!(
                world.view.queued_steps().len(),
                queued_before,
                "nothing of the finished run was queued"
            );
            assert_eq!(
                world.run(&run_id).status(),
                Some(crate::entities::run::RunStatus::Cancelled)
            );
        }

        // A default may never repeat a merge or a deploy, and a landing default needs the card's merge permission.
        #[test]
        fn a_default_never_publishes_without_permission() {
            use crate::recovery::ladders::Remedy;
            let run = json!({"terminal_permissions": {"merge": false, "deploy": false}});
            let implement = json!({"stage": "implement"});
            assert!(default_allowed(&run, &implement, Remedy::OtherProvider).is_ok());
            assert!(default_allowed(&run, &json!({"stage": "merge"}), Remedy::OtherProvider).is_err());
            assert!(default_allowed(&run, &json!({"stage": "deploy"}), Remedy::RepairTurn).is_err());
            assert!(
                default_allowed(
                    &run,
                    &json!({"stage": "implement", "environment": "staging"}),
                    Remedy::RepairTurn
                )
                .is_err()
            );
            assert!(default_allowed(&run, &implement, Remedy::LandingIteration).is_err());
            let may_merge = json!({"terminal_permissions": {"merge": true}});
            assert!(default_allowed(&may_merge, &implement, Remedy::LandingIteration).is_ok());
        }
    }
}
