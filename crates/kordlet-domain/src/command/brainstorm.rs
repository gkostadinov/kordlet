//! Command family `brainstorm`: brainstorm drafts (`swarmhub/brainstorm.py`, routes at `server.py:423-486`).

use serde_json::{Map, Value};

use crate::command::run::ActionContext;
use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `brainstorm` family. `context` is the route's `context()` (`server.py:429-432`).
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/brainstorms`.
    Create {
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// `POST /api/v1/brainstorms/<id>`. `context` names the caller: only the owner turns `pr_auto_merge` on.
    Update {
        draft_id: String,
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// `POST /api/v1/brainstorms/<id>/messages`.
    Message { draft_id: String, body: Map<String, Value> },
    /// `POST /api/v1/brainstorms/<id>/attachments` (owner only): records a file whose bytes the facade stored.
    Attach {
        draft_id: String,
        facts: Map<String, Value>,
    },
    /// `POST /api/v1/brainstorms/<id>/commit` (owner only).
    Commit {
        draft_id: String,
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// `POST /api/v1/brainstorms/<id>/retry` (owner only).
    Retry {
        draft_id: String,
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// `POST /api/v1/brainstorms/<id>/delete` (owner only).
    Delete { draft_id: String, context: ActionContext },
    /// `POST /api/v1/brainstorms/<id>/restore` (owner only).
    Restore { draft_id: String, context: ActionContext },
    /// `POST /api/v1/brainstorms/<id>/idea` (owner only, IDEAS-01): an action on the draft's idea or its settings.
    Idea {
        draft_id: String,
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// From `command::card::react` (IDEAS-01): the owner decided (or let expire) a requested `pr_auto_merge`.
    IdeaAutoMergeDecided { approval_id: String },
}

/// Replies of the `brainstorm` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    use crate::brainstorm as b;
    match cmd {
        Cmd::Create { body, context } => b::create(ctx, &body, &context),
        Cmd::Update {
            draft_id,
            body,
            context,
        } => b::update_as(&crate::evidence_q::Live, ctx, &draft_id, &body, &context),
        Cmd::Message { draft_id, body } => b::message(ctx, &draft_id, &body),
        Cmd::Attach { draft_id, facts } => b::attach(ctx, &draft_id, &facts),
        Cmd::Commit {
            draft_id,
            body,
            context,
        } => b::commit(ctx, &draft_id, &body, &context),
        Cmd::Retry {
            draft_id,
            body,
            context,
        } => b::retry(ctx, &draft_id, &body, &context),
        Cmd::Delete { draft_id, context } => b::delete(ctx, &draft_id, &context),
        Cmd::Restore { draft_id, context } => b::restore(ctx, &draft_id, &context),
        Cmd::Idea {
            draft_id,
            body,
            context,
        } => b::idea(ctx, &draft_id, &body, &context),
        Cmd::IdeaAutoMergeDecided { approval_id } => b::pr_auto_merge_decided(ctx, &approval_id),
    }
}
