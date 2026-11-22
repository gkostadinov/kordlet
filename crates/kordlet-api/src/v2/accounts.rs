//! `GET /api/v2/accounts`: the account pool and its quota windows (`ARCHITECTURE.md` 4.5). Owner only. With
//! `QuotaDispatch` off no account is defined and the list is empty.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::entities::account::KIND;
use kordlet_domain::sched::quota::{Window, scarcity_price, surplus_pct};
use kordlet_types::api::accounts::{AccountAnswer, WindowAnswer};
use kordlet_types::{TsUs, rfc3339};
use serde_json::Value;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// An account document as the API answers it at `now_s` (Unix seconds). With `ledger` (`QuotaDispatch` on) the
/// windows' price and surplus are read as the ledger's admission reads them ([`Window::at_ledger`]); off, as before
/// ([`Window::at`]).
pub fn answer_of(doc: &Value, now_s: i64, ledger: bool) -> AccountAnswer {
    let as_of = |w: Window| if ledger { w.at_ledger(now_s) } else { w.at(now_s) };
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let owner_reserve = doc.get("owner_reserve_pct").and_then(Value::as_f64).unwrap_or(0.0);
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
                    scarcity_price: {
                        let w = as_of(Window::of(doc, name));
                        w.utilization_pct.map(|_| scarcity_price(&w, now_s))
                    },
                    surplus_pct: {
                        let w = as_of(Window::of(doc, name));
                        w.utilization_pct.map(|_| surplus_pct(&w, owner_reserve, now_s))
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    AccountAnswer {
        id: s("id"),
        provider: s("provider"),
        cost_basis: s("cost_basis"),
        owner_reserve_pct: owner_reserve,
        bindings: doc
            .get("bindings")
            .and_then(Value::as_array)
            .map(|b| b.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        windows,
        spend_caps: doc
            .get("spend_caps")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect())
            .unwrap_or_default(),
    }
}

async fn get_accounts(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let ledger = state.controller.config().flags.on(kordlet_types::Flag::QuotaDispatch);
    let accounts: Vec<AccountAnswer> = state
        .controller
        .live()
        .docs_of(&KIND)
        .into_iter()
        .map(|d| answer_of(&d.doc, now_s, ledger))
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
            1_800_000_000 - 9000,
            false,
        );
        let five = a.windows.iter().find(|w| w.name == "five_hour").unwrap();
        assert_eq!(five.reserved_pct, 7.5);
        assert!(five.resets_at.is_some());
        assert!(
            (five.scarcity_price.unwrap() - 0.5).abs() < 1e-9,
            "half a window from its reset"
        );
        assert!(five.surplus_pct.unwrap() > 0.0);
        let seven = a.windows.iter().find(|w| w.name == "seven_day").unwrap();
        assert_eq!((seven.utilization_pct, seven.resets_at.as_deref()), (None, None));
        assert_eq!(
            (seven.scarcity_price, seven.surplus_pct),
            (None, None),
            "unknown stays unknown"
        );
        assert!(a.spend_caps.is_empty(), "a subscription has no dollar caps");
    }

    // REVIEW-FIXES-02: with `QuotaDispatch` off the view reads a reading with no reset as before (it holds); on, as the
    // ledger's admission reads it (it lapses after the rejection probe time).
    #[test]
    fn a_reading_with_no_reset_lapses_in_the_view_only_with_the_ledger_on() {
        let doc = json!({"id": "max", "owner_reserve_pct": 15.0, "windows": {
            "five_hour": {"utilization_pct": 40.0, "observed_at": 1_000, "reservations": {}}}});
        let later = 1_000 + kordlet_domain::sched::quota::REJECTION_PROBE_S;
        let off = answer_of(&doc, later, false);
        assert!(off.windows[0].scarcity_price.is_some(), "flag off: as before");
        let on = answer_of(&doc, later, true);
        assert_eq!(on.windows[0].scarcity_price, None, "flag on: as the ledger reads it");
    }
}
