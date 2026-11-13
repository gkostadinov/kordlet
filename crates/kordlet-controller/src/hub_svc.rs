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

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kordlet_domain::command::hub::Cmd;
use kordlet_domain::engine::{Actor, Command, Submission};
use kordlet_hub::fs::index::Index;
use kordlet_hub::fs::layout::HubError;
use kordlet_hub::participants::{Indexer, Tick, scan};
use kordlet_types::api::hub::{HubSnapshot, HubStatus, HubView};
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
    let (root, channel, state_dir) = configured(env_file.as_deref(), deps.handle.journal().dir())?;
    let view = Arc::new(HubView::default());
    let shared = view.clone();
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
    let task = tokio::spawn(async move {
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
    });
    let state: Arc<dyn Any + Send + Sync> = shared;
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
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
        let os = HubError::Os {
            errno: 5,
            strerror: "Input/output error".into(),
            path: "/srv/hub/registry".into(),
        };
        assert!(!reason(&os).contains("/srv"), "{}", reason(&os));
    }
}
