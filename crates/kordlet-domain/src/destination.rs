//! Destination updates. Not built yet: P1-08 fills the body.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `ci_recovery.start_destination_update` (`swarmhub/ci_recovery.py:349-495`), the owner's "bring up to date".
pub fn start_update(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, body);
    todo!("P1-08: destination::start_update")
}
