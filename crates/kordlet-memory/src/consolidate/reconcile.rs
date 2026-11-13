//! Reconciliation (P6-03): what a checked candidate does to memory: add a new fact, update (supersede) the current
//! one, or nothing. A candidate that contradicts an owner-stated fact becomes a dispute, never an update. The deltas
//! carry only the candidate's statement and its quoted span, never more of the source.

use super::check::Checked;
use crate::evidence::EvidenceLink;
use crate::facts::{Fact, Trust};

/// One change to memory.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryDelta {
    Add { checked: Checked },
    Update { supersedes: String, checked: Checked },
    Dispute { with: String, checked: Checked },
    NoOp { fact: String },
}

impl MemoryDelta {
    pub fn evidence(&self) -> Option<&EvidenceLink> {
        match self {
            MemoryDelta::Add { checked }
            | MemoryDelta::Update { checked, .. }
            | MemoryDelta::Dispute { checked, .. } => Some(&checked.evidence),
            MemoryDelta::NoOp { .. } => None,
        }
    }
}

/// Decides the delta of a checked candidate against the current facts of its scope and subject.
pub fn reconcile(checked: Checked, current: &[Fact]) -> MemoryDelta {
    let same: Vec<&Fact> = current
        .iter()
        .filter(|f| {
            f.scope == checked.candidate.scope && f.subject == checked.candidate.subject && f.system.1.is_none()
        })
        .collect();
    if let Some(f) = same.iter().find(|f| f.statement == checked.candidate.statement) {
        return MemoryDelta::NoOp { fact: f.id.clone() };
    }
    // An owner-stated fact anywhere among the current ones wins: the candidate disputes it, never supersedes a sibling.
    if let Some(f) = same.iter().find(|f| f.trust == Trust::OwnerStated) {
        return MemoryDelta::Dispute {
            with: f.id.clone(),
            checked,
        };
    }
    // Otherwise the newest current fact is the one updated.
    match same.iter().max_by(|a, b| (a.system.0, &a.id).cmp(&(b.system.0, &b.id))) {
        None => MemoryDelta::Add { checked },
        Some(f) => MemoryDelta::Update {
            supersedes: f.id.clone(),
            checked,
        },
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
    use crate::acl::Scope;
    use crate::consolidate::extract::Candidate;

    fn checked(statement: &str) -> Checked {
        Checked {
            candidate: Candidate {
                scope: Scope::Project("demo".into()),
                subject: "commits".into(),
                statement: statement.into(),
                quote: "q".into(),
                locator: "l".into(),
            },
            evidence: EvidenceLink {
                locator: "l".into(),
                sha256: "h".into(),
            },
        }
    }

    fn fact(id: &str, statement: &str, trust: Trust) -> Fact {
        Fact {
            id: id.into(),
            scope: Scope::Project("demo".into()),
            subject: "commits".into(),
            statement: statement.into(),
            trust,
            sensitivity: "normal".into(),
            system: (0, None),
            world: (0, None),
            supersedes: None,
            disputed_with: None,
            valid_rev: 1,
        }
    }

    #[test]
    fn contradictions_with_the_owner_become_disputes_and_repeats_change_nothing() {
        assert!(matches!(
            reconcile(checked("small commits"), &[]),
            MemoryDelta::Add { .. }
        ));
        let owner = [fact("F-1", "small commits", Trust::OwnerStated)];
        assert!(matches!(
            reconcile(checked("small commits"), &owner),
            MemoryDelta::NoOp { .. }
        ));
        assert!(
            matches!(reconcile(checked("big commits"), &owner), MemoryDelta::Dispute { with, .. } if with == "F-1")
        );
        // An owner-stated sibling behind an inferred one still wins.
        let both = [
            fact("F-3", "tiny commits", Trust::ModelInferred),
            fact("F-1", "small commits", Trust::OwnerStated),
        ];
        assert!(matches!(reconcile(checked("big commits"), &both), MemoryDelta::Dispute { with, .. } if with == "F-1"));
        let inferred = [fact("F-2", "big commits", Trust::ModelInferred)];
        assert!(
            matches!(reconcile(checked("medium commits"), &inferred), MemoryDelta::Update { supersedes, .. } if supersedes == "F-2")
        );
    }
}
