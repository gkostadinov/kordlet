//! The eval store (`ARCHITECTURE.md` 7.4, P7-02). A frozen safety surface (F6).
//!
//! `<eval_dir>/eval.db` holds the eval plane's own records; `<eval_dir>/gate/` and `<eval_dir>/sealed/` hold the
//! hidden material (gate and sealed case ids, oracles, rubrics, judge prompts). The directory is private (0700). On a
//! host whose custody isolation is `shared_user`, or whose eval directory attests only `sandbox_only`, the gate and
//! sealed directories are never created: a bypass session on that host could read them and spoil the gate.
//! [`EvalStore::hidden`] answers them only when both hold; directories left from an earlier isolated time are recorded
//! as exposed and never used. [`EvalStore::open_read_only`] reads a store without changing anything (the report).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::isolation::{IsolationLevel, prepare};
use crate::modes::Custody;

/// The database file.
pub const DB_FILE: &str = "eval.db";
/// The hidden directories.
pub const GATE_DIR: &str = "gate";
pub const SEALED_DIR: &str = "sealed";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS proposals(id TEXT PRIMARY KEY, scope TEXT NOT NULL, variant TEXT NOT NULL,
  parent TEXT, at_us INTEGER NOT NULL, status TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS decisions(id TEXT PRIMARY KEY, proposal TEXT NOT NULL, verdict TEXT NOT NULL,
  reasons TEXT NOT NULL, at_us INTEGER NOT NULL);
";

/// Why the store could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the eval directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("eval.db: {0}")]
    Db(String),
}

/// The eval role's store.
pub struct EvalStore {
    dir: PathBuf,
    conn: Connection,
    /// Whether the hidden material may exist here: custody isolated and the directory attests `os_user`.
    gated: bool,
}

