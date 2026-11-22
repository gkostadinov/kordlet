//! Memory: the shapes of `/api/v2/memory/*` (P6-01, P6-05) — facts and notes as the owner sees them, search hits,
//! disputes, preferences waiting for a confirm, what an owner action on a fact did, and what an import or export did.
//! Times are microseconds since the epoch; an open end of a range is `None`.

use serde::{Deserialize, Serialize};

/// A fact: what is believed (`believed_*`, system time) about what holds (`holds_*`, world time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryFact {
    pub id: String,
    /// The scope key (`global`, `project:<name>`, ...).
    pub scope: String,
    pub subject: String,
    pub statement: String,
    /// `owner_stated`, `verified`, `model_inferred` or `untrusted_source`.
    pub trust: String,
    pub sensitivity: String,
    pub believed_from_us: i64,
    pub believed_to_us: Option<i64>,
    pub holds_from_us: i64,
    pub holds_to_us: Option<i64>,
    pub supersedes: Option<String>,
    pub disputed_with: Option<String>,
}

/// A note a session or participant left for consolidation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryNote {
    pub id: String,
    pub scope: String,
    pub subject: String,
    pub text: String,
    /// `participant:<id>`, `session:<id>` or `owner`.
    pub author: String,
    pub at_us: i64,
}

/// One search hit, best first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub fact: MemoryFact,
    pub rank: f64,
}

/// A list answer (`search`, `notes`, `disputes`, `preferences`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Items<T> {
    pub items: Vec<T>,
}

/// Two facts that contradict each other, for the owner to settle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dispute {
    pub facts: Vec<MemoryFact>,
}

/// An owner preference found in the owner's own words, waiting for a confirm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preference {
    pub id: String,
    pub scope: String,
    /// The owner's words, verbatim.
    pub quote: String,
    /// The locator of the message it came from.
    pub source: String,
    /// `unconfirmed`, `confirmed` or `expired`.
    pub status: String,
    pub fact_id: Option<String>,
    pub at_us: i64,
}

/// What an owner action on a fact did: `confirmed`, `invalidated` or `purged` (with the tombstone a purge leaves).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactAction {
    pub status: String,
    pub fact_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone: Option<String>,
}

/// What `POST /api/v2/memory/import/knowledge` did. Edited lines of an exported note come back as candidates for the
/// owner, never as facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeImport {
    pub added: u64,
    pub unchanged: u64,
    pub disputes: u64,
    pub candidates: Vec<String>,
}

/// What `POST /api/v2/memory/import/history` did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryImport {
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub refused: u64,
}

/// One file of `GET /api/v2/memory/export/knowledge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportFile {
    pub name: String,
    pub text: String,
}

/// The answer of `GET /api/v2/memory/export/knowledge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeExport {
    pub files: Vec<ExportFile>,
}
