//! Execution defaults and per-node permission profiles. Not built yet: P1-10 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// `execution_settings.set_defaults`.
pub fn set_defaults(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: exec_settings::set_defaults")
}

/// `execution_settings.set_node_profile`.
pub fn set_node_profile(ctx: &mut Ctx<'_>, node_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, node_id, body);
    todo!("P1-10: exec_settings::set_node_profile")
}
