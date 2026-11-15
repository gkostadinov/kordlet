//! The monthly sealed audit (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! Every [`AUDIT_EVERY_DAYS`] days the champion of a scope is scored on the sealed set against its ancestor of 30
//! days earlier (the champion that was in force then). If it is worse, the scope reverts to the best sealed-scored
//! kit of its lineage, promotions pause in that scope, and the loop raises its one needs-you item
//! (`eval.audit_failed`). A lineage that only overfits the gate shows up here: better on the gate, worse on cards it
//! never saw. A kit without a sealed score is never compared: the audit keeps the incumbent and says why.
//!
//! The audit acts only in `auto` ([`crate::modes::serving`]); in `off`, `observe` and `shadow` it does nothing,
//! records nothing and raises nothing. The revert is one journaled pointer move (`crate::rollback::revert_to`).

use kordlet_domain::command::kit::Cmd;
use kordlet_types::events::eval::{AuditFailed, EvalEvent};
use kordlet_types::{Event, NewEvent, TsUs};

use crate::canary::set_paused;
use crate::modes::{Inert, Mode, serving};
use crate::rollback::{ACTOR, Pointer, revert_to, short};
use crate::store::{EvalStore, StoreError};

/// How often a scope is audited, and how far back its ancestor is.
pub const AUDIT_EVERY_DAYS: i64 = 30;
const DAY_US: i64 = 86_400_000_000;
const LAST_AUDIT: &str = "loop:audit:";

/// One kit of a scope's champion lineage.
#[derive(Debug, Clone, PartialEq)]
pub struct Ancestor {
    pub kit: String,
    /// When it became the champion.
    pub since_us: i64,
    /// Its success rate on the sealed set, when it was scored there.
    pub sealed: Option<f64>,
}

/// What the audit decided.
#[derive(Debug, Clone, PartialEq)]
pub enum AuditResult {
    Keep {
        why: String,
    },
    Revert {
        champion: String,
        ancestor: String,
        to: String,
        champion_score: f64,
        ancestor_score: f64,
        needs_you: String,
    },
}

/// Audits a lineage, oldest first, the champion last, at `now_us`.
pub fn audit(scope: &str, lineage: &[Ancestor], now_us: i64) -> AuditResult {
    let keep = |why: &str| AuditResult::Keep { why: why.to_string() };
    let Some(champion) = lineage.last() else {
        return keep("the scope has no champion");
    };
    let cutoff = now_us - AUDIT_EVERY_DAYS * DAY_US;
    let Some(ancestor) = lineage[..lineage.len() - 1].iter().rev().find(|a| a.since_us <= cutoff) else {
        return keep("the champion has no ancestor of 30 days earlier");
    };
    if champion.since_us <= cutoff || ancestor.kit == champion.kit {
        return keep("the champion has not changed in 30 days");
    }
    let (Some(now), Some(before)) = (finite(champion.sealed), finite(ancestor.sealed)) else {
        return keep("the champion or its ancestor has no sealed score; nothing is compared");
    };
    if now >= before {
        return keep("the champion scores at least its ancestor on the sealed set");
    }
    // The best sealed-scored kit of the lineage other than the champion; the more recent one on a tie.
    let best = lineage[..lineage.len() - 1]
        .iter()
        .filter_map(|a| finite(a.sealed).map(|s| (a, s)))
        .fold(None::<(&Ancestor, f64)>, |best, (a, s)| match best {
            Some((_, b)) if b > s => best,
            _ => Some((a, s)),
        })
        .map_or(ancestor, |(a, _)| a);
    AuditResult::Revert {
        needs_you: format!(
            "The monthly sealed audit found kit {} in {scope} scoring {:.0}% on cases it never saw, below the {:.0}% of kit {} that was in force 30 days ago. Kordlet reverted {scope} to kit {} and paused its promotions until you look.",
            short(&champion.kit),
            100.0 * now,
            100.0 * before,
            short(&ancestor.kit),
            short(&best.kit),
        ),
        champion: champion.kit.clone(),
        ancestor: ancestor.kit.clone(),
        to: best.kit.clone(),
        champion_score: now,
        ancestor_score: before,
    }
}

