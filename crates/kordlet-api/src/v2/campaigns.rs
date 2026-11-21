//! `GET /api/v2/campaigns`: every campaign with its objective and status, open ones first (BUILD_PLAN P10-04).
//! `GET /api/v2/campaigns/<id>/brief`: what a session of a campaign is told at its start (`ARCHITECTURE.md` 13,
//! BUILD_PLAN P8-07): the objective, the status, the pointers, every trial not concluded, the open human actions and
//! the invariants, and the campaign's checkpoint (`kordlet_memory::continuity::checkpoint`: every passed trial receipt
//! and closed human action as a pointer, every open trial and human action as an open item). Computed from live
//! state, never written. Owner only.
//! `POST /api/v2/campaigns` (a new campaign: id, objective, predicate, invariants), `POST
//! /api/v2/campaigns/<id>/human-actions` (an item only a person can do, with its timeout and the leases it holds) and
//! `POST /api/v2/human-actions/<id>/close` (the owner's evidence): the owner's campaign commands (P8-07), with the
//! mutation headers.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_domain::campaign::{Cmd, HumanActionArgs, Reply as CampaignReply};
use kordlet_domain::{Actor, Command, Reply, Submission};
use serde::Deserialize;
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

/// The receipts a campaign's checkpoint folds (`{kind, id, status}`): each passed trial receipt (`<trial>/<state>`)
/// and each closed human action is done; each trial not concluded and each open human action is open.
pub fn checkpoint_receipts(view: &dyn kordlet_domain::View, campaign: &str) -> Vec<Value> {
    use kordlet_domain::campaign::{ACTION_INDEX, TRIAL_INDEX};
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let key = [kordlet_types::IndexArg::from(campaign)];
    let mut out = Vec::new();
    let mut trials = view.query(TRIAL_INDEX, &key);
    trials.sort_by_key(|t| (t.doc.get("seq").and_then(Value::as_u64).unwrap_or(0), t.id.clone()));
    for t in &trials {
        for r in t.doc.get("receipts").and_then(Value::as_array).into_iter().flatten() {
            if s(r, "status") == "passed" {
                out.push(json!({"kind": format!("{}/{}", t.id, s(r, "state")), "id": s(r, "id"), "status": "done"}));
            }
        }
        if !matches!(s(&t.doc, "state").as_str(), "concluded" | "restored") {
            out.push(json!({"kind": "trial", "id": t.id, "status": "open"}));
        }
    }
    let mut actions = view.query(ACTION_INDEX, &key);
    actions.sort_by(|a, b| a.id.cmp(&b.id));
    for a in &actions {
        let status = if s(&a.doc, "status") == "open" { "open" } else { "done" };
        out.push(json!({"kind": "human_action", "id": a.id, "status": status}));
    }
    out
}

async fn get_brief(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let brief = kordlet_domain::campaign::brief(&*live, &id).ok_or(ApiError::NotFound)?;
    let checkpoint = kordlet_memory::continuity::checkpoint(&checkpoint_receipts(&*live, &id));
    let mut body = brief_json(&brief);
    body["checkpoint"] = json!({"pointers": checkpoint.pointers, "open_items": checkpoint.open_items});
    Ok(json_reply(StatusCode::OK, &body))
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

/// The body of `POST /api/v2/campaigns`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    pub id: String,
    pub objective: String,
    #[serde(default)]
    pub predicate: String,
    #[serde(default)]
    pub invariants: Vec<String>,
}

/// The body of `POST /api/v2/campaigns/<id>/human-actions`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanActionBody {
    pub id: String,
    pub instruction: String,
    pub evidence_expected: String,
    pub timeout_s: i64,
    /// `{resource, lease_id}` of each Kordlet lease the action holds while open.
    #[serde(default)]
    pub leases: Vec<Value>,
    #[serde(default)]
    pub safe_release: Vec<String>,
}

/// The body of `POST /api/v2/human-actions/<id>/close`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseBody {
    pub evidence: String,
}

fn bounded(field: &str, text: &str, max: usize) -> Result<(), ApiError> {
    if text.chars().count() > max || text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(ApiError::BadRequest(format!(
            "{field} is at most {max} characters of text"
        )));
    }
    Ok(())
}

