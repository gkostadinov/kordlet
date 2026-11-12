//! Entity kinds, entity documents and index declarations.
//!
//! Contract note: `EntityDoc` is declared here rather than in the domain crate because the journal stores it and
//! the journal cannot depend on the domain.

use std::borrow::Cow;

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

    /// The kind's name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One value of an index key.
#[derive(Debug, Clone, PartialEq)]
pub enum IndexArg {
    Text(String),
    Int(i64),
}

/// An index an entity file declares; used by the journal, the live state and the simulator.
pub struct IndexSpec {
    pub name: &'static str,
    pub kind: EntityKind,
    pub columns: &'static [&'static str],
    pub extract: fn(&serde_json::Value) -> Vec<IndexArg>,
}

/// An entity document as the journal stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct EntityDoc {
    pub kind: EntityKind,
    pub id: String,
    pub rev: i64,
    pub status: Option<String>,
    pub doc: serde_json::Value,
}
