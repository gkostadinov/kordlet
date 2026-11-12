//! Schema migrations: `PRAGMA user_version`, numbered forward-only functions, an online backup before each, and
//! `meta.min_reader` (`ARCHITECTURE.md` 3.6).
//!
//! Expand, then contract: a migration may add tables, columns, indexes and event kinds and leaves `min_reader`
//! alone, so release N opens the files of release N+1. A file whose `user_version` is above this binary's is opened
//! as it is (unknown tables and columns are ignored, unknown event kinds read as opaque). A file is refused only
//! when its `min_reader` is above this binary's schema version.

use std::path::Path;

use kordlet_types::TsUs;
use rusqlite::{Connection, TransactionBehavior};

use crate::db::{JournalError, Mode, Pragmas, meta_get_i64, meta_put};

/// The schema version this binary writes and reads.
pub const SCHEMA_VERSION: i64 = 1;

/// The oldest schema version that can read a file this binary creates.
pub const MIN_READER: i64 = 1;

/// The `meta` key of the oldest reader version.
pub const MIN_READER_KEY: &str = "min_reader";
/// The `meta` key of the schema version that last wrote the file.
pub const SCHEMA_KEY: &str = "schema_version";

/// A migration from version `n - 1` to `n`, run in one immediate transaction.
type Migration = fn(&Connection) -> rusqlite::Result<()>;

/// The migrations, in order; entry `i` creates version `i + 1`.
const MIGRATIONS: &[Migration] = &[v1];

/// Version 1: the journal of `ARCHITECTURE.md` 3.4.
fn v1(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB) STRICT;
CREATE TABLE IF NOT EXISTS entities (kind TEXT, id TEXT, rev INTEGER, status TEXT, doc TEXT NOT NULL,
                                     PRIMARY KEY (kind, id)) STRICT;
CREATE INDEX IF NOT EXISTS entities_status ON entities (kind, status);
CREATE TABLE IF NOT EXISTS idempotency (scope TEXT, key_hash BLOB, digest BLOB, response TEXT, seq INTEGER,
                                        expires_us INTEGER, PRIMARY KEY (scope, key_hash)) STRICT;
CREATE TABLE IF NOT EXISTS timers (id TEXT PRIMARY KEY, due_us INTEGER, stream TEXT, kind TEXT, payload TEXT,
                                   fired_seq INTEGER) STRICT;
CREATE INDEX IF NOT EXISTS timers_due ON timers (due_us) WHERE fired_seq IS NULL;
CREATE TABLE IF NOT EXISTS authority (epoch INTEGER PRIMARY KEY, holder TEXT, acquired_us INTEGER,
                                      released_us INTEGER, note TEXT) STRICT;
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS lease_state (step TEXT, attempt INTEGER, token_hash BLOB, lease_until_us INTEGER,
                                        last_beat_us INTEGER, PRIMARY KEY (step, attempt)) STRICT;
CREATE TABLE IF NOT EXISTS worker_liveness (worker TEXT PRIMARY KEY, last_seen_us INTEGER, telemetry TEXT) STRICT;
CREATE TABLE IF NOT EXISTS volatile (kind TEXT, id TEXT, key TEXT, value TEXT, PRIMARY KEY (kind, id, key)) STRICT;
"#,
    )?;
    conn.execute_batch(crate::events::SCHEMA)
}

/// The schema version a file was last migrated to.
pub fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

fn has_meta(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )
}

/// The file's `min_reader`, when it has one.
pub fn min_reader(conn: &Connection) -> Result<Option<i64>, JournalError> {
    if !has_meta(conn)? {
        return Ok(None);
    }
    Ok(meta_get_i64(conn, MIN_READER_KEY)?)
}

/// Brings a journal file to this binary's schema version, or refuses a file this binary cannot read.
pub fn migrate(conn: &mut Connection, dir: &Path, now: TsUs, pragmas: Pragmas) -> Result<(), JournalError> {
    if let Some(min) = min_reader(conn)?
        && min > SCHEMA_VERSION
    {
        return Err(JournalError::TooNew {
            min_reader: min,
            ours: SCHEMA_VERSION,
        });
    }
    let from = user_version(conn)?;
    if from >= SCHEMA_VERSION {
        return Ok(());
    }
    if from > 0 {
        let dest = dir
            .join("backups")
            .join(format!("pre-migrate-v{from}-to-v{SCHEMA_VERSION}-{}.db", now.0));
        backup_file(conn, &dest, pragmas)?;
    }
    for (i, migration) in MIGRATIONS.iter().enumerate() {
        let version = i as i64 + 1;
        if version <= from {
            continue;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        migration(&tx)?;
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
        meta_put(&tx, SCHEMA_KEY, version.to_string().as_bytes())?;
        if meta_get_i64(&tx, MIN_READER_KEY)?.is_none() {
            meta_put(&tx, MIN_READER_KEY, MIN_READER.to_string().as_bytes())?;
        }
        tx.commit()?;
    }
    Ok(())
}

/// Copies a live database into a new file with SQLite's online backup API.
pub fn backup_file(src: &Connection, dest: &Path, pragmas: Pragmas) -> Result<(), JournalError> {
    if let Some(parent) = dest.parent() {
        crate::db::private_dir(parent)?;
    }
    if dest.exists() {
        return Err(JournalError::Invalid("the backup destination already exists".into()));
    }
    let mut out = crate::db::open(dest, Mode::ReadWrite, pragmas)?;
    {
        let backup = rusqlite::backup::Backup::new(src, &mut out)?;
        backup.step(-1)?;
    }
    // The copy is a standalone file: leave rollback journaling so it is one file.
    out.execute_batch("PRAGMA journal_mode=DELETE")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_numbered_to_the_schema_version() {
        assert_eq!(MIGRATIONS.len() as i64, SCHEMA_VERSION);
        const { assert!(MIN_READER <= SCHEMA_VERSION) };
    }
}
