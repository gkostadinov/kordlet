//! Card dependencies. Not built yet: P1-06 fills the body.

use kordlet_types::NewEvent;

use crate::engine::Ctx;
use crate::entities::card::Card;
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `Board._prepare_dependencies` (`swarmhub/board.py:98-176`), called by `submit` for a lane run's planner.
pub fn prepare(ctx: &mut Ctx<'_>, card: &Card, run: &Run, planner: &Step) -> Vec<NewEvent> {
    let _ = (ctx, card, run, planner);
    todo!("P1-06: board::deps::prepare")
}
