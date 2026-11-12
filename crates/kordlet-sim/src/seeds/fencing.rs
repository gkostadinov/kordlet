//! Fencing seeds: two workers race for the same steps through crashes, link drops, sleeps, restarts and lost
//! answers, and the simulator checks that a step never has two live leases.
//!
//! The planted bug that proves the check works is a [`LeaseBlind`] lens: a `View` wrapper inside the simulator that
//! hides every lease row from the decider. A decider that reclaims a running step whose lease row is gone then
//! grants a step another worker still holds. Nothing in the frozen `lease.rs` is switched to plant it.

use kordlet_domain::View;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::message::Message;
use kordlet_domain::entities::node::Node;
use kordlet_domain::entities::project::Project;
use kordlet_domain::entities::run::Run;
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, IndexSpec, LeaseState, TsUs};
use serde_json::Value;

use crate::world::{Action, Flow, Lens, Outcome, Script, Sim, SimConfig};

/// A view that hides every lease row and answers everything else from the view below it.
pub struct LeaseBlindView<'w> {
    base: &'w dyn View,
}

impl View for LeaseBlindView<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.base.run(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.base.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.base.steps_of_run(run_id)
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.base.card(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.base.worker(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.base.workers()
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.base.node(id)
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.base.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.base.setting(key)
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.base.queued_steps()
    }
    fn running_steps(&self) -> Vec<Step> {
        self.base.running_steps()
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.base.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.base.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt> {
        self.base.idem(scope, key)
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.base.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        self.base.query(index, args)
    }
    fn lease(&self, _step_id: &str) -> Option<LeaseState> {
        None
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        self.base.worker_seen(worker_id)
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.base.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.base.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.base.index_spec(name)
    }
}

/// The planted fencing bug: the decider never sees a lease row.
#[derive(Debug, Clone, Copy, Default)]
pub struct LeaseBlind;

impl Lens for LeaseBlind {
    fn wrap<'w>(&self, base: &'w dyn View) -> Box<dyn View + 'w> {
        Box::new(LeaseBlindView { base })
    }
}

/// The fencing flow: one card with a single step, so every claim races for the same lease.
pub fn flow() -> Flow {
    Flow {
        steps_per_card: 1,
        ..Flow::default()
    }
}

/// Two workers register and both try to claim, then `steps` actions follow from the seed.
pub fn script(steps: usize) -> Script {
    Script::new("fencing")
        .then(flow().setup())
        .then([Action::Poll(0), Action::Poll(1), Action::Poll(0), Action::Poll(1)])
        .then([Action::Random { steps }, Action::Check])
}

/// The simulation configuration the fencing seeds use: two workers and frequent faults.
pub fn config() -> SimConfig {
    SimConfig {
        workers: 2,
        fault_per_mille: 120,
        ..SimConfig::default()
    }
}

/// Runs the fencing script for one seed with the honest decider.
pub fn honest(seed: u64, steps: usize) -> Outcome {
    Sim::new(seed, config()).run(&script(steps))
}

/// Runs the fencing script for one seed with the planted bug.
pub fn planted(seed: u64, steps: usize) -> Outcome {
    Sim::new(seed, config())
        .with_lens(Box::new(LeaseBlind))
        .run(&script(steps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_planted_bug_is_found_within_one_run() {
        let outcome = planted(1, 40);
        let violation = outcome.violation.expect("the planted fencing bug is found");
        assert_eq!(violation.invariant, "one_live_lease");
        assert!(violation.detail.contains("job-1-1"), "{violation}");
        assert!(
            violation.detail.contains("worker-1") && violation.detail.contains("worker-2"),
            "{violation}"
        );
    }

    #[test]
    fn the_planted_bug_is_found_for_every_seed() {
        for seed in 0..200 {
            let outcome = planted(seed, 40);
            assert_eq!(
                outcome.violation.as_ref().map(|v| v.invariant),
                Some("one_live_lease"),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn the_honest_decider_keeps_fencing_through_faults() {
        let mut faults = 0;
        let mut done = 0;
        for seed in 0..300 {
            let outcome = honest(seed, 80);
            assert_eq!(outcome.violation, None, "seed {seed}: {:?}", outcome.faults);
            faults += outcome.faults.len();
            done += outcome.done_steps;
        }
        assert!(faults > 300, "faults are injected: {faults}");
        assert!(done > 100, "work still gets done: {done}");
    }

    #[test]
    fn the_blind_view_hides_only_leases() {
        let mut sim = Sim::new(1, config());
        sim.run(&script(0));
        let world = sim.world();
        let blind = LeaseBlind.wrap(world);
        assert!(world.lease("job-1-1").is_some());
        assert!(blind.lease("job-1-1").is_none());
        assert_eq!(blind.running_steps().len(), world.running_steps().len());
        assert_eq!(blind.workers().len(), 2);
        assert_eq!(blind.worker_seen("worker-1"), world.worker_seen("worker-1"));
        assert_eq!(
            blind.entity(kordlet_domain::entities::step::KIND, "job-1-1"),
            world.entity(kordlet_domain::entities::step::KIND, "job-1-1")
        );
        assert_eq!(
            blind.ordinal(&kordlet_domain::entities::step::KIND, "job-1-1"),
            world.ordinal(&kordlet_domain::entities::step::KIND, "job-1-1")
        );
        assert!(blind.index_spec("step_status").is_some());
        assert_eq!(blind.query("step_status", &[IndexArg::from("running")]).len(), 1);
        assert!(blind.run("run-1").is_some() && blind.card("card-1").is_some() && blind.project("demo").is_some());
        assert!(blind.node("n").is_none() && blind.setting("s").is_none() && blind.idem("a", "b").is_none());
        assert!(blind.messages_of_run("run-1").is_empty() && blind.queued_steps().is_empty());
        assert_eq!(blind.steps_of_run("run-1").len(), 1);
        assert!(
            blind.nonterminal_runs().len() == 1
                && blind.step("job-1-1").is_some()
                && blind.worker("worker-1").is_some()
        );
        assert!(
            blind
                .volatile(kordlet_domain::entities::card::KIND, "card-1", "k")
                .is_none()
        );
    }
}
