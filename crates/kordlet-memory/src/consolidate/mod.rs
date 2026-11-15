//! Consolidate modules (P6-03): extract, check, reconcile and decay, and [`run`], which drives them for one card.

pub mod check;
pub mod decay;
pub mod extract;
pub mod reconcile;
pub mod run;

pub use run::{CardInput, Model, Report, consolidate};

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(extract::projection());
    all.extend(check::projection());
    all.extend(reconcile::projection());
    all.extend(decay::projection());
    all.extend(run::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(extract::async_projection());
    all.extend(check::async_projection());
    all.extend(reconcile::async_projection());
    all.extend(decay::async_projection());
    all.extend(run::async_projection());
    all
}
