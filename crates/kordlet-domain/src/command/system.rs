//! Command family `system`. Not built yet.

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;
use kordlet_types::IndexSpec;
use kordlet_types::events::system::SystemEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};

/// Commands of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}

/// Registration point: folds one event of the `SystemEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SystemEvent) {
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

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
