//! The hub service: the read-only indexer of the hub share for mission control (`BUILD_PLAN` P9-02, stage H0).
//!
//! **Only when asked.** The service runs only when the controller's environment names a hub configuration file
//! explicitly (`KORDLET_HUB_CONFIG`, set by the controller's service unit), that file asks for indexing
//! (`index = true`) and names the root and the channel id. A per-user `~/.config/kordlet/hub.toml` is never picked
//! up here, so a staging controller, a canary or a test on the same machine never reads the share.
//!
//! **Passes.** One dedicated thread runs `kordlet_hub::participants::scan` when the indexer says a pass is due (every
//! minute, backing off to at most 15 minutes while the share does not answer), with an internal deadline after which
//! it saves what its index learned and fails. A pass never starts while the last one is still running; a pass that
//! has not answered after [`PASS_BOUND`] is reported once as the share not answering, and its late result is still
//! taken. The schedule runs on the continuous clock; the snapshot is stamped with wall time. The read index lives in
//! the controller's data directory unless the configuration names another one outside the hub tree.
//!
//! **What is kept.** The snapshot is served from memory ([`HubView`]) and kept through an outage. The journal gets
//! `hub.indexed` when a count other than presence moves and `hub.unavailable`/`hub.available` on transitions,
//! submitted as `system`, with reasons that name no path. Nothing is written to the share.
//!
//! **Authority (stage H4, `BUILD_PLAN` P9-03).** Only when the same explicit configuration also says
//! `authority = true` (the owner's H4 go-ahead), the service holds the hub: [`HubAuthority::verb`] serves the
//! verbs `kordlet hub` sends in `controller` mode (one at a time, from the journaled records, each verb's changes
//! journaled as one `hub` `Apply` before it answers), and a sync pass after each change and every 30 seconds reads
//! the share's `AGENTS.md` and `machines.json`, imports legacy writes found on the share (reverse sync) and mirrors
//! the records back into the share as a valid hub-v1 tree (write-behind, with its watermark). Each share operation
//! runs on a blocking thread under [`PASS_BOUND`]; a pass never starts while the last one still runs. Conflicts on
//! the share (claims and locks the records do not hold) are counted for the owner and never imported or removed.
//!
//! **The share down (stage H5).** Verbs never touch the share once the adoption window is closed, so they keep being
//! answered and journaled while it is down. A sync pass that finds the share unavailable (its channel marker cannot
//! be read, an operation does not answer, or it goes away during the pass) stops without importing or writing
//! anything, and the mirror and reverse sync never take a share that is down for releases or build a tree where it
//! was mounted. Failed passes back off ([`share_retry`]: 5 s doubling to 2 minutes, verbs do not shorten the wait);
//! the outage is journaled as `hub.unavailable` at the first failure and at each doubling of the count, and its end
//! as `hub.available`. The first pass after the share returns mirrors everything the journal gained meanwhile.
//!
//! **Cutover adoption.** From the moment the authority starts until it serves its first exclusive verb (claim,
//! task-update, complete, release, resource-acquire, resource-release), every sync pass adopts the share's exclusive
//! state exactly as it is (`kordlet_hub::reverse_sync::adopt`: active and blocked tasks with their claims, every
//! lock with its holder, stale ones too) and the mirror takes over the files the records now hold. Right before the
//! first exclusive verb, under the verb lock, one final adoption runs and the window closes for good
//! (`hub.adoption_closed`); if that adoption cannot complete, the verb answers the channel's "unavailable" (exit 3)
//! and nothing is recorded. A restart during the window keeps adopting; after it, the window stays closed. Share
//! operations wait for one another, so a pass in flight never makes the first exclusive verb fail. The final adoption
//! reads only what can hold exclusive state (locks, the state and claim of known tasks, new tasks, the caller's
//! registration), and every share read goes through a file cache, so only files that changed are read again. The
//! expensive first adoption is meant to run while the shim still serves the verbs from the files (authority on,
//! window open), so it never sits in a verb's path.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kordlet_domain::command::hub::{
    ADOPT_VERB, Apply, CHANNEL, Cmd, EXCLUSIVE_VERBS, KIND, LOCK_HELD, STALE_REVISION, adoption_open, hub_state,
    revision,
};
use kordlet_domain::engine::{Actor, Command, Rejection, Submission};
use kordlet_domain::view::View;
use kordlet_types::api::hub::{HubResourceLock, HubState};
use kordlet_types::events::hub::AdoptionCounts;

use crate::writer_loop::SubmitError;
use kordlet_hub::controller_backend::{CallContext, SystemSource, imported_changes, lease_holds, serve};
use kordlet_hub::fs::index::Index;
use kordlet_hub::fs::layout::{HubError, resource_dir};
use kordlet_hub::mirror::FileCache;
use kordlet_hub::participants::{Indexer, Tick, scan};
use kordlet_hub::reverse_sync::Scope;
use kordlet_types::api::hub::{HubRecordChange, HubSnapshot, HubStatus, HubView};
use kordlet_types::events::hub::IndexSummary;

/// The service's name (`Handle::service_state`).
pub const SERVICE: &str = "hub";
/// How often the service looks at its passes.
pub const POLL: Duration = Duration::from_secs(5);
/// The longest one pass may take before it counts as the share not answering.
pub const PASS_BOUND: Duration = Duration::from_secs(120);

/// The counts of a snapshot, as journaled.
pub fn summary(snap: &HubSnapshot) -> IndexSummary {
    let n = |x: usize| u32::try_from(x).unwrap_or(u32::MAX);
    IndexSummary {
        agents: n(snap.agents.len()),
        present: n(snap.agents.iter().filter(|a| a.present).count()),
        tasks: n(snap.tasks.len()),
        active_tasks: n(snap
            .tasks
            .iter()
            .filter(|t| t.status == "active" || t.status == "blocked")
            .count()),
        locks: n(snap.locks.len()),
        stale_locks: n(snap.report.stale_locks.len()),
        leftover_mutations: n(snap.report.leftover_mutations.len()),
        old_registrations: n(snap.report.old_registrations.len()),
        unreadable: snap.unreadable,
        at_us: snap.scanned_at_us,
    }
}

