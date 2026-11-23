//! Handback: gives the write authority back to the v1 controller (`ARCHITECTURE.md` 11.5).
//!
//! The handback runs offline, on a stopped controller's data directory (the caller holds the directory's lock), so no
//! job can start, finish or move between the last journal write and the mirror. It exists only while the compat
//! window is open: once the owner closed it (`system.compat_window_closed`, `kordlet admin compat close`) the handback
//! is refused before anything else ([`HandbackError::WindowClosed`]), since the mirror and the plaintext lease tokens a
//! v1 controller would need are gone by design. Otherwise it
//!
//! 1. refuses while a flag of class degrade or park is on and no [`crate::mirror::MirrorMap`] translates it (an exact
//!    flag needs none), while any attempt is `disconnected` or `suspended`, states v1 cannot represent, and while a
//!    landing entry is in its critical section (push, pull request, checks, merge, proof: the handback waits for it
//!    to end; an entry holding a v1 merge step only while that step runs, [`crate::mirror_map::landing::in_flight`]),
//!    and while any merge or deploy step runs, under any policy and with no flag on (a publication or deploy critical
//!    section; a queued one is carried, [`critical_running_in`]), and while an artifact the journal names is missing from
//!    the store, which the mirror would fail on only after the release ([`crate::mirror::missing_artifacts`]), and
//!    while the mirror database cannot be built and checked at all ([`crate::mirror::dry_run`], in a scratch
//!    directory: rows of a table v1 does not create, a mismatch, a mirror directory that cannot be written). An attempt's state is derived as the expiry derives it ([`kordlet_domain::lease::attempt_state`] at
//!    the handback's time): a running step past its lease deadline but inside its partition grace (`PartitionGrace`)
//!    or its suspension (`Slots`) is still live on its worker, and v1, which knows only its own lease, would expire it
//!    and dispatch the step again while the worker still runs it;
//! 2. in one transaction: runs the [`crate::mirror::MirrorMap::at_handback`] of every mapping whose flag is on, in the
//!    order of [`crate::mirror::maps`], against the journal's state as that transaction reads it (a domain `Ctx` over
//!    a `TxView`, which also reads the volatile values such as the link v2 beats), journals the events they return and
//!    folds them into the stored documents, holds over the leases of link v2 workers that carry a partition grace or a
//!    suspension (see below), then journals `system.authority_released` for the open authority epoch
//!    and closes it, so a controller started on this journal again sees that v1 held authority since. The mappings'
//!    events come before the release, and a crash leaves either all of it or none. With no open epoch (the journal
//!    never took authority, or a handback already released it) nothing is journaled: v2 decided nothing a mapping
//!    would have to translate, and a journal without authority must not be written;
//! 3. builds the mirror ([`crate::mirror::build`]) after that last write and checks it three ways: the database against
//!    the journal's rows, every artifact the journal names present, and the mirror's watermark equal to the head;
//! 4. optionally installs the mirror into a v1 data directory ([`install`]): the v1 database there is kept beside as
//!    `controller.sqlite3.before-handback-<time>`, never overwritten in place.
//!
//! Running jobs carry across: a worker that holds a live lease keeps its plaintext token in the mirror, so its next
//! heartbeat to the Python controller is accepted. That holds for a worker on link v2 too: it takes every attempt
//! through the v1 claim route after accepting an offer, and that route puts the token in the vault
//! ([`crate::tokens`]).
//!
//! "Tell Rust workers to use the v1 protocol": the Python controller has no link v2, so a Rust worker's next link
//! request after the swap is answered 404 and the worker goes back to the v1 protocol with capacity 1
//! (`kordlet_worker::run_loop`). What v1 does not have is the partition grace and the suspension: a link v2 worker
//! keeps working past its deadline while it cannot reach a controller, which it cannot tell from a controller restart,
//! so through the swap it may work past the deadline the mirror would otherwise give v1, and v1 would expire the step
//! there and dispatch it again while that worker still runs it. Two halves close this. The handback holds the lease
//! row of each such step over to the end of the hold the Rust controller gave it ([`held_over`], so v1 expires it no
//! earlier than the Rust controller would have), and the worker gives every job v1's lease at its first v1 heartbeat
//! after the fallback (`kordlet_worker::lease::CancelSignal::drop_holds`) and never grants a hold to a job claimed over
//! v1, though a step v1 dispatches again still carries the fields.

