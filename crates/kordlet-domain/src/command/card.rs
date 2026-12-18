//! Command family `card`: board cards and their Trash lifecycle (`swarmhub/board.py`, `task_management.py`).
//! The `card` event family is reserved and stays empty in parity mode.

use kordlet_types::events::card::CardEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// Commands of the `card` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/cards`. `actor` and `terminal_permissions` are v1's `_actor` and `_terminal_permissions`,
    /// injected from the role (`server.py:584-588`).
    Create {
        body: Map<String, Value>,
        actor: String,
        terminal_permissions: Map<String, Value>,
    },
    /// `POST /api/v1/cards/<id>`.
    Update { card_id: String, body: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/move`.
    Move { card_id: String, body: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/delete` (owner only).
    Delete { card_id: String, body: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/restore` (owner only).
    Restore { card_id: String, body: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/start-without-waiting` (owner only, not v1): the card stops waiting for a prerequisite
    /// that is in Trash or was cancelled (`board::deps::start_without_waiting`).
    StartWithoutWaiting { card_id: String, body: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/attachments` and `POST /api/v2/cards/<id>/attachments` (owner only): records a file
    /// whose bytes the facade checked and stored, pinned, on the card.
    Attach { card_id: String, facts: Map<String, Value> },
    /// `POST /api/v1/cards/<id>/attachments/<attachment>/pin` (owner only): `{pinned, idempotency_key}`.
    PinAttachment {
        card_id: String,
        attachment_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/cards/<id>/attachments/<attachment>/remove` (owner only): `{idempotency_key}`.
    RemoveAttachment {
        card_id: String,
        attachment_id: String,
        body: Map<String, Value>,
    },
    /// `WorkflowTemplates`: a template run's phase approval was decided or expired; the run records the verified
    /// approval and moves on, or fails at the phase (`workflow::engine::resume`). Submitted by [`react`].
    WorkflowResume { run_id: String },
    /// `WorkflowTemplates`: the owner accepts (or refuses) a `human` phase of a template run, named by its card or
    /// its run (`POST /api/v2/cards/<id>/accept`). `actor` is the authenticated submitter: the engine refuses a
    /// submission whose actor is another (`engine::decide`); only the owner decides.
    WorkflowAccept {
        card_id: Option<String>,
        run_id: Option<String>,
        phase: String,
        accepted: bool,
        actor: String,
    },
    /// `WorkflowTemplates`: the controller's custody service records a custody phase's progress (an approval
    /// requested, an effect sent, its receipt, or why it waits, blocks or failed: `workflow::engine::custody`).
    /// Submitted only as the actor `custody` (`engine::decide` refuses any other).
    WorkflowCustody {
        run_id: String,
        phase: String,
        update: Value,
    },
    /// COMPUTER-USE-REQUEST-01: sets what a card asks for (`{"level", "apps", "sites"}`), decided by
    /// `board::card::set_computer_use`. `by` is the authenticated submitter (the engine refuses a submission whose
    /// actor is another): `owner` puts it in force at once, anyone else (`brain:<name>`, `participant:<id>`) asks the
    /// owner's approval.
    SetComputerUse {
        card_id: String,
        request: Value,
        by: String,
    },
    /// COMPUTER-USE-REQUEST-01: a card's `computer_use_request` approval was decided or expired (submitted by [`react`]).
    ComputerUseDecided { approval_id: String },
    /// COMPUTER-USE-REQUEST-01: a `computer_use_app` approval was decided or expired (submitted by [`react`]).
    ComputerUseAppDecided { approval_id: String },
    /// COMPUTER-USE-REQUEST-01: what a session running `job_id` on `worker_id` declined because the card's request does
    /// not list it, `(kind, name)` with `kind` `app` or `site` (the worker route).
    NoteComputerUse {
        worker_id: String,
        job_id: String,
        notes: Vec<(String, String)>,
    },
    /// AGENT-KORDLET-01: a running card agent's message to another card's agent of the same project (the participant
    /// route of `kordlet-api`); agent data, never the owner's word.
    AgentMessage(crate::agent_messages::Send),
    /// AGENT-KORDLET-01: messages to a card's agents read or unread again (the participant and worker routes).
    AgentMessageRead(crate::agent_messages::MarkRead),
}

/// Replies of the `card` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Create {
            body,
            actor,
            terminal_permissions,
        } => crate::board::card::create(ctx, &body, &actor, &terminal_permissions),
        Cmd::Update { card_id, body } => crate::board::card::update(ctx, &card_id, &body),
        Cmd::Move { card_id, body } => crate::board::lanes::move_card(ctx, &card_id, &body),
        Cmd::Delete { card_id, body } => crate::board::trash::delete(ctx, &card_id, &body),
        Cmd::Restore { card_id, body } => crate::board::trash::restore(ctx, &card_id, &body),
        Cmd::StartWithoutWaiting { card_id, body } => crate::board::deps::start_without_waiting(ctx, &card_id, &body),
        Cmd::Attach { card_id, facts } => crate::board::card::attach(ctx, &card_id, &facts),
        Cmd::PinAttachment {
            card_id,
            attachment_id,
            body,
        } => crate::board::card::pin_attachment(ctx, &card_id, &attachment_id, &body),
        Cmd::RemoveAttachment {
            card_id,
            attachment_id,
            body,
        } => crate::board::card::remove_attachment(ctx, &card_id, &attachment_id, &body),
        Cmd::WorkflowResume { run_id } => crate::workflow::engine::resume(ctx, &run_id),
        Cmd::WorkflowAccept {
            card_id,
            run_id,
            phase,
            accepted,
            actor,
        } => {
            let run_id = crate::workflow::engine::run_of_target(ctx.view, card_id.as_deref(), run_id.as_deref())
                .ok_or(Rejection::NotFound)?;
            crate::workflow::engine::accept(ctx, &run_id, &phase, accepted, &actor)
        }
        Cmd::WorkflowCustody { run_id, phase, update } => {
            if !ctx.flags.on(kordlet_types::Flag::WorkflowTemplates) {
                return Err(Rejection::Conflict("Workflow templates are off".into()));
            }
            crate::workflow::engine::custody(ctx, &run_id, &phase, &update)
        }
        Cmd::SetComputerUse { card_id, request, by } => {
            crate::board::card::set_computer_use(ctx, &card_id, &request, &by)
        }
        Cmd::ComputerUseDecided { approval_id } => crate::board::card::computer_use_decided(ctx, &approval_id),
        Cmd::ComputerUseAppDecided { approval_id } => crate::board::card::computer_use_app_decided(ctx, &approval_id),
        Cmd::AgentMessage(send) => crate::agent_messages::send(ctx, &send),
        Cmd::AgentMessageRead(mark) => crate::agent_messages::mark_read(ctx, &mark),
        Cmd::NoteComputerUse {
            worker_id,
            job_id,
            notes,
        } => crate::board::card::note_computer_use(ctx, &worker_id, &job_id, &notes),
    }
}

