//! The landing train: a moved destination is a queue state, not a failure (`ARCHITECTURE.md` 4.7). Flag
//! `LandingTrain`.
//!
//! Each verified card becomes a [`LandingEntry`] on its target's [`Train`]. An entry re-integrates its verified delta
//! onto the target's current head, runs the full trusted command set, and only then enters the critical section
//! (push, pull request, checks, merge, proof). A target has at most one entry in its critical section. When the
//! destination moves before the merge, the entry goes back to integrating: a quick iteration (budget 12). A conflict
//! hands the delta to the lead session (an agent integration, budget 4). A spent budget parks the entry with
//! `destination.churn`; a protected-branch refusal parks it with one owner action and is never retried. A
//! re-integration whose patch is line-identical to the reviewed one keeps the review.
//!
//! [`advance_landing`] is pure: an entry, an observation, and the next state with the actions to perform. The
//! landing service performs the actions. This file is a frozen safety surface (`frozen.d/`).

use serde::{Deserialize, Serialize};

/// Quick iterations (a moved destination re-integrated cleanly) per card.
pub const QUICK_ITERATIONS: u32 = 12;
/// Agent integrations (a conflict handed to the lead session) per card.
pub const AGENT_INTEGRATIONS: u32 = 4;

/// Where an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandingState {
    Queued,
    Integrating,
    Testing,
    /// Tested on the current target head; waiting for the critical section.
    Ready,
    Pushing,
    PrOpen,
    WaitingChecks,
    Merging,
    Proving,
    Landed,
    /// Handed to the lead session to resolve a conflict.
    Conflict,
    Parked,
    Ejected,
}

impl LandingState {
    /// Push, pull request, checks, merge and proof: one entry per target at a time.
    pub fn is_critical(self) -> bool {
        matches!(
            self,
            LandingState::Pushing
                | LandingState::PrOpen
                | LandingState::WaitingChecks
                | LandingState::Merging
                | LandingState::Proving
        )
    }

    pub fn is_final(self) -> bool {
        matches!(self, LandingState::Landed | LandingState::Ejected)
    }
}

/// One card's way onto its target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingEntry {
    pub id: String,
    pub card_id: String,
    pub target: String,
    /// The target head the delta is integrated on.
    pub base: String,
    /// The integrated head.
    pub head: String,
    pub iteration: u32,
    pub agent_integrations: u32,
    /// Whether the current integration carries the earlier review (its patch is line-identical).
    pub review_carried: bool,
    pub state: LandingState,
    #[serde(default)]
    pub park_reason: Option<String>,
}

impl LandingEntry {
    pub fn new(id: &str, card_id: &str, target: &str, base: &str, head: &str) -> LandingEntry {
        LandingEntry {
            id: id.into(),
            card_id: card_id.into(),
            target: target.into(),
            base: base.into(),
            head: head.into(),
            iteration: 0,
            agent_integrations: 0,
            review_carried: true,
            state: LandingState::Queued,
            park_reason: None,
        }
    }
}

/// What the landing service saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LandingObservation {
    /// The target's head now.
    TargetHead {
        head: String,
    },
    /// The delta was re-applied on `base`; `conflict` when it did not apply; `line_identical` when the patch equals
    /// the reviewed one.
    Integrated {
        base: String,
        head: String,
        conflict: bool,
        line_identical: bool,
    },
    TestsPassed,
    TestsFailed,
    Pushed,
    PrOpened {
        number: u64,
    },
    ChecksPassed,
    ChecksFailed,
    Merged {
        commit: String,
    },
    /// The merge was refused: `protected` when branch protection refused it.
    MergeRefused {
        protected: bool,
    },
    Proved {
        ok: bool,
    },
    /// The lead session resolved a conflict and the delta is ready to integrate again.
    LeadResolved,
}

/// What the service must do next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LandingAction {
    Observe,
    Integrate { onto: String },
    RunTrustedTests,
    Push,
    OpenOrUpdatePr,
    WaitChecks,
    MergePr,
    Prove,
    ResumeLead { conflict: String },
    Eject { reason: String },
    Park { reason: String },
}

fn park(entry: &mut LandingEntry, reason: &str) -> Vec<LandingAction> {
    entry.state = LandingState::Parked;
    entry.park_reason = Some(reason.to_string());
    vec![LandingAction::Park {
        reason: reason.to_string(),
    }]
}