use std::path::{Path, PathBuf};

use kordlet_controller::live_state::{self, LiveState};
use kordlet_controller::tx_view::{Catalog, TxView};
use kordlet_controller::writer_loop::fold_envelopes;
use kordlet_domain::config::Config;
use kordlet_domain::engine::Ctx;
use kordlet_domain::lease;
use kordlet_domain::view::View;
use kordlet_journal::{Journal, Tx};
use kordlet_secrets::sign::OsEntropy;
use kordlet_types::events::system::{AuthorityReleased, SystemEvent};
use kordlet_types::{EntityKind, Event, Flag, Flags, NewEvent, TsUs};
use rusqlite::OptionalExtension;
use serde::Serialize;

use crate::mirror::{self, MIRROR_DB, MirrorError, MirrorMap, MirrorOpts, MirrorReport};
use crate::shadow::NoPrompts;

/// The stream `system.authority_released` is journaled on.
pub const AUTHORITY_STREAM: &str = "system:authority";
/// The actor of the handback's events.
pub const ACTOR: &str = "admin:handback";
/// The entity kind of a v2 attempt.
const ATTEMPT: EntityKind = EntityKind::new("attempt");
/// Attempt states v1 cannot represent: the handback waits until none is left.
pub const BLOCKING_ATTEMPT_STATES: [&str; 2] = ["disconnected", "suspended"];

