//! v1 `runs`, `messages` and `submissions`.
//!
//! A run row becomes the domain's `run` document (its `data`, verbatim; the `status` column repeats `data.status`).
//! A message row becomes a `message` document (`run_id` repeats `data.run_id`). Statuses are kept as written.
//! `submissions(key, run_id, digest)` are idempotency receipts of `POST /api/v1/runs`; until the v1 facade (P1-18)
//! gives them a typed home they are kept verbatim in the passthrough table, so the facade can answer replays from
//! there.

use crate::manifest::Typed;

/// `runs(id, status, data)` (`swarmhub/store.py:36`).
pub const RUNS: Typed = Typed {
    table: "runs",
    kind: kordlet_domain::entities::run::KIND,
    columns: &["status"],
    volatile: &[],
};

/// `messages(id, run_id, data)` (`swarmhub/store.py:42`).
pub const MESSAGES: Typed = Typed {
    table: "messages",
    kind: kordlet_domain::entities::message::KIND,
    columns: &["run_id"],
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
    fn a_run_whose_status_column_disagrees_is_also_kept_verbatim() {
        let row = |column: &str| V1Row {
            table: "runs".into(),
            key: json!(["run-1"]),
            columns: serde_json::from_value(json!({
                "id": "run-1", "status": column, "data": {"id": "run-1", "status": "running", "project": "demo"}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let ops = ops_for_row(&row("running")).ops;
        assert!(matches!(&ops[0], Op::Doc { kind, .. } if *kind == RUNS.kind));
        assert!(matches!(&ops[1], Op::Clear { .. }));
        let ops = ops_for_row(&row("failed")).ops;
        assert!(matches!(&ops[1], Op::Doc { kind, .. } if *kind == crate::import::settings::PASSTHROUGH));
    }

    #[test]
    fn a_message_keeps_its_run() {
        let row = V1Row {
            table: "messages".into(),
            key: json!(["msg-1"]),
            columns: serde_json::from_value(json!({
                "id": "msg-1", "run_id": "run-1", "data": {"id": "msg-1", "run_id": "run-1", "role": "user"}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let ops = ops_for_row(&row).ops;
        let Op::Doc { kind, id, doc } = &ops[0] else {
            panic!("doc")
        };
        assert_eq!(*kind, MESSAGES.kind);
        assert_eq!(id, "msg-1");
        assert_eq!(doc.get("role"), Some(&json!("user")));
    }
}
