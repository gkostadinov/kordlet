//! Command family `project`: project setup (`swarmhub/projects.py`, routes at `server.py:352-366, 487-517`).

use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `project` family. Every one is owner only.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/projects`.
    Create { body: Map<String, Value> },
    /// `POST /api/v1/projects/preview`: answers without writing.
    Preview { body: Map<String, Value> },
    /// `POST /api/v1/projects/import`.
    Import { body: Map<String, Value> },
    /// `POST /api/v1/projects/<id>`.
    Update {
        project_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/projects/<id>/delete`.
    Archive { project_id: String },
    /// `POST /api/v1/projects/<id>/restore`.
    Restore { project_id: String },
    /// `POST /api/v1/projects/<id>/directories`.
    AddHistoryBinding {
        project_id: String,
        body: Map<String, Value>,
    },
}

/// Replies of the `project` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    use crate::projects as p;
    match cmd {
        Cmd::Create { body } => p::create(ctx, &body),
        Cmd::Preview { body } => p::preview(ctx, &body),
        Cmd::Import { body } => p::import_catalog(ctx, &body),
        Cmd::Update { project_id, body } => p::update(ctx, &project_id, &body),
        Cmd::Archive { project_id } => p::archive(ctx, &project_id),
        Cmd::Restore { project_id } => p::restore(ctx, &project_id),
        Cmd::AddHistoryBinding { project_id, body } => p::add_history_binding(ctx, &project_id, &body),
    }
}
