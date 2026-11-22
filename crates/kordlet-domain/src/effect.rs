//! The effect ledger and read-back reconciliation (`ARCHITECTURE.md` 4.8). Flag `EffectReconcile`.
//!
//! An effect is anything that changes the world outside a workspace: a push, a merge, a deploy. Its life is
//! `intended` (written before anything is sent) → `permitted` (a single-use permit bound to the payload hash) →
//! `executing` (performed once) → `confirmed` only by read-back. When the answer is lost the effect is `unknown` and
//! is reconciled by reading the world back on a schedule (immediately, 30 s, 2 min, 10 min):
//!
//! - observed done, with exact identity (ref and tree, PR number and merge commit, the revision the health URL
//!   reports) → `confirmed`;
//! - provably not done (the ref unchanged, no PR, the old revision serving) → `absent`, which permits a new effect
//!   with a new idempotency key;
//! - anything else → `unverifiable`, the `owner.unverifiable` stop. A 403 or a refused connection from a health URL is
//!   never read as "the old revision serves": it is `effect.health_unverified` with the cause
//!   `address_not_allowlisted`.
//!
//! Nothing here ever replays an uncertain outcome: an `unknown` effect never goes back to `executing`, and one
//! idempotency key executes at most once. This file is a frozen safety surface (`frozen.d/`).

use serde::{Deserialize, Serialize};

/// The read-back schedule, seconds after the effect became unknown.
pub const SCHEDULE_S: [i64; 4] = [0, 30, 120, 600];
/// The first read of the schedule whose `absent` is taken (two minutes in): an answer lost on its way can still land
/// in the first seconds (a pull request the forge creates after the client gave up), so an earlier "nothing there"
/// is not yet proof. A confirmation is taken at any read.
pub const ABSENT_FROM_READ: usize = 2;

/// An effect's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectState {
    Intended,
    Permitted,
    Executing,
    Confirmed,
    Failed,
    Unknown,
    Reconciling,
    Absent,
    Unverifiable,
}

impl EffectState {
    pub const ALL: [EffectState; 9] = [
        EffectState::Intended,
        EffectState::Permitted,
        EffectState::Executing,
        EffectState::Confirmed,
        EffectState::Failed,
        EffectState::Unknown,
        EffectState::Reconciling,
        EffectState::Absent,
        EffectState::Unverifiable,
    ];

    /// No further transition.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            EffectState::Confirmed | EffectState::Failed | EffectState::Absent | EffectState::Unverifiable
        )
    }

    /// Whether moving to `to` is allowed. `unknown` and `reconciling` never lead back to `executing`.
    pub fn may_become(self, to: EffectState) -> bool {
        use EffectState as S;
        matches!(
            (self, to),
            (S::Intended, S::Permitted)
                | (S::Intended, S::Failed)
                | (S::Permitted, S::Executing)
                | (S::Permitted, S::Failed)
                | (S::Executing, S::Confirmed)
                | (S::Executing, S::Failed)
                | (S::Executing, S::Unknown)
                | (S::Unknown, S::Reconciling)
                | (S::Reconciling, S::Confirmed)
                | (S::Reconciling, S::Absent)
                | (S::Reconciling, S::Unverifiable)
                | (S::Reconciling, S::Unknown)
                | (S::Unverifiable, S::Reconciling)
        )
    }
}

pub use kordlet_types::events::effect::{Expect, Observation};

/// The read-back's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Confirmed,
    Absent,
    /// Not provable either way; `cause` names why (`address_not_allowlisted`, `tree_mismatch`, ...).
    Unverifiable {
        cause: String,
    },
}

/// A full commit id: 40 lowercase hex characters.
fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn unverifiable(cause: &str) -> Verdict {
    Verdict::Unverifiable {
        cause: cause.to_string(),
    }
}

