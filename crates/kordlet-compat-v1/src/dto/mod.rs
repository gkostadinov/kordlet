//! Dto modules.

pub mod board;
pub mod owner;
pub mod worker;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(worker::projection());
    all.extend(owner::projection());
    all.extend(board::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(worker::async_projection());
    all.extend(owner::async_projection());
    all.extend(board::async_projection());
    all
}
