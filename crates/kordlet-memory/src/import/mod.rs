//! Import modules.

pub mod archive;
pub mod history;
pub mod knowledge;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(knowledge::projection());
    all.extend(history::projection());
    all.extend(archive::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(knowledge::async_projection());
    all.extend(history::async_projection());
    all.extend(archive::async_projection());
    all
}