/// Reads an observation against what the effect expected. Identity must match exactly; `absent` needs proof.
pub fn reconcile(expect: &Expect, seen: &Observation) -> Verdict {
    match (expect, seen) {
        (
            Expect::Ref { head, tree, before, .. },
            Observation::Ref {
                head: seen_head,
                tree: seen_tree,
            },
        ) => match seen_head {
            // The commit hash fixes the tree: a probe that could not read the tree confirms on the exact head; one that
            // read a different tree is unverifiable.
            Some(h) if h == head => match seen_tree {
                Some(t) if t != tree => unverifiable("tree_mismatch"),
                _ => Verdict::Confirmed,
            },
            // Unchanged from before: provably not pushed.
            Some(h) if before.as_deref() == Some(h.as_str()) => Verdict::Absent,
            None if before.is_none() => Verdict::Absent,
            _ => unverifiable("ref_moved_elsewhere"),
        },
        (
            Expect::Pr { merge_commit, head, .. },
            Observation::Pr {
                found,
                merged,
                merge_commit: seen,
                head: seen_head,
                ..
            },
        ) => {
            // An effect that names the verified head (written before the merge ran, so its merge commit is unknown)
            // is confirmed only by a merged pull request of exactly that head; a pull request of another head is not
            // this effect.
            if *found
                && let Some(head) = head
                && seen_head.as_deref() != Some(head.as_str())
            {
                return unverifiable("pr_head_mismatch");
            }
            match (found, merged, seen) {
                (false, _, _) => Verdict::Absent,
                (true, true, Some(c)) if merge_commit.is_empty() && head.is_some() && is_commit(c) => {
                    Verdict::Confirmed
                }
                (true, true, Some(c)) if !merge_commit.is_empty() && c == merge_commit => Verdict::Confirmed,
                (true, true, _) => unverifiable("merged_with_another_commit"),
                (true, false, _) => unverifiable("pr_open_not_merged"),
            }
        }
        (Expect::Health { revision, previous, .. }, Observation::Health { status, revision: seen }) => {
            if *status == 403 || *status == 401 {
                return unverifiable("address_not_allowlisted");
            }
            if !(200..300).contains(status) {
                return unverifiable("health_error");
            }
            match seen {
                Some(r) if r == revision => Verdict::Confirmed,
                Some(r) if previous.as_deref() == Some(r.as_str()) => Verdict::Absent,
                _ => unverifiable("unexpected_revision"),
            }
        }
        // A custody effect (P8-02): the custody process makes the intent record before anything is sent and never acts
        // on an expired permit, so no intent once the permit expired is proof that nothing ran. A passed outcome
        // receipt (or an observation's, whose rules all held) confirms; an unknown or missing outcome is confirmed
        // only by an observation in which every expect rule holds.
        (
            Expect::Custody { .. },
            Observation::Custody {
                intent,
                permit_expired,
                receipt_status,
                rules_hold,
                ..
            },
        ) => match (intent, receipt_status.as_deref(), rules_hold) {
            (false, _, _) if *permit_expired => Verdict::Absent,
            (false, _, _) => unverifiable("permit_still_valid"),
            (true, Some("passed" | "observed"), _) => Verdict::Confirmed,
            (true, Some("failed"), _) => unverifiable("effect_failed"),
            (true, Some("not_matched"), _) => unverifiable("postcondition_not_observed"),
            (true, _, Some(true)) => Verdict::Confirmed,
            (true, _, Some(false)) => unverifiable("postcondition_not_observed"),
            (true, _, None) => unverifiable("outcome_unknown"),
        },
        // The node that may ask was never reached: nothing is known of the address, and the cause says so.
        (_, Observation::NodeUnreachable { .. }) => unverifiable("node_unreachable"),
        // The node was reached and refused to ask; or no node may ask at all. Each has its own owner action.
        (_, Observation::NodeRefused { .. }) => unverifiable("probe_refused"),
        (_, Observation::OriginUnresolved { .. }) => unverifiable("origin_unresolved"),
        (Expect::Health { .. }, Observation::Unreachable { .. }) => unverifiable("address_not_allowlisted"),
        (_, Observation::Unreachable { .. }) => unverifiable("probe_unreachable"),
        _ => unverifiable("probe_kind_mismatch"),
    }
}

/// The state a reconciliation leaves: confirmed, absent or unverifiable.
pub fn state_of(verdict: &Verdict) -> EffectState {
    match verdict {
        Verdict::Confirmed => EffectState::Confirmed,
        Verdict::Absent => EffectState::Absent,
        Verdict::Unverifiable { .. } => EffectState::Unverifiable,
    }
}

/// Whether a new effect with idempotency key `key` may execute, given the states of earlier effects with the same
/// key: never twice, and never while an earlier one's outcome is uncertain.
pub fn may_execute(earlier: &[EffectState]) -> bool {
    earlier
        .iter()
        .all(|s| matches!(s, EffectState::Failed | EffectState::Intended))
}

