//! Fs modules.

pub mod index;
pub mod layout;
pub mod locks;
pub mod messages;
pub mod registry;
pub mod resources;
pub mod tasks;

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(layout::projection());
    all.extend(locks::projection());
    all.extend(registry::projection());
    all.extend(tasks::projection());
    all.extend(messages::projection());
    all.extend(resources::projection());
    all.extend(index::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(layout::async_projection());
    all.extend(locks::async_projection());
    all.extend(registry::async_projection());
    all.extend(tasks::async_projection());
    all.extend(messages::async_projection());
    all.extend(resources::async_projection());
    all.extend(index::async_projection());
    all
}
