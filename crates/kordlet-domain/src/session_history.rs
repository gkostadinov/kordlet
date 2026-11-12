//! Session-history import linkage. Not built yet: P1-10 fills the body.

use kordlet_types::NewEvent;
use serde_json::Value;

use crate::engine::Ctx;

/// `session_history.record_paths`: the history paths a worker reports on register and heartbeat.
pub fn record_paths(ctx: &mut Ctx<'_>, worker_id: &str, paths: &Value) -> Vec<NewEvent> {
    let _ = (ctx, worker_id, paths);
    todo!("P1-10: session_history::record_paths")
}
