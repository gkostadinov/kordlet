//! Import modules.

pub mod artifacts;
pub mod auth;
pub mod board;
pub mod brainstorm;
pub mod events;
pub mod jobs;
pub mod nodes;
pub mod runs;
pub mod settings;
pub mod transcript;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(runs::projection());
    all.extend(jobs::projection());
    all.extend(events::projection());
    all.extend(board::projection());
    all.extend(brainstorm::projection());
    all.extend(auth::projection());
    all.extend(settings::projection());
    all.extend(artifacts::projection());
    all.extend(transcript::projection());
    all.extend(nodes::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(runs::async_projection());
    all.extend(jobs::async_projection());
    all.extend(events::async_projection());
    all.extend(board::async_projection());
    all.extend(brainstorm::async_projection());
    all.extend(auth::async_projection());
    all.extend(settings::async_projection());
    all.extend(artifacts::async_projection());
    all.extend(transcript::async_projection());
    all.extend(nodes::async_projection());
    all
}
