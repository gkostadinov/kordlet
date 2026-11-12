//! v1 `brainstorm_drafts` and `brainstorm_requests` (`swarmhub/brainstorm.py:161-162`).
//!
//! A draft row becomes the domain's `brainstorm` document as written; drafts stuck in `thinking` are imported as
//! they are (the v2 decider closes them once the waits flag is on). `brainstorm_requests(id, digest, data)` are
//! the idempotency receipts of brainstorm requests; they are kept verbatim in the passthrough table until the
//! brainstorm facade (P1-18) gives them a typed home.

use crate::manifest::Typed;

/// `brainstorm_drafts(id, project, data)`.
pub const DRAFTS: Typed = Typed {
    table: "brainstorm_drafts",
    kind: kordlet_domain::entities::brainstorm::KIND,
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
    fn a_thinking_draft_is_imported_as_it_is() {
        let row = V1Row {
            table: "brainstorm_drafts".into(),
            key: json!(["draft-1"]),
            columns: serde_json::from_value(json!({
                "id": "draft-1", "project": "demo", "data": {"id": "draft-1", "project": "demo", "status": "thinking"}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let ops = ops_for_row(&row).ops;
        let Op::Doc { kind, doc, .. } = &ops[0] else {
            panic!("doc")
        };
        assert_eq!(*kind, DRAFTS.kind);
        assert_eq!(doc.get("status"), Some(&json!("thinking")));
    }
}
