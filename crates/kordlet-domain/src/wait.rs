//! Waits and stop actions: command family `wait`. Not built yet.

use kordlet_types::events::wait::WaitEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// Commands of the `wait` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `wait` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}

/// Registration point: folds one event of the `WaitEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &WaitEvent) {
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
