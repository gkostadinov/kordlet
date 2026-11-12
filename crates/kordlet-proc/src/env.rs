//! Environment construction for child processes.

/// How a child's environment is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvSpec {
    /// The caller's environment with secrets stripped (v1 behaviour).
    InheritStripped,
    /// Only the named variables.
    Allowlist(Vec<String>),
}
