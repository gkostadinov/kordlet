//! Projects. Not built yet: P1-10 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// `projects.initialize` (`swarmhub/projects.py:339-371`), called by `command::system::Cmd::Started`: the writes v1
/// makes when it rehydrates the owner-managed definitions, the catalog and the history bindings (the defaults it
/// stores back, the cleaned bindings, the node grants). Rejects as v1 raises: 400 with "Managed project ID conflicts
/// with operator configuration" or "Catalog project ID conflicts with operator configuration". The effective
/// policies themselves are not copied anywhere: `config::effective_project` reads them from the same settings.
pub fn initialize(ctx: &mut Ctx<'_>) -> Result<Vec<NewEvent>, Rejection> {
    let _ = ctx;
    todo!("P1-10: projects::initialize")
}

/// `projects.create` (`swarmhub/projects.py:577-842`).
pub fn create(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: projects::create")
}

/// `projects.preview`: answers without writing.
pub fn preview(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: projects::preview")
}

/// `projects.import_catalog`.
pub fn import_catalog(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-10: projects::import_catalog")
}

/// `projects.update`.
pub fn update(ctx: &mut Ctx<'_>, project_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, project_id, body);
    todo!("P1-10: projects::update")
}

/// `projects.archive`.
pub fn archive(ctx: &mut Ctx<'_>, project_id: &str) -> Result<Decision, Rejection> {
    let _ = (ctx, project_id);
    todo!("P1-10: projects::archive")
}

/// `projects.restore`.
pub fn restore(ctx: &mut Ctx<'_>, project_id: &str) -> Result<Decision, Rejection> {
    let _ = (ctx, project_id);
    todo!("P1-10: projects::restore")
}

/// `projects.add_history_binding` with the route's checks (`server.py:352-366`).
pub fn add_history_binding(
    ctx: &mut Ctx<'_>,
    project_id: &str,
    body: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    let _ = (ctx, project_id, body);
    todo!("P1-10: projects::add_history_binding")
}

/// `projects.record_worker_status` (`swarmhub/projects.py:686-706`): the worker's project enrollment report, on
/// register and heartbeat. Rejects as v1 raises: 400 for a malformed report, 403 for a revoked node.
pub fn record_worker_status(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    enrollment: &Value,
) -> Result<Vec<NewEvent>, Rejection> {
    let _ = (ctx, worker_id, enrollment);
    todo!("P1-10: projects::record_worker_status")
}
