//! Brainstorms over the v1 API: listing, starting and editing a draft, messaging the planner, and the owner's
//! commit, retry, delete and restore (`swarmhub/server.py:423-486`).
//!
//! A brain may read drafts inside its projects, start one (with no automatic task settings), edit only the plan
//! and revision of one, and message it; it sees every draft as one it cannot commit or retry. Committing,
//! retrying, deleting and restoring are the owner's, and their role check comes before the body is read.

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::ApiError;
use kordlet_api::state::AppState;
use kordlet_domain::brainstorm::{ATTACHMENT_KIND, attachment_view};
use kordlet_domain::command::brainstorm::Cmd;
use kordlet_domain::{Command, Reply, View};
use kordlet_journal::cas::Sha256;
use kordlet_types::api::common::attachment as file;
use serde_json::{Map, Value, json};

use crate::dto::board::{Frame, blocking, brain_draft, strict_query};
use crate::dto::owner::Caller;
use crate::dto::worker::{forbidden, json_body, ok, parse_qs, reply_response, submit};
use crate::render::card::drafts_view;

/// The project of a stored draft: v1's `_raw` (an invalid id is a 400, an unknown draft a 404).
fn project_of(state: &AppState, id: &str) -> Result<String, ApiError> {
    kordlet_domain::brainstorm::identifier(Some(&Value::String(id.to_string())), "brainstorm id")
        .map_err(ApiError::BadRequest)?;
    let live = state.controller.live();
    live.docs_of(&kordlet_domain::entities::brainstorm::KIND)
        .into_iter()
        .find(|d| d.id == id)
        .and_then(|d| d.doc.get("project").and_then(Value::as_str).map(str::to_string))
        .ok_or(ApiError::NotFound)
}

/// A reply that is a draft, as the caller may see it.
fn draft_reply(caller: &Caller, reply: Reply) -> Result<Response, ApiError> {
    match reply {
        Reply::V1(draft) if caller.is_brain() => Ok(ok(&brain_draft(&draft))),
        other => reply_response(other),
    }
}

/// `GET /api/v1/brainstorms?project=&deleted=`.
async fn list(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let query = strict_query(
        request.uri().query(),
        &["project", "deleted"],
        "Invalid brainstorm query",
    )?;
    let project = query.get("project").cloned();
    caller.scope(&state, "runs:read", project.as_deref())?;
    let allowed = caller.is_brain().then(|| caller.projects(&state));
    let deleted = query.get("deleted").is_some_and(|d| d == "1");
    let frame = Frame::of(&state);
    let drafts = blocking(move || {
        drafts_view(
            &frame.reads(),
            &frame.drafts(),
            project.as_deref(),
            allowed.as_deref(),
            deleted,
        )
    })
    .await?;
    let drafts: Vec<Value> = if caller.is_brain() {
        drafts.iter().map(brain_draft).collect()
    } else {
        drafts
    };
    Ok(ok(&json!({"drafts": drafts})))
}

/// `POST /api/v1/brainstorms`.
async fn create(State(state): State<AppState>, identity: Identity, request: Request) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        let project = body.get("project").cloned().unwrap_or(Value::Null);
        if !matches!(&project, Value::String(text) if !text.is_empty()) {
            return forbidden("Brain requests require an explicit project");
        }
        caller.scope_of(&state, "runs:create", &project)?;
        if body.get("autopilot").is_some_and(|a| a != &Value::Bool(false)) {
            return forbidden("Automatic task settings require owner access");
        }
    }
    let command = Command::Brainstorm(Cmd::Create {
        body,
        context: caller.brainstorm_context(),
    });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// `GET /api/v1/brainstorms/<id>`.
async fn show(State(state): State<AppState>, identity: Identity, Path(id): Path<String>) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    caller.scope(&state, "runs:read", Some(&project))?;
    let frame = Frame::of(&state);
    let doc = frame
        .drafts()
        .into_iter()
        .find(|d| d.get("id").and_then(Value::as_str) == Some(id.as_str()))
        .ok_or(ApiError::NotFound)?;
    let draft = blocking(move || crate::render::card::draft_view(&frame.reads(), &doc)).await?;
    Ok(ok(&if caller.is_brain() { brain_draft(&draft) } else { draft }))
}

