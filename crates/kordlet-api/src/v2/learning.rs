//! The Learning API (`ARCHITECTURE.md` 7.8, P7-09). Owner only.
//!
//! What the self-improvement loop did, from the journaled champion pointers (`kit.champion_set` on `kit:<scope>`):
//!
//! - `GET /api/v2/learning/learned`: scopes whose champion was promoted and has held past the canary window;
//! - `GET /api/v2/learning/trying`: promotions still inside the canary window (seven days);
//! - `GET /api/v2/learning/changed`: every move, newest first;
//! - `GET /api/v2/learning/reverted`: rollbacks, by a monitor or the owner;
//! - `POST /api/v2/learning/<id>/undo`: puts a scope back to what it was before its latest move (`<id>` is
//!   `<scope>@<microseconds>` of that move; an older move is refused). A mutation: it carries an `Idempotency-Key`,
//!   and the exact `Origin` from a browser (`super::approvals::require_mutation_headers`);
//! - `GET /api/v2/learning/scopes`: the eval plane's isolation level and, per scope, what it decided and its power
//!   curve, read from `eval.db` read-only (`KORDLET_EVAL_DIR`), and per scope what `kordlet eval report` shows
//!   (`decisions`: time to a decision, the stored power curve, the cases that reach the power target and the cases
//!   the gate needs), and per scope the routing table's decision-policy replay (`routing_replay`). Where the eval
//!   directory belongs to its own OS user, the controller cannot read it and the answer says so: this view never
//!   weakens that isolation.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_domain::command::kit::{Cmd, KIND, Reply as KitReply};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::api::learning::{DecisionReport, LearningChange, LearningList, UndoAnswer, cases_for_power};
use kordlet_types::{EntityKind, TsUs, rfc3339};
use serde_json::Value;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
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
                cause: s("cause"),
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
        cause: Some("undone by the owner".into()),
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
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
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
        _ => Err(ApiError::Internal.into()),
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

/// One scope's decisions as the report shows them: the median time from a proposal to its decision, the stored
/// power curve, the cases at which it reaches the power target, and what the gate needs before it decides.
pub fn decision_report(r: &kordlet_eval::store::ScopeReport) -> DecisionReport {
    DecisionReport {
        scope: r.scope.clone(),
        time_to_decision_s: r.median_decision_s,
        power_curve: r.power_curve.clone(),
        cases_for_power: cases_for_power(&r.power_curve, kordlet_eval::gate::POWER_TARGET),
        min_cases: r.observed.as_ref().map(|o| o.min_cases),
        est_days_to_decision: r.observed.as_ref().and_then(|o| o.est_days_to_decision),
    }
}

/// Per scope, the eval role's last decision-policy replay of the routing table (`kordlet_eval::decision::ope`): the
/// routed decisions, the builtin table's estimated value with its interval and effective sample size, or why it is
/// inconclusive. Observe level: nothing here was promoted.
pub fn routing_replay(store: &kordlet_eval::store::EvalStore) -> serde_json::Map<String, Value> {
    let prefix = kordlet_eval::role::ROUTING_REPLAY_FACT;
    store
        .facts(prefix)
        .into_iter()
        .filter_map(|(key, text)| {
            let scope = key.strip_prefix(prefix)?.to_string();
            Some((scope, serde_json::from_str(&text).ok()?))
        })
        .collect()
}

/// Per scope with an open rollout, the canary monitors it runs without (`kordlet_eval::role::disarmed`): a baseline
/// with no time to done arms no time-to-done monitor, and the view says so.
pub fn disarmed(store: &kordlet_eval::store::EvalStore) -> serde_json::Map<String, Value> {
    store
        .facts("loop:rollout:")
        .into_iter()
        .filter_map(|(key, _)| {
            let scope = key.strip_prefix("loop:rollout:")?.to_string();
            let off = kordlet_eval::role::disarmed(store, &scope)?;
            Some((scope, serde_json::json!(off)))
        })
        .collect()
}

/// What the scopes view answers for an eval directory: `available` false with the reason when there is none or it
/// cannot be read. `decisions` holds each scope's [`DecisionReport`], `routing_replay` each scope's
/// [`routing_replay`], `disarmed` each open rollout's disarmed monitors ([`disarmed`]).
pub fn scopes_answer(dir: Option<&std::path::Path>) -> Value {
    let unavailable = |why: &str| serde_json::json!({"available": false, "reason": why});
    let Some(dir) = dir else {
        return unavailable("No eval directory is configured on this controller (KORDLET_EVAL_DIR).");
    };
    if !dir.join(kordlet_eval::store::DB_FILE).exists() {
        return unavailable(
            "The eval plane has no records here, or its directory belongs to its own OS user and the controller cannot read it.",
        );
    }
    let store = match kordlet_eval::store::EvalStore::open_read_only(dir) {
        Ok(s) => s,
        Err(_) => return unavailable("The eval directory is not readable by the controller (it is isolated)."),
    };
    match store.report() {
        Ok(rows) => serde_json::json!({
            "available": true,
            "isolation": store.meta("isolation"),
            "custody": store.meta("custody"),
            "decisions": rows.iter().map(decision_report).collect::<Vec<_>>(),
            "scopes": rows,
            "routing_replay": routing_replay(&store),
            "disarmed": disarmed(&store),
        }),
        Err(_) => unavailable("The eval records could not be read."),
    }
}

