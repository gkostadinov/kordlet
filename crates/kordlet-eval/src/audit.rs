//! The monthly sealed audit (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! The champion lineage is scored on the sealed set against its ancestor of 30 days earlier. If it is worse, the scope
//! reverts to the best sealed-scored ancestor, promotions pause, and the loop raises its one needs-you item. A lineage
//! that only overfits the gate shows up here: better on the gate, not on cards it never saw.

/// What the audit decided.
#[derive(Debug, Clone, PartialEq)]
pub enum AuditResult {
    Keep,
    Revert { to: String, needs_you: String },
}

/// Audits a lineage: `(kit, sealed score)` from the oldest ancestor to the champion.
pub fn audit(lineage: &[(String, f64)]) -> AuditResult {
    let Some((champion, now)) = lineage.last() else {
        return AuditResult::Keep;
    };
    let Some((_, before)) = lineage.iter().rev().nth(1) else {
        return AuditResult::Keep;
    };
    if now >= before {
        return AuditResult::Keep;
    }
    let best = lineage
        .iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(k, _)| k.clone())
        .unwrap_or_else(|| champion.clone());
    AuditResult::Revert {
        needs_you: format!(
            "The kit {champion} scores {now:.2} on sealed cases, below its ancestor's {before:.2}; reverted to {best} and paused promotions."
        ),
        to: best,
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
    fn a_lineage_that_only_overfits_the_gate_is_reverted_to_its_best_sealed_ancestor() {
        let lineage = vec![
            ("k1".to_string(), 0.62),
            ("k2".to_string(), 0.66),
            ("k3".to_string(), 0.58),
        ];
        match audit(&lineage) {
            AuditResult::Revert { to, needs_you } => {
                assert_eq!(to, "k2");
                assert!(needs_you.contains("paused promotions"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(audit(&lineage[..2]), AuditResult::Keep);
    }
}
