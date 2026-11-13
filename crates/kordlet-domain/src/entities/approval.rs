//! Entities `approval` and `grant` (`ARCHITECTURE.md` 8.5, P8-01).
//!
//! An approval document: the requested fields (`kind`, `tier`, `subject`, `payload`, `payload_sha256`, `preview`,
//! `targets`, `blast_radius`, `requested_by`, `expires_at_us`), `status` (`pending`, `accepted`, `declined`,
//! `superseded`, `expired`, `consumed`) and `decision` (`{accepted, channel, by, assertion, at_us}`). A grant document:
//! its fields, `revoked` and `uses` (microsecond times).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of an approval document.
pub const KIND: EntityKind = EntityKind::new("approval");
/// The kind of a grant document.
pub const GRANT_KIND: EntityKind = EntityKind::new("grant");
/// Approvals by status.
pub const STATUS_INDEX: &str = "approval_status";
/// Every grant, under the one key `all`.
pub const GRANT_INDEX: &str = "grant_all";

fn all(_: &Value) -> Vec<IndexArg> {
    vec![IndexArg::from("all")]
}

fn by_status(doc: &Value) -> Vec<IndexArg> {
    doc.get("status")
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: STATUS_INDEX,
            kind: KIND,
            columns: &["status"],
            extract: by_status,
        },
        IndexSpec {
            name: GRANT_INDEX,
            kind: GRANT_KIND,
            columns: &["all"],
            extract: all,
        },
    ]
}
