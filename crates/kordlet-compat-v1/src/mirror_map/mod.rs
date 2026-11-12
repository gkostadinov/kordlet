//! Mirror map modules.

pub mod budget;
pub mod gates;
pub mod landing;
pub mod link;
pub mod quota;
pub mod waits;

/// Registration point: every mirror mapping, in a fixed order.
pub fn maps() -> Vec<Box<dyn crate::mirror::MirrorMap>> {
    vec![
        waits::map(),
        landing::map(),
        gates::map(),
        quota::map(),
        link::map(),
        budget::map(),
    ]
}

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(waits::projection());
    all.extend(landing::projection());
    all.extend(gates::projection());
    all.extend(quota::projection());
    all.extend(link::projection());
    all.extend(budget::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(waits::async_projection());
    all.extend(landing::async_projection());
    all.extend(gates::async_projection());
    all.extend(quota::async_projection());
    all.extend(link::async_projection());
    all.extend(budget::async_projection());
    all
}
