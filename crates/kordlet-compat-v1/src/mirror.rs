//! The v1 mirror: the v1 database a handback starts Python on (`ARCHITECTURE.md` 11.5).
//!
//! # What it writes
//!
//! `<data dir>/v1-mirror/controller.sqlite3` holds every v1 row the journal holds ([`manifest::journal_rows`]), in
//! v1's own tables (the `CREATE TABLE` statements of the v1 modules that own them, [`V1_SCHEMA`]), so the Python
//! controller opens it as its own database:
//!
//! - typed documents through their v1 form, with the fields kept outside the journal (`jobs.lease_until`,
//!   `workers.last_seen`) put back from the volatile table;
//! - a job whose lease is still live gets its plaintext `lease_token` back from the token vault, so a worker that holds
//!   it keeps working across the handback; every other job keeps the journal's `lease_token_sha256` (v1 reads the
//!   token with `.get`, and a finished job's token is never presented again);
//! - events by their v1 cursor, with `sqlite_sequence` set to the journal's highest cursor so v1's `AUTOINCREMENT`
//!   continues where the journal ended, and transcript rows with their v1 `seq`;
//! - every passthrough row (sign-in tables, module tables) as it was imported, `NaN` and infinities restored.
//!
//! Artifacts are hard-linked from the content-addressed store under their v1 names into `v1-mirror/artifacts/` (the
//! imported files by the import's name map, and every artifact uploaded since as `<id><storage suffix>` with v1's
//! metadata JSON next to it), and node credential files are copied into `v1-mirror/node-credentials/`.
//!
//! # Building and checking
//!
//! A build writes a fresh database beside the old one and renames it into place, so a reader sees either the old
//! mirror or the new one. The journal position it reflects (the head `seq` when the build started) is stored as the
//! database's `user_version` in the same file, which v1 never sets. Every build is checked before it is renamed: the
//! manifest of the rows read back from the new file must equal the manifest of the journal's rows, table by table
//! (counts and hash roots, [`manifest::manifest_of`]), and every artifact the journal names must be present.
//!
//! The controller keeps the mirror current with a service that rebuilds it when the journal moved, at most every
//! [`REBUILD_EVERY`]; the handback ([`crate::handback`]) builds it once more after the last write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use kordlet_domain::engine::Ctx;
use kordlet_domain::view::View;
use kordlet_journal::Journal;
use kordlet_journal::cas::Sha256;
use kordlet_journal::db::{self, Mode, Pragmas};
use kordlet_types::{EntityKind, Flag, NewEvent};
use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde::Serialize;
use serde_json::Value;

use crate::import::artifacts::ARTIFACTS_KEY;
use crate::import::jobs::{lease_live, token_sha256};
use crate::manifest::{self, ImportError, ImportManifest, JournalRows, TABLES};
use crate::tokens::TokenVault;