/// The destination moved under an entry: integrate again, if the quick budget allows.
fn moved(entry: &mut LandingEntry, onto: &str) -> Vec<LandingAction> {
    if entry.iteration >= QUICK_ITERATIONS {
        return park(entry, "destination.churn");
    }
    entry.iteration += 1;
    entry.state = LandingState::Integrating;
    vec![LandingAction::Integrate { onto: onto.to_string() }]
}

/// Advances one entry by one observation. `may_enter` is whether the entry may enter its target's critical section
/// now (the train's answer, [`Train::may_enter`]).
pub fn advance_landing(entry: &mut LandingEntry, obs: &LandingObservation, may_enter: bool) -> Vec<LandingAction> {
    use LandingObservation as O;
    use LandingState as S;
    if entry.state.is_final() || entry.state == S::Parked {
        return Vec::new();
    }
    match (entry.state, obs) {
        // In the critical section a head change before the merge sends the entry back to integration.
        (S::Pushing | S::PrOpen | S::WaitingChecks, O::TargetHead { head }) if *head != entry.base => {
            moved(entry, head)
        }
        // Waiting its turn, an entry does not chase the head: it integrates again once it may enter, so waiting
        // spends no iteration.
        (S::Queued | S::Ready | S::Testing, O::TargetHead { head }) if *head != entry.base => {
            if may_enter {
                moved(entry, head)
            } else {
                vec![LandingAction::Observe]
            }
        }
        (S::Queued, O::TargetHead { .. }) => {
            entry.state = S::Testing;
            vec![LandingAction::RunTrustedTests]
        }
        (
            S::Integrating,
            O::Integrated {
                base,
                head,
                conflict,
                line_identical,
            },
        ) => {
            if *conflict {
                if entry.agent_integrations >= AGENT_INTEGRATIONS {
                    return park(entry, "destination.churn");
                }
                entry.agent_integrations += 1;
                entry.state = S::Conflict;
                return vec![LandingAction::ResumeLead { conflict: base.clone() }];
            }
            entry.base = base.clone();
            entry.head = head.clone();
            entry.review_carried = *line_identical;
            entry.state = S::Testing;
            // The full trusted command set runs on every re-integration.
            vec![LandingAction::RunTrustedTests]
        }
        (S::Conflict, O::LeadResolved) => {
            entry.state = S::Integrating;
            vec![LandingAction::Integrate {
                onto: entry.base.clone(),
            }]
        }
        (S::Testing, O::TestsPassed) => {
            entry.state = S::Ready;
            if may_enter {
                entry.state = S::Pushing;
                vec![LandingAction::Push]
            } else {
                vec![LandingAction::Observe]
            }
        }
        (S::Testing, O::TestsFailed) => {
            entry.state = S::Ejected;
            vec![LandingAction::Eject {
                reason: "trusted tests failed on the integrated head".into(),
            }]
        }
        (S::Ready, O::TargetHead { .. }) if may_enter => {
            entry.state = S::Pushing;
            vec![LandingAction::Push]
        }
        (S::Ready, O::TargetHead { .. }) => vec![LandingAction::Observe],
        // The remote refused the push itself (branch protection, permissions): one owner action, never retried.
        (S::Pushing, O::MergeRefused { protected: true }) => park(entry, "destination.protected_refused"),
        (S::Pushing, O::MergeRefused { protected: false }) => park(entry, "destination.push_refused"),
        (S::Pushing, O::Pushed) => {
            entry.state = S::PrOpen;
            vec![LandingAction::OpenOrUpdatePr]
        }
        (S::PrOpen, O::PrOpened { .. }) => {
            entry.state = S::WaitingChecks;
            vec![LandingAction::WaitChecks]
        }
        (S::WaitingChecks, O::ChecksPassed) => {
            entry.state = S::Merging;
            vec![LandingAction::MergePr]
        }
        (S::WaitingChecks, O::ChecksFailed) => {
            entry.state = S::Ejected;
            vec![LandingAction::Eject {
                reason: "required checks failed".into(),
            }]
        }
        (S::Merging, O::Merged { .. }) => {
            entry.state = S::Proving;
            vec![LandingAction::Prove]
        }
        (S::Merging, O::MergeRefused { protected: true }) => park(entry, "destination.protected_refused"),
        (S::Merging, O::MergeRefused { protected: false }) => moved(entry, &entry.base.clone()),
        (S::Proving, O::Proved { ok: true }) => {
            entry.state = S::Landed;
            Vec::new()
        }
        (S::Proving, O::Proved { ok: false }) => park(entry, "effect.outcome_unknown"),
        // Anything else is not this state's business: look again.
        _ => vec![LandingAction::Observe],
    }
}

/// A target's queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Train {
    pub target: String,
    /// In queue order.
    pub entries: Vec<LandingEntry>,
}

