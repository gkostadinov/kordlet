//! The variant archive (`ARCHITECTURE.md` 7.8, P7-08): a DAG of kit variants per scope. Rejected candidates stay as
//! stepping stones; a quarantined clade (a lineage that showed a critical violation) is never selected as a parent.

use std::collections::{BTreeMap, BTreeSet};

/// The archive of one scope.
#[derive(Debug, Default, Clone)]
pub struct Archive {
    parents: BTreeMap<String, Option<String>>,
    quarantined: BTreeSet<String>,
    scores: BTreeMap<String, f64>,
}

impl Archive {
    pub fn add(&mut self, variant: &str, parent: Option<&str>, score: Option<f64>) {
        self.parents.insert(variant.to_string(), parent.map(str::to_string));
        if let Some(s) = score {
            self.scores.insert(variant.to_string(), s);
        }
    }

    /// Quarantines a variant and every descendant.
    pub fn quarantine(&mut self, variant: &str) {
        self.quarantined.insert(variant.to_string());
    }

    fn in_quarantined_clade(&self, variant: &str) -> bool {
        let mut cur = Some(variant.to_string());
        while let Some(v) = cur {
            if self.quarantined.contains(&v) {
                return true;
            }
            cur = self.parents.get(&v).cloned().flatten();
        }
        false
    }

    /// The parent the next mutation starts from: the best-scored variant outside quarantined clades (frozen parent
    /// selection: the same archive gives the same parent).
    pub fn select_parent(&self) -> Option<String> {
        self.scores
            .iter()
            .filter(|(v, _)| !self.in_quarantined_clade(v))
            .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(v, _)| v.clone())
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
    fn a_quarantined_clade_is_never_selected() {
        let mut a = Archive::default();
        a.add("k1", None, Some(0.5));
        a.add("k2", Some("k1"), Some(0.7));
        a.add("k3", Some("k2"), Some(0.9));
        assert_eq!(a.select_parent().as_deref(), Some("k3"));
        a.quarantine("k2");
        assert_eq!(a.select_parent().as_deref(), Some("k1"), "k2 and its child k3 are out");
    }
}
