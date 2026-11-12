//! The result of a gate.

/// Pass, findings, or an error that says nothing about the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateResult {
    Pass,
    Findings,
    Error,
}
