//! The flip: authority moves from the v1 controller to the journal in one rehearsed procedure (`ARCHITECTURE.md`
//! 11.4).
//!
//! The eight steps run as a resumable state machine whose own record is `<data dir>/flip/state.json`:
//!
//! 1. **Preflight**: the disk preflight (`admin preflight --flip`, through [`Hooks::preflight`]) and the pinned v1
//!    tree for a handback in `<data dir>/v1-handback/source/`.
//! 2. **Pause** v1 and wait for its running jobs up to the wait bound. Publication and deploy jobs in their critical
//!    section are always waited for; any other job still running at the bound is carried across with its lease.
//! 3. **Stop** the Python controller and confirm it exited. The swap budget starts.
//! 4. **Import** to the end, `PRAGMA integrity_check` on the stopped database, and the manifest recomputed from a fresh
//!    snapshot and compared with the journal's rows. Lease tokens and deadlines come across with the import, and so
//!    does every v1 artifact: each file in the store under its own hash, each metadata file as the journal's artifact
//!    record. A missing or corrupt artifact aborts like a manifest difference ([`artifacts::verify_dir`]).
//! 5. **Mirror**: `v1-mirror/controller.sqlite3` is made from the stopped database with SQLite's backup API (a file
//!    copy would drop commits that live only in the WAL), and its manifest is compared with the journal's again. The
//!    original is opened read-only and never written.
//! 6. **Acquire**: `system.authority_acquired` with epoch + 1, the v1 event cursor and the v1 snapshot's hash, if the
//!    swap budget has not run out. The same transaction records the jobs carried across
//!    (`kordlet_domain::failure_routing::carried_event`), so a carried job whose worker could not reach a controller
//!    during the swap is requeued once instead of failing (`failure_routing::requeue_after_flip`).
//! 7. **Bind**: the Rust controller takes v1's addresses under its own service; the old definition is disabled, not
//!    edited ([`Hooks::bind_rust`]).
//! 8. **Read-only**: the original database and its WAL files are made read-only, so a Python controller started on
//!    them by accident fails loudly. A handback installs the mirror beside them and leaves them as they are.
//!
//! A failure in steps 1 or 2 resumes v1 if it was paused. A failure in steps 3 to 5, or a swap budget spent before
//! step 6, aborts: the Python controller is started again on its untouched database, inside the lease window. After
//! step 6 nothing aborts; a failed step is reported and a second run resumes from it. This module never stops or
//! starts a service itself: every such action is a [`Hooks`] call. This file is a frozen safety surface.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_journal::Journal;
use kordlet_journal::db::{self, Mode};
use kordlet_types::events::system::{AuthorityAcquired, SystemEvent};
use kordlet_types::{Event, NewEvent, TsUs};
use serde::{Deserialize, Serialize};

use crate::import::artifacts;
use crate::manifest::{self, ImportManifest, ImportOpts};
use crate::mirror::{MIRROR_DB, mirror_dir, remove_db};

/// The flip's own record, inside the data directory.
pub const STATE_FILE: &str = "flip/state.json";
/// Where the pinned copy of the v1 tree lives.
pub const PINNED_SOURCE: &str = "v1-handback/source";
/// The stream of the authority event.
pub const STREAM: &str = "system:authority";

/// The steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Preflight = 1,
    Pause = 2,
    StopV1 = 3,
    Import = 4,
    Mirror = 5,
    Acquire = 6,
    Bind = 7,
    ReadOnly = 8,
}

impl Step {
    pub const ALL: [Step; 8] = [
        Step::Preflight,
        Step::Pause,
        Step::StopV1,
        Step::Import,
        Step::Mirror,
        Step::Acquire,
        Step::Bind,
        Step::ReadOnly,
    ];
}

/// A v1 job still running while the flip waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningJob {
    pub id: String,
    pub stage: String,
    /// A publication or deploy attempt in its critical section: always waited for.
    pub critical: bool,
}

