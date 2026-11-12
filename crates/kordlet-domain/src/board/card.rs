//! Card create and update. Not built yet: P1-06 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `Board.create_card` (`swarmhub/board.py:458-532`).
pub fn create(
    ctx: &mut Ctx<'_>,
    body: &Map<String, Value>,
    actor: &str,
    terminal_permissions: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    let _ = (ctx, body, actor, terminal_permissions);
    todo!("P1-06: board::card::create")
}

/// v1 `Board.update_card` (`swarmhub/board.py:534-573`).
pub fn update(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, card_id, body);
    todo!("P1-06: board::card::update")
}
