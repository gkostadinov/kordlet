//! Hub-v1 verb CLI, file backend, controller backend, mirror exporter and reverse sync.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod backend;
pub mod cli;
pub mod controller_backend;
pub mod fs;
pub mod mirror;
pub mod participants;
pub mod reverse_sync;
pub mod shim;
pub mod verbs;

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(cli::projection());
    all.extend(verbs::projection());
    all.extend(backend::projection());
    all.extend(controller_backend::projection());
    all.extend(mirror::projection());
    all.extend(reverse_sync::projection());
    all.extend(shim::projection());
    all.extend(participants::projection());
    all.extend(fs::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(cli::async_projection());
    all.extend(verbs::async_projection());
    all.extend(backend::async_projection());
    all.extend(controller_backend::async_projection());
    all.extend(mirror::async_projection());
    all.extend(reverse_sync::async_projection());
    all.extend(shim::async_projection());
    all.extend(participants::async_projection());
    all.extend(fs::async_projection());
    all
}
