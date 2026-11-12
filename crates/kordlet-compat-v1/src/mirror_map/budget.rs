//! Budget. Not built yet.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `budget` family of state.
pub struct Map;

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::ActiveTimeBudget
    }

    fn to_v1(&self, view: &dyn View, doc: &mut serde_json::Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        let _ = ctx;
        Vec::new()
    }
}

/// Registration point: this mapping.
pub fn map() -> Box<dyn MirrorMap> {
    Box::new(Map)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
