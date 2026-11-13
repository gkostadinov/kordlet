//! Entity `landing`: one per entry of a target's landing train (`crate::landing`). Flag `LandingTrain`.
//!
//! The document is the `LandingEntry` as it serialises, plus `queued_at` (queue order, microseconds) and the last
//! actions. It carries `card_id`, so the time ledger finds the card without knowing this family.

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("landing");
/// Entries by target.
pub const TARGET_INDEX: &str = "landing_target";
/// Entries by card.
pub const CARD_INDEX: &str = "landing_card";

fn text_of(doc: &Value, key: &str) -> Vec<IndexArg> {
    doc.get(key)
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

fn by_target(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "target")
}

fn by_card(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "card_id")
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: TARGET_INDEX,
            kind: KIND,
            columns: &["target"],
            extract: by_target,
        },
        IndexSpec {
            name: CARD_INDEX,
            kind: KIND,
            columns: &["card_id"],
            extract: by_card,
        },
    ]
}
