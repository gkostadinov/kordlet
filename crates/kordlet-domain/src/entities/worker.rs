//! Entity `worker`. Not built yet.

use kordlet_types::{EntityKind, IndexSpec};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("worker");

/// A `worker` document. Typed fields arrive with the owning package; every other field is kept in `ext`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Worker {
    #[serde(flatten)]
    pub ext: serde_json::Map<String, serde_json::Value>,
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
