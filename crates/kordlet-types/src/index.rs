//! Entity kinds, entity documents and index declarations.
//!
//! Contract note: `EntityDoc` is declared here rather than in the domain crate because the journal stores it and
//! the journal cannot depend on the domain.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The kind of an entity, lower snake case, stored as text by the journal.
///
/// Each family declares its kinds as constants in the file that owns them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityKind(pub Cow<'static, str>);

impl EntityKind {
    /// A kind with a static name.
    pub const fn new(name: &'static str) -> Self {
        EntityKind(Cow::Borrowed(name))
    }

    /// A kind read from storage or the wire.
    pub fn owned(name: String) -> Self {
        EntityKind(Cow::Owned(name))
    }

    /// The kind's name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the name is lower snake case: `[a-z][a-z0-9_]*`, at most 64 bytes.
    pub fn is_valid_name(name: &str) -> bool {
        let mut bytes = name.bytes();
        name.len() <= 64
            && matches!(bytes.next(), Some(b'a'..=b'z'))
            && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    }
}

impl fmt::Display for EntityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for EntityKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for EntityKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        if !EntityKind::is_valid_name(&name) {
            return Err(serde::de::Error::custom(format!(
                "entity kind {name:?} is not lower snake case"
            )));
        }
        Ok(EntityKind::owned(name))
    }
}

/// One value of an index key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IndexArg {
    Text(String),
    Int(i64),
}

impl From<&str> for IndexArg {
    fn from(value: &str) -> Self {
        IndexArg::Text(value.to_string())
    }
}

impl From<String> for IndexArg {
    fn from(value: String) -> Self {
        IndexArg::Text(value)
    }
}

impl From<i64> for IndexArg {
    fn from(value: i64) -> Self {
        IndexArg::Int(value)
    }
}

/// An index an entity file declares; used by the journal, the live state and the simulator.
///
/// `extract` returns one value per column, in column order, for a document; it returns an empty vector when the
/// document is not in the index.
#[derive(Clone)]
pub struct IndexSpec {
    pub name: &'static str,
    pub kind: EntityKind,
    pub columns: &'static [&'static str],
    pub extract: fn(&serde_json::Value) -> Vec<IndexArg>,
}

impl fmt::Debug for IndexSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexSpec")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl IndexSpec {
    /// The key of a document in this index, or `None` when the document is not in it or the extractor returned
    /// the wrong number of values.
    pub fn key(&self, doc: &serde_json::Value) -> Option<Vec<IndexArg>> {
        let key = (self.extract)(doc);
        (!key.is_empty() && key.len() == self.columns.len()).then_some(key)
    }
}

/// An entity document as the journal stores it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntityDoc {
    pub kind: EntityKind,
    pub id: String,
    pub rev: i64,
    pub status: Option<String>,
    pub doc: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RUN: EntityKind = EntityKind::new("run");

    fn by_status(doc: &serde_json::Value) -> Vec<IndexArg> {
        doc.get("status")
            .and_then(|s| s.as_str())
            .map(|s| vec![IndexArg::from(s)])
            .unwrap_or_default()
    }

    #[test]
    fn kinds() {
        assert_eq!(RUN.as_str(), "run");
        assert_eq!(RUN, EntityKind::owned("run".to_string()));
        assert!(EntityKind::is_valid_name("human_action"));
        assert!(!EntityKind::is_valid_name("Run"));
        assert!(!EntityKind::is_valid_name("_x"));
        assert!(!EntityKind::is_valid_name(""));
        assert_eq!(serde_json::to_value(&RUN).unwrap(), json!("run"));
        assert!(serde_json::from_value::<EntityKind>(json!("a-b")).is_err());
    }

    #[test]
    fn index_key() {
        let spec = IndexSpec {
            name: "run_status",
            kind: RUN,
            columns: &["status"],
            extract: by_status,
        };
        assert_eq!(
            spec.key(&json!({"status": "running"})),
            Some(vec![IndexArg::Text("running".into())])
        );
        assert_eq!(spec.key(&json!({})), None);
        assert!(format!("{spec:?}").contains("run_status"));
    }

    #[test]
    fn index_arg_serde_is_untagged() {
        assert_eq!(serde_json::to_value(IndexArg::Int(3)).unwrap(), json!(3));
        assert_eq!(
            serde_json::from_value::<IndexArg>(json!("x")).unwrap(),
            IndexArg::Text("x".into())
        );
    }

    #[test]
    fn entity_doc_round_trip() {
        let doc = EntityDoc {
            kind: RUN,
            id: "run-1".into(),
            rev: 2,
            status: Some("queued".into()),
            doc: json!({"a": 1}),
        };
        let back: EntityDoc = serde_json::from_value(serde_json::to_value(&doc).unwrap()).unwrap();
        assert_eq!(back, doc);
    }
}
