//! Document field changes that have no v1 event.

use crate::index::EntityKind;

/// A set of field changes on one document.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldsSet {
    pub kind: EntityKind,
    pub id: String,
    pub set: serde_json::Map<String, serde_json::Value>,
    pub unset: Vec<String>,
}
