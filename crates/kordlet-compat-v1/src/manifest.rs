//! The v1 row model, the import manifest and the importer's entry point (`ARCHITECTURE.md` 11.3).
//!
//! # Rows
//!
//! A v1 row is read as a JSON object of its columns: integers and reals as numbers, text as strings, blobs as
//! `{"$base64": "..."}`, and every JSON column (`data`) parsed. Python's writer may emit `NaN`, `Infinity` and
//! `-Infinity` (v1's `set_setting` calls `json.dumps` without `allow_nan=False`); serde rejects them, so they are read
//! as the sentinel strings [`NAN`], [`INFINITY`] and [`NEG_INFINITY`] and the row is reported.
//!
//! # Hashes
//!
//! A row hash is SHA-256 over the canonical JSON of the row's *hash form*: the row object with a job's plaintext
//! `lease_token` replaced by its `lease_token_sha256`, exactly the form the journal keeps. Hashes are therefore over
//! semantic JSON, not over the bytes Python wrote (`", "` separators, `\u` escapes). A table's hash root is SHA-256
//! over the lines `canonical(primary key) LF hex(row hash) LF` in primary-key order. The manifest's
//! `snapshot_sha256` is SHA-256 over the canonical JSON of its table list, so a manifest rebuilt from the journal
//! ([`from_journal`]) has the same digest exactly when every table matches. It identifies the snapshot's content,
//! not the bytes of the snapshot file (which change with page layout while the rows do not).
//!
//! # The manifest event
//!
//! Each import journals one `system.import_manifest` event ([`journal_manifest`]) carrying that digest, every table's
//! row count and hash root, the highest v1 event id copied and the per-rule redaction and canary hit counts. It is
//! appended only when the payload differs from the last one journaled, so a repeated import appends nothing.
//!
//! # Homes
//!
//! Each v1 table with a typed v2 entity has a [`Typed`] spec: the entity kind, the columns that repeat a document
//! field, and the document fields kept outside the journal because v1 rewrites them on every heartbeat or claim
//! (`jobs.lease_until`, `workers.last_seen`; `ARCHITECTURE.md` 3.4). Every other row, and any typed row whose columns
//! cannot be rebuilt from its document, is also kept verbatim (in hash form) in the passthrough entity
//! ([`crate::import::settings::PASSTHROUGH`]), so every v1 row is reachable from the journal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::Engine;
use kordlet_journal::db::{self, Mode, Pragmas};
use kordlet_journal::{Journal, JournalError, TxError};
use kordlet_types::events::system::{ImportManifest as ImportManifestEvent, ImportTable, SystemEvent};
use kordlet_types::{EntityKind, Event, NewEvent, TsUs, canonical_json, sha256};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::import;
use crate::import::events::{Op, SecretHit};

/// The sentinel a Python `NaN` is read as.
pub const NAN: &str = "$kordlet:NaN";
/// The sentinel a Python `Infinity` is read as.
pub const INFINITY: &str = "$kordlet:Infinity";
/// The sentinel a Python `-Infinity` is read as.
pub const NEG_INFINITY: &str = "$kordlet:-Infinity";

/// The journal setting that holds the last v1 event id copied into the journal.
pub const CURSOR_KEY: &str = "v1.import.cursor";
/// The journal setting that holds the last v1 transcript sequence copied.
pub const TRANSCRIPT_CURSOR_KEY: &str = "v1.import.transcript_seq";
/// The journal setting that holds the names of the v1 tables at the last import.
pub const TABLES_KEY: &str = "v1.import.tables";
/// The journal setting that holds the manifest of the last import.
pub const MANIFEST_KEY: &str = "v1.import.manifest";
/// The journal setting that holds the payload of the last `system.import_manifest` event, so an import whose
/// manifest did not change appends none.
pub const MANIFEST_EVENT_KEY: &str = "v1.import.manifest_event";
/// The stream of the importer's `system.import_manifest` events.
pub const MANIFEST_STREAM: &str = "system:v1-import";

/// Why an import or a tail pass failed.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("journal: {0}")]
    Journal(#[from] JournalError),
    #[error("journal transaction: {0}")]
    Tx(#[from] TxError),
    #[error("v1 database: {0}")]
    Sqlite(String),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid: {0}")]
    Invalid(String),
    /// The journal has taken authority (epoch above 0): v1's rows are no longer the source of truth, so an import
    /// or a tail pass would overwrite live documents with stale ones.
    #[error("the journal took authority (epoch {0}); v1 is no longer imported or tailed into it")]
    AuthorityTaken(i64),
}

/// Refuses once the journal has taken authority (`authority.acquired` is journaled).
pub fn refuse_after_authority(journal: &Journal) -> Result<(), ImportError> {
    match journal.readers().epoch()? {
        0 => Ok(()),
        epoch => Err(ImportError::AuthorityTaken(epoch)),
    }
}

impl From<rusqlite::Error> for ImportError {
    fn from(e: rusqlite::Error) -> Self {
        ImportError::Sqlite(e.to_string())
    }
}

/// A v1 table the importer knows: its primary key and the columns that hold JSON text.
#[derive(Debug, Clone, Copy)]
pub struct TableSpec {
    pub name: &'static str,
    pub key: &'static [&'static str],
    pub json: &'static [&'static str],
}

/// Every table v1 creates: `swarmhub/store.py:35-49` and the module tables (`auth.py:63-68`, `board.py:36-38`,
/// `brainstorm.py:161-162`, `hub_intake.py:133-136`, `session_history.py:179-192`).
pub const TABLES: &[TableSpec] = &[
    TableSpec {
        name: "runs",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "jobs",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "workers",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "nodes",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "events",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "messages",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "settings",
        key: &["key"],
        json: &["data"],
    },
    TableSpec {
        name: "submissions",
        key: &["key"],
        json: &[],
    },
    TableSpec {
        name: "transcript",
        key: &["job_id", "entry_id"],
        json: &["data"],
    },
    TableSpec {
        name: "auth_credentials",
        key: &["id"],
        json: &[],
    },
    TableSpec {
        name: "auth_challenges",
        key: &["id"],
        json: &[],
    },
    TableSpec {
        name: "auth_sessions",
        key: &["id"],
        json: &[],
    },
    TableSpec {
        name: "auth_meta",
        key: &["id"],
        json: &[],
    },
    TableSpec {
        name: "board_cards",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "board_submissions",
        key: &["id"],
        json: &[],
    },
    TableSpec {
        name: "brainstorm_drafts",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "brainstorm_requests",
        key: &["id"],
        json: &["data"],
    },
    TableSpec {
        name: "hub_intake_origins",
        key: &["task_id"],
        json: &[],
    },
    TableSpec {
        name: "session_history_imports",
        key: &["session_key"],
        json: &[],
    },
];

