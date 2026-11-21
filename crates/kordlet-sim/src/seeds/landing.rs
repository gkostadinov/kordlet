//! Landing-train seeds: a moved destination is a queue state, not a failure (`ARCHITECTURE.md` 4.7). Flag
//! `LandingTrain`.
//!
//! Each seed puts verified cards on one target's train through the real engine ([`super::incidents::EngineFlow`] with
//! the flag on) and plays the landing service against a simulated [`Forge`]: the service performs the actions the
//! decider answers and submits what it saw as `landing::Cmd::Observe`. The forge behaves as a strict-mode remote: a
//! push or merge whose base is not the target's head is not made (the service sees the moved head, or the merge is
//! refused), a merge moves the head, and branch protection refuses a merge outright when it is on.
//!
//! The seeds:
//!
//! - [`moved_at`]: the destination moves once, after any one action of a two-card train, so every point of the cycle
//!   (queued, integrating, testing, ready, pushing, PR open, waiting for checks, merging, proving) sees a move;
//! - [`churning_branch`]: twenty cards land on a branch that someone else moves every 30 simulated seconds;
//! - [`random_train`]: random head moves and conflicts, for the one-entry-in-the-critical-section check;
//! - [`churn_until_parked`] and [`conflicts_until_parked`]: the quick and agent-integration budgets run out and the
//!   entry parks with `destination.churn`;
//! - [`protected`]: branch protection refuses the merge; the entry parks with `destination.protected_refused`, is
//!   never retried, and one owner action (`Resume`) sends it on.
//!
//! [`OneEntryInCriticalSection`] is the invariant behind "never two entries pushing for one target": it runs after
//! every submission of every seed here, and a planted world with two pushing entries proves it fires.

use std::collections::{BTreeMap, BTreeSet};

use kordlet_domain::command::landing::{self as landing_cmd, Cmd};
use kordlet_domain::entities::landing::KIND;
use kordlet_domain::landing::{LandingAction, LandingEntry, LandingObservation, LandingState, Train};
use kordlet_domain::{Command, Reply};
use kordlet_types::{Flag, Flags};
use sha2::{Digest, Sha256};

use super::incidents::{EngineFlow, demo_config, demo_project, with_flags};
use crate::clock::SimRng;
use crate::invariant::{Invariant, Violation, violation};
use crate::world::{Sim, SimConfig, SubmitError, World};

/// The target every seed lands on.
pub const TARGET: &str = "acme/demo#main";
/// How often someone else moves the destination in [`churning_branch`].
pub const MOVE_EVERY_US: u64 = 30_000_000;
/// The simulated time one round of the landing service takes.
pub const ROUND_US: u64 = 3_000_000;

/// A commit id: 40 lowercase hex characters derived from `text`.
pub fn commit_of(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..40].to_string()
}

/// Never two entries of one target in the critical section (push, pull request, checks, merge, proof).
pub struct OneEntryInCriticalSection;

impl Invariant for OneEntryInCriticalSection {
    fn name(&self) -> &'static str {
        "one_entry_in_critical_section"
    }

    fn check(&self, world: &World) -> Result<(), Violation> {
        let mut critical: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for doc in world.docs_of(&KIND) {
            let Some(entry) = landing_cmd::entry_of(&doc.doc) else {
                continue;
            };
            if entry.state.is_critical() {
                critical.entry(entry.target).or_default().push(entry.id);
            }
        }
        match critical.iter().find(|(_, ids)| ids.len() > 1) {
            Some((target, ids)) => Err(violation(
                self.name(),
                world,
                format!("{target} has {} entries in its critical section: {ids:?}", ids.len()),
            )),
            None => Ok(()),
        }
    }
}

/// A simulated remote for [`TARGET`].
#[derive(Debug, Clone, Default)]
pub struct Forge {
    /// The target's head.
    pub head: String,
    commits: u64,
    /// Cards in merge order.
    pub merged: Vec<String>,
    /// Merge attempts per card.
    pub merge_attempts: BTreeMap<String, u32>,
    /// Pushes made per card.
    pub pushes: BTreeMap<String, u32>,
    /// Branch protection refuses every merge.
    pub protected: bool,
    /// Integrations still to conflict, per card.
    pub conflicts: BTreeMap<String, u32>,
    /// Integrations that applied cleanly, per card.
    pub clean_integrations: BTreeMap<String, u32>,
    /// The base the trusted tests last passed on, per card.
    tested_on: BTreeMap<String, String>,
    /// Steps that failed: an ejection, or a push or merge of a head the trusted tests did not run on.
    pub failed_steps: Vec<String>,
    /// Times a push, a wait for checks or a merge found the destination moved under the entry.
    pub moved_under: u32,
}

