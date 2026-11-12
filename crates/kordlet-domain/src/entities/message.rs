//! Entity `message`: one chat turn of a run (`messages.data`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::{Map, Value};

use crate::entities::run::{text_of, v1_entity};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("message");

v1_entity! {
    /// A `messages.data` row (R:kordlet-core-state section 3).
    pub struct Message [KIND] {
        id: String,
        run_id: String,
        role: String,
        text: String,
        created_at: String,
        job_id: String,
        in_reply_to: String,
        status: String,
        source: String,
        action: Map<String, Value>,
    }
}

impl Message {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
}

fn by_run(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "run_id")
}

/// Registration point: the indexes this entity declares. `message_run` is v1's `Store.all("messages", run_id)`.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: "message_run",
        kind: KIND,
        columns: &["run_id"],
        extract: by_run,
    }]
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::entities::run::V1Entity;
    use crate::entities::run::testing::{assert_round_trip, v1_row};

    #[test]
    fn a_message_round_trips_and_is_indexed_by_run() {
        let row = json!({"id": "msg-1", "run_id": "run-1", "role": "user", "text": "Add a page",
            "created_at": "2026-01-01T00:00:00Z"});
        assert_round_trip::<Message>(&row);
        assert_eq!(Message::from_v1(&row).unwrap().id(), "msg-1");
        assert_eq!(indexes()[0].key(&row), Some(vec![IndexArg::from("run-1")]));
    }

    proptest! {
        #[test]
        fn synthetic_messages_round_trip(row in v1_row(<Message as V1Entity>::FIELDS)) {
            assert_round_trip::<Message>(&row);
        }
    }
}