impl EvalStore {
    /// Opens (and creates) the store under `dir` for a host with `custody`, recording the isolation level.
    pub fn open(dir: &Path, custody: Custody, level: IsolationLevel) -> Result<EvalStore, StoreError> {
        prepare(dir)?;
        let conn = kordlet_journal::db::open(
            &dir.join(DB_FILE),
            kordlet_journal::db::Mode::ReadWrite,
            kordlet_journal::db::Pragmas::default(),
        )
        .map_err(|e| StoreError::Db(e.to_string()))?;
        conn.execute_batch(SCHEMA).map_err(|e| StoreError::Db(e.to_string()))?;
        let gated = custody == Custody::Isolated && level == IsolationLevel::OsUser;
        let store = EvalStore {
            dir: dir.to_path_buf(),
            conn,
            gated,
        };
        store.put_meta("isolation", level.as_str())?;
        store.put_meta("custody", custody.as_str())?;
        let left_over = [GATE_DIR, SEALED_DIR].iter().any(|d| dir.join(d).exists());
        store.put_meta("hidden_exposed", if !gated && left_over { "true" } else { "false" })?;
        if gated {
            for d in [GATE_DIR, SEALED_DIR] {
                std::fs::create_dir_all(dir.join(d))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700))?;
                }
            }
        }
        Ok(store)
    }

    fn put_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    /// A recorded fact of the store (`isolation`, `custody`).
    pub fn meta(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// The gate and sealed directories, only on an isolated host whose eval directory attests `os_user`.
    pub fn hidden(&self) -> Option<(PathBuf, PathBuf)> {
        self.gated.then(|| (self.dir.join(GATE_DIR), self.dir.join(SEALED_DIR)))
    }

    /// Opens an existing store for reading only: no directory change, no schema, no recorded fact rewritten.
    pub fn open_read_only(dir: &Path) -> Result<EvalStore, StoreError> {
        let conn = kordlet_journal::db::open(
            &dir.join(DB_FILE),
            kordlet_journal::db::Mode::ReadOnly,
            kordlet_journal::db::Pragmas::default(),
        )
        .map_err(|e| StoreError::Db(e.to_string()))?;
        Ok(EvalStore {
            dir: dir.to_path_buf(),
            conn,
            gated: false,
        })
    }

    /// Records a kit proposal (the `kit.propose` write-back).
    pub fn record_proposal(
        &self,
        id: &str,
        scope: &str,
        variant: &str,
        parent: Option<&str>,
        at_us: i64,
    ) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT INTO proposals(id, scope, variant, parent, at_us, status) VALUES (?1, ?2, ?3, ?4, ?5, 'proposed')",
                params![id, scope, variant, parent, at_us],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    /// Records a gate decision (the `gate.decide` write-back).
    pub fn record_decision(
        &self,
        id: &str,
        proposal: &str,
        verdict: &str,
        reasons: &[String],
        at_us: i64,
    ) -> Result<(), StoreError> {
        let reasons = serde_json::to_string(reasons).unwrap_or_default();
        self.conn
            .execute(
                "INSERT INTO decisions(id, proposal, verdict, reasons, at_us) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, proposal, verdict, reasons, at_us],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        self.conn
            .execute(
                "UPDATE proposals SET status = ?2 WHERE id = ?1",
                params![proposal, verdict],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }
}

/// One row of the report query: proposal id, scope, proposed at, decided at, verdict.
type ReportRow = (String, String, i64, Option<i64>, Option<String>);

/// One scope's line of `kordlet eval report`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ScopeReport {
    pub scope: String,
    pub proposed: u64,
    pub decided: u64,
    pub passed: u64,
    /// Median seconds from proposal to decision, over decided proposals.
    pub median_decision_s: Option<f64>,
    /// The stored power curve: `(cases, power)` points.
    pub power_curve: Vec<(u64, f64)>,
}

impl EvalStore {
    /// Stores a scope's power curve (from the power test of the acceptance rule).
    pub fn record_power_curve(&self, scope: &str, points: &[(u64, f64)]) -> Result<(), StoreError> {
        self.put_meta(
            &format!("power:{scope}"),
            &serde_json::to_string(points).unwrap_or_default(),
        )
    }

    /// What the eval plane decided, per scope.
    pub fn report(&self) -> Result<Vec<ScopeReport>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT p.id, p.scope, p.at_us, d.at_us, d.verdict FROM proposals p LEFT JOIN decisions d ON d.proposal = p.id
                 ORDER BY p.scope, p.at_us",
            )
            .map_err(db)?;
        let rows: Vec<ReportRow> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(db)?
            .collect::<Result<_, _>>()
            .map_err(db)?;
        let mut by: std::collections::BTreeMap<String, (u64, u64, u64, Vec<f64>)> = std::collections::BTreeMap::new();
        let mut counted = std::collections::BTreeSet::new();
        for (id, scope, proposed_at, decided_at, verdict) in rows {
            let e = by.entry(scope).or_default();
            if counted.insert(id) {
                e.0 += 1;
            }
            if let Some(at) = decided_at {
                e.1 += 1;
                e.3.push((at - proposed_at) as f64 / 1_000_000.0);
                if verdict.as_deref() == Some("pass") {
                    e.2 += 1;
                }
            }
        }
        Ok(by
            .into_iter()
            .map(|(scope, (proposed, decided, passed, mut waits))| {
                waits.sort_by(f64::total_cmp);
                let median = (!waits.is_empty()).then(|| waits[waits.len() / 2]);
                let power_curve = self
                    .meta(&format!("power:{scope}"))
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                ScopeReport {
                    scope,
                    proposed,
                    decided,
                    passed,
                    median_decision_s: median,
                    power_curve,
                }
            })
            .collect())
    }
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
    fn a_shared_user_host_gets_no_gate_or_sealed_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let s = EvalStore::open(&shared, Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        assert!(s.hidden().is_none());
        assert!(!shared.join(GATE_DIR).exists() && !shared.join(SEALED_DIR).exists());
        assert_eq!(s.meta("custody").as_deref(), Some("shared_user"));
        assert_eq!(s.meta("isolation").as_deref(), Some("sandbox_only"));
        let half = tmp.path().join("half");
        let h = EvalStore::open(&half, Custody::Isolated, IsolationLevel::SandboxOnly).unwrap();
        assert!(
            h.hidden().is_none() && !half.join(GATE_DIR).exists(),
            "isolated custody alone is not enough"
        );
        let isolated = tmp.path().join("isolated");
        let s = EvalStore::open(&isolated, Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let (gate, sealed) = s.hidden().unwrap();
        assert!(gate.is_dir() && sealed.is_dir());
        s.record_proposal("p1", "project:demo", &"a".repeat(64), None, 1)
            .unwrap();
        s.record_decision("d1", "p1", "fail", &["G2: no win".into()], 2_000_001)
            .unwrap();
        s.record_proposal("p2", "project:demo", &"b".repeat(64), None, 3)
            .unwrap();
        s.record_power_curve("project:demo", &[(20, 0.4), (40, 0.8)]).unwrap();
        let r = s.report().unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].proposed, r[0].decided, r[0].passed), (2, 1, 0));
        assert_eq!(r[0].median_decision_s, Some(2.0));
        assert_eq!(r[0].power_curve, [(20, 0.4), (40, 0.8)]);
    }
}
