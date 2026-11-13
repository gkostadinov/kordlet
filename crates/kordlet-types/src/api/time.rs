//! Time: the shapes of the time ledger's metrics and the weekly objectives report (`ARCHITECTURE.md` 4.13), as
//! `GET /api/v2/time/objectives` answers them and the objectives service files them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The measures of one scope over one week. Durations are seconds.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MetricsAnswer {
    /// Cards with time in the window.
    pub cards: usize,
    pub wall_clock_s: f64,
    /// Seconds per span kind (`executing.agent`, `queued`, ...).
    pub totals: BTreeMap<String, f64>,
    /// Executing time over card time; absent with no card time.
    pub flow_efficiency: Option<f64>,
    /// Queue wait by cause, measured from `ready_at`.
    pub queue_wait_s: BTreeMap<String, f64>,
    /// Owner waits by stop class or reason.
    pub owner_wait_s: BTreeMap<String, f64>,
    /// Recovery time by failure code or action.
    pub recovering_s: BTreeMap<String, f64>,
    pub landing_iterations: i64,
    pub repair_rounds: i64,
    pub owner_waits: i64,
    /// Must be zero.
    pub unattributed_s: f64,
}

/// An objective the week broke.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreachAnswer {
    pub objective: String,
    pub value: f64,
    pub limit: f64,
    /// `true`: the measure must stay at or below the limit; `false`: at or above.
    pub at_most: bool,
    /// The card filed for it on the Kordlet project, once filed.
    #[serde(default)]
    pub card_id: Option<String>,
}

/// The weekly objectives report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectivesReport {
    /// The ISO week, as `2026-W46`.
    pub week: String,
    /// Monday 00:00 UTC, RFC 3339.
    pub start: String,
    pub end: String,
    pub metrics: MetricsAnswer,
    pub breaches: Vec<BreachAnswer>,
    /// `ready_at`: the controller journaled the spans.
    pub queue_basis: String,
}
