//! Accounts: the shape of `GET /api/v2/accounts`, the account pool with its quota windows (`ARCHITECTURE.md` 4.5).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One window of an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowAnswer {
    pub name: String,
    /// Percent used; absent when unknown (unknown stays unknown).
    pub utilization_pct: Option<f64>,
    /// RFC 3339, when known.
    pub resets_at: Option<String>,
    /// Percent held by running attempts.
    pub reserved_pct: f64,
    pub source: Option<String>,
    /// The price of this window's capacity now: 1 a full window from its reset, toward 0 as the reset nears with
    /// capacity left (`kordlet_domain::sched::quota::scarcity_price`).
    #[serde(default)]
    pub scarcity_price: Option<f64>,
    /// What background work may spend of it now, in percent (at most 30).
    #[serde(default)]
    pub surplus_pct: Option<f64>,
}

/// One account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountAnswer {
    pub id: String,
    pub provider: String,
    pub cost_basis: String,
    pub owner_reserve_pct: f64,
    pub bindings: Vec<String>,
    pub windows: Vec<WindowAnswer>,
    /// Dollar caps of a metered account; a subscription has none and counts $0.
    #[serde(default)]
    pub spend_caps: BTreeMap<String, f64>,
}
