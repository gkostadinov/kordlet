//! The eval ledger (P7-05): planned sessions and rollouts, with the end-of-cycle identity that every planned label
//! was produced exactly once, and a per-case budget a run may not pass (a run over its USD or wall-time budget is
//! stopped and counted unscored). [`MeteredLedger`] holds the eval plane's metered spend to the owner's allowance per
//! window. This file is a frozen safety surface (`frozen.d/`).

use std::collections::BTreeMap;

/// Why a cycle does not balance.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error("label {0} was produced {1} times")]
    Count(String, usize),
    #[error("label {0} was produced but never planned")]
    Unplanned(String),
}

/// A cycle's plan and what it produced.
#[derive(Debug, Default, Clone)]
pub struct Ledger {
    planned: BTreeMap<String, usize>,
}

impl Ledger {
    /// Plans a label before anything runs.
    pub fn plan(&mut self, label: &str) {
        self.planned.entry(label.to_string()).or_insert(0);
    }

    /// Records a produced label.
    pub fn produced(&mut self, label: &str) -> Result<(), LedgerError> {
        let n = self
            .planned
            .get_mut(label)
            .ok_or_else(|| LedgerError::Unplanned(label.to_string()))?;
        *n += 1;
        Ok(())
    }

    /// The end-of-cycle identity: every planned label produced exactly once.
    pub fn close(&self) -> Result<(), LedgerError> {
        for (label, n) in &self.planned {
            if *n != 1 {
                return Err(LedgerError::Count(label.clone(), *n));
            }
        }
        Ok(())
    }
}

/// Whether a run stays within its case budget.
pub fn within_budget(cost_usd: f64, wall_s: f64, budget_usd: f64, budget_wall_s: f64) -> bool {
    cost_usd <= budget_usd && wall_s <= budget_wall_s
}

/// A case's budget: what one run of it may spend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaseBudget {
    pub usd: f64,
    pub wall_s: f64,
}

/// Holds a finished run to its case's budget: a run past its USD or wall-time budget was stopped, so its oracle
/// result is void and the run is unscored (never a zero, never a pass). Answers whether the run stayed within it.
pub fn hold_to_budget(run: &mut crate::score::RunRecord, budget: &CaseBudget) -> bool {
    let within = within_budget(run.cost_usd, run.wall_s, budget.usd, budget.wall_s);
    if !within {
        run.oracle_passed = None;
    }
    within
}

/// The window the owner's metered eval allowance (`metered_eval_usd`) covers: one UTC day, the shortest of a metered
/// account's dollar caps (`ARCHITECTURE.md` 4.5: per card, per day, per month).
pub const METERED_WINDOW_US: i64 = 86_400_000_000;

/// Why a metered spend does not fit the allowance.
pub const METERED_SPENT: &str = "the metered eval allowance (metered_eval_usd) is spent in this window";

/// What the eval plane spent and holds reserved on metered keys, across every session and replay it starts: the
/// owner's `metered_eval_usd` caps the window's total, not one run. A replay reserves its worst case
/// ([`MeteredLedger::reserve`]) before it is queued and settles at what its custody sessions settled
/// ([`MeteredLedger::settle`]); a session charges what it spent ([`MeteredLedger::charge`]). Settled spend counts in
/// the window it settles in, and an open reservation counts in every window until it settles, so no window's settled
/// total passes the allowance while every spend stays within what it reserved. The role keeps it in `eval.db`, so a
/// restart neither forgets a reservation nor spends a window twice.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MeteredLedger {
    /// The start of the window `settled_usd` counts in (unix microseconds).
    pub window_start_us: i64,
    pub settled_usd: f64,
    /// Open reservations, by the replay's idempotency key.
    pub reserved: BTreeMap<String, f64>,
}

impl MeteredLedger {
    fn roll(&mut self, now_us: i64) {
        let start = now_us.div_euclid(METERED_WINDOW_US) * METERED_WINDOW_US;
        if start != self.window_start_us {
            self.window_start_us = start;
            self.settled_usd = 0.0;
        }
    }

    fn money(usd: f64) -> f64 {
        if usd.is_finite() { usd.max(0.0) } else { 0.0 }
    }

    /// What the window holds now: settled spend and open reservations.
    pub fn committed(&self, now_us: i64) -> f64 {
        let mut l = self.clone();
        l.roll(now_us);
        l.settled_usd + l.reserved.values().sum::<f64>()
    }

    /// What `allowance` leaves to spend in the window of `now_us`.
    pub fn remaining(&self, allowance: f64, now_us: i64) -> f64 {
        (Self::money(allowance) - self.committed(now_us)).max(0.0)
    }

