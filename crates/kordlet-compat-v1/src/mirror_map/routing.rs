//! Role routing (flag `RoleRouting`, handback class degrade): an Auto card's implementation may run on another
//! harness than the card's assigned one (`kordlet_domain::routing_policy`). v1 picks a card's reviewer as the other
//! harness than the card's assignee (`board.py` `_review`), not the one the implementation ran on, so a card handed
//! back before its review is queued would be reviewed on the implementer's own provider.
//!
//! The handback therefore sets the assignee harness of each Auto card whose run v1 may still move, and whose current
//! cycle has a routed implementation, to the harness that implementation ran on
//! ([`align_assignees`]): v1's review then takes the other harness, as reviewer independence requires. That is the
//! degradation: v1 treats the implementer's harness as the card's agent from then on (a later replan plans on it).
//! A card whose owner chose its agent or pinned a machine was never rerouted and is left alone; so is a project whose
//! configured `review_harness` decides the reviewer in v1 as it did under routing. The `role_route` records on steps
//! and the card's `route_draw` are fields v1 keeps and never reads.

use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::card;
use kordlet_domain::routing_policy::STEP_KEY;
use kordlet_domain::view::{View, fields_set};
use kordlet_types::{Flag, IndexArg, NewEvent};
use serde_json::Value;

use crate::mirror::MirrorMap;

/// Mirror mapping for the `routing` family of state.
pub struct Map;

/// The run statuses v1 can start again (owner retry, repair), whose cards are aligned too.
pub const RESTARTABLE: [&str; 2] = ["failed", "blocked"];

fn truthy_at(doc: &Value, key: &str) -> bool {
    doc.get(key).is_some_and(kordlet_domain::entities::run::truthy)
}

/// A field change of each Auto card whose run v1 may still move and whose current cycle has a routed implementation
/// on another harness than the card's assignee: the assignee's harness becomes the implementation's.
pub fn align_assignees(view: &dyn View) -> Vec<NewEvent> {
    let mut runs: Vec<Value> = view.nonterminal_runs().iter().map(|r| r.to_v1()).collect();
    for status in RESTARTABLE {
        runs.extend(
            view.query("run_status", &[IndexArg::from(status)])
                .into_iter()
                .map(|d| d.doc),
        );
    }
    let mut events: Vec<NewEvent> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for run in runs {
        if run.get("execution_mode").and_then(Value::as_str) != Some("lane") {
            continue;
        }
        let Some(card_id) = run.get("card_id").and_then(Value::as_str).filter(|c| !c.is_empty()) else {
            continue;
        };
        if seen.iter().any(|c| c == card_id) {
            continue;
        }
        let Some(card) = view.card(card_id).map(|c| c.to_v1()) else {
            continue;
        };
        let assignee = card.get("assignee").cloned().unwrap_or(Value::Null);
        if truthy_at(&card, "assignment_explicit") || truthy_at(&assignee, "worker_id") {
            continue;
        }
        let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
        let cycle = run.get("cycle").and_then(Value::as_i64).unwrap_or(0);
        let routed = view
            .steps_of_run(run_id)
            .into_iter()
            .map(|s| s.to_v1())
            .filter(|s| s.get("stage").and_then(Value::as_str) == Some("implement"))
            .filter(|s| s.get("cycle").and_then(Value::as_i64).unwrap_or(0) == cycle)
            .filter(|s| s.get(STEP_KEY).is_some())
            .filter_map(|s| s.get("harness").and_then(Value::as_str).map(str::to_string))
            .next_back();
        let Some(harness) = routed else {
            continue;
        };
        if assignee.get("harness").and_then(Value::as_str) == Some(harness.as_str()) {
            continue;
        }
        let mut aligned = assignee.as_object().cloned().unwrap_or_default();
        aligned.insert("harness".into(), Value::from(harness));
        let mut set = serde_json::Map::new();
        set.insert("assignee".into(), Value::Object(aligned));
        let mut event = fields_set(card::KIND, card_id, set, Vec::new());
        event.actor = crate::handback::ACTOR.to_string();
        events.push(event);
        seen.push(card_id.to_string());
    }
    events
}

impl MirrorMap for Map {
    fn flag(&self) -> Flag {
        Flag::RoleRouting
    }

    fn to_v1(&self, view: &dyn View, doc: &mut Value) {
        let _ = (view, doc);
    }

    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        align_assignees(ctx.view)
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
    use kordlet_domain::entities::card::Card;
    use kordlet_domain::entities::run::Run;
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::view::MemView;
    use serde_json::json;

    use super::*;

    fn lane(view: &mut MemView, n: &str, status: &str, card: Value, implemented: Option<&str>) {
        let card_id = format!("card-{n}");
        let run_id = format!("run-{n}");
        let mut doc = json!({"id": card_id, "project": "demo", "assignee": {"harness": "codex"}});
        for (k, v) in card.as_object().unwrap() {
            doc[k] = v.clone();
        }
        view.put(&Card::from_v1(&doc).unwrap());
        view.put(
            &Run::from_v1(
                &json!({"id": run_id, "project": "demo", "status": status, "execution_mode": "lane",
                "card_id": card_id, "cycle": 0}),
            )
            .unwrap(),
        );
        if let Some(harness) = implemented {
            view.put(
                &Step::from_v1(
                    &json!({"id": format!("job-{n}"), "run_id": run_id, "stage": "implement",
                    "cycle": 0, "harness": harness, "status": "succeeded", STEP_KEY: {"role": "lead"}}),
                )
                .unwrap(),
            );
        }
    }

    #[test]
    fn the_handback_aligns_an_auto_cards_assignee_with_its_routed_implementation_only() {
        let mut view = MemView::new();
        lane(&mut view, "1", "implementing", json!({}), Some("claude"));
        lane(
            &mut view,
            "2",
            "implementing",
            json!({"assignment_explicit": true}),
            Some("claude"),
        );
        lane(&mut view, "3", "implementing", json!({}), Some("codex"));
        lane(&mut view, "4", "completed", json!({}), Some("claude"));
        lane(
            &mut view,
            "5",
            "failed",
            json!({"assignee": {"harness": "codex", "worker_id": ""}}),
            Some("claude"),
        );
        lane(&mut view, "6", "implementing", json!({}), None);
        let events = align_assignees(&view);
        let streams: Vec<&str> = events.iter().map(|e| e.stream.as_str()).collect();
        assert_eq!(streams, ["card:card-1", "card:card-5"]);
        assert!(events.iter().all(|e| e.actor == crate::handback::ACTOR));
        view.apply_events(&events);
        let harness = |id: &str| view.card(id).unwrap().to_v1()["assignee"]["harness"].clone();
        assert_eq!(harness("card-1"), "claude", "v1's review then takes codex");
        assert_eq!(harness("card-2"), "codex", "the owner's choice stays");
        assert!(align_assignees(&view).is_empty(), "a second handback changes nothing");
    }
}
