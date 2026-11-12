//! Assembling the HTTP server from the route modules.

use axum::Router;

use crate::state::AppState;

/// Every route of the API: the v2 routes, MCP, authentication and the embedded assets.
pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(crate::v2::routes())
        .merge(crate::mcp::routes())
        .merge(crate::auth::routes())
        .merge(crate::assets::routes())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
