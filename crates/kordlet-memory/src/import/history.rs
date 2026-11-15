//! v1 session-history import (P6-05): `kordlet import history <path-or-source>`.
//!
//! v1 imported each archived conversation of a project as a done card and a history-only run
//! (`swarmhub/session_history.py:194-263`). What it kept was metadata: the redacted title, the origin (provider,
//! machine, source session id, project directory, message count, last message) and the follow-up locator
//! (`history_context:<run>`: session key, machine, provider, source session id, project directory, update time). The
//! conversation itself stayed in the private archive.
//!
//! Here each such row becomes one memory episode in its project, holding exactly that and no more: a summary built
//! from the title and the counts, and references for the locator and the provenance. The source is v1's own state, a
//! `controller.sqlite3` given by path or by the state directory that holds it ([`read_v1`]), read on the owner's
//! machine; only the closed field set of [`ROW_KEYS`] travels to the controller, which validates every row
//! ([`parse_row`]) and stores it ([`store`]).
//!
//! The episode id is the row's source identity (provider, machine, source session id), as in v1, so a rotated
//! archive key updates the same episode, the same row again changes nothing, and a newer row (the conversation grew)
//! replaces the summary and locator; an older one never does.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

/// The most rows one request may carry.
pub const MAX_ROWS: usize = 500;
/// The longest title kept, in characters (v1's bound).
pub const MAX_TITLE: usize = 160;
/// The episode stage of an imported conversation.
pub const STAGE: &str = "history";
/// The provenance reference every imported episode carries.
pub const PROVENANCE: &str = "provenance:v1-session-history";
/// Every field a row may have; any other field refuses the row.
pub const ROW_KEYS: [&str; 13] = [
    "session_key",
    "project",
    "provider",
    "machine",
    "source_session_id",
    "project_path",
    "title",
    "message_count",
    "first_message_at",
    "last_message_at",
    "updated_at",
    "run_id",
    "card_id",
];

/// Why a row was refused. The texts are fixed: none carries what the row held.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowError {
    #[error("a history row must be an object of the history fields only")]
    Fields,
    #[error("a history row names an invalid {0}")]
    Invalid(&'static str),
}

/// One validated v1 session-history row.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    pub session_key: String,
    pub project: String,
    /// `codex` or `claude`.
    pub provider: String,
    pub machine: String,
    pub source_session_id: String,
    pub project_path: String,
    pub title: String,
    pub message_count: i64,
    pub first_message_at: String,
    pub last_message_at: String,
    /// The archive's update time of the session, RFC 3339 as v1 recorded it.
    pub updated_at: String,
    pub run_id: Option<String>,
    pub card_id: Option<String>,
}

/// `config.identifier`: a project, run or card id, `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
fn ident_ok(s: &str) -> bool {
    (1..=96).contains(&s.len())
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `private_history.is_node`: a machine as the archive names it, `[a-z0-9][a-z0-9._-]{0,63}`.
fn node_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.chars().next().is_some_and(|c| matches!(c, 'a'..='z' | '0'..='9'))
        && s.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-'))
}

/// A source session id, `[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}`, never a subagent's.
fn source_ok(s: &str) -> bool {
    (1..=160).contains(&s.len())
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        && !s.contains(":subagent:")
}

/// An absolute project directory (POSIX, or a Windows drive or share), bounded, without control characters.
fn path_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let windows = (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
        || s.starts_with("\\\\");
    // v1 rejects only code points below 32 (`ord(c) < 32`), so C1 characters and DEL are accepted as there.
    (1..=4096).contains(&s.chars().count()) && !s.chars().any(|c| u32::from(c) < 32) && (s.starts_with('/') || windows)
}

/// An RFC 3339 time with an offset, in microseconds.
fn time_us(s: &str) -> Option<i64> {
    if s.len() > 80 {
        return None;
    }
    let t: jiff::Timestamp = s.parse().ok()?;
    Some(t.as_microsecond())
}

/// `session_history.source_identity`: sha256 of the compact JSON `[provider, machine, source session id]`.
pub fn source_identity(provider: &str, machine: &str, source_session_id: &str) -> String {
    // The three values are ASCII by validation, so this is exactly Python's compact `json.dumps`.
    kordlet_types::hash::sha256_hex(format!("[\"{provider}\",\"{machine}\",\"{source_session_id}\"]").as_bytes())
}

