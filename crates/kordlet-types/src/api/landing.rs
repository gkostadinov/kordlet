//! Landing: the shape of `GET /api/v2/landing/<target>`, a target's landing train (`ARCHITECTURE.md` 4.7).

use serde::{Deserialize, Serialize};

/// One entry of a train, in queue order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingEntryAnswer {
    pub id: String,
    pub card_id: String,
    /// `queued`, `integrating`, `testing`, `ready`, `pushing`, ..., `landed`, `parked`, `ejected`.
    pub state: String,
    /// Whether it is in the critical section (push, pull request, checks, merge, proof).
    pub critical: bool,
    /// The target head it is integrated on, and the integrated head.
    pub base: String,
    pub head: String,
    /// Quick iterations spent (a moved destination re-integrated) and agent integrations (a conflict).
    pub iteration: u32,
    pub agent_integrations: u32,
    pub review_carried: bool,
    #[serde(default)]
    pub park_reason: Option<String>,
    /// When it joined the train, RFC 3339.
    pub queued_at: String,
}

/// A target's train.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingTrainAnswer {
    pub target: String,
    /// Entries that have neither landed nor been ejected, in queue order.
    pub open: Vec<LandingEntryAnswer>,
    /// The latest finished entries, newest first, at most 20.
    pub finished: Vec<LandingEntryAnswer>,
}