async fn get_scopes(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let dir = state.services.eval_dir.clone();
    let answer = tokio::task::spawn_blocking(move || scopes_answer(dir.as_deref()))
        .await
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &answer))
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new()
        .route("/api/v2/learning/scopes", get(get_scopes))
        .route("/api/v2/learning/{which}", get(get_list))
        .route("/api/v2/learning/{id}/undo", post(post_undo))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_scopes_view_reads_eval_db_or_says_why_it_cannot() {
        assert_eq!(scopes_answer(None)["available"], false);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(scopes_answer(Some(dir.path()))["available"], false, "no eval.db yet");
        {
            let store = kordlet_eval::store::EvalStore::open(
                dir.path(),
                kordlet_eval::modes::Custody::SharedUser,
                kordlet_eval::isolation::IsolationLevel::SandboxOnly,
            )
            .unwrap();
            store
                .record_power_curve("project:demo", &[(20, 0.4), (40, 0.8)])
                .unwrap();
            store
                .record_fact(
                    "loop:routing_replay:project:demo",
                    r#"{"at_us": 7, "decisions": 40, "builtin": {"verdict": "estimated", "ess": 38.5}}"#,
                )
                .unwrap();
        }
        let answer = scopes_answer(Some(dir.path()));
        assert_eq!(answer["available"], true);
        assert_eq!(answer["isolation"], "sandbox_only");
        assert_eq!(answer["custody"], "shared_user");
        assert_eq!(
            answer["routing_replay"]["project:demo"]["builtin"]["verdict"], "estimated",
            "the routing replay is shown per scope"
        );
        assert_eq!(answer["disarmed"], json!({}), "no rollout, nothing disarmed");
        // An open rollout whose baseline had no time to done runs without the time-to-done monitor, visibly.
        {
            let store = kordlet_eval::store::EvalStore::open(
                dir.path(),
                kordlet_eval::modes::Custody::SharedUser,
                kordlet_eval::isolation::IsolationLevel::SandboxOnly,
            )
            .unwrap();
            store
                .record_fact(
                    "loop:rollout:project:demo",
                    r#"{"phase": "Canary", "monitors": {"baseline": {"slow_s": null}}}"#,
                )
                .unwrap();
            store
                .record_fact(
                    "loop:rollout:project:other",
                    r#"{"phase": "Settled", "monitors": {"baseline": {"slow_s": null}}}"#,
                )
                .unwrap();
        }
        let answer = scopes_answer(Some(dir.path()));
        assert_eq!(answer["disarmed"], json!({"project:demo": ["time_to_done"]}));
    }

    #[test]
    fn the_scopes_view_reports_time_to_decision_the_power_curve_and_the_cases_needed() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = kordlet_eval::store::EvalStore::open(
                dir.path(),
                kordlet_eval::modes::Custody::SharedUser,
                kordlet_eval::isolation::IsolationLevel::SandboxOnly,
            )
            .unwrap();
            store
                .record_power_curve("global", &[(20, 0.3), (40, 0.6), (80, 0.85)])
                .unwrap();
            store
                .record_proposal("prop-1", "global", &"a".repeat(64), None, 0)
                .unwrap();
            store
                .record_decision("dec-1", "prop-1", "pass", &[], 90 * 60 * 1_000_000)
                .unwrap();
            store
                .record_observed(
                    "global",
                    &kordlet_eval::store::Observed {
                        mode: "observe".into(),
                        min_cases: 20,
                        est_days_to_decision: Some(12.0),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let answer = scopes_answer(Some(dir.path()));
        let d: Vec<DecisionReport> = serde_json::from_value(answer["decisions"].clone()).unwrap();
        assert_eq!(
            d,
            [DecisionReport {
                scope: "global".into(),
                time_to_decision_s: Some(5400.0),
                power_curve: vec![(20, 0.3), (40, 0.6), (80, 0.85)],
                cases_for_power: Some(80),
                min_cases: Some(20),
                est_days_to_decision: Some(12.0),
            }]
        );
    }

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
                {"variant": null, "previous": a, "reason": "rolled_back", "at_us": 2 * DAY,
                 "cause": "first-pass test failures rose after 9 cards"}]}),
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
        assert_eq!(
            list("reverted", &docs(), now).unwrap()[0].cause.as_deref(),
            Some("first-pass test failures rose after 9 cards"),
            "the Learning view says why in plain words"
        );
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
                cause: Some("undone by the owner".into()),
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
