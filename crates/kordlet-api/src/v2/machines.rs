//! `GET /api/v2/machines`: every worker with what mission control's Machines view shows (BUILD_PLAN P10-04): whether
//! it is online, its slots per class, the harnesses it runs and the permission mode each runs in, so a machine
//! whose agents run without permission checks carries a visible badge. Owner only.
//!
//! Attested network routes are not recorded by the controller yet; the answer says so (`routes: null`) rather than
//! show an empty list as if there were none.

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::View;
use kordlet_domain::sched::lanes::{SlotClass, slots_of};
use serde_json::{Map, Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

/// Permission modes that skip the agent's own checks.
pub const BYPASS_MODES: [&str; 2] = ["bypass_permissions", "full_access"];

/// One worker as the view answers it.
pub fn machine_json(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    now: kordlet_types::TsUs,
    doc: &Value,
) -> Value {
    let id = doc.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let harnesses: Vec<String> = doc
        .get("harnesses")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let mut modes = Map::new();
    for h in &harnesses {
        let mode = kordlet_domain::exec_settings::effective_profile(view, &id, h)
            .ok()
            .and_then(|p| p.get("permission_mode").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| kordlet_domain::exec_settings::default_permission_mode(h).to_string());
        modes.insert(h.clone(), json!(mode));
    }
    let bypass = modes
        .values()
        .any(|m| m.as_str().is_some_and(|m| BYPASS_MODES.contains(&m)));
    let slots = slots_of(doc);
    let mut slot_map = Map::new();
    for class in SlotClass::ALL {
        slot_map.insert(class.as_str().into(), json!(slots.get(&class).copied().unwrap_or(0)));
    }
    json!({
        "id": id,
        "machine": doc.get("machine").and_then(Value::as_str).unwrap_or(&id),
        "online": kordlet_domain::projects::is_fresh(view, config, now, &id),
        "version": doc.get("version").and_then(Value::as_str),
        "harnesses": harnesses,
        "permission_modes": modes,
        "bypass": bypass,
        "slots": slot_map,
        "projects": doc.get("projects").cloned().unwrap_or_else(|| json!([])),
        "routes": Value::Null,
    })
}

async fn get_machines(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let (live, config) = (state.controller.live(), state.controller.config());
    let now = state.auth.now();
    let items = tokio::task::spawn_blocking(move || {
        let mut docs: Vec<Value> = live.workers().iter().map(|w| w.to_v1()).collect();
        docs.sort_by(|a, b| {
            a.get("id")
                .and_then(Value::as_str)
                .cmp(&b.get("id").and_then(Value::as_str))
        });
        docs.iter()
            .map(|d| machine_json(&*live, &config.domain, now, d))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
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
    Router::new().route("/api/v2/machines", get(get_machines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::view::MemView;

    #[test]
    fn a_machine_running_agents_without_checks_carries_the_bypass_badge() {
        let view = MemView::default();
        let config = kordlet_domain::config::Config::default();
        let doc =
            json!({"id": "mac", "machine": "MacBook", "harnesses": ["claude", "codex"], "capacity": 2, "cores": 8});
        let m = machine_json(&view, &config, kordlet_types::TsUs(0), &doc);
        assert_eq!(m["machine"], "MacBook");
        assert_eq!(m["permission_modes"]["claude"], "bypass_permissions");
        assert_eq!(m["bypass"], true);
        assert!(m["slots"]["agent"].as_u64().is_some());
        assert!(
            m["routes"].is_null(),
            "routes are not recorded yet, and the answer says so"
        );
        let none = machine_json(
            &view,
            &config,
            kordlet_types::TsUs(0),
            &json!({"id": "w", "harnesses": []}),
        );
        assert_eq!(none["bypass"], false);
    }
}
