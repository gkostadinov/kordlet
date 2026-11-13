//! `GET /api/v2/accounts`: the account pool and its quota windows (`ARCHITECTURE.md` 4.5). Owner only. With
//! `QuotaDispatch` off no account is defined and the list is empty.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::entities::account::KIND;
use kordlet_types::api::accounts::{AccountAnswer, WindowAnswer};
use kordlet_types::{TsUs, rfc3339};
use serde_json::Value;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// An account document as the API answers it.
pub fn answer_of(doc: &Value) -> AccountAnswer {
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let windows = doc
        .get("windows")
        .and_then(Value::as_object)
        .map(|ws| {
            ws.iter()
                .map(|(name, w)| WindowAnswer {
                    name: name.clone(),
                    utilization_pct: w.get("utilization_pct").and_then(Value::as_f64),
                    resets_at: w
                        .get("reset_at")
                        .and_then(Value::as_i64)
                        .map(|s| rfc3339(TsUs::from_secs(s))),
                    reserved_pct: w
                        .get("reservations")
                        .and_then(Value::as_object)
                        .map(|r| r.values().filter_map(Value::as_f64).sum())
                        .unwrap_or(0.0),
                    source: w.get("source").and_then(Value::as_str).map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default();
    AccountAnswer {
        id: s("id"),
        provider: s("provider"),
        cost_basis: s("cost_basis"),
        owner_reserve_pct: doc.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(0.0),
        bindings: doc
            .get("bindings")
            .and_then(Value::as_array)
            .map(|b| b.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        windows,
    }
}

async fn get_accounts(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let accounts: Vec<AccountAnswer> = state
        .controller
        .live()
        .docs_of(&KIND)
        .into_iter()
        .map(|d| answer_of(&d.doc))
        .collect();
    Ok(json_reply(
        StatusCode::OK,
        &serde_json::json!({"accounts": serde_json::to_value(accounts).unwrap_or(Value::Null)}),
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
    Router::new().route("/api/v2/accounts", get(get_accounts))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_unknown_window_stays_unknown_and_reservations_add_up() {
        let a = answer_of(
            &json!({"id": "max", "provider": "claude-code", "cost_basis": "subscription",
            "owner_reserve_pct": 15.0, "bindings": ["w1"], "windows": {
                "five_hour": {"utilization_pct": 40.0, "reset_at": 1_800_000_000, "reservations": {"a": 5.0, "b": 2.5},
                    "source": "provider"},
                "seven_day": {"utilization_pct": null, "reset_at": null, "reservations": {}}}}),
        );
        let five = a.windows.iter().find(|w| w.name == "five_hour").unwrap();
        assert_eq!(five.reserved_pct, 7.5);
        assert!(five.resets_at.is_some());
        let seven = a.windows.iter().find(|w| w.name == "seven_day").unwrap();
        assert_eq!((seven.utilization_pct, seven.resets_at.as_deref()), (None, None));
    }
}
