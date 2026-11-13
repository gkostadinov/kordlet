//! Gates (flag `ParallelGates`, handback class degrade): gate steps are v1 test and review jobs already, so a test and
//! a review in flight together reach v1 as two jobs of the run, which v1 tolerates and finishes one by one after a
//! handback. A card held by the duplicate check (`lane: held`) reaches v1 as a backlog card, where the owner starts or
//! discards it as before.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};
use serde_json::{Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `gates` family of state.
pub struct Map;

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::ParallelGates
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = view;
        let held = |v: &Value| v.get("lane").and_then(Value::as_str) == Some("held");
        if held(doc) {
            doc["lane"] = json!("backlog");
        }
        if let Some(data) = doc.get_mut("data")
            && held(data)
        {
            data["lane"] = json!("backlog");
        }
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
    use super::*;

    #[test]
    fn gate_jobs_pass_through_and_a_held_card_is_a_backlog_card() {
        let view = kordlet_domain::view::MemView::new();
        let mut job = json!({"id": "s2", "stage": "review", "status": "running", "data": {"stage": "review"}});
        let before = job.clone();
        Map.to_v1(&view, &mut job);
        assert_eq!(job, before);
        let mut card = json!({"id": "card-1", "lane": "held", "data": {"lane": "held"}});
        Map.to_v1(&view, &mut card);
        assert_eq!(
            (card["lane"].as_str(), card["data"]["lane"].as_str()),
            (Some("backlog"), Some("backlog"))
        );
    }
}
