//! memory.db: episodes, facts, procedures, atlas, as-of queries, context compiler, consolidation and imports.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod acl;
pub mod asof;
pub mod atlas;
pub mod compile;
pub mod consolidate;
pub mod continuity;
pub mod credit;
pub mod entities;
pub mod episodes;
pub mod evidence;
pub mod export;
pub mod facts;
pub mod import;
pub mod procedures;
pub mod retrieve;
pub mod schema;

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(schema::projection());
    all.extend(episodes::projection());
    all.extend(facts::projection());
    all.extend(evidence::projection());
    all.extend(asof::projection());
    all.extend(acl::projection());
    all.extend(procedures::projection());
    all.extend(entities::projection());
    all.extend(atlas::projection());
    all.extend(retrieve::projection());
    all.extend(compile::projection());
    all.extend(credit::projection());
    all.extend(export::projection());
    all.extend(continuity::projection());
    all.extend(consolidate::projection());
    all.extend(import::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(schema::async_projection());
    all.extend(episodes::async_projection());
    all.extend(facts::async_projection());
    all.extend(evidence::async_projection());
    all.extend(asof::async_projection());
    all.extend(acl::async_projection());
    all.extend(procedures::async_projection());
    all.extend(entities::async_projection());
    all.extend(atlas::async_projection());
    all.extend(retrieve::async_projection());
    all.extend(compile::async_projection());
    all.extend(credit::async_projection());
    all.extend(export::async_projection());
    all.extend(continuity::async_projection());
    all.extend(consolidate::async_projection());
    all.extend(import::async_projection());
    all
}
