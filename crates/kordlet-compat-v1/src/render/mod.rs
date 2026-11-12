//! Render modules.

pub mod card;
pub mod job;
pub mod live;
pub mod run;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(job::projection());
    all.extend(run::projection());
    all.extend(card::projection());
    all.extend(live::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(job::async_projection());
    all.extend(run::async_projection());
    all.extend(card::async_projection());
    all.extend(live::async_projection());
    all
}
