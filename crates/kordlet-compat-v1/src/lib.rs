//! v1 importer, tailer, result classifier, the /api/v1 facade, the v1 mirror, handback and flip.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod api;
pub mod bridge;
pub mod classify;
pub mod config_v1;
pub mod dto;
pub mod flip;
pub mod handback;
pub mod import;
pub mod manifest;
pub mod mirror;
pub mod mirror_map;
pub mod render;
pub mod shadow;
pub mod tail;
pub mod tokens;

/// Registration point: every projection this crate contributes, collected from its modules.
pub fn projections() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(manifest::projection());
    all.extend(tail::projection());
    all.extend(classify::projection());
    all.extend(shadow::projection());
    all.extend(config_v1::projection());
    all.extend(tokens::projection());
    all.extend(mirror::projection());
    all.extend(handback::projection());
    all.extend(flip::projection());
    all.extend(bridge::projection());
    all.extend(import::projection());
    all.extend(dto::projection());
    all.extend(render::projection());
    all.extend(api::projection());
    all.extend(mirror_map::projection());
    all
}

/// Registration point: every projection with its own database this crate contributes.
pub fn async_projections() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(manifest::async_projection());
    all.extend(tail::async_projection());
    all.extend(classify::async_projection());
    all.extend(shadow::async_projection());
    all.extend(config_v1::async_projection());
    all.extend(tokens::async_projection());
    all.extend(mirror::async_projection());
    all.extend(handback::async_projection());
    all.extend(flip::async_projection());
    all.extend(bridge::async_projection());
    all.extend(import::async_projection());
    all.extend(dto::async_projection());
    all.extend(render::async_projection());
    all.extend(api::async_projection());
    all.extend(mirror_map::async_projection());
    all
}

/// Registration point: the factory of every service module of this crate.
pub fn services() -> Vec<kordlet_controller::ServiceFactory> {
    vec![
        tail::service,
        shadow::service,
        mirror::service,
        handback::service,
        flip::service,
        bridge::service,
        manifest::service,
        classify::service,
        config_v1::service,
        tokens::service,
    ]
}

/// Registration point: the v1 facade routes.
pub fn routes() -> axum::Router<kordlet_api::state::AppState> {
    api::routes()
}
