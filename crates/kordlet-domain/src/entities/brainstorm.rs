//! Entity `brainstorm`: a brainstorm draft (`brainstorm_drafts.data`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::{Map, Value};

use crate::entities::run::{text_of, v1_entity};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("brainstorm");

v1_entity! {
    /// A `brainstorm_drafts.data` row (`swarmhub/brainstorm.py:345-349`). Committed drafts are immutable.
    pub struct Brainstorm [KIND] {
        id: String,
        project: String,
        title: String,
        brain_harness: String,
        brain_worker_id: String,
        autopilot: bool,
        ci_autofix: bool,
        target_branch: String,
        revision: i64,
        status: String,
        messages: Vec<Value>,
        questions: Vec<Value>,
        answers: Map<String, Value>,
        plan: Value,
        brain_run_id: String,
        active_job_id: String,
        created_cards: Vec<Value>,
        created_at: String,
        updated_at: String,
        deleted_at: String,
    }
}

impl Brainstorm {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
}

fn by_project(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "project")
}

/// Registration point: the indexes this entity declares. `brainstorm_project` is v1's `brainstorm_drafts.project`;
/// `brainstorm_live_idea` holds the drafts whose idea is live (`crate::ideas::live_key`).
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: "brainstorm_project",
            kind: KIND,
            columns: &["project"],
            extract: by_project,
        },
        IndexSpec {
            name: crate::ideas::LIVE_INDEX,
            kind: KIND,
            columns: &["live"],
            extract: crate::ideas::live_key,
        },
    ]
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::entities::run::V1Entity;
    use crate::entities::run::testing::{assert_round_trip, v1_row};

    #[test]
    fn a_thinking_draft_round_trips() {
        let row = json!({"id": "draft-1", "project": "demo", "title": "Idea", "brain_harness": "codex",
            "autopilot": false, "ci_autofix": true, "target_branch": null, "revision": 0, "status": "thinking",
            "messages": [{"id": "message-1", "role": "user", "text": "Idea"}], "questions": [], "answers": {},
            "plan": null, "brain_run_id": "run-1", "active_job_id": null, "created_cards": []});
        assert_eq!(Brainstorm::from_v1(&row).unwrap().id(), "draft-1");
        assert_round_trip::<Brainstorm>(&row);
    }

    proptest! {
        #[test]
        fn synthetic_drafts_round_trip(row in v1_row(<Brainstorm as V1Entity>::FIELDS)) {
            assert_round_trip::<Brainstorm>(&row);
        }
    }
}
