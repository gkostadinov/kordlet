//! Events v1 can see on its cursor: one variant per v1-visible kind.

/// A v1-visible event, exactly as v1 writes it. The variants arrive with the owning package.
#[derive(Debug, Clone, PartialEq)]
pub struct V1Event;
