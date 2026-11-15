//! Learning: the shapes of `GET /api/v2/learning/{learned,trying,changed,reverted}` and
//! `POST /api/v2/learning/<id>/undo` (`ARCHITECTURE.md` 7.8, P7-09).

use serde::{Deserialize, Serialize};

/// One move of a kit scope's champion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearningChange {
    /// `<scope>@<microseconds>`: what `undo` takes.
    pub id: String,
    pub scope: String,
    /// The variant now in force, or `None` when the scope fell back to the less specific layers.
    pub variant: Option<String>,
    pub previous: Option<String>,
    /// `promoted`, `rolled_back` or `owner`.
    pub reason: String,
    /// RFC 3339.
    pub at: String,
    /// Whether this move is the scope's current state (only that one can be undone).
    pub current: bool,
    /// Why, in plain words, when the move said ("rolled back because first-pass test failures rose after 9 cards").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// A list of changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearningList {
    pub items: Vec<LearningChange>,
}

/// What an undo did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UndoAnswer {
    pub scope: String,
    pub restored: Option<String>,
}

/// What `kordlet eval report` and `GET /api/v2/learning/scopes` show of one scope's decisions: how long a proposal
/// waits for the gate, the stored power curve, and how many cases a decision needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionReport {
    pub scope: String,
    /// Median seconds from a proposal to its gate decision, over decided proposals.
    pub time_to_decision_s: Option<f64>,
    /// The stored power curve: `(cases, power)`.
    pub power_curve: Vec<(u64, f64)>,
    /// The fewest cases at which the curve reaches the power target; `None` when no stored point does.
    pub cases_for_power: Option<u64>,
    /// The paired cases the gate needs before it decides at all (G0), once the role has observed the scope.
    pub min_cases: Option<u64>,
    /// Days until the gate window holds `min_cases` at the observed rate; `None` when unknown or never.
    pub est_days_to_decision: Option<f64>,
}

/// The fewest cases at which a stored power curve reaches `target`.
pub fn cases_for_power(points: &[(u64, f64)], target: f64) -> Option<u64> {
    points
        .iter()
        .filter(|(_, p)| p.is_finite() && *p >= target)
        .map(|(n, _)| *n)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cases_for_power_is_the_first_point_at_the_target() {
        assert_eq!(cases_for_power(&[(20, 0.4), (40, 0.81), (60, 0.95)], 0.8), Some(40));
        assert_eq!(cases_for_power(&[(20, 0.4), (40, f64::NAN)], 0.8), None);
        assert_eq!(cases_for_power(&[], 0.8), None);
    }
}
