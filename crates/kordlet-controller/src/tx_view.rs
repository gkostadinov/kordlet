//! The view that deciders see inside a transaction: one implementation of `View` over a `Tx`.

use kordlet_types::IndexSpec;

/// The indexes that `View::query` serves inside a transaction: every index a family declares.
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
