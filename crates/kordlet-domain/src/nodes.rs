//! Node enrollment. Not built yet: P1-10 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `enroll_node` (`swarmhub/management.py:76-150`).
pub fn enroll(ctx: &mut Ctx<'_>, body: &Map<String, Value>, actor: &str) -> Result<Decision, Rejection> {
    let _ = (ctx, body, actor);
    todo!("P1-10: nodes::enroll")
}

/// v1 `set_node`: enable, disable or revoke (a running node cannot be revoked, 130-132).
pub fn set(ctx: &mut Ctx<'_>, node_id: &str, body: &Map<String, Value>, actor: &str) -> Result<Decision, Rejection> {
    let _ = (ctx, node_id, body, actor);
    todo!("P1-10: nodes::set")
}

/// v1 `deregister_node`.
pub fn deregister(ctx: &mut Ctx<'_>, node_id: &str, actor: &str) -> Result<Decision, Rejection> {
    let _ = (ctx, node_id, actor);
    todo!("P1-10: nodes::deregister")
}
