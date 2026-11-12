//! HTTP API, server-sent events, authentication, embedded web assets and the MCP server.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod assets;
pub mod auth;
pub mod errors;
pub mod headers;
pub mod mcp;
pub mod server;
pub mod state;
pub mod v2;

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(server::projection());
    all.extend(state::projection());
    all.extend(headers::projection());
    all.extend(errors::projection());
    all.extend(assets::projection());
    all.extend(auth::projection());
    all.extend(v2::projection());
    all.extend(mcp::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(server::async_projection());
    all.extend(state::async_projection());
    all.extend(headers::async_projection());
    all.extend(errors::async_projection());
    all.extend(assets::async_projection());
    all.extend(auth::async_projection());
    all.extend(v2::async_projection());
    all.extend(mcp::async_projection());
    all
}

/// Registration point: every route of the HTTP API.
pub fn routes() -> axum::Router<state::AppState> {
    server::routes()
}