/// A table as found in a v1 database (known or not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub name: String,
    pub key: Vec<String>,
    pub json: Vec<String>,
    pub known: bool,
}

/// One v1 row. `Debug` shows a job's `lease_token` as `<redacted>`, never the plaintext.
#[derive(Clone, PartialEq)]
pub struct V1Row {
    pub table: String,
    /// The primary-key values, in key order.
    pub key: Value,
    /// Every column, JSON columns parsed.
    pub columns: Map<String, Value>,
    /// The row held a `NaN` or an infinity.
    pub nonfinite: bool,
}

impl std::fmt::Debug for V1Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut columns = self.columns.clone();
        if let Some(Value::Object(data)) = columns.get_mut("data")
            && let Some(token) = data.get_mut("lease_token")
            && token.is_string()
        {
            *token = Value::String("<redacted>".into());
        }
        f.debug_struct("V1Row")
            .field("table", &self.table)
            .field("key", &self.key)
            .field("columns", &columns)
            .field("nonfinite", &self.nonfinite)
            .finish()
    }
}

impl V1Row {
    /// A column as a string.
    pub fn text(&self, column: &str) -> Option<&str> {
        self.columns.get(column).and_then(Value::as_str)
    }

    /// Where this row is, for reports: `table` and the canonical primary key.
    pub fn locator(&self) -> RowRef {
        RowRef {
            table: self.table.clone(),
            key: kordlet_types::canonical::canonical_string(&self.key),
        }
    }
}

/// A row named in a report by table and primary key, never by content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowRef {
    pub table: String,
    pub key: String,
}

pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The tables of a v1 database, in name order, without SQLite's own.
pub fn table_infos(conn: &Connection) -> Result<Vec<TableInfo>, ImportError> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
    let names: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if let Some(spec) = TABLES.iter().find(|t| t.name == name) {
            out.push(TableInfo {
                name,
                key: spec.key.iter().map(|s| s.to_string()).collect(),
                json: spec.json.iter().map(|s| s.to_string()).collect(),
                known: true,
            });
            continue;
        }
        // A table a later v1 release added: its declared primary key, or the rowid; a `data` column is JSON.
        let mut info = conn.prepare(&format!("PRAGMA table_info({})", quote(&name)))?;
        let mut cols: Vec<(String, i64)> = info
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))?
            .collect::<Result<_, _>>()?;
        let json = cols
            .iter()
            .filter(|(c, _)| c == "data")
            .map(|(c, _)| c.clone())
            .collect();
        cols.retain(|(_, pk)| *pk > 0);
        cols.sort_by_key(|(_, pk)| *pk);
        let key = if cols.is_empty() {
            vec!["rowid".to_string()]
        } else {
            cols.into_iter().map(|(c, _)| c).collect()
        };
        out.push(TableInfo {
            name,
            key,
            json,
            known: false,
        });
    }
    Ok(out)
}

/// Parses JSON text as v1 wrote it. Python's `NaN`, `Infinity` and `-Infinity` outside strings become the sentinel
/// strings; the flag says whether any was found.
pub fn parse_v1_json(text: &str) -> Result<(Value, bool), serde_json::Error> {
    match serde_json::from_str(text) {
        Ok(v) => Ok((v, false)),
        Err(e) => {
            let replaced = replace_nonfinite(text);
            if replaced == text {
                return Err(e);
            }
            serde_json::from_str(&replaced).map(|v| (v, true))
        }
    }
}

