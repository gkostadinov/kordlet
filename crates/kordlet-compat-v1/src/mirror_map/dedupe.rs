//! Duplicate check (flag `PlanDedupe`, handback class degrade): a proposal that likely repeats an open or recently
//! landed card is created held (`lane: held`), with its evidence and one owner action, start anyway or discard. v1
//! has no such lane (`swarmhub/board.py` `LANES`), so a held card reaches v1 as a backlog card with autopilot off
//! ([`release_hold`]): the owner starts it by moving it to Plan, or deletes it, as before. Autopilot must go off too,
//! because v1's board tick starts every autopilot backlog card without a run on its own (`queued_for_auto`), which
//! would run the likely duplicate without the owner. The evidence stays on the card as it is; v1 keeps fields it does
//! not know. The explain records (`plan.dedupe`) are v2 data outside v1's tables and stay in the journal.

use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_types::{Flag, NewEvent};
use serde_json::{Value, json};

use crate::mirror::MirrorMap;

/// The lane of a card held as a likely duplicate.
pub const HELD: &str = "held";

/// Mirror mapping for the `dedupe` family of state.
pub struct Map;

/// Rewrites a held card document, at the top or under `data`, as a v1 backlog card that waits for the owner.
pub fn release_hold(doc: &mut Value) {
    let hold = |v: &mut Value| {
        if v.get("lane").and_then(Value::as_str) == Some(HELD) {
            v["lane"] = json!("backlog");
            v["autopilot"] = json!(false);
        }
    };
    hold(doc);
    if let Some(data) = doc.get_mut("data") {
        hold(data);
    }
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::PlanDedupe
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = view;
        release_hold(doc);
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
    fn a_held_card_is_a_backlog_card_without_autopilot_and_others_are_untouched() {
        let view = kordlet_domain::view::MemView::new();
        let evidence = json!({"kind": "plan.dedupe", "overlaps": [{"card_id": "card-0"}]});
        let mut card = json!({"id": "card-1", "project": "demo",
            "data": {"id": "card-1", "lane": "held", "autopilot": true, "dedupe": evidence}});
        Map.to_v1(&view, &mut card);
        assert_eq!(card["data"]["lane"], "backlog");
        assert_eq!(card["data"]["autopilot"], false);
        assert_eq!(card["data"]["dedupe"], evidence, "the evidence stays");
        assert!(card.get("lane").is_none(), "the row's columns are left alone");
        let mut open = json!({"id": "card-2", "lane": "implement", "autopilot": true});
        let before = open.clone();
        Map.to_v1(&view, &mut open);
        assert_eq!(open, before);
    }
}
