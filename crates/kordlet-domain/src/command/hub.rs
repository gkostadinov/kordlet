//! Command family `hub`. Not built yet.

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;
use kordlet_types::IndexSpec;
use kordlet_types::events::hub::HubEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};

/// Commands of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `hub` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}

/// Registration point: folds one event of the `HubEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &HubEvent) {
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