/// A failure as journaled: its kind, never a path of the share or of this machine.
pub fn reason(error: &HubError) -> String {
    match error {
        HubError::Os { errno, strerror, .. } => format!("the share did not answer: {strerror} (os error {errno})"),
        HubError::Value(text) if text == kordlet_hub::backend::NOT_THE_CHANNEL => {
            "the tree is not the configured channel".into()
        }
        HubError::Value(text) => text.chars().filter(|c| *c != '/' && *c != '\\').take(200).collect(),
        HubError::Decode(_) => "a record of the share is not JSON".into(),
        _ => "the share did not answer".into(),
    }
}

/// Applies a tick to the served view and answers the commands to journal (none when nothing is due).
pub fn apply(view: &HubView, tick: Tick) -> Vec<Cmd> {
    let Ok(mut status) = view.0.write() else {
        return Vec::new();
    };
    match tick {
        Tick::Waiting { .. } => Vec::new(),
        Tick::Indexed(snap) => {
            let cmds = vec![Cmd::Indexed(Box::new(summary(&snap)))];
            *status = HubStatus {
                snapshot: Some(*snap),
                available: true,
                failures: 0,
                next_attempt_us: None,
                last_error: None,
            };
            cmds
        }
        Tick::Unavailable {
            error,
            failures,
            retry_at_us,
        } => {
            status.available = false;
            status.failures = failures;
            status.next_attempt_us = Some(retry_at_us);
            status.last_error = Some(error.clone());
            vec![Cmd::Unavailable {
                reason: if error.trim().is_empty() {
                    "the share did not answer".into()
                } else {
                    error
                },
                failures,
                next_at_us: retry_at_us,
            }]
        }
    }
}

/// When passes start and how their outcomes are taken; pure, so the loop's rules are tested without a runtime.
#[derive(Debug, Default)]
pub struct Driver {
    pub indexer: Indexer,
    /// When the running pass started (continuous µs), if one is running.
    pub running_since: Option<i64>,
    /// Whether the running pass was already reported as not answering.
    pub reported_hung: bool,
}

impl Driver {
    /// Whether to start a pass now: one is due and none is running.
    pub fn start(&mut self, now: i64) -> bool {
        if self.running_since.is_some() || !self.indexer.due(now) {
            return false;
        }
        self.running_since = Some(now);
        self.reported_hung = false;
        true
    }

    /// A running pass that has not answered within the bound: reported once, the pass stays awaited.
    pub fn check_hung(&mut self, now: i64) -> Option<Tick> {
        let since = self.running_since?;
        let bound = i64::try_from(PASS_BOUND.as_micros()).unwrap_or(i64::MAX);
        if self.reported_hung || now - since < bound {
            return None;
        }
        self.reported_hung = true;
        let error = HubError::value("the share did not answer within the bound");
        Some(self.indexer.record(now, Err(error)))
    }

    /// The running pass answered at `now` (the backoff counts from when it ended).
    pub fn finish(&mut self, now: i64, outcome: Result<HubSnapshot, HubError>) -> Option<Tick> {
        self.running_since?;
        self.running_since = None;
        let outcome = outcome.map_err(|e| HubError::value(reason(&e)));
        if self.reported_hung && outcome.is_err() {
            // Already counted as a failure when it was reported; a late failure is not counted twice.
            return None;
        }
        Some(self.indexer.record(now, outcome))
    }
}

/// The hub configuration this controller was explicitly given, if it asks for indexing: root, channel id and the
/// index directory (outside the hub tree).
pub fn configured(env_file: Option<&Path>, data_dir: &Path) -> Option<(PathBuf, String, PathBuf)> {
    let file = env_file?;
    let config = match kordlet_hub::cli::HubConfig::load(Some(file)) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "the hub configuration cannot be read; the hub is not indexed");
            return None;
        }
    };
    let (true, Some(root), Some(channel)) = (config.index, config.root, config.channel_id) else {
        return None;
    };
    let root = PathBuf::from(root);
    let state = config.state_dir.unwrap_or_else(|| data_dir.join("hub-index"));
    if state.starts_with(&root) {
        tracing::warn!("the hub index directory lies inside the hub tree; the hub is not indexed");
        return None;
    }
    Some((root, channel, state))
}

pub use kordlet_hub::controller_backend::{VerbAnswer, VerbRequest};

/// Whether `text` is a hub-v1 id (a machine, agent or task).
pub fn is_hub_id(text: &str) -> bool {
    kordlet_hub::fs::layout::identifier(text).is_ok()
}

/// The hub configuration this controller was explicitly given, if it asks for authority: root, channel id and the
/// state directory (outside the hub tree).
pub fn authority_configured(env_file: Option<&Path>, data_dir: &Path) -> Option<(PathBuf, String, PathBuf)> {
    let config = kordlet_hub::cli::HubConfig::load(Some(env_file?)).ok()?;
    let (true, Some(root), Some(channel)) = (config.authority, config.root, config.channel_id) else {
        return None;
    };
    let root = PathBuf::from(root);
    let state = config.state_dir.unwrap_or_else(|| data_dir.join("hub-index"));
    if state.starts_with(&root) {
        tracing::warn!("the hub state directory lies inside the hub tree; the controller does not hold the hub");
        return None;
    }
    Some((root, channel, state))
}

/// What the hub service shares with the API: the indexer's view and, when it holds the hub, the authority.
pub struct HubService {
    pub view: Arc<HubView>,
    pub authority: Option<Arc<HubAuthority>>,
}

/// How often the authority syncs with the share when nothing asks sooner.
pub const SYNC_EVERY: Duration = Duration::from_secs(30);
/// How long a burst of verbs is gathered before the share is synced.
pub const SYNC_GAP: Duration = Duration::from_secs(2);
/// How many times a verb is computed again when the records moved under it.
pub const VERB_TRIES: usize = 3;
/// How long the adoption window stays open after the first exclusive verb reaches the controller: longer than a
/// client's 20 s bound plus the share's cache, so a file-mode call started before the shim switched has landed (and
/// been adopted) before the controller hands out anything exclusive. Exclusive verbs answer exit 3 until then.
pub const ADOPTION_GRACE: Duration = Duration::from_secs(60);
/// How young a file-mode write in progress is (a `.mutation` lock on a task that is not finished, a claim folder
/// without its record, a lock folder without `owner.json`) for the window to stay open: older ones are leftovers of
/// interrupted clients (the live share keeps some from months ago) and are reported, never waited for.
pub const FLUX_AGE: Duration = Duration::from_secs(120);
/// The longest the final adoption may take, waiting for a share operation included; past it the verb answers
/// exit 3 and the window stays open.
pub const FINAL_BOUND: Duration = Duration::from_secs(10);
/// How often the adopted locks' leases are renewed while the window is open (they run a day).
pub const RENEW_EVERY: Duration = Duration::from_secs(3600);

