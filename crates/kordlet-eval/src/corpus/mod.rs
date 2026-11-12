//! Corpus modules.

pub mod admit;
pub mod oracle;
pub mod split;
pub mod v1;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(admit::projection());
    all.extend(oracle::projection());
    all.extend(split::projection());
    all.extend(v1::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(admit::async_projection());
    all.extend(oracle::async_projection());
    all.extend(split::async_projection());
    all.extend(v1::async_projection());
    all
}
