//! Entity `resource` (`ARCHITECTURE.md` 8.3, P8-03).
//!
//! The document: `kind`, `capacity`, `fence` (the counter: the last fence handed out), `stopped` (a reason, or null)
//! and `leases`, by lease id: `{holder, mode, amount, fence, acquired_at_us, until_us, state, proof_sha256, epoch,
//! hold}`, where `state` is `active`, `expired_unreleased` or `released`.

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("resource");
/// Resources by the holders of their live leases.
pub const HOLDER_INDEX: &str = "resource_holder";

fn holders(doc: &Value) -> Vec<IndexArg> {
    doc.get("leases")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .filter(|l| {
                    matches!(
                        l.get("state").and_then(Value::as_str),
                        Some("active" | "expired_unreleased")
                    )
                })
                .filter_map(|l| l.get("holder").and_then(Value::as_str))
                .map(IndexArg::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: HOLDER_INDEX,
        kind: KIND,
        columns: &["holder"],
        extract: holders,
    }]
}
