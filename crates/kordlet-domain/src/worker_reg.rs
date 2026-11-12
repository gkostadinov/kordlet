//! Worker registration. Not built yet: P1-02 fills the body.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `register_worker` (`controller.py:385-444`), including the reconciliation of fenced jobs at 438-443.
pub fn register(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02: worker_reg::register")
}
