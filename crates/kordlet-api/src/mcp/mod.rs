//! Mcp modules.

pub mod card_agent;
pub mod participants;
pub mod server;
pub mod tools_v1;
pub mod tools_v2;

/// Registration point: merges the routes of every module in this directory.
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new()
        .merge(server::routes())
        .merge(tools_v1::routes())
        .merge(tools_v2::routes())
        .merge(participants::routes())
        .merge(card_agent::routes())
}

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(server::projection());
    all.extend(tools_v1::projection());
    all.extend(tools_v2::projection());
    all.extend(participants::projection());
    all.extend(card_agent::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(server::async_projection());
    all.extend(tools_v1::async_projection());
    all.extend(tools_v2::async_projection());
    all.extend(participants::async_projection());
    all.extend(card_agent::async_projection());
    all
}
