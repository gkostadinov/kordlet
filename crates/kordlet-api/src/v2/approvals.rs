//! The approvals API (`ARCHITECTURE.md` 8.5, P8-01). Owner only. A frozen safety surface (F1).
//!
//! - `GET /api/v2/approvals`: pending approvals; `GET /api/v2/approvals/<id>`: one, with `offer_grant` on the second
//!   identical tier 2 tap.
//! - `POST /api/v2/approvals/<id>/decide` `{accepted, channel}`: a decline at any tier, or an acceptance up to T2.
//! - A T3 acceptance is the passkey ceremony: `POST /api/v2/approvals/<id>/passkey/begin` answers the WebAuthn options
//!   with the challenge derived from the approval's id and payload hash; `POST .../passkey/complete` verifies the
//!   assertion, consumes the challenge and records the acceptance. An agent, brain or participant token reaches none
//!   of these routes, and the domain refuses any decision not made by the owner.
//! - Every decision and passkey step is a mutation (`docs/v2/security.md`): it carries an `Idempotency-Key`, and a
//!   browser's request (the session cookie) carries the exact configured `Origin`. A bearer client (the phone, the
//!   CLI) is no target of cross-site requests and need not send them, but what it sends must be valid.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_domain::approval::{AssertionProof, Channel, Principal};
use kordlet_domain::command::approval::{Cmd, Reply as ApprovalReply, suggests_grant};
use kordlet_domain::entities::approval::{KIND, STATUS_INDEX};
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::api::approvals::{ApprovalAnswer, DecideBody};
use kordlet_types::api::common::{IDEMPOTENCY_HEADER, valid_idempotency_key};
use kordlet_types::{IndexArg, TsUs, rfc3339};
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::AppState;

fn s(doc: &Value, k: &str) -> String {
    doc.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// An approval document as the owner sees it.
pub fn answer_of(view: &dyn View, id: &str, doc: &Value) -> ApprovalAnswer {
    ApprovalAnswer {
        id: id.to_string(),
        kind: s(doc, "kind"),
        tier: s(doc, "tier"),
        subject: s(doc, "subject"),
        preview: s(doc, "preview"),
        payload_sha256: s(doc, "payload_sha256"),
        targets: doc
            .get("targets")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        blast_radius: s(doc, "blast_radius"),
        requested_by: s(doc, "requested_by"),
        status: s(doc, "status"),
        expires_at: rfc3339(TsUs(doc.get("expires_at_us").and_then(Value::as_i64).unwrap_or(0))),
        offer_grant: suggests_grant(view, doc),
    }
}

async fn list(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let items: Vec<ApprovalAnswer> = live
        .query(STATUS_INDEX, &[IndexArg::from("pending")])
        .iter()
        .map(|d| answer_of(&*live, &d.id, &d.doc))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"approvals": items})))
}

async fn one(State(state): State<AppState>, caller: Identity, Path(id): Path<String>) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let doc = live.entity(KIND, &id).ok_or(ApiError::NotFound)?;
    Ok(json_reply(
        StatusCode::OK,
        &serde_json::to_value(answer_of(&*live, &id, &doc)).unwrap_or(Value::Null),
    ))
}

async fn submit_decision(
    state: &AppState,
    id: String,
    accepted: bool,
    channel: Channel,
    assertion: Option<AssertionProof>,
) -> Result<Response, ApiError> {
    let reply = state
        .controller
        .submit(Submission::new(
            Command::Approval(Cmd::Decide {
                id,
                accepted,
                principal: Principal::Owner(channel),
                assertion,
            }),
            Actor::new("owner"),
        ))
        .await?;
    match reply {
        Reply::Approval(ApprovalReply::Decided { id, status }) => {
            Ok(json_reply(StatusCode::OK, &json!({"id": id, "status": status})))
        }
        _ => Err(ApiError::Internal),
    }
}