fn replace_nonfinite(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_string = false;
    let mut escaped = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let mut matched = false;
        for (token, sentinel) in [("-Infinity", NEG_INFINITY), ("Infinity", INFINITY), ("NaN", NAN)] {
            if rest.starts_with(token) {
                out.push('"');
                out.push_str(sentinel);
                out.push('"');
                rest = &rest[token.len()..];
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if c == '"' {
            in_string = true;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn column_value(table: &TableInfo, column: &str, v: ValueRef<'_>, nonfinite: &mut bool) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => match serde_json::Number::from_f64(f) {
            Some(n) => Value::Number(n),
            None => {
                *nonfinite = true;
                Value::String(
                    if f.is_nan() {
                        NAN
                    } else if f > 0.0 {
                        INFINITY
                    } else {
                        NEG_INFINITY
                    }
                    .to_string(),
                )
            }
        },
        ValueRef::Text(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if table.json.iter().any(|c| c == column) {
                match parse_v1_json(&text) {
                    Ok((value, nf)) => {
                        *nonfinite |= nf;
                        value
                    }
                    // Not JSON after all: kept as text, so the row still round-trips.
                    Err(_) => Value::String(text.into_owned()),
                }
            } else {
                Value::String(text.into_owned())
            }
        }
        ValueRef::Blob(bytes) => json!({"$base64": base64::engine::general_purpose::STANDARD.encode(bytes)}),
    }
}

pub(crate) fn row_from(
    table: &TableInfo,
    names: &[String],
    r: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<V1Row> {
    let mut columns = Map::new();
    let mut nonfinite = false;
    for (i, name) in names.iter().enumerate() {
        let v = column_value(table, name, r.get_ref(i + offset)?, &mut nonfinite);
        columns.insert(name.clone(), v);
    }
    let key = Value::Array(
        table
            .key
            .iter()
            .map(|k| {
                if k == "rowid" {
                    r.get::<_, i64>(0).map(Value::from).unwrap_or(Value::Null)
                } else {
                    columns.get(k).cloned().unwrap_or(Value::Null)
                }
            })
            .collect(),
    );
    Ok(V1Row {
        table: table.name.clone(),
        key,
        columns,
        nonfinite,
    })
}

/// Reads up to `limit` rows with a rowid above `after`, in rowid order, with their rowids.
pub fn read_rows(
    conn: &Connection,
    table: &TableInfo,
    after: i64,
    limit: usize,
) -> Result<Vec<(i64, V1Row)>, ImportError> {
    let sql = format!(
        "SELECT rowid, * FROM {} WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
        quote(&table.name)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let names: Vec<String> = stmt.column_names().skip(1).map(|s| s.to_string()).collect();
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(rusqlite::params![after, limit], |r| {
            Ok((r.get::<_, i64>(0)?, row_from(table, &names, r, 1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Reads the rows whose `column` equals `value` (at most `limit`).
pub fn read_where(
    conn: &Connection,
    table: &TableInfo,
    column: &str,
    value: &str,
    limit: usize,
) -> Result<Vec<V1Row>, ImportError> {
    Ok(read_where_after(conn, table, column, value, 0, limit)?
        .into_iter()
        .map(|(_, r)| r)
        .collect())
}

/// Reads up to `limit` rows whose `column` equals `value` and whose rowid is above `after`, in rowid order, with
/// their rowids, so a caller can page through them in short reads.
pub fn read_where_after(
    conn: &Connection,
    table: &TableInfo,
    column: &str,
    value: &str,
    after: i64,
    limit: usize,
) -> Result<Vec<(i64, V1Row)>, ImportError> {
    let sql = format!(
        "SELECT rowid, * FROM {} WHERE {} = ?1 AND rowid > ?2 ORDER BY rowid LIMIT ?3",
        quote(&table.name),
        quote(column)
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let names: Vec<String> = stmt.column_names().skip(1).map(|s| s.to_string()).collect();
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(rusqlite::params![value, after, limit], |r| {
            Ok((r.get::<_, i64>(0)?, row_from(table, &names, r, 1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The hash form of a row: the row object, with a job's plaintext lease token replaced by its hash.
pub fn hash_form(row: &V1Row) -> Value {
    let mut columns = row.columns.clone();
    if row.table == "jobs"
        && let Some(Value::Object(data)) = columns.get_mut("data")
    {
        import::jobs::hash_token(data);
    }
    Value::Object(columns)
}

/// SHA-256 of the canonical JSON of a hash form.
pub fn row_hash(form: &Value) -> [u8; 32] {
    sha256(&canonical_json(form))
}

/// Collects (primary key, row hash) pairs of one table.
#[derive(Debug, Default, Clone)]
pub struct RootBuilder {
    rows: BTreeMap<Vec<u8>, [u8; 32]>,
}

impl RootBuilder {
    /// Adds or replaces the row with this key.
    pub fn put(&mut self, key: &Value, form: &Value) {
        self.rows.insert(canonical_json(key), row_hash(form));
    }

    /// The table's entry of the manifest.
    pub fn finish(&self, name: &str) -> TableManifest {
        let mut text = Vec::with_capacity(self.rows.len() * 100);
        for (key, hash) in &self.rows {
            text.extend_from_slice(key);
            text.push(b'\n');
            text.extend_from_slice(hex::encode(hash).as_bytes());
            text.push(b'\n');
        }
        TableManifest {
            name: name.to_string(),
            rows: self.rows.len() as u64,
            hash_root: hex::encode(sha256(&text)),
        }
    }
}

/// One table of a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableManifest {
    pub name: String,
    pub rows: u64,
    pub hash_root: String,
}

/// The manifest of a v1 database: row counts and hash roots per table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportManifest {
    pub snapshot_sha256: String,
    pub tables: Vec<TableManifest>,
}

impl ImportManifest {
    /// A manifest over these tables (sorted by name).
    pub fn seal(mut tables: Vec<TableManifest>) -> Self {
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let value = serde_json::to_value(&tables).unwrap_or(Value::Null);
        ImportManifest {
            snapshot_sha256: hex::encode(sha256(&canonical_json(&value))),
            tables,
        }
    }

    /// The entry of one table.
    pub fn table(&self, name: &str) -> Option<&TableManifest> {
        self.tables.iter().find(|t| t.name == name)
    }

    /// The tables whose counts or roots differ, by name.
    pub fn differences(&self, other: &ImportManifest) -> Vec<String> {
        let names: BTreeSet<&str> = self
            .tables
            .iter()
            .chain(other.tables.iter())
            .map(|t| t.name.as_str())
            .collect();
        names
            .into_iter()
            .filter(|n| self.table(n) != other.table(n))
            .map(str::to_string)
            .collect()
    }
}

/// Builds the manifest of a v1 database, and lists the rows that held a `NaN` or an infinity.
pub fn build(conn: &Connection) -> Result<(ImportManifest, Vec<RowRef>), ImportError> {
    let mut tables = Vec::new();
    let mut nonfinite = Vec::new();
    for info in table_infos(conn)? {
        let mut root = RootBuilder::default();
        let mut after = 0;
        loop {
            let rows = read_rows(conn, &info, after, 1000)?;
            let Some((last, _)) = rows.last() else { break };
            after = *last;
            for (_, row) in rows {
                if row.nonfinite {
                    nonfinite.push(row.locator());
                }
                root.put(&row.key, &hash_form(&row));
            }
        }
        tables.push(root.finish(&info.name));
    }
    Ok((ImportManifest::seal(tables), nonfinite))
}

/// A v1 table whose rows are typed v2 documents.
#[derive(Debug, Clone)]
pub struct Typed {
    pub table: &'static str,
    pub kind: EntityKind,
    /// Columns besides the key that repeat the document field of the same name.
    pub columns: &'static [&'static str],
    /// Document fields kept in the non-journaled `volatile` table instead of the document.
    pub volatile: &'static [&'static str],
}

/// Every typed table. `settings` is typed too, through [`import::settings`], because its document wraps the value.
pub const TYPED: &[Typed] = &[
    import::runs::RUNS,
    import::runs::MESSAGES,
    import::jobs::JOBS,
    import::nodes::WORKERS,
    import::nodes::NODES,
    import::board::CARDS,
    import::brainstorm::DRAFTS,
];

/// A v1 table without a `data` column whose rows are typed v2 documents with v1's columns as the document.
#[derive(Debug, Clone)]
pub struct Columnar {
    pub table: &'static str,
    pub kind: EntityKind,
    /// v1's primary key column.
    pub key: &'static str,
    /// The column whose value is the document's id: the key itself, or another column v1 keeps unique.
    pub id: &'static str,
    /// Every column of the table.
    pub columns: &'static [&'static str],
}

/// Every columnar typed table. The deciders read and write these documents (hub intake's dedupe by hub task, session
/// history's by session key and source identity), so they must cross a flip as documents and a handback as rows: a
/// row left out would make the other controller import the same hub task or session again as a second card.
pub const COLUMNAR: &[Columnar] = &[
    Columnar {
        table: "hub_intake_origins",
        kind: kordlet_domain::hub_intake::ORIGIN_KIND,
        key: "task_id",
        id: "task_id",
        columns: &[
            "task_id",
            "card_id",
            "project",
            "source_updated_at",
            "fingerprint",
            "imported_at",
        ],
    },
    Columnar {
        table: "session_history_imports",
        kind: kordlet_domain::session_history::IMPORT_KIND,
        key: "session_key",
        id: "run_id",
        columns: &[
            "session_key",
            "project",
            "card_id",
            "run_id",
            "updated_at",
            "source_identity",
        ],
    },
];

/// The v1 row of a columnar document: each column from the document (the id column from the document's id when the
/// document does not repeat it), absent columns as `null`.
pub fn columnar_row(spec: &Columnar, id: &str, doc: &Map<String, Value>) -> Map<String, Value> {
    spec.columns
        .iter()
        .map(|c| {
            let value = match doc.get(*c) {
                Some(v) => v.clone(),
                None if *c == spec.id => Value::String(id.to_string()),
                None => Value::Null,
            };
            (c.to_string(), value)
        })
        .collect()
}

/// A typed row split into its document and the values kept outside the journal.
#[derive(Debug, Clone, PartialEq)]
pub struct Split {
    pub kind: EntityKind,
    pub id: String,
    pub doc: Map<String, Value>,
    /// `(field, value)`; `None` when the row does not have the field.
    pub volatile: Vec<(String, Option<Value>)>,
}

/// Splits a typed row; `None` when its key is not a string or its `data` is not an object.
pub fn split(spec: &Typed, row: &V1Row) -> Option<Split> {
    let id = row.key.get(0)?.as_str()?.to_string();
    let Some(Value::Object(data)) = hash_form(row).get("data").cloned() else {
        return None;
    };
    let mut doc = data;
    let volatile = spec.volatile.iter().map(|f| (f.to_string(), doc.remove(*f))).collect();
    Some(Split {
        kind: spec.kind.clone(),
        id,
        doc,
        volatile,
    })
}

/// Rebuilds the hash form of a typed row from its document and its volatile values.
pub fn join(spec: &Typed, id: &str, doc: &Map<String, Value>, volatile: &Map<String, Value>) -> Value {
    let key_column = TABLES
        .iter()
        .find(|t| t.name == spec.table)
        .and_then(|t| t.key.first())
        .copied()
        .unwrap_or("id");
    let mut row = Map::new();
    row.insert(key_column.to_string(), Value::String(id.to_string()));
    for column in spec.columns {
        row.insert(column.to_string(), doc.get(*column).cloned().unwrap_or(Value::Null));
    }
    let mut data = doc.clone();
    for field in spec.volatile {
        if let Some(v) = volatile.get(*field) {
            data.insert(field.to_string(), v.clone());
        }
    }
    row.insert("data".to_string(), Value::Object(data));
    Value::Object(row)
}

/// What one v1 row becomes. `Debug` counts the tokens and never shows them.
#[derive(Default)]
pub struct RowOps {
    pub ops: Vec<Op>,
    /// Plaintext lease tokens of live leases: `(job, attempt, token)`. They go to the token vault, never the journal;
    /// any other attempt of the same job is dropped from the vault.
    pub tokens: Vec<(String, i64, String)>,
    /// Jobs whose lease ended: every token of theirs is dropped from the vault.
    pub vault_clear: Vec<String>,
}

impl std::fmt::Debug for RowOps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowOps")
            .field("ops", &self.ops)
            .field("tokens", &self.tokens.len())
            .field("vault_clear", &self.vault_clear)
            .finish()
    }
}

impl RowOps {
    /// Brings the token vault in line with this row: stores its live token and drops the job's other tokens.
    /// Returns the number of tokens stored.
    pub fn store_tokens(&self, vault: &crate::tokens::TokenVault) -> Result<usize, ImportError> {
        for (job, attempt, token) in &self.tokens {
            vault.put(job, *attempt, token)?;
            vault.retain(job, Some(*attempt))?;
        }
        for job in &self.vault_clear {
            vault.retain(job, None)?;
        }
        Ok(self.tokens.len())
    }
}

/// The journal operations of one row of a table other than `events` and `transcript`.
pub fn ops_for_row(row: &V1Row) -> RowOps {
    let mut out = RowOps::default();
    let form = hash_form(row);
    if row.table == "settings" {
        if let Some(op) = import::settings::typed_op(row) {
            out.ops.push(op);
            // A key typed only by a later release (`import::settings::V2_KEYS`) may have been kept verbatim before.
            out.ops.push(import::settings::clear_passthrough_op(row));
            return out;
        }
        out.ops.push(import::settings::passthrough_op(row, &form));
        return out;
    }
    if let Some(spec) = COLUMNAR.iter().find(|t| t.table == row.table) {
        let id = form.get(spec.id).and_then(Value::as_str).filter(|id| !id.is_empty());
        let (Some(id), Value::Object(columns)) = (id, &form) else {
            out.ops.push(import::settings::passthrough_op(row, &form));
            return out;
        };
        out.ops.push(Op::Doc {
            kind: spec.kind.clone(),
            id: id.to_string(),
            doc: columns.clone(),
        });
        // A row whose columns are not exactly the table's is also kept verbatim, so it still round-trips.
        if Value::Object(columnar_row(spec, id, columns)) != form {
            out.ops.push(import::settings::passthrough_op(row, &form));
        } else {
            out.ops.push(import::settings::clear_passthrough_op(row));
        }
        return out;
    }
    let Some(spec) = TYPED.iter().find(|t| t.table == row.table) else {
        out.ops.push(import::settings::passthrough_op(row, &form));
        return out;
    };
    let Some(split) = split(spec, row) else {
        out.ops.push(import::settings::passthrough_op(row, &form));
        return out;
    };
    let volatile: Map<String, Value> = split
        .volatile
        .iter()
        .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
        .collect();
    let rebuilt = join(spec, &split.id, &split.doc, &volatile);
    if spec.table == "jobs" {
        import::jobs::extra_ops(row, &split, &mut out);
    }
    if spec.table == "workers" {
        import::nodes::extra_ops(&split, &mut out);
    }
    for (field, value) in &split.volatile {
        out.ops.push(Op::Volatile {
            kind: split.kind.clone(),
            id: split.id.clone(),
            key: field.clone(),
            value: value.clone(),
        });
    }
    out.ops.push(Op::Doc {
        kind: split.kind.clone(),
        id: split.id.clone(),
        doc: split.doc,
    });
    // A row whose columns disagree with its document is also kept verbatim, so it still round-trips.
    if rebuilt != form {
        out.ops.push(import::settings::passthrough_op(row, &form));
    } else {
        out.ops.push(import::settings::clear_passthrough_op(row));
    }
    out
}

/// Every v1 row the journal holds, per table: canonical primary key to `(primary key, hash form)`. Every typed
/// document, every passthrough row, every event with a v1 cursor and every transcript entry; a table the import saw
/// is present even when it has no rows. This is the inverse of the import; the mirror writes these rows and
/// [`from_journal`] hashes them.
pub type JournalRows = BTreeMap<String, BTreeMap<Vec<u8>, (Value, Value)>>;

/// The v1 rows the journal holds ([`JournalRows`]).
pub fn journal_rows(journal: &Journal, pragmas: &Pragmas) -> Result<JournalRows, ImportError> {
    let read = journal.readers();
    let names: Vec<String> = read
        .setting(TABLES_KEY)?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut rows: JournalRows = names.iter().map(|n| (n.clone(), BTreeMap::new())).collect();
    let mut put = |table: &str, key: Value, form: Value| {
        rows.entry(table.to_string())
            .or_default()
            .insert(canonical_json(&key), (key, form));
    };
    for spec in TYPED {
        for doc in read.entities_of(spec.kind.clone())? {
            let Value::Object(map) = &doc.doc else { continue };
            if map.is_empty() {
                continue;
            }
            let mut volatile = Map::new();
            for field in spec.volatile {
                if let Some(v) = read.volatile(spec.kind.clone(), &doc.id, field)? {
                    volatile.insert(field.to_string(), v);
                }
            }
            let form = join(spec, &doc.id, map, &volatile);
            put(spec.table, json!([doc.id]), form);
        }
    }
    for spec in COLUMNAR {
        for doc in read.entities_of(spec.kind.clone())? {
            let Value::Object(map) = &doc.doc else { continue };
            if map.is_empty() {
                continue;
            }
            let form = columnar_row(spec, &doc.id, map);
            let Some(key) = form.get(spec.key).filter(|k| k.is_string()).cloned() else {
                continue;
            };
            put(spec.table, json!([key]), Value::Object(form));
        }
    }
    for (key, form) in import::settings::typed_rows(&read)? {
        put("settings", key, form);
    }
    for (key, form) in import::events::rows_from_journal(&read)? {
        put("events", key, form);
    }
    for (key, form) in import::transcript::rows_from_journal(journal, pragmas)? {
        put("transcript", key, form);
    }
    // Passthrough rows last: they override a typed row of the same key.
    for (table, key, form) in import::settings::passthrough_rows(&read)? {
        put(&table, key, form);
    }
    Ok(rows)
}

/// The canonical primary keys of `table`'s rows in the journal's insertion order: the `entities` rowid of each
/// typed or passthrough document, which an upsert keeps, as v1's own tables keep a row's rowid.
///
/// v1 reads several tables without `ORDER BY` (`store.all("messages", run_id)`, `store.all("jobs", run_id)`), which
/// answers in rowid order, and takes the last message or the first stopped step from that order. A mirror that
/// inserted rows in key order would hand v1 another order than the one the rows were written in, and v1 would act on
/// the wrong row after a handback. The mirror inserts in this order; keys it does not list come after, in key order.
pub fn insertion_order(read: &kordlet_journal::ReadPool, table: &str) -> Result<Vec<Vec<u8>>, ImportError> {
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut push = |key: &Value| {
        let canonical = canonical_json(key);
        if seen.insert(canonical.clone()) {
            keys.push(canonical);
        }
    };
    let present = |doc: &Value| doc.as_object().is_some_and(|m| !m.is_empty());
    if let Some(spec) = TYPED.iter().find(|t| t.table == table) {
        for doc in read.entities_of(spec.kind.clone())? {
            if present(&doc.doc) {
                push(&json!([doc.id]));
            }
        }
    }
    if let Some(spec) = COLUMNAR.iter().find(|t| t.table == table) {
        for doc in read.entities_of(spec.kind.clone())? {
            let Value::Object(map) = &doc.doc else { continue };
            if let Some(key) = columnar_row(spec, &doc.id, map)
                .remove(spec.key)
                .filter(Value::is_string)
            {
                push(&json!([key]));
            }
        }
    }
    if table == "settings" {
        for doc in read.entities_of(kordlet_domain::entities::settings::KIND)? {
            if present(&doc.doc) {
                push(&json!([doc.id]));
            }
        }
    }
    for doc in read.entities_of(import::settings::PASSTHROUGH)? {
        if doc.doc.get("table").and_then(Value::as_str) == Some(table)
            && let Some(key) = doc.doc.get("key")
        {
            push(key);
        }
    }
    Ok(keys)
}

/// Rebuilds the manifest of the v1 database from the journal. Equal to the source manifest exactly when the import
/// (and the tailer since) lost nothing.
pub fn from_journal(journal: &Journal, pragmas: &Pragmas) -> Result<ImportManifest, ImportError> {
    Ok(manifest_of(&journal_rows(journal, pragmas)?))
}

/// The manifest of a set of rows in hash form.
pub fn manifest_of(rows: &JournalRows) -> ImportManifest {
    let tables = rows
        .iter()
        .map(|(name, table)| {
            let mut root = RootBuilder::default();
            for (key, form) in table.values() {
                root.put(key, form);
            }
            root.finish(name)
        })
        .collect();
    ImportManifest::seal(tables)
}

/// Options of [`import`].
#[derive(Clone)]
pub struct ImportOpts {
    /// Pragmas of every connection the importer opens (the v1 snapshot, `transcript.db`, the token vault).
    pub pragmas: Pragmas,
    /// The time of the field-change events the import writes; by default the newest v1 event's time.
    pub now: Option<TsUs>,
    /// v1's artifact directory; by default `artifacts/` next to the v1 database.
    pub artifacts_dir: Option<PathBuf>,
    /// The token vault; by default `<journal>/v1-mirror/lease-tokens.sqlite3`.
    pub vault: Option<PathBuf>,
    /// Rows per writer job.
    pub batch: usize,
}

impl Default for ImportOpts {
    fn default() -> Self {
        ImportOpts {
            pragmas: Pragmas::default(),
            now: None,
            artifacts_dir: None,
            vault: None,
            batch: 500,
        }
    }
}

impl std::fmt::Debug for ImportOpts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportOpts")
            .field("now", &self.now)
            .field("artifacts_dir", &self.artifacts_dir)
            .field("vault", &self.vault)
            .field("batch", &self.batch)
            .finish_non_exhaustive()
    }
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportReport {
    /// The manifest of the v1 snapshot.
    pub manifest: Option<ImportManifest>,
    /// Journal events appended by this run (0 for a repeated import).
    pub events_appended: usize,
    /// v1 events copied by this run.
    pub v1_events: usize,
    /// Rows that held a `NaN` or an infinity (mapped to sentinels).
    pub nonfinite: Vec<RowRef>,
    /// Redaction-pattern and canary hits in copied events and journaled document changes, by sequence number and
    /// rule.
    pub secret_hits: Vec<SecretHit>,
    /// v1 event ids whose journal cursor differs from the id.
    pub cursor_mismatches: Vec<i64>,
    /// Tables this binary does not know, kept verbatim.
    pub unknown_tables: Vec<String>,
    /// Plaintext lease tokens moved to the token vault.
    pub live_leases: usize,
    /// Transcript entries copied.
    pub transcript_rows: usize,
    /// Artifacts linked into the content-addressed store.
    pub artifacts: usize,
    /// Node execution profiles that bypass permission prompts, as explicit enrollments. They are also stored in
    /// the journal setting [`import::nodes::BYPASS_KEY`].
    pub bypass_enrollments: Vec<import::nodes::BypassEnrollment>,
    /// Whether this run journaled a `system.import_manifest` event (false when the manifest did not change).
    pub manifest_journaled: bool,
}

/// The token vault of a journal, as the importer opens it.
pub fn vault_path(journal: &Journal, opts: &ImportOpts) -> PathBuf {
    opts.vault
        .clone()
        .unwrap_or_else(|| crate::tokens::TokenVault::default_path(journal.dir()))
}

/// Imports a v1 database into the journal (`ARCHITECTURE.md` 11.3).
///
/// The v1 file is opened read-only and copied through SQLite's backup API (so committed transactions still in its
/// WAL are included); the copy is read and removed. The import is deterministic and idempotent: v1 events after
/// the stored cursor are appended with their v1 time, documents are written as field changes only where they differ,
/// and a second import of the same database appends nothing.
///
/// The snapshot copy (which holds v1's plaintext lease tokens) is removed on every exit path, failures included.
pub fn import(v1_db: &Path, journal: &Journal, opts: &ImportOpts) -> Result<ImportReport, ImportError> {
    refuse_after_authority(journal)?;
    let work = journal.dir().join("v1-import");
    db::private_dir(&work)?;
    let snapshot_path = work.join("snapshot.sqlite3");
    remove_db_files(&snapshot_path);
    let mut report = {
        let _guard = RemoveOnDrop(snapshot_path.clone());
        let conn = snapshot(v1_db, &snapshot_path, &opts.pragmas)?;
        let report = import_from(&conn, journal, opts);
        drop(conn);
        report?
    };
    let artifacts = opts
        .artifacts_dir
        .clone()
        .unwrap_or_else(|| v1_db.parent().unwrap_or(Path::new(".")).join("artifacts"));
    report.artifacts = import::artifacts::import_dir(&artifacts, journal)?;
    Ok(report)
}

/// Removes a database and its side files when dropped.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        remove_db_files(&self.0);
    }
}

fn remove_db_files(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// Copies a v1 database through the backup API into `dest` and returns a connection to the copy.
pub fn snapshot(v1_db: &Path, dest: &Path, pragmas: &Pragmas) -> Result<Connection, ImportError> {
    if !v1_db.is_file() {
        return Err(ImportError::Invalid(format!("no v1 database at {}", v1_db.display())));
    }
    let src = db::open(v1_db, Mode::ReadOnly, pragmas.clone())?;
    let mut dst = db::open(dest, Mode::ReadWrite, pragmas.clone())?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        // One step: the copy holds one read transaction on the source, so a write to the live database between
        // steps cannot restart it, and it never livelocks on a busy controller.
        backup.run_to_completion(i32::MAX, std::time::Duration::ZERO, None)?;
    }
    Ok(dst)
}

/// Imports from an open v1 connection (a snapshot, or a stopped database).
pub fn import_from(conn: &Connection, journal: &Journal, opts: &ImportOpts) -> Result<ImportReport, ImportError> {
    refuse_after_authority(journal)?;
    let infos = table_infos(conn)?;
    let mut report = ImportReport {
        unknown_tables: infos.iter().filter(|t| !t.known).map(|t| t.name.clone()).collect(),
        ..ImportReport::default()
    };
    let names: Vec<String> = infos.iter().map(|t| t.name.clone()).collect();
    let now = match opts.now {
        Some(t) => t,
        None => import::events::newest_time(conn)?.unwrap_or(TsUs(0)),
    };
    import::events::apply_ops(
        journal,
        vec![Op::Setting {
            key: TABLES_KEY.into(),
            value: json!(names),
        }],
        now,
    )?;
    if let Some(events) = infos.iter().find(|t| t.name == "events") {
        let synced = import::events::sync_events(conn, events, journal, opts.batch)?;
        report.v1_events = synced.v1_events;
        report.events_appended += synced.appended;
        report.secret_hits = synced.secret_hits;
        report.cursor_mismatches = synced.cursor_mismatches;
    }
    let vault = crate::tokens::TokenVault::open(&vault_path(journal, opts), opts.pragmas.clone())?;
    for info in infos.iter().filter(|t| t.name != "events" && t.name != "transcript") {
        let synced = sync_table(conn, info, journal, &vault, now, opts.batch, true)?;
        report.events_appended += synced.appended;
        report.live_leases += synced.tokens;
        report.secret_hits.extend(synced.secret_hits);
    }
    report.bypass_enrollments = import::nodes::sync_bypass(conn, &infos, journal, now)?;
    if let Some(transcript) = infos.iter().find(|t| t.name == "transcript") {
        report.transcript_rows =
            import::transcript::sync(conn, transcript, journal, &opts.pragmas, 0, usize::MAX)?.rows;
    }
    let (manifest, nonfinite) = build(conn)?;
    report.nonfinite = nonfinite;
    import::events::apply_ops(
        journal,
        vec![Op::Setting {
            key: MANIFEST_KEY.into(),
            value: serde_json::to_value(&manifest).unwrap_or(Value::Null),
        }],
        now,
    )?;
    let journaled = journal_manifest(journal, &manifest, now)?;
    report.manifest_journaled = journaled > 0;
    report.events_appended += journaled;
    report.manifest = Some(manifest);
    Ok(report)
}

/// The `system.import_manifest` event of a manifest (`ARCHITECTURE.md` 11.3): the manifest's digest, the row count
/// and hash root of every table, the highest v1 event id copied, and the redaction-pattern and canary hits of every
/// copied event counted per rule (never their text).
pub fn manifest_event(journal: &Journal, manifest: &ImportManifest) -> Result<ImportManifestEvent, ImportError> {
    let read = journal.readers();
    let redaction_hits = read
        .setting(import::events::REDACTION_HITS_KEY)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    Ok(ImportManifestEvent {
        snapshot_sha256: manifest.snapshot_sha256.clone(),
        tables: manifest
            .tables
            .iter()
            .map(|t| ImportTable {
                name: t.name.clone(),
                rows: i64::try_from(t.rows).unwrap_or(i64::MAX),
                hash_root: t.hash_root.clone(),
            })
            .collect(),
        v1_max_event_id: import::events::cursor(journal)?,
        redaction_hits,
    })
}

/// Journals the `system.import_manifest` event of `manifest` unless the last one journaled is the same; returns
/// the number of events appended (0 or 1). The event and the setting that remembers it commit together.
pub fn journal_manifest(journal: &Journal, manifest: &ImportManifest, now: TsUs) -> Result<usize, ImportError> {
    let payload = manifest_event(journal, manifest)?;
    let value = serde_json::to_value(&payload).map_err(|e| ImportError::Invalid(e.to_string()))?;
    let committed = journal
        .writer()
        .submit(move |tx| {
            if tx.setting(MANIFEST_EVENT_KEY)?.as_ref() == Some(&value) {
                return Ok(());
            }
            tx.append(
                vec![NewEvent {
                    stream: MANIFEST_STREAM.to_string(),
                    event: Event::System(SystemEvent::ImportManifest(payload)),
                    actor: import::events::ACTOR.to_string(),
                    cause: Some(import::events::CAUSE.to_string()),
                    corr: None,
                }],
                now,
            )?;
            tx.put_setting(MANIFEST_EVENT_KEY, &value)
        })
        .wait()?;
    Ok(committed.events.len())
}

/// What syncing one table did.
#[derive(Debug, Default)]
pub struct TableSync {
    pub rows: usize,
    pub appended: usize,
    pub tokens: usize,
    /// Read statements run, the longest, and the most rows one read returned.
    pub reads: usize,
    pub longest_read: std::time::Duration,
    pub max_rows_per_read: usize,
    /// Redaction-pattern and canary hits in the document changes journaled, by sequence number and rule.
    pub secret_hits: Vec<import::events::SecretHit>,
}

/// Brings the journal in line with every row of one table. With `full`, documents and passthrough rows of rows
/// that no longer exist in v1 are cleared. Every read is one autocommit statement of at most `batch` rows.
pub fn sync_table(
    conn: &Connection,
    info: &TableInfo,
    journal: &Journal,
    vault: &crate::tokens::TokenVault,
    now: TsUs,
    batch: usize,
    full: bool,
) -> Result<TableSync, ImportError> {
    let mut out = TableSync::default();
    let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut after = 0;
    loop {
        let started = std::time::Instant::now();
        let rows = read_rows(conn, info, after, batch.max(1))?;
        out.reads += 1;
        out.longest_read = out.longest_read.max(started.elapsed());
        out.max_rows_per_read = out.max_rows_per_read.max(rows.len());
        let Some((last, _)) = rows.last() else { break };
        after = *last;
        let mut ops = Vec::new();
        for (_, row) in &rows {
            seen.insert(canonical_json(&row.key));
            out.rows += 1;
            let row_ops = ops_for_row(row);
            out.tokens += row_ops.store_tokens(vault)?;
            ops.extend(row_ops.ops);
        }
        let applied = import::events::apply_ops(journal, ops, now)?;
        out.appended += applied.appended;
        out.secret_hits
            .extend(import::events::record_doc_hits(journal, &applied, now)?);
    }
    if full {
        let clears = import::settings::clears_for_missing(journal, info, &seen)?;
        out.appended += import::events::apply_ops(journal, clears, now)?.appended;
    }
    Ok(out)
}

/// The settings rows a v1 event kind implies without naming them: v1 writes the setting and an event whose data
/// does not say which row changed (`controller.py` `control`, `execution_settings.py` `update_defaults` and
/// `update_node`, `projects.py`). A `node.*` event also re-reads `execution_defaults`, which tells the tailer to
/// recompute the bypass enrollments.
pub fn settings_of_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "controller.paused" | "controller.resumed" => &["paused"],
        "execution.defaults_updated" | "node.execution_updated" => &["execution_defaults"],
        "project.catalog_imported" => &[
            "managed_projects",
            "project_catalog",
            "project_catalog_sources",
            "project_history_bindings",
        ],
        "project.created" | "project.updated" => &["managed_projects", "project_history_bindings"],
        "project.archived" | "project.restored" => &["archived_projects"],
        _ => &[],
    }
}

/// Rows of the tables a set of v1 events names, re-read from the live database: `(table, column, value)`.
pub fn named_rows(events: &[V1Row]) -> BTreeSet<(&'static str, &'static str, String)> {
    let mut out = BTreeSet::new();
    for e in events {
        if let Some(run) = e.text("run_id") {
            out.insert(("runs", "id", run.to_string()));
            out.insert(("jobs", "run_id", run.to_string()));
            out.insert(("messages", "run_id", run.to_string()));
        }
        let kind = e.text("kind").unwrap_or_default();
        for key in settings_of_kind(kind) {
            out.insert(("settings", "key", (*key).to_string()));
        }
        let Some(Value::Object(data)) = e.columns.get("data") else {
            continue;
        };
        let text = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
        if kind.starts_with("project.")
            && let Some(project) = text("project_id")
        {
            out.insert(("settings", "key", format!("github:{project}")));
        }
        if let Some(v) = text("job_id") {
            out.insert(("jobs", "id", v));
        }
        if let Some(v) = text("run_id") {
            out.insert(("runs", "id", v));
        }
        if let Some(v) = text("card_id") {
            out.insert(("board_cards", "id", v));
        }
        for k in ["worker_id", "node_id"] {
            if let Some(v) = text(k) {
                out.insert(("workers", "id", v.clone()));
                out.insert(("nodes", "id", v));
            }
        }
        for k in ["draft_id", "brainstorm_id"] {
            if let Some(v) = text(k) {
                out.insert(("brainstorm_drafts", "id", v));
            }
        }
        if let Some(v) = text("message_id") {
            out.insert(("messages", "id", v));
        }
    }
    out
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // A v1 hub intake origin and a session history import become the documents the deciders read (the origin keyed by
    // its hub task, the import by its run), with v1's columns as the document, and the document gives the same row
    // back; a row the document cannot rebuild stays verbatim too.
    #[test]
    fn columnar_rows_become_the_deciders_documents_and_round_trip() {
        let origin = V1Row {
            table: "hub_intake_origins".into(),
            key: json!(["task-1"]),
            columns: serde_json::from_value(json!({"task_id": "task-1", "card_id": "card-1", "project": "demo",
                "source_updated_at": "2026-01-01T00:00:00+00:00", "fingerprint": "f", "imported_at": "2026-01-01T00:00:01+00:00"}))
            .unwrap(),
            nonfinite: false,
        };
        let import = V1Row {
            table: "session_history_imports".into(),
            key: json!(["codex:abc"]),
            columns: serde_json::from_value(
                json!({"session_key": "codex:abc", "project": "demo", "card_id": "card-2",
                "run_id": "run-2", "updated_at": "2026-01-01T00:00:00+00:00", "source_identity": null}),
            )
            .unwrap(),
            nonfinite: false,
        };
        for (row, kind, id) in [
            (&origin, kordlet_domain::hub_intake::ORIGIN_KIND, "task-1"),
            (&import, kordlet_domain::session_history::IMPORT_KIND, "run-2"),
        ] {
            let ops = ops_for_row(row).ops;
            let Op::Doc { kind: k, id: i, doc } = &ops[0] else {
                panic!("a document")
            };
            assert_eq!((k, i.as_str()), (&kind, id));
            assert!(matches!(&ops[1], Op::Clear { .. }), "no verbatim copy");
            let spec = COLUMNAR.iter().find(|c| c.table == row.table).unwrap();
            assert_eq!(Value::Object(columnar_row(spec, id, doc)), hash_form(row));
        }
        // The deciders' own document may leave the id column out: the row takes it from the document's id.
        let spec = COLUMNAR.iter().find(|c| c.table == "session_history_imports").unwrap();
        let written = json!({"session_key": "codex:new", "project": "demo", "card_id": "card-3",
            "updated_at": "2026-02-01T00:00:00+00:00", "source_identity": "codex|mac|t"});
        let row = columnar_row(spec, "run-3", written.as_object().unwrap());
        assert_eq!(row["run_id"], "run-3");
        let mut odd = origin.clone();
        odd.columns.insert("extra".into(), json!(1));
        let ops = ops_for_row(&odd).ops;
        assert!(matches!(&ops[1], Op::Doc { kind, .. } if *kind == import::settings::PASSTHROUGH));
    }

    #[test]
    fn python_nonfinite_numbers_become_sentinels() {
        let (v, nf) = parse_v1_json(r#"{"a": NaN, "b": [Infinity, -Infinity], "c": "NaN in text", "d": 1.5}"#).unwrap();
        assert!(nf);
        assert_eq!(
            v,
            json!({"a": NAN, "b": [INFINITY, NEG_INFINITY], "c": "NaN in text", "d": 1.5})
        );
        let (v, nf) = parse_v1_json(r#"{"s": "a \"NaN\" b"}"#).unwrap();
        assert!(!nf);
        assert_eq!(v, json!({"s": "a \"NaN\" b"}));
        assert!(parse_v1_json("{bad").is_err());
    }

    #[test]
    fn hashes_are_over_semantic_json() {
        // Python escapes non-ASCII as a backslash-u sequence and writes ", " separators; Rust writes the character.
        let bs = '\\';
        let python = format!(r#"{{"b": 1, "a": "caf{bs}u00e9", "f": 1.25}}"#);
        let accent = char::from_u32(0xe9).unwrap();
        let rust = format!(r#"{{"a":"caf{accent}","b":1,"f":1.25}}"#);
        assert_ne!(python, rust);
        let (p, _) = parse_v1_json(&python).unwrap();
        let (r, _) = parse_v1_json(&rust).unwrap();
        assert_eq!(row_hash(&p), row_hash(&r));
        assert_ne!(row_hash(&json!({"f": 1.0})), row_hash(&json!({"f": 1})));
    }

    #[test]
    fn manifests_compare_by_table() {
        let mut a = RootBuilder::default();
        a.put(&json!(["x"]), &json!({"id": "x"}));
        let m1 = ImportManifest::seal(vec![a.finish("runs"), RootBuilder::default().finish("jobs")]);
        let m2 = ImportManifest::seal(vec![RootBuilder::default().finish("jobs"), a.finish("runs")]);
        assert_eq!(m1, m2);
        let mut b = a.clone();
        b.put(&json!(["y"]), &json!({"id": "y"}));
        let m3 = ImportManifest::seal(vec![b.finish("runs"), RootBuilder::default().finish("jobs")]);
        assert_eq!(m1.differences(&m3), vec!["runs".to_string()]);
        assert_ne!(m1.snapshot_sha256, m3.snapshot_sha256);
        assert_eq!(m3.table("runs").map(|t| t.rows), Some(2));
    }

    #[test]
    fn a_typed_row_splits_and_joins_back() {
        let row = V1Row {
            table: "jobs".into(),
            key: json!(["job-1"]),
            columns: serde_json::from_value(json!({
                "id": "job-1", "run_id": "run-1", "status": "running",
                "data": {"id": "job-1", "run_id": "run-1", "status": "running", "lease_until": 1767225690.25,
                         "lease_token": "plain", "attempt": 1}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let spec = &import::jobs::JOBS;
        let s = split(spec, &row).unwrap();
        assert!(!s.doc.contains_key("lease_until"));
        assert!(!s.doc.contains_key("lease_token"));
        assert!(s.doc.contains_key("lease_token_sha256"));
        let volatile: Map<String, Value> = s
            .volatile
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
            .collect();
        assert_eq!(join(spec, &s.id, &s.doc, &volatile), hash_form(&row));
        let ops = ops_for_row(&row);
        assert_eq!(ops.tokens, vec![("job-1".to_string(), 1, "plain".to_string())]);
        let text = format!("{:?}", ops.ops);
        assert!(!text.contains("\"plain\""), "no plaintext token in journal operations");
    }

    #[test]
    fn named_rows_follow_event_references() {
        let e = V1Row {
            table: "events".into(),
            key: json!([1]),
            columns: serde_json::from_value(json!({
                "id": 1, "run_id": "run-1", "kind": "job.started",
                "data": {"job_id": "job-1", "card_id": "card-1", "worker_id": "worker-1"}, "created_at": "x"
            }))
            .unwrap(),
            nonfinite: false,
        };
        let named = named_rows(&[e]);
        assert!(named.contains(&("jobs", "id", "job-1".to_string())));
        assert!(named.contains(&("jobs", "run_id", "run-1".to_string())));
        assert!(named.contains(&("board_cards", "id", "card-1".to_string())));
        assert!(named.contains(&("workers", "id", "worker-1".to_string())));
    }
}
