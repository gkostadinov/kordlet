//! The hub service: the read-only indexer of the hub share for mission control (`BUILD_PLAN` P9-02, stage H0).
//!
//! When this machine's hub configuration asks for it (`index = true`) and names a root and the channel id
//! (`kordlet_hub::cli::HubConfig`, the same file `kordlet hub` reads), the service runs a pass of `kordlet_hub::participants::scan` every minute on a blocking
//! thread, bounded so a hung share cannot stall it, and keeps the snapshot in a [`HubView`] that the API serves. The
//! read index lives in the controller's own data directory unless the configuration names another. While the share
//! does not answer, the indexer backs off to at most 15 minutes and the last snapshot stays served.
//!
//! The journal gets only what changed (`hub.indexed` when a count moves, `hub.unavailable`/`hub.available` when the
//! share stops or starts answering), submitted as `system`. Nothing is written to the share, nothing is released or
//! removed, and no registration is touched.

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::command::hub::Cmd;
use kordlet_domain::engine::{Actor, Command, Submission};
use kordlet_hub::fs::index::Index;
use kordlet_hub::participants::{Indexer, Tick, scan};
use kordlet_types::api::hub::{HubSnapshot, HubStatus, HubView};
use kordlet_types::events::hub::IndexSummary;

/// The service's name (`Handle::service_state`).
pub const SERVICE: &str = "hub";
/// How often the service looks whether a pass is due.
pub const PASS_EVERY: Duration = Duration::from_secs(60);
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

/// Applies a tick to the served view and answers the commands to journal (none when nothing is due).
pub fn apply(view: &HubView, tick: Tick) -> Vec<Cmd> {
    let Ok(mut status) = view.0.write() else {
        return Vec::new();
    };
    match tick {
        Tick::Waiting { .. } => Vec::new(),
        Tick::Indexed(snap) => {
            let mut cmds = Vec::new();
            if !status.available && status.failures > 0 {
                cmds.push(Cmd::Available {
                    at_us: snap.scanned_at_us,
                });
            }
            cmds.push(Cmd::Indexed(Box::new(summary(&snap))));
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
            let reason: String = error.chars().take(kordlet_domain::command::hub::REASON_MAX).collect();
            status.last_error = Some(reason.clone());
            vec![Cmd::Unavailable {
                reason: if reason.trim().is_empty() {
                    "the share did not answer".into()
                } else {
                    reason
                },
                failures,
                next_at_us: retry_at_us,
            }]
        }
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

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let config = kordlet_hub::cli::HubConfig::load(kordlet_hub::cli::HubConfig::locate().as_deref()).ok()?;
    let (true, Some(root), Some(channel)) = (config.index, config.root.clone(), config.channel_id.clone()) else {
        return None;
    };
    let root = PathBuf::from(root);
    let state_dir = config
        .state_dir
        .clone()
        .unwrap_or_else(|| deps.handle.journal().dir().join("hub-index"));
    let view = Arc::new(HubView::default());
    let shared = view.clone();
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        let mut indexer = Indexer::default();
        let mut index = Some(Index::open(&root, Some(&state_dir)));
        loop {
            let now = clock.now().0;
            if indexer.due(now) {
                let (root, channel) = (root.clone(), channel.clone());
                let mut ix = index.take().unwrap_or_else(|| Index::open(&root, Some(&state_dir)));
                let pass = tokio::task::spawn_blocking(move || {
                    let outcome = scan(&root, &channel, &mut ix, now);
                    (outcome, ix)
                });
                let outcome = match tokio::time::timeout(PASS_BOUND, pass).await {
                    Ok(Ok((outcome, ix))) => {
                        index = Some(ix);
                        outcome
                    }
                    Ok(Err(_)) => Err(kordlet_hub::fs::layout::HubError::value("the pass stopped")),
                    Err(_) => Err(kordlet_hub::fs::layout::HubError::value(
                        "the share did not answer within the bound",
                    )),
                };
                for cmd in apply(&view, indexer.record(now, outcome)) {
                    let _ = handle
                        .submit(Submission::new(Command::Hub(cmd), Actor::new("system")))
                        .await;
                }
            }
            tokio::time::sleep(PASS_EVERY).await;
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

    #[test]
    fn the_view_serves_the_last_snapshot_through_an_outage_and_journals_only_transitions() {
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
        let cmds = apply(&view, Tick::Indexed(Box::new(snapshot(40))));
        assert!(matches!(
            cmds.as_slice(),
            [Cmd::Available { at_us: 40 }, Cmd::Indexed(_)]
        ));
        assert!(view.status().available);
        assert!(apply(&view, Tick::Waiting { until_us: 99 }).is_empty());
    }
}
