//! The clock driver: v1's clock thread (`swarmhub/server.py:768-781`).
//!
//! Every tick period (2 s in parity mode, `Config::tick_seconds`) one pass fires the timers that are due and then
//! submits `System::Tick`, which is v1's `Controller.tick` and board tick in one decision (hub intake and history
//! polling are services of their own). As in v1 a pass waits for the previous one, and the wait comes first. When a
//! tick fails (its decider panicked or its transaction failed), v1 stops the clock and shuts the controller down
//! "rather than keep accepting work without durable recovery checks": here the driver stops, the controller enters
//! the degraded mode `clock_failed`, refuses every later command with `SubmitError::ClockFailed`, and
//! `Handle::clock_failed_signal` resolves so the binary exits and the service manager restarts it (crash-only).
//! A tick refused because the disk is full is not a failure.
//!
//! A timer the route does not know, or whose firing panicked, is skipped by later passes until the next start (it
//! stays due in the journal), so it costs one writer job per start rather than one every pass.

use std::sync::Arc;
use std::time::Duration;

use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::{Actor, Command, Submission};
use serde_json::{Map, Value};

use crate::startup::{Core, Handle};
use crate::writer_loop::SubmitError;

/// The degraded mode a failed tick leaves.
pub const CLOCK_FAILED: &str = "clock_failed";

/// What one pass did.
#[derive(Debug, Clone, PartialEq)]
pub struct Pass {
    /// Timers fired.
    pub fired: usize,
    /// The tick's outcome.
    pub tick: Result<(), SubmitError>,
}

/// One pass: fire the due timers, then tick.
pub async fn pass(handle: &Handle) -> Pass {
    let fired = fire_due(handle).await;
    // v1's board tick reads the repository's branches itself; the decider reads what the forge service stored.
    crate::github::refresh_board_branches(handle).await;
    // IDEAS-01: an idea's open pull request is read from GitHub at most every two minutes.
    crate::github::watch_idea_pull_requests(handle).await;
    let tick = Submission::new(Command::System(SystemCmd::Tick), Actor::system());
    let tick = handle.submit_detailed(tick).await.map(|_| ());
    Pass { fired, tick }
}

/// Fires every timer due now; answers how many fired.
pub async fn fire_due(handle: &Handle) -> usize {
    let core = handle.core();
    let now = core.engine.clock.now();
    let readers = core.journal.readers();
    let due = match tokio::task::spawn_blocking(move || readers.due_timers(now)).await {
        Ok(Ok(due)) => due,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "could not read the due timers");
            return 0;
        }
        Err(_) => return 0,
    };
    let mut fired = 0;
    for timer in due {
        let skip_key = (timer.id.clone(), timer.due.0);
        if crate::startup::lock(&core.skipped_timers).contains(&skip_key) {
            continue;
        }
        let id = timer.id.clone();
        let out = core
            .ingress
            .shell(
                Box::new(move |engine, tx, job| crate::timers::fire(engine, tx, &id, job)),
                true,
            )
            .await;
        match out {
            Ok(Ok(out)) if crate::timers::fired(&out.value) => fired += 1,
            Ok(Ok(out)) => {
                if let Some(kind) = out.value.get("unknown_kind") {
                    tracing::warn!(timer = %timer.id, %kind, "a due timer has a kind this release does not know; skipped until the next start");
                    crate::startup::lock(&core.skipped_timers).insert(skip_key);
                }
            }
            Ok(Err(SubmitError::Internal)) => {
                tracing::error!(timer = %timer.id, "a timer's firing failed; it stays due and is skipped until the next start");
                crate::startup::lock(&core.skipped_timers).insert(skip_key);
            }
            Ok(Err(e)) => tracing::warn!(timer = %timer.id, error = %e, "a timer could not fire"),
            Err(_) => return fired,
        }
    }
    fired
}

/// Whether a tick's outcome stops the clock.
fn fatal(tick: &Result<(), SubmitError>) -> bool {
    matches!(tick, Err(SubmitError::Internal) | Err(SubmitError::Rejected(_)))
}

/// Runs passes every `period` until a tick fails or the task is aborted.
pub(crate) async fn run(core: Arc<Core>, period: Duration) {
    let handle = Handle::from_core(core.clone());
    loop {
        tokio::time::sleep(period).await;
        let p = pass(&handle).await;
        if fatal(&p.tick) {
            tracing::error!(outcome = ?p.tick, "the clock's tick failed; the clock stops and the controller should exit");
            let mut detail = Map::new();
            detail.insert("error".into(), Value::String(format!("{:?}", p.tick)));
            core.live.set_degraded(CLOCK_FAILED, Some(detail));
            core.clock_failed.send_replace(true);
            return;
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

#[cfg(test)]
mod tests {
    use kordlet_domain::Rejection;

    use super::*;

    #[test]
    fn only_a_failed_tick_stops_the_clock() {
        assert!(fatal(&Err(SubmitError::Internal)));
        assert!(fatal(&Err(SubmitError::Rejected(Rejection::NotFound))));
        assert!(!fatal(&Ok(())));
        assert!(!fatal(&Err(SubmitError::ReadOnly { free: None, floor: 1 })));
        assert!(!fatal(&Err(SubmitError::LowDisk { free: 0, floor: 1 })));
        assert!(!fatal(&Err(SubmitError::Unavailable)));
    }
}
