//! Trash: task deletion and restoration. Not built yet: P1-06 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `TaskManager.delete` (`swarmhub/task_management.py`).
pub fn delete(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, card_id, body);
    todo!("P1-06: board::trash::delete")
}

/// v1 `TaskManager.restore` (`swarmhub/task_management.py`).
pub fn restore(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, card_id, body);
    todo!("P1-06: board::trash::restore")
}
