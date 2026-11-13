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
}
