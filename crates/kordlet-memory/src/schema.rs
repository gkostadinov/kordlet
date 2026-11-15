//! The schema of `memory.db` (`ARCHITECTURE.md` 6, P6-01).
//!
//! Tables: `episodes`, `facts`, `fact_evidence`, `procedures`, `procedure_evidence`, `entities`, `retrievals`,
//! `atlas`, `notes` (what a session asked memory to remember: input to consolidation, never a fact), `memory_fts`
//! (FTS5 over fact statements) and `memory_cursors` (how far a reader of the journal has written, by name: the episode
//! writer's watermark). Every timestamp is integer microseconds (`*_us`). Facts
//! are bi-temporal: `system_from_us`/`system_to_us` say when Kordlet believed them, `world_from_us`/`world_to_us`
//! when they held. The database is opened through `kordlet_journal::db` (the one helper that opens a database and
//! sets its pragmas) on local private storage.

use std::path::Path;

use rusqlite::Connection;

/// The DDL, statement by statement.
pub const DDL: &str = "
CREATE TABLE IF NOT EXISTS episodes(
  id TEXT PRIMARY KEY, project TEXT NOT NULL, run_id TEXT, step_id TEXT, stage TEXT, outcome TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '', refs TEXT NOT NULL DEFAULT '[]', at_us INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS episodes_project ON episodes(project, at_us);
CREATE TABLE IF NOT EXISTS facts(
  id TEXT PRIMARY KEY, scope TEXT NOT NULL, subject TEXT NOT NULL, statement TEXT NOT NULL,
  trust TEXT NOT NULL, origin TEXT NOT NULL, sensitivity TEXT NOT NULL DEFAULT 'normal',
  system_from_us INTEGER NOT NULL, system_to_us INTEGER,
  world_from_us INTEGER NOT NULL, world_to_us INTEGER,
  supersedes TEXT, disputed_with TEXT, invalid_reason TEXT, valid_rev INTEGER NOT NULL DEFAULT 1,
  tombstone TEXT, verified_us INTEGER, ttl_s INTEGER,
  helpful REAL NOT NULL DEFAULT 0, harmful REAL NOT NULL DEFAULT 0, neutral REAL NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS facts_scope ON facts(scope, subject);
CREATE TABLE IF NOT EXISTS fact_evidence(
  fact_id TEXT NOT NULL REFERENCES facts(id), locator TEXT NOT NULL, sha256 TEXT NOT NULL,
  PRIMARY KEY(fact_id, locator));
CREATE TABLE IF NOT EXISTS procedures(
  id TEXT PRIMARY KEY, scope TEXT NOT NULL, title TEXT NOT NULL, steps TEXT NOT NULL, updated_us INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS procedure_evidence(
  procedure_id TEXT NOT NULL REFERENCES procedures(id), locator TEXT NOT NULL, sha256 TEXT NOT NULL,
  PRIMARY KEY(procedure_id, locator));
CREATE TABLE IF NOT EXISTS entities(
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, scope TEXT NOT NULL, links TEXT NOT NULL DEFAULT '[]');
CREATE TABLE IF NOT EXISTS retrievals(
  id TEXT PRIMARY KEY, session TEXT NOT NULL, items TEXT NOT NULL, at_us INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS atlas(
  project TEXT NOT NULL, path TEXT NOT NULL, tree_hash TEXT NOT NULL, summary TEXT NOT NULL, updated_us INTEGER NOT NULL,
  PRIMARY KEY(project, path));
CREATE TABLE IF NOT EXISTS notes(
  id TEXT PRIMARY KEY, scope TEXT NOT NULL, subject TEXT NOT NULL, text TEXT NOT NULL, author TEXT NOT NULL,
  at_us INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS notes_scope ON notes(scope, at_us);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(fact_id UNINDEXED, statement);
CREATE TABLE IF NOT EXISTS memory_cursors(name TEXT PRIMARY KEY, seq INTEGER NOT NULL);
";

/// Opens (and creates) `memory.db` at `path` with the journal's pragmas.
pub fn open(path: &Path) -> Result<Connection, String> {
    let conn = kordlet_journal::db::open(
        path,
        kordlet_journal::db::Mode::ReadWrite,
        kordlet_journal::db::Pragmas::default(),
    )
    .map_err(|e| e.to_string())?;
    conn.execute_batch(DDL).map_err(|e| e.to_string())?;
    Ok(conn)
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

    #[test]
    fn the_schema_creates_every_table_and_full_text_search() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("memory.db")).unwrap();
        for table in [
            "episodes",
            "facts",
            "fact_evidence",
            "procedures",
            "procedure_evidence",
            "entities",
            "retrievals",
            "atlas",
            "memory_fts",
        ] {
            let n: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master WHERE name = ?1", [table], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(n, 1, "{table}");
        }
        conn.execute(
            "INSERT INTO memory_fts(fact_id, statement) VALUES ('f1', 'the exporter writes CSV')",
            [],
        )
        .unwrap();
        let hit: String = conn
            .query_row("SELECT fact_id FROM memory_fts WHERE memory_fts MATCH 'csv'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(hit, "f1");
        // Opening again is idempotent.
        drop(conn);
        assert!(open(&dir.path().join("memory.db")).is_ok());
    }
}
