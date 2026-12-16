//! The approvals API (`ARCHITECTURE.md` 8.5, P8-01). Owner only. A frozen safety surface (F1).
//!
//! - `GET /api/v2/approvals`: pending approvals; `GET /api/v2/approvals/<id>`: one, with `offer_grant` on the second
//!   identical tier 2 tap.
//! - `POST /api/v2/approvals/<id>/decide` `{accepted, channel}`: a decline at any tier, or an acceptance up to T2.
//! - A T3 acceptance is the passkey ceremony: `POST /api/v2/approvals/<id>/passkey/begin` answers the WebAuthn options
//!   with the challenge derived from the approval's id and payload hash; `POST .../passkey/complete` verifies the
//!   assertion, consumes the challenge and records the acceptance. An agent, brain or participant token reaches none
//!   of these routes, and the domain refuses any decision not made by the owner.
//! - Standing grants (tier 2 at most, never T3): `GET /api/v2/grants` lists them; `POST /api/v2/grants` creates one
//!   from the owner's body; `POST /api/v2/approvals/<id>/always` turns an accepted approval that offers one (the
//!   second identical tier 2 tap) into "always allow this on this target"; `POST /api/v2/grants/<id>/revoke` ends
//!   one. The domain refuses any grant not made by the owner, above T2, or over an effect type declared above T2.
//! - Every decision, grant and passkey step is a mutation (`docs/v2/security.md`): it carries an `Idempotency-Key`, and a
//!   browser's request (the session cookie) carries the exact configured `Origin`. A bearer client (the phone, the
//!   CLI) is no target of cross-site requests and need not send them, but what it sends must be valid.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderMap, StatusCode};
use kordlet_domain::approval::{AssertionProof, Channel, Principal};
use kordlet_domain::command::approval::{Cmd, Reply as ApprovalReply, grant_of, suggests_grant};
use kordlet_domain::entities::approval::{GRANT_INDEX, KIND, STATUS_INDEX};
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::api::approvals::{ApprovalAnswer, DecideBody};
use kordlet_types::api::common::{IDEMPOTENCY_HEADER, valid_idempotency_key};
use kordlet_types::events::approval::GrantCreated;
use kordlet_types::{IndexArg, TsUs, rfc3339};
use serde::Deserialize;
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
        computer_use: computer_use_scope(doc),
    }
}

/// Only the bounded computer-use fields leave through the inbox, never an arbitrary approval payload.
fn computer_use_scope(doc: &Value) -> Option<kordlet_types::api::approvals::ComputerUseApproval> {
    use kordlet_types::api::approvals::ComputerUseApproval;
    use kordlet_types::api::cards::CardComputerUse;
    let params = doc.get("payload")?.get("params")?;
    match doc.get("kind")?.as_str()? {
        "computer_use_request" => {
            let request = kordlet_domain::board::card::request_from(Some(params))?;
            Some(ComputerUseApproval::Request {
                card_id: params.get("card_id")?.as_str()?.to_string(),
                request: CardComputerUse {
                    level: request.level.as_str().into(),
                    apps: request.apps,
                    sites: request.sites,
                },
            })
        }
        "computer_use_app" => {
            let app = params.get("app")?.as_str()?;
            if !kordlet_types::link::valid_app(app) {
                return None;
            }
            Some(ComputerUseApproval::App {
                card_id: params.get("card_id")?.as_str()?.to_string(),
                worker_id: params.get("worker_id")?.as_str()?.to_string(),
                machine: params.get("machine")?.as_str()?.to_string(),
                app: app.into(),
                job_id: params.get("job_id")?.as_str()?.to_string(),
            })
        }
        _ => None,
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
    let browser = !crate::auth::identity::bearer_client(headers);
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

/// How long an "always allow this on this target" grant lasts.
pub const ALWAYS_TTL_S: i64 = 30 * 86_400;
/// How many uses per day an "always allow this on this target" grant allows.
pub const ALWAYS_RATE_PER_DAY: u32 = 20;
/// The longest an owner's grant may last.
pub const MAX_GRANT_TTL_S: i64 = 90 * 86_400;

/// The body of `POST /api/v2/grants`: a standing grant the owner creates (P8-01). The domain checks the tier
/// ceiling (never T3), the effect types' classes, the rate and the window.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantBody {
    pub effect_types: Vec<String>,
    pub targets: Vec<String>,
    /// Parameter name to the exact value it must have.
    #[serde(default)]
    pub constraints: serde_json::Map<String, Value>,
    /// `T1` or `T2` (the default).
    #[serde(default)]
    pub tier_ceiling: Option<String>,
    pub rate: u32,
    pub window_s: i64,
    pub ttl_s: i64,
    /// `web`, `mobile` or `cli`.
    pub channel: String,
}

/// The body of `POST /api/v2/approvals/<id>/always` and `POST /api/v2/grants/<id>/revoke`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelBody {
    pub channel: String,
}