impl Forge {
    /// A forge whose target starts at a fixed commit.
    pub fn new() -> Forge {
        Forge {
            head: commit_of("base"),
            ..Forge::default()
        }
    }

    /// Someone else pushes to the target.
    pub fn move_destination(&mut self) {
        self.commits += 1;
        self.head = commit_of(&format!("other-{}", self.commits));
    }

    /// What the lead session does with a conflict: a new verified delta on the current head.
    fn resolve(&self, entry: &LandingEntry) -> (String, String) {
        (
            self.head.clone(),
            commit_of(&format!("resolved-{}-{}", entry.card_id, self.head)),
        )
    }

    /// Performs one action for one entry.
    fn perform(&mut self, entry: &LandingEntry, action: &LandingAction) -> Done {
        let card = entry.card_id.clone();
        let moved = entry.base != self.head;
        if moved
            && matches!(
                action,
                LandingAction::Push | LandingAction::WaitChecks | LandingAction::MergePr
            )
        {
            self.moved_under += 1;
        }
        let seen = |forge: &Forge| {
            Done::Saw(LandingObservation::TargetHead {
                head: forge.head.clone(),
            })
        };
        match action {
            LandingAction::Observe => seen(self),
            LandingAction::Integrate { onto } => {
                if let Some(left) = self.conflicts.get_mut(&card).filter(|left| **left > 0) {
                    *left -= 1;
                    return Done::Saw(LandingObservation::Integrated {
                        base: onto.clone(),
                        head: String::new(),
                        conflict: true,
                        line_identical: false,
                    });
                }
                *self.clean_integrations.entry(card.clone()).or_default() += 1;
                Done::Saw(LandingObservation::Integrated {
                    base: onto.clone(),
                    head: commit_of(&format!("{onto}+{card}")),
                    conflict: false,
                    line_identical: true,
                })
            }
            LandingAction::RunTrustedTests => {
                self.tested_on.insert(card, entry.base.clone());
                Done::Saw(LandingObservation::TestsPassed)
            }
            // The service looks at the target before it pushes, while it waits for checks, and the remote refuses a
            // merge that is not on the target's head.
            LandingAction::Push if moved => seen(self),
            LandingAction::Push => {
                self.untested(entry, "push");
                *self.pushes.entry(card).or_default() += 1;
                Done::Saw(LandingObservation::Pushed)
            }
            LandingAction::OpenOrUpdatePr => Done::Saw(LandingObservation::PrOpened { number: 1 }),
            LandingAction::WaitChecks if moved => seen(self),
            LandingAction::WaitChecks => Done::Saw(LandingObservation::ChecksPassed),
            LandingAction::MergePr => {
                *self.merge_attempts.entry(card.clone()).or_default() += 1;
                if self.protected {
                    return Done::Saw(LandingObservation::MergeRefused { protected: true });
                }
                if moved {
                    return Done::Saw(LandingObservation::MergeRefused { protected: false });
                }
                self.untested(entry, "merge");
                self.merged.push(card.clone());
                self.head = commit_of(&format!("merge-{card}-{}", self.head));
                Done::Saw(LandingObservation::Merged {
                    commit: self.head.clone(),
                })
            }
            LandingAction::Prove => Done::Saw(LandingObservation::Proved {
                ok: self.merged.contains(&card),
            }),
            LandingAction::ResumeLead { .. } => {
                let (base, head) = self.resolve(entry);
                Done::Resolved { base, head }
            }
            LandingAction::Eject { reason } => {
                self.failed_steps.push(format!("{card} ejected: {reason}"));
                Done::Nothing
            }
            LandingAction::Park { .. } => Done::Nothing,
        }
    }

    /// The full trusted command set runs on every re-integration: a push or merge of a head whose tests ran on
    /// another base is a failed step.
    fn untested(&mut self, entry: &LandingEntry, what: &str) {
        if self.tested_on.get(&entry.card_id) != Some(&entry.base) {
            self.failed_steps.push(format!(
                "{} {what} on {} without the trusted tests on it",
                entry.card_id, entry.base
            ));
        }
    }
}

