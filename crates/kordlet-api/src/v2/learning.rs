//! The Learning API (`ARCHITECTURE.md` 7.8, P7-09). Owner only.
//!
//! What the self-improvement loop did, from the journaled champion pointers (`kit.champion_set` on `kit:<scope>`):
//!
//! - `GET /api/v2/learning/learned`: scopes whose champion was promoted and has held past the canary window;
//! - `GET /api/v2/learning/trying`: promotions still inside the canary window (seven days);
//! - `GET /api/v2/learning/changed`: every move, newest first;
//! - `GET /api/v2/learning/reverted`: rollbacks, by a monitor or the owner;
//! - `POST /api/v2/learning/<id>/undo`: puts a scope back to what it was before its latest move (`<id>` is
//!   `<scope>@<microseconds>` of that move; an older move is refused).

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::StatusCode;
use kordlet_domain::command::kit::{Cmd, KIND, Reply as KitReply};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::api::learning::{LearningChange, LearningList, UndoAnswer};
use kordlet_types::{EntityKind, TsUs, rfc3339};
use serde_json::Value;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// How long a promotion is "trying": the canary window.
pub const CANARY_US: i64 = 7 * 86_400 * 1_000_000;

/// Every champion move of the given kit documents, newest first.
pub fn changes(docs: &[Value]) -> Vec<LearningChange> {
    let mut out = Vec::new();
    for doc in docs {
        let scope = doc.get("scope").and_then(Value::as_str).unwrap_or_default();
        let history = doc
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let last = history.len().saturating_sub(1);
        for (i, h) in history.iter().enumerate() {
            let at = h.get("at_us").and_then(Value::as_i64).unwrap_or(0);
            let s = |k: &str| h.get(k).and_then(Value::as_str).map(str::to_string);
            out.push(LearningChange {
                id: format!("{scope}@{at}"),
                scope: scope.to_string(),
                variant: s("variant"),
                previous: s("previous"),
                reason: s("reason").unwrap_or_default(),
                at: rfc3339(TsUs(at)),
                current: i == last,
            });
        }
    }
    out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.scope.cmp(&b.scope)));
    out
}

fn at_us(c: &LearningChange) -> i64 {
    c.id.rsplit_once('@').and_then(|(_, t)| t.parse().ok()).unwrap_or(0)
}

/// One of the four lists at `now`.
pub fn list(which: &str, docs: &[Value], now: TsUs) -> Option<Vec<LearningChange>> {
    let all = changes(docs);
    let promoted_current = |c: &LearningChange| c.current && c.reason == "promoted" && c.variant.is_some();
    Some(match which {
        "learned" => all
            .into_iter()
            .filter(|c| promoted_current(c) && now.0 - at_us(c) >= CANARY_US)
            .collect(),
        "trying" => all
            .into_iter()
            .filter(|c| promoted_current(c) && now.0 - at_us(c) < CANARY_US)
            .collect(),
        "changed" => all,
        "reverted" => all
            .into_iter()
            .filter(|c| c.reason == "rolled_back" || c.reason == "owner")
            .collect(),
        _ => return None,
    })
}

/// The command that undoes the move `id`, if it is its scope's latest.
pub fn undo_command(docs: &[Value], id: &str) -> Result<Cmd, ApiError> {
    let change = changes(docs)
        .into_iter()
        .find(|c| c.id == id)
        .ok_or(ApiError::NotFound)?;
    if !change.current {
        return Err(ApiError::Conflict("Only a scope's latest change can be undone".into()));
    }
    let at = at_us(&change);
    Ok(Cmd::SetChampion {
        scope: change.scope,
        variant: change.previous,
        reason: "owner".into(),
        by: "owner".into(),
        expect_latest_us: Some(at),
    })
}

fn kit_docs(state: &AppState) -> Vec<Value> {
    state
        .controller
        .live()
        .docs_of(&EntityKind::new(KIND))
        .into_iter()
        .map(|d| d.doc)
        .collect()
}

async fn get_list(
    State(state): State<AppState>,
    caller: Identity,
    Path(which): Path<String>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let items = list(&which, &kit_docs(&state), state.auth.now()).ok_or(ApiError::NotFound)?;
    Ok(json_reply(
        StatusCode::OK,
        &serde_json::to_value(LearningList { items }).unwrap_or(Value::Null),
    ))
}

async fn post_undo(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let cmd = undo_command(&kit_docs(&state), &id)?;
    let reply = state
        .controller
        .submit(Submission::new(Command::Kit(cmd), Actor::new("owner")))
        .await?;
    match reply {
        Reply::Kit(KitReply::ChampionSet { scope, .. }) => {
            let restored = kordlet_domain::command::kit::champion(&*state.controller.live(), &scope);
            Ok(json_reply(
                StatusCode::OK,
                &serde_json::to_value(UndoAnswer { scope, restored }).unwrap_or(Value::Null),
            ))
        }
        _ => Err(ApiError::Internal),
    }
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
        .route("/api/v2/learning/{which}", get(get_list))
        .route("/api/v2/learning/{id}/undo", post(post_undo))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: i64 = 86_400 * 1_000_000;

    fn docs() -> Vec<Value> {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        vec![
            json!({"scope": "project:demo", "champion": b, "history": [
                {"variant": a, "previous": null, "reason": "promoted", "at_us": DAY},
                {"variant": b, "previous": a, "reason": "promoted", "at_us": 20 * DAY}]}),
            json!({"scope": "global", "champion": null, "history": [
                {"variant": a, "previous": null, "reason": "promoted", "at_us": DAY},
                {"variant": null, "previous": a, "reason": "rolled_back", "at_us": 2 * DAY}]}),
            json!({"scope": "executor:codex", "champion": a, "history": [
                {"variant": a, "previous": null, "reason": "promoted", "at_us": 2 * DAY}]}),
        ]
    }

    #[test]
    fn the_four_lists_come_from_the_champion_history() {
        let now = TsUs(22 * DAY);
        let ids = |v: Vec<LearningChange>| v.into_iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(
            ids(list("trying", &docs(), now).unwrap()),
            [format!("project:demo@{}", 20 * DAY)]
        );
        assert_eq!(
            ids(list("learned", &docs(), now).unwrap()),
            [format!("executor:codex@{}", 2 * DAY)]
        );
        assert_eq!(
            ids(list("reverted", &docs(), now).unwrap()),
            [format!("global@{}", 2 * DAY)]
        );
        assert_eq!(list("changed", &docs(), now).unwrap().len(), 5);
        assert!(list("everything", &docs(), now).is_none());
    }

    #[test]
    fn only_the_latest_move_is_undone_and_it_restores_the_previous_champion() {
        let id = format!("project:demo@{}", 20 * DAY);
        assert_eq!(
            undo_command(&docs(), &id).unwrap(),
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some("a".repeat(64)),
                reason: "owner".into(),
                by: "owner".into(),
                expect_latest_us: Some(20 * DAY),
            }
        );
        assert!(matches!(
            undo_command(&docs(), &format!("project:demo@{DAY}")),
            Err(ApiError::Conflict(_))
        ));
        assert!(matches!(undo_command(&docs(), "nowhere@1"), Err(ApiError::NotFound)));
    }
}