/// `POST /api/v1/brainstorms/<id>`: a brain may change only the plan and its revision.
async fn update(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() {
        caller.scope(&state, "runs:create", Some(&project))?;
        if body
            .keys()
            .any(|k| !matches!(k.as_str(), "plan" | "revision" | "idempotency_key"))
        {
            return forbidden("Brain credentials can edit draft plans; task settings require the owner");
        }
    }
    let command = Command::Brainstorm(Cmd::Update { draft_id: id, body });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// `POST /api/v1/brainstorms/<id>/messages`.
async fn message(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    let project = project_of(&state, &id)?;
    caller.scope(&state, "runs:message", Some(&project))?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    if caller.is_brain() && body.get("attachments").is_some_and(|a| a != &Value::Null) {
        return forbidden(OWNER_ONLY);
    }
    let command = Command::Brainstorm(Cmd::Message { draft_id: id, body });
    draft_reply(&caller, submit(&state, command, &caller.actor()).await?)
}

/// How many files one draft may have uploaded, sent or not.
const MAX_ATTACHMENTS_PER_DRAFT: usize = 100;

/// The one refusal of every attachment route for a caller that is not the owner.
const OWNER_ONLY: &str = "Only the owner can attach files to a brainstorm";

/// The largest declared body an oversized upload has read and dropped before it is refused. Answering with the body
/// unread makes the closing socket reset the connection, and the reset can throw away the answer before the client
/// reads it: the client then sees a broken connection instead of "The file is larger than 10 MB", most often under
/// load. A body declared larger than this is refused unread.
const DRAIN_MAX_BYTES: usize = 4 * file::MAX_BYTES;

/// How long an oversized upload may take to be read and dropped before it is refused anyway.
const DRAIN_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// Reads and drops the owner's oversized body, up to its declared length, [`DRAIN_MAX_BYTES`] or [`DRAIN_FOR`],
/// whichever comes first, so the refusal reaches the client on a connection that closes cleanly.
async fn drain(body: axum::body::Body, declared: usize) {
    use futures_util::StreamExt as _;
    if declared > DRAIN_MAX_BYTES {
        return;
    }
    let mut chunks = body.into_data_stream();
    let read_all = async {
        let mut read = 0usize;
        while read < declared {
            match chunks.next().await {
                Some(Ok(chunk)) => read += chunk.len(),
                Some(Err(_)) | None => break,
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN_FOR, read_all).await;
}

/// `POST /api/v1/brainstorms/<id>/attachments?name=`: the raw bytes of one PNG, JPEG, WebP, GIF or PDF file, at most
/// 10 MB, with its declared type as `Content-Type`. The type is read from the first bytes and must be the declared
/// one; a JPEG loses its Exif and XMP, a PDF is kept byte for byte (and the answer says so). The bytes go to the
/// content store before the journal records the attachment. An attachment is data, never authorization.
async fn attach(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin(OWNER_ONLY)?;
    project_of(&state, &id)?;
    let (parts, body) = request.into_parts();
    let bad = |text: &str| ApiError::BadRequest(text.to_string());
    if parts.headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(bad("Transfer-Encoding is not supported"));
    }
    // A declared length is checked before a byte is kept: a declared length over the limit is refused, after its body
    // is read and dropped (see `drain`); without one (an empty body often carries none) at most the limit and one byte
    // more is read, so an oversized body is still refused.
    let declared_length = match parts.headers.get(header::CONTENT_LENGTH) {
        None => None,
        Some(v) => Some(
            v.to_str()
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .ok_or_else(|| bad("Content-Length is invalid"))?,
        ),
    };
    if let Some(n) = declared_length.filter(|&n| n > file::MAX_BYTES) {
        drain(body, n).await;
        return Err(ApiError::BadRequest(file::Refusal::TooLarge.message()));
    }
    let declared = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let query = parse_qs(parts.uri.query());
    let name = query
        .get("name")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_default();
    let raw = axum::body::to_bytes(body, declared_length.unwrap_or(file::MAX_BYTES + 1))
        .await
        .map_err(|_| match declared_length {
            Some(_) => bad("Incomplete request"),
            None => ApiError::BadRequest(file::Refusal::TooLarge.message()),
        })?;
    if declared_length.is_some_and(|n| n != raw.len()) {
        return Err(bad("Incomplete request"));
    }
    if raw.is_empty() {
        return Err(ApiError::BadRequest(file::Refusal::Empty.message()));
    }
    if raw.len() > file::MAX_BYTES {
        return Err(ApiError::BadRequest(file::Refusal::TooLarge.message()));
    }
    let checked = file::check_upload(&declared, &raw).map_err(|r| ApiError::BadRequest(r.message()))?;
    let uploaded = state
        .controller
        .live()
        .docs_of(&ATTACHMENT_KIND)
        .iter()
        .filter(|d| d.doc.get("draft_id").and_then(Value::as_str) == Some(id.as_str()))
        .count();
    if uploaded >= MAX_ATTACHMENTS_PER_DRAFT {
        return Err(ApiError::Conflict(
            "This brainstorm reached its file limit; start a new brainstorm".into(),
        ));
    }
    let name = file::clean_name(
        &name,
        &|text| kordlet_secrets::redact::redact(text).into_owned(),
        &format!("attachment{}", checked.kind.extension()),
    );
    let cas = state.controller.journal().cas();
    let (kind, size) = (checked.kind, checked.bytes.len());
    let digest = tokio::task::spawn_blocking(move || cas.put(&checked.bytes))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|_| ApiError::Internal)?;
    let facts = json!({"name": name, "type": kind.mime(), "size": size, "sha256": digest.hex(),
        "uploader": caller.actor()});
    let command = Command::Brainstorm(Cmd::Attach {
        draft_id: id,
        facts: facts.as_object().cloned().unwrap_or_default(),
    });
    reply_response(submit(&state, command, &caller.actor()).await?)
}

/// The recorded document of an attachment of draft `id`; the owner's only.
fn attachment_of(state: &AppState, caller: &Caller, id: &str, attachment: &str) -> Result<Value, ApiError> {
    caller.require_controller()?;
    caller.require_admin(OWNER_ONLY)?;
    project_of(state, id)?;
    if !file::is_attachment_id(attachment) {
        return Err(ApiError::NotFound);
    }
    state
        .controller
        .live()
        .entity(ATTACHMENT_KIND, attachment)
        .filter(|doc| doc.get("draft_id").and_then(Value::as_str) == Some(id))
        .ok_or(ApiError::NotFound)
}

/// `GET /api/v1/brainstorms/<id>/attachments/<attachment>`: the details, never the bytes.
async fn attachment_details(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, attachment)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let doc = attachment_of(&state, &Caller::of(&identity), &id, &attachment)?;
    Ok(ok(&attachment_view(&doc)))
}