/// What performing an action produced.
enum Done {
    Saw(LandingObservation),
    /// The lead session resolved a conflict with this new verified delta.
    Resolved {
        base: String,
        head: String,
    },
    Nothing,
}

/// A landing train driven through the real engine.
pub struct LandingFlow {
    pub flow: EngineFlow,
    pub forge: Forge,
    /// Entry ids in queue order.
    pub entries: Vec<String>,
    pending: BTreeMap<String, Vec<LandingAction>>,
    /// Every action performed, with the entry and its state just before.
    pub log: Vec<(String, LandingState, LandingAction)>,
    /// Owner commands submitted.
    pub owner_actions: u32,
}

impl LandingFlow {
    /// A flow with the landing train on and the critical-section invariant checked after every submission.
    pub fn new(seed: u64, forge: Forge) -> LandingFlow {
        let mut flow = with_flags(Flags::from_iter([Flag::LandingTrain]), || {
            EngineFlow::new(seed, demo_config(demo_project()))
        });
        let placeholder = Sim::new(
            seed,
            SimConfig {
                workers: 0,
                ..SimConfig::default()
            },
        );
        let sim = std::mem::replace(&mut flow.sim, placeholder);
        flow.sim = sim.with_invariant(Box::new(OneEntryInCriticalSection));
        LandingFlow {
            flow,
            forge,
            entries: Vec::new(),
            pending: BTreeMap::new(),
            log: Vec::new(),
            owner_actions: 0,
        }
    }

    fn landing(&mut self, cmd: Cmd, actor: &str) -> Result<(LandingEntry, Vec<LandingAction>), SubmitError> {
        match self.flow.submit(Command::Landing(cmd), actor)? {
            Reply::Landing(landing_cmd::Reply::Entry { entry, actions }) => Ok((*entry, actions)),
            other => panic!("a landing command answered {other:?}"),
        }
    }

    /// A verified card joins the train on the target's current head.
    pub fn enqueue(&mut self, card: &str) -> String {
        let (entry, actions) = self
            .landing(
                Cmd::Enqueue {
                    card_id: card.to_string(),
                    target: TARGET.to_string(),
                    base: self.forge.head.clone(),
                    head: commit_of(card),
                    delta_ref: None,
                },
                "system",
            )
            .expect("a verified card is enqueued");
        self.entries.push(entry.id.clone());
        self.pending.insert(entry.id.clone(), actions);
        entry.id
    }

    /// An entry as the journal holds it.
    pub fn entry(&self, id: &str) -> LandingEntry {
        self.flow
            .sim
            .world()
            .doc(&KIND, id)
            .and_then(|d| landing_cmd::entry_of(&d.doc))
            .expect("the entry exists")
    }

    /// The train as the journal holds it.
    pub fn train(&self) -> Train {
        landing_cmd::train(self.flow.sim.world(), TARGET)
    }

    /// Events journaled for one entry.
    pub fn events_of(&self, id: &str) -> usize {
        let stream = format!("{}:{id}", KIND.as_str());
        self.flow
            .sim
            .world()
            .log()
            .iter()
            .filter(|e| e.stream == stream)
            .count()
    }

    /// Performs one entry's next action and submits what it produced; answers the action, or `None` when the entry
    /// has nothing to do (landed, ejected or parked).
    pub fn step(&mut self, id: &str) -> Option<LandingAction> {
        let entry = self.entry(id);
        if entry.state.is_final() || entry.state == LandingState::Parked {
            return None;
        }
        let action = self
            .pending
            .get(id)
            .and_then(|a| a.first().cloned())
            .unwrap_or(LandingAction::Observe);
        self.log.push((id.to_string(), entry.state, action.clone()));
        let next = match self.forge.perform(&entry, &action) {
            Done::Saw(observation) => self.landing(
                Cmd::Observe {
                    entry_id: id.to_string(),
                    observation,
                },
                "system",
            ),
            Done::Resolved { base, head } => self.landing(
                Cmd::Resolved {
                    entry_id: id.to_string(),
                    delta_base: base,
                    delta_head: head,
                },
                "lead",
            ),
            Done::Nothing => return Some(action),
        };
        match next {
            Ok((_, actions)) => {
                self.pending.insert(id.to_string(), actions);
            }
            Err(e) => self.forge.failed_steps.push(format!("{id}: {e:?}")),
        }
        Some(action)
    }

