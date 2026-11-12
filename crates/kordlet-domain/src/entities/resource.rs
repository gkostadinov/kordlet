//! Entity `resource`. Not built yet.

use kordlet_types::{EntityKind, IndexSpec};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("resource");

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
