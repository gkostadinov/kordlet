//! Brainstorm drafts. Not built yet: P1-09 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::command::run::ActionContext;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;

/// `Brainstorms.create`.
pub fn create(ctx: &mut Ctx<'_>, body: &Map<String, Value>, context: &ActionContext) -> Result<Decision, Rejection> {
    let _ = (ctx, body, context);
    todo!("P1-09: brainstorm::create")
}

/// `Brainstorms.update`.
pub fn update(ctx: &mut Ctx<'_>, draft_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, body);
    todo!("P1-09: brainstorm::update")
}

/// `Brainstorms.message`.
pub fn message(ctx: &mut Ctx<'_>, draft_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, body);
    todo!("P1-09: brainstorm::message")
}

/// `Brainstorms.commit`.
pub fn commit(
    ctx: &mut Ctx<'_>,
    draft_id: &str,
    body: &Map<String, Value>,
    context: &ActionContext,
) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, body, context);
    todo!("P1-09: brainstorm::commit")
}

/// `Brainstorms.retry`.
pub fn retry(
    ctx: &mut Ctx<'_>,
    draft_id: &str,
    body: &Map<String, Value>,
    context: &ActionContext,
) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, body, context);
    todo!("P1-09: brainstorm::retry")
}

/// `Brainstorms.delete`.
pub fn delete(ctx: &mut Ctx<'_>, draft_id: &str, context: &ActionContext) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, context);
    todo!("P1-09: brainstorm::delete")
}

/// `Brainstorms.restore`.
pub fn restore(ctx: &mut Ctx<'_>, draft_id: &str, context: &ActionContext) -> Result<Decision, Rejection> {
    let _ = (ctx, draft_id, context);
    todo!("P1-09: brainstorm::restore")
}

/// `Brainstorms.complete`: a brainstorm round finished (called by `pipeline::advance`).
pub fn complete(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let _ = (ctx, run, step);
    todo!("P1-09: brainstorm::complete")
}

/// `Brainstorms.failure`: a brainstorm round failed or its wait expired.
pub fn failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let _ = (ctx, run, step);
    todo!("P1-09: brainstorm::failure")
}
