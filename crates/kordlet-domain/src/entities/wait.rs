//! Entity `wait`: one per parked run's wait or owner stop (`crate::wait`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::Value;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("wait");
/// Waits by status (`open`, `cleared`).
pub const OPEN_INDEX: &str = "wait_status";
/// Waits by run.
pub const RUN_INDEX: &str = "wait_run";

fn text_of(doc: &Value, key: &str) -> Vec<IndexArg> {
    doc.get(key)
        .and_then(Value::as_str)
        .map(|s| vec![IndexArg::from(s)])
        .unwrap_or_default()
}

fn by_status(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "status")
}

fn by_run(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "run_id")
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: OPEN_INDEX,
            kind: KIND,
            columns: &["status"],
            extract: by_status,
        },
        IndexSpec {
            name: RUN_INDEX,
            kind: KIND,
            columns: &["run_id"],
            extract: by_run,
        },
    ]
}