/// What the last sync pass did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncReport {
    pub at_us: i64,
    pub imported: usize,
    pub mirrored: usize,
    pub conflicts: usize,
    pub unreadable: usize,
    /// What the adoption window did, while it is open.
    pub adoption: Option<AdoptionReport>,
    /// What the mirror pass did.
    pub mirror: Option<kordlet_hub::mirror::MirrorReport>,
    /// How long the mirror pass took.
    pub mirror_ms: u64,
    /// Why the pass stopped, naming no path.
    pub error: Option<String>,
    /// Whether it stopped because the share is unavailable (it did not answer, its channel marker cannot be read, or
    /// it went away during the pass).
    pub share_down: bool,
    /// Failed passes in a row, this one included (0 after a pass that completed).
    pub failures: u32,
    /// How long the authority waits before the next pass after a failure (verbs do not shorten it).
    pub retry_after: Option<Duration>,
}

/// How long the authority waits after the first failed pass in a row; each further failure doubles it, up to
/// [`SHARE_RETRY_MAX`]. Verbs keep being served from the journal meanwhile, and the next pass writes everything
/// they changed.
pub const SHARE_RETRY_FIRST: Duration = Duration::from_secs(5);
/// The longest wait between two passes while the share is down: how late the mirror can catch up after it returns.
pub const SHARE_RETRY_MAX: Duration = Duration::from_secs(120);

/// The wait after `failures` failed passes in a row (at least one).
pub fn share_retry(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    SHARE_RETRY_FIRST.saturating_mul(1 << doublings).min(SHARE_RETRY_MAX)
}

/// Whether a pass's error means the share is unavailable, as opposed to a fault of the controller's own.
pub fn share_is_down(error: &str) -> bool {
    error.starts_with("the share ") || error == "the tree is not the configured channel"
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What one adoption did: the records as they then were, and what it left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdoptionReport {
    /// Changes journaled (the ordinary imports included).
    pub applied: usize,
    pub tasks: usize,
    /// Active or blocked.
    pub active_tasks: usize,
    pub claims: usize,
    pub locks: usize,
    /// Locks the file backend calls stale: still held by their holder.
    pub stale_locks: usize,
    pub registrations: usize,
    /// Files and folders the mirror took over in this adoption.
    pub owned: usize,
    /// Exclusive state on the share the records do not hold (a lock whose Kordlet resource a run holds included).
    pub conflicts: usize,
    pub unreadable: usize,
    /// Files read from the share (the rest were unchanged since the last pass).
    pub reads: usize,
    /// How long reading the share, journaling and the mirror's take-over took.
    pub scan_ms: u64,
    pub journal_ms: u64,
    pub takeover_ms: u64,
    /// The conflicts, by path relative to the root.
    pub conflict_paths: Vec<String>,
    /// Every entry of `resources/` neither adopted nor held: `(folder, why)`.
    pub locks_left: Vec<(String, String)>,
    /// Tasks whose folder holds a `.mutation` lock (a full pass only).
    pub busy_tasks: Vec<String>,
    /// File-mode writes in progress younger than the authority's flux age: `(path, age in seconds)`. While there is
    /// one, the window does not close.
    pub in_flux: Vec<(String, u64)>,
}

impl AdoptionReport {
    /// The counts `hub.adoption_closed` keeps.
    pub fn counts(&self) -> AdoptionCounts {
        let n = |x: usize| u32::try_from(x).unwrap_or(u32::MAX);
        AdoptionCounts {
            tasks: n(self.tasks),
            active_tasks: n(self.active_tasks),
            claims: n(self.claims),
            locks: n(self.locks),
            registrations: n(self.registrations),
            conflicts: n(self.conflicts),
            unreadable: n(self.unreadable),
        }
    }
}

/// Whether the call is an exclusive verb (the first one served closes the adoption window).
pub fn is_exclusive(argv: &[String]) -> bool {
    kordlet_hub::verbs::parse(argv).is_ok_and(|v| EXCLUSIVE_VERBS.contains(&v.name()))
}

/// Whether a Kordlet lease other than the one this change keeps or replaces holds the lock's resource: such a lock
/// is not adopted (the lease would refuse it) and stays a conflict.
fn lease_blocks(view: &dyn View, records: &HubState, lock: &HubResourceLock) -> bool {
    let id = format!("hub.{}", kordlet_types::api::hub::lock_key(&lock.resource));
    let doc = view
        .entity(kordlet_domain::entities::resource::KIND, &id)
        .unwrap_or_default();
    let held = records.locks.iter().find(|r| r.resource == lock.resource);
    kordlet_domain::resource::leases_of(&doc)
        .into_iter()
        .filter(|l| l.state == "active" || l.state == "expired_unreleased")
        .any(|l| {
            let backed = match (l.holder.strip_prefix("external:"), held) {
                // The record's own lease: kept for the same holder, released first for a new one when active.
                (Some(agent), Some(r)) if r.agent == agent => agent == lock.agent || l.state == "active",
                _ => false,
            };
            !backed
        })
}

/// The controller holding the hub (stage H4).
pub struct HubAuthority {
    handle: crate::Handle,
    root: PathBuf,
    channel: String,
    state_dir: PathBuf,
    /// One verb or import at a time.
    lock: tokio::sync::Mutex<()>,
    /// One operation on the share at a time (they wait for one another; never taken before `lock`).
    share: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
    busy: Arc<std::sync::atomic::AtomicBool>,
    last: std::sync::Mutex<SyncReport>,
    /// The share's files as last read, so a pass reads only what changed.
    cache: Arc<std::sync::Mutex<FileCache>>,
    grace: Duration,
    flux_age: Duration,
    /// When the first exclusive verb reached the controller while the window was open (this process's clock).
    grace_started: std::sync::Mutex<Option<Instant>>,
    /// When the adopted leases were last renewed.
    renewed: std::sync::Mutex<Option<Instant>>,
    /// Failed sync passes in a row.
    failures: std::sync::Mutex<u32>,
}

/// Where the adoption window stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub open: bool,
    /// How long ago the grace period started, if it has.
    pub grace_elapsed: Option<Duration>,
    pub grace: Duration,
    pub flux_age: Duration,
}

