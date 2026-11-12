//! Owner reconciliation of a publication. Not built yet: P1-07 fills the body.

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// v1 `publication.reconcile` (`swarmhub/publication.py:30-118`).
pub fn reconcile(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, body);
    todo!("P1-07: publication::reconcile::reconcile")
}
