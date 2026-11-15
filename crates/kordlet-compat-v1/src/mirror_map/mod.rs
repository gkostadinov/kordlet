//! Mirror map modules.

pub mod budget;
pub mod dedupe;
pub mod gates;
pub mod landing;
pub mod lead;
pub mod link;
pub mod quota;
pub mod routing;
pub mod templates;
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
        lead::map(),
        dedupe::map(),
        templates::map(),
        routing::map(),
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
    all.extend(lead::projection());
    all.extend(dedupe::projection());
    all.extend(templates::projection());
    all.extend(routing::projection());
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
    all.extend(lead::async_projection());
    all.extend(dedupe::async_projection());
    all.extend(templates::async_projection());
    all.extend(routing::async_projection());
    all
}
