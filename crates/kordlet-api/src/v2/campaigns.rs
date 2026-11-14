//! `GET /api/v2/campaigns`: every campaign with its objective and status, open ones first (BUILD_PLAN P10-04).
//! `GET /api/v2/campaigns/<id>/brief`: what a session of a campaign is told at its start (`ARCHITECTURE.md` 13,
//! BUILD_PLAN P8-07): the objective, the status, the pointers, every trial not concluded, the open human actions and
//! the invariants. Computed from live state, never written. Owner only.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

/// The brief as JSON.
pub fn brief_json(b: &kordlet_domain::campaign::CampaignBrief) -> Value {
    json!({
        "objective": b.objective,
        "status": b.status,
        "pointers": b.pointers,
        "open_trials": b.open_trials.iter().map(|t| json!({
            "id": t.id, "state": t.state, "next_state": t.next_state,
            "last_receipt": t.last_receipt, "arm": t.arm,
        })).collect::<Vec<_>>(),
        "open_human_actions": b.open_human_actions,
        "invariants": b.invariants,
    })
}

async fn get_brief(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let brief = kordlet_domain::campaign::brief(&*live, &id).ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &brief_json(&brief)))
}

/// The campaigns as the list answers them: open first, then by id.
pub fn list_json(docs: &[kordlet_types::EntityDoc]) -> Value {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let mut items: Vec<(bool, String, Value)> = docs
        .iter()
        .map(|d| {
            let status = s(&d.doc, "status");
            (
                status != "open",
                d.id.clone(),
                json!({"id": d.id, "objective": s(&d.doc, "objective"), "status": status}),
            )
        })
        .collect();
    items.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    json!({"items": items.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>()})
}

async fn get_list(State(state): State<AppState>, caller: Identity) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let pool = state.journal.readers();
    let docs = tokio::task::spawn_blocking(move || pool.entities_of(kordlet_domain::campaign::CAMPAIGN))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(ApiError::from)?;
    Ok(json_reply(StatusCode::OK, &list_json(&docs)))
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
    Router::new()
        .route("/api/v2/campaigns", get(get_list))
        .route("/api/v2/campaigns/{id}/brief", get(get_brief))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: &str, status: &str) -> kordlet_types::EntityDoc {
        kordlet_types::EntityDoc {
            kind: kordlet_domain::campaign::CAMPAIGN,
            id: id.into(),
            rev: 1,
            status: None,
            doc: json!({"id": id, "objective": format!("goal {id}"), "status": status}),
        }
    }

    #[test]
    fn open_campaigns_come_first() {
        let list = list_json(&[doc("a", "done"), doc("c", "open"), doc("b", "open")]);
        let ids: Vec<&str> = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "c", "a"]);
        assert_eq!(list["items"][0]["objective"], "goal b");
    }
}
