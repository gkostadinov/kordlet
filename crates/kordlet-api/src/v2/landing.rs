//! `GET /api/v2/landing/<target>`: a target's landing train (`ARCHITECTURE.md` 4.7). Flag `LandingTrain`.
//!
//! The open entries in queue order (at most one in its critical section), then the latest finished ones. The target
//! is URL-encoded (`acme%2Fdemo%23main`). With the flag off there are no entries and the train is empty.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::command::landing::{entry_of, train};
use kordlet_domain::entities::landing::KIND;
use kordlet_types::api::landing::{LandingEntryAnswer, LandingTrainAnswer};
use kordlet_types::{TsUs, rfc3339};
use serde_json::Value;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// How many finished entries the answer keeps.
pub const FINISHED: usize = 20;

fn answer_of(doc: &Value) -> Option<LandingEntryAnswer> {
    let e = entry_of(doc)?;
    let queued_at = TsUs(doc.get("queued_at").and_then(Value::as_i64).unwrap_or(0));
    Some(LandingEntryAnswer {
        state: serde_json::to_value(e.state)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        critical: e.state.is_critical(),
        id: e.id,
        card_id: e.card_id,
        base: e.base,
        head: e.head,
        iteration: e.iteration,
        agent_integrations: e.agent_integrations,
        review_carried: e.review_carried,
        park_reason: e.park_reason,
        queued_at: rfc3339(queued_at),
    })
}

/// The train of `target` over the entry documents of a view.
pub fn train_answer(view: &dyn kordlet_domain::View, target: &str) -> LandingTrainAnswer {
    let t = train(view, target);
    let docs: Vec<Value> = t.entries.iter().filter_map(|e| view.entity(KIND, &e.id)).collect();
    let (finished, open): (Vec<&Value>, Vec<&Value>) = docs
        .iter()
        .partition(|d| matches!(d.get("state").and_then(Value::as_str), Some("landed" | "ejected")));
    LandingTrainAnswer {
        target: target.to_string(),
        open: open.into_iter().filter_map(answer_of).collect(),
        finished: finished
            .into_iter()
            .rev()
            .take(FINISHED)
            .filter_map(answer_of)
            .collect(),
    }
}

async fn get_train(
    State(state): State<AppState>,
    caller: Identity,
    Path(target): Path<String>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let answer = train_answer(&*live, &target);
    Ok(json_reply(
        StatusCode::OK,
        &serde_json::to_value(answer).unwrap_or(Value::Null),
    ))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new().route("/api/v2/landing/{target}", get(get_train))
}

#[cfg(test)]
mod tests {
    use kordlet_domain::landing::{LandingEntry, LandingState};
    use kordlet_domain::view::MemView;
    use kordlet_types::EntityDoc;
    use serde_json::json;

    use super::*;

    fn put(view: &mut MemView, id: &str, card: &str, state: LandingState, at: i64) {
        let mut entry = LandingEntry::new(id, card, "acme/demo#main", "b0", "h0");
        entry.state = state;
        let mut doc = serde_json::to_value(&entry).unwrap();
        doc["queued_at"] = json!(at);
        view.put_doc(EntityDoc {
            kind: KIND,
            id: id.into(),
            rev: 1,
            status: None,
            doc,
        });
    }

    #[test]
    fn a_train_lists_open_entries_in_queue_order_and_finished_ones_apart() {
        let mut view = MemView::new();
        put(&mut view, "land-2", "card-2", LandingState::Ready, 20);
        put(&mut view, "land-1", "card-1", LandingState::Pushing, 10);
        put(&mut view, "land-0", "card-0", LandingState::Landed, 5);
        let answer = train_answer(&view, "acme/demo#main");
        let open: Vec<(&str, bool)> = answer.open.iter().map(|e| (e.id.as_str(), e.critical)).collect();
        assert_eq!(open, [("land-1", true), ("land-2", false)]);
        assert_eq!(answer.finished.len(), 1);
        assert_eq!(answer.finished[0].state, "landed");
        assert!(train_answer(&view, "other#main").open.is_empty());
    }
}
