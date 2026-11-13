//! Waits (flag `WaitsStops`, handback class degrade): a parked run reaches v1 as `blocked` with the wait's reason in
//! its summary, so v1's `retry` reopens it after a handback. Waits themselves are v2 documents outside v1's tables and
//! stay in the journal.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `waits` family of state.
pub struct Map;

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::WaitsStops
    }

    fn to_v1(&self, view: &dyn View, doc: &mut serde_json::Value) {
        let _ = view;
        let parked = |v: &serde_json::Value| v.get("status").and_then(serde_json::Value::as_str) == Some("parked");
        if parked(doc) {
            doc["status"] = serde_json::json!("blocked");
        }
        if let Some(data) = doc.get_mut("data")
            && parked(data)
        {
            data["status"] = serde_json::json!("blocked");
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_parked_run_row_reaches_v1_as_blocked_and_others_are_untouched() {
        let view = kordlet_domain::view::MemView::new();
        let mut row = json!({"id": "run-1", "status": "parked", "data": {"id": "run-1", "status": "parked"}});
        Map.to_v1(&view, &mut row);
        assert_eq!(row["status"], "blocked");
        assert_eq!(row["data"]["status"], "blocked");
        let mut other = json!({"id": "run-2", "status": "implementing", "data": {"status": "implementing"}});
        let before = other.clone();
        Map.to_v1(&view, &mut other);
        assert_eq!(other, before);
    }
}
