//! The eval store (`ARCHITECTURE.md` 7.4, P7-02). A frozen safety surface (F6).
//!
//! `<eval_dir>/eval.db` holds the eval plane's own records; `<eval_dir>/gate/` and `<eval_dir>/sealed/` hold the
//! hidden material (gate and sealed case ids, oracles, rubrics, judge prompts). The directory is private (0700). On a
//! host whose custody isolation is `shared_user`, or whose eval directory attests only `sandbox_only`, the gate and
//! sealed directories are never created: a bypass session on that host could read them and spoil the gate.
//! [`EvalStore::hidden`] answers them only when both hold; directories left from an earlier isolated time are recorded
//! as exposed and never used. [`EvalStore::open_read_only`] reads a store without changing anything (the report).
//!
//! The serving loop of the role (`crate::role`) records here what it observed: the corpus cases it built
//! ([`EvalStore::record_case`]), the oracle bundle of a dev case ([`EvalStore::record_dev_oracle`], refused for any
//! other split) or of a gate or sealed case (written only into the hidden directories, [`EvalStore::hide_oracle`],
//! and withheld everywhere else), the mined weaknesses and, per scope, an [`Observed`] summary (case volume and the
//! time-to-decision estimate) that the report and the Learning API carry.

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
CREATE TABLE IF NOT EXISTS cases(id TEXT PRIMARY KEY, scope TEXT NOT NULL, card TEXT NOT NULL, kind TEXT NOT NULL,
  split TEXT NOT NULL, state TEXT NOT NULL, reason TEXT, kit TEXT NOT NULL, closed_us INTEGER NOT NULL,
  observed_us INTEGER NOT NULL, doc TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS cases_scope ON cases(scope, split);
CREATE TABLE IF NOT EXISTS oracles(case_id TEXT PRIMARY KEY, bundle TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS weaknesses(scope TEXT NOT NULL, key TEXT NOT NULL, count INTEGER NOT NULL,
  cost REAL NOT NULL, score REAL NOT NULL, source_card INTEGER NOT NULL, at_us INTEGER NOT NULL,
  PRIMARY KEY(scope, key));
CREATE TABLE IF NOT EXISTS retired(run TEXT PRIMARY KEY, at_us INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mined(scope TEXT NOT NULL, key TEXT NOT NULL, count INTEGER NOT NULL, cost REAL NOT NULL,
  source_card INTEGER NOT NULL, PRIMARY KEY(scope, key));
";

/// The meta key that marks the one-time rewrite of gate and sealed documents to stubs as done.
const HIDDEN_DOC_MIGRATION: &str = "migrated:hidden_doc_stub";

/// Every split, for a reader that counts cases of all of them (never to show their documents).
pub const ALL_SPLITS: &[&str] = &["dev", "gate", "sealed"];

/// The document a gate or sealed case keeps in `eval.db`: no task text, origin or labels, only what counting needs.
fn hidden_doc(row: &CaseRow) -> serde_json::Value {
    serde_json::json!({"id": row.id, "scope": row.scope, "kind": row.kind, "split": row.split, "state": row.state})
}

/// One corpus case as the store keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaseRow {
    pub id: String,
    pub scope: String,
    pub card: String,
    /// `replay.implement`, `review.hindsight`, `decision.recovery`.
    pub kind: String,
    /// `dev`, `gate`, `sealed`.
    pub split: String,
    /// `admitted`, `regression_only`, `pending`, `refused`.
    pub state: String,
    pub reason: Option<String>,
    pub kit: String,
    pub closed_us: i64,
    /// The case without its oracle: what tracefs may show for a dev case.
    pub doc: serde_json::Value,
}

/// One stored weakness of a scope.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct WeaknessRow {
    pub key: String,
    pub count: u64,
    pub cost: f64,
    pub score: f64,
    pub source_card: bool,
}

/// What the role observed in one scope: the inputs of the power test and the time-to-decision estimate.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Observed {
    /// The mode the role ran the scope in (`observe` in this release, whatever was asked).
    pub mode: String,
    /// The mode the journal asked for, when it differs and was refused or is not served yet.
    pub requested: Option<String>,
    pub cases: u64,
    pub dev: u64,
    pub gate: u64,
    pub sealed: u64,
    pub admitted: u64,
    pub regression_only: u64,
    pub pending: u64,
    pub refused: u64,
    /// Cases from imported v1 history (kit `v1-builtin`): baseline evidence only.
    pub v1_builtin: u64,
    /// Replay candidates (admitted or awaiting the verifier lane) per 28-day gate window: the power test's volume.
    pub replay_per_window: f64,
    /// Those replay candidates per distinct card (at least 1 once there are any): the gate resamples cards, so the
    /// power test counts cards. A record from before this field reads 0, taken as 1.
    #[serde(default)]
    pub replay_cases_per_card: f64,
    /// Paired cases the gate needs in this scope (G0).
    pub min_cases: u64,
    /// Days until the gate window holds `min_cases` replay candidates at the observed rate; `None` when the window
    /// never holds that many at this volume.
    pub est_days_to_decision: Option<f64>,
    pub weaknesses: u64,
    /// Model-backed steps skipped because no model is configured.
    pub skipped_model_steps: u64,
    pub at_us: i64,
}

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
        store.migrate_hidden_docs()?;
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

    /// The one-time rewrite (meta [`HIDDEN_DOC_MIGRATION`]): gate and sealed rows recorded before their documents
    /// became stubs (and of cards retired since, which are never recorded again) still hold task text; every one is
    /// rewritten to its stub in one transaction. When any was rewritten the database is vacuumed and its log
    /// truncated, best effort, so the old text does not linger in free pages.
    fn migrate_hidden_docs(&self) -> Result<(), StoreError> {
        if self.meta(HIDDEN_DOC_MIGRATION).is_some() {
            return Ok(());
        }
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let tx = self.conn.unchecked_transaction().map_err(db)?;
        let rows: Vec<CaseRow> = {
            let mut stmt = tx
                .prepare("SELECT id, scope, card, kind, split, state, kit, closed_us FROM cases WHERE split <> 'dev'")
                .map_err(db)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(CaseRow {
                        id: r.get(0)?,
                        scope: r.get(1)?,
                        card: r.get(2)?,
                        kind: r.get(3)?,
                        split: r.get(4)?,
                        state: r.get(5)?,
                        reason: None,
                        kit: r.get(6)?,
                        closed_us: r.get(7)?,
                        doc: serde_json::Value::Null,
                    })
                })
                .map_err(db)?;
            rows.collect::<Result<_, _>>().map_err(db)?
        };
        let mut rewritten = 0;
        for row in &rows {
            rewritten += tx
                .execute(
                    "UPDATE cases SET doc = ?2 WHERE id = ?1 AND doc <> ?2",
                    params![row.id, hidden_doc(row).to_string()],
                )
                .map_err(db)?;
        }
        self.put_meta(HIDDEN_DOC_MIGRATION, &rewritten.to_string())?;
        tx.commit().map_err(db)?;
        if rewritten > 0 {
            let _ = self.conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(())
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

    /// The proposals of `scope` whose status is `status` (`proposed`: not decided yet; else the verdict that decided
    /// it), oldest first.
    pub fn proposals(&self, scope: &str, status: &str) -> Result<Vec<ProposalRow>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, scope, variant, parent, at_us, status FROM proposals WHERE scope = ?1 AND status = ?2
                 ORDER BY at_us, id",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map(params![scope, status], |r| {
                Ok(ProposalRow {
                    id: r.get(0)?,
                    scope: r.get(1)?,
                    variant: r.get(2)?,
                    parent: r.get(3)?,
                    at_us: r.get(4)?,
                    status: r.get(5)?,
                })
            })
            .map_err(db)?;
        rows.collect::<Result<_, _>>().map_err(db)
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

