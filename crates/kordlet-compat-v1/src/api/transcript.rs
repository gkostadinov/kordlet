//! The transcript and steering routes of the live feed (`swarmhub/server.py:198-305`, `swarmhub/live.py`):
//!
//! - `GET /api/v1/jobs/<id>/transcript` and `GET /api/v1/runs/<id>/transcript` (`after`, `limit`, `format=md`);
//! - `POST /api/v1/jobs/<id>/steer`: a steering message to a running agent (queue or interrupt, at most 10 per job,
//!   steerable stages only);
//! - everything else under `/api/v1/jobs` answers 404 `Unknown route`, after the same caller check, as v1 does.
//!
//! The transcript rows live in `transcript.db` (`kordlet_journal::transcript`), read here through a read-only pool of
//! that file with the cursor v1 clients hold (`v1_seq`): entries come out as v1 writes them, with `seq` set to that
//! cursor. [`Transcripts`] is the one reader every live route uses; it reads a compacted entry
//! (`kordlet_journal::transcript`, `retention.transcripts`) back from its blob, so the routes, the stream, the
//! markdown download and the counters see every entry as it was written. Steering is a command to the one writer; the
//! checks that need the transcript (`steer_block_reason`'s last one) are made here, because the domain's `View` has
//! no transcript.

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use kordlet_api::auth::identity::{Identity, Role};
use kordlet_api::errors::{ApiError, json_reply};
use kordlet_api::server::read_v1_json;
use kordlet_api::state::AppState;
use kordlet_domain::command::operator::Cmd as OperatorCmd;
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_journal::ReadPool;
use kordlet_journal::db::{JournalError, Pragmas};
use kordlet_journal::index::Registry;
use kordlet_journal::transcript::{Compacted, TRANSCRIPT_FILE};
use serde_json::{Map, Value, json};

use crate::api::live::{self, Query, Snapshot, brain_scope, owner_or_brain, submit_error};
use crate::render::live as render;

/// The one reader of `transcript.db` the live routes share. It holds a read-only pool, opened lazily, so a data
/// directory with no transcript yet reads as empty.
#[derive(Clone)]
pub struct Transcripts {
    pool: Option<ReadPool>,
    compacted: Arc<Compacted>,
}

const COLUMNS: &str = "job_id, entry_id, run_id, seq, v1_seq, data, blob";

type Row = (String, String, String, i64, i64, String, Option<String>);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

/// A stored row as an entry (a compacted one read back from its blob): scrubbed for what goes out whole, as stored
/// for what a renderer shows part of.
fn entry_of(compacted: &Compacted, r: Row, scrub: bool) -> Result<Value, JournalError> {
    let data = compacted.resolve_text(&r.0, &r.1, &r.5, r.6.as_deref())?;
    Ok(if scrub {
        render::entry_view(&data, r.4, &r.0, &r.2)
    } else {
        render::entry_shape(&data, r.4, &r.0, &r.2)
    })
}

impl Transcripts {
    /// The transcript of a data directory; empty when `transcript.db` does not exist yet.
    pub fn open(dir: &Path) -> Transcripts {
        let path = dir.join(TRANSCRIPT_FILE);
        let pool = path
            .exists()
            .then(|| ReadPool::new(path, Pragmas::transcript(), Arc::new(Registry::default()), 2));
        Transcripts {
            pool,
            compacted: Arc::new(Compacted::new(dir)),
        }
    }

    /// This reader, or a new one when `transcript.db` did not exist when this one was made and does now. A caller
    /// that lives long keeps its reader (and so its connections) and asks this before each use.
    pub fn refreshed(&self, dir: &Path) -> Transcripts {
        if self.pool.is_some() {
            self.clone()
        } else {
            Transcripts::open(dir)
        }
    }

    /// Entries after a v1 cursor, oldest first, optionally of one job or run (`store.transcript`), every string
    /// scrubbed: what the transcript routes and the stream send. `limit` is clamped to 1 through 1000.
    pub fn after(
        &self,
        after: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Value>, JournalError> {
        self.after_with(after, job_id, run_id, limit, true)
    }

    /// [`Transcripts::after`] as stored, for a renderer that scrubs what it shows.
    pub fn after_raw(
        &self,
        after: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Value>, JournalError> {
        self.after_with(after, job_id, run_id, limit, false)
    }

    fn after_with(
        &self,
        after: i64,
        job_id: Option<&str>,
        run_id: Option<&str>,
        limit: i64,
        scrub: bool,
    ) -> Result<Vec<Value>, JournalError> {
        let Some(pool) = &self.pool else {
            return Ok(Vec::new());
        };
        let limit = limit.clamp(1, render::MAX_PAGE as i64);
        pool.with(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM transcript WHERE v1_seq > ?1 AND (?2 IS NULL OR job_id = ?2) \
                 AND (?3 IS NULL OR run_id = ?3) ORDER BY v1_seq LIMIT ?4"
            ))?;
            let rows = stmt
                .query_map(rusqlite::params![after, job_id, run_id, limit], row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(|r| entry_of(&self.compacted, r, scrub)).collect()
        })
    }

