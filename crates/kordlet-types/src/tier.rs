//! Approval tiers.

/// Approval tier of an operation, from read-only to host, hardware or production.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    T0,
    T1,
    T2,
    T3,
    T4,
}
