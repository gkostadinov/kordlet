//! The eval ledger (P7-05): planned sessions and rollouts, with the end-of-cycle identity that every planned label
//! was produced exactly once, and a per-case budget a run may not pass (a run over its USD or wall-time budget is
//! stopped and counted unscored). This file is a frozen safety surface (`frozen.d/`).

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
}