    /// The newest `limit` entries of a job, oldest first (`store.transcript_tail`), as stored: the renderers that
    /// read it scrub what they show, which is a few entries of the thirty they look at.
    pub fn tail(&self, job_id: &str, limit: usize) -> Result<Vec<Value>, JournalError> {
        let Some(pool) = &self.pool else {
            return Ok(Vec::new());
        };
        pool.with(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM transcript WHERE job_id = ?1 ORDER BY v1_seq DESC LIMIT ?2"
            ))?;
            let mut rows = stmt
                .query_map(rusqlite::params![job_id, i64::try_from(limit).unwrap_or(i64::MAX)], row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.reverse();
            rows.into_iter().map(|r| entry_of(&self.compacted, r, false)).collect()
        })
    }

    /// The counters of a job's transcript (`store.transcript_counts`).
    pub fn counts(&self, job_id: &str) -> Result<render::Counts, JournalError> {
        let Some(pool) = &self.pool else {
            return Ok(render::Counts::default());
        };
        pool.with(|c| {
            // A compacted row's fields are in its blob: its stored stub is read back, the rest straight from SQLite.
            let mut stmt = c.prepare_cached(
                "SELECT json_extract(data, '$.kind'), json_extract(data, '$.status'), \
                 json_extract(data, '$.tool.name'), entry_id, blob, CASE WHEN blob IS NULL THEN NULL ELSE data END \
                 FROM transcript WHERE job_id = ?1",
            )?;
            type Triple = (Option<String>, Option<String>, Option<String>);
            type Stored = (Triple, String, Option<String>, Option<String>);
            let stored: Vec<Stored> = stmt
                .query_map([job_id], |r| {
                    Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?, r.get(4)?, r.get(5)?))
                })?
                .collect::<Result<_, _>>()?;
            let field = |v: &Value, path: &[&str]| -> Option<String> {
                path.iter()
                    .try_fold(v, |v, k| v.get(*k))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            let mut rows: Vec<Triple> = Vec::with_capacity(stored.len());
            for (triple, entry_id, blob, data) in stored {
                match (blob, data) {
                    (Some(blob), Some(data)) => {
                        let entry = self.compacted.resolve_text(job_id, &entry_id, &data, Some(&blob))?;
                        rows.push((
                            field(&entry, &["kind"]),
                            field(&entry, &["status"]),
                            field(&entry, &["tool", "name"]),
                        ));
                    }
                    _ => rows.push(triple),
                }
            }
            Ok(render::Counts::of(
                rows.iter().map(|(k, s, t)| (k.as_deref(), s.as_deref(), t.as_deref())),
            ))
        })
    }

    /// The highest v1 cursor (`store.transcript_seq`).
    pub fn v1_seq(&self) -> Result<i64, JournalError> {
        let Some(pool) = &self.pool else {
            return Ok(0);
        };
        pool.with(|c| Ok(c.query_row("SELECT COALESCE(MAX(v1_seq), 0) FROM transcript", [], |r| r.get(0))?))
    }
}

/// The `{job, entries, next_after}` answer of a job transcript and the `{entries, next_after}` of a run's.
fn page(entries: Vec<Value>, after: i64) -> (Vec<Value>, i64) {
    let next = entries
        .last()
        .and_then(|e| e.get("seq"))
        .and_then(Value::as_i64)
        .unwrap_or(after);
    (entries, next)
}

/// The file name of a markdown download: `kordlet-<id without odd characters, at most 80>.md`.
fn download_name(id: &str) -> String {
    let kept: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "_.-".contains(*c))
        .take(80)
        .collect();
    format!("kordlet-{kept}.md")
}

fn markdown_reply(text: String, id: &str) -> Response {
    let mut response = (StatusCode::OK, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", download_name(id))) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// `owned(table, id, scope)`: the document exists (404 `Not found`) and a brain credential may touch its project.
fn owned(
    state: &AppState,
    identity: &Identity,
    snapshot: &Snapshot,
    job: bool,
    id: &str,
    scope: &str,
) -> Result<Value, ApiError> {
    use crate::render::live::LiveSource;
    let doc = if job { snapshot.job(id) } else { snapshot.run(id) };
    let doc = doc.ok_or(ApiError::NotFound)?;
    if identity.role == Role::Brain {
        let project = doc.get("project").and_then(Value::as_str);
        brain_scope(&state.auth, identity, scope, project)?;
    }
    Ok(doc)
}

/// v1's `ValueError` for a steering request.
fn bad(text: &str) -> ApiError {
    ApiError::BadRequest(text.to_string())
}

/// The validated parts of a steering request (`live.steer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerRequest {
    pub text: String,
    pub mode: String,
    pub key: Option<String>,
    /// The ids of the card files the steer carries (at most [`MAX_STEER_ATTACHMENTS`]); the writer checks them.
    pub attachments: Vec<String>,
}

/// The most files one steer carries.
const MAX_STEER_ATTACHMENTS: usize = kordlet_types::api::common::attachment::MAX_PER_STEER;

/// Validates a steering body in v1's order: text, mode, idempotency key, attachments.
pub fn steer_request(body: &Map<String, Value>) -> Result<SteerRequest, ApiError> {
    let text = match body.get("text") {
        Some(Value::String(t)) if (1..=8000).contains(&t.trim().chars().count()) => t.trim().to_string(),
        _ => return Err(bad("Steering text must contain 1–8000 characters")),
    };
    let mode = match body.get("mode") {
        None => "queue".to_string(),
        Some(Value::String(m)) if m == "queue" || m == "interrupt" => m.clone(),
        Some(_) => return Err(bad("Steering mode must be queue or interrupt")),
    };
    let key = match body.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(k)) if (1..=160).contains(&k.chars().count()) => Some(k.clone()),
        Some(_) => return Err(bad("Invalid idempotency_key")),
    };
    let attachments = match body.get("attachments") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(ids)) => {
            if ids.len() > MAX_STEER_ATTACHMENTS {
                return Err(bad(&format!(
                    "A steer can carry at most {MAX_STEER_ATTACHMENTS} attachments"
                )));
            }
            ids.iter()
                .map(|id| id.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad("Steer attachments must be a list of attachment ids"))?
        }
        Some(_) => return Err(bad("Steer attachments must be a list of attachment ids")),
    };
    Ok(SteerRequest {
        text,
        mode,
        key,
        attachments,
    })
}

