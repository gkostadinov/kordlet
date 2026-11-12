//! The v1 mirror: a projection that writes the v1 database a handback starts Python on.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};

/// How one family of v2 state appears in the v1 mirror and what a handback does about it.
pub trait MirrorMap: Send + Sync {
    /// The flag whose behaviour this mapping translates.
    fn flag(&self) -> Flag;
    /// Rewrites a v1 document for the mirror.
    fn to_v1(&self, view: &dyn View, doc: &mut serde_json::Value);
    /// The events that make v2-only state safe at handback.
    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent>;
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}