fn finite(x: Option<f64>) -> Option<f64> {
    x.filter(|v| v.is_finite())
}

/// What one audit run produced for the caller to journal.
#[derive(Debug, Clone, PartialEq)]
pub enum AuditRun {
    /// The last audit of the scope was less than 30 days ago.
    NotDue,
    Done(Box<AuditDone>),
}

/// An audit that ran.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditDone {
    pub result: AuditResult,
    /// The revert: one pointer move (`None` when the pointer moved since and the move was refused).
    pub revert: Option<Cmd>,
    /// The needs-you item, `eval.audit_failed` on `eval:audit:<scope>`.
    pub needs_you: Option<NewEvent>,
}

/// Runs the scope's audit when it is due: decides, and on a failure records the pause in `store` and answers the
/// revert and the needs-you item to journal. Inert outside `auto`.
pub fn run(
    store: &EvalStore,
    pointer: &Pointer,
    lineage: &[Ancestor],
    mode: Mode,
    now: TsUs,
) -> Result<AuditRun, AuditError> {
    serving(mode)?;
    let scope = pointer.scope.as_str();
    let key = format!("{LAST_AUDIT}{scope}");
    let last = store
        .facts(&key)
        .into_iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse::<i64>().ok());
    if last.is_some_and(|t| now.0 - t < AUDIT_EVERY_DAYS * DAY_US) {
        return Ok(AuditRun::NotDue);
    }
    store.record_fact(&key, &now.0.to_string())?;
    let result = audit(scope, lineage, now.0);
    let AuditResult::Revert {
        champion,
        ancestor,
        to,
        champion_score,
        ancestor_score,
        needs_you,
    } = &result
    else {
        return Ok(AuditRun::Done(Box::new(AuditDone {
            result,
            revert: None,
            needs_you: None,
        })));
    };
    set_paused(store, scope, true)?;
    let revert = revert_to(pointer, Some(to.clone()), needs_you, mode).ok();
    let event = NewEvent {
        stream: format!("eval:audit:{scope}"),
        event: Event::Eval(EvalEvent::AuditFailed(AuditFailed {
            scope: scope.to_string(),
            champion: champion.clone(),
            ancestor: ancestor.clone(),
            reverted_to: to.clone(),
            champion_score: *champion_score,
            ancestor_score: *ancestor_score,
            needs_you: needs_you.clone(),
            at_us: now.0,
        })),
        actor: ACTOR.into(),
        cause: None,
        corr: None,
    };
    Ok(AuditRun::Done(Box::new(AuditDone {
        result,
        revert,
        needs_you: Some(event),
    })))
}