fn text<'a>(m: &'a Map<String, Value>, key: &str) -> &'a str {
    m.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn optional_id(m: &Map<String, Value>, key: &'static str) -> Result<Option<String>, RowError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if ident_ok(s) => Ok(Some(s.clone())),
        Some(_) => Err(RowError::Invalid(key)),
    }
}

/// Validates one row: only [`ROW_KEYS`], every field bounded and of its shape; anything else is refused whole.
pub fn parse_row(v: &Value) -> Result<HistoryRow, RowError> {
    let m = v.as_object().ok_or(RowError::Fields)?;
    if m.keys().any(|k| !ROW_KEYS.contains(&k.as_str())) {
        return Err(RowError::Fields);
    }
    let session_key = text(m, "session_key");
    if !(session_key.len() == 64 && session_key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
        return Err(RowError::Invalid("session key"));
    }
    let project = text(m, "project");
    if !ident_ok(project) {
        return Err(RowError::Invalid("project"));
    }
    let provider = text(m, "provider");
    if !matches!(provider, "codex" | "claude") {
        return Err(RowError::Invalid("provider"));
    }
    let machine = text(m, "machine");
    if !node_ok(machine) {
        return Err(RowError::Invalid("machine"));
    }
    let source = text(m, "source_session_id");
    if !source_ok(source) {
        return Err(RowError::Invalid("source session id"));
    }
    let project_path = text(m, "project_path");
    if !path_ok(project_path) {
        return Err(RowError::Invalid("project directory"));
    }
    let title = match m.get("title") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(RowError::Invalid("title")),
    };
    let title: String = title
        .chars()
        .map(|c| if u32::from(c) < 32 || c == '\u{7f}' { ' ' } else { c })
        .take(MAX_TITLE)
        .collect();
    let title = match title.trim() {
        "" => format!("Imported {provider} session"),
        t => t.to_string(),
    };
    let message_count = m
        .get("message_count")
        .and_then(Value::as_i64)
        .filter(|n| (1..=10_000_000).contains(n))
        .ok_or(RowError::Invalid("message count"))?;
    let time = |key: &'static str| {
        let s = text(m, key);
        time_us(s).map(|_| s.to_string()).ok_or(RowError::Invalid(key))
    };
    let last_message_at = time("last_message_at")?;
    let first_message_at = match m.get("first_message_at") {
        None | Some(Value::Null) => last_message_at.clone(),
        Some(_) => time("first_message_at")?,
    };
    Ok(HistoryRow {
        session_key: session_key.to_string(),
        project: project.to_string(),
        provider: provider.to_string(),
        machine: machine.to_string(),
        source_session_id: source.to_string(),
        project_path: project_path.to_string(),
        title,
        message_count,
        first_message_at,
        last_message_at,
        updated_at: time("updated_at")?,
        run_id: optional_id(m, "run_id")?,
        card_id: optional_id(m, "card_id")?,
    })
}

impl HistoryRow {
    /// The episode id: `H-<source identity>`, stable across rotations of the archive key.
    pub fn episode_id(&self) -> String {
        format!(
            "H-{}",
            source_identity(&self.provider, &self.machine, &self.source_session_id)
        )
    }

    /// What v1 said of the conversation: its title, how much of it there was, and that nothing was verified.
    pub fn summary(&self) -> String {
        let day = |s: &str| s.get(..10).unwrap_or(s).to_string();
        format!(
            "Imported {} conversation: {} ({} messages on {}, {} to {}). Kordlet has not verified its changes, tests, \
             merge or deployment.",
            self.provider,
            self.title,
            self.message_count,
            self.machine,
            day(&self.first_message_at),
            day(&self.last_message_at)
        )
    }

    /// The locator v1 kept for a follow-up (`history_context:<run>`) and the provenance, as episode references.
    pub fn refs(&self) -> Vec<String> {
        let mut refs = vec![
            PROVENANCE.to_string(),
            format!("history_session:{}", self.session_key),
            format!(
                "source_session:{}:{}:{}",
                self.provider, self.machine, self.source_session_id
            ),
            format!("machine:{}", self.machine),
            format!("origin_provider:{}", self.provider),
            format!("project_path:{}", self.project_path),
            format!("history_updated:{}", self.updated_at),
        ];
        refs.extend(self.run_id.iter().map(|r| format!("v1_run:{r}")));
        refs.extend(self.card_id.iter().map(|c| format!("v1_card:{c}")));
        refs
    }
}

