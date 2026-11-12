//! The result of a gate.
//!
//! Review findings are a gate result, not a failure code: a gate that ran and found problems answers `Findings`;
//! a gate that could not judge the work (the verdict was unreadable, the runner broke) answers `Error`.

use serde::{Deserialize, Serialize};

/// Pass, findings, or an error that says nothing about the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateResult {
    Pass,
    Findings,
    Error,
}

impl GateResult {
    /// The wire name: `pass`, `findings` or `error`.
    pub const fn as_str(self) -> &'static str {
        match self {
            GateResult::Pass => "pass",
            GateResult::Findings => "findings",
            GateResult::Error => "error",
        }
    }

    /// Whether the gate let the work through.
    pub const fn passed(self) -> bool {
        matches!(self, GateResult::Pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names() {
        for g in [GateResult::Pass, GateResult::Findings, GateResult::Error] {
            assert_eq!(serde_json::to_value(g).unwrap(), g.as_str());
            assert_eq!(serde_json::from_value::<GateResult>(g.as_str().into()).unwrap(), g);
        }
        assert!(GateResult::Pass.passed());
        assert!(!GateResult::Findings.passed());
    }
}
