//! Session-history import linkage. Not built yet: P1-10 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// `session_history.record_paths` (`swarmhub/session_history.py:102-138`): the history paths a worker reports on
/// register and heartbeat. Rejects as v1 raises: 400 for malformed observations, 403 for a revoked node.
pub fn record_paths(ctx: &mut Ctx<'_>, worker_id: &str, paths: &Value) -> Result<Vec<NewEvent>, Rejection> {
    let _ = (ctx, worker_id, paths);
    todo!("P1-10: session_history::record_paths")
}

/// The pure part of one history import (`swarmhub/session_history.py:194-263`, `Importer._import`): the runs, jobs,
/// messages and settings one parsed session creates. The history poller (P1-20) reads the files and submits each
/// parsed session as `command::system::Cmd::ImportHistory`.
pub fn import(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: session_history::import")
}