/// When the `n`-th read-back of an unknown effect is due (seconds after it became unknown), or `None` once the
/// schedule is spent and the effect stays unverifiable for the owner.
pub fn read_back_at(n: usize) -> Option<i64> {
    SCHEDULE_S.get(n).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_never_executes_again_and_final_states_stay_final() {
        for from in EffectState::ALL {
            for to in EffectState::ALL {
                if from.may_become(to) {
                    assert!(
                        !(matches!(from, EffectState::Unknown | EffectState::Reconciling)
                            && to == EffectState::Executing),
                        "{from:?} -> {to:?}"
                    );
                    if from.is_final() {
                        assert_eq!(
                            (from, to),
                            (EffectState::Unverifiable, EffectState::Reconciling),
                            "only an owner's check again reopens a final state"
                        );
                    }
                }
            }
        }
        // Every path from executing ends in confirmed, absent or unverifiable when the answer is lost.
        assert!(EffectState::Executing.may_become(EffectState::Unknown));
        assert!(EffectState::Unknown.may_become(EffectState::Reconciling));
    }

    #[test]
    fn one_key_executes_at_most_once_and_not_while_an_earlier_outcome_is_uncertain() {
        assert!(may_execute(&[]));
        assert!(may_execute(&[EffectState::Failed]));
        for blocking in [
            EffectState::Executing,
            EffectState::Confirmed,
            EffectState::Unknown,
            EffectState::Reconciling,
            EffectState::Unverifiable,
            EffectState::Permitted,
        ] {
            assert!(!may_execute(&[blocking]), "{blocking:?}");
        }
    }

    fn ref_expect() -> Expect {
        Expect::Ref {
            remote: "origin".into(),
            name: "refs/heads/main".into(),
            head: "h2".into(),
            tree: "t2".into(),
            before: Some("h1".into()),
        }
    }

    #[test]
    fn a_ref_needs_both_head_and_tree_and_absent_needs_the_old_head() {
        let seen = |head: Option<&str>, tree: Option<&str>| Observation::Ref {
            head: head.map(str::to_string),
            tree: tree.map(str::to_string),
        };
        assert_eq!(
            reconcile(&ref_expect(), &seen(Some("h2"), Some("t2"))),
            Verdict::Confirmed
        );
        assert_eq!(
            reconcile(&ref_expect(), &seen(Some("h2"), Some("other"))),
            unverifiable("tree_mismatch"),
            "the right ref with a different tree is unverifiable"
        );
        assert_eq!(reconcile(&ref_expect(), &seen(Some("h2"), None)), Verdict::Confirmed);
        assert_eq!(reconcile(&ref_expect(), &seen(Some("h1"), Some("t1"))), Verdict::Absent);
        assert_eq!(
            reconcile(&ref_expect(), &seen(Some("h9"), None)),
            unverifiable("ref_moved_elsewhere")
        );
    }

    // A custody effect is absent only once its permit expired with no intent made; confirmed by a passed receipt or an
    // observation whose rules all hold; anything else is not provable, with a cause the owner can act on.
    #[test]
    fn a_custody_effect_is_absent_only_after_its_permit_expired_without_an_intent() {
        let expect = Expect::Custody {
            nonce: "n1".into(),
            effect_type: "vm.start".into(),
            target: "hv:lab:node:n1".into(),
            rules: vec![],
            expires_at_us: 10,
        };
        let seen = |intent: bool, expired: bool, status: Option<&str>, hold: Option<bool>| Observation::Custody {
            intent,
            permit_expired: expired,
            receipt_status: status.map(str::to_string),
            rules_hold: hold,
            receipt: None,
        };
        assert_eq!(reconcile(&expect, &seen(false, true, None, None)), Verdict::Absent);
        assert_eq!(
            reconcile(&expect, &seen(false, false, None, None)),
            unverifiable("permit_still_valid")
        );
        assert_eq!(
            reconcile(&expect, &seen(true, true, Some("passed"), None)),
            Verdict::Confirmed
        );
        assert_eq!(
            reconcile(&expect, &seen(true, true, Some("failed"), Some(true))),
            unverifiable("effect_failed"),
            "a failed receipt is never confirmed by a fact"
        );
        assert_eq!(
            reconcile(&expect, &seen(true, true, Some("unknown"), Some(true))),
            Verdict::Confirmed
        );
        assert_eq!(
            reconcile(&expect, &seen(true, true, None, Some(false))),
            unverifiable("postcondition_not_observed")
        );
        assert_eq!(
            reconcile(&expect, &seen(true, true, None, None)),
            unverifiable("outcome_unknown")
        );
        assert_eq!(
            reconcile(&ref_expect(), &seen(true, true, Some("passed"), None)),
            unverifiable("probe_kind_mismatch")
        );
    }

    #[test]
    fn a_forbidden_or_refused_health_check_is_never_absent() {
        let expect = Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "r2".into(),
            previous: Some("r1".into()),
        };
        for status in [403, 401] {
            assert_eq!(
                reconcile(&expect, &Observation::Health { status, revision: None }),
                unverifiable("address_not_allowlisted")
            );
        }
        assert_eq!(
            reconcile(
                &expect,
                &Observation::Unreachable {
                    detail: "refused".into()
                }
            ),
            unverifiable("address_not_allowlisted")
        );
        // A node that could not be asked is not an address that refused it.
        assert_eq!(
            reconcile(
                &expect,
                &Observation::NodeUnreachable {
                    node: "edge-1".into(),
                    detail: "not on the link".into()
                }
            ),
            unverifiable("node_unreachable")
        );
        assert_eq!(
            reconcile(
                &expect,
                &Observation::NodeRefused {
                    node: "edge-1".into(),
                    detail: "not enrolled".into()
                }
            ),
            unverifiable("probe_refused")
        );
        assert_eq!(
            reconcile(
                &expect,
                &Observation::OriginUnresolved {
                    detail: "no enrolled environment".into()
                }
            ),
            unverifiable("origin_unresolved")
        );
        assert_eq!(
            reconcile(
                &expect,
                &Observation::Health {
                    status: 200,
                    revision: Some("r1".into())
                }
            ),
            Verdict::Absent
        );
        assert_eq!(
            reconcile(
                &expect,
                &Observation::Health {
                    status: 200,
                    revision: Some("r2".into())
                }
            ),
            Verdict::Confirmed
        );
    }

    #[test]
    fn a_pr_merged_with_another_commit_or_still_open_is_unverifiable() {
        let expect = Expect::Pr {
            repo: "acme/demo".into(),
            number: 7,
            merge_commit: "m1".into(),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        let pr = |found, merged, commit: Option<&str>| Observation::Pr {
            found,
            merged,
            merge_commit: commit.map(str::to_string),
            number: None,
            head: None,
        };
        assert_eq!(reconcile(&expect, &pr(true, true, Some("m1"))), Verdict::Confirmed);
        assert_eq!(reconcile(&expect, &pr(false, false, None)), Verdict::Absent);
        assert!(matches!(
            reconcile(&expect, &pr(true, true, Some("m9"))),
            Verdict::Unverifiable { .. }
        ));
        assert!(matches!(
            reconcile(&expect, &pr(true, false, None)),
            Verdict::Unverifiable { .. }
        ));
        assert_eq!(read_back_at(0), Some(0));
        assert_eq!(read_back_at(3), Some(600));
        assert_eq!(read_back_at(4), None);
    }

    // An uncertain merge does not know its merge commit: the effect names the verified head, and only a merged pull
    // request of exactly that head (with a full merge commit) confirms it. Another head, an open pull request or a
    // merge commit that is not a commit id is unverifiable; no pull request at all is absent.
    #[test]
    fn a_pr_whose_merge_commit_is_unknown_is_read_back_by_its_merged_state_and_head() {
        let head = "b".repeat(40);
        let commit = "c".repeat(40);
        let expect = Expect::Pr {
            repo: "acme/demo".into(),
            number: 0,
            merge_commit: String::new(),
            head: Some(head.clone()),
            source_branch: Some("kordlet/run-1".into()),
            target_branch: Some("main".into()),
        };
        let pr = |found, merged, commit: Option<&str>, seen_head: Option<&str>| Observation::Pr {
            found,
            merged,
            merge_commit: commit.map(str::to_string),
            number: found.then_some(12),
            head: seen_head.map(str::to_string),
        };
        assert_eq!(
            reconcile(&expect, &pr(true, true, Some(&commit), Some(&head))),
            Verdict::Confirmed
        );
        assert_eq!(reconcile(&expect, &pr(false, false, None, None)), Verdict::Absent);
        assert_eq!(
            reconcile(&expect, &pr(true, true, Some(&commit), Some(&"d".repeat(40)))),
            unverifiable("pr_head_mismatch")
        );
        assert_eq!(
            reconcile(&expect, &pr(true, true, Some(&commit), None)),
            unverifiable("pr_head_mismatch"),
            "a probe that did not read the head proves nothing"
        );
        assert_eq!(
            reconcile(&expect, &pr(true, false, None, Some(&head))),
            unverifiable("pr_open_not_merged")
        );
        assert_eq!(
            reconcile(&expect, &pr(true, true, Some("short"), Some(&head))),
            unverifiable("merged_with_another_commit")
        );
        assert_eq!(
            reconcile(&expect, &pr(true, true, None, Some(&head))),
            unverifiable("merged_with_another_commit")
        );
        // An effect with neither a merge commit nor a head is never confirmed.
        let blind = Expect::Pr {
            repo: "acme/demo".into(),
            number: 7,
            merge_commit: String::new(),
            head: None,
            source_branch: None,
            target_branch: None,
        };
        assert!(matches!(
            reconcile(&blind, &pr(true, true, Some(&commit), Some(&head))),
            Verdict::Unverifiable { .. }
        ));
    }
}
