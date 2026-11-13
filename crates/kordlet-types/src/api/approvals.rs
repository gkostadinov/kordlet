//! Approvals: the shapes of `GET /api/v2/approvals`, `GET /api/v2/approvals/<id>` and the decision routes
//! (`ARCHITECTURE.md` 8.5, P8-01).

use serde::{Deserialize, Serialize};

/// One approval as the owner sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalAnswer {
    pub id: String,
    pub kind: String,
    pub tier: String,
    pub subject: String,
    pub preview: String,
    pub payload_sha256: String,
    pub targets: Vec<String>,
    pub blast_radius: String,
    pub requested_by: String,
    pub status: String,
    /// RFC 3339.
    pub expires_at: String,
    /// The second identical tier 2 tap: offer "always allow this on this target" as a grant.
    pub offer_grant: bool,
}

/// A decision from the owner. A T3 acceptance goes through the passkey ceremony instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecideBody {
    pub accepted: bool,
    /// `web`, `mobile` or `cli`.
    pub channel: String,
}
