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
    let _ = (view, applied, now, flags, config);
    Vec::new()
}