impl Train {
    /// Whether entry `id` may enter the critical section: nobody else is in it, and it is the first entry in queue
    /// order that has neither landed nor been parked or ejected and is not with the lead session resolving a
    /// conflict (an entry in conflict rejoins at its place when the lead resolves it). Entries behind it wait without
    /// chasing the head.
    pub fn may_enter(&self, id: &str) -> bool {
        if self.entries.iter().any(|e| e.id != id && e.state.is_critical()) {
            return false;
        }
        self.entries
            .iter()
            .find(|e| !e.state.is_final() && !matches!(e.state, LandingState::Parked | LandingState::Conflict))
            .is_some_and(|e| e.id == id)
    }

    /// The entries in the critical section (at most one).
    pub fn critical(&self) -> Vec<&LandingEntry> {
        self.entries.iter().filter(|e| e.state.is_critical()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> LandingEntry {
        let mut e = LandingEntry::new("land-1", "card-1", "acme/demo#main", "b0", "h0");
        e.state = LandingState::Queued;
        e
    }

    #[test]
    fn a_moved_destination_is_an_iteration_not_a_failure_and_churn_parks() {
        let mut e = entry();
        let actions = advance_landing(&mut e, &LandingObservation::TargetHead { head: "b1".into() }, true);
        assert_eq!(actions, vec![LandingAction::Integrate { onto: "b1".into() }]);
        assert_eq!(e.iteration, 1);
        for i in 1..QUICK_ITERATIONS {
            e.state = LandingState::WaitingChecks;
            advance_landing(
                &mut e,
                &LandingObservation::TargetHead {
                    head: format!("b{}", i + 1),
                },
                true,
            );
        }
        assert_eq!(e.iteration, QUICK_ITERATIONS);
        e.state = LandingState::WaitingChecks;
        let parked = advance_landing(&mut e, &LandingObservation::TargetHead { head: "bx".into() }, true);
        assert_eq!(
            parked,
            vec![LandingAction::Park {
                reason: "destination.churn".into()
            }]
        );
    }

    #[test]
    fn a_protected_refusal_parks_once_and_is_never_retried() {
        let mut e = entry();
        e.state = LandingState::Merging;
        assert_eq!(
            advance_landing(&mut e, &LandingObservation::MergeRefused { protected: true }, true),
            vec![LandingAction::Park {
                reason: "destination.protected_refused".into()
            }]
        );
        assert!(advance_landing(&mut e, &LandingObservation::TargetHead { head: "b9".into() }, true).is_empty());
    }

    #[test]
    fn conflicts_go_to_the_lead_four_times_then_park_and_a_reintegration_reruns_the_tests() {
        let mut e = entry();
        for n in 0..AGENT_INTEGRATIONS {
            e.state = LandingState::Integrating;
            let a = advance_landing(
                &mut e,
                &LandingObservation::Integrated {
                    base: "b1".into(),
                    head: "h1".into(),
                    conflict: true,
                    line_identical: false,
                },
                true,
            );
            assert!(matches!(a[0], LandingAction::ResumeLead { .. }), "{n}");
        }
        e.state = LandingState::Integrating;
        let a = advance_landing(
            &mut e,
            &LandingObservation::Integrated {
                base: "b1".into(),
                head: "h1".into(),
                conflict: true,
                line_identical: false,
            },
            true,
        );
        assert!(matches!(a[0], LandingAction::Park { .. }));
        let mut clean = entry();
        clean.state = LandingState::Integrating;
        let a = advance_landing(
            &mut clean,
            &LandingObservation::Integrated {
                base: "b2".into(),
                head: "h2".into(),
                conflict: false,
                line_identical: true,
            },
            true,
        );
        assert_eq!(a, vec![LandingAction::RunTrustedTests]);
        assert!(clean.review_carried);
    }

    /// A tiny world: a forge whose target head moves every 30 simulated seconds, and a service that performs actions.
    struct Sim {
        target_head: u64,
        clock_s: u64,
        merged: Vec<String>,
        failed_steps: u32,
    }

    impl Sim {
        fn head(&self) -> String {
            format!("b{}", self.target_head)
        }
        fn tick(&mut self, s: u64) {
            let before = self.clock_s / 30;
            self.clock_s += s;
            self.target_head += self.clock_s / 30 - before;
        }
        /// Performs one action for one entry and returns the observation it produces.
        fn perform(&mut self, entry: &LandingEntry, action: &LandingAction) -> LandingObservation {
            // Steps of different entries run in parallel; the clock moves once per round (`tick` in the loop).
            match action {
                LandingAction::Observe => LandingObservation::TargetHead { head: self.head() },
                LandingAction::Integrate { .. } => LandingObservation::Integrated {
                    base: self.head(),
                    head: format!("{}+{}", self.head(), entry.card_id),
                    conflict: false,
                    line_identical: true,
                },
                LandingAction::RunTrustedTests => LandingObservation::TestsPassed,
                LandingAction::Push => {
                    if entry.base != self.head() {
                        return LandingObservation::TargetHead { head: self.head() };
                    }
                    LandingObservation::Pushed
                }
                LandingAction::OpenOrUpdatePr => LandingObservation::PrOpened { number: 1 },
                LandingAction::WaitChecks => LandingObservation::ChecksPassed,
                LandingAction::MergePr => {
                    // A merge is refused when the destination moved since the entry's base (not a failed step: the
                    // entry integrates again).
                    if entry.base != self.head() {
                        return LandingObservation::MergeRefused { protected: false };
                    }
                    self.merged.push(entry.card_id.clone());
                    // The merge itself moves the destination.
                    self.target_head += 1;
                    LandingObservation::Merged { commit: self.head() }
                }
                LandingAction::Prove => LandingObservation::Proved { ok: true },
                LandingAction::Eject { .. } => {
                    self.failed_steps += 1;
                    LandingObservation::TestsFailed
                }
                LandingAction::ResumeLead { .. } => LandingObservation::LeadResolved,
                LandingAction::Park { .. } => LandingObservation::TargetHead { head: self.head() },
            }
        }
    }

    #[test]
    #[allow(clippy::needless_range_loop)] // `pending` and the train's entries are parallel vectors
    fn twenty_cards_land_on_a_branch_that_moves_every_30_seconds_with_no_failed_step_and_one_pusher() {
        let mut sim = Sim {
            target_head: 0,
            clock_s: 0,
            merged: Vec::new(),
            failed_steps: 0,
        };
        let mut train = Train {
            target: "acme/demo#main".into(),
            entries: (0..20)
                .map(|i| LandingEntry::new(&format!("land-{i}"), &format!("card-{i}"), "acme/demo#main", "b0", "h"))
                .collect(),
        };
        let mut pending: Vec<Vec<LandingAction>> = vec![vec![LandingAction::Observe]; 20];
        for _round in 0..5000 {
            if train
                .entries
                .iter()
                .all(|e| e.state.is_final() || e.state == LandingState::Parked)
            {
                break;
            }
            sim.tick(3);
            for i in 0..train.entries.len() {
                let Some(action) = pending[i].first().cloned() else {
                    pending[i] = vec![LandingAction::Observe];
                    continue;
                };
                let obs = sim.perform(&train.entries[i], &action);
                let may_enter = train.may_enter(&train.entries[i].id.clone());
                let mut e = train.entries[i].clone();
                let next = advance_landing(&mut e, &obs, may_enter);
                train.entries[i] = e;
                pending[i] = next;
                assert!(train.critical().len() <= 1, "two entries in the critical section");
            }
        }
        let landed = train.entries.iter().filter(|e| e.state == LandingState::Landed).count();
        let parked: Vec<(String, u32, u32, Option<String>)> = train
            .entries
            .iter()
            .filter(|e| e.state == LandingState::Parked)
            .map(|e| {
                (
                    e.card_id.clone(),
                    e.iteration,
                    e.agent_integrations,
                    e.park_reason.clone(),
                )
            })
            .collect();
        assert_eq!(landed + parked.len(), 20);
        assert_eq!(sim.failed_steps, 0);
        assert_eq!(landed, 20, "every card lands despite the churn; parked: {parked:?}");
    }

    #[test]
    fn a_refused_push_parks_and_a_conflict_does_not_hold_the_queue_head() {
        let mut e = entry();
        e.state = LandingState::Pushing;
        let actions = advance_landing(&mut e, &LandingObservation::MergeRefused { protected: true }, true);
        assert_eq!(e.state, LandingState::Parked);
        assert_eq!(
            actions,
            [LandingAction::Park {
                reason: "destination.protected_refused".into()
            }]
        );
        let mut first = LandingEntry::new("land-1", "card-1", "t", "b0", "h1");
        first.state = LandingState::Conflict;
        let second = LandingEntry::new("land-2", "card-2", "t", "b0", "h2");
        let train = Train {
            target: "t".into(),
            entries: vec![first, second],
        };
        assert!(train.may_enter("land-2"), "the entry behind a conflict goes on");
        assert!(!train.may_enter("land-1"));
    }
}