/// The owner's new campaign (P8-07), bounded; the domain checks the id and the objective.
pub fn create_cmd(body: CreateBody) -> Result<Cmd, ApiError> {
    bounded("objective", &body.objective, 2000)?;
    bounded("predicate", &body.predicate, 2000)?;
    if body.invariants.len() > 50 {
        return Err(ApiError::BadRequest("a campaign has at most 50 invariants".into()));
    }
    for i in &body.invariants {
        bounded("an invariant", i, 500)?;
    }
    Ok(Cmd::Create {
        id: body.id,
        objective: body.objective,
        predicate: body.predicate,
        invariants: body.invariants,
    })
}

/// The owner's human action on a campaign (P8-07), bounded; the domain checks the timeout and every lease it holds.
pub fn human_action_cmd(campaign: String, body: HumanActionBody) -> Result<Cmd, ApiError> {
    bounded("instruction", &body.instruction, 4000)?;
    bounded("evidence_expected", &body.evidence_expected, 2000)?;
    if body.leases.len() > 20 || body.safe_release.len() > 20 {
        return Err(ApiError::BadRequest(
            "a human action holds at most 20 leases and 20 safe-release steps".into(),
        ));
    }
    for step in &body.safe_release {
        bounded("a safe-release step", step, 200)?;
    }
    Ok(Cmd::OpenHumanAction(Box::new(HumanActionArgs {
        id: body.id,
        campaign,
        instruction: body.instruction,
        evidence_expected: body.evidence_expected,
        timeout_s: body.timeout_s,
        leases: body.leases,
        safe_release: body.safe_release,
    })))
}

/// The owner closes a human action with what they observed (`by` is always the owner: only the owner's routes reach it).
pub fn close_cmd(id: String, body: CloseBody) -> Result<Cmd, ApiError> {
    bounded("evidence", &body.evidence, 4000)?;
    Ok(Cmd::CloseHumanAction {
        id,
        evidence: body.evidence,
        by: "owner".into(),
    })
}

async fn submit(state: &AppState, cmd: Cmd) -> Result<Response, V2Error> {
    let reply = state
        .controller
        .submit(Submission::new(Command::Campaign(cmd), Actor::new("owner")))
        .await
        .map_err(ApiError::from)?;
    match reply {
        Reply::Campaign(CampaignReply::Done { id }) => Ok(json_reply(StatusCode::OK, &json!({"id": id}))),
        _ => Err(ApiError::Internal.into()),
    }
}

async fn post_create(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<CreateBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    submit(&state, create_cmd(body)?).await
}

async fn post_human_action(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<HumanActionBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    submit(&state, human_action_cmd(id, body)?).await
}

async fn post_close_human_action(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<CloseBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    submit(&state, close_cmd(id, body)?).await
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
        .route("/api/v2/campaigns", get(get_list).post(post_create))
        .route("/api/v2/campaigns/{id}/brief", get(get_brief))
        .route("/api/v2/campaigns/{id}/human-actions", post(post_human_action))
        .route("/api/v2/human-actions/{id}/close", post(post_close_human_action))
}

#[cfg(test)]
mod tests {
    use super::*;

