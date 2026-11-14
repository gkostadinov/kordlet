//! Gates (flag `ParallelGates`, handback class degrade): gate steps are v1 test and review jobs already, so a test and
//! a review in flight together reach v1 as two jobs of the run, which v1 tolerates and finishes one by one after a
//! handback. A card held by the duplicate check is `PlanDedupe`'s state and mapped by [`super::dedupe`].

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};
use serde_json::Value;

use crate::mirror::MirrorMap;

/// Mirror mapping for the `gates` family of state.
pub struct Map;

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::ParallelGates
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn gate_jobs_pass_through_and_a_held_card_is_left_to_the_dedupe_map() {
        let view = kordlet_domain::view::MemView::new();
        let mut job = json!({"id": "s2", "stage": "review", "status": "running", "data": {"stage": "review"}});
        let before = job.clone();
        Map.to_v1(&view, &mut job);
        assert_eq!(job, before);
        let mut card = json!({"id": "card-1", "data": {"lane": "held", "autopilot": true}});
        Map.to_v1(&view, &mut card);
        assert_eq!(card["data"]["lane"], "held");
        super::super::dedupe::Map.to_v1(&view, &mut card);
        assert_eq!(card["data"]["lane"], "backlog");
    }
}
