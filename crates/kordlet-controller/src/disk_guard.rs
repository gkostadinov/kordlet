//! The disk guard: a full disk is a degraded mode, not an outage (`ARCHITECTURE.md` 4.9).
//!
//! Before a command that starts new work is queued, the guard asks for free space on the data directory. Under the
//! floor (1 GiB by default) such commands are refused with the numbers; everything else (heartbeats, completions,
//! operator actions) still goes in, and is submitted so that the journal's own pre-commit floor check lets it
//! through as well.
//!
//! When SQLite reports a full disk the journal deletes its reserve file. The guard then journals
//! `system.degraded{disk_full}` (on the space the reserve freed) and the controller goes read-only: every command is
//! refused with the cause while reads, streams and status answers keep working, and `LiveState::degraded` carries
//! the state for the sentinel heartbeat. A periodic check notices when space returns: it restores the reserve,
//! journals the end of the mode and accepts commands again, by itself. The same happens when another database of
//! the data directory (`transcript.db`) reported the full disk.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kordlet_domain::Command;
use kordlet_domain::command::{brainstorm, card, operator, project, run, worker};
use kordlet_types::events::system::{Degraded, SystemEvent};
use kordlet_types::{Event, NewEvent};
use serde_json::{Map, Value};

use crate::startup::Core;
use crate::writer_loop::SubmitError;

/// Answers free bytes on the filesystem that holds a path.
pub type FreeBytes = fn(&Path) -> std::io::Result<u64>;

/// The mode name journaled in `system.degraded`.
pub const DISK_FULL: &str = "disk_full";

/// Whether a command starts new work: submitting a run, creating or restoring a card, a brainstorm that will
/// queue work, a claim, a retry, repair or restart of a step (RESTART-STEP-01), a move of a step or an applied task
/// change, which may restart a step or plan again (CHAT-PROPOSALS-01), a new project. These are refused below the
/// free-space floor.
pub fn starts_new_work(cmd: &Command) -> bool {
    match cmd {
        Command::Run(c) => matches!(c, run::Cmd::Submit { .. }),
        Command::Card(c) => matches!(c, card::Cmd::Create { .. } | card::Cmd::Restore { .. }),
        Command::Brainstorm(c) => matches!(
            c,
            brainstorm::Cmd::Create { .. } | brainstorm::Cmd::Commit { .. } | brainstorm::Cmd::Retry { .. }
        ),
        Command::Worker(c) => matches!(c, worker::Cmd::Claim { .. }),
        Command::Operator(c) => matches!(
            c,
            operator::Cmd::Retry { .. }
                | operator::Cmd::Repair { .. }
                | operator::Cmd::RestartStep { .. }
                | operator::Cmd::MoveStep { .. }
                | operator::Cmd::ApplyProposal { .. }
        ),
        Command::Project(c) => matches!(c, project::Cmd::Create { .. } | project::Cmd::Import { .. }),
        _ => false,
    }
}

/// The guard's state.
pub struct DiskGuard {
    dir: PathBuf,
    floor: u64,
    probe: FreeBytes,
    read_only: AtomicBool,
}

impl DiskGuard {
    /// A guard of `dir` with a floor and a free-space probe.
    pub fn new(dir: PathBuf, floor: u64, probe: FreeBytes) -> DiskGuard {
        DiskGuard {
            dir,
            floor,
            probe,
            read_only: AtomicBool::new(false),
        }
    }

    /// Free bytes now, or `None` when the probe failed.
    pub fn free(&self) -> Option<u64> {
        match (self.probe)(&self.dir) {
            Ok(free) => Some(free),
            Err(e) => {
                tracing::warn!(error = %e, "could not read free space on the data directory");
                None
            }
        }
    }

    /// The floor in bytes.
    pub fn floor(&self) -> u64 {
        self.floor
    }

    /// Whether the controller is read-only because the disk ran full.
    pub fn read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    /// Whether a command may be queued now.
    pub fn admit(&self, cmd: &Command) -> Result<(), SubmitError> {
        if self.read_only() {
            return Err(SubmitError::ReadOnly {
                free: self.free(),
                floor: self.floor,
            });
        }
        if starts_new_work(cmd)
            && let Some(free) = self.free()
            && free < self.floor
        {
            return Err(SubmitError::LowDisk {
                free,
                floor: self.floor,
            });
        }
        Ok(())
    }

    fn enter(&self) -> bool {
        !self.read_only.swap(true, Ordering::SeqCst)
    }

    fn leave(&self) -> bool {
        self.read_only.swap(false, Ordering::SeqCst)
    }
}

