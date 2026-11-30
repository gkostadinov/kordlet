//! Waits (flag `WaitsStops`, handback class degrade): a parked run reaches v1 as `blocked` with the wait's reason in
//! its summary, so v1's `retry` reopens it after a handback. Waits themselves are v2 documents outside v1's tables and
//! stay in the journal. A step a replan superseded (`recovery::wrapper`) reaches v1 as `cancelled`, which v1 never
//! waits on.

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
        let v1_status = |v: &serde_json::Value| match v.get("status").and_then(serde_json::Value::as_str) {
            Some("parked") => Some("blocked"),
            // Only a step (a row with a stage): an approval, too, can be `superseded`.
            Some("superseded") if v.get("stage").is_some() => Some("cancelled"),
            _ => None,
        };
        if let Some(status) = v1_status(doc) {
            doc["status"] = serde_json::json!(status);
        }
        if let Some(data) = doc.get_mut("data")
            && let Some(status) = v1_status(data)
        {
            data["status"] = serde_json::json!(status);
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

    // A step a replan superseded reaches v1 as cancelled, which v1's implement arm never waits on; another row that
    // is `superseded` (an approval) is left as it is.
    #[test]
    fn a_superseded_step_row_reaches_v1_as_cancelled() {
        let view = kordlet_domain::view::MemView::new();
        let mut row = json!({"id": "job-1", "status": "superseded", "stage": "implement",
            "data": {"id": "job-1", "status": "superseded", "stage": "implement"}});
        Map.to_v1(&view, &mut row);
        assert_eq!(row["status"], "cancelled");
        assert_eq!(row["data"]["status"], "cancelled");
        let mut approval = json!({"id": "approval-1", "status": "superseded", "data": {"status": "superseded"}});
        let before = approval.clone();
        Map.to_v1(&view, &mut approval);
        assert_eq!(approval, before);
    }
}
