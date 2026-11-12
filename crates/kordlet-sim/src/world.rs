//! The simulated world: state, a virtual clock and a `View` over them.

use kordlet_types::IndexSpec;

/// The indexes that `View::query` serves in the simulated world: every index a family declares.
pub fn declared_indexes() -> Vec<IndexSpec> {
    kordlet_domain::indexes()
}
