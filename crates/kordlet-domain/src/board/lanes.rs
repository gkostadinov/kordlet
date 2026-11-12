//! Lane moves and lane advance. Not built yet: P1-06 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `Board.move_card` (`swarmhub/board.py:657-744`).
pub fn move_card(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, card_id, body);
    todo!("P1-06: board::lanes::move_card")
}

/// v1 `advance_lane` (`swarmhub/board.py:809-867`): `None` when the run is not a lane run or the stage is an
/// answer, so the standard pipeline goes on (v1 returns `False`).
pub fn advance_lane(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    let _ = (ctx, run, step);
    todo!("P1-06: board::lanes::advance_lane")
}