    /// Reserves `usd` under `key` when it fits `allowance` with everything settled and reserved; a key reserved
    /// already holds its reservation (answers `Ok(false)`). Nothing fits an allowance of zero.
    pub fn reserve(&mut self, key: &str, usd: f64, allowance: f64, now_us: i64) -> Result<bool, &'static str> {
        self.roll(now_us);
        if self.reserved.contains_key(key) {
            return Ok(false);
        }
        let usd = Self::money(usd);
        let allowance = Self::money(allowance);
        if allowance <= 0.0 || self.committed(now_us) + usd > allowance + 1e-9 {
            return Err(METERED_SPENT);
        }
        self.reserved.insert(key.to_string(), usd);
        Ok(true)
    }

    /// Settles `key`'s reservation at `actual` (what its sessions settled), or at the whole reservation when that is
    /// not known: an unknown cost is never free. A key not reserved settles nothing.
    pub fn settle(&mut self, key: &str, actual: Option<f64>, now_us: i64) {
        self.roll(now_us);
        if let Some(r) = self.reserved.remove(key) {
            self.settled_usd += actual.filter(|c| c.is_finite() && *c >= 0.0).unwrap_or(r);
        }
    }

    /// Drops `key`'s reservation: the replay was refused and never queued.
    pub fn release(&mut self, key: &str) {
        self.reserved.remove(key);
    }

    /// Charges a session's spend to the window of `now_us`.
    pub fn charge(&mut self, usd: f64, now_us: i64) {
        self.roll(now_us);
        self.settled_usd += Self::money(usd);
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
    use super::*;

    #[test]
    fn every_planned_label_once_and_a_duplicate_fails() {
        let mut l = Ledger::default();
        l.plan("case-1:champion");
        l.plan("case-1:candidate");
        l.produced("case-1:champion").unwrap();
        assert!(l.close().is_err(), "the candidate never ran");
        l.produced("case-1:candidate").unwrap();
        assert_eq!(l.close(), Ok(()));
        l.produced("case-1:candidate").unwrap();
        assert_eq!(l.close(), Err(LedgerError::Count("case-1:candidate".into(), 2)));
        assert!(l.produced("other").is_err());
        assert!(!within_budget(2.0, 10.0, 1.0, 100.0));
    }

    #[test]
    fn a_run_past_its_case_budget_is_unscored() {
        use crate::score::{RunRecord, case_success};
        let budget = CaseBudget {
            usd: 1.0,
            wall_s: 900.0,
        };
        let run = |cost_usd: f64, wall_s: f64| RunRecord {
            case_id: "case-1".into(),
            oracle_passed: Some(true),
            cost_usd,
            wall_s,
            ..RunRecord::default()
        };
        let mut fine = run(0.5, 600.0);
        assert!(hold_to_budget(&mut fine, &budget));
        assert_eq!(fine.oracle_passed, Some(true));
        let (mut dear, mut slow) = (run(1.5, 600.0), run(0.5, 1200.0));
        assert!(!hold_to_budget(&mut dear, &budget) && !hold_to_budget(&mut slow, &budget));
        assert_eq!((dear.oracle_passed, slow.oracle_passed), (None, None));
        assert_eq!(case_success(&[&dear, &slow]), None, "unscored, not a zero");
        assert_eq!(case_success(&[&fine, &dear]), Some(1.0));
    }

    #[test]
    fn the_metered_ledger_caps_a_windows_total_and_settles_at_the_settled_cost() {
        const DAY: i64 = METERED_WINDOW_US;
        let t = 10 * DAY + 1_000;
        let mut l = MeteredLedger::default();
        assert_eq!(
            l.reserve("a", 1.0, 0.0, t),
            Err(METERED_SPENT),
            "nothing at a zero allowance"
        );
        assert_eq!(l.reserve("a", 2.0, 5.0, t), Ok(true));
        assert_eq!(l.reserve("a", 2.0, 5.0, t), Ok(false), "a key holds one reservation");
        assert_eq!(l.reserve("b", 2.0, 5.0, t), Ok(true));
        assert_eq!(l.reserve("c", 2.0, 5.0, t), Err(METERED_SPENT), "4 + 2 is past 5");
        l.settle("a", Some(0.5), t);
        assert!((l.remaining(5.0, t) - 2.5).abs() < 1e-9);
        l.settle("b", None, t);
        assert!(
            (l.committed(t) - 2.5).abs() < 1e-9,
            "an unknown cost is the whole reservation"
        );
        l.charge(2.0, t);
        assert_eq!(l.reserve("c", 1.0, 5.0, t), Err(METERED_SPENT));
        // A new window starts the settled spend over; an open reservation still counts.
        assert_eq!(l.reserve("d", 0.5, 5.0, t), Ok(true));
        let next = t + DAY;
        assert!((l.committed(next) - 0.5).abs() < 1e-9);
        assert_eq!(l.reserve("e", 4.5, 5.0, next), Ok(true));
        assert_eq!(l.reserve("f", 0.1, 5.0, next), Err(METERED_SPENT));
        l.release("e");
        assert!((l.remaining(5.0, next) - 4.5).abs() < 1e-9);
        let text = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<MeteredLedger>(&text).unwrap(), l);
    }
}