fn channel_of(text: &str) -> Result<Channel, ApiError> {
    Channel::parse(text).ok_or_else(|| ApiError::BadRequest("channel is web, mobile or cli".into()))
}

fn bounded_list(field: &str, items: &[String], max: usize) -> Result<(), ApiError> {
    if items.is_empty() || items.len() > max || items.iter().any(|i| i.trim().is_empty() || i.chars().count() > 200) {
        return Err(ApiError::BadRequest(format!(
            "{field}: 1 to {max} names of at most 200 characters"
        )));
    }
    Ok(())
}

/// The grant an owner's body asks for, bounded; the id is the domain's to choose.
pub fn grant_from_body(body: GrantBody, now: TsUs) -> Result<GrantCreated, ApiError> {
    bounded_list("effect_types", &body.effect_types, 20)?;
    bounded_list("targets", &body.targets, 50)?;
    if body.constraints.len() > 20 {
        return Err(ApiError::BadRequest("a grant has at most 20 constraints".into()));
    }
    if !(1..=MAX_GRANT_TTL_S).contains(&body.ttl_s) {
        return Err(ApiError::BadRequest(format!(
            "ttl_s is between 1 and {MAX_GRANT_TTL_S}"
        )));
    }
    Ok(GrantCreated {
        id: String::new(),
        tier_ceiling: body.tier_ceiling.unwrap_or_else(|| "T2".into()),
        effect_types: body.effect_types,
        targets: body.targets,
        constraints: body.constraints,
        invariants: Vec::new(),
        rate: body.rate,
        window_s: body.window_s,
        expires_at_us: now.0 + body.ttl_s * TsUs::SECOND,
        by: String::new(),
    })
}

/// "Always allow this on this target": the grant an accepted tier 2 approval offers once the owner has accepted two
/// identical ones (`suggests_grant`): its effect type on its targets, at T2, at most [`ALWAYS_RATE_PER_DAY`] uses a
/// day, for [`ALWAYS_TTL_S`]. `None` when the approval does not offer one (not accepted, not T2, a participant's
/// request, or not yet the second identical tap).
pub fn always_grant(view: &dyn View, doc: &Value, now: TsUs) -> Option<GrantCreated> {
    if !matches!(s(doc, "status").as_str(), "accepted" | "consumed") || !suggests_grant(view, doc) {
        return None;
    }
    let effect = doc.get("payload")?.get("effect_type")?.as_str()?.to_string();
    let targets: Vec<String> = doc
        .get("targets")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if effect.is_empty() || targets.is_empty() {
        return None;
    }
    Some(GrantCreated {
        id: String::new(),
        tier_ceiling: "T2".into(),
        effect_types: vec![effect],
        targets,
        constraints: serde_json::Map::new(),
        invariants: Vec::new(),
        rate: ALWAYS_RATE_PER_DAY,
        window_s: 86_400,
        expires_at_us: now.0 + ALWAYS_TTL_S * TsUs::SECOND,
        by: String::new(),
    })
}

async fn submit_grant(state: &AppState, cmd: Cmd) -> Result<Response, ApiError> {
    let reply = state
        .controller
        .submit(Submission::new(Command::Approval(cmd), Actor::new("owner")))
        .await?;
    match reply {
        Reply::Approval(ApprovalReply::Grant { id }) => Ok(json_reply(StatusCode::OK, &json!({"id": id}))),
        _ => Err(ApiError::Internal),
    }
}