/// Everything the flip does outside the journal and the files it owns.
pub trait Hooks {
    /// `admin preflight --flip`; answers a line for the record.
    fn preflight(&mut self) -> Result<String, String>;
    fn pause_v1(&mut self) -> Result<(), String>;
    fn resume_v1(&mut self) -> Result<(), String>;
    fn running_jobs(&mut self) -> Result<Vec<RunningJob>, String>;
    /// Stops the Python controller and returns once its exit is confirmed.
    fn stop_v1(&mut self) -> Result<(), String>;
    /// Starts the Python controller again on its untouched database (the abort).
    fn start_v1(&mut self) -> Result<(), String>;
    /// Lets go of the data directory before the Rust controller starts on it: the flip's journal is already closed
    /// and nothing more is written to it; only the flip's own state file follows.
    fn release(&mut self) {}
    /// Starts the Rust controller on v1's addresses and disables the old service.
    fn bind_rust(&mut self) -> Result<(), String>;
    /// Milliseconds on a monotonic clock.
    fn now_ms(&mut self) -> u64;
    fn sleep(&mut self, d: Duration);
    /// Called after each step completes (tests use it to plant faults).
    fn observe(&mut self, step: Step) {
        let _ = step;
    }
}

/// Options of [`run`].
#[derive(Clone)]
pub struct FlipOpts {
    pub v1_db: PathBuf,
    pub wait_bound: Duration,
    pub swap_budget: Duration,
    /// Runs steps 1 to 5 only (on copies the caller made) and stops.
    pub dry_run: bool,
    pub import: ImportOpts,
    /// Who takes authority.
    pub holder: String,
    /// When the command started. The pause may wait its bound after it, so the acquire step journals the authority
    /// event at this time plus the flip's own elapsed time ([`Hooks::now_ms`]), never at this time itself.
    pub now: TsUs,
}

/// The flip's record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipState {
    pub done: Vec<Step>,
    /// When the swap budget started (`Hooks::now_ms`).
    pub budget_started_ms: Option<u64>,
    pub epoch: Option<i64>,
    /// Jobs carried across with their leases.
    pub carried: Vec<String>,
    /// `aborted` once the procedure gave up; a new run starts from the beginning.
    pub outcome: Option<String>,
    pub log: Vec<String>,
}

impl FlipState {
    fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(STATE_FILE)
    }

    /// The record of a data directory; an aborted or missing one is a fresh start.
    pub fn load(data_dir: &Path) -> FlipState {
        let state: FlipState = std::fs::read(Self::path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if state.outcome.as_deref() == Some("aborted") {
            FlipState::default()
        } else {
            state
        }
    }

    fn save(&self, data_dir: &Path) -> Result<(), FlipError> {
        let path = Self::path(data_dir);
        if let Some(dir) = path.parent() {
            kordlet_proc::private_dir(dir).map_err(|e| FlipError::Io(e.to_string()))?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| FlipError::Io(e.to_string()))?;
        kordlet_proc::atomic_write(&path, &bytes, true).map_err(|e| FlipError::Io(e.to_string()))
    }

    fn did(&self, step: Step) -> bool {
        self.done.contains(&step)
    }
}

/// Why the flip stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlipError {
    /// Stopped before v1 was stopped; v1 runs (resumed if it had been paused).
    #[error("step {step:?} failed before v1 was stopped: {reason}")]
    Refused { step: Step, reason: String },
    /// Aborted after v1 was stopped and before authority was taken; v1 was started again on its untouched database.
    #[error("aborted at step {step:?}, v1 was started again: {reason}")]
    Aborted { step: Step, reason: String },
    /// Authority is taken; this step failed and a second run resumes from it.
    #[error("step {step:?} failed after authority was taken (run the flip again to resume): {reason}")]
    AfterAuthority { step: Step, reason: String },
    #[error("{0}")]
    Io(String),
}

/// What a flip did.
#[derive(Debug, Clone, Serialize)]
pub struct FlipReport {
    pub state: FlipState,
    /// The mirror made at step 5.
    pub mirror: PathBuf,
    pub dry_run: bool,
}

