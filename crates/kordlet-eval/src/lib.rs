//! eval.db: corpus, replay, scorers, statistics, gate, canary, monitors, archive, miner and improver.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod archive;
pub mod audit;
pub mod budget;
pub mod cache;
pub mod canary;
pub mod corpus;
pub mod decision;
pub mod gate;
pub mod improver;
pub mod isolation;
pub mod kit_channel;
pub mod ledger;
pub mod mine;
pub mod model_calls;
pub mod modes;
pub mod monitor;
pub mod mutate;
pub mod replay;
pub mod role;
pub mod rollback;
pub mod score;
pub mod stats;
pub mod store;
pub mod tracefs;
pub mod views;

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(role::projection());
    all.extend(store::projection());
    all.extend(views::projection());
    all.extend(tracefs::projection());
    all.extend(isolation::projection());
    all.extend(kit_channel::projection());
    all.extend(score::projection());
    all.extend(stats::projection());
    all.extend(gate::projection());
    all.extend(ledger::projection());
    all.extend(canary::projection());
    all.extend(monitor::projection());
    all.extend(rollback::projection());
    all.extend(audit::projection());
    all.extend(archive::projection());
    all.extend(mutate::projection());
    all.extend(mine::projection());
    all.extend(improver::projection());
    all.extend(model_calls::projection());
    all.extend(budget::projection());
    all.extend(cache::projection());
    all.extend(modes::projection());
    all.extend(corpus::projection());
    all.extend(replay::projection());
    all.extend(decision::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(role::async_projection());
    all.extend(store::async_projection());
    all.extend(views::async_projection());
    all.extend(tracefs::async_projection());
    all.extend(isolation::async_projection());
    all.extend(kit_channel::async_projection());
    all.extend(score::async_projection());
    all.extend(stats::async_projection());
    all.extend(gate::async_projection());
    all.extend(ledger::async_projection());
    all.extend(canary::async_projection());
    all.extend(monitor::async_projection());
    all.extend(rollback::async_projection());
    all.extend(audit::async_projection());
    all.extend(archive::async_projection());
    all.extend(mutate::async_projection());
    all.extend(mine::async_projection());
    all.extend(improver::async_projection());
    all.extend(model_calls::async_projection());
    all.extend(budget::async_projection());
    all.extend(cache::async_projection());
    all.extend(modes::async_projection());
    all.extend(corpus::async_projection());
    all.extend(replay::async_projection());
    all.extend(decision::async_projection());
    all
}