/// A grant document as the owner sees it.
pub fn grant_json(doc: &Value, now: TsUs) -> Value {
    let g = grant_of(doc);
    json!({
        "id": g.id,
        "tier_ceiling": g.tier_ceiling.as_str(),
        "effect_types": g.effect_types,
        "targets": g.targets,
        "constraints": g.constraints,
        "rate": g.rate,
        "window_s": g.window_s,
        "expires_at": rfc3339(TsUs(g.expires_at_us)),
        "revoked": g.revoked,
        "active": !g.revoked && g.expires_at_us > now.0,
        "uses": g.uses.len(),
        "by": s(doc, "by"),
    })
}

async fn list_grants(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let live = state.controller.live();
    let now = state.auth.now();
    let items: Vec<Value> = live
        .query(GRANT_INDEX, &[IndexArg::from("all")])
        .iter()
        .map(|d| grant_json(&d.doc, now))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"grants": items})))
}

async fn create_grant(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<GrantBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let channel = channel_of(&body.channel)?;
    let grant = grant_from_body(body, state.auth.now())?;
    Ok(submit_grant(
        &state,
        Cmd::CreateGrant {
            grant: Box::new(grant),
            principal: Principal::Owner(channel),
        },
    )
    .await?)
}

async fn always(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<ChannelBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let channel = channel_of(&body.channel)?;
    let live = state.controller.live();
    let doc = live.entity(KIND, &id).ok_or(ApiError::NotFound)?;
    let grant = always_grant(&*live, &doc, state.auth.now()).ok_or_else(|| {
        ApiError::Conflict("This approval offers no standing grant: accept two identical tier 2 approvals first".into())
    })?;
    Ok(submit_grant(
        &state,
        Cmd::CreateGrant {
            grant: Box::new(grant),
            principal: Principal::Owner(channel),
        },
    )
    .await?)
}

async fn revoke_grant(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<ChannelBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    require_mutation_headers(&state, &headers)?;
    let channel = channel_of(&body.channel)?;
    Ok(submit_grant(
        &state,
        Cmd::RevokeGrant {
            id,
            principal: Principal::Owner(channel),
        },
    )
    .await?)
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
        .route("/api/v2/approvals/{id}/always", post(always))
        .route("/api/v2/grants", get(list_grants).post(create_grant))
        .route("/api/v2/grants/{id}/revoke", post(revoke_grant))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::view::MemView;

    #[test]
    fn computer_use_approvals_show_exact_scope_without_exposing_other_payloads() {
        let view = MemView::new();
        let shown = |kind: &str, params: Value| {
            let doc = json!({"kind": kind, "payload": {"params": params, "private": "do not expose"}});
            serde_json::to_value(answer_of(&view, "ap-1", &doc)).unwrap()
        };
        let request = shown(
            "computer_use_request",
            json!({"card_id": "card-1", "level": "desktop",
            "apps": ["Tools, Inc; sites helper"], "sites": ["https://example.com"], "private": "do not expose"}),
        );
        assert_eq!(
            request["computer_use"],
            json!({"kind": "request", "card_id": "card-1",
            "request": {"level": "desktop", "apps": ["Tools, Inc; sites helper"], "sites": ["https://example.com"]}})
        );
        let app = shown(
            "computer_use_app",
            json!({"card_id": "card-1", "worker_id": "mac-1",
            "machine": "Test Mac", "app": "Tools, Inc", "job_id": "step-1", "private": "do not expose"}),
        );
        assert_eq!(
            app["computer_use"],
            json!({"kind": "app", "card_id": "card-1", "worker_id": "mac-1",
            "machine": "Test Mac", "app": "Tools, Inc", "job_id": "step-1"})
        );
        assert!(shown("effect", json!({"anything": true})).get("computer_use").is_none());
        assert!(!request.to_string().contains("do not expose"));
        assert!(!app.to_string().contains("do not expose"));
    }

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
