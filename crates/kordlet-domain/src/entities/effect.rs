//! Entity `effect`: one per side effect outside a workspace (`crate::effect`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("effect");
/// Effects by state.
pub const STATE_INDEX: &str = "effect_state";
/// Effects by idempotency key.
pub const KEY_INDEX: &str = "effect_key";

fn text_of(doc: &Value, key: &str) -> Vec<IndexArg> {
    doc.get(key)
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

fn by_state(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "state")
}

fn by_key(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "idem_key")
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: STATE_INDEX,
            kind: KIND,
            columns: &["state"],
            extract: by_state,
        },
        IndexSpec {
            name: KEY_INDEX,
            kind: KIND,
            columns: &["idem_key"],
            extract: by_key,
        },
    ]
}
