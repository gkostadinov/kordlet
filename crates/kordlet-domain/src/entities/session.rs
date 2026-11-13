//! Entity `session`: one per agent session of a card (`crate::workflow::lead`). Flag `LeadSession`.
//!
//! The document holds the session's card, run, whether it is read-only, its turns, where its resume token is kept,
//! and `status` (`open`, `ended`). It carries `card_id`, so the time ledger finds the card.

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("session");
/// Sessions by card.
pub const CARD_INDEX: &str = "session_card";

fn by_card(doc: &Value) -> Vec<IndexArg> {
    doc.get("card_id")
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: CARD_INDEX,
        kind: KIND,
        columns: &["card_id"],
        extract: by_card,
    }]
}
