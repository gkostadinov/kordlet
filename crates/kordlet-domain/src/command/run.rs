//! Command family `run`. Not built yet.

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;
use kordlet_types::events::run::RunEvent;
use kordlet_types::events::step::StepEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};

/// Commands of the `run` family.
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd;

/// Replies of the `run` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let _ = (ctx, cmd);
    Err(Rejection::BadRequest("not built".to_string()))
}

/// Registration point: folds one event of the `StepEvent` family into an entity document.
pub(crate) fn apply_step(doc: &mut EntityDoc, event: &StepEvent) {
    let _ = doc;
    match *event {}
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react_step(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: folds one event of the `RunEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &RunEvent) {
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
