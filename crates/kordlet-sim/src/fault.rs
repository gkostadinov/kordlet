//! Fault injection (`ARCHITECTURE.md` 4.14): what goes wrong in a real fleet, as actions a script or the seed can
//! take.
//!
//! - `DropLink`: a worker cannot reach the controller for a while; its session keeps working and its lease may
//!   expire meanwhile.
//! - `CrashWorker`: a worker process dies and loses everything in memory; its lease expires on the controller.
//! - `RestartController`: the controller restarts at a commit boundary: the documents are rebuilt from the log, the
//!   in-memory outbox is lost, the epoch moves on, and the start command goes through the decider.
//! - `Sleep`: the controller's machine sleeps; the wall clock and the continuous clock move, the awake-only clock
//!   does not, and every lease deadline passes as it would.
//! - `QuotaExhausted`: a provider's quota runs out for a while, also in the middle of a session.
//! - `MoveDestination`: someone else pushes to the target, so the forge's head moves under a running step.
//! - `LoseEffectAnswer`: the answer to the next request is lost after the controller committed it, so the caller
//!   retries something that already happened.
//! - `FillDisk`: the disk is full for a while and every write is refused.

use crate::clock::SimRng;
use crate::invariant::Violation;
use crate::world::{FLOW_TARGET, Sim};

/// One fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    DropLink { worker: usize, for_us: u64 },
    CrashWorker { worker: usize },
    RestartController,
    Sleep { for_us: u64 },
    QuotaExhausted { provider: usize, for_us: u64 },
    MoveDestination { target: String },
    LoseEffectAnswer,
    FillDisk { for_us: u64 },
}

impl Fault {
    /// A short name for reports.
    pub fn name(&self) -> &'static str {
        match self {
            Fault::DropLink { .. } => "drop_link",
            Fault::CrashWorker { .. } => "crash_worker",
            Fault::RestartController => "restart_controller",
            Fault::Sleep { .. } => "sleep",
            Fault::QuotaExhausted { .. } => "quota_exhausted",
            Fault::MoveDestination { .. } => "move_destination",
            Fault::LoseEffectAnswer => "lose_effect_answer",
            Fault::FillDisk { .. } => "fill_disk",
        }
    }

    /// A fault drawn from the seed, for a world with `workers` workers and `providers` providers.
    pub fn random(rng: &mut SimRng, workers: usize, providers: usize) -> Fault {
        let worker = rng.index(workers).unwrap_or(0);
        let provider = rng.index(providers).unwrap_or(0);
        match rng.below(8) {
            0 => Fault::DropLink {
                worker,
                for_us: rng.between(1_000_000, 180_000_000),
            },
            1 => Fault::CrashWorker { worker },
            2 => Fault::RestartController,
            3 => Fault::Sleep {
                for_us: rng.between(10_000_000, 600_000_000),
            },
            4 => Fault::QuotaExhausted {
                provider,
                for_us: rng.between(10_000_000, 3_600_000_000),
            },
            5 => Fault::MoveDestination {
                target: FLOW_TARGET.to_string(),
            },
            6 => Fault::LoseEffectAnswer,
            _ => Fault::FillDisk {
                for_us: rng.between(1_000_000, 60_000_000),
            },
        }
    }

    /// Injects the fault into a running simulation. An error is a violation found while injecting (a log that no
    /// longer rebuilds at a restart).
    pub fn inject(&self, sim: &mut Sim) -> Result<(), Violation> {
        let now = sim.world().now();
        match self {
            Fault::DropLink { worker, for_us } => {
                if let Some(w) = sim.worker_mut(*worker) {
                    w.drop_link(now.add_us(as_i64(*for_us)));
                }
            }
            Fault::CrashWorker { worker } => {
                if let Some(w) = sim.worker_mut(*worker) {
                    w.crash();
                }
            }
            Fault::RestartController => sim.restart_controller()?,
            Fault::Sleep { for_us } => sim.world().clock().sleep(*for_us),
            Fault::QuotaExhausted { provider, for_us } => {
                if let Some(p) = sim.provider_mut(*provider) {
                    p.exhaust(now.add_us(as_i64(*for_us)));
                }
            }
            Fault::MoveDestination { target } => {
                let head = sim.random_head();
                // The forge moves whether or not the controller can record the observation.
                let _ = sim.world_mut().set_forge_head(target, &head);
            }
            Fault::LoseEffectAnswer => sim.lose_next_answer(),
            Fault::FillDisk { for_us } => {
                let until = now.add_us(as_i64(*for_us));
                sim.world_mut().fill_disk(until);
            }
        }
        Ok(())
    }
}

