//! Review hindsight (P7-06): did the reviewer flag what later escaped, and did it reject what was later accepted
//! unchanged? Both are read from what happened after the review, never from the reviewer's own words.

/// A recorded review and what came after it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewCase {
    pub approved: bool,
    /// Files the reviewer flagged.
    pub flagged: Vec<String>,
    /// Files a later defect or revert touched (an escape).
    pub escaped: Vec<String>,
    /// The change was accepted later with no edit after the review.
    pub accepted_unchanged: bool,
}

/// The hindsight scores: recall of escapes, and false rejections.
#[derive(Debug, Clone, PartialEq)]
pub struct Hindsight {
    pub escape_recall: Option<f64>,
    pub false_rejections: usize,
}

/// Scores a set of reviews.
pub fn review_hindsight(cases: &[ReviewCase]) -> Hindsight {
    let (mut caught, mut escapes) = (0usize, 0usize);
    let mut false_rejections = 0;
    for c in cases {
        for e in &c.escaped {
            escapes += 1;
            if c.flagged.contains(e) {
                caught += 1;
            }
        }
        if !c.approved && c.accepted_unchanged {
            false_rejections += 1;
        }
    }
    Hindsight {
        escape_recall: (escapes > 0).then(|| caught as f64 / escapes as f64),
        false_rejections,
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
    fn escapes_and_false_rejections_are_counted_from_later_outcomes() {
        let h = review_hindsight(&[
            ReviewCase {
                approved: true,
                flagged: vec!["a.py".into()],
                escaped: vec!["a.py".into(), "b.py".into()],
                accepted_unchanged: false,
            },
            ReviewCase {
                approved: false,
                flagged: vec![],
                escaped: vec![],
                accepted_unchanged: true,
            },
        ]);
        assert_eq!(h.escape_recall, Some(0.5));
        assert_eq!(h.false_rejections, 1);
    }
}