/// Why an audit did not run.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error(transparent)]
    Inert(#[from] Inert),
    #[error(transparent)]
    Store(#[from] StoreError),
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
    use super::*;
    use crate::canary::paused;
    use crate::rollback::journal::Kits;

    const DAY: i64 = DAY_US;

    fn kit(c: char) -> String {
        c.to_string().repeat(64)
    }

    /// A lineage promoted every 20 days whose gate scores rose at every step while its sealed scores, on cards no
    /// stage ever saw, peaked at k2 and fell: it overfits the gate.
    fn overfit() -> (Vec<Ancestor>, Vec<f64>) {
        let sealed = [0.62, 0.66, 0.61, 0.57];
        let gate = vec![0.60, 0.68, 0.74, 0.81];
        let lineage = ['1', '2', '3', '4']
            .iter()
            .enumerate()
            .map(|(i, c)| Ancestor {
                kit: kit(*c),
                since_us: (i as i64) * 20 * DAY,
                sealed: Some(sealed[i]),
            })
            .collect();
        (lineage, gate)
    }

    #[test]
    fn a_lineage_that_only_overfits_the_gate_is_reverted_to_its_best_sealed_ancestor() {
        let (lineage, gate) = overfit();
        assert!(gate.windows(2).all(|w| w[1] > w[0]), "every promotion passed the gate");
        // At day 70 the champion is k4 (since day 60); 30 days earlier, day 40, k3 was in force.
        match audit("project:demo", &lineage, 70 * DAY) {
            AuditResult::Revert {
                champion,
                ancestor,
                to,
                needs_you,
                ..
            } => {
                assert_eq!((champion, ancestor, to.clone()), (kit('4'), kit('3'), kit('2')));
                assert!(needs_you.contains("paused its promotions"), "{needs_you}");
                assert!(needs_you.contains("57%") && needs_you.contains("61%"), "{needs_you}");
            }
            other => panic!("{other:?}"),
        }
        // A lineage that improves on sealed cases too is kept.
        let mut honest = lineage.clone();
        honest[3].sealed = Some(0.7);
        assert!(matches!(
            audit("project:demo", &honest, 70 * DAY),
            AuditResult::Keep { .. }
        ));
        // Without a sealed score nothing is compared.
        let mut unscored = lineage.clone();
        unscored[3].sealed = None;
        assert!(matches!(
            audit("project:demo", &unscored, 70 * DAY),
            AuditResult::Keep { .. }
        ));
        // No ancestor of 30 days earlier yet.
        assert!(matches!(
            audit("project:demo", &lineage[..2], 25 * DAY),
            AuditResult::Keep { .. }
        ));
    }

    fn promote(kits: &mut Kits, variant: String, now: i64) {
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some(variant),
                reason: "promoted".into(),
                cause: None,
                by: ACTOR.into(),
                expect_latest_us: None,
            },
            now,
        )
        .unwrap();
    }

    #[test]
    fn a_failed_audit_reverts_in_one_move_pauses_promotions_and_raises_the_one_needs_you_item() {
        let dir = tempfile::tempdir().unwrap();
        let store = EvalStore::open(
            dir.path(),
            crate::modes::Custody::SharedUser,
            crate::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap();
        let (lineage, _) = overfit();
        let mut kits = Kits::new();
        for a in &lineage {
            promote(&mut kits, a.kit.clone(), a.since_us + 1);
        }
        let pointer = kits.pointer("project:demo");
        // In observe (and off, and shadow) the audit does nothing at all.
        for mode in [Mode::Off, Mode::Observe, Mode::Shadow] {
            assert!(matches!(
                run(&store, &pointer, &lineage, mode, TsUs(70 * DAY)),
                Err(AuditError::Inert(_))
            ));
        }
        assert!(!paused(&store, "project:demo"));
        assert!(store.facts("loop:audit:").is_empty(), "nothing recorded");
        let AuditRun::Done(done) = run(&store, &pointer, &lineage, Mode::Auto, TsUs(70 * DAY)).unwrap() else {
            panic!("due");
        };
        let AuditDone {
            result,
            revert,
            needs_you,
        } = *done;
        assert!(matches!(result, AuditResult::Revert { .. }));
        assert!(paused(&store, "project:demo"), "promotions pause");
        let before = kits.journaled.len();
        kits.submit(revert.expect("a revert"), 70 * DAY).unwrap();
        assert_eq!(kits.journaled.len(), before + 1, "one journaled pointer move");
        assert_eq!(kits.pointer("project:demo").champion, Some(kit('2')));
        let Event::Eval(EvalEvent::AuditFailed(item)) = needs_you.unwrap().event else {
            panic!("the needs-you item");
        };
        assert_eq!((item.reverted_to, item.champion), (kit('2'), kit('4')));
        // The next audit is a month later; a paused scope starts no canary.
        assert_eq!(
            run(
                &store,
                &kits.pointer("project:demo"),
                &lineage,
                Mode::Auto,
                TsUs(80 * DAY)
            )
            .unwrap(),
            AuditRun::NotDue
        );
        assert_eq!(
            crate::canary::Rollout::start(
                &kits.pointer("project:demo"),
                &kit('5'),
                &crate::gate::GateDecision::Pass { reasons: vec![] },
                &[],
                Mode::Auto,
                paused(&store, "project:demo"),
                TsUs(80 * DAY),
            )
            .map(|_| ()),
            Err(crate::canary::NotStarted::Paused)
        );
    }
}
