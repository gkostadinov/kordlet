//! Lease expiry and the rest of v1's recovery pass. Not built yet: P1-02 fills the body.

use kordlet_types::NewEvent;

use crate::engine::Ctx;

/// v1 `_recover` (`controller.py:895-989`): brainstorm wait expiry, lease expiry with fencing, publication
/// deadlines, the recovery queue, CI recovery, deferred recoveries and unavailable answers.
pub fn recover(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let _ = ctx;
    todo!("P1-02: expiry::recover")
}
