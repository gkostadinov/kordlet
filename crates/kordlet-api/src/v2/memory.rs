//! The owner's memory API (`BUILD_PLAN` P6-05): `GET /api/v2/memory/search`, `/memory/facts/<id>`,
//! `/memory/disputes` and `/memory/notes`, `POST /api/v2/memory/import/knowledge` (notes the owner's machine read
//! from a directory), `POST /api/v2/memory/import/history` (v1 session-history rows the owner's machine read from v1's
//! state, which become episodes of their projects) and `GET /api/v2/memory/export/knowledge` (the notes memory
//! generates), and the owner's
//! preferences (P6-03: `GET /api/v2/memory/preferences`, `POST /api/v2/memory/preferences/<id>/confirm`), and the
//! owner's corrections (P6-01: `POST /api/v2/memory/facts/<id>/invalidate` with a reason, `.../purge`), over the
//! controller's `memory.db`. Owner only; a session reads memory
//! through the MCP tools of its participant token, under its own scope (`crate::mcp::tools_v2`).
//!
//! A controller that opened no memory store answers `memory_unavailable`.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use http::HeaderMap;
use http::StatusCode;
use kordlet_memory::acl::{Principal, Scope};
use kordlet_memory::asof::AsOf;
use kordlet_memory::facts::{Fact, Memory, Note};
use kordlet_memory::import::knowledge::{NoteFile, note_name_ok};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::{ApiError, V2Error, json_reply};
use crate::state::{AppState, MemoryStore};

/// The most hits, notes or disputes one answer holds.
pub const MAX_LIMIT: usize = 50;

/// A fact as the API shows it.
pub fn fact_json(f: &Fact) -> Value {
    json!({
        "id": f.id, "scope": f.scope.key(), "subject": f.subject, "statement": f.statement,
        "trust": f.trust.as_str(), "sensitivity": f.sensitivity,
        "believed_from_us": f.system.0, "believed_to_us": f.system.1,
        "holds_from_us": f.world.0, "holds_to_us": f.world.1,
        "supersedes": f.supersedes, "disputed_with": f.disputed_with,
    })
}

/// A note as the API shows it.
pub fn note_json(n: &Note) -> Value {
    json!({"id": n.id, "scope": n.scope.key(), "subject": n.subject, "text": n.text, "author": n.author, "at_us": n.at_us})
}

/// The memory store, or the coded refusal of a controller without one.
pub fn store(state: &AppState) -> Result<MemoryStore, V2Error> {
    state.services.memory.clone().ok_or_else(|| {
        V2Error::coded(
            ApiError::Conflict("Memory is not available on this controller".into()),
            "memory_unavailable",
        )
    })
}

/// A limit from 1 to [`MAX_LIMIT`], `default` when absent.
pub fn limit(raw: Option<usize>, default: usize) -> Result<usize, ApiError> {
    match raw {
        None => Ok(default),
        Some(n) if (1..=MAX_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::BadRequest(format!("limit must be 1–{MAX_LIMIT}"))),
    }
}

/// A search question: 1 to 500 characters, no control character.
pub fn question(raw: &str) -> Result<String, ApiError> {
    let q = raw.trim();
    if q.is_empty() || q.chars().count() > 500 || q.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("q must be 1–500 printable characters".into()));
    }
    Ok(q.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    q: String,
    limit: Option<usize>,
}

