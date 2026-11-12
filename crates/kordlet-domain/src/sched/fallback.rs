//! Harness fallback and rehoming. Not built yet: P1-05 fills the body.

use kordlet_types::NewEvent;

use crate::engine::Ctx;

/// v1 `_rehome_unserved_harness` (`controller.py:1026-1059`, 600 s), run by every tick.
pub fn rehome_unserved(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let _ = ctx;
    todo!("P1-05: sched::fallback::rehome_unserved")
}
