//! Decision modules.

pub mod ope;
pub mod recovery;
pub mod retrieval;
pub mod review;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(ope::projection());
    all.extend(recovery::projection());
    all.extend(review::projection());
    all.extend(retrieval::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(ope::async_projection());
    all.extend(recovery::async_projection());
    all.extend(review::async_projection());
    all.extend(retrieval::async_projection());
    all
}
