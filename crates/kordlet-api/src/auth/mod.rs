//! Auth modules.

pub mod identity;
pub mod passkey;
pub mod session;
pub mod throttle;
pub mod webauthn;

/// Registration point: merges the routes of every module in this directory.
pub fn routes() -> axum::Router<crate::state::AppState> {
    axum::Router::new().merge(passkey::routes()).merge(session::routes())
}

/// Registration point: collects the projections of every module in this directory.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    let mut all: Vec<Box<dyn kordlet_journal::Projection>> = Vec::new();
    all.extend(identity::projection());
    all.extend(passkey::projection());
    all.extend(webauthn::projection());
    all.extend(session::projection());
    all.extend(throttle::projection());
    all
}

/// Registration point: collects the projections with their own database of every module in this directory.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    let mut all: Vec<Box<dyn kordlet_journal::AsyncProjection>> = Vec::new();
    all.extend(identity::async_projection());
    all.extend(passkey::async_projection());
    all.extend(webauthn::async_projection());
    all.extend(session::async_projection());
    all.extend(throttle::async_projection());
    all
}