/// One kit proposal of the proposal store.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalRow {
    pub id: String,
    pub scope: String,
    /// The candidate's variant hash.
    pub variant: String,
    pub parent: Option<String>,
    pub at_us: i64,
    /// `proposed` until the gate decided it, then the verdict (`pass`, `fail`, `inconclusive`).
    pub status: String,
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
    /// What the role observed in the scope, once it has run.
    pub observed: Option<Observed>,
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
        for scope in self.observed_scopes()? {
            by.entry(scope).or_default();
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
                let observed = self
                    .meta(&format!("observed:{scope}"))
                    .and_then(|t| serde_json::from_str(&t).ok());
                ScopeReport {
                    scope,
                    proposed,
                    decided,
                    passed,
                    median_decision_s: median,
                    power_curve,
                    observed,
                }
            })
            .collect())
    }
}

impl EvalStore {
    fn observed_scopes(&self) -> Result<Vec<String>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare("SELECT substr(key, 10) FROM meta WHERE key LIKE 'observed:%' ORDER BY key")
            .map_err(db)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db)?;
        rows.collect::<Result<_, _>>().map_err(db)
    }

    /// Records (or updates) a case. The first time it was observed is kept. A gate or sealed case keeps only a
    /// stub document (no task text). When the case changes split its stored oracle is removed from where it was, so
    /// the caller stores it again where the new split allows: a dev oracle never stays in `eval.db` for a gate case,
    /// and a gate file never stays behind for a dev case.
    pub fn record_case(&self, row: &CaseRow, now_us: i64) -> Result<(), StoreError> {
        if self.split_of(&row.id).is_some_and(|s| s != row.split) {
            self.forget_oracle(&row.id)?;
        }
        let doc = if row.split == "dev" {
            row.doc.clone()
        } else {
            hidden_doc(row)
        };
        self.conn
            .execute(
                "INSERT INTO cases(id, scope, card, kind, split, state, reason, kit, closed_us, observed_us, doc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO UPDATE SET scope = excluded.scope, card = excluded.card, kind = excluded.kind,
                   split = excluded.split, state = excluded.state, reason = excluded.reason, kit = excluded.kit,
                   closed_us = excluded.closed_us, doc = excluded.doc",
                params![
                    row.id,
                    row.scope,
                    row.card,
                    row.kind,
                    row.split,
                    row.state,
                    row.reason,
                    row.kit,
                    row.closed_us,
                    now_us,
                    doc.to_string()
                ],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    /// Removes a case's stored oracle wherever it is: the dev table and both hidden directories (also ones left
    /// from an earlier isolated time).
    pub fn forget_oracle(&self, case_id: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM oracles WHERE case_id = ?1", [case_id])
            .map_err(|e| StoreError::Db(e.to_string()))?;
        if !case_id.is_empty() && case_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            for d in [GATE_DIR, SEALED_DIR] {
                let path = self.dir.join(d).join(format!("{case_id}.json"));
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    /// The cases of a scope in the given splits. Every reader names the splits it may see; a gate or sealed case's
    /// document is a stub.
    pub fn cases(&self, scope: &str, splits: &[&str]) -> Result<Vec<CaseRow>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, scope, card, kind, split, state, reason, kit, closed_us, doc FROM cases WHERE scope = ?1
                 ORDER BY closed_us, id",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([scope], |r| {
                let doc: String = r.get(9)?;
                Ok(CaseRow {
                    id: r.get(0)?,
                    scope: r.get(1)?,
                    card: r.get(2)?,
                    kind: r.get(3)?,
                    split: r.get(4)?,
                    state: r.get(5)?,
                    reason: r.get(6)?,
                    kit: r.get(7)?,
                    closed_us: r.get(8)?,
                    doc: serde_json::from_str(&doc).unwrap_or(serde_json::Value::Null),
                })
            })
            .map_err(db)?;
        let all: Vec<CaseRow> = rows.collect::<Result<_, _>>().map_err(db)?;
        Ok(all
            .into_iter()
            .filter(|c| splits.contains(&c.split.as_str()))
            .map(|mut c| {
                if c.split != "dev" {
                    c.doc = hidden_doc(&c);
                }
                c
            })
            .collect())
    }

    /// Marks a run's card final: the role keeps nothing of it in memory and ignores later events for it.
    pub fn retire(&self, run: &str, now_us: i64) -> Result<(), StoreError> {
        self.conn
            .execute(
                "INSERT INTO retired(run, at_us) VALUES (?1, ?2) ON CONFLICT(run) DO NOTHING",
                params![run, now_us],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    /// Whether a run's card is final.
    pub fn is_retired(&self, run: &str) -> bool {
        self.conn
            .query_row("SELECT 1 FROM retired WHERE run = ?1", [run], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Retires a run's card and adds its signals (a dev card's; none otherwise) to the mined totals of its scope, in
    /// one transaction and once: a crash leaves both or neither, and a card already retired adds nothing again.
    pub fn retire_with_signals(
        &self,
        run: &str,
        scope: &str,
        signals: &[crate::mine::Signal],
        now_us: i64,
    ) -> Result<(), StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let tx = self.conn.unchecked_transaction().map_err(db)?;
        let inserted = tx
            .execute(
                "INSERT INTO retired(run, at_us) VALUES (?1, ?2) ON CONFLICT(run) DO NOTHING",
                params![run, now_us],
            )
            .map_err(db)?;
        if inserted == 1 {
            add_signals_on(&tx, scope, signals)?;
        }
        tx.commit().map_err(db)
    }

    /// Adds one retired dev card's signals to the mined totals of its scope (once per card): with the signals of
    /// the dev cards still in memory they give what [`crate::mine::mine`] gives over all dev cards. The role uses
    /// [`EvalStore::retire_with_signals`], which retires the card in the same transaction.
    pub fn add_signals(&self, scope: &str, signals: &[crate::mine::Signal]) -> Result<(), StoreError> {
        add_signals_on(&self.conn, scope, signals)
    }

    /// The mined totals of a scope's retired dev cards, as one signal-equivalent per key: (key, count, cost,
    /// whether any was not kit-addressable).
    pub fn mined(&self, scope: &str) -> Result<Vec<(String, u64, f64, bool)>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare("SELECT key, count, cost, source_card FROM mined WHERE scope = ?1 ORDER BY key")
            .map_err(db)?;
        let rows = stmt
            .query_map([scope], |r| {
                let count: i64 = r.get(1)?;
                Ok((r.get(0)?, u64::try_from(count).unwrap_or(0), r.get(2)?, r.get(3)?))
            })
            .map_err(db)?;
        rows.collect::<Result<_, _>>().map_err(db)
    }

    /// The loop facts whose names start with `prefix` (which starts with `loop:`).
    pub fn facts(&self, prefix: &str) -> Vec<(String, String)> {
        if !prefix.starts_with("loop:") {
            return Vec::new();
        }
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT key, value FROM meta WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key")
        else {
            return Vec::new();
        };
        stmt.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Every scope with a case.
    pub fn case_scopes(&self) -> Result<Vec<String>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT scope FROM cases ORDER BY scope")
            .map_err(db)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db)?;
        rows.collect::<Result<_, _>>().map_err(db)
    }

    fn split_of(&self, case_id: &str) -> Option<String> {
        self.conn
            .query_row("SELECT split FROM cases WHERE id = ?1", [case_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// Stores the oracle bundle of a dev case, which the improver may read. Refused for a case that is not recorded
    /// as dev: a gate or sealed oracle never enters `eval.db`.
    pub fn record_dev_oracle(&self, case_id: &str, bundle: &serde_json::Value) -> Result<(), StoreError> {
        if self.split_of(case_id).as_deref() != Some("dev") {
            return Err(StoreError::Db(format!("{case_id} is not a dev case")));
        }
        self.conn
            .execute(
                "INSERT INTO oracles(case_id, bundle) VALUES (?1, ?2)
                 ON CONFLICT(case_id) DO UPDATE SET bundle = excluded.bundle",
                params![case_id, bundle.to_string()],
            )
            .map(|_| ())
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    /// The stored oracle bundle of a case that is dev now; nothing for any other split.
    pub fn dev_oracle(&self, case_id: &str) -> Option<serde_json::Value> {
        let text: Option<String> = self
            .conn
            .query_row(
                "SELECT o.bundle FROM oracles o JOIN cases c ON c.id = o.case_id
                 WHERE o.case_id = ?1 AND c.split = 'dev'",
                [case_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        text.and_then(|t| serde_json::from_str(&t).ok())
    }

    /// Writes the oracle bundle of a gate or sealed case into its hidden directory. Answers false, writing nothing,
    /// where the hidden material may not exist (a `shared_user` host, or a directory attesting only `sandbox_only`).
    pub fn hide_oracle(&self, split: &str, case_id: &str, bundle: &serde_json::Value) -> Result<bool, StoreError> {
        let Some((gate, sealed)) = self.hidden() else {
            return Ok(false);
        };
        let dir = match split {
            "gate" => gate,
            "sealed" => sealed,
            _ => return Err(StoreError::Db(format!("{split} is not a hidden split"))),
        };
        if case_id.is_empty() || !case_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(StoreError::Db("a case id is alphanumeric".into()));
        }
        let path = dir.join(format!("{case_id}.json"));
        std::fs::write(&path, bundle.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(true)
    }

    /// Replaces the stored weaknesses of a scope.
    pub fn record_weaknesses(&self, scope: &str, rows: &[WeaknessRow], now_us: i64) -> Result<(), StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        self.conn
            .execute("DELETE FROM weaknesses WHERE scope = ?1", [scope])
            .map_err(db)?;
        for w in rows {
            self.conn
                .execute(
                    "INSERT INTO weaknesses(scope, key, count, cost, score, source_card, at_us)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        scope,
                        w.key,
                        i64::try_from(w.count).unwrap_or(i64::MAX),
                        w.cost,
                        w.score,
                        w.source_card,
                        now_us
                    ],
                )
                .map_err(db)?;
        }
        Ok(())
    }

    /// The stored weaknesses of a scope, best target first.
    pub fn weaknesses(&self, scope: &str) -> Result<Vec<WeaknessRow>, StoreError> {
        let db = |e: rusqlite::Error| StoreError::Db(e.to_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT key, count, cost, score, source_card FROM weaknesses WHERE scope = ?1
                 ORDER BY score DESC, key",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([scope], |r| {
                let count: i64 = r.get(1)?;
                Ok(WeaknessRow {
                    key: r.get(0)?,
                    count: u64::try_from(count).unwrap_or(0),
                    cost: r.get(2)?,
                    score: r.get(3)?,
                    source_card: r.get(4)?,
                })
            })
            .map_err(db)?;
        rows.collect::<Result<_, _>>().map_err(db)
    }

    /// Records what the role observed in a scope.
    pub fn record_observed(&self, scope: &str, observed: &Observed) -> Result<(), StoreError> {
        self.put_meta(
            &format!("observed:{scope}"),
            &serde_json::to_string(observed).unwrap_or_default(),
        )
    }

    /// Records a fact of the serving loop, named `loop:<name>` (`loop:journal_seq`, `loop:stopped_us`).
    pub fn record_fact(&self, key: &str, value: &str) -> Result<(), StoreError> {
        if !key.starts_with("loop:") {
            return Err(StoreError::Db("a loop fact is named loop:<name>".into()));
        }
        self.put_meta(key, value)
    }

    /// The number of proposals: zero while every scope only observes.
    pub fn proposal_count(&self) -> Result<u64, StoreError> {
        let n: i64 = self
            .conn
            .query_row("SELECT count(*) FROM proposals", [], |r| r.get(0))
            .map_err(|e| StoreError::Db(e.to_string()))?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

/// Adds signals to the mined totals of a scope on `conn` (the store's connection or a transaction on it).
fn add_signals_on(conn: &Connection, scope: &str, signals: &[crate::mine::Signal]) -> Result<(), StoreError> {
    for s in signals {
        conn.execute(
            "INSERT INTO mined(scope, key, count, cost, source_card) VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT(scope, key) DO UPDATE SET count = count + 1, cost = cost + excluded.cost,
               source_card = MAX(source_card, excluded.source_card)",
            params![scope, s.key, s.cost.max(0.0), !s.kit_addressable],
        )
        .map_err(|e| StoreError::Db(e.to_string()))?;
    }
    Ok(())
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
        // The gate reads the proposals waiting for it, oldest first, and a decided one leaves that list.
        s.record_proposal("p0", "project:demo", &"c".repeat(64), Some("root"), 2)
            .unwrap();
        let waiting = s.proposals("project:demo", "proposed").unwrap();
        assert_eq!(waiting.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["p0", "p2"]);
        assert_eq!(waiting[0].parent.as_deref(), Some("root"));
        assert_eq!(waiting[0].variant, "c".repeat(64));
        let failed = s.proposals("project:demo", "fail").unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!((failed[0].id.as_str(), failed[0].status.as_str()), ("p1", "fail"));
        assert!(s.proposals("project:other", "proposed").unwrap().is_empty());
    }

    #[test]
    fn a_case_that_changes_split_takes_its_oracle_along_and_hidden_cases_keep_no_task_text() {
        let tmp = tempfile::tempdir().unwrap();
        let s = EvalStore::open(tmp.path(), Custody::Isolated, IsolationLevel::OsUser).unwrap();
        let (gate, _) = s.hidden().expect("an isolated host has hidden directories");
        let row = |split: &str| CaseRow {
            id: "case-1".into(),
            scope: "project:demo".into(),
            card: "card-1".into(),
            kind: "replay.implement".into(),
            split: split.into(),
            state: "admitted".into(),
            reason: None,
            kit: "k".into(),
            closed_us: 1,
            doc: serde_json::json!({"id": "case-1", "task": "the owner's private task text"}),
        };
        let bundle = serde_json::json!({"checks": ["t_secret"]});
        let in_table = |s: &EvalStore| -> i64 {
            s.conn
                .query_row("SELECT COUNT(*) FROM oracles", [], |r| r.get(0))
                .unwrap()
        };
        s.record_case(&row("dev"), 1).unwrap();
        s.record_dev_oracle("case-1", &bundle).unwrap();
        assert_eq!(s.dev_oracle("case-1"), Some(bundle.clone()));
        assert_eq!(
            s.cases("project:demo", &["dev"]).unwrap()[0].doc["task"],
            "the owner's private task text"
        );
        // Dev to gate: the dev oracle leaves eval.db, the case's document loses its task text.
        s.record_case(&row("gate"), 2).unwrap();
        assert_eq!(s.dev_oracle("case-1"), None);
        assert_eq!(in_table(&s), 0);
        assert!(
            s.cases("project:demo", &["dev"]).unwrap().is_empty(),
            "a dev reader sees no gate case"
        );
        let hidden = s.cases("project:demo", ALL_SPLITS).unwrap();
        assert!(hidden[0].doc.get("task").is_none(), "{}", hidden[0].doc);
        let stored: String = s
            .conn
            .query_row("SELECT doc FROM cases WHERE id = 'case-1'", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains("private task"), "the stored document is a stub too");
        assert!(s.hide_oracle("gate", "case-1", &bundle).unwrap());
        assert!(gate.join("case-1.json").exists());
        // Gate to dev: the hidden file does not stay behind; the caller stores the dev oracle again.
        s.record_case(&row("dev"), 3).unwrap();
        assert!(!gate.join("case-1.json").exists());
        assert_eq!(s.dev_oracle("case-1"), None);
        // An oracle row left for a case that is not dev is never answered.
        s.record_dev_oracle("case-1", &bundle).unwrap();
        s.conn
            .execute("UPDATE cases SET split = 'sealed' WHERE id = 'case-1'", [])
            .unwrap();
        assert_eq!(s.dev_oracle("case-1"), None);
    }

    #[test]
    fn retired_dev_cards_add_their_signals_to_the_mined_totals_once() {
        let tmp = tempfile::tempdir().unwrap();
        let s = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let sig = |key: &str, cost: f64, kit| crate::mine::Signal {
            key: key.into(),
            cost,
            kit_addressable: kit,
        };
        s.add_signals("global", &[sig("a", 2.0, true), sig("b", 1.0, false)])
            .unwrap();
        s.add_signals("global", &[sig("a", 3.0, true)]).unwrap();
        assert_eq!(
            s.mined("global").unwrap(),
            [("a".to_string(), 2, 5.0, false), ("b".to_string(), 1, 1.0, true)]
        );
        assert!(!s.is_retired("r1"));
        s.retire("r1", 5).unwrap();
        s.retire("r1", 6).unwrap();
        assert!(s.is_retired("r1"));
        s.record_fact("loop:mode:project:demo", "shadow").unwrap();
        assert_eq!(
            s.facts("loop:mode:"),
            [("loop:mode:project:demo".to_string(), "shadow".to_string())]
        );
        assert!(s.facts("observed:").is_empty(), "only loop facts are listed");
    }

    #[test]
    fn retiring_a_card_adds_its_signals_in_the_same_transaction_and_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let s = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let sig = |key: &str| crate::mine::Signal {
            key: key.into(),
            cost: 1.0,
            kit_addressable: true,
        };
        s.retire_with_signals("r1", "global", &[sig("a")], 5).unwrap();
        // A replay of the card (a restart from an earlier resume point) adds nothing again.
        s.retire_with_signals("r1", "global", &[sig("a")], 6).unwrap();
        assert!(s.is_retired("r1"));
        assert_eq!(s.mined("global").unwrap(), [("a".to_string(), 1, 1.0, false)]);
        // When adding the signals fails, the card is not retired either: both or neither.
        s.conn.execute_batch("DROP TABLE mined").unwrap();
        assert!(s.retire_with_signals("r2", "global", &[sig("b")], 7).is_err());
        assert!(!s.is_retired("r2"), "a failed retirement leaves the card held");
    }

    #[test]
    fn opening_a_store_rewrites_hidden_documents_recorded_with_task_text_once() {
        let tmp = tempfile::tempdir().unwrap();
        let s = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        assert_eq!(s.meta(HIDDEN_DOC_MIGRATION).as_deref(), Some("0"));
        // Rows as a release before the stub change wrote them (a retired card's gate and sealed cases).
        let task = r#"{"id":"x","task":"the owner's private task text"}"#;
        for (id, split) in [("case-g", "gate"), ("case-s", "sealed"), ("case-d", "dev")] {
            s.conn
                .execute(
                    "INSERT INTO cases(id, scope, card, kind, split, state, reason, kit, closed_us, observed_us, doc)
                     VALUES (?1, 'project:demo', 'card-1', 'replay.implement', ?2, 'admitted', NULL, 'k', 1, 1, ?3)",
                    params![id, split, task],
                )
                .unwrap();
        }
        s.conn
            .execute("DELETE FROM meta WHERE key = ?1", [HIDDEN_DOC_MIGRATION])
            .unwrap();
        drop(s);
        let s = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        let stored = |id: &str| -> String {
            s.conn
                .query_row("SELECT doc FROM cases WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        };
        for id in ["case-g", "case-s"] {
            assert!(!stored(id).contains("private task"), "{id}: {}", stored(id));
            let doc: serde_json::Value = serde_json::from_str(&stored(id)).unwrap();
            assert_eq!(doc["id"], id);
            assert_eq!(doc["kind"], "replay.implement");
        }
        assert_eq!(stored("case-d"), task, "a dev document keeps its text");
        assert_eq!(s.meta(HIDDEN_DOC_MIGRATION).as_deref(), Some("2"));
        drop(s);
        let s = EvalStore::open(tmp.path(), Custody::SharedUser, IsolationLevel::SandboxOnly).unwrap();
        assert_eq!(
            s.meta(HIDDEN_DOC_MIGRATION).as_deref(),
            Some("2"),
            "the rewrite runs once"
        );
    }
}