fn degraded_event(active: bool, detail: Map<String, Value>) -> NewEvent {
    NewEvent {
        stream: "system".into(),
        event: Event::System(SystemEvent::Degraded(Degraded {
            mode: DISK_FULL.into(),
            active,
            detail,
        })),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

fn numbers(free: Option<u64>, floor: u64) -> Map<String, Value> {
    let mut detail = Map::new();
    if let Some(free) = free {
        detail.insert("free_bytes".into(), Value::from(free));
    }
    detail.insert("floor_bytes".into(), Value::from(floor));
    detail
}

/// The disk ran full (a job failed with `DiskFull`, or the journal says so): go read-only and journal it.
pub(crate) fn on_disk_full(core: &Arc<Core>) {
    let guard = &core.disk;
    if !guard.enter() {
        return;
    }
    let detail = numbers(guard.free(), guard.floor);
    tracing::error!(
        ?detail,
        "the disk is full; the controller serves reads only until space returns"
    );
    core.live.set_degraded(DISK_FULL, Some(detail.clone()));
    let now = core.engine.clock.now();
    let event = degraded_event(true, detail);
    // On the space the released reserve freed. If even that fails, the end of the mode is still journaled.
    drop(core.ingress.shell(
        Box::new(move |_, tx, _| crate::writer_loop::append_shell_events(tx, vec![event], now)),
        true,
    ));
}

/// What one check of the disk found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    /// Commands are accepted.
    Writable,
    /// The disk is full; the controller serves reads only.
    ReadOnly,
}

/// One check: enter the read-only mode when the journal reports a full disk, leave it when space returned and the
/// reserve could be restored.
pub async fn check(core: &Arc<Core>) -> DiskState {
    let guard = &core.disk;
    if core.journal.disk_full() && !guard.read_only() {
        on_disk_full(core);
    }
    if !guard.read_only() {
        return DiskState::Writable;
    }
    let free = guard.free();
    if free.is_none_or(|f| f < guard.floor) {
        return DiskState::ReadOnly;
    }
    let journal = core.journal.clone();
    let restored = tokio::task::spawn_blocking(move || journal.restore_reserve()).await;
    match restored {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "space returned but the reserve could not be restored yet");
            return DiskState::ReadOnly;
        }
        Err(_) => return DiskState::ReadOnly,
    }
    let now = core.engine.clock.now();
    let event = degraded_event(false, numbers(free, guard.floor));
    let journaled = core
        .ingress
        .shell(
            Box::new(move |_, tx, _| crate::writer_loop::append_shell_events(tx, vec![event], now)),
            true,
        )
        .await;
    if !matches!(journaled, Ok(Ok(_))) {
        tracing::warn!("space returned but the end of the degraded mode could not be journaled yet");
        core.journal.report_disk_full();
        return DiskState::ReadOnly;
    }
    guard.leave();
    core.live.set_degraded(DISK_FULL, None);
    tracing::info!("space returned; the controller accepts commands again");
    DiskState::Writable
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
    use kordlet_domain::command::system;
    use serde_json::json;

    use super::*;

    fn low(_: &Path) -> std::io::Result<u64> {
        Ok(10)
    }

    #[test]
    fn below_the_floor_only_new_work_is_refused() {
        let guard = DiskGuard::new(PathBuf::from("."), 100, low);
        let claim = Command::Worker(worker::Cmd::Claim {
            worker_id: "worker-1".into(),
            interactive: false,
            ticket: None,
        });
        let setting = Command::System(system::Cmd::PollerSetting {
            key: "hub_intake:status".into(),
            data: json!({}),
        });
        assert_eq!(guard.admit(&claim), Err(SubmitError::LowDisk { free: 10, floor: 100 }));
        // RESTART-STEP-01: a restart queues its step again, as a retry does.
        let restart = Command::Operator(operator::Cmd::RestartStep {
            run_id: "run-1".into(),
            body: serde_json::Map::new(),
        });
        assert_eq!(
            guard.admit(&restart),
            Err(SubmitError::LowDisk { free: 10, floor: 100 })
        );
        // CHAT-PROPOSALS-01: an applied task change may restart a step or plan again; a move may restart one. A
        // dismissal starts nothing.
        let apply = Command::Operator(operator::Cmd::ApplyProposal {
            run_id: "run-1".into(),
            proposal_id: "prop-1".into(),
            actor: "operator".into(),
        });
        let moved = Command::Operator(operator::Cmd::MoveStep {
            run_id: "run-1".into(),
            body: serde_json::Map::new(),
        });
        for command in [&apply, &moved] {
            assert_eq!(guard.admit(command), Err(SubmitError::LowDisk { free: 10, floor: 100 }));
        }
        let dismiss = Command::Operator(operator::Cmd::CancelProposal {
            run_id: "run-1".into(),
            proposal_id: "prop-1".into(),
            actor: "operator".into(),
        });
        assert_eq!(guard.admit(&dismiss), Ok(()));
        assert_eq!(guard.admit(&setting), Ok(()));
        assert!(guard.enter());
        assert!(matches!(
            guard.admit(&setting),
            Err(SubmitError::ReadOnly {
                free: Some(10),
                floor: 100
            })
        ));
        assert!(guard.leave());
        assert!(!guard.read_only());
    }
}