/// The bytes of a recorded attachment, read from the content store, whose hash is checked again; a changed byte is a
/// conflict, a missing blob an internal error.
pub(crate) async fn attachment_bytes(state: &AppState, doc: &Value) -> Result<Vec<u8>, ApiError> {
    let digest = doc
        .get("sha256")
        .and_then(Value::as_str)
        .and_then(Sha256::from_hex)
        .ok_or(ApiError::Internal)?;
    let cas = state.controller.journal().cas();
    tokio::task::spawn_blocking(move || cas.get(&digest))
        .await
        .map_err(|_| ApiError::Internal)?
        .map_err(|e| match e {
            kordlet_journal::JournalError::Corrupt(_) => {
                ApiError::Conflict("Stored attachment checksum mismatch".into())
            }
            _ => ApiError::Internal,
        })?
        .ok_or(ApiError::Internal)
}

/// `GET /api/v1/brainstorms/<id>/attachments/<attachment>/file`: the bytes under their own media type, for a preview.
/// The browser may show them but never run them: `nosniff` and a sandboxed, empty content policy.
async fn attachment_file(
    State(state): State<AppState>,
    identity: Identity,
    Path((id, attachment)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let doc = attachment_of(&state, &Caller::of(&identity), &id, &attachment)?;
    let raw = attachment_bytes(&state, &doc).await?;
    let mime = doc
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let mut response = (StatusCode::OK, raw).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, mime),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:",
        ),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::CONTENT_DISPOSITION, "inline"),
    ] {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    }
    Ok(response)
}

