//! The derived cache of state that the API reads without touching the writer.

use kordlet_types::IndexSpec;

/// Read-only state derived from the journal.
pub struct LiveState;

/// The indexes that `View::query` serves over this cache: every index a family declares.
pub fn declared_indexes() -> Vec<IndexSpec> {
    kordlet_domain::indexes()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