/// Why a handback was refused or failed. Nothing is released when it is refused.
#[derive(Debug, thiserror::Error)]
pub enum HandbackError {
    #[error("the owner closed the compat window: there is no handback after the closing, by design")]
    WindowClosed,
    #[error("flags without a v1 mapping are on: {0}; turn them off first")]
    UnmappedFlags(String),
    #[error("attempts v1 cannot represent are open: {0}; let them reconnect or finish first")]
    OpenAttempts(String),
    #[error("landing entries are in their critical section: {0}; let them land or park first")]
    LandingInFlight(String),
    #[error("publication or deploy steps are running: {0}; let them finish first")]
    CriticalRunning(String),
    #[error("the mirror: {0}")]
    Mirror(#[from] MirrorError),
    #[error("the journal: {0}")]
    Journal(#[from] kordlet_journal::JournalError),
    #[error("releasing the authority: {0}")]
    Release(String),
    #[error("the mirror reflects seq {mirror} but the journal head is {head}")]
    Behind { mirror: i64, head: i64 },
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for HandbackError {
    fn from(e: std::io::Error) -> Self {
        HandbackError::Io(e.to_string())
    }
}

/// Options of [`handback`].
#[derive(Clone, Default)]
pub struct HandbackOpts {
    pub mirror: MirrorOpts,
    /// The flags that are on in the controller's configuration.
    pub flags: Flags,
    /// The configuration the deciders read, which the mappings' `at_handback` read too.
    pub config: Config,
    /// The time the release is journaled at.
    pub now: TsUs,
    /// A note stored with the released epoch.
    pub note: Option<String>,
}

/// What a handback did.
#[derive(Debug, Clone, Serialize)]
pub struct HandbackReport {
    /// The epoch released, or `None` when the journal never took authority (a sidecar's journal).
    pub released_epoch: Option<i64>,
    /// The events the mappings' `at_handback` journaled before the release.
    pub mapped_events: usize,
    /// The leases of link v2 workers held over to the end of their partition grace or suspension ([`held_over`]).
    pub held_leases: usize,
    /// The checked mirror the Python controller is started on.
    pub mirror: MirrorReport,
}

/// Hands authority back: checks, releases, and builds and checks the mirror.
pub fn handback(journal: &Journal, opts: &HandbackOpts) -> Result<HandbackReport, HandbackError> {
    if kordlet_journal::settings::window_closed(&journal.readers())? {
        return Err(HandbackError::WindowClosed);
    }
    refuse_unmapped(&opts.flags)?;
    refuse_open_attempts(journal, opts.now)?;
    refuse_landing_in_flight(journal)?;
    refuse_critical_running(journal)?;
    refuse_missing_artifacts(journal)?;
    // The mirror is built once before the release, so a build that fails for a reason the release does not change
    // refuses here, with the authority still held, rather than after it with no mirror for v1.
    mirror::dry_run(journal, &opts.mirror)?;
    let (released_epoch, mapped_events, held_leases) = match release(journal, opts)? {
        Some((epoch, mapped, held)) => (Some(epoch), mapped, held),
        None => (None, 0, 0),
    };
    let report = mirror::build(journal, &opts.mirror)?;
    let head = journal.readers().head()?.map_or(0, |h| h.seq);
    if report.watermark != head {
        return Err(HandbackError::Behind {
            mirror: report.watermark,
            head,
        });
    }
    Ok(HandbackReport {
        released_epoch,
        mapped_events,
        held_leases,
        mirror: report,
    })
}

/// Refuses while an artifact the journal names is not intact in the store. The mirror built after the release would
/// fail on it, and by then the authority would be released with no mirror for v1 to start on; the mappings' events and
/// the release add no artifact, so asking first is the same check.
fn refuse_missing_artifacts(journal: &Journal) -> Result<(), HandbackError> {
    let missing = mirror::missing_artifacts(journal)?;
    if missing.is_empty() {
        Ok(())
    } else {
        Err(HandbackError::Mirror(mirror::missing_error(&missing)))
    }
}

/// The mappings whose flag is on, in the order of [`mirror::maps`].
fn active_maps(flags: &Flags) -> Vec<Box<dyn MirrorMap>> {
    mirror::maps().into_iter().filter(|m| flags.on(m.flag())).collect()
}

/// The events of every active mapping's `at_handback`, decided on the transaction's own state.
fn mapped(tx: &Tx<'_>, catalog: &Catalog, maps: &[Box<dyn MirrorMap>], opts: &HandbackOpts) -> Vec<NewEvent> {
    let view = TxView::new(tx, catalog);
    let mut entropy = OsEntropy;
    let mut ctx = Ctx {
        view: &view,
        now: opts.now,
        config: &opts.config,
        flags: &opts.flags,
        prompts: &NoPrompts,
        entropy: &mut entropy,
    };
    maps.iter().flat_map(|m| m.at_handback(&mut ctx)).collect()
}

fn refuse_unmapped(flags: &Flags) -> Result<(), HandbackError> {
    let mapped: Vec<Flag> = mirror::maps().iter().map(|m| m.flag()).collect();
    // An exact flag changes nothing v1 reads (its state is v2-only, or v1 behaves the same): it needs no mapping.
    let unmapped: Vec<String> = flags
        .iter()
        .filter(|f| f.handback() != kordlet_types::HandbackClass::Exact && !mapped.contains(f))
        .map(|f| f.to_string())
        .collect();
    if unmapped.is_empty() {
        Ok(())
    } else {
        Err(HandbackError::UnmappedFlags(unmapped.join(", ")))
    }
}

fn refuse_open_attempts(journal: &Journal, now: TsUs) -> Result<(), HandbackError> {
    let mut open: Vec<String> = journal
        .readers()
        .entities_of(ATTEMPT)?
        .into_iter()
        .filter(|doc| {
            let state = doc
                .status
                .as_deref()
                .or_else(|| doc.doc.get("state").and_then(serde_json::Value::as_str));
            state.is_some_and(|s| BLOCKING_ATTEMPT_STATES.contains(&s))
        })
        .map(|doc| doc.id)
        .collect();
    open.extend(held_past_deadline(journal, now)?);
    if open.is_empty() {
        Ok(())
    } else {
        Err(HandbackError::OpenAttempts(open.join(", ")))
    }
}

/// The running steps whose attempt is `disconnected` or `suspended` at `now`, as the expiry derives it from the
/// journal's documents, lease rows and the workers' beats: each as `<step> (<state> until <time>)`, the time at which
/// the hold ends and v1 may expire it.
fn held_past_deadline(journal: &Journal, now: TsUs) -> Result<Vec<String>, HandbackError> {
    let readers = journal.readers();
    let view = LiveState::rebuild(&readers, live_state::declared_indexes())?;
    Ok(view
        .running_steps()
        .iter()
        .filter_map(|step| {
            let state = lease::attempt_state(&view, step, now);
            BLOCKING_ATTEMPT_STATES.contains(&state).then(|| {
                let until = lease::deadline_us(&view, step).saturating_add(lease::hold_us(&view, step));
                format!("{} ({state} until {})", step.id(), lease::v1_now(TsUs(until)))
            })
        })
        .collect())
}

fn refuse_landing_in_flight(journal: &Journal) -> Result<(), HandbackError> {
    let readers = journal.readers();
    // A merge step running inside an entry's critical section is a publication critical section: waited for.
    let running = |step: &str| {
        readers
            .entity(kordlet_domain::entities::step::KIND, step)
            .ok()
            .flatten()
            .is_some_and(|d| {
                d.status
                    .as_deref()
                    .or_else(|| d.doc.get("status").and_then(serde_json::Value::as_str))
                    == Some("running")
            })
    };
    let open =
        crate::mirror_map::landing::in_flight(&readers.entities_of(kordlet_domain::entities::landing::KIND)?, &running);
    if open.is_empty() {
        Ok(())
    } else {
        Err(HandbackError::LandingInFlight(open.join(", ")))
    }
}

/// A merge or deploy step that runs is in its publication or deploy critical section, which the handback always waits
/// for whatever the merge policy (P3-01); a queued one is carried, since v1 claims and runs it.
fn refuse_critical_running(journal: &Journal) -> Result<(), HandbackError> {
    let steps = journal.readers().entities_of(kordlet_domain::entities::step::KIND)?;
    let open = critical_running(steps.iter().map(|d| (d.id.as_str(), d.status.as_deref(), &d.doc)));
    if open.is_empty() {
        Ok(())
    } else {
        Err(HandbackError::CriticalRunning(open.join(", ")))
    }
}

/// `<step> (<stage>)` for each step of `(id, status column, document)` that runs a stage of
/// [`crate::flip::CRITICAL_STAGES`].
fn critical_running<'a>(steps: impl Iterator<Item = (&'a str, Option<&'a str>, &'a serde_json::Value)>) -> Vec<String> {
    let text = |doc: &'a serde_json::Value, key: &str| doc.get(key).and_then(serde_json::Value::as_str);
    let mut open: Vec<String> = steps
        .filter(|(_, status, doc)| status.or_else(|| text(doc, "status")) == Some("running"))
        .filter_map(|(id, _, doc)| {
            let stage = text(doc, "stage")?;
            crate::flip::CRITICAL_STAGES
                .contains(&stage)
                .then(|| format!("{id} ({stage})"))
        })
        .collect();
    open.sort();
    open
}

/// The steps [`handback`] would wait for ([`refuse_critical_running`]), read from the journal of `data_dir` through a
/// read-only connection, so it can be asked while a controller holds the journal: a drill pauses the controller and
/// passes over a step boundary where one runs, as the flip drill does.
pub fn critical_running_in(data_dir: &Path, pragmas: &kordlet_journal::db::Pragmas) -> Result<Vec<String>, String> {
    let path = data_dir.join(kordlet_journal::db::JOURNAL_FILE);
    let conn = kordlet_journal::db::open(&path, kordlet_journal::db::Mode::ReadOnly, pragmas.clone())
        .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, status, doc FROM entities WHERE kind = ?1")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, Option<String>, String)> = stmt
        .query_map([kordlet_domain::entities::step::KIND.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let docs: Vec<(String, Option<String>, serde_json::Value)> = rows
        .into_iter()
        .map(|(id, status, doc)| {
            (
                id,
                status,
                serde_json::from_str(&doc).unwrap_or(serde_json::Value::Null),
            )
        })
        .collect();
    Ok(critical_running(
        docs.iter()
            .map(|(id, status, doc)| (id.as_str(), status.as_deref(), doc)),
    ))
}

/// Journals the active mappings' handback events, then closes the open authority epoch and journals the release, all
/// in one transaction; answers the epoch, the number of mapped events and the number of leases held over, or `None`
/// when no epoch is open.
fn release(journal: &Journal, opts: &HandbackOpts) -> Result<Option<(i64, usize, usize)>, HandbackError> {
    let epoch = journal.readers().epoch()?;
    if epoch == 0 {
        return Ok(None);
    }
    let open: Option<(String, Option<i64>)> = journal.readers().with(|c| {
        c.query_row(
            "SELECT holder, released_us FROM authority WHERE epoch = ?1",
            [epoch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    })?;
    let Some((holder, None)) = open else {
        return Ok(None);
    };
    let note = opts.note.clone().unwrap_or_else(|| "handback to v1".to_string());
    let now = opts.now;
    let maps = active_maps(&opts.flags);
    // Offline under the directory's lock: the catalog of stored documents cannot move before the transaction reads.
    let catalog = Catalog::load(&journal.readers())?;
    let ctx_opts = opts.clone();
    let (mapped_events, held_leases) = journal
        .writer()
        .submit(move |tx| {
            let events = mapped(tx, &catalog, &maps, &ctx_opts);
            let count = events.len();
            if !events.is_empty() {
                let envelopes = tx.append(events, now)?;
                fold_envelopes(tx, &envelopes)?;
            }
            let held = held_over(tx, &catalog, now);
            for lease in &held {
                tx.lease_put(lease)?;
            }
            tx.authority_release(epoch, &note, now)?;
            tx.append(
                vec![NewEvent {
                    stream: AUTHORITY_STREAM.to_string(),
                    event: Event::System(SystemEvent::AuthorityReleased(AuthorityReleased {
                        epoch,
                        holder,
                        note: Some(note.clone()),
                    })),
                    actor: ACTOR.to_string(),
                    cause: None,
                    corr: None,
                }],
                now,
            )?;
            Ok((count, held.len()))
        })
        .wait()
        .map_err(|e| HandbackError::Release(e.to_string()))?
        .value;
    Ok(Some((epoch, mapped_events, held_leases)))
}

/// The lease rows a handback holds over for v1: every running step that a link v2 worker holds (its worker has a
/// recorded beat) with a partition grace or a suspension, its lease row moved from the deadline to the end of that
/// hold, as long as the Rust controller would have kept the attempt before expiring it ([`lease::hold_us`]).
///
/// Such a worker learns of the handback only when it next reaches a controller: until then it keeps working through
/// its grace (it cannot tell a handback from a restart), and once it is back on the v1 protocol its first v1
/// heartbeat gives the job v1's lease (`kordlet_worker::lease::CancelSignal::drop_holds`). A v1 controller started on
/// the deadline alone would expire the step at it and dispatch it again while that worker still runs it; held over,
/// the step stays the worker's until it reconnects (its v1 heartbeat renews the lease as v1 does) or until it has
/// stopped itself, which it does before the hold ends. A v1-protocol worker never keeps a hold, so its rows stay v1's.
fn held_over(tx: &Tx<'_>, catalog: &Catalog, now: TsUs) -> Vec<kordlet_types::LeaseState> {
    let view = TxView::new(tx, catalog);
    view.running_steps()
        .iter()
        .filter(|step| {
            step.worker_id
                .as_deref()
                .is_some_and(|w| view.volatile(kordlet_domain::command::link::LINK, w, "beat").is_some())
        })
        .filter_map(|step| {
            let hold = lease::hold_us(&view, step);
            let lease = view.lease(step.id()).filter(|l| l.attempt == step.attempt())?;
            let deadline = i64::try_from(lease.lease_until_us).ok()?;
            // Only a step before its deadline: one past it is refused before this runs.
            (hold > 0 && now.0 < deadline).then(|| kordlet_types::LeaseState {
                lease_until_us: lease.lease_until_us.saturating_add(u64::try_from(hold).unwrap_or(0)),
                ..lease
            })
        })
        .collect()
}

/// What [`install`] did.
#[derive(Debug, Clone, Serialize)]
pub struct Installed {
    /// The v1 database written.
    pub database: PathBuf,
    /// Where the v1 database that was there was kept, if there was one.
    pub kept: Option<PathBuf>,
    pub artifacts: usize,
    pub node_credentials: usize,
}

/// Installs a checked mirror into a v1 data directory: keeps the v1 database there beside under a dated name, then
/// copies the mirror database, the artifact files and the node credential files. The Python controller must be stopped.
pub fn install(mirror_db: &Path, v1_data_dir: &Path, stamp: &str) -> Result<Installed, HandbackError> {
    let from = mirror_db.parent().unwrap_or(Path::new("."));
    kordlet_proc::private_dir(v1_data_dir)?;
    let database = v1_data_dir.join(MIRROR_DB);
    // The new database is complete beside the old one before anything is moved, so no step leaves the directory
    // without a database (a Python controller would create an empty one).
    let incoming = v1_data_dir.join(format!("{MIRROR_DB}.handback-new"));
    copy_private(mirror_db, &incoming)?;
    let kept = if database.exists() {
        let kept = v1_data_dir.join(format!("{MIRROR_DB}.before-handback-{stamp}"));
        if kept.exists() {
            let _ = std::fs::remove_file(&incoming);
            return Err(HandbackError::Io(format!("{} already exists", kept.display())));
        }
        // The old WAL belongs to the old database: it goes with the kept copy, never next to the new one.
        for suffix in ["-wal", "-shm"] {
            let src = PathBuf::from(format!("{}{suffix}", database.display()));
            if src.exists() {
                std::fs::rename(&src, PathBuf::from(format!("{}{suffix}", kept.display())))?;
            }
        }
        if std::fs::hard_link(&database, &kept).is_err() {
            std::fs::copy(&database, &kept)?;
        }
        Some(kept)
    } else {
        None
    };
    #[cfg(windows)]
    let _ = std::fs::remove_file(&database);
    std::fs::rename(&incoming, &database)?;
    let artifacts = copy_dir(&from.join("artifacts"), &v1_data_dir.join("artifacts"))?;
    let node_credentials = copy_dir(&from.join("node-credentials"), &v1_data_dir.join("node-credentials"))?;
    Ok(Installed {
        database,
        kept,
        artifacts,
        node_credentials,
    })
}

fn copy_dir(from: &Path, to: &Path) -> Result<usize, HandbackError> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(0);
    };
    kordlet_proc::private_dir(to)?;
    let mut count = 0;
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            copy_private(&entry.path(), &to.join(entry.file_name()))?;
            count += 1;
        }
    }
    Ok(count)
}

fn copy_private(from: &Path, to: &Path) -> Result<(), HandbackError> {
    let bytes = std::fs::read(from)?;
    kordlet_proc::atomic_write(to, &bytes, true).map_err(|e| HandbackError::Io(format!("{}: {e}", to.display())))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run. The handback is
/// an offline admin command, so it runs no service.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}