/// The command a steering request becomes. The body is the validated request as v1's `steer` reads it.
pub fn steer_submission(identity: &Identity, job_id: &str, request: &SteerRequest) -> Submission {
    let mut body = Map::new();
    body.insert("text".into(), json!(request.text));
    body.insert("mode".into(), json!(request.mode));
    if let Some(key) = &request.key {
        body.insert("idempotency_key".into(), json!(key));
    }
    if !request.attachments.is_empty() {
        body.insert("attachments".into(), json!(request.attachments));
    }
    let actor = match (&identity.role, &identity.name) {
        (Role::Brain, Some(name)) => format!("brain:{name}"),
        _ => "owner".to_string(),
    };
    Submission::new(
        Command::Operator(OperatorCmd::Steer {
            job_id: job_id.to_string(),
            body,
        }),
        Actor::new(&actor),
    )
}

/// `live.steer`: validate, replay a known key, refuse what cannot be steered, then ask the writer to record the
/// steering. The answer is `{steer, job}` with the job view rendered after the commit.
async fn steer(
    state: &AppState,
    identity: &Identity,
    job_id: &str,
    body: &Map<String, Value>,
) -> Result<Value, ApiError> {
    use crate::render::live::LiveSource;
    let request = steer_request(body)?;
    let snapshot = live::snapshot(state);
    let job = snapshot.job(job_id).ok_or(ApiError::NotFound)?;
    if let Some(key) = &request.key
        && let Some(prior) = job
            .get("steering")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|s| s.get("key").and_then(Value::as_str) == Some(key))
    {
        let steer = render::public_steer(prior);
        let view = live::blocking(move || Ok(snapshot.view_of(&job))).await?;
        return Ok(json!({"steer": steer, "job": view}));
    }
    let probe = snapshot.clone();
    let id = job_id.to_string();
    // The steering cap in force: v1's 10 unless `SteerLimit` lets the configuration set it (the writer checks it again).
    let config = state.controller.config();
    let limit = kordlet_domain::config::steer_limit(&config.flags, &config.domain);
    let reason = live::blocking(move || {
        Ok(render::steer_block_reason_limited(&job, limit, || {
            !probe.tail(&id, 1).is_empty()
        }))
    })
    .await?;
    if let Some(reason) = reason {
        return Err(ApiError::Conflict(reason));
    }
    let reply = state
        .controller
        .submit_detailed(steer_submission(identity, job_id, &request))
        .await
        .map_err(submit_error)?;
    let after = live::snapshot(state);
    let job = after.job(job_id).ok_or(ApiError::NotFound)?;
    let steer = steer_item(&reply, &job, &request);
    let view = live::blocking(move || Ok(after.view_of(&job))).await?;
    Ok(json!({"steer": steer, "job": view}))
}

/// The steering item the answer shows: the one the decider named, else the newest item of the job that carries the
/// request's key, else the newest item.
fn steer_item(reply: &Reply, job: &Value, request: &SteerRequest) -> Value {
    if let Reply::V1(value) = reply
        && let Some(steer) = value.get("steer").filter(|s| s.is_object())
    {
        return render::public_steer(steer);
    }
    let items = job
        .get("steering")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    items
        .iter()
        .rev()
        .find(|s| request.key.is_some() && s.get("key").and_then(Value::as_str) == request.key.as_deref())
        .or_else(|| items.last())
        .map_or(Value::Null, render::public_steer)
}