/// Registration point: folds one event of the `CardEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &CardEvent) {
    let _ = doc;
    match *event {}
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (now, config);
    let decided = || {
        applied
            .iter()
            .filter(|e| e.kind == "approval.decided" || e.kind == "approval.expired")
            .filter_map(|e| e.payload.get("id").and_then(Value::as_str))
    };
    // COMPUTER-USE-REQUEST-01: a decided or expired computer-use approval settles the card's request or gives back
    // the steps held for an app, whatever the flags.
    let mut out: Vec<Submission> = Vec::new();
    for id in decided() {
        let kind = view
            .entity(crate::entities::approval::KIND, id)
            .and_then(|d| d.get("kind").and_then(Value::as_str).map(str::to_string));
        let cmd = match kind.as_deref() {
            Some(crate::board::card::COMPUTER_USE_REQUEST_APPROVAL) => {
                crate::engine::Command::Card(Cmd::ComputerUseDecided {
                    approval_id: id.to_string(),
                })
            }
            Some(crate::board::card::COMPUTER_USE_APP_APPROVAL) => {
                crate::engine::Command::Card(Cmd::ComputerUseAppDecided {
                    approval_id: id.to_string(),
                })
            }
            // IDEAS-01: a requested pull request auto-merge of an idea.
            Some(crate::ideas::PR_AUTO_MERGE_APPROVAL) => {
                crate::engine::Command::Brainstorm(crate::command::brainstorm::Cmd::IdeaAutoMergeDecided {
                    approval_id: id.to_string(),
                })
            }
            _ => continue,
        };
        out.push(Submission::new(cmd, crate::engine::Actor::new("system")));
    }
    // `WorkflowTemplates`: a decided or expired phase approval resumes its template run, once per run per batch.
    if !flags.on(kordlet_types::Flag::WorkflowTemplates) {
        return out;
    }
    let mut runs: Vec<String> = Vec::new();
    for id in decided() {
        if let Some(run_id) = crate::workflow::engine::runs_of_approval(view, id)
            && !runs.contains(&run_id)
        {
            runs.push(run_id);
        }
    }
    out.extend(runs.into_iter().map(|run_id| {
        Submission::new(
            crate::engine::Command::Card(Cmd::WorkflowResume { run_id }),
            crate::engine::Actor::new("system"),
        )
    }));
    out
}
