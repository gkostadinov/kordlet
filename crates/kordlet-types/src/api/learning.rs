//! Learning: the shapes of `GET /api/v2/learning/{learned,trying,changed,reverted}` and
//! `POST /api/v2/learning/<id>/undo` (`ARCHITECTURE.md` 7.8, P7-09).

use serde::{Deserialize, Serialize};

/// One move of a kit scope's champion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearningChange {
    /// `<scope>@<microseconds>`: what `undo` takes.
    pub id: String,
    pub scope: String,
    /// The variant now in force, or `None` when the scope fell back to the less specific layers.
    pub variant: Option<String>,
    pub previous: Option<String>,
    /// `promoted`, `rolled_back` or `owner`.
    pub reason: String,
    /// RFC 3339.
    pub at: String,
    /// Whether this move is the scope's current state (only that one can be undone).
    pub current: bool,
    /// Why, in plain words, when the move said ("rolled back because first-pass test failures rose after 9 cards").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// A list of changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearningList {
    pub items: Vec<LearningChange>,
}

/// What an undo did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UndoAnswer {
    pub scope: String,
    pub restored: Option<String>,
}