/// The headers an owner mutation of `/api/v2` must carry: from a browser (no bearer token, so the session cookie),
/// the exact configured `Origin` and an `Idempotency-Key` of 8–128 plain characters; from a bearer client, an
/// `Origin` it sends must be exact and a key it sends must be valid.
pub(crate) fn require_mutation_headers(state: &AppState, headers: &HeaderMap) -> Result<(), V2Error> {
    let browser = !headers.contains_key(http::header::AUTHORIZATION);
    if browser || headers.contains_key(http::header::ORIGIN) {
        state.auth.require_exact_origin(headers)?;
    }
    let key = headers.get(IDEMPOTENCY_HEADER);
    if (browser || key.is_some()) && !key.and_then(|k| k.to_str().ok()).is_some_and(valid_idempotency_key) {
        return Err(V2Error::coded(
            ApiError::BadRequest("An Idempotency-Key header of 8–128 plain characters is required".into()),
            "idempotency_key_required",
        ));
    }
    Ok(())
}

/// Whether a decision may go through `decide` (not the passkey ceremony).
pub fn plain_decision_allowed(tier: &str, accepted: bool) -> bool {
    !accepted || !matches!(tier, "T3" | "T4")
}

async fn decide(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<DecideBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let channel =
        Channel::parse(&body.channel).ok_or_else(|| ApiError::BadRequest("channel is web, mobile or cli".into()))?;
    let doc = state.controller.live().entity(KIND, &id).ok_or(ApiError::NotFound)?;
    if !plain_decision_allowed(&s(&doc, "tier"), body.accepted) {
        return Err(ApiError::BadRequest(
            "A T3 approval is accepted with a passkey: start the ceremony on web or mobile".into(),
        )
        .into());
    }
    Ok(submit_decision(&state, id, body.accepted, channel, None).await?)
}

async fn passkey_begin(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let doc = state.controller.live().entity(KIND, &id).ok_or(ApiError::NotFound)?;
    if s(&doc, "status") != "pending" {
        return Err(ApiError::Conflict("The approval is no longer pending".into()).into());
    }
    if doc
        .get("expires_at_us")
        .and_then(Value::as_i64)
        .is_none_or(|t| t <= state.auth.now().0)
    {
        return Err(ApiError::Conflict("The approval has expired".into()).into());
    }
    let options = state.auth.begin_approval(&id, &s(&doc, "payload_sha256")).await?;
    Ok(json_reply(StatusCode::OK, &options))
}

async fn passkey_complete(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let ceremony = state.auth.complete_approval(&body).await?;
    if ceremony.approval_id != id {
        return Err(ApiError::BadRequest("The ceremony was started for another approval".into()).into());
    }
    let challenge: [u8; 32] = ceremony
        .challenge
        .try_into()
        .map_err(|_| ApiError::BadRequest("Passkey authentication failed".into()))?;
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .and_then(Channel::parse)
        .unwrap_or(Channel::Web);
    let proof = AssertionProof {
        challenge,
        nonce: ceremony.nonce,
        started_us: ceremony.started_us,
    };
    Ok(submit_decision(&state, id, true, channel, Some(proof)).await?)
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
        .route("/api/v2/approvals", get(list))
        .route("/api/v2/approvals/{id}", get(one))
        .route("/api/v2/approvals/{id}/decide", post(decide))
        .route("/api/v2/approvals/{id}/passkey/begin", post(passkey_begin))
        .route("/api/v2/approvals/{id}/passkey/complete", post(passkey_complete))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::view::MemView;

    #[test]
    fn a_t3_acceptance_never_goes_through_the_plain_route() {
        assert!(plain_decision_allowed("T2", true));
        assert!(plain_decision_allowed("T3", false), "a decline needs no passkey");
        assert!(!plain_decision_allowed("T3", true));
        let view = MemView::new();
        let a = answer_of(
            &view,
            "ap-1",
            &json!({"kind": "effect", "tier": "T2", "subject": "run:r1", "status": "pending",
                "payload": {"effect_type": "vm.start"}, "targets": ["vm:lab/1"], "expires_at_us": 0}),
        );
        assert_eq!(
            (a.tier.as_str(), a.status.as_str(), a.offer_grant),
            ("T2", "pending", false)
        );
    }
}