/// What storing one row did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    Added,
    Updated,
    Unchanged,
    /// The row contradicts what memory holds (another project for the same session, or its session key on another
    /// session's episode), as v1 refused it.
    Conflict,
}

fn ref_value<'a>(refs: &'a [String], prefix: &str) -> Option<&'a str> {
    refs.iter().find_map(|r| r.strip_prefix(prefix))
}

/// Stores a row as an episode of its project, with v1's rules for an existing one: a newer update (or the same
/// update under a rotated session key) replaces it, anything else leaves it as it is.
pub fn store(conn: &Connection, row: &HistoryRow) -> Result<Stored, String> {
    let id = row.episode_id();
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    // The session key on another session's episode: v1's "key row and identity row disagree".
    let key_ref = json!(format!("history_session:{}", row.session_key)).to_string();
    let elsewhere: Option<String> = tx
        .query_row(
            "SELECT id FROM episodes WHERE stage = ?1 AND id != ?2 AND instr(refs, ?3) > 0 LIMIT 1",
            params![STAGE, id, key_ref],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if elsewhere.is_some() {
        return Ok(Stored::Conflict);
    }
    let existing: Option<(String, String)> = tx
        .query_row("SELECT project, refs FROM episodes WHERE id = ?1", params![id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(|e| e.to_string())?;
    let new_updated = time_us(&row.updated_at).unwrap_or(i64::MIN);
    let at_us = time_us(&row.last_message_at).unwrap_or(0);
    let refs = json!(row.refs()).to_string();
    let outcome = match existing {
        None => {
            tx.execute(
                "INSERT INTO episodes(id, project, run_id, step_id, stage, outcome, summary, refs, at_us)
                 VALUES (?1, ?2, ?3, NULL, ?4, 'imported', ?5, ?6, ?7)",
                params![id, row.project, row.run_id, STAGE, row.summary(), refs, at_us],
            )
            .map_err(|e| e.to_string())?;
            Stored::Added
        }
        Some((project, _)) if project != row.project => Stored::Conflict,
        Some((_, old)) => {
            let old: Vec<String> = serde_json::from_str(&old).unwrap_or_default();
            let old_updated = ref_value(&old, "history_updated:")
                .and_then(time_us)
                .unwrap_or(i64::MIN);
            let old_key = ref_value(&old, "history_session:").unwrap_or_default();
            if new_updated > old_updated || (new_updated == old_updated && old_key != row.session_key) {
                tx.execute(
                    "UPDATE episodes SET run_id = ?2, summary = ?3, refs = ?4, at_us = ?5 WHERE id = ?1",
                    params![id, row.run_id, row.summary(), refs, at_us],
                )
                .map_err(|e| e.to_string())?;
                Stored::Updated
            } else {
                Stored::Unchanged
            }
        }
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(outcome)
}

/// What one import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Rows refused as malformed or conflicting; their content is not reported.
    pub refused: usize,
}

/// Validates and stores rows (at most [`MAX_ROWS`]; the rest are refused).
pub fn import_rows(conn: &Connection, rows: &[Value]) -> Result<Imported, String> {
    let mut out = Imported::default();
    for v in rows.iter().take(MAX_ROWS) {
        match parse_row(v) {
            Ok(row) => match store(conn, &row)? {
                Stored::Added => out.added += 1,
                Stored::Updated => out.updated += 1,
                Stored::Unchanged => out.unchanged += 1,
                Stored::Conflict => out.refused += 1,
            },
            Err(_) => out.refused += 1,
        }
    }
    out.refused += rows.len().saturating_sub(MAX_ROWS);
    Ok(out)
}

// ------------------------------------------------------------------------------------------------- the v1 source

/// The v1 database a source names: the file itself, or `controller.sqlite3` in v1's state directory.
pub fn v1_database(source: &Path) -> Result<PathBuf, String> {
    let db = if source.is_dir() {
        source.join("controller.sqlite3")
    } else {
        source.to_path_buf()
    };
    if db.is_file() {
        Ok(db)
    } else {
        Err(format!("no v1 controller database at {}", db.display()))
    }
}

/// What reading a v1 database found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct V1History {
    /// One row per imported session, in [`ROW_KEYS`] only.
    pub rows: Vec<Value>,
    /// Imports that are malformed (a missing column, a run whose data is not JSON) or whose run or follow-up locator
    /// is missing or incomplete, skipped as v1 skips them.
    pub skipped: usize,
}

/// A private temporary directory (0700), removed with everything in it when dropped.
struct PrivateCopy(PathBuf);

impl PrivateCopy {
    fn new() -> Result<PrivateCopy, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kordlet-v1-history-{}-{nanos}-{n}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        // `create`, not `create_all`: a directory already there is someone else's and is never reused.
        builder
            .create(&dir)
            .map_err(|e| format!("cannot create a private copy directory: {e}"))?;
        Ok(PrivateCopy(dir))
    }
}

impl Drop for PrivateCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copies the database and whichever of its `-wal` and `-shm` files exist into `into`; answers the copy's path.
/// Nothing is created, opened for writing or locked beside the source.
fn copy_database(db: &Path, into: &Path) -> Result<PathBuf, String> {
    let copy = into.join("controller.sqlite3");
    std::fs::copy(db, &copy).map_err(|e| format!("cannot copy {}: {e}", db.display()))?;
    for suffix in ["-wal", "-shm"] {
        let mut side = db.as_os_str().to_owned();
        side.push(suffix);
        let side = PathBuf::from(side);
        if side.is_file() {
            let mut dest = copy.as_os_str().to_owned();
            dest.push(suffix);
            std::fs::copy(&side, PathBuf::from(dest)).map_err(|e| format!("cannot copy {}: {e}", side.display()))?;
        }
    }
    Ok(copy)
}

/// Reads v1's session-history rows: each `session_history_imports` row with the metadata of its run's origin and
/// its follow-up locator. Nothing else of the run is read: not its summary, messages or transcript.
///
/// v1's directory is never touched: SQLite may create `-wal` and `-shm` files even for a read-only open of a WAL
/// database, so the database (with its `-wal` and `-shm`, when they exist) is copied into a private temporary
/// directory and the copy is read, then removed.
pub fn read_v1(source: &Path) -> Result<V1History, String> {
    let path = v1_database(source)?;
    let private = PrivateCopy::new()?;
    let copy = copy_database(&path, &private.0)?;
    let conn = kordlet_journal::db::open(
        &copy,
        kordlet_journal::db::Mode::ReadOnly,
        kordlet_journal::db::Pragmas::default(),
    )
    .map_err(|e| e.to_string())?;
    let read = read_v1_conn(&conn);
    drop(conn);
    read
}

/// A column as text, or `None` when it is NULL, another type, or not UTF-8.
fn text_at(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    Ok(r.get_ref(i)?.as_str().ok().map(str::to_string))
}

fn read_v1_conn(conn: &Connection) -> Result<V1History, String> {
    // `json_valid` guards every `json_extract`: a run whose data is not JSON skips its row instead of failing the
    // whole query.
    let mut stmt = conn
        .prepare(
            "SELECT h.session_key, h.project, h.card_id, h.run_id, h.updated_at,
                    CASE WHEN json_valid(r.data) THEN json_extract(r.data, '$.origin') END,
                    CASE WHEN json_valid(r.data) THEN json_extract(r.data, '$.idea') END,
                    CASE WHEN json_valid(r.data) THEN json_extract(r.data, '$.created_at') END,
                    s.data, r.data IS NOT NULL AND NOT json_valid(r.data)
             FROM session_history_imports h
             LEFT JOIN runs r ON r.id = h.run_id
             LEFT JOIN settings s ON s.key = 'history_context:' || h.run_id
             ORDER BY h.rowid",
        )
        .map_err(|e| format!("not a v1 controller database with session history: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            let mut cols = Vec::with_capacity(9);
            for i in 0..9 {
                cols.push(text_at(r, i)?);
            }
            Ok((cols, r.get::<_, Option<bool>>(9)?.unwrap_or(false)))
        })
        .map_err(|e| e.to_string())?;
    let mut out = V1History::default();
    for row in rows {
        let (mut cols, bad_run) = row.map_err(|e| e.to_string())?;
        let mut take = |i: usize| cols[i].take();
        let (Some(key), Some(project), Some(card), Some(run), Some(updated)) =
            (take(0), take(1), take(2), take(3), take(4))
        else {
            out.skipped += 1;
            continue;
        };
        let (origin, idea, created, context) = (take(5), take(6), take(7), take(8));
        if bad_run {
            out.skipped += 1;
            continue;
        }
        let origin: Value = origin
            .and_then(|o| serde_json::from_str(&o).ok())
            .unwrap_or(Value::Null);
        let context: Value = context
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or(Value::Null);
        let field = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
        let (provider, machine, thread) = (
            field(&origin, "provider"),
            field(&origin, "machine"),
            field(&origin, "thread_id"),
        );
        if !provider.is_string() || !machine.is_string() || !thread.is_string() || !context.is_object() {
            out.skipped += 1;
            continue;
        }
        let path = match field(&context, "project_path") {
            Value::String(p) => json!(p),
            _ => field(&origin, "project_path"),
        };
        let last = match field(&origin, "source_updated_at") {
            Value::String(t) => json!(t),
            _ => json!(updated),
        };
        out.rows.push(json!({
            "session_key": key, "project": project, "provider": provider, "machine": machine,
            "source_session_id": thread, "project_path": path, "title": idea,
            "message_count": field(&origin, "message_count"), "first_message_at": created,
            "last_message_at": last, "updated_at": updated, "run_id": run, "card_id": card,
        }));
    }
    Ok(out)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "CANARY-history-body-5e1d";

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn row(n: u8, updated: &str) -> Value {
        json!({"session_key": key(n), "project": "demo", "provider": "claude", "machine": "macbook",
            "source_session_id": format!("sess-{n}"), "project_path": "/Users/example/src/demo",
            "title": "Add a CSV export", "message_count": 12, "first_message_at": "2026-10-01T09:00:00+00:00",
            "last_message_at": "2026-10-02T10:00:00+00:00", "updated_at": updated, "run_id": format!("run-{n}"),
            "card_id": format!("card-{n}")})
    }

    fn memory() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        (dir, conn)
    }

    /// A synthetic v1 controller database: three imported sessions (one with no run), with body text in every place
    /// v1 kept something besides the metadata.
    fn v1_fixture(dir: &Path) -> PathBuf {
        let state = dir.join("v1-state");
        std::fs::create_dir(&state).unwrap();
        let path = state.join("controller.sqlite3");
        let conn = kordlet_journal::db::open(
            &path,
            kordlet_journal::db::Mode::ReadWrite,
            kordlet_journal::db::Pragmas::default(),
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE runs(id TEXT PRIMARY KEY, status TEXT NOT NULL, data TEXT NOT NULL);
             CREATE TABLE settings(key TEXT PRIMARY KEY, data TEXT NOT NULL);
             CREATE TABLE transcript(job_id TEXT NOT NULL, entry_id TEXT NOT NULL, run_id TEXT NOT NULL,
                 seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(job_id, entry_id));
             CREATE TABLE session_history_imports(session_key TEXT PRIMARY KEY, project TEXT,
                 card_id TEXT, run_id TEXT, updated_at TEXT, source_identity TEXT);",
        )
        .unwrap();
        for (n, project) in [(1u8, "demo"), (2, "web")] {
            let run = format!("run-{n}");
            let origin = json!({"source": "session_history", "provider": "codex", "tool": "codex",
                "machine": "studio", "thread_id": format!("thread-{n}"),
                "project_path": format!("/Users/example/src/{project}"),
                "source_updated_at": "2026-10-05T08:00:00+00:00", "message_count": 30 + i64::from(n)});
            let data = json!({"id": run, "project": project, "kind": "session_history", "history_only": true,
                "idea": format!("Fix the {project} login"), "created_at": "2026-10-04T07:00:00+00:00",
                "summary": format!("{CANARY} assistant said the login is fixed"), "origin": origin,
                "messages": [CANARY]});
            conn.execute(
                "INSERT INTO runs VALUES (?1, 'completed', ?2)",
                params![run, data.to_string()],
            )
            .unwrap();
            let context = json!({"session_key": key(n), "machine": "studio", "provider": "codex",
                "source_session_id": format!("thread-{n}"), "project_path": format!("/Users/example/src/{project}"),
                "updated_at": "2026-10-05T08:00:00+00:00"});
            conn.execute(
                "INSERT INTO settings VALUES (?1, ?2)",
                params![format!("history_context:{run}"), context.to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO transcript VALUES ('job', ?1, ?2, ?3, ?4)",
                params![format!("e{n}"), run, n, json!({"text": CANARY}).to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_history_imports VALUES (?1, ?2, ?3, ?4, '2026-10-05T08:00:00+00:00', NULL)",
                params![key(n), project, format!("card-{n}"), run],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO session_history_imports VALUES (?1, 'demo', 'card-3', 'run-gone', '2026-10-05T08:00:00Z', NULL)",
            params![key(3)],
        )
        .unwrap();
        path
    }

    fn file_holds(dir: &Path, needle: &str) -> bool {
        std::fs::read_dir(dir).unwrap().any(|e| {
            let bytes = std::fs::read(e.unwrap().path()).unwrap();
            bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
        })
    }

    #[test]
    fn a_v1_database_imports_as_episodes_linked_to_their_projects_with_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let db = v1_fixture(dir.path());
        // The state directory and the file itself both name the source.
        let read = read_v1(db.parent().unwrap()).unwrap();
        assert_eq!(read, read_v1(&db).unwrap());
        assert_eq!(
            (read.rows.len(), read.skipped),
            (2, 1),
            "the import without a run is skipped"
        );
        let (_mem_dir, conn) = memory();
        let got = import_rows(&conn, &read.rows).unwrap();
        assert_eq!(
            got,
            Imported {
                added: 2,
                ..Imported::default()
            }
        );
        let id = format!("H-{}", source_identity("codex", "studio", "thread-2"));
        let (project, run, stage, outcome, summary, refs, at_us): (
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
        ) = conn
            .query_row(
                "SELECT project, run_id, stage, outcome, summary, refs, at_us FROM episodes WHERE id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!((project.as_str(), run.as_str()), ("web", "run-2"));
        assert_eq!((stage.as_str(), outcome.as_str()), ("history", "imported"));
        assert!(summary.contains("Fix the web login"), "{summary}");
        assert!(summary.contains("32 messages on studio"), "{summary}");
        let refs: Vec<String> = serde_json::from_str(&refs).unwrap();
        for want in [
            PROVENANCE.to_string(),
            format!("history_session:{}", key(2)),
            "source_session:codex:studio:thread-2".into(),
            "project_path:/Users/example/src/web".into(),
            "history_updated:2026-10-05T08:00:00+00:00".into(),
            "v1_run:run-2".into(),
            "v1_card:card-2".into(),
        ] {
            assert!(refs.contains(&want), "{want} in {refs:?}");
        }
        assert_eq!(at_us, time_us("2026-10-05T08:00:00Z").unwrap());
    }

    #[test]
    fn importing_again_is_idempotent_and_only_a_newer_row_replaces_an_episode() {
        let (_dir, conn) = memory();
        let old = row(1, "2026-10-02T10:00:00Z");
        assert_eq!(import_rows(&conn, std::slice::from_ref(&old)).unwrap().added, 1);
        let again = import_rows(&conn, &[old.clone(), old.clone()]).unwrap();
        assert_eq!((again.added, again.unchanged), (0, 2));
        let count = || -> i64 {
            conn.query_row("SELECT count(*) FROM episodes", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(), 1);
        // The conversation grew: the same episode takes the newer locator; the older row then changes nothing.
        let mut newer = row(1, "2026-10-09T10:00:00Z");
        newer["message_count"] = json!(40);
        assert_eq!(import_rows(&conn, &[newer]).unwrap().updated, 1);
        assert_eq!(import_rows(&conn, std::slice::from_ref(&old)).unwrap().unchanged, 1);
        let summary: String = conn
            .query_row("SELECT summary FROM episodes", [], |r| r.get(0))
            .unwrap();
        assert!(summary.contains("40 messages"), "{summary}");
        // A rotated archive key at the same update time moves the locator to the new key.
        let mut rotated = row(1, "2026-10-09T10:00:00Z");
        rotated["session_key"] = json!(key(9));
        assert_eq!(import_rows(&conn, &[rotated]).unwrap().updated, 1);
        assert_eq!(count(), 1);
        // The same session under another project, or its key on another session, is refused as v1 refused it.
        let mut moved = row(1, "2026-10-10T10:00:00Z");
        moved["project"] = json!("other");
        moved["session_key"] = json!(key(9));
        let mut stolen = row(2, "2026-10-10T10:00:00Z");
        stolen["session_key"] = json!(key(9));
        assert_eq!(import_rows(&conn, &[moved, stolen]).unwrap().refused, 2);
        assert_eq!(count(), 1);
    }

    #[test]
    fn a_row_is_the_closed_field_set_bounded() {
        assert!(parse_row(&row(1, "2026-10-02T10:00:00Z")).is_ok());
        let with = |k: &str, v: Value| {
            let mut r = row(1, "2026-10-02T10:00:00Z");
            r[k] = v;
            parse_row(&r)
        };
        for extra in ["body", "text", "messages", "summary", "transcript"] {
            assert_eq!(with(extra, json!(CANARY)), Err(RowError::Fields), "{extra}");
        }
        assert_eq!(with("session_key", json!("s-1")), Err(RowError::Invalid("session key")));
        assert_eq!(with("provider", json!("gemini")), Err(RowError::Invalid("provider")));
        assert_eq!(with("machine", json!("Mac Book")), Err(RowError::Invalid("machine")));
        assert_eq!(
            with("source_session_id", json!("a:subagent:b")),
            Err(RowError::Invalid("source session id"))
        );
        assert_eq!(
            with("project_path", json!("relative/dir")),
            Err(RowError::Invalid("project directory"))
        );
        assert_eq!(with("message_count", json!(0)), Err(RowError::Invalid("message count")));
        assert_eq!(
            with("updated_at", json!("2026-10-02T10:00:00")),
            Err(RowError::Invalid("updated_at")),
            "a time needs its offset"
        );
        assert_eq!(with("run_id", json!("../run")), Err(RowError::Invalid("run_id")));
        assert!(with("project_path", json!("C:\\Users\\example\\demo")).is_ok());
        let long = with("title", json!(format!("a\u{7}b{}", "x".repeat(400)))).unwrap();
        assert_eq!(long.title.chars().count(), MAX_TITLE);
        assert!(long.title.starts_with("a b"));
        assert_eq!(with("title", Value::Null).unwrap().title, "Imported claude session");
    }

    #[test]
    fn no_body_text_reaches_memory() {
        // v1 kept body text beside the metadata (a run summary, messages, transcript entries); a sender that
        // misbehaves adds it to rows. None of it lands in memory.db.
        let dir = tempfile::tempdir().unwrap();
        let db = v1_fixture(dir.path());
        let read = read_v1(&db).unwrap();
        assert!(
            !serde_json::to_string(&read.rows).unwrap().contains(CANARY),
            "the reader takes metadata only"
        );
        let mem_dir = tempfile::tempdir().unwrap();
        let path = mem_dir.path().join("memory.db");
        let conn = crate::schema::open(&path).unwrap();
        let mut rows = read.rows.clone();
        let mut extra = row(5, "2026-10-02T10:00:00Z");
        extra["body"] = json!(CANARY);
        rows.push(extra);
        let got = import_rows(&conn, &rows).unwrap();
        assert_eq!((got.added, got.refused), (2, 1));
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(conn);
        assert!(!file_holds(mem_dir.path(), CANARY), "no body text in memory");
        assert!(
            file_holds(mem_dir.path(), "Fix the demo login"),
            "the metadata is there"
        );
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn reading_a_cleanly_closed_wal_database_leaves_v1_s_directory_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let db = v1_fixture(dir.path());
        let state = db.parent().unwrap();
        let mode: String = {
            let conn = kordlet_journal::db::open(
                &db,
                kordlet_journal::db::Mode::ReadOnly,
                kordlet_journal::db::Pragmas::default(),
            )
            .unwrap();
            conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(mode, "wal", "the fixture is a WAL database");
        // That probe was itself a read-only open; put the directory back to a clean close.
        for side in ["controller.sqlite3-wal", "controller.sqlite3-shm"] {
            let _ = std::fs::remove_file(state.join(side));
        }
        let before = listing(state);
        assert_eq!(before, vec!["controller.sqlite3".to_string()]);
        let modified = std::fs::metadata(&db).unwrap().modified().unwrap();
        let read = read_v1(state).unwrap();
        assert_eq!(read.rows.len(), 2);
        assert_eq!(
            listing(state),
            before,
            "no -wal, -shm or anything else beside v1's database"
        );
        assert_eq!(std::fs::metadata(&db).unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn a_malformed_v1_row_is_skipped_and_the_good_ones_import() {
        let dir = tempfile::tempdir().unwrap();
        let db = v1_fixture(dir.path());
        {
            let conn = kordlet_journal::db::open(
                &db,
                kordlet_journal::db::Mode::ReadWrite,
                kordlet_journal::db::Pragmas::default(),
            )
            .unwrap();
            conn.execute("INSERT INTO runs VALUES ('run-bad', 'completed', '{not json')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO settings VALUES ('history_context:run-bad', ?1)",
                [json!({"session_key": key(7), "project_path": "/Users/example/src/demo"}).to_string()],
            )
            .unwrap();
            let bad = [
                (key(4), Some("card-4"), Some("run-1"), Some("2026-10-05T08:00:00Z")),
                (key(5), Some("card-5"), None, Some("2026-10-05T08:00:00Z")),
                (key(6), Some("card-6"), Some("run-2"), None),
                (key(7), Some("card-7"), Some("run-bad"), Some("2026-10-05T08:00:00Z")),
            ];
            for (n, (k, card, run, updated)) in bad.into_iter().enumerate() {
                let card = if n == 0 { None } else { card };
                conn.execute(
                    "INSERT INTO session_history_imports VALUES (?1, 'demo', ?2, ?3, ?4, NULL)",
                    params![k, card, run, updated],
                )
                .unwrap();
            }
            // A card id of the wrong type (a blob: TEXT affinity would turn a number into text).
            conn.execute(
                "INSERT INTO session_history_imports VALUES (?1, 'demo', X'2A', 'run-1', '2026-10-05T08:00:00Z', NULL)",
                [key(8)],
            )
            .unwrap();
        }
        let read = read_v1(&db).unwrap();
        // The two good rows import; the run-less one, NULL card, NULL run, NULL update, non-JSON run and blob card
        // are skipped.
        assert_eq!((read.rows.len(), read.skipped), (2, 6));
        let (_m, conn) = memory();
        assert_eq!(import_rows(&conn, &read.rows).unwrap().added, 2);
    }

    #[test]
    fn a_project_directory_refuses_only_code_points_below_32_as_v1_does() {
        let with_path = |p: &str| {
            let mut r = row(1, "2026-10-02T10:00:00Z");
            r["project_path"] = json!(p);
            parse_row(&r)
        };
        assert!(
            with_path("/Users/example/caf\u{85}e").is_ok(),
            "a C1 character is accepted"
        );
        assert!(with_path("/Users/example/x\u{7f}").is_ok(), "DEL is accepted");
        assert!(with_path("/Users/example/a\u{1f}b").is_err());
        assert!(with_path("/Users/example/a\nb").is_err());
        let mut r = row(1, "2026-10-02T10:00:00Z");
        r["title"] = json!("a\u{7f}b\u{85}c");
        assert_eq!(
            parse_row(&r).unwrap().title,
            "a b\u{85}c",
            "the title strips what v1 strips"
        );
    }

    #[test]
    fn a_source_that_is_not_a_v1_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_v1(dir.path()).is_err(), "a directory without controller.sqlite3");
        assert!(read_v1(&dir.path().join("missing.sqlite3")).is_err());
        let other = dir.path().join("other.sqlite3");
        drop(
            kordlet_journal::db::open(
                &other,
                kordlet_journal::db::Mode::ReadWrite,
                kordlet_journal::db::Pragmas::default(),
            )
            .unwrap(),
        );
        assert!(read_v1(&other).is_err(), "a database without session history");
        let too_many: Vec<Value> = (0..=MAX_ROWS).map(|_| json!({})).collect();
        let (_m, conn) = memory();
        assert_eq!(import_rows(&conn, &too_many).unwrap().refused, MAX_ROWS + 1);
    }
}