async fn handle_jobs(State(state): State<AppState>, identity: Identity, request: Request) -> Response {
    match jobs_route(&state, &identity, request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

async fn jobs_route(state: &AppState, identity: &Identity, request: Request) -> Result<Response, ApiError> {
    owner_or_brain(identity)?;
    let (parts, body) = request.into_parts();
    let route: Vec<&str> = parts.uri.path().trim_matches('/').split('/').skip(3).collect();
    let query = Query::parse(parts.uri.query());
    if parts.method == Method::GET && route.len() == 2 && route[1] == "transcript" {
        return job_transcript(state, identity, route[0], &query).await;
    }
    if parts.method == Method::POST && route.len() == 2 && route[1] == "steer" {
        let snapshot = live::snapshot(state);
        owned(state, identity, &snapshot, true, route[0], "runs:message")?;
        let value = read_v1_json(&parts.headers, body, state.cfg.max_json).await?;
        return Ok(json_reply(
            StatusCode::OK,
            &steer(state, identity, route[0], &value).await?,
        ));
    }
    Err(ApiError::UnknownRoute)
}

async fn job_transcript(
    state: &AppState,
    identity: &Identity,
    job_id: &str,
    query: &Query,
) -> Result<Response, ApiError> {
    let snapshot = live::snapshot(state);
    owned(state, identity, &snapshot, true, job_id, "runs:read")?;
    if query.first("format") == Some("md") {
        let id = job_id.to_string();
        let text = live::blocking(move || Ok(render::transcript_markdown(&snapshot, Some(&id), None))).await?;
        return Ok(markdown_reply(text.ok_or(ApiError::NotFound)?, job_id));
    }
    let after = query.number("after")?;
    let limit = query.number("limit")?;
    let id = job_id.to_string();
    let answer = live::blocking(move || {
        let job = snapshot
            .job_doc(&id)
            .ok_or(JournalError::Invalid("unknown job".into()))?;
        let (entries, next) = page(
            snapshot
                .transcripts()
                .after(after, Some(&id), None, if limit == 0 { 500 } else { limit })?,
            after,
        );
        Ok(json!({"job": snapshot.view_of(&job), "entries": entries, "next_after": next}))
    })
    .await?;
    Ok(json_reply(StatusCode::OK, &answer))
}

async fn handle_run_transcript(State(state): State<AppState>, identity: Identity, request: Request) -> Response {
    match run_transcript_route(&state, &identity, request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

async fn run_transcript_route(state: &AppState, identity: &Identity, request: Request) -> Result<Response, ApiError> {
    owner_or_brain(identity)?;
    let parts = request.into_parts().0;
    let route: Vec<&str> = parts.uri.path().trim_matches('/').split('/').skip(3).collect();
    if parts.method != Method::GET || route.len() != 2 {
        return Err(ApiError::UnknownRoute);
    }
    let run_id = route[0];
    let query = Query::parse(parts.uri.query());
    let snapshot = live::snapshot(state);
    owned(state, identity, &snapshot, false, run_id, "runs:read")?;
    if query.first("format") == Some("md") {
        let id = run_id.to_string();
        let text = live::blocking(move || Ok(render::transcript_markdown(&snapshot, None, Some(&id)))).await?;
        return Ok(markdown_reply(text.ok_or(ApiError::NotFound)?, run_id));
    }
    let after = query.number("after")?;
    let limit = query.number("limit")?;
    let id = run_id.to_string();
    let answer = live::blocking(move || {
        let (entries, next) = page(
            snapshot
                .transcripts()
                .after(after, None, Some(&id), if limit == 0 { 500 } else { limit })?,
            after,
        );
        Ok(json!({"entries": entries, "next_after": next}))
    })
    .await?;
    Ok(json_reply(StatusCode::OK, &answer))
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
        .route("/api/v1/jobs", any(handle_jobs))
        .route("/api/v1/jobs/{*rest}", any(handle_jobs))
        .route("/api/v1/runs/{id}/transcript", any(handle_run_transcript))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::live::testing::*;

    async fn harness() -> Harness {
        let mut docs = standard();
        docs.push(job(
            "job-t",
            "run-1",
            "running",
            json!({"stage": "test", "harness": null}),
        ));
        docs.push(job(
            "job-ev",
            "run-1",
            "running",
            json!({"evidence_only": true, "stage": "answer"}),
        ));
        let ten: Vec<Value> = (0..10)
            .map(|i| json!({"id": format!("steer-{i}"), "text": "t", "mode": "queue", "status": if i % 2 == 0 { "applied" } else { "pending" }, "created_at": iso(-50)}))
            .collect();
        docs.push(job("job-cap", "run-1", "running", json!({"steering": ten})));
        let prior = json!([{"id": "steer-9", "key": "k1", "text": "Focus on the API first", "mode": "interrupt", "status": "pending", "created_at": iso(-30)}]);
        docs.push(job(
            "job-prior",
            "run-1",
            "succeeded",
            json!({"steering": prior, "completed_at": iso(-20)}),
        ));
        let leases = ["job-1", "job-4", "job-t", "job-ev", "job-cap"].map(lease).to_vec();
        Harness::start(docs, leases).await
    }

    fn seed(h: &Harness) {
        h.upsert(
            "job-1",
            "run-1",
            vec![
                entry("s1", "system", -100, json!({"text": "Session started"})),
                entry("t1", "tool", -90, json!({"tool": {"name": "Bash", "title": "npm test", "input": "{\"command\": \"npm test\"}"}, "status": "ok", "output": "3 passed"})),
                entry("m1", "message", -80, json!({"text": "All green."})),
                entry("c1", "command", -70, json!({"tool": {"title": "cargo fmt --check"}, "status": "ok", "exit_code": 0, "output": "fine"})),
            ],
        );
        h.upsert(
            "job-3",
            "run-1",
            vec![entry("p1", "message", -300, json!({"text": "The plan"}))],
        );
        h.upsert(
            "job-4",
            "run-2",
            vec![entry("o1", "message", -10, json!({"text": "Other project"}))],
        );
    }

    #[tokio::test]
    async fn a_job_transcript_pages_by_the_cursor_v1_clients_hold() {
        let h = harness().await;
        seed(&h);
        let all = json_of(&h.get("/api/v1/jobs/job-1/transcript", Some(ADMIN)).await);
        let seqs: Vec<i64> = all["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2, 3, 4]);
        assert_eq!(all["next_after"], json!(4));
        assert_eq!(all["job"]["id"], json!("job-1"));
        assert_eq!(
            all["job"]["counts"],
            json!({"messages": 1, "tools": 1, "edits": 0, "errors": 0})
        );
        assert_eq!(all["job"]["activity"], json!("ran `cargo fmt --check`"));
        let later = json_of(&h.get("/api/v1/jobs/job-1/transcript?after=2", Some(ADMIN)).await);
        let ids: Vec<&str> = later["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["m1", "c1"]);
        let first = json_of(&h.get("/api/v1/jobs/job-1/transcript?limit=2", Some(ADMIN)).await);
        assert_eq!(first["entries"].as_array().unwrap().len(), 2);
        assert_eq!(first["next_after"], json!(2));
        let empty = json_of(&h.get("/api/v1/jobs/job-1/transcript?after=4", Some(ADMIN)).await);
        assert_eq!(empty["entries"], json!([]));
        assert_eq!(empty["next_after"], json!(4), "an empty page keeps the cursor");
        let negative = json_of(
            &h.get("/api/v1/jobs/job-1/transcript?after=-9&limit=0", Some(ADMIN))
                .await,
        );
        assert_eq!(
            negative["entries"].as_array().unwrap().len(),
            4,
            "a negative cursor is zero and no limit is 500"
        );
        let bad = h.get("/api/v1/jobs/job-1/transcript?after=x", Some(ADMIN)).await;
        assert_eq!(bad.status.as_u16(), 400);
        assert_eq!(json_of(&bad), json!({"error": "after must be an integer"}));
        let bad = h.get("/api/v1/jobs/job-1/transcript?limit=1.5", Some(ADMIN)).await;
        assert_eq!(json_of(&bad), json!({"error": "limit must be an integer"}));
        let tool = &all["entries"][1];
        assert_eq!(tool["tool"]["name"], json!("Bash"));
        assert_eq!(tool["run_id"], json!("run-1"));
        h.stop().await;
    }

    #[tokio::test]
    async fn a_run_transcript_spans_the_jobs_of_the_run() {
        let h = harness().await;
        seed(&h);
        let run = json_of(&h.get("/api/v1/runs/run-1/transcript", Some(ADMIN)).await);
        let ids: Vec<&str> = run["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["s1", "t1", "m1", "c1", "p1"],
            "every job of run-1, in cursor order, and no other run"
        );
        assert_eq!(run["next_after"], json!(5));
        assert!(run.get("job").is_none());
        let page = json_of(
            &h.get("/api/v1/runs/run-1/transcript?after=4&limit=1", Some(ADMIN))
                .await,
        );
        assert_eq!(page["entries"][0]["id"], json!("p1"));
        h.stop().await;
    }

    #[tokio::test]
    async fn the_markdown_export_is_a_download() {
        let h = harness().await;
        seed(&h);
        let job = h.get("/api/v1/jobs/job-1/transcript?format=md", Some(ADMIN)).await;
        assert_eq!(job.status.as_u16(), 200);
        assert_eq!(job.headers["content-type"], "text/markdown; charset=utf-8");
        assert_eq!(
            job.headers["content-disposition"],
            "attachment; filename=\"kordlet-job-1.md\""
        );
        let text = String::from_utf8(job.body.to_vec()).unwrap();
        assert!(
            text.starts_with("# Add CSV export\n\nRun `run-1` · project `demo` · status implementing\n"),
            "{text}"
        );
        assert!(text.contains("## Implement (implement)\n\nCodex · host-a · running\n"));
        assert!(text.contains("**Bash** npm test — ok"));
        assert!(text.contains("~~~~\n3 passed\n~~~~"));
        assert!(text.contains("All green."));
        assert!(!text.contains("## Conversation"), "a job export has no conversation");
        let run = h.get("/api/v1/runs/run-1/transcript?format=md", Some(ADMIN)).await;
        assert_eq!(
            run.headers["content-disposition"],
            "attachment; filename=\"kordlet-run-1.md\""
        );
        let text = String::from_utf8(run.body.to_vec()).unwrap();
        assert!(text.contains("## Conversation"));
        assert!(
            text.contains("## Implement (plan)"),
            "a job of the run with a transcript"
        );
        assert!(
            !text.contains("(test)"),
            "a job without entries is left out of a run export"
        );
        h.stop().await;
    }

    fn store(dir: &Path) -> kordlet_journal::transcript::TranscriptStore {
        kordlet_journal::transcript::TranscriptStore::open(dir, Pragmas::transcript()).unwrap()
    }

    #[test]
    fn a_data_directory_with_no_transcript_reads_as_empty_until_one_exists() {
        let dir = tempfile::tempdir().unwrap();
        let reader = Transcripts::open(dir.path());
        assert!(reader.after(0, None, None, 10).unwrap().is_empty());
        assert!(reader.tail("job", 5).unwrap().is_empty());
        assert_eq!(reader.counts("job").unwrap(), render::Counts::default());
        assert_eq!(reader.v1_seq().unwrap(), 0);
        let writer = store(dir.path());
        writer
            .upsert("job", "run", vec![json!({"id": "a", "kind": "message", "text": "hi"})])
            .unwrap();
        assert!(
            reader.tail("job", 5).unwrap().is_empty(),
            "this reader was made before the file existed"
        );
        let reader = reader.refreshed(dir.path());
        assert_eq!(reader.tail("job", 5).unwrap().len(), 1);
        assert_eq!(reader.v1_seq().unwrap(), 1);
    }

    #[test]
    fn what_goes_out_whole_is_scrubbed_and_what_a_renderer_picks_from_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store(dir.path());
        let secret = ["Authorization: Bearer ", "abcdefghijklmnopqrstuvwxyz0123456789ABCD"].concat();
        writer
            .upsert(
                "job",
                "run",
                vec![json!({"id": "a", "kind": "message", "text": secret})],
            )
            .unwrap();
        let reader = Transcripts::open(dir.path());
        let sent = reader.after(0, Some("job"), None, 10).unwrap();
        assert!(!sent[0]["text"].as_str().unwrap().contains("abcdefghijklmnopqrstuvwxyz"));
        let raw = reader.after_raw(0, Some("job"), None, 10).unwrap();
        assert!(raw[0]["text"].as_str().unwrap().contains("abcdefghijklmnopqrstuvwxyz"));
        let tail = reader.tail("job", 1).unwrap();
        assert_eq!(tail[0]["text"], raw[0]["text"]);
        assert_eq!(
            (sent[0]["seq"].as_i64(), sent[0]["job_id"].as_str()),
            (Some(1), Some("job"))
        );
        // A renderer shows only what it scrubbed.
        let tile = render::describe(Some(&render::scrub_entry(&tail[0])));
        assert!(!tile.contains("abcdefghijklmnopqrstuvwxyz"), "{tile}");
    }

    // Compacted entries (`retention.transcripts`) read exactly as before through every reader of the live routes:
    // pages by the v1 cursor (scrubbed and raw), the tail the renderers and the markdown download use, the counters
    // and the cursor itself.
    #[test]
    fn compacted_entries_read_as_before_through_every_route_reader() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store(dir.path());
        let secret = ["Authorization: Bearer ", "abcdefghijklmnopqrstuvwxyz0123456789ABCD"].concat();
        writer
            .upsert(
                "job",
                "run",
                vec![
                    json!({"id": "a", "kind": "message", "text": secret}),
                    json!({"id": "b", "kind": "tool", "status": "completed", "tool": {"name": "Bash"}}),
                    json!({"id": "c", "kind": "tool", "status": "running", "tool": {"name": "Read"}}),
                ],
            )
            .unwrap();
        let reader = Transcripts::open(dir.path());
        let before = (
            reader.after(0, None, None, 10).unwrap(),
            reader.after_raw(0, Some("job"), None, 10).unwrap(),
            reader.tail("job", 10).unwrap(),
            reader.counts("job").unwrap(),
            reader.v1_seq().unwrap(),
        );
        let cas = kordlet_journal::cas::Cas::open(&dir.path().join("cas")).unwrap();
        let compacted = writer.compact_run(&cas, "run", 100, 1).unwrap().unwrap();
        assert_eq!(compacted.entries, 3);
        for reader in [reader, Transcripts::open(dir.path())] {
            let after = (
                reader.after(0, None, None, 10).unwrap(),
                reader.after_raw(0, Some("job"), None, 10).unwrap(),
                reader.tail("job", 10).unwrap(),
                reader.counts("job").unwrap(),
                reader.v1_seq().unwrap(),
            );
            assert_eq!(after, before);
        }
        assert!(
            !before.0[0]["text"]
                .as_str()
                .unwrap()
                .contains("abcdefghijklmnopqrstuvwxyz"),
            "still scrubbed"
        );
    }

    #[test]
    fn pages_are_clamped_and_ordered_by_the_v1_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let writer = store(dir.path());
        let entries: Vec<Value> = (0..1100)
            .map(|i| json!({"id": format!("e{i}"), "kind": "message"}))
            .collect();
        writer.upsert("job", "run", entries).unwrap();
        let reader = Transcripts::open(dir.path());
        assert_eq!(
            reader.after(0, None, None, 5000).unwrap().len(),
            1000,
            "at most a thousand"
        );
        assert_eq!(reader.after(0, None, None, 0).unwrap().len(), 1, "at least one");
        assert_eq!(reader.after(0, None, None, -4).unwrap().len(), 1);
        let page = reader.after(1050, Some("job"), Some("run"), 500).unwrap();
        assert_eq!(page.len(), 50);
        assert_eq!(page[0]["seq"], json!(1051));
        assert!(reader.after(0, Some("other"), None, 10).unwrap().is_empty());
        assert!(reader.after(0, None, Some("other"), 10).unwrap().is_empty());
        let tail = reader.tail("job", 3).unwrap();
        let seqs: Vec<i64> = tail.iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs, [1098, 1099, 1100], "the newest, oldest first");
        assert_eq!(reader.counts("job").unwrap().messages, 1100);
    }

    #[test]
    fn download_names_keep_safe_characters_and_at_most_eighty() {
        assert_eq!(download_name("run-1"), "kordlet-run-1.md");
        assert_eq!(download_name("a b/c\"d.e_f"), "kordlet-abcd.e_f.md");
        assert_eq!(download_name(&"x".repeat(200)).len(), "kordlet-.md".len() + 80);
    }

    #[tokio::test]
    async fn unknown_ids_and_foreign_projects_are_refused_before_anything_is_read() {
        let h = harness().await;
        seed(&h);
        for path in [
            "/api/v1/jobs/nope/transcript",
            "/api/v1/runs/nope/transcript",
            "/api/v1/jobs/nope/transcript?format=md",
        ] {
            let reply = h.get(path, Some(ADMIN)).await;
            assert_eq!(reply.status.as_u16(), 404, "{path}");
            assert_eq!(json_of(&reply), json!({"error": "Not found"}));
        }
        let ok = h.get("/api/v1/jobs/job-1/transcript", Some(BRAIN)).await;
        assert_eq!(ok.status.as_u16(), 200, "a brain with runs:read on the project");
        let foreign = h.get("/api/v1/jobs/job-4/transcript", Some(BRAIN)).await;
        assert_eq!(foreign.status.as_u16(), 403);
        assert_eq!(
            json_of(&foreign),
            json!({"error": "Project is outside brain credential scope"})
        );
        let foreign = h.get("/api/v1/runs/run-2/transcript?format=md", Some(BRAIN)).await;
        assert_eq!(foreign.status.as_u16(), 403);
        let wide = h.get("/api/v1/jobs/job-4/transcript", Some(READER)).await;
        assert_eq!(wide.status.as_u16(), 200);
        let mute = h.get("/api/v1/jobs/job-1/transcript", Some(MUTE)).await;
        assert_eq!(
            json_of(&mute),
            json!({"error": "Brain credential lacks scope: runs:read"})
        );
        let worker = h.get("/api/v1/runs/run-1/transcript", Some(WORKER)).await;
        assert_eq!(worker.status.as_u16(), 403);
        assert_eq!(
            json_of(&worker),
            json!({"error": "Live agent feeds require owner access"})
        );
        assert_eq!(h.get("/api/v1/jobs/job-1/transcript", None).await.status.as_u16(), 403);
        h.stop().await;
    }

    #[tokio::test]
    async fn other_methods_and_paths_under_jobs_are_unknown_routes() {
        let h = harness().await;
        for (method, path) in [
            (Method::POST, "/api/v1/jobs/job-1/transcript"),
            (Method::GET, "/api/v1/jobs/job-1"),
            (Method::GET, "/api/v1/jobs"),
            (Method::GET, "/api/v1/jobs/job-1/steer"),
            (Method::DELETE, "/api/v1/runs/run-1/transcript"),
        ] {
            let reply = h.call(method.clone(), path, Some(ADMIN), Some(json!({}))).await;
            assert_eq!(reply.status.as_u16(), 404, "{method} {path}");
            assert_eq!(json_of(&reply), json!({"error": "Unknown route"}));
        }
        let worker = h.get("/api/v1/jobs/job-1", Some(WORKER)).await;
        assert_eq!(
            worker.status.as_u16(),
            403,
            "a worker is refused before the route is looked at"
        );
        h.stop().await;
    }

    #[tokio::test]
    async fn text_a_worker_let_through_is_scrubbed_on_the_way_out() {
        let h = harness().await;
        let planted = kordlet_secrets::canary::corpus(&mut kordlet_secrets::sign::OsEntropy);
        let entries = planted
            .iter()
            .enumerate()
            .map(|(i, p)| {
                entry(
                    &format!("c{i}"),
                    "message",
                    -5,
                    json!({"text": p.text, "output": p.text}),
                )
            })
            .collect();
        h.upsert("job-1", "run-1", entries);
        let mut all = String::new();
        for path in [
            "/api/v1/jobs/job-1/transcript",
            "/api/v1/runs/run-1/transcript",
            "/api/v1/jobs/job-1/transcript?format=md",
            "/api/v1/live",
        ] {
            all.push_str(std::str::from_utf8(&h.get(path, Some(ADMIN)).await.body).unwrap());
        }
        let leaks = kordlet_secrets::canary::find_planted(&all, &planted);
        assert!(leaks.is_empty(), "leaked: {leaks:?}");
        h.stop().await;
    }

    #[test]
    fn a_steering_request_is_checked_in_v1s_order() {
        let body = |v: Value| v.as_object().cloned().unwrap();
        let ok = steer_request(&body(json!({"text": "  Focus on the API  "}))).unwrap();
        assert_eq!(
            ok,
            SteerRequest {
                text: "Focus on the API".into(),
                mode: "queue".into(),
                key: None,
                attachments: vec![],
            }
        );
        let full = steer_request(&body(json!({"text": "x", "mode": "interrupt", "idempotency_key": "k"}))).unwrap();
        assert_eq!((full.mode.as_str(), full.key.as_deref()), ("interrupt", Some("k")));
        assert!(steer_request(&body(json!({"text": "x".repeat(8000)}))).is_ok());
        let cases = [
            (json!({}), "Steering text must contain 1–8000 characters"),
            (json!({"text": "   "}), "Steering text must contain 1–8000 characters"),
            (json!({"text": 5}), "Steering text must contain 1–8000 characters"),
            (
                json!({"text": "x".repeat(8001), "mode": "bad"}),
                "Steering text must contain 1–8000 characters",
            ),
            (
                json!({"text": "x", "mode": "redirect"}),
                "Steering mode must be queue or interrupt",
            ),
            (
                json!({"text": "x", "mode": null}),
                "Steering mode must be queue or interrupt",
            ),
            (
                json!({"text": "x", "mode": "queue", "idempotency_key": ""}),
                "Invalid idempotency_key",
            ),
            (json!({"text": "x", "idempotency_key": 7}), "Invalid idempotency_key"),
            (
                json!({"text": "x", "idempotency_key": "k".repeat(161)}),
                "Invalid idempotency_key",
            ),
        ];
        for (value, message) in cases {
            assert_eq!(
                steer_request(&body(value.clone())).unwrap_err(),
                ApiError::BadRequest(message.into()),
                "{value}"
            );
        }
        assert!(steer_request(&body(json!({"text": "x", "idempotency_key": null}))).is_ok());
    }

    #[test]
    fn a_steering_request_becomes_a_command_to_the_writer() {
        let request = SteerRequest {
            text: "Focus".into(),
            mode: "interrupt".into(),
            key: Some("k1".into()),
            attachments: vec![],
        };
        let owner = steer_submission(&Harness::owner(), "job-1", &request);
        assert_eq!(owner.actor, Actor::new("owner"));
        let Command::Operator(OperatorCmd::Steer { job_id, body }) = &owner.command else {
            panic!("not a steer command");
        };
        assert_eq!(job_id, "job-1");
        assert_eq!(
            Value::Object(body.clone()),
            json!({"text": "Focus", "mode": "interrupt", "idempotency_key": "k1"})
        );
        let brain = Identity {
            role: Role::Brain,
            name: Some("brain".into()),
        };
        let queued = steer_submission(
            &brain,
            "job-1",
            &SteerRequest {
                text: "x".into(),
                mode: "queue".into(),
                key: None,
                attachments: vec![],
            },
        );
        assert_eq!(queued.actor, Actor::new("brain:brain"));
        let Command::Operator(OperatorCmd::Steer { body, .. }) = &queued.command else {
            panic!("not a steer command");
        };
        assert!(!body.contains_key("idempotency_key"));
    }

    #[test]
    fn the_answer_names_the_steering_the_decider_recorded() {
        let request = SteerRequest {
            text: "x".into(),
            mode: "queue".into(),
            key: Some("k".into()),
            attachments: vec![],
        };
        let job = json!({"steering": [
            {"id": "a", "key": "other", "text": "1", "status": "applied"},
            {"id": "b", "key": "k", "text": "2", "mode": "queue", "status": "pending", "created_at": "t"}]});
        let named = Reply::V1(json!({"steer": {"id": "z", "text": "named", "key": "k"}}));
        assert_eq!(
            steer_item(&named, &job, &request),
            json!({"id": "z", "text": "named"}),
            "the key stays private"
        );
        let by_key = steer_item(&Reply::Empty, &job, &request);
        assert_eq!(
            by_key,
            json!({"id": "b", "text": "2", "mode": "queue", "status": "pending", "created_at": "t"})
        );
        let keyless = SteerRequest { key: None, ..request };
        assert_eq!(
            steer_item(&Reply::Empty, &job, &keyless)["id"],
            json!("b"),
            "else the newest item"
        );
        assert_eq!(steer_item(&Reply::Empty, &json!({}), &keyless), Value::Null);
    }

    async fn steer_with(h: &Harness, job: &str, token: &str, body: Value) -> (u16, Value) {
        let reply = h.post(&format!("/api/v1/jobs/{job}/steer"), Some(token), body).await;
        (reply.status.as_u16(), json_of(&reply))
    }

    #[tokio::test]
    async fn steering_is_refused_for_every_reason_v1_names_in_v1s_order() {
        let h = harness().await;
        let say = json!({"text": "Focus on the API first"});
        let conflict = |reason: &str| (409, json!({"error": reason}));
        // No job has reported a transcript yet: that reason comes last, after the ones about the job itself.
        assert_eq!(
            steer_with(&h, "job-2", ADMIN, say.clone()).await,
            conflict("The agent is not running")
        );
        assert_eq!(
            steer_with(&h, "job-t", ADMIN, say.clone()).await,
            conflict("Trusted command stages cannot be steered")
        );
        assert_eq!(
            steer_with(&h, "job-ev", ADMIN, say.clone()).await,
            conflict("Context-only answers cannot be steered")
        );
        assert_eq!(
            steer_with(&h, "job-cap", ADMIN, say.clone()).await,
            conflict("This agent already received the maximum of 10 steering messages"),
            "the eleventh steer is refused"
        );
        assert_eq!(
            steer_with(&h, "job-1", ADMIN, say.clone()).await,
            conflict("This worker has not reported a live session yet")
        );
        h.stop().await;
    }

    #[tokio::test]
    async fn steering_checks_the_caller_and_the_job_before_the_body() {
        let h = harness().await;
        seed(&h);
        let say = json!({"text": "Focus"});
        let bad = json!({"text": ""});
        assert_eq!(
            steer_with(&h, "nope", ADMIN, bad.clone()).await,
            (404, json!({"error": "Not found"})),
            "an unknown job is first"
        );
        assert_eq!(
            steer_with(&h, "job-1", ADMIN, bad.clone()).await,
            (400, json!({"error": "Steering text must contain 1–8000 characters"}))
        );
        assert_eq!(
            steer_with(&h, "job-1", WORKER, say.clone()).await,
            (403, json!({"error": "Live agent feeds require owner access"}))
        );
        assert_eq!(
            steer_with(&h, "job-1", READER, say.clone()).await,
            (403, json!({"error": "Brain credential lacks scope: runs:message"})),
            "runs:read is not enough to steer"
        );
        assert_eq!(
            steer_with(&h, "job-4", BRAIN, say.clone()).await,
            (403, json!({"error": "Project is outside brain credential scope"}))
        );
        assert_eq!(steer_with(&h, "job-1", MUTE, say).await.0, 403);
        let no_cred = h.post("/api/v1/jobs/job-1/steer", None, json!({"text": "x"})).await;
        assert_eq!(no_cred.status.as_u16(), 403);
        h.stop().await;
    }

    #[tokio::test]
    async fn a_repeated_idempotency_key_replays_the_first_steering_even_when_the_job_has_finished() {
        let h = harness().await;
        let (status, body) = steer_with(
            &h,
            "job-prior",
            ADMIN,
            json!({"text": "Focus on the API first", "mode": "interrupt", "idempotency_key": "k1"}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["steer"]["id"], json!("steer-9"));
        assert_eq!(body["steer"]["mode"], json!("interrupt"));
        assert!(body["steer"].get("key").is_none(), "the key is not public");
        assert_eq!(body["job"]["id"], json!("job-prior"));
        assert_eq!(body["job"]["steering"][0]["id"], json!("steer-9"));
        assert_eq!(body["job"]["steerable"], json!(false));
        h.stop().await;
    }
}
