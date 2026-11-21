//! Landing (flag `LandingTrain`, handback class degrade): a run in the landing train reaches v1 as `merging`, so v1
//! sees a verified run whose merge is under way. Entries are v2 documents outside v1's tables and stay in the
//! journal. The handback waits while an entry is in its critical section ([`in_flight`]): a push, pull request or
//! merge v1 would not know to finish, or a merge step running inside it (a publication critical section, which the
//! handback always waits for). An entry outside it is safe to leave: after the handback v1's own merge step lands the
//! verified run.

use kordlet_domain::engine::Ctx;
use kordlet_domain::landing::LandingState;
use kordlet_domain::view::View;
use kordlet_types::{EntityDoc, Flag, NewEvent};
use serde_json::{Value, json};

use crate::mirror::MirrorMap;

/// Mirror mapping for the `landing` family of state.
pub struct Map;

/// The entries in their critical section that hold the handback, by id.
///
/// - An entry the landing service drives (no `merge_step_id`) holds it for as long as it is in the section: its push,
///   pull request and merge are the service's, which v1 would not know to finish.
/// - An entry of the controller-side form holds a v1 merge step, whose push, pull request and merge v1 finishes
///   itself. It holds the handback only while that step runs (`running(step_id)`): a merge in flight is a
///   publication critical section, and the handback waits for it to end (`ARCHITECTURE.md` 11.5) rather than carry
///   it across, so no merge outcome is in the air while the authority moves. One whose step is queued (not handed
///   out yet, or queued again to wait for its pull request's checks) is carried: v1 claims and finishes it.
pub fn in_flight(entries: &[EntityDoc], running: &dyn Fn(&str) -> bool) -> Vec<String> {
    entries
        .iter()
        .filter(|d| {
            d.doc
                .get("state")
                .cloned()
                .and_then(|s| serde_json::from_value::<LandingState>(s).ok())
                .is_some_and(LandingState::is_critical)
        })
        .filter(|d| match d.doc.get(kordlet_domain::command::landing::MERGE_STEP) {
            None | Some(Value::Null) => true,
            Some(step) => step.as_str().is_some_and(running),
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
        let none = |_: &str| false;
        assert_eq!(in_flight(&entries, &none), ["land-2"]);
        // A controller-side entry holds a v1 merge step that v1 finishes itself: it holds the handback only while
        // that step runs, and never outside the critical section.
        let mut held = doc("land-5", "pushing");
        held.doc["merge_step_id"] = json!("job-merge");
        let mut waiting = doc("land-6", "queued");
        waiting.doc["merge_step_id"] = json!("job-next");
        let controller_side = [held, waiting];
        assert!(
            in_flight(&controller_side, &none).is_empty(),
            "a queued merge step is carried"
        );
        let running = |step: &str| step == "job-merge" || step == "job-next";
        assert_eq!(in_flight(&controller_side, &running), ["land-5"]);
    }
}