/// How one family of v2 state appears in the v1 mirror and what a handback does about it.
pub trait MirrorMap: Send + Sync {
    /// The flag whose behaviour this mapping translates.
    fn flag(&self) -> Flag;
    /// Rewrites a v1 document for the mirror.
    fn to_v1(&self, view: &dyn View, doc: &mut serde_json::Value);
    /// The events that make v2-only state safe at handback.
    fn at_handback(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent>;
}

/// The mirror's directory inside the controller's data directory.
pub const MIRROR_DIR: &str = "v1-mirror";
/// The mirror database's file name (v1's).
pub const MIRROR_DB: &str = "controller.sqlite3";
/// How often the controller's mirror service rebuilds a mirror that fell behind.
pub const REBUILD_EVERY: Duration = Duration::from_secs(60);

/// The v1 schema, statement by statement, as the v1 modules that own the tables create them (`swarmhub/store.py`,
/// `auth.py`, `board.py`, `brainstorm.py`, `hub_intake.py`, `session_history.py`).
pub const V1_SCHEMA: &[&str] = &[
    "CREATE TABLE runs(id TEXT PRIMARY KEY, status TEXT NOT NULL, data TEXT NOT NULL)",
    "CREATE TABLE jobs(id TEXT PRIMARY KEY, run_id TEXT NOT NULL, status TEXT NOT NULL, data TEXT NOT NULL)",
    "CREATE INDEX jobs_run ON jobs(run_id)",
    "CREATE TABLE workers(id TEXT PRIMARY KEY, data TEXT NOT NULL)",
    "CREATE TABLE nodes(id TEXT PRIMARY KEY, data TEXT NOT NULL)",
    "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT, kind TEXT NOT NULL, data TEXT NOT NULL, created_at TEXT NOT NULL)",
    "CREATE TABLE messages(id TEXT PRIMARY KEY, run_id TEXT NOT NULL, data TEXT NOT NULL)",
    "CREATE TABLE settings(key TEXT PRIMARY KEY, data TEXT NOT NULL)",
    "CREATE TABLE submissions(key TEXT PRIMARY KEY, run_id TEXT NOT NULL, digest TEXT NOT NULL)",
    "CREATE TABLE transcript(job_id TEXT NOT NULL, entry_id TEXT NOT NULL, run_id TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(job_id, entry_id))",
    "CREATE INDEX transcript_seq ON transcript(seq)",
    "CREATE INDEX transcript_run ON transcript(run_id, seq)",
    "CREATE TABLE auth_credentials(id TEXT PRIMARY KEY,name TEXT NOT NULL,public_key BLOB NOT NULL,sign_count INTEGER NOT NULL,created_at TEXT NOT NULL,last_used_at TEXT)",
    "CREATE TABLE auth_challenges(id TEXT PRIMARY KEY,purpose TEXT NOT NULL,challenge BLOB NOT NULL,expires REAL NOT NULL,name TEXT NOT NULL)",
    "CREATE TABLE auth_sessions(id TEXT PRIMARY KEY,token_hash TEXT UNIQUE NOT NULL,credential_id TEXT NOT NULL,created REAL NOT NULL,last_seen REAL NOT NULL,expires REAL NOT NULL,revoked INTEGER NOT NULL DEFAULT 0)",
    "CREATE TABLE auth_meta(id TEXT PRIMARY KEY,value BLOB NOT NULL)",
    "CREATE TABLE board_cards(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL)",
    "CREATE TABLE board_submissions(id TEXT PRIMARY KEY,card_id TEXT NOT NULL,digest TEXT NOT NULL)",
    "CREATE INDEX board_run_events ON events(run_id,kind,id)",
    "CREATE TABLE brainstorm_drafts(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL)",
    "CREATE TABLE brainstorm_requests(id TEXT PRIMARY KEY,digest TEXT NOT NULL,data TEXT NOT NULL)",
    "CREATE TABLE hub_intake_origins(task_id TEXT PRIMARY KEY,card_id TEXT NOT NULL,project TEXT NOT NULL,source_updated_at TEXT NOT NULL,fingerprint TEXT NOT NULL,imported_at TEXT NOT NULL)",
    "CREATE TABLE session_history_imports(session_key TEXT PRIMARY KEY,project TEXT NOT NULL,card_id TEXT NOT NULL,run_id TEXT NOT NULL,updated_at TEXT NOT NULL,source_identity TEXT)",
    "CREATE UNIQUE INDEX history_source_identity ON session_history_imports(source_identity) WHERE source_identity IS NOT NULL",
];

/// Why a mirror could not be built or did not check out.
#[derive(Debug, thiserror::Error)]
pub enum MirrorError {
    #[error(transparent)]
    Import(#[from] ImportError),
    #[error("the mirror database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the journal: {0}")]
    Journal(#[from] kordlet_journal::JournalError),
    #[error("{0}")]
    Io(String),
    #[error("the journal holds rows of tables v1 does not create: {0}")]
    UnknownTables(String),
    #[error("the mirror does not match the journal in: {0}")]
    Mismatch(String),
    #[error("artifacts the journal names are missing from the store: {0}")]
    MissingArtifacts(String),
}

impl From<std::io::Error> for MirrorError {
    fn from(e: std::io::Error) -> Self {
        MirrorError::Io(e.to_string())
    }
}

/// Options of [`build`].
#[derive(Clone, Default)]
pub struct MirrorOpts {
    pub pragmas: Pragmas,
    /// The token vault; `None` for `<data dir>/v1-mirror/lease-tokens.sqlite3`.
    pub vault: Option<PathBuf>,
}

/// What a build wrote.
#[derive(Debug, Clone, Serialize)]
pub struct MirrorReport {
    /// The mirror database.
    pub path: PathBuf,
    /// The journal `seq` the mirror reflects.
    pub watermark: i64,
    /// The manifest of the rows written, equal to the journal's.
    pub manifest: ImportManifest,
    /// Live leases whose plaintext token was restored from the vault.
    pub tokens_restored: usize,
    /// Live leases whose token the vault did not have (their worker's next request is refused, as after a restart).
    pub tokens_missing: Vec<String>,
    /// Artifact files linked under their v1 names.
    pub artifacts: usize,
    /// Node credential files copied.
    pub node_credentials: usize,
}

/// The mirror directory of a controller data directory.
pub fn mirror_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(MIRROR_DIR)
}

/// The journal `seq` a mirror database reflects (its `user_version`), or `None` when there is no mirror.
pub fn watermark(path: &Path, pragmas: &Pragmas) -> Result<Option<i64>, MirrorError> {
    if !path.is_file() {
        return Ok(None);
    }
    let conn = db::open(path, Mode::ReadOnly, pragmas.clone())?;
    Ok(Some(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?))
}

/// Builds the mirror of `journal` in `<journal dir>/v1-mirror/`, checks it and renames it into place.
pub fn build(journal: &Journal, opts: &MirrorOpts) -> Result<MirrorReport, MirrorError> {
    build_into(journal, &mirror_dir(journal.dir()), opts)
}

/// [`build`] into another directory.
pub fn build_into(journal: &Journal, dir: &Path, opts: &MirrorOpts) -> Result<MirrorReport, MirrorError> {
    let read = journal.readers();
    let watermark = read.head()?.map_or(0, |h| h.seq);
    let mut rows = manifest::journal_rows(journal, &opts.pragmas)?;
    map_rows(&mut rows);
    let unknown: Vec<&str> = rows
        .iter()
        .filter(|(name, table)| !table.is_empty() && spec(name).is_none())
        .map(|(name, _)| name.as_str())
        .collect();
    if !unknown.is_empty() {
        return Err(MirrorError::UnknownTables(unknown.join(", ")));
    }
    kordlet_proc::private_dir(dir)?;
    let vault_path = opts
        .vault
        .clone()
        .unwrap_or_else(|| TokenVault::default_path(journal.dir()));
    let vault = if vault_path.is_file() {
        Some(TokenVault::open(&vault_path, opts.pragmas.clone())?)
    } else {
        None
    };

    let building = dir.join(format!("{MIRROR_DB}.building"));
    remove_db(&building);
    let mut tokens_restored = 0;
    let mut tokens_missing = Vec::new();
    {
        let mut conn = db::open(&building, Mode::ReadWrite, opts.pragmas.clone())?;
        let tx = conn.transaction()?;
        for sql in V1_SCHEMA {
            tx.execute(sql, [])?;
        }
        for (table, entries) in &rows {
            let Some(spec) = spec(table) else { continue };
            for (key, form) in entries.values() {
                let mut form = form.clone();
                if table == "jobs" {
                    match restore_token(&mut form, vault.as_ref())? {
                        Restored::Yes => tokens_restored += 1,
                        Restored::Missing => tokens_missing.push(kordlet_types::canonical::canonical_string(key)),
                        Restored::NotLive => {}
                    }
                }
                insert(&tx, spec, &form)?;
            }
        }
        // v1's AUTOINCREMENT continues after the journal's highest cursor, also when the last events are not rows.
        let cursor: i64 = read.with(|c| {
            c.query_row("SELECT COALESCE(MAX(v1_cursor), 0) FROM events", [], |r| r.get(0))
                .map_err(Into::into)
        })?;
        tx.execute(
            "INSERT OR REPLACE INTO sqlite_sequence(name, seq) \
             VALUES('events', MAX(?1, COALESCE((SELECT MAX(id) FROM events), 0)))",
            [cursor],
        )?;
        tx.pragma_update(None, "user_version", watermark)?;
        tx.commit()?;
        check(&conn, &rows)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    let artifacts = link_artifacts(journal, dir)?;
    let node_credentials = copy_credentials(journal.dir(), dir)?;
    let path = dir.join(MIRROR_DB);
    // The checkpoint above left no WAL, so the old mirror's companions go and the file is replaced in one rename
    // (POSIX); Windows cannot rename over a file, so there the old one is removed first.
    for suffix in ["-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    #[cfg(windows)]
    let _ = std::fs::remove_file(&path);
    std::fs::rename(&building, &path)?;
    remove_db(&building);
    Ok(MirrorReport {
        path,
        watermark,
        manifest: manifest::manifest_of(&rows),
        tokens_restored,
        tokens_missing,
        artifacts,
        node_credentials,
    })
}

/// Checks a mirror database against the journal's rows: every table's count and hash root. A v1 table the journal
/// never saw is created empty by the schema, so only tables with rows on either side count.
pub fn check(conn: &Connection, rows: &JournalRows) -> Result<(), MirrorError> {
    let (built, _) = manifest::build(conn)?;
    let expected = manifest::manifest_of(rows);
    let has_rows = |m: &ImportManifest, name: &str| m.table(name).is_some_and(|t| t.rows > 0);
    let differ: Vec<String> = built
        .differences(&expected)
        .into_iter()
        .filter(|name| has_rows(&built, name) || has_rows(&expected, name))
        .collect();
    if differ.is_empty() {
        Ok(())
    } else {
        Err(MirrorError::Mismatch(differ.join(", ")))
    }
}

/// Removes a database file and its `-wal` and `-shm` companions.
pub fn remove_db(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

fn spec(table: &str) -> Option<&'static manifest::TableSpec> {
    TABLES.iter().find(|t| t.name == table)
}

enum Restored {
    Yes,
    Missing,
    NotLive,
}

/// Puts a live lease's plaintext token back into a job row in hash form.
fn restore_token(form: &mut Value, vault: Option<&TokenVault>) -> Result<Restored, MirrorError> {
    let Some(Value::Object(data)) = form.get_mut("data") else {
        return Ok(Restored::NotLive);
    };
    let Some(Value::String(hash)) = data.get("lease_token_sha256").cloned() else {
        return Ok(Restored::NotLive);
    };
    if !lease_live(data) {
        return Ok(Restored::NotLive);
    }
    let id = data.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let attempt = data.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    let token = match vault {
        Some(v) => v.get(&id, attempt)?,
        None => None,
    };
    match token {
        Some(token) if token_sha256(&token) == hash => {
            data.remove("lease_token_sha256");
            data.insert("lease_token".into(), Value::String(token));
            Ok(Restored::Yes)
        }
        _ => Ok(Restored::Missing),
    }
}

/// Inserts one row in hash form into its v1 table.
fn insert(conn: &Connection, spec: &manifest::TableSpec, form: &Value) -> Result<(), MirrorError> {
    let Value::Object(columns) = form else {
        return Ok(());
    };
    let names: Vec<&String> = columns.keys().collect();
    let sql = format!(
        "INSERT INTO {}({}) VALUES({})",
        quote(spec.name),
        names.iter().map(|n| quote(n)).collect::<Vec<_>>().join(","),
        (1..=names.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",")
    );
    let values: Vec<Sql> = names
        .iter()
        .map(|name| sql_value(&columns[name.as_str()], spec.json.contains(&name.as_str())))
        .collect();
    conn.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(())
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The SQLite value of one column of a row in hash form: JSON columns as v1's JSON text, blobs from `{"$base64"}`.
fn sql_value(value: &Value, json_column: bool) -> Sql {
    if json_column {
        return Sql::Text(python_json(value));
    }
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Sql::Integer(i),
            None => Sql::Real(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => match s.as_str() {
            manifest::NAN => Sql::Real(f64::NAN),
            manifest::INFINITY => Sql::Real(f64::INFINITY),
            manifest::NEG_INFINITY => Sql::Real(f64::NEG_INFINITY),
            _ => Sql::Text(s.clone()),
        },
        Value::Object(map) if map.len() == 1 => match map.get("$base64").and_then(Value::as_str) {
            Some(b64) => Sql::Blob(
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap_or_default(),
            ),
            None => Sql::Text(python_json(value)),
        },
        other => Sql::Text(python_json(other)),
    }
}

/// JSON text as Python's `json.dumps` writes it: `", "` and `": "` separators, non-ASCII escaped, and the sentinel
/// strings of a `NaN` or an infinity written back as the bare words Python reads.
pub fn python_json(value: &Value) -> String {
    let mut out = String::new();
    write_python(value, &mut out);
    out
}

fn write_python(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => match s.as_str() {
            manifest::NAN => out.push_str("NaN"),
            manifest::INFINITY => out.push_str("Infinity"),
            manifest::NEG_INFINITY => out.push_str("-Infinity"),
            _ => write_string(s, out),
        },
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_string(k, out);
                out.push_str(": ");
                write_python(v, out);
            }
            out.push('}');
        }
    }
}

fn write_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The kind of the controller's own artifact uploads.
const ARTIFACT: EntityKind = EntityKind::new("artifact");

enum Source {
    Blob(Sha256),
    Text(String),
}

/// Hard-links (or copies) every artifact the journal names into `<dir>/artifacts/` under its v1 name.
fn link_artifacts(journal: &Journal, dir: &Path) -> Result<usize, MirrorError> {
    let read = journal.readers();
    let cas = journal.cas();
    let out = dir.join("artifacts");
    kordlet_proc::private_dir(&out)?;
    let mut wanted: BTreeMap<String, Source> = BTreeMap::new();
    if let Some(Value::Object(map)) = read.setting(ARTIFACTS_KEY)? {
        for (name, entry) in map {
            if let Some(digest) = entry.get("sha256").and_then(Value::as_str).and_then(Sha256::from_hex) {
                wanted.insert(name, Source::Blob(digest));
            }
        }
    }
    for doc in read.entities_of(ARTIFACT)? {
        let Value::Object(meta) = &doc.doc else { continue };
        let Some(digest) = meta.get("sha256").and_then(Value::as_str).and_then(Sha256::from_hex) else {
            continue;
        };
        let suffix = meta.get("storage_suffix").and_then(Value::as_str).unwrap_or(".payload");
        wanted
            .entry(format!("{}{suffix}", doc.id))
            .or_insert(Source::Blob(digest));
        wanted
            .entry(format!("{}.json", doc.id))
            .or_insert_with(|| Source::Text(python_json(&Value::Object(meta.clone()))));
    }
    let mut missing = Vec::new();
    let mut count = 0;
    for (name, source) in &wanted {
        if !crate::import::artifacts::artifact_name_ok(name) || name.contains('/') || name.contains('\\') {
            continue;
        }
        let target = out.join(name);
        let _ = std::fs::remove_file(&target);
        match source {
            Source::Blob(digest) => {
                if !cas.contains(digest)? {
                    missing.push(name.clone());
                    continue;
                }
                let from = cas.path_of(digest);
                if std::fs::hard_link(&from, &target).is_err() {
                    std::fs::copy(&from, &target)?;
                }
            }
            Source::Text(text) => write_private(&target, text.as_bytes())?,
        }
        count += 1;
    }
    if missing.is_empty() {
        Ok(count)
    } else {
        Err(MirrorError::MissingArtifacts(missing.join(", ")))
    }
}

/// Copies the node credential files the controller wrote (`<data dir>/node-credentials/*.key`).
fn copy_credentials(data_dir: &Path, dir: &Path) -> Result<usize, MirrorError> {
    let from = data_dir.join("node-credentials");
    let Ok(entries) = std::fs::read_dir(&from) else {
        return Ok(0);
    };
    let out = dir.join("node-credentials");
    kordlet_proc::private_dir(&out)?;
    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_key = path.extension().is_some_and(|e| e == "key");
        if !is_key || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        write_private(&out.join(entry.file_name()), &bytes)?;
        count += 1;
    }
    Ok(count)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), MirrorError> {
    use std::io::Write as _;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// The mappings of the parity-difference flags that are built. A handback refuses while a flag without one is on
/// ([`crate::handback`]); the others in `mirror_map` join here as their packages build them.
pub fn maps() -> Vec<Box<dyn MirrorMap>> {
    vec![
        crate::mirror_map::waits::map(),
        crate::mirror_map::landing::map(),
        crate::mirror_map::gates::map(),
    ]
}

/// Applies every built mapping to the rows a mirror writes (and checks against), table by table.
fn map_rows(rows: &mut JournalRows) {
    let view = kordlet_domain::view::MemView::new();
    let maps = maps();
    for table in rows.values_mut() {
        for (_, form) in table.values_mut() {
            for m in &maps {
                m.to_v1(&view, form);
            }
        }
    }
}

/// Whether a journal came from a v1 import, so a mirror is wanted.
pub fn wanted(journal: &Journal) -> bool {
    journal.readers().setting(manifest::TABLES_KEY).ok().flatten().is_some()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes. The mirror needs the data
/// directory, which this registration does not carry, so it runs as a service instead ([`service`]).
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: keeps the mirror of an imported journal current. It rebuilds the mirror when the journal moved,
/// at most every [`REBUILD_EVERY`]; a failed build is logged and retried at the next turn, never fatal.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let journal = deps.handle.journal().clone();
    if !wanted(&journal) {
        return None;
    }
    let task = tokio::spawn(async move {
        loop {
            let journal = journal.clone();
            let _ = tokio::task::spawn_blocking(move || rebuild_if_behind(&journal, &MirrorOpts::default())).await;
            tokio::time::sleep(REBUILD_EVERY).await;
        }
    });
    Some(kordlet_controller::ServiceHandle {
        name: "v1-mirror",
        state: None,
        task,
    })
}

/// Rebuilds the mirror when its watermark is not the journal's head; a failure is logged, never fatal.
pub fn rebuild_if_behind(journal: &Journal, opts: &MirrorOpts) -> Option<MirrorReport> {
    let head = journal.readers().head().ok().flatten().map_or(0, |h| h.seq);
    let path = mirror_dir(journal.dir()).join(MIRROR_DB);
    if watermark(&path, &opts.pragmas).ok().flatten() == Some(head) {
        return None;
    }
    match build(journal, opts) {
        Ok(report) => Some(report),
        Err(e) => {
            tracing::warn!(target: "kordlet::mirror", error = %e, "the v1 mirror could not be rebuilt");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_json_matches_json_dumps() {
        let v = json!({"a": [1, 2.5, "é\n"], "b": null, "c": manifest::NAN, "d": {"e": true}});
        assert_eq!(
            python_json(&v),
            "{\"a\": [1, 2.5, \"\\u00e9\\n\"], \"b\": null, \"c\": NaN, \"d\": {\"e\": true}}"
        );
        // Python escapes characters outside the BMP as a surrogate pair.
        assert_eq!(python_json(&json!("😀")), "\"\\ud83d\\ude00\"");
        // What Python writes, the importer reads back to the same value.
        let back: Value = manifest::parse_v1_json(&python_json(&v)).unwrap().0;
        assert_eq!(back, v);
    }

    #[test]
    fn a_live_lease_gets_its_token_back_only_when_the_vault_holds_the_same_one() {
        let dir = tempfile::tempdir().unwrap();
        let vault = TokenVault::open(&dir.path().join("vault.sqlite3"), Pragmas::default()).unwrap();
        vault.put("job-1", 1, "token-of-the-worker-0123456789").unwrap();
        let row = |status: &str, token: &str| {
            json!({"id": "job-1", "data": {"id": "job-1", "attempt": 1, "status": status, "worker_id": "w",
                   "lease_token_sha256": token_sha256(token)}})
        };
        let mut live = row("running", "token-of-the-worker-0123456789");
        assert!(matches!(restore_token(&mut live, Some(&vault)).unwrap(), Restored::Yes));
        assert_eq!(live["data"]["lease_token"], "token-of-the-worker-0123456789");
        assert!(live["data"].get("lease_token_sha256").is_none());
        let mut other = row("running", "a-token-the-vault-never-held-012345");
        assert!(matches!(
            restore_token(&mut other, Some(&vault)).unwrap(),
            Restored::Missing
        ));
        assert!(other["data"].get("lease_token").is_none());
        let mut done = row("succeeded", "token-of-the-worker-0123456789");
        assert!(matches!(
            restore_token(&mut done, Some(&vault)).unwrap(),
            Restored::NotLive
        ));
        assert!(done["data"].get("lease_token").is_none());
    }
}
