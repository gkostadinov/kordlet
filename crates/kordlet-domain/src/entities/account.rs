//! Entity `account`: one per provider account the owner holds (`crate::sched::quota`). Flag `QuotaDispatch`.
//!
//! The document: `provider`, `harness`, `cost_basis`, `owner_reserve_pct`, `bindings` (worker ids) and `windows`, each
//! `{utilization_pct, reset_at, source, reservations: {attempt: pct}}`; an unknown reading stays unknown (`null`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("account");
/// Accounts by v1 harness name.
pub const HARNESS_INDEX: &str = "account_harness";

fn by_harness(doc: &Value) -> Vec<IndexArg> {
    doc.get("harness")
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: HARNESS_INDEX,
        kind: KIND,
        columns: &["harness"],
        extract: by_harness,
    }]
}
