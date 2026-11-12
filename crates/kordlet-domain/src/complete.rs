//! Step completion and artifact metadata. Not built yet: P1-02 fills the bodies.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `complete` (`controller.py:1305-1475`): then `pipeline::advance` or `failure_routing::on_failure`.
pub fn complete(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02: complete::complete")
}

/// v1 `upload_artifact` (`controller.py:2933-2984`): the metadata row of an artifact whose bytes are stored.
pub fn upload_artifact(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, worker_id, body);
    todo!("P1-02: complete::upload_artifact")
}