/// The manifest of the journal's v1 rows, compared with `other` on the tables that hold rows on either side.
fn compare(journal: &Journal, other: &ImportManifest, opts: &FlipOpts) -> Result<(), String> {
    let rows = manifest::journal_rows(journal, &opts.import.pragmas).map_err(|e| e.to_string())?;
    let mine = manifest::manifest_of(&rows);
    let has_rows = |m: &ImportManifest, n: &str| m.table(n).is_some_and(|t| t.rows > 0);
    let differ: Vec<String> = mine
        .differences(other)
        .into_iter()
        .filter(|n| has_rows(&mine, n) || has_rows(other, n))
        .collect();
    if differ.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the manifest differs from the journal in: {}",
            differ.join(", ")
        ))
    }
}

/// A fresh snapshot of the v1 database (backup API, read-only source) and its manifest.
fn snapshot_manifest(v1_db: &Path, dest: &Path, opts: &FlipOpts) -> Result<ImportManifest, String> {
    remove_db(dest);
    let conn = manifest::snapshot(v1_db, dest, &opts.import.pragmas).map_err(|e| e.to_string())?;
    let built = manifest::build(&conn).map_err(|e| e.to_string())?.0;
    drop(conn);
    Ok(built)
}

fn integrity(v1_db: &Path, opts: &FlipOpts) -> Result<(), String> {
    let conn = db::open(v1_db, Mode::ReadOnly, opts.import.pragmas.clone()).map_err(|e| e.to_string())?;
    let answer: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if answer == "ok" {
        Ok(())
    } else {
        Err(format!("integrity_check: {answer}"))
    }
}

/// The paths of a v1 tree that its release digest covers, and so what a handback controller runs from.
pub const V1_TREE: [&str; 3] = ["swarmhub", "scripts", "pyproject.toml"];

/// Copies the v1 tree at `v1_root` into `<data dir>/v1-handback/source/`, replacing an earlier copy. Caches and
/// compiled files are left out.
pub fn pin_v1_tree(v1_root: &Path, data_dir: &Path) -> std::io::Result<PathBuf> {
    let dest = data_dir.join(PINNED_SOURCE);
    if !v1_root.join("swarmhub").join("__main__.py").is_file() {
        return Err(std::io::Error::other(format!("{} is not a v1 tree", v1_root.display())));
    }
    let building = data_dir.join(format!("{PINNED_SOURCE}.building"));
    let _ = std::fs::remove_dir_all(&building);
    std::fs::create_dir_all(&building)?;
    for name in V1_TREE {
        let from = v1_root.join(name);
        if from.is_dir() {
            copy_tree(&from, &building.join(name))?;
        } else if from.is_file() {
            std::fs::copy(&from, building.join(name))?;
        }
    }
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&building, &dest)?;
    Ok(dest)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        if lossy == "__pycache__" || lossy.ends_with(".pyc") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

/// The stages whose attempts are in a publication or deploy critical section while they run.
pub const CRITICAL_STAGES: [&str; 2] = ["merge", "deploy"];

/// The jobs v1's database says are running, read through a read-only connection.
pub fn v1_running_jobs(v1_db: &Path, pragmas: &kordlet_journal::db::Pragmas) -> Result<Vec<RunningJob>, String> {
    let conn = db::open(v1_db, Mode::ReadOnly, pragmas.clone()).map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT data FROM jobs WHERE status = 'running' ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .map(|job| {
            let stage = job
                .get("stage")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            RunningJob {
                id: job.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                critical: CRITICAL_STAGES.contains(&stage.as_str()),
                stage,
            }
        })
        .collect())
}

