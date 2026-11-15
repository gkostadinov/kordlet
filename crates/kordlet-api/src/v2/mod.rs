//! V2 modules.

pub mod accounts;
pub mod approvals;
pub mod archive;
pub mod ask;
pub mod campaigns;
pub mod cards;
pub mod hub;
pub mod landing;
pub mod learning;
pub mod link;
pub mod machines;
pub mod memory;
pub mod push;
pub mod push_native;
pub mod release;
pub mod runs;
pub mod stops;
pub mod stream;
pub mod time;

/// Registration point: merges the routes of every module in this directory.
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new()
        .merge(ask::routes())
        .merge(stops::routes())
        .merge(time::routes())
        .merge(stream::routes())
        .merge(cards::routes())
        .merge(runs::routes())
        .merge(approvals::routes())
        .merge(landing::routes())
        .merge(accounts::routes())
        .merge(memory::routes())
        .merge(learning::routes())
        .merge(hub::routes())
        .merge(push::routes())
        .merge(push_native::routes())
        .merge(link::routes())
        .merge(release::routes())
        .merge(campaigns::routes())
        .merge(machines::routes())
        .merge(archive::routes())
}

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(ask::projection());
    all.extend(stops::projection());
    all.extend(time::projection());
    all.extend(stream::projection());
    all.extend(cards::projection());
    all.extend(runs::projection());
    all.extend(approvals::projection());
    all.extend(landing::projection());
    all.extend(accounts::projection());
    all.extend(memory::projection());
    all.extend(learning::projection());
    all.extend(hub::projection());
    all.extend(push::projection());
    all.extend(push_native::projection());
    all.extend(link::projection());
    all.extend(release::projection());
    all.extend(campaigns::projection());
    all.extend(machines::projection());
    all.extend(archive::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(ask::async_projection());
    all.extend(stops::async_projection());
    all.extend(time::async_projection());
    all.extend(stream::async_projection());
    all.extend(cards::async_projection());
    all.extend(runs::async_projection());
    all.extend(approvals::async_projection());
    all.extend(landing::async_projection());
    all.extend(accounts::async_projection());
    all.extend(memory::async_projection());
    all.extend(learning::async_projection());
    all.extend(hub::async_projection());
    all.extend(push::async_projection());
    all.extend(push_native::async_projection());
    all.extend(link::async_projection());
    all.extend(release::async_projection());
    all.extend(campaigns::async_projection());
    all.extend(machines::async_projection());
    all.extend(archive::async_projection());
    all
}
