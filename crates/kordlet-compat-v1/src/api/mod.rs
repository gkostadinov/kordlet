//! Api modules.

pub mod ask;
pub mod auth;
pub mod board;
pub mod brainstorms;
pub mod control;
pub mod live;
pub mod nodes;
pub mod projects;
pub mod runs;
pub mod stream;
pub mod transcript;
pub mod worker;

/// Registration point: merges the routes of every v1 route module.
pub fn routes() -> axum::Router<kordlet_api::state::AppState> {
    axum::Router::new()
        .merge(worker::routes())
        .merge(runs::routes())
        .merge(control::routes())
        .merge(nodes::routes())
        .merge(board::routes())
        .merge(projects::routes())
        .merge(brainstorms::routes())
        .merge(live::routes())
        .merge(stream::routes())
        .merge(transcript::routes())
        .merge(ask::routes())
        .merge(auth::routes())
}

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(worker::projection());
    all.extend(runs::projection());
    all.extend(control::projection());
    all.extend(nodes::projection());
    all.extend(board::projection());
    all.extend(projects::projection());
    all.extend(brainstorms::projection());
    all.extend(live::projection());
    all.extend(stream::projection());
    all.extend(transcript::projection());
    all.extend(ask::projection());
    all.extend(auth::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(worker::async_projection());
    all.extend(runs::async_projection());
    all.extend(control::async_projection());
    all.extend(nodes::async_projection());
    all.extend(board::async_projection());
    all.extend(projects::async_projection());
    all.extend(brainstorms::async_projection());
    all.extend(live::async_projection());
    all.extend(stream::async_projection());
    all.extend(transcript::async_projection());
    all.extend(ask::async_projection());
    all.extend(auth::async_projection());
    all
}
