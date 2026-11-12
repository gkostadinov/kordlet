//! Failure routing. Not built yet: P1-03 fills the body.

use kordlet_types::NewEvent;

use crate::engine::Ctx;
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `_failure` (`controller.py:2033-2123`).
pub fn on_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let _ = (ctx, run, step);
    todo!("P1-03: failure_routing::on_failure")
}