async fn get_search(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<SearchQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let (question, limit) = (question(&q.q)?, limit(q.limit, 10)?);
    let now = state.auth.now().0;
    let hits = store(&state)?
        .with(move |m| kordlet_memory::retrieve::search(m, &Principal::Owner, &question, AsOf::now(now), limit))
        .await?;
    let items: Vec<Value> = hits
        .iter()
        .map(|h| json!({"fact": fact_json(&h.fact), "rank": h.rank}))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

async fn get_fact(
    State(state): State<AppState>,
    caller: Identity,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let fact = store(&state)?
        .with(move |m| m.get(&id))
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(json_reply(StatusCode::OK, &fact_json(&fact)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<usize>,
    scope: Option<String>,
}

async fn get_disputes(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    if q.scope.is_some() {
        return Err(ApiError::BadRequest("disputes take no scope".into()).into());
    }
    let limit = limit(q.limit, MAX_LIMIT)?;
    let pairs = store(&state)?.with(move |m| m.disputes(limit)).await?;
    let items: Vec<Value> = pairs
        .iter()
        .map(|(a, b)| json!({"facts": [fact_json(a), fact_json(b)]}))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

async fn get_notes(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let limit = limit(q.limit, MAX_LIMIT)?;
    let scope = match q.scope.as_deref() {
        None => None,
        Some(s) => Some(Scope::parse(s).ok_or_else(|| ApiError::BadRequest("Unknown memory scope".into()))?),
    };
    let notes = store(&state)?
        .with(move |m| m.notes(&Principal::Owner, scope.as_ref(), limit))
        .await?
        .map_err(|_| ApiError::Internal)?;
    let items: Vec<Value> = notes.iter().map(note_json).collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

/// The most notes one import carries.
pub const MAX_IMPORT_NOTES: usize = 500;
/// The most bytes of one note.
pub const MAX_NOTE_BYTES: usize = 256 * 1024;

/// The scope an import or export is for: `global` (the default) or `project:<id>`.
fn knowledge_scope(raw: Option<&str>) -> Result<Scope, ApiError> {
    match raw {
        None => Ok(Scope::Global),
        Some(s) => match Scope::parse(s) {
            Some(scope @ (Scope::Global | Scope::Project(_))) => Ok(scope),
            _ => Err(ApiError::BadRequest("scope is global or project:<id>".into())),
        },
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportNote {
    name: String,
    text: String,
    modified_us: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportBody {
    dir_name: String,
    notes: Vec<ImportNote>,
    scope: Option<String>,
}

async fn post_import_knowledge(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<ImportBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let scope = knowledge_scope(body.scope.as_deref())?;
    let dir_name = body.dir_name.trim().to_string();
    if dir_name.is_empty()
        || dir_name.len() > 200
        || dir_name.contains(['/', '\\'])
        || dir_name.chars().any(char::is_control)
    {
        return Err(ApiError::BadRequest("dir_name is the directory's own name".into()).into());
    }
    if body.notes.is_empty() || body.notes.len() > MAX_IMPORT_NOTES {
        return Err(ApiError::BadRequest(format!("an import carries 1–{MAX_IMPORT_NOTES} notes")).into());
    }
    let now = state.auth.now().0;
    let mut notes = Vec::with_capacity(body.notes.len());
    for n in body.notes {
        if !note_name_ok(&n.name) || n.text.len() > MAX_NOTE_BYTES {
            return Err(ApiError::BadRequest(format!(
                "{:?} is not a note (<name>.md, at most {MAX_NOTE_BYTES} bytes)",
                n.name
            ))
            .into());
        }
        notes.push(NoteFile {
            name: n.name,
            bytes: n.text.into_bytes(),
            modified_us: n.modified_us.filter(|t| *t > 0 && *t <= now).unwrap_or(now),
        });
    }
    let imported = store(&state)?
        .with(move |m| kordlet_memory::import::knowledge::import_notes(m, &dir_name, &notes, &scope, now))
        .await?
        .map_err(ApiError::BadRequest)?;
    Ok(json_reply(
        StatusCode::OK,
        &json!({"added": imported.added, "unchanged": imported.unchanged, "disputes": imported.disputes,
            "candidates": imported.candidates}),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryBody {
    rows: Vec<Value>,
}

/// Imports v1 session-history rows into `m`: 1 to [`kordlet_memory::import::history::MAX_ROWS`] rows, each validated
/// whole (a row with any field beyond the history fields is refused and counted, never stored in part).
pub fn import_history(m: &Memory, rows: &[Value]) -> Result<Value, ApiError> {
    use kordlet_memory::import::history::{MAX_ROWS, import_rows};
    if rows.is_empty() || rows.len() > MAX_ROWS {
        return Err(ApiError::BadRequest(format!("an import carries 1–{MAX_ROWS} rows")));
    }
    let got = import_rows(m.conn(), rows).map_err(|_| ApiError::Internal)?;
    Ok(json!({"added": got.added, "updated": got.updated, "unchanged": got.unchanged, "refused": got.refused}))
}

async fn post_import_history(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    axum::Json(body): axum::Json<HistoryBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let answer = store(&state)?.with(move |m| import_history(m, &body.rows)).await??;
    Ok(json_reply(StatusCode::OK, &answer))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportQuery {
    scope: Option<String>,
}

async fn get_export_knowledge(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ExportQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    let scope = knowledge_scope(q.scope.as_deref())?;
    let now = state.auth.now().0;
    let files = store(&state)?
        .with(move |m| kordlet_memory::export::render(m, &scope, now))
        .await?
        .map_err(|_| ApiError::Internal)?;
    let files: Vec<Value> = files
        .into_iter()
        .map(|(name, text)| json!({"name": name, "text": text}))
        .collect();
    Ok(json_reply(StatusCode::OK, &json!({"files": files})))
}

/// An owner preference waiting for a confirm, as the API shows it: the verbatim quote and where it came from.
pub fn preference_json(p: &kordlet_memory::continuity::StoredPreference) -> Value {
    json!({"id": p.id, "scope": p.scope.key(), "quote": p.quote, "source": p.source, "status": p.status,
        "fact_id": p.fact_id, "at_us": p.at_us})
}

async fn get_preferences(
    State(state): State<AppState>,
    caller: Identity,
    Query(q): Query<ListQuery>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    if q.scope.is_some() {
        return Err(ApiError::BadRequest("preferences take no scope".into()).into());
    }
    let limit = limit(q.limit, MAX_LIMIT)?;
    let items = store(&state)?
        .with(move |m| kordlet_memory::continuity::pending(m, limit))
        .await?;
    let items: Vec<Value> = items.iter().map(preference_json).collect();
    Ok(json_reply(StatusCode::OK, &json!({"items": items})))
}

/// The one-tap confirm (P6-03): the owner's preference becomes an owner-stated fact with its verbatim quote.
async fn post_confirm_preference(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    if id.len() > 64 || !id.starts_with("PR-") || id.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-') {
        return Err(ApiError::NotFound.into());
    }
    let now = state.auth.now().0;
    let fact = store(&state)?
        .with(move |m| kordlet_memory::continuity::confirm(m, &Principal::Owner, &id, now))
        .await?;
    match fact {
        Ok(fact) => Ok(json_reply(
            StatusCode::OK,
            &json!({"status": "confirmed", "fact_id": fact}),
        )),
        Err(kordlet_memory::facts::Rejected::Unknown) => Err(ApiError::NotFound.into()),
        Err(kordlet_memory::facts::Rejected::NotCurrent) => Err(V2Error::coded(
            ApiError::Conflict("This preference expired; it can no longer be confirmed".into()),
            "preference_expired",
        )),
        Err(_) => Err(ApiError::Internal.into()),
    }
}

/// A fact id as memory writes them (`F-` and twelve hex digits); anything else is not found.
fn fact_id_ok(id: &str) -> bool {
    id.len() <= 64 && id.starts_with("F-") && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The owner's correction of one fact (P6-01): it stops holding from `now` on (its world time ends), with the reason
/// in words, 1 to 500 characters. History keeps it: an as-of read before `now` still sees it.
pub fn invalidate_fact(m: &Memory, id: &str, reason: &str, now_us: i64) -> Result<Value, ApiError> {
    let reason = reason.trim();
    if !(1..=500).contains(&reason.chars().count()) {
        return Err(ApiError::BadRequest("reason must contain 1–500 characters".into()));
    }
    if !fact_id_ok(id) {
        return Err(ApiError::NotFound);
    }
    match m.invalidate(id, reason, now_us) {
        Ok(()) => Ok(json!({"status": "invalidated", "fact_id": id})),
        Err(kordlet_memory::facts::Rejected::Unknown) => Err(ApiError::NotFound),
        Err(_) => Err(ApiError::Internal),
    }
}

/// The owner's purge of one fact and every older wording it superseded (P6-01): their text and evidence are removed
/// and only a tombstone hash is left.
pub fn purge_fact(m: &Memory, id: &str) -> Result<Value, ApiError> {
    if !fact_id_ok(id) {
        return Err(ApiError::NotFound);
    }
    match m.purge(&Principal::Owner, id) {
        Ok(tombstone) => Ok(json!({"status": "purged", "fact_id": id, "tombstone": tombstone})),
        Err(kordlet_memory::facts::Rejected::Unknown) => Err(ApiError::NotFound),
        Err(_) => Err(ApiError::Internal),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvalidateBody {
    reason: String,
}

async fn post_invalidate_fact(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<InvalidateBody>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let now = state.auth.now().0;
    let answer = store(&state)?
        .with(move |m| invalidate_fact(m, &id, &body.reason, now))
        .await??;
    Ok(json_reply(StatusCode::OK, &answer))
}

async fn post_purge_fact(
    State(state): State<AppState>,
    caller: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, V2Error> {
    require_owner(&caller)?;
    super::approvals::require_mutation_headers(&state, &headers)?;
    let answer = store(&state)?.with(move |m| purge_fact(m, &id)).await??;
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
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new()
        .route("/api/v2/memory/search", get(get_search))
        .route("/api/v2/memory/facts/{id}", get(get_fact))
        .route("/api/v2/memory/disputes", get(get_disputes))
        .route("/api/v2/memory/notes", get(get_notes))
        .route("/api/v2/memory/import/knowledge", post(post_import_knowledge))
        .route("/api/v2/memory/import/history", post(post_import_history))
        .route("/api/v2/memory/export/knowledge", get(get_export_knowledge))
        .route("/api/v2/memory/preferences", get(get_preferences))
        .route("/api/v2/memory/preferences/{id}/confirm", post(post_confirm_preference))
        .route("/api/v2/memory/facts/{id}/invalidate", post(post_invalidate_fact))
        .route("/api/v2/memory/facts/{id}/purge", post(post_purge_fact))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u8) -> Value {
        json!({"session_key": format!("{n:02x}").repeat(32), "project": "demo", "provider": "codex",
            "machine": "studio", "source_session_id": format!("thread-{n}"), "project_path": "/Users/example/demo",
            "title": "Fix the login", "message_count": 3, "last_message_at": "2026-10-05T08:00:00Z",
            "updated_at": "2026-10-05T08:00:00Z"})
    }

    // P6-01: the owner corrects memory. An invalidated fact stops holding from then on (an as-of read before still
    // sees it); a purged one keeps only its tombstone. A malformed id is not found, an empty reason is refused.
    #[test]
    fn the_owner_invalidates_or_purges_a_fact() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
        let notes = [NoteFile {
            name: "build.md".into(),
            bytes: b"- The build uses cargo\n- The tests run with nextest\n".to_vec(),
            modified_us: 1_000,
        }];
        let scope = Scope::Global;
        kordlet_memory::import::knowledge::import_notes(&mem, "notes", &notes, &scope, 2_000).unwrap();
        let read = |at: i64| {
            mem.query(&Principal::Owner, &scope, None, AsOf { system: at, world: at })
                .unwrap()
                .into_iter()
                .map(|f| (f.id, f.statement))
                .collect::<Vec<_>>()
        };
        let facts = read(3_000);
        assert_eq!(facts.len(), 2, "{facts:?}");
        let (first, second) = (facts[0].0.clone(), facts[1].0.clone());
        assert!(matches!(
            invalidate_fact(&mem, &first, " ", 4_000),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            invalidate_fact(&mem, "F-nope; drop", "wrong", 4_000),
            Err(ApiError::NotFound)
        ));
        assert!(matches!(
            invalidate_fact(&mem, "F-000000000000", "wrong", 4_000),
            Err(ApiError::NotFound)
        ));
        assert_eq!(
            invalidate_fact(&mem, &first, "the build moved to another tool", 4_000).unwrap(),
            json!({"status": "invalidated", "fact_id": first})
        );
        assert_eq!(read(5_000).len(), 1, "it no longer holds");
        assert_eq!(read(3_500).len(), 2, "history keeps it");
        let purged = purge_fact(&mem, &second).unwrap();
        assert_eq!(purged["status"], "purged");
        assert_eq!(purged["tombstone"].as_str().map(str::len), Some(64));
        assert!(read(5_000).is_empty());
        assert!(mem.get(&second).is_none_or(|f| f.statement.is_empty()));
        assert!(matches!(purge_fact(&mem, "../F-1"), Err(ApiError::NotFound)));
    }

    #[test]
    fn history_rows_import_once_and_a_row_with_body_text_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
        let mut leaky = row(2);
        leaky["text"] = json!("CANARY-api-history");
        let got = import_history(&mem, &[row(1), leaky]).unwrap();
        assert_eq!(got, json!({"added": 1, "updated": 0, "unchanged": 0, "refused": 1}));
        let again = import_history(&mem, &[row(1)]).unwrap();
        assert_eq!(again["unchanged"], 1);
        assert!(matches!(import_history(&mem, &[]), Err(ApiError::BadRequest(_))));
        let too_many = vec![row(1); kordlet_memory::import::history::MAX_ROWS + 1];
        assert!(matches!(import_history(&mem, &too_many), Err(ApiError::BadRequest(_))));
    }

    // MEMORY-API-TYPES-01: what the memory routes answer reads back as the typed shapes of
    // `kordlet_types::api::memory`: a fact, a note, a preference, an owner action on a fact and an import.
    #[test]
    fn the_answers_match_the_typed_memory_shapes() {
        use kordlet_types::api::memory::{FactAction, HistoryImport, MemoryFact, MemoryNote, Preference};
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(kordlet_memory::schema::open(&dir.path().join("memory.db")).unwrap());
        let notes = [NoteFile {
            name: "build.md".into(),
            bytes: b"- The build uses cargo\n".to_vec(),
            modified_us: 1_000,
        }];
        kordlet_memory::import::knowledge::import_notes(&mem, "notes", &notes, &Scope::Global, 2_000).unwrap();
        let facts = mem
            .query(
                &Principal::Owner,
                &Scope::Global,
                None,
                AsOf {
                    system: 3_000,
                    world: 3_000,
                },
            )
            .unwrap();
        let fact: MemoryFact = serde_json::from_value(fact_json(&facts[0])).unwrap();
        assert_eq!(fact.statement, "The build uses cargo");
        assert_eq!(fact.scope, "global");
        let note = kordlet_memory::facts::Note {
            id: "N-1".into(),
            scope: Scope::Global,
            subject: "build".into(),
            text: "uses cargo".into(),
            author: "owner".into(),
            at_us: 5,
        };
        let back: MemoryNote = serde_json::from_value(note_json(&note)).unwrap();
        assert_eq!(back.author, "owner");
        let pref = kordlet_memory::continuity::StoredPreference {
            id: "P-1".into(),
            scope: Scope::Global,
            quote: "always run the tests".into(),
            source: "chat:1".into(),
            status: "unconfirmed".into(),
            fact_id: None,
            at_us: 7,
        };
        let back: Preference = serde_json::from_value(preference_json(&pref)).unwrap();
        assert_eq!(back.status, "unconfirmed");
        let done: FactAction =
            serde_json::from_value(invalidate_fact(&mem, &fact.id, "moved", 4_000).unwrap()).unwrap();
        assert_eq!((done.status.as_str(), done.tombstone), ("invalidated", None));
        let imported: HistoryImport = serde_json::from_value(import_history(&mem, &[row(1)]).unwrap()).unwrap();
        assert_eq!(imported.added, 1);
    }
}