    // P6-03: the brief's checkpoint folds the campaign's receipts: passed receipts and closed actions are pointers,
    // open trials and open actions are open items; a failed receipt is no pointer.
    #[test]
    fn the_checkpoint_folds_passed_receipts_into_pointers_and_open_work_into_items() {
        let mut view = kordlet_domain::view::MemView::new();
        let put = |view: &mut kordlet_domain::view::MemView, kind, id: &str, doc: Value| {
            view.put_doc(kordlet_types::EntityDoc {
                kind,
                id: id.into(),
                rev: 1,
                status: None,
                doc,
            })
        };
        let r = |n: &str, state: &str, status: &str| json!({"id": n.repeat(64), "state": state, "status": status});
        put(
            &mut view,
            kordlet_domain::campaign::TRIAL,
            "t1",
            json!({"campaign": "c1", "seq": 1, "state": "built",
                "receipts": [r("a", "planned", "passed"), r("b", "built", "failed"), r("c", "built", "passed")]}),
        );
        put(
            &mut view,
            kordlet_domain::campaign::TRIAL,
            "t2",
            json!({"campaign": "c1", "seq": 2, "state": "concluded", "receipts": [r("d", "concluded", "passed")]}),
        );
        put(
            &mut view,
            kordlet_domain::campaign::HUMAN_ACTION,
            "act-1",
            json!({"campaign": "c1", "status": "open"}),
        );
        put(
            &mut view,
            kordlet_domain::campaign::HUMAN_ACTION,
            "act-0",
            json!({"campaign": "c1", "status": "done"}),
        );
        put(
            &mut view,
            kordlet_domain::campaign::TRIAL,
            "other",
            json!({"campaign": "c2", "state": "built"}),
        );
        let c = kordlet_memory::continuity::checkpoint(&checkpoint_receipts(&view, "c1"));
        assert_eq!(
            c.pointers,
            [
                format!("t1/planned:{}", "a".repeat(64)),
                format!("t1/built:{}", "c".repeat(64)),
                format!("t2/concluded:{}", "d".repeat(64)),
                "human_action:act-0".to_string()
            ]
        );
        assert_eq!(c.open_items, ["trial:t1", "human_action:act-1"]);
    }

    fn doc(id: &str, status: &str) -> kordlet_types::EntityDoc {
        kordlet_types::EntityDoc {
            kind: kordlet_domain::campaign::CAMPAIGN,
            id: id.into(),
            rev: 1,
            status: None,
            doc: json!({"id": id, "objective": format!("goal {id}"), "status": status}),
        }
    }

    // P8-07: the owner's campaign commands. A body becomes its domain command as sent, within bounds; a closing is
    // always the owner's; an unknown field is refused by the body's type.
    #[test]
    fn the_owners_campaign_bodies_become_their_commands_within_bounds() {
        let create: CreateBody = serde_json::from_value(json!({"id": "board-1", "objective": "boot the board",
            "predicate": "booted", "invariants": ["router reachable"]}))
        .unwrap();
        assert_eq!(
            create_cmd(create).unwrap(),
            Cmd::Create {
                id: "board-1".into(),
                objective: "boot the board".into(),
                predicate: "booted".into(),
                invariants: vec!["router reachable".into()],
            }
        );
        assert!(serde_json::from_value::<CreateBody>(json!({"id": "x", "objective": "y", "owner": "z"})).is_err());
        let long: CreateBody = serde_json::from_value(json!({"id": "x", "objective": "o".repeat(2001)})).unwrap();
        assert!(matches!(create_cmd(long), Err(ApiError::BadRequest(_))));
        let action: HumanActionBody =
            serde_json::from_value(json!({"id": "plug-in", "instruction": "Plug the cable in",
            "evidence_expected": "a photo of the port", "timeout_s": 3600,
            "leases": [{"resource": "device:lab:board:sn-1", "lease_id": "lease-1"}], "safe_release": ["power_off"]}))
            .unwrap();
        let Cmd::OpenHumanAction(args) = human_action_cmd("board-1".into(), action).unwrap() else {
            panic!("a human action")
        };
        assert_eq!(
            (
                args.id.as_str(),
                args.campaign.as_str(),
                args.timeout_s,
                args.leases.len()
            ),
            ("plug-in", "board-1", 3600, 1)
        );
        let crowded: HumanActionBody = serde_json::from_value(json!({"id": "a", "instruction": "i",
            "evidence_expected": "e", "timeout_s": 60, "safe_release": vec!["s"; 21]}))
        .unwrap();
        assert!(matches!(
            human_action_cmd("board-1".into(), crowded),
            Err(ApiError::BadRequest(_))
        ));
        let close: CloseBody = serde_json::from_value(json!({"evidence": "port lit"})).unwrap();
        assert_eq!(
            close_cmd("plug-in".into(), close).unwrap(),
            Cmd::CloseHumanAction {
                id: "plug-in".into(),
                evidence: "port lit".into(),
                by: "owner".into()
            }
        );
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
