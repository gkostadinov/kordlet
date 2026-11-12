//! Follow-up messages and answers. Not built yet: P1-09 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::command::run::ActionContext;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `message` (`controller.py:2754-2920`).
pub fn message(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    body: &Map<String, Value>,
    context: &ActionContext,
) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, body, context);
    todo!("P1-09: answers::message")
}

/// v1 `_answer_message` (`controller.py:2647-2669`): post the answer of an `answer` step.
pub fn answer_message(
    ctx: &mut Ctx<'_>,
    run: &Run,
    step: &Step,
    text: &str,
    status: &str,
    source: &str,
) -> Vec<NewEvent> {
    let _ = (ctx, run, step, text, status, source);
    todo!("P1-09: answers::answer_message")
}

/// v1 `_settle_unavailable_answers` (`controller.py:2726-2752`).
pub fn settle_unavailable(ctx: &mut Ctx<'_>, only_step: Option<&str>) -> Vec<NewEvent> {
    let _ = (ctx, only_step);
    todo!("P1-09: answers::settle_unavailable")
}