/// What the worker holding a brainstorm job's lease may read of an attachment: only a file the running job names,
/// bound to the checksum the job recorded. `None` when `attachment` is not an attachment at all, so the artifact
/// route answers as it always did.
pub(crate) async fn attachment_for_worker(
    state: &AppState,
    identity: &Identity,
    attachment: &str,
) -> Result<Option<Value>, ApiError> {
    let live = state.controller.live();
    let Some(Value::Object(doc)) = live.entity(ATTACHMENT_KIND, attachment) else {
        return Ok(None);
    };
    let refuse = || ApiError::Forbidden("Attachment is outside the worker's brainstorm job".to_string());
    if identity.role != kordlet_api::auth::identity::Role::Worker {
        return Err(refuse());
    }
    let name = identity.name.as_deref().unwrap_or_default();
    let holds = live.running_steps().into_iter().map(|s| s.to_v1()).find(|step| {
        step.get("stage").and_then(Value::as_str) == Some("brainstorm")
            && step.get("worker_id").and_then(Value::as_str) == Some(name)
            && step.get("project") == doc.get("project")
            && step.get("attachments").and_then(Value::as_array).is_some_and(|list| {
                list.iter().any(|a| {
                    a.get("id").and_then(Value::as_str) == Some(attachment) && a.get("sha256") == doc.get("sha256")
                })
            })
    });
    let Some(step) = holds else {
        return Err(refuse());
    };
    let raw = attachment_bytes(state, &Value::Object(doc.clone())).await?;
    let mut metadata = doc;
    metadata.insert("run_id".into(), step.get("run_id").cloned().unwrap_or(Value::Null));
    metadata.insert("job_id".into(), step.get("id").cloned().unwrap_or(Value::Null));
    Ok(Some(crate::render::job::artifact_json(&metadata, &raw)))
}

/// An owner's action on a draft: the role is checked first, with the action's own refusal.
async fn owner_action(
    state: AppState,
    identity: Identity,
    request: Request,
    refusal: &str,
    make: impl FnOnce(Map<String, Value>, crate::dto::owner::Caller) -> Cmd,
) -> Result<Response, ApiError> {
    let caller = Caller::of(&identity);
    caller.require_controller()?;
    caller.require_admin(refusal)?;
    let (parts, body) = request.into_parts();
    let body = json_body(&state, &parts.headers, body).await?;
    let command = Command::Brainstorm(make(body, caller));
    reply_response(submit(&state, command, "operator").await?)
}

async fn commit(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner can explicitly add a brainstorm plan to To do";
    owner_action(state, identity, request, refusal, |body, caller| Cmd::Commit {
        draft_id: id,
        body,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn retry(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may explicitly retry a failed planning round";
    owner_action(state, identity, request, refusal, |body, caller| Cmd::Retry {
        draft_id: id,
        body,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn delete(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may delete or restore a brainstorm";
    owner_action(state, identity, request, refusal, |_, caller| Cmd::Delete {
        draft_id: id,
        context: caller.brainstorm_context(),
    })
    .await
}

async fn restore(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let refusal = "Only the owner may delete or restore a brainstorm";
    owner_action(state, identity, request, refusal, |_, caller| Cmd::Restore {
        draft_id: id,
        context: caller.brainstorm_context(),
    })
    .await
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
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/brainstorms", get(list).post(create))
        .route("/api/v1/brainstorms/{id}", get(show).post(update))
        .route("/api/v1/brainstorms/{id}/messages", post(message))
        .route("/api/v1/brainstorms/{id}/attachments", post(attach))
        .route(
            "/api/v1/brainstorms/{id}/attachments/{attachment}",
            get(attachment_details),
        )
        .route(
            "/api/v1/brainstorms/{id}/attachments/{attachment}/file",
            get(attachment_file),
        )
        .route("/api/v1/brainstorms/{id}/commit", post(commit))
        .route("/api/v1/brainstorms/{id}/retry", post(retry))
        .route("/api/v1/brainstorms/{id}/delete", post(delete))
        .route("/api/v1/brainstorms/{id}/restore", post(restore))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A body that never sends a byte and never ends.
    fn endless() -> axum::body::Body {
        axum::body::Body::from_stream(futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>())
    }

    #[tokio::test]
    async fn a_body_declared_over_the_drain_bound_is_refused_unread() {
        // Reading the endless body would wait out DRAIN_FOR; refusing it unread returns at once.
        tokio::time::timeout(Duration::from_secs(1), drain(endless(), DRAIN_MAX_BYTES + 1))
            .await
            .expect("a body over the bound is not read");
    }

    #[tokio::test]
    async fn a_body_shorter_than_declared_ends_the_drain_when_it_ends() {
        let body = axum::body::Body::from(vec![0u8; 1024]);
        tokio::time::timeout(Duration::from_secs(1), drain(body, file::MAX_BYTES + 1))
            .await
            .expect("the drain stops where the body stops");
    }
}