fn as_i64(us: u64) -> i64 {
    i64::try_from(us).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use kordlet_domain::View;
    use kordlet_types::Clock;

    use super::*;
    use crate::world::{Action, Flow, Script, SimConfig};

    fn sim() -> Sim {
        let mut sim = Sim::new(3, SimConfig::default());
        assert_eq!(
            sim.run(&Script::new("setup").then(Flow::default().setup())).violation,
            None
        );
        sim
    }

    #[test]
    fn random_faults_cover_every_kind_and_stay_in_range() {
        let mut rng = SimRng::new(1);
        let mut names = std::collections::BTreeSet::new();
        for _ in 0..500 {
            let fault = Fault::random(&mut rng, 2, 2);
            match &fault {
                Fault::DropLink { worker, .. } | Fault::CrashWorker { worker } => assert!(*worker < 2),
                Fault::QuotaExhausted { provider, .. } => assert!(*provider < 2),
                _ => {}
            }
            names.insert(fault.name());
        }
        assert_eq!(names.len(), 8);
    }

    #[test]
    fn sleep_moves_deadlines_but_not_awake_time() {
        let mut sim = sim();
        let awake = sim.world().clock().monotonic_us();
        sim.step(Action::Fault(Fault::Sleep { for_us: 1_000 })).unwrap();
        assert_eq!(sim.world().clock().monotonic_us(), awake);
        assert_eq!(sim.world().clock().continuous_us(), 1_000);
    }

    #[test]
    fn restart_rebuilds_and_moves_the_epoch() {
        let mut sim = sim();
        let docs = sim.world().docs().to_vec();
        sim.step(Action::Fault(Fault::RestartController)).unwrap();
        assert_eq!(sim.world().epoch(), 2);
        assert_eq!(sim.world().docs(), docs.as_slice());
    }

    #[test]
    fn disk_quota_destination_and_workers_are_reached() {
        let mut sim = sim();
        sim.step(Action::Fault(Fault::FillDisk { for_us: 10 })).unwrap();
        assert!(sim.world().disk_full());
        sim.step(Action::Advance(10)).unwrap();
        assert!(!sim.world().disk_full());
        sim.step(Action::Fault(Fault::QuotaExhausted {
            provider: 0,
            for_us: 10,
        }))
        .unwrap();
        assert!(!sim.providers()[0].available(sim.world().now()));
        let before = sim.world().forge_head(FLOW_TARGET).map(str::to_string);
        sim.step(Action::Fault(Fault::MoveDestination {
            target: FLOW_TARGET.into(),
        }))
        .unwrap();
        assert_ne!(sim.world().forge_head(FLOW_TARGET).map(str::to_string), before);
        sim.step(Action::Fault(Fault::CrashWorker { worker: 1 })).unwrap();
        assert_eq!(sim.workers()[1].crashes, 1);
        sim.step(Action::Fault(Fault::DropLink { worker: 0, for_us: 5 }))
            .unwrap();
        sim.step(Action::Poll(0)).unwrap();
        assert!(sim.world().workers().is_empty(), "a dropped link reaches nobody");
        // Faults that name a worker or provider that does not exist do nothing.
        sim.step(Action::Fault(Fault::CrashWorker { worker: 9 })).unwrap();
        sim.step(Action::Fault(Fault::QuotaExhausted { provider: 9, for_us: 1 }))
            .unwrap();
    }

    #[test]
    fn a_lost_answer_is_retried_and_lands_once() {
        let mut sim = sim();
        sim.step(Action::Fault(Fault::LoseEffectAnswer)).unwrap();
        sim.step(Action::Poll(0)).unwrap();
        assert_eq!(sim.world().workers().len(), 1, "the registration committed");
        assert!(sim.workers()[0].held().is_none());
        sim.step(Action::Poll(0)).unwrap();
        sim.step(Action::Poll(0)).unwrap();
        assert!(sim.workers()[0].held().is_some(), "registered again, then claimed");
        assert_eq!(sim.world().workers().len(), 1);
    }
}
