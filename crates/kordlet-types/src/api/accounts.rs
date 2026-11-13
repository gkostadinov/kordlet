//! Accounts: the shape of `GET /api/v2/accounts`, the account pool with its quota windows (`ARCHITECTURE.md` 4.5).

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
}