/// The open authority epoch of `holder`, if the newest epoch is one.
fn open_epoch_of(journal: &Journal, holder: &str) -> Result<Option<i64>, FlipError> {
    use rusqlite::OptionalExtension as _;
    let epoch = journal.readers().epoch().map_err(|e| FlipError::Io(e.to_string()))?;
    if epoch == 0 {
        return Ok(None);
    }
    let row: Option<(String, Option<i64>)> = journal
        .readers()
        .with(|c| {
            c.query_row(
                "SELECT holder, released_us FROM authority WHERE epoch = ?1",
                [epoch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .map_err(|e| FlipError::Io(e.to_string()))?;
    Ok(match row {
        Some((h, None)) if h == holder => Some(epoch),
        _ => None,
    })
}

/// Makes the original database and its WAL files read-only (step 8).
pub fn make_read_only(v1_db: &Path) -> std::io::Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", v1_db.display()));
        if let Ok(meta) = std::fs::metadata(&path) {
            let mut perms = meta.permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&path, perms)?;
        }
    }
    Ok(())
}

/// Runs the flip, or resumes it from its record.
pub fn run(owned: Journal, opts: &FlipOpts, hooks: &mut dyn Hooks) -> Result<FlipReport, FlipError> {
    let started_ms = hooks.now_ms();
    let journal = &owned;
    let data_dir = journal.dir().to_path_buf();
    let mut state = if opts.dry_run {
        FlipState::default()
    } else {
        FlipState::load(&data_dir)
    };
    let mirror = mirror_dir(&data_dir).join(MIRROR_DB);
    let save =
        |state: &FlipState| -> Result<(), FlipError> { if opts.dry_run { Ok(()) } else { state.save(&data_dir) } };
    let finish = |state: &mut FlipState, step: Step, note: String, hooks: &mut dyn Hooks| -> Result<(), FlipError> {
        state.done.push(step);
        state.log.push(format!("{step:?}: {note}"));
        save(state)?;
        hooks.observe(step);
        Ok(())
    };
    let abort = |state: &mut FlipState, step: Step, reason: String, hooks: &mut dyn Hooks| -> FlipError {
        // v1 starts again on its untouched database, where the pause of step 2 is stored: resume it too.
        let restarted = if opts.dry_run {
            Ok(())
        } else {
            hooks.start_v1().and_then(|()| hooks.resume_v1())
        };
        state.outcome = Some("aborted".into());
        state.log.push(format!("{step:?}: aborted: {reason}"));
        let _ = save(state);
        let reason = match restarted {
            Ok(()) => reason,
            Err(e) => format!("{reason}; starting v1 again failed too: {e}"),
        };
        FlipError::Aborted { step, reason }
    };

    // 1. Preflight.
    if !state.did(Step::Preflight) {
        let pinned = data_dir.join(PINNED_SOURCE).join("swarmhub").join("__main__.py");
        if !pinned.is_file() {
            return Err(FlipError::Refused {
                step: Step::Preflight,
                reason: format!(
                    "the pinned v1 tree is missing from {}",
                    data_dir.join(PINNED_SOURCE).display()
                ),
            });
        }
        let line = hooks.preflight().map_err(|reason| FlipError::Refused {
            step: Step::Preflight,
            reason,
        })?;
        finish(&mut state, Step::Preflight, line, hooks)?;
    }

    // 2. Pause and wait.
    if !state.did(Step::Pause) {
        if !opts.dry_run {
            hooks.pause_v1().map_err(|reason| FlipError::Refused {
                step: Step::Pause,
                reason,
            })?;
        }
        let started = hooks.now_ms();
        let carried = loop {
            let jobs = match hooks.running_jobs() {
                Ok(jobs) => jobs,
                Err(reason) => {
                    if !opts.dry_run {
                        let _ = hooks.resume_v1();
                    }
                    return Err(FlipError::Refused {
                        step: Step::Pause,
                        reason,
                    });
                }
            };
            let past_bound = hooks.now_ms().saturating_sub(started) >= opts.wait_bound.as_millis() as u64;
            if jobs.is_empty() || (past_bound && jobs.iter().all(|j| !j.critical)) {
                break jobs;
            }
            hooks.sleep(Duration::from_secs(1));
        };
        state.carried = carried.iter().map(|j| j.id.clone()).collect();
        let note = format!("paused; {} jobs carried across", state.carried.len());
        finish(&mut state, Step::Pause, note, hooks)?;
    }

    // 3. Stop v1; the swap budget starts.
    if !state.did(Step::StopV1) {
        if !opts.dry_run
            && let Err(reason) = hooks.stop_v1()
        {
            return Err(abort(&mut state, Step::StopV1, reason, hooks));
        }
        state.budget_started_ms = Some(hooks.now_ms());
        finish(&mut state, Step::StopV1, "v1 stopped".into(), hooks)?;
    }

    // 4. Import to the end, integrity, manifest.
    if !state.did(Step::Import) {
        let result = manifest::import(&opts.v1_db, journal, &opts.import)
            .map_err(|e| e.to_string())
            .and_then(|_| integrity(&opts.v1_db, opts));
        if let Err(reason) = result {
            return Err(abort(&mut state, Step::Import, reason, hooks));
        }
        hooks.observe(Step::Import);
        let check = kordlet_proc::private_dir(&data_dir.join("flip"))
            .map_err(|e| e.to_string())
            .and_then(|()| snapshot_manifest(&opts.v1_db, &data_dir.join("flip").join("check.sqlite3"), opts))
            .and_then(|m| compare(journal, &m, opts));
        remove_db(&data_dir.join("flip").join("check.sqlite3"));
        let check = check.and_then(|()| artifacts::verify_dir(&artifacts::dir_for(&opts.v1_db, &opts.import), journal));
        let records = match check {
            Ok(records) => records,
            Err(reason) => return Err(abort(&mut state, Step::Import, reason, hooks)),
        };
        state.done.push(Step::Import);
        state.log.push(format!(
            "Import: imported to the end; integrity ok; manifest equal; {records} artifacts verified"
        ));
        save(&state)?;
    }

    // 5. The mirror, from the stopped database through the backup API.
    if !state.did(Step::Mirror) {
        let dir = mirror_dir(&data_dir);
        let building = dir.join(format!("{MIRROR_DB}.building"));
        let result = kordlet_proc::private_dir(&dir)
            .map_err(|e| e.to_string())
            .and_then(|()| snapshot_manifest(&opts.v1_db, &building, opts))
            .and_then(|m| compare(journal, &m, opts))
            .and_then(|()| {
                remove_db(&mirror);
                std::fs::rename(&building, &mirror).map_err(|e| e.to_string())
            });
        if let Err(reason) = result {
            remove_db(&building);
            return Err(abort(&mut state, Step::Mirror, reason, hooks));
        }
        finish(
            &mut state,
            Step::Mirror,
            format!("mirror at {}", mirror.display()),
            hooks,
        )?;
    }

    if opts.dry_run {
        return Ok(FlipReport {
            state,
            mirror,
            dry_run: true,
        });
    }

    // 6. Authority, inside the budget.
    if !state.did(Step::Acquire) {
        let spent = hooks.now_ms().saturating_sub(state.budget_started_ms.unwrap_or(0));
        if spent > opts.swap_budget.as_millis() as u64 {
            let reason = format!(
                "the swap took {spent} ms, over the budget of {} ms",
                opts.swap_budget.as_millis()
            );
            return Err(abort(&mut state, Step::Acquire, reason, hooks));
        }
        // A run that died after the authority commit but before its record was saved finds its own open epoch here
        // and does not take a second one.
        if let Some(epoch) = open_epoch_of(journal, &opts.holder)? {
            state.epoch = Some(epoch);
            finish(
                &mut state,
                Step::Acquire,
                format!("authority epoch {epoch} (found)"),
                hooks,
            )?;
        }
    }
    if !state.did(Step::Acquire) {
        let cursor = crate::import::events::cursor(journal).map_err(|e| FlipError::Io(e.to_string()))?;
        let digest = manifest::build(
            &db::open(&mirror, Mode::ReadOnly, opts.import.pragmas.clone())
                .map_err(|e| FlipError::Io(e.to_string()))?,
        )
        .map_err(|e| FlipError::Io(e.to_string()))?
        .0
        .snapshot_sha256;
        let holder = opts.holder.clone();
        // Now, not when the command started: the pause waited up to its bound since then.
        let elapsed_us = (hooks.now_ms().saturating_sub(started_ms) as i64).saturating_mul(1000);
        let now = TsUs(opts.now.0.saturating_add(elapsed_us));
        let note = format!("v1 cursor {cursor}; v1 database {digest}");
        let carried = state.carried.clone();
        // A carried job's transport failure is the swap's until well after the acquire: the bind, the Rust
        // controller's start and the v1 worker's retry backoff all come after it.
        let window_s = kordlet_domain::failure_routing::CARRIED_WINDOW_S
            .max(crate::import::jobs::LEASE_S as i64 + opts.swap_budget.as_secs() as i64);
        let until = TsUs(now.0.saturating_add(window_s.saturating_mul(1_000_000)));
        let epoch = journal
            .writer()
            .submit(move |tx| {
                let previous = tx.current_epoch()?;
                let epoch = tx.authority_acquire(&holder, now)?;
                tx.append(
                    vec![NewEvent {
                        stream: STREAM.to_string(),
                        event: Event::System(SystemEvent::AuthorityAcquired(AuthorityAcquired {
                            epoch,
                            holder: holder.clone(),
                            previous_epoch: (previous > 0).then_some(previous),
                            note: Some(note),
                        })),
                        actor: "admin:flip".to_string(),
                        cause: None,
                        corr: None,
                    }],
                    now,
                )?;
                // Each carried job with the attempt it carried, as the import wrote it: only a failure of that attempt
                // is the swap's.
                let mut attempts = Vec::new();
                for id in &carried {
                    let attempt = tx
                        .entity(kordlet_domain::entities::step::KIND, id)?
                        .and_then(|d| d.doc.get("attempt").and_then(serde_json::Value::as_i64))
                        .unwrap_or(0);
                    attempts.push((id.clone(), attempt));
                }
                let mut record = kordlet_domain::failure_routing::carried_event(epoch, now, until, &attempts);
                record.actor = "admin:flip".to_string();
                let folded = record.event.clone();
                tx.append(vec![record], now)?;
                let kind = kordlet_domain::failure_routing::FLIP_KIND;
                let id = kordlet_domain::failure_routing::CARRIED_ID;
                let mut doc = tx.entity(kind.clone(), id)?.unwrap_or(kordlet_types::EntityDoc {
                    kind,
                    id: id.to_string(),
                    rev: 0,
                    status: None,
                    doc: serde_json::Value::Object(serde_json::Map::new()),
                });
                kordlet_domain::apply(&mut doc, &folded);
                doc.rev += 1;
                tx.put_entity(&doc)?;
                Ok(epoch)
            })
            .wait()
            .map_err(|e| FlipError::Io(e.to_string()))?
            .value;
        state.epoch = Some(epoch);
        finish(&mut state, Step::Acquire, format!("authority epoch {epoch}"), hooks)?;
    }

    // 7. Bind v1's addresses. The Rust controller opens the journal itself, so this command closes it and lets go of
    // the data directory first.
    if !state.did(Step::Bind) {
        drop(owned);
        hooks.release();
        hooks.bind_rust().map_err(|reason| FlipError::AfterAuthority {
            step: Step::Bind,
            reason,
        })?;
        finish(
            &mut state,
            Step::Bind,
            "the Rust controller serves v1's addresses".into(),
            hooks,
        )?;
    }

    // 8. The original goes read-only.
    if !state.did(Step::ReadOnly) {
        make_read_only(&opts.v1_db).map_err(|e| FlipError::AfterAuthority {
            step: Step::ReadOnly,
            reason: e.to_string(),
        })?;
        state.outcome = Some("flipped".into());
        finish(
            &mut state,
            Step::ReadOnly,
            "the original database is read-only".into(),
            hooks,
        )?;
    }
    Ok(FlipReport {
        state,
        mirror,
        dry_run: false,
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The flip is an
/// admin procedure, so it runs no service.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}
