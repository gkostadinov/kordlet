//! The board tick. Not built yet: P1-06 fills the body.

use crate::engine::{Ctx, Decision};

/// v1 `Board.tick` (`swarmhub/board.py:779-806`). A `Decision`, because the 30 s per-card throttle is a volatile
/// stamp in v2.
pub fn tick(ctx: &mut Ctx<'_>) -> Decision {
    let _ = ctx;
    todo!("P1-06: board::tick::tick")
}
