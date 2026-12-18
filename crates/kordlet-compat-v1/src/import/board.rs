//! v1 `board_cards` and `board_submissions`.
//!
//! A card row becomes the domain's `card` document with its id, revision and run history as written (`project`
//! repeats `data.project`). `board_submissions(id, card_id, digest)` are the idempotency receipts of card creation;
//! until the board facade (P1-18) gives them a typed home they are kept verbatim in the passthrough table.

use crate::manifest::Typed;

/// `board_cards(id, project, data)`.
pub const CARDS: Typed = Typed {
    table: "board_cards",
    kind: kordlet_domain::entities::card::KIND,
    columns: &["project"],
    volatile: &[],
};

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::import::events::Op;
    use crate::manifest::{V1Row, ops_for_row};

    #[test]
    fn a_card_keeps_revision_and_history() {
        let row = V1Row {
            table: "board_cards".into(),
            key: json!(["card-1"]),
            columns: serde_json::from_value(json!({
                "id": "card-1", "project": "demo",
                "data": {"id": "card-1", "project": "demo", "revision": 7, "run_history": [{"run_id": "run-1"}]}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let ops = ops_for_row(&row).ops;
        let Op::Doc { kind, doc, .. } = &ops[0] else {
            panic!("doc")
        };
        assert_eq!(*kind, CARDS.kind);
        assert_eq!(doc.get("revision"), Some(&json!(7)));
        assert!(matches!(&ops[1], Op::Clear { .. }));
    }

    // AUTO-TITLE-01: where a card's title came from is a field of its document, which v1 keeps without knowing it and
    // a flip back brings home, so a card the Rust controller named keeps that across a handback.
    #[test]
    fn a_card_keeps_where_its_title_came_from() {
        for source in ["derived", "plan", "owner"] {
            let row = V1Row {
                table: "board_cards".into(),
                key: json!(["card-1"]),
                columns: serde_json::from_value(json!({
                    "id": "card-1", "project": "demo",
                    "data": {"id": "card-1", "project": "demo", "title": "CSV export", "title_source": source}
                }))
                .unwrap(),
                nonfinite: false,
            };
            let ops = ops_for_row(&row).ops;
            let Op::Doc { doc, .. } = &ops[0] else { panic!("doc") };
            assert_eq!(doc.get("title_source"), Some(&json!(source)));
            assert_eq!(doc.get("title"), Some(&json!("CSV export")));
        }
    }
}
