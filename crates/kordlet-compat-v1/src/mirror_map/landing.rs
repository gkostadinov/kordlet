//! Landing (flag `LandingTrain`, handback class degrade): a run in the landing train reaches v1 as `merging`, so v1
//! sees a verified run whose merge is under way. Entries are v2 documents outside v1's tables and stay in the
//! journal. The handback waits while an entry is in its critical section ([`in_flight`]): a push, pull request or
//! merge v1 would not know to finish. An entry outside it is safe to leave: after the handback v1's own merge step
//! lands the verified run.

use kordlet_domain::engine::Ctx;
use kordlet_domain::landing::LandingState;
use kordlet_domain::view::View;
use kordlet_types::{EntityDoc, Flag, NewEvent};
use serde_json::{Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `landing` family of state.
pub struct Map;

/// The entries in their critical section, by id. An entry of the controller-side form (it holds a v1 merge step,
/// `merge_step_id`) is not in flight for the handback: its push, pull request and merge are that v1 step's, which v1
/// finishes itself (a running step keeps its lease, a pull request waiting for checks keeps its poll).
pub fn in_flight(entries: &[EntityDoc]) -> Vec<String> {
    entries
        .iter()
        .filter(|d| {
            d.doc
                .get(kordlet_domain::command::landing::MERGE_STEP)
                .is_none_or(Value::is_null)
        })
        .filter(|d| {
            d.doc
                .get("state")
                .cloned()
                .and_then(|s| serde_json::from_value::<LandingState>(s).ok())
                .is_some_and(LandingState::is_critical)
        })
        .map(|d| d.id.clone())
        .collect()
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::LandingTrain
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = view;
        let landing = |v: &Value| v.get("status").and_then(Value::as_str) == Some("landing");
        if landing(doc) {
            doc["status"] = json!("merging");
        }
        if let Some(data) = doc.get_mut("data")
            && landing(data)
        {
            data["status"] = json!("merging");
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
    fn a_landing_run_reaches_v1_as_merging_and_critical_entries_hold_the_handback() {
        let view = kordlet_domain::view::MemView::new();
        let mut row = json!({"id": "run-1", "status": "landing", "data": {"id": "run-1", "status": "landing"}});
        Map.to_v1(&view, &mut row);
        assert_eq!(
            (row["status"].as_str(), row["data"]["status"].as_str()),
            (Some("merging"), Some("merging"))
        );
        let doc = |id: &str, state: &str| EntityDoc {
            kind: kordlet_domain::entities::landing::KIND,
            id: id.into(),
            rev: 1,
            status: Some(state.into()),
            doc: json!({"id": id, "state": state}),
        };
        let entries = [
            doc("land-1", "queued"),
            doc("land-2", "waiting_checks"),
            doc("land-3", "landed"),
            doc("land-4", "parked"),
        ];
        assert_eq!(in_flight(&entries), ["land-2"]);
        // A controller-side entry holds a v1 merge step that v1 finishes itself: it holds no handback.
        let mut held = doc("land-5", "pushing");
        held.doc["merge_step_id"] = json!("job-merge");
        assert!(in_flight(&[held]).is_empty());
    }
}