    /// One round: each open entry performs one action, in queue order, and the round's simulated time passes.
    pub fn round(&mut self) {
        for id in self.entries.clone() {
            self.step(&id);
        }
        self.flow.pass(ROUND_US);
    }

    /// Whether every entry landed, was ejected or parked.
    pub fn settled(&self) -> bool {
        self.entries.iter().all(|id| {
            let state = self.entry(id).state;
            state.is_final() || state == LandingState::Parked
        })
    }

    /// The entries in a state.
    pub fn in_state(&self, state: LandingState) -> Vec<LandingEntry> {
        self.entries
            .iter()
            .map(|id| self.entry(id))
            .filter(|e| e.state == state)
            .collect()
    }

    /// The owner sends a parked entry back to the queue.
    pub fn owner_resume(&mut self, id: &str) -> Result<(), SubmitError> {
        self.owner_actions += 1;
        let (_, actions) = self.landing(
            Cmd::Resume {
                entry_id: id.to_string(),
            },
            "owner",
        )?;
        self.pending.insert(id.to_string(), actions);
        Ok(())
    }
}

/// The points of the landing cycle a moved destination can meet.
pub const CYCLE: [LandingState; 9] = [
    LandingState::Queued,
    LandingState::Integrating,
    LandingState::Testing,
    LandingState::Ready,
    LandingState::Pushing,
    LandingState::PrOpen,
    LandingState::WaitingChecks,
    LandingState::Merging,
    LandingState::Proving,
];

/// Two cards on one train; the destination moves once, right after the `point`-th action performed (none when
/// `point` is past the end). Answers the flow and the entries' states at the moment of the move.
pub fn moved_at(seed: u64, point: usize) -> (LandingFlow, Vec<LandingState>) {
    let mut train = LandingFlow::new(seed, Forge::new());
    train.enqueue("card-1");
    train.enqueue("card-2");
    let mut performed = 0;
    let mut at_move = Vec::new();
    for _ in 0..500 {
        if train.settled() {
            break;
        }
        for id in train.entries.clone() {
            if train.step(&id).is_some() {
                if performed == point {
                    at_move = train.entries.iter().map(|id| train.entry(id).state).collect();
                    train.forge.move_destination();
                }
                performed += 1;
            }
        }
        train.flow.pass(ROUND_US);
    }
    (train, at_move)
}

/// `cards` cards on a branch someone else moves every [`MOVE_EVERY_US`].
pub fn churning_branch(seed: u64, cards: usize) -> LandingFlow {
    let mut train = LandingFlow::new(seed, Forge::new());
    for i in 0..cards {
        train.enqueue(&format!("card-{i}"));
    }
    let mut next_move = train.flow.sim.world().now().0 + MOVE_EVERY_US as i64;
    for _ in 0..5000 {
        if train.settled() {
            break;
        }
        train.round();
        while train.flow.sim.world().now().0 >= next_move {
            train.forge.move_destination();
            next_move += MOVE_EVERY_US as i64;
        }
    }
    train
}

/// Random head moves and conflicts from the seed, over `cards` cards.
pub fn random_train(seed: u64, cards: usize) -> LandingFlow {
    let mut rng = SimRng::new(seed);
    let mut forge = Forge::new();
    for i in 0..cards {
        if rng.below(3) == 0 {
            forge.conflicts.insert(format!("card-{i}"), 1 + rng.below(2) as u32);
        }
    }
    let mut train = LandingFlow::new(seed, forge);
    for i in 0..cards {
        train.enqueue(&format!("card-{i}"));
    }
    for _ in 0..5000 {
        if train.settled() {
            break;
        }
        for id in train.entries.clone() {
            train.step(&id);
            if rng.below(10) == 0 {
                train.forge.move_destination();
            }
        }
        train.flow.pass(ROUND_US);
    }
    train
}

/// One card whose destination moves before every action of its own: the quick-iteration budget runs out. A second
/// card waits behind it.
pub fn churn_until_parked(seed: u64) -> (LandingFlow, String, String) {
    let mut train = LandingFlow::new(seed, Forge::new());
    let first = train.enqueue("card-churned");
    let second = train.enqueue("card-behind");
    for _ in 0..500 {
        if train.entry(&first).state == LandingState::Parked {
            break;
        }
        train.forge.move_destination();
        train.step(&first);
        train.flow.pass(ROUND_US);
    }
    (train, first, second)
}