/// The call as the records answer it: the caller's machine, root and host, and the share's own files as last read.
pub fn call_context(req: &VerbRequest, channel: Option<&serde_json::Value>) -> CallContext {
    CallContext {
        machine: req.machine.clone(),
        root: req.root.clone(),
        host: req.host.clone(),
        agents_md: channel
            .and_then(|c| c.get("agents_md"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        machines: channel
            .and_then(|c| c.get("machines"))
            .filter(|m| !m.is_null())
            .and_then(|m| kordlet_hub::fs::layout::parse(&m.to_string()).ok()),
    }
}

impl HubAuthority {
    /// An authority over the share at `root` (nothing runs until [`HubAuthority::run`]).
    pub fn new(handle: crate::Handle, root: PathBuf, channel: String, state_dir: PathBuf) -> HubAuthority {
        HubAuthority {
            handle,
            root,
            channel,
            state_dir,
            lock: tokio::sync::Mutex::new(()),
            share: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last: std::sync::Mutex::new(SyncReport::default()),
            cache: Arc::new(std::sync::Mutex::new(FileCache::default())),
            grace: ADOPTION_GRACE,
            flux_age: FLUX_AGE,
            grace_started: std::sync::Mutex::new(None),
            renewed: std::sync::Mutex::new(None),
            failures: std::sync::Mutex::new(0),
        }
    }

    /// The same authority with another grace period (tests and rehearsals).
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> HubAuthority {
        self.grace = grace;
        self
    }

    /// The same authority with another age under which a file-mode write counts as in progress.
    #[must_use]
    pub fn with_flux_age(mut self, age: Duration) -> HubAuthority {
        self.flux_age = age;
        self
    }

    /// Where the adoption window stands.
    pub fn window(&self) -> WindowState {
        WindowState {
            open: adoption_open(&*self.handle.live()),
            grace_elapsed: self.grace_started.lock().ok().and_then(|g| g.map(|s| s.elapsed())),
            grace: self.grace,
            flux_age: self.flux_age,
        }
    }

    /// What the last sync pass did.
    pub fn last_sync(&self) -> SyncReport {
        self.last.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// Serves one call: computed from the records, its changes journaled before the answer. `by` is the caller as
    /// authenticated (`worker:<name>` or `owner`).
    pub async fn verb(&self, req: VerbRequest, by: &str) -> VerbAnswer {
        let _one = self.lock.lock().await;
        // An exclusive verb while the window is open: the grace period starts (or goes on) and the verb answers
        // exit 3; once it is over, the share's exclusive state is adopted one last time and the window closes, or
        // the verb is not served.
        if is_exclusive(&req.argv) && adoption_open(&*self.handle.live()) {
            let elapsed = match self.grace_started.lock() {
                Ok(mut g) => g.get_or_insert_with(Instant::now).elapsed(),
                Err(_) => Duration::ZERO,
            };
            if elapsed < self.grace {
                self.wake.notify_one();
                return kordlet_hub::cli::unavailable().into();
            }
            let agents = kordlet_hub::verbs::parse(&req.argv)
                .ok()
                .and_then(|v| v.agent().map(str::to_string))
                .into_iter()
                .collect();
            match self.close_adoption(agents).await {
                Ok(report) => tracing::info!(?report, "the hub adoption window closed"),
                Err(e) => {
                    tracing::warn!(error = %e, "the hub adoption window did not close; the verb is not served");
                    return kordlet_hub::cli::unavailable().into();
                }
            }
        }
        for _ in 0..VERB_TRIES {
            let live = self.handle.live();
            let view: &dyn View = &*live;
            let (state, rev) = (hub_state(view), revision(view));
            let call = call_context(&req, view.entity(KIND, CHANNEL).as_ref());
            drop(live);
            let served = serve(&state, call.clone(), &req.argv, &mut SystemSource);
            if served.changes.is_empty() {
                return served.answer;
            }
            let locked = served.changes.iter().find_map(|c| match c {
                HubRecordChange::Lock(l) => Some(l.resource.clone()),
                _ => None,
            });
            let refreshed: Vec<HubRecordChange> = served
                .changes
                .iter()
                .filter(|c| matches!(c, HubRecordChange::Registration(_)))
                .cloned()
                .collect();
            let apply = Apply {
                base_rev: rev,
                verb: served.verb.clone(),
                machine: call.machine.clone(),
                agent: served.agent.clone(),
                changes: served.changes,
                by: by.to_string(),
            };
            let sub = Submission::new(Command::Hub(Cmd::Apply(Box::new(apply))), Actor::new("system"));
            match self.handle.submit_detailed(sub).await {
                Ok(_) => {
                    self.wake.notify_one();
                    return served.answer;
                }
                Err(SubmitError::Rejected(Rejection::Conflict(t))) if t == STALE_REVISION => continue,
                Err(SubmitError::Rejected(Rejection::Conflict(t))) if t.starts_with(LOCK_HELD) => {
                    let resource = locked.unwrap_or_default();
                    let (holder, stale) = lease_holder(&*self.handle.live(), &resource);
                    // The lock is refused; the caller's refreshed registration is kept, as for any failed verb.
                    let refresh = Apply {
                        base_rev: rev,
                        verb: served.verb.clone(),
                        machine: call.machine.clone(),
                        agent: served.agent.clone(),
                        changes: refreshed,
                        by: by.to_string(),
                    };
                    if !refresh.changes.is_empty() {
                        let sub = Submission::new(Command::Hub(Cmd::Apply(Box::new(refresh))), Actor::new("system"));
                        let _ = self.handle.submit(sub).await;
                    }
                    return lease_holds(&call, &resource, &served.verb, &holder, stale);
                }
                // A failure after the commit is reported as internal: the verb may have been recorded, so the answer
                // is the channel's "unavailable", never "nothing done" (the shim would run it again).
                Err(SubmitError::Internal) => {
                    self.wake.notify_one();
                    return kordlet_hub::cli::unavailable().into();
                }
                // Refused before anything was written.
                Err(_) => break,
            }
        }
        kordlet_hub::cli::nothing_done("The controller could not record the verb").into()
    }

    /// Runs `f` on a blocking thread under the pass bound; `None` when it did not answer in time, or when an
    /// earlier operation on the share has still not returned (the share is never worked on twice at once).
    async fn bounded<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        self.bounded_for(PASS_BOUND, f).await
    }

    /// [`HubAuthority::bounded`] under `bound`, the wait for an earlier share operation included.
    async fn bounded_for<T: Send + 'static>(
        &self,
        bound: Duration,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        use std::sync::atomic::Ordering;
        let deadline = tokio::time::Instant::now() + bound;
        let _share = tokio::time::timeout_at(deadline, self.share.lock()).await.ok()?;
        if self.busy.swap(true, Ordering::SeqCst) {
            return None;
        }
        // Cleared when the work ends, even by a panic.
        struct Done(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let done = Done(self.busy.clone());
        let task = tokio::task::spawn_blocking(move || {
            let _done = done;
            f()
        });
        tokio::time::timeout_at(deadline, task).await.ok()?.ok()
    }

    /// Adopts the share's exclusive state as it is and hands the mirror what the records then hold. `verb_lock_held`
    /// when the caller already holds the verb lock (the final adoption).
    async fn adopt_step(&self, scope: Scope, verb_lock_held: bool) -> Result<AdoptionReport, String> {
        let bound = if verb_lock_held { FINAL_BOUND } else { PASS_BOUND };
        let deadline = Instant::now() + bound;
        let left = move || deadline.saturating_duration_since(Instant::now());
        for _ in 0..VERB_TRIES {
            let started = Instant::now();
            let (state, rev) = {
                let live = self.handle.live();
                (hub_state(&*live), revision(&*live))
            };
            let (root, channel, state_dir, known, cache, scope) = (
                self.root.clone(),
                self.channel.clone(),
                self.state_dir.clone(),
                state.clone(),
                self.cache.clone(),
                scope.clone(),
            );
            let scanned = self
                .bounded_for(left(), move || {
                    let (_, written) = kordlet_hub::mirror::written(&state_dir, &channel)?;
                    let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let before = cache.reads;
                    let a =
                        kordlet_hub::reverse_sync::adopt_cached(&root, &channel, &known, &written, &scope, &mut cache)?;
                    Ok::<_, HubError>((a, cache.reads - before))
                })
                .await;
            let (adoption, reads) = match scanned {
                None => return Err("the share did not answer".into()),
                Some(Err(e)) => return Err(reason(&e)),
                Some(Ok(a)) => a,
            };
            let scan_ms = ms(started);
            let mut changes = adoption.all_changes(&state);
            let mut locks_left = adoption.locks_left.clone();
            changes.retain(|c| match c {
                HubRecordChange::Lock(l) if lease_blocks(&*self.handle.live(), &state, l) => {
                    locks_left.push((resource_dir(&l.resource), "a Kordlet run holds its resource".into()));
                    false
                }
                _ => true,
            });
            let blocked = locks_left.len() - adoption.locks_left.len();
            let applied = changes.len();
            let journal_started = Instant::now();
            // With nothing to adopt, an adoption is still journaled now and then to renew the adopted leases.
            let renew = !verb_lock_held
                && self
                    .renewed
                    .lock()
                    .map(|r| r.is_none_or(|at| at.elapsed() >= RENEW_EVERY))
                    .unwrap_or(false);
            if !changes.is_empty() || renew {
                let apply = Apply {
                    base_rev: rev,
                    verb: ADOPT_VERB.into(),
                    machine: "share".into(),
                    agent: None,
                    changes,
                    by: "system".into(),
                };
                let sub = Submission::new(Command::Hub(Cmd::Apply(Box::new(apply))), Actor::new("system"));
                let result = if verb_lock_held {
                    self.handle.submit_detailed(sub).await
                } else {
                    let _one = self.lock.lock().await;
                    self.handle.submit_detailed(sub).await
                };
                match result {
                    Ok(_) => {
                        if let Ok(mut r) = self.renewed.lock() {
                            *r = Some(Instant::now());
                        }
                    }
                    Err(SubmitError::Rejected(Rejection::Conflict(t))) if t == STALE_REVISION => continue,
                    Err(SubmitError::Rejected(r)) => return Err(format!("the adoption was refused: {r:?}")),
                    Err(_) => return Err("the adoption could not be recorded".into()),
                }
            }
            let journal_ms = ms(journal_started);
            // The mirror takes over exactly what the records now hold.
            let takeover_started = Instant::now();
            let records = hub_state(&*self.handle.live());
            let owned = adoption.owned(&records);
            let (channel, state_dir) = (self.channel.clone(), self.state_dir.clone());
            let owned_new = if owned.is_empty() {
                0
            } else {
                match self
                    .bounded_for(left(), move || kordlet_hub::mirror::adopt(&state_dir, &channel, &owned))
                    .await
                {
                    None => return Err("the share did not answer".into()),
                    Some(Err(e)) => return Err(reason(&e)),
                    Some(Ok(n)) => n,
                }
            };
            let mut conflict_paths = adoption.imports.conflicts.clone();
            conflict_paths.extend(
                locks_left
                    .iter()
                    .skip(adoption.locks_left.len())
                    .map(|(folder, _)| format!("resources/{folder}")),
            );
            return Ok(AdoptionReport {
                applied,
                tasks: records.tasks.len(),
                active_tasks: records
                    .tasks
                    .iter()
                    .filter(|t| t.status == "active" || t.status == "blocked")
                    .count(),
                claims: records.tasks.iter().filter(|t| t.claim.is_some()).count(),
                locks: records.locks.len(),
                stale_locks: kordlet_hub::reverse_sync::stale_locks(&records, now_us()),
                registrations: records.registrations.len(),
                owned: owned_new,
                conflicts: adoption.imports.conflicts.len() + blocked,
                unreadable: adoption.imports.unreadable.len(),
                reads,
                scan_ms,
                journal_ms,
                takeover_ms: ms(takeover_started),
                conflict_paths,
                locks_left,
                busy_tasks: adoption.busy_tasks,
                in_flux: adoption
                    .in_flux
                    .into_iter()
                    .filter(|(_, age)| Duration::from_secs(*age) < self.flux_age)
                    .collect(),
            });
        }
        Err("the hub kept changing during the adoption".into())
    }

    /// The final adoption, then the window closed (the caller holds the verb lock). Only what can hold exclusive
    /// state is read again, and the caller's registration.
    async fn close_adoption(&self, agents: Vec<String>) -> Result<AdoptionReport, String> {
        let report = self.adopt_step(Scope::Exclusive { agents }, true).await?;
        if !report.in_flux.is_empty() {
            let paths: Vec<&str> = report.in_flux.iter().map(|(p, _)| p.as_str()).collect();
            return Err(format!(
                "a file-mode write is still in progress ({} of them, e.g. {})",
                paths.len(),
                paths[0]
            ));
        }
        let sub = Submission::new(
            Command::Hub(Cmd::CloseAdoption(Box::new(report.counts()))),
            Actor::new("system"),
        );
        self.handle
            .submit(sub)
            .await
            .map_err(|_| "the adoption window could not be closed".to_string())?;
        Ok(report)
    }

    /// One sync pass: the share's own files, then legacy writes imported, then the records mirrored. A failed pass
    /// counts towards the wait before the next one ([`share_retry`]); while the share is down its unavailability is
    /// journaled (`hub.unavailable`, at the first failure and then at each doubling of the count) and its return
    /// once (`hub.available`).
    pub async fn sync_once(&self) -> SyncReport {
        let mut report = SyncReport {
            at_us: now_us(),
            ..SyncReport::default()
        };
        let _ = self.pass(&mut report).await;
        self.outcome(&mut report).await;
        report
    }

    async fn outcome(&self, report: &mut SyncReport) {
        let (before, failures) = match self.failures.lock() {
            Ok(mut f) => {
                let before = *f;
                *f = if report.error.is_some() {
                    before.saturating_add(1)
                } else {
                    0
                };
                (before, *f)
            }
            Err(_) => return,
        };
        report.failures = failures;
        let cmd = match &report.error {
            None if before > 0 => Some(Cmd::Available { at_us: now_us() }),
            None => None,
            Some(error) => {
                let wait = share_retry(failures);
                report.retry_after = Some(wait);
                report.share_down = share_is_down(error);
                (report.share_down && failures.is_power_of_two()).then(|| Cmd::Unavailable {
                    reason: error.clone(),
                    failures,
                    next_at_us: now_us().saturating_add(i64::try_from(wait.as_micros()).unwrap_or(i64::MAX)),
                })
            }
        };
        if let Some(cmd) = cmd {
            let _ = self
                .handle
                .submit(Submission::new(Command::Hub(cmd), Actor::new("system")))
                .await;
        }
    }

    async fn pass(&self, report: &mut SyncReport) -> Option<()> {
        let fail = |report: &mut SyncReport, why: &str| {
            report.error = Some(why.to_string());
        };
        let (root, channel) = (self.root.clone(), self.channel.clone());
        let files = self
            .bounded(move || {
                // Only from the configured channel, and only what reads cleanly: a share that is down or a file
                // half written never replaces the copy the verbs answer from. A marker that cannot be read at all is
                // the share being unavailable (unmounted, gone, unreadable); one that reads but names another channel
                // is the wrong tree.
                let Ok(text) = std::fs::read_to_string(root.join("channel.json")) else {
                    return Err(true);
                };
                let marker = serde_json::from_str::<serde_json::Value>(&text).ok();
                if marker
                    .as_ref()
                    .and_then(|m| m.get("channel_id"))
                    .and_then(serde_json::Value::as_str)
                    != Some(channel.as_str())
                {
                    return Err(false);
                }
                let agents_md = std::fs::read_to_string(root.join("AGENTS.md")).ok();
                let machines = std::fs::read_to_string(root.join("machines.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
                Ok((agents_md, machines))
            })
            .await;
        let Some(files) = files else {
            fail(report, "the share did not answer");
            return None;
        };
        let (agents_md, machines) = match files {
            Ok(files) => files,
            Err(true) => {
                fail(report, "the share is unavailable");
                return None;
            }
            Err(false) => {
                fail(report, "the tree is not the configured channel");
                return Some(());
            }
        };
        let held = self.handle.live().entity(KIND, CHANNEL).unwrap_or_default();
        let agents_md = agents_md.or_else(|| held.get("agents_md").and_then(|v| v.as_str()).map(str::to_string));
        let machines = machines.or_else(|| held.get("machines").filter(|v| !v.is_null()).cloned());
        let channel_files = Cmd::Channel { agents_md, machines };
        let _ = self
            .handle
            .submit(Submission::new(Command::Hub(channel_files), Actor::new("system")))
            .await;

        // The adoption window: the share's exclusive state taken as it is (the ordinary imports with it).
        if adoption_open(&*self.handle.live()) {
            match self.adopt_step(Scope::Full, false).await {
                Ok(a) => {
                    report.imported = a.applied;
                    report.conflicts = a.conflicts;
                    report.unreadable = a.unreadable;
                    report.adoption = Some(a);
                }
                Err(e) => {
                    let down = e == "the share did not answer";
                    fail(report, &e);
                    return if down { None } else { Some(()) };
                }
            }
        } else if !self.import(report).await? {
            return Some(());
        }
        self.mirror_pass(report).await
    }

    /// Reverse sync after the adoption window: legacy writes the records do not hold. `None` when the share did not
    /// answer, `Some(false)` when the pass stops here.
    async fn import(&self, report: &mut SyncReport) -> Option<bool> {
        let fail = |report: &mut SyncReport, why: &str| {
            report.error = Some(why.to_string());
        };
        let (state, rev) = {
            let live = self.handle.live();
            (hub_state(&*live), revision(&*live))
        };
        let (root, channel, state_dir, known, cache) = (
            self.root.clone(),
            self.channel.clone(),
            self.state_dir.clone(),
            state.clone(),
            self.cache.clone(),
        );
        let scanned = self
            .bounded(move || {
                let (_, written) = kordlet_hub::mirror::written(&state_dir, &channel)?;
                let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                kordlet_hub::reverse_sync::scan_cached(&root, &channel, &known, &written, &mut cache)
            })
            .await;
        let imports = match scanned {
            None => {
                fail(report, "the share did not answer");
                return None;
            }
            Some(Err(e)) => {
                fail(report, &reason(&e));
                return Some(false);
            }
            Some(Ok(i)) => i,
        };
        report.conflicts = imports.conflicts.len();
        report.unreadable = imports.unreadable.len();
        let changes = imported_changes(&state, &imports);
        if !changes.is_empty() {
            let _one = self.lock.lock().await;
            report.imported = changes.len();
            let apply = Apply {
                base_rev: rev,
                verb: "import".into(),
                machine: "share".into(),
                agent: None,
                changes,
                by: "system".into(),
            };
            let sub = Submission::new(Command::Hub(Cmd::Apply(Box::new(apply))), Actor::new("system"));
            if self.handle.submit(sub).await.is_err() {
                // A verb landed in between, or the lease refused: the next pass scans again.
                report.imported = 0;
            }
        }
        Some(true)
    }

    /// The mirror: the records as they are now, written behind.
    async fn mirror_pass(&self, report: &mut SyncReport) -> Option<()> {
        let fail = |report: &mut SyncReport, why: &str| {
            report.error = Some(why.to_string());
        };
        let (state, rev, adopting) = {
            let live = self.handle.live();
            (hub_state(&*live), revision(&*live), adoption_open(&*live))
        };
        let (root, channel, state_dir, cache) = (
            self.root.clone(),
            self.channel.clone(),
            self.state_dir.clone(),
            self.cache.clone(),
        );
        let started = Instant::now();
        let mirrored = self
            .bounded(move || {
                let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                kordlet_hub::mirror::mirror_with(&root, &channel, &state, rev, &state_dir, &mut cache, adopting)
            })
            .await;
        report.mirror_ms = ms(started);
        match mirrored {
            None => {
                fail(report, "the share did not answer");
                None
            }
            Some(Err(e)) => {
                fail(report, &reason(&e));
                Some(())
            }
            Some(Ok(m)) => {
                report.mirrored = m.written + m.removed;
                report.conflicts += m.conflicts.len() + m.busy.len();
                report.mirror = Some(m);
                Some(())
            }
        }
    }

    /// Syncs after each change (gathered for [`SYNC_GAP`]) and every [`SYNC_EVERY`]; after a failed pass, not before
    /// its [`share_retry`] wait (changes made meanwhile are all in the next pass).
    pub async fn run(self: Arc<Self>) {
        loop {
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(SYNC_EVERY) => {}
            }
            tokio::time::sleep(SYNC_GAP).await;
            let report = self.sync_once().await;
            if let Some(e) = &report.error {
                if report.failures.is_power_of_two() {
                    tracing::warn!(error = %e, failures = report.failures, "the hub sync pass did not complete");
                } else {
                    tracing::debug!(error = %e, failures = report.failures, "the hub sync pass did not complete");
                }
            } else if report.failures == 0 && self.last_sync().failures > 0 {
                tracing::info!("the hub share answers again; the mirror caught up");
            }
            let wait = report.retry_after;
            if let Ok(mut last) = self.last.lock() {
                *last = report;
            }
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Who holds the Kordlet resource of a hub lock: the hub agent of an `external:` lease, else `kordlet`; and whether
/// that lease is past its time (only the owner releases it then).
pub fn lease_holder(view: &dyn View, resource: &str) -> (String, bool) {
    let id = format!("hub.{}", kordlet_types::api::hub::lock_key(resource));
    let doc = view
        .entity(kordlet_domain::entities::resource::KIND, &id)
        .unwrap_or_default();
    let held = kordlet_domain::resource::leases_of(&doc)
        .into_iter()
        .find(|l| l.state == "active" || l.state == "expired_unreleased");
    match held {
        Some(l) => {
            let holder = l.holder.strip_prefix("external:").unwrap_or("kordlet").to_string();
            (holder, l.state != "active")
        }
        None => ("kordlet".into(), false),
    }
}

fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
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
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let env_file = std::env::var_os("KORDLET_HUB_CONFIG").map(PathBuf::from);
    let data_dir = deps.handle.journal().dir();
    let index = configured(env_file.as_deref(), data_dir);
    let authority = authority_configured(env_file.as_deref(), data_dir)
        .map(|(root, channel, state)| Arc::new(HubAuthority::new(deps.handle.clone(), root, channel, state)));
    if index.is_none() && authority.is_none() {
        return None;
    }
    let view = Arc::new(HubView::default());
    let indexing = match index {
        Some((root, channel, state_dir)) => Some(index_loop(deps, view.clone(), root, channel, state_dir)?),
        None => None,
    };
    let syncing = authority.clone();
    let task = tokio::spawn(async move {
        let index = async {
            if let Some(f) = indexing {
                f.await;
            }
        };
        let sync = async {
            if let Some(a) = syncing {
                a.run().await;
            }
        };
        tokio::join!(index, sync);
    });
    let state: Arc<dyn Any + Send + Sync> = Arc::new(HubService { view, authority });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

/// The indexer: one scan thread for the life of the service and the loop that drives it.
fn index_loop(
    deps: &crate::ServiceDeps,
    view: Arc<HubView>,
    root: PathBuf,
    channel: String,
    state_dir: PathBuf,
) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
    // One scan thread for the life of the service: a hung share holds one thread, never one per pass.
    let (start_tx, start_rx) = std::sync::mpsc::channel::<i64>();
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<Result<HubSnapshot, HubError>>();
    std::thread::Builder::new()
        .name("kordlet-hub-index".into())
        .spawn(move || {
            let mut index = Index::open(&root, Some(&state_dir));
            while let Ok(wall_now) = start_rx.recv() {
                let deadline = Instant::now() + PASS_BOUND;
                if done_tx
                    .send(scan(&root, &channel, &mut index, wall_now, Some(deadline)))
                    .is_err()
                {
                    break;
                }
            }
        })
        .ok()?;
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    Some(async move {
        let mut driver = Driver::default();
        let mono = || i64::try_from(clock.continuous_us()).unwrap_or(i64::MAX);
        loop {
            let mut ticks = Vec::new();
            if driver.start(mono()) && start_tx.send(clock.now().0).is_err() {
                return;
            }
            while let Ok(outcome) = done_rx.try_recv() {
                ticks.extend(driver.finish(mono(), outcome));
            }
            ticks.extend(driver.check_hung(mono()));
            for tick in ticks {
                for cmd in apply(&view, tick) {
                    let _ = handle
                        .submit(Submission::new(Command::Hub(cmd), Actor::new("system")))
                        .await;
                }
            }
            tokio::time::sleep(POLL).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use kordlet_types::api::hub::{HubLock, Participant, StaleReport};

    use super::*;

    fn snapshot(at: i64) -> HubSnapshot {
        HubSnapshot {
            scanned_at_us: at,
            agents: vec![Participant {
                id: "a1".into(),
                machine: "m1".into(),
                tool: "codex".into(),
                tool_raw: "codex".into(),
                project: String::new(),
                thread: String::new(),
                status: "active".into(),
                heartbeat_at: None,
                heartbeat_age_s: Some(5),
                present: true,
                account: None,
            }],
            report: StaleReport {
                stale_locks: vec![HubLock {
                    kind: "resource".into(),
                    name: "p:c".into(),
                    holder: Some("a9".into()),
                    since: None,
                    age_s: Some(90_000),
                    stale: true,
                }],
                ..StaleReport::default()
            },
            ..HubSnapshot::default()
        }
    }

    const S: i64 = 1_000_000;

    #[test]
    fn the_view_serves_the_last_snapshot_through_an_outage() {
        let view = HubView::default();
        let cmds = apply(&view, Tick::Indexed(Box::new(snapshot(1))));
        assert!(matches!(cmds.as_slice(), [Cmd::Indexed(s)] if s.present == 1 && s.stale_locks == 1));
        let cmds = apply(
            &view,
            Tick::Unavailable {
                error: "the share did not answer".into(),
                failures: 1,
                retry_at_us: 30,
            },
        );
        assert!(matches!(cmds.as_slice(), [Cmd::Unavailable { failures: 1, .. }]));
        let status = view.status();
        assert!(!status.available);
        assert_eq!(
            status.snapshot.as_ref().map(|s| s.scanned_at_us),
            Some(1),
            "the last snapshot stays served"
        );
        assert!(matches!(
            apply(&view, Tick::Indexed(Box::new(snapshot(40)))).as_slice(),
            [Cmd::Indexed(_)]
        ));
        assert!(view.status().available);
        assert!(apply(&view, Tick::Waiting { until_us: 99 }).is_empty());
    }

    #[test]
    fn a_hung_pass_is_reported_once_never_overlapped_and_its_late_answer_still_taken() {
        let mut d = Driver::default();
        assert!(d.start(0));
        assert!(!d.start(10 * S), "never two passes at once");
        assert!(d.check_hung(60 * S).is_none());
        assert!(matches!(
            d.check_hung(121 * S),
            Some(Tick::Unavailable { failures: 1, .. })
        ));
        assert!(d.check_hung(500 * S).is_none(), "reported once");
        assert!(!d.start(10_000 * S), "still awaited: no second thread");
        // The share answers late: taken, and the indexer is healthy again.
        assert!(matches!(d.finish(10_001 * S, Ok(snapshot(1))), Some(Tick::Indexed(_))));
        assert_eq!(d.indexer.failures, 0);
        // A slow failure counts its backoff from when it ended, not from when it started.
        assert!(d.start(10_002 * S));
        let Some(Tick::Unavailable { retry_at_us, .. }) = d.finish(10_100 * S, Err(HubError::value("no"))) else {
            panic!("a failure")
        };
        assert_eq!(retry_at_us, 10_100 * S + Indexer::backoff(1));
    }

    #[test]
    fn only_an_explicit_configuration_that_asks_for_it_starts_the_service_and_reasons_name_no_path() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let file = tmp.path().join("hub.toml");
        assert!(configured(None, &data).is_none(), "no explicit file, no indexing");
        std::fs::write(&file, "root = \"/srv/hub\"\nchannel_id = \"example-v1\"\n").unwrap();
        assert!(configured(Some(&file), &data).is_none(), "not asked for");
        std::fs::write(
            &file,
            "root = \"/srv/hub\"\nchannel_id = \"example-v1\"\nindex = true\n",
        )
        .unwrap();
        let (root, channel, state) = configured(Some(&file), &data).unwrap();
        assert_eq!((root, channel.as_str()), (PathBuf::from("/srv/hub"), "example-v1"));
        assert_eq!(state, data.join("hub-index"));
        std::fs::write(
            &file,
            "root = \"/srv/hub\"\nchannel_id = \"x\"\nindex = true\nstate_dir = \"/srv/hub/idx\"\n",
        )
        .unwrap();
        assert!(
            configured(Some(&file), &data).is_none(),
            "the index never lives inside the hub tree"
        );
        assert!(
            authority_configured(Some(&file), &data).is_none(),
            "indexing is not authority"
        );
        std::fs::write(
            &file,
            "root = \"/srv/hub\"\nchannel_id = \"example-v1\"\nauthority = true\n",
        )
        .unwrap();
        let (root, _, state) = authority_configured(Some(&file), &data).unwrap();
        assert_eq!((root, state), (PathBuf::from("/srv/hub"), data.join("hub-index")));
        assert!(authority_configured(None, &data).is_none(), "only an explicit file");
        let os = HubError::Os {
            errno: 5,
            strerror: "Input/output error".into(),
            path: "/srv/hub/registry".into(),
        };
        assert!(!reason(&os).contains("/srv"), "{}", reason(&os));
    }

    #[test]
    fn a_share_that_is_down_is_tried_again_less_and_less_often_up_to_two_minutes() {
        let waits: Vec<u64> = (1..=8).map(|n| share_retry(n).as_secs()).collect();
        assert_eq!(waits, vec![5, 10, 20, 40, 80, 120, 120, 120]);
        assert_eq!(share_retry(u32::MAX), SHARE_RETRY_MAX);
        for down in [
            "the share is unavailable",
            "the share did not answer",
            "the share did not answer: No such file or directory (os error 2)",
            "the tree is not the configured channel",
        ] {
            assert!(share_is_down(down), "{down}");
        }
        assert!(!share_is_down("the hub kept changing during the adoption"));
        assert!(!share_is_down("the adoption could not be recorded"));
        let missing = HubError::value(kordlet_hub::backend::NOT_THE_CHANNEL);
        assert!(share_is_down(&reason(&missing)), "a share that went away mid-pass");
    }
}
