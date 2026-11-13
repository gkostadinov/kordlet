//! Partition seeds: a link drop does not kill workspace-confined work, and fencing is untouched (`ARCHITECTURE.md`
//! 4.9). Flags `PartitionGrace`, `RestartGrace`.
//!
//! Each seed runs a v1 flow through the real engine ([`super::incidents::EngineFlow`]) with the flags on, claims a
//! workspace-confined step, and then loses beats, restarts the controller or reports late. The interleavings checked
//! here: a lost beat that reconnects inside the grace with the same token; the grace ending on the controller (the
//! fence rises and every late state change is refused); the same flow with the flag off (expiry at the deadline);
//! and a three-minute controller outage, which loses no attempt. The built-in invariants (one live lease per step
//! among them) hold after every step.

use kordlet_domain::command::system;
use kordlet_domain::{Command, Reply};
use kordlet_types::{Flags, TsUs};
use serde_json::Value;

use super::incidents::{EngineFlow, demo_config, demo_project, with_flags};
use crate::world::SubmitError;

/// The lease length of the flows, in microseconds.
pub const LEASE_US: u64 = 90_000_000;

/// A flow with one registered worker that claimed the first step of a run; answers the flow and the claimed job.
pub fn claimed(seed: u64, flags: Flags) -> (EngineFlow, Value) {
    with_flags(flags, || {
        let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
        flow.register("worker-1");
        flow.submit_run("Add a CSV export");
        let job = flow.claim("worker-1").expect("the first step is claimed");
        (flow, job)
    })
}

/// The step's status now.
pub fn status(flow: &EngineFlow, job: &Value) -> String {
    let run_id = job["run_id"].as_str().unwrap_or_default();
    flow.steps(run_id)
        .iter()
        .find(|s| s["id"] == job["id"])
        .and_then(|s| s["status"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Whether a reply is v1's refusal of a former lease.
pub fn refused(reply: &Result<Reply, SubmitError>) -> bool {
    matches!(reply, Err(SubmitError::Rejected(_)))
}

/// The controller is down for `down_us` (no ticks), then starts again with `System::Started` naming when it was last
/// alive.
pub fn outage(flow: &mut EngineFlow, down_us: u64) {
    let alive = flow.sim.world().now();
    flow.sim.world().clock().advance(down_us);
    let _ = flow.submit(
        Command::System(system::Cmd::Started {
            last_alive: Some(TsUs(alive.0)),
        }),
        "system",
    );
}

#[cfg(test)]
mod tests {
    use kordlet_types::Flag;

    use super::*;

    fn grace() -> Flags {
        Flags::from_iter([Flag::PartitionGrace])
    }

    #[test]
    fn a_lost_beat_inside_the_grace_reconnects_with_the_same_token() {
        for seed in 0..3 {
            let (mut flow, job) = claimed(seed, grace());
            assert_eq!(job["partition_grace_s"], 1200, "a confined phase carries its grace");
            // Ten minutes without a beat: far past the 90 s lease, inside the grace.
            flow.pass(LEASE_US + 600_000_000);
            assert_eq!(status(&flow, &job), "running", "held disconnected, not expired");
            assert!(flow.heartbeat("worker-1", &job).is_ok(), "the same token reconnects");
            flow.check_all();
        }
    }

    #[test]
    fn when_the_grace_ends_the_fence_rises_and_a_late_report_is_refused() {
        let (mut flow, job) = claimed(7, grace());
        flow.pass(LEASE_US + (1200 + 120 + 10) * 1_000_000);
        assert_ne!(status(&flow, &job), "running", "expired after the grace");
        assert!(refused(&flow.heartbeat("worker-1", &job)));
        let late = flow.complete("worker-1", &job, super::super::incidents::success_for("plan"));
        assert!(refused(&late), "a late report changes nothing: {late:?}");
        flow.check_all();
    }

    #[test]
    fn without_the_flag_a_lost_beat_expires_at_the_deadline() {
        let (mut flow, job) = claimed(3, Flags::none());
        assert!(job.get("partition_grace_s").is_none());
        flow.pass(LEASE_US + 10_000_000);
        assert_ne!(status(&flow, &job), "running");
        assert!(refused(&flow.heartbeat("worker-1", &job)));
    }

    #[test]
    fn a_three_minute_controller_outage_loses_no_workspace_confined_attempt() {
        let flags = Flags::from_iter([Flag::PartitionGrace, Flag::RestartGrace]);
        let (mut flow, job) = claimed(11, flags);
        assert!(flow.heartbeat("worker-1", &job).is_ok());
        outage(&mut flow, 180_000_000);
        flow.pass(4_000_000);
        assert_eq!(status(&flow, &job), "running");
        assert!(
            flow.heartbeat("worker-1", &job).is_ok(),
            "the worker carries on after the restart"
        );
        flow.check_all();
    }
}