/// One card whose every integration conflicts: the agent-integration budget runs out.
pub fn conflicts_until_parked(seed: u64) -> (LandingFlow, String) {
    let mut forge = Forge::new();
    forge.conflicts.insert("card-conflicted".into(), u32::MAX);
    let mut train = LandingFlow::new(seed, forge);
    let id = train.enqueue("card-conflicted");
    // The first integration happens only once the destination moved under the entry.
    train.forge.move_destination();
    for _ in 0..500 {
        if train.settled() {
            break;
        }
        train.round();
    }
    (train, id)
}

/// One card on a protected branch: the merge is refused by branch protection.
pub fn protected(seed: u64) -> (LandingFlow, String) {
    let mut forge = Forge::new();
    forge.protected = true;
    let mut train = LandingFlow::new(seed, forge);
    let id = train.enqueue("card-protected");
    for _ in 0..100 {
        if train.settled() {
            break;
        }
        train.round();
    }
    (train, id)
}

/// Runs the rounds of a flow until it settles, at most `rounds`.
pub fn settle(train: &mut LandingFlow, rounds: usize) {
    for _ in 0..rounds {
        if train.settled() {
            return;
        }
        train.round();
    }
}

/// The distinct values of a list, for reports.
pub fn distinct<T: Ord + Clone>(items: &[T]) -> BTreeSet<T> {
    items.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use kordlet_domain::landing::{AGENT_INTEGRATIONS, QUICK_ITERATIONS};
    use kordlet_types::events::landing::{LandingEnqueued, LandingEvent};
    use kordlet_types::{Event, NewEvent, TsUs};

    use super::*;
    use crate::world::Action;

    fn landed(train: &LandingFlow) -> usize {
        train.in_state(LandingState::Landed).len()
    }

    #[test]
    fn the_destination_moves_at_every_point_of_the_cycle_and_every_card_still_lands() {
        let (quiet, _) = moved_at(1, usize::MAX);
        assert_eq!(landed(&quiet), 2, "without a move both cards land");
        assert!(quiet.forge.failed_steps.is_empty());
        let actions = quiet.log.len();
        let mut met = std::collections::HashSet::new();
        for point in 0..actions {
            let (train, at_move) = moved_at(1, point);
            assert_eq!(
                landed(&train),
                2,
                "a move after action {point} ({at_move:?}) lands both cards"
            );
            assert!(
                train.forge.failed_steps.is_empty(),
                "a move after action {point} failed a step: {:?}",
                train.forge.failed_steps
            );
            assert_eq!(train.forge.merged.len(), 2, "each card merged once");
            assert_eq!(distinct(&train.forge.merged).len(), 2);
            met.extend(at_move.into_iter().filter(|s| !s.is_final()));
            train.flow.check_all();
        }
        for state in CYCLE {
            assert!(met.contains(&state), "no move met an entry in {state:?}; met {met:?}");
        }
    }

    #[test]
    fn twenty_cards_land_on_a_branch_that_moves_every_30_simulated_seconds_with_no_failed_step() {
        for seed in 0..2 {
            let train = churning_branch(seed, 20);
            assert_eq!(
                landed(&train),
                20,
                "seed {seed}: parked {:?}",
                train.in_state(LandingState::Parked)
            );
            assert!(train.forge.failed_steps.is_empty(), "{:?}", train.forge.failed_steps);
            assert_eq!(distinct(&train.forge.merged).len(), 20, "each card merged once");
            assert_eq!(train.forge.merged.len(), 20);
            assert!(train.forge.commits > 2, "the branch really moved under the train");
            assert!(
                train.forge.moved_under > 0,
                "the branch moved under an entry in its critical section"
            );
            assert!(
                train.entries.iter().any(|id| train.entry(id).iteration > 0),
                "some entry re-integrated"
            );
            train.flow.check_all();
        }
    }

    #[test]
    fn never_two_entries_pushing_for_one_target() {
        // Random moves and conflicts: the invariant runs after every submission and would panic the flow.
        for seed in 0..4 {
            let train = random_train(seed, 6);
            assert!(train.settled(), "seed {seed} settles");
            assert!(train.forge.failed_steps.is_empty(), "{:?}", train.forge.failed_steps);
            assert!(train.train().critical().is_empty());
            train.flow.check_all();
        }
        // The check itself: a world with two pushing entries of one target is a violation.
        let mut train = LandingFlow::new(9, Forge::new());
        let pushing = |id: &str| {
            let mut entry = LandingEntry::new(id, &format!("card-{id}"), TARGET, &commit_of("b"), &commit_of(id));
            entry.state = LandingState::Pushing;
            NewEvent {
                stream: format!("landing:{id}"),
                event: Event::Landing(LandingEvent::Enqueued(LandingEnqueued {
                    entry: serde_json::to_value(&entry).expect("serialises"),
                    queued_at: TsUs(1),
                    delta_ref: None,
                    merge_step_id: None,
                    run_id: None,
                })),
                actor: "system".into(),
                cause: None,
                corr: None,
            }
        };
        train
            .flow
            .sim
            .step(Action::Seed(vec![pushing("land-a")]))
            .expect("one pusher is fine");
        assert!(train.flow.sim.check(false).is_ok());
        let _ = train.flow.sim.step(Action::Seed(vec![pushing("land-b")]));
        let broken = train.flow.sim.check(false).expect_err("two pushers are a violation");
        assert_eq!(broken.invariant, "one_entry_in_critical_section");
    }

    #[test]
    fn budgets_hold_and_a_spent_budget_parks_with_destination_churn() {
        let (mut train, first, second) = churn_until_parked(3);
        let parked = train.entry(&first);
        assert_eq!(parked.state, LandingState::Parked);
        assert_eq!(parked.park_reason.as_deref(), Some("destination.churn"));
        assert_eq!(
            parked.iteration, QUICK_ITERATIONS,
            "twelve quick iterations, not one more"
        );
        assert!(train.forge.failed_steps.is_empty(), "churn is not a failure");
        // Parked, it does nothing more; the card behind it goes on and lands.
        let events = train.events_of(&first);
        settle(&mut train, 200);
        assert_eq!(train.events_of(&first), events, "a parked entry is not advanced");
        assert_eq!(train.entry(&second).state, LandingState::Landed);

        let (train, id) = conflicts_until_parked(4);
        let parked = train.entry(&id);
        assert_eq!(parked.state, LandingState::Parked);
        assert_eq!(parked.park_reason.as_deref(), Some("destination.churn"));
        assert_eq!(
            parked.agent_integrations, AGENT_INTEGRATIONS,
            "four agent integrations, not one more"
        );
        let lead_sessions = train
            .log
            .iter()
            .filter(|(_, _, a)| matches!(a, LandingAction::ResumeLead { .. }))
            .count();
        assert_eq!(lead_sessions as u32, AGENT_INTEGRATIONS);
        assert!(train.forge.merged.is_empty());
        train.flow.check_all();
    }

    #[test]
    fn a_protected_refusal_parks_with_one_owner_action_and_is_not_retried() {
        let (mut train, id) = protected(5);
        let parked = train.entry(&id);
        assert_eq!(parked.state, LandingState::Parked);
        assert_eq!(parked.park_reason.as_deref(), Some("destination.protected_refused"));
        assert_eq!(train.forge.merge_attempts.get("card-protected"), Some(&1));
        // What the refusal left for the service: one action, the park that becomes the owner's item.
        let doc = train.flow.sim.world().doc(&KIND, &id).expect("the entry").doc.clone();
        assert_eq!(
            doc["last_actions"],
            serde_json::json!([{"action": "park", "reason": "destination.protected_refused"}])
        );
        // The destination moves and time passes: nothing retries the merge, nothing is journaled for the entry.
        let events = train.events_of(&id);
        for _ in 0..50 {
            train.forge.move_destination();
            train.round();
        }
        assert_eq!(
            train.forge.merge_attempts.get("card-protected"),
            Some(&1),
            "never retried"
        );
        assert_eq!(train.events_of(&id), events);
        assert_eq!(
            train.owner_actions, 0,
            "nothing asked the owner twice or acted for them"
        );
        // The owner lifts the protection and takes the one action the stop offers: the entry lands.
        train.forge.protected = false;
        train.owner_resume(&id).expect("a parked entry resumes");
        settle(&mut train, 200);
        assert_eq!(train.entry(&id).state, LandingState::Landed);
        assert_eq!(train.owner_actions, 1, "one owner action");
        assert_eq!(train.forge.merged, vec!["card-protected".to_string()]);
        assert!(train.forge.failed_steps.is_empty());
        train.flow.check_all();
    }
}
