//! Entity `card`: a board card (`board_cards.data`).

use kordlet_types::{EntityKind, IndexArg, IndexSpec};
use serde_json::{Map, Value};

use crate::entities::run::{text_of, v1_entity};

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("card");

v1_entity! {
    /// A `board_cards.data` row (`swarmhub/board.py:515-520` and the fields the board, Trash and follow-ups add).
    pub struct Card [KIND] {
        id: String,
        project: String,
        title: String,
        description: String,
        lane: String,
        assignee: Map<String, Value>,
        target_branch: String,
        assignment_explicit: bool,
        completion_action: String,
        autopilot: bool,
        ci_autofix: bool,
        run_id: String,
        revision: i64,
        created_at: String,
        updated_at: String,
        terminal_permissions: Map<String, Value>,
        depends_on_cards: Vec<String>,
        external_plan: Value,
        base_commit: String,
        origin: Value,
        merge: Value,
        deployment: Value,
        completion: Value,
        followup: Value,
        run_history: Vec<Value>,
        managed_externally: bool,
        deleted_at: String,
        restored_at: String,
        restore_paused: bool,
        deletion: Value,
    }
}

impl Card {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
}

fn by_project(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "project")
}

fn by_run(doc: &Value) -> Vec<IndexArg> {
    text_of(doc, "run_id")
}

/// The index of the cards on autopilot, by project: a card whose `autopilot` is set and that is not managed
/// externally. The board tick looks at these cards only.
/// The name carries a version: the index is a condition, not a field copy, and a table is rebuilt only when its
/// name or columns change, so bump the suffix whenever the condition that fills it changes.
pub const AUTOPILOT_INDEX: &str = "card_autopilot_v1";

fn by_autopilot(doc: &Value) -> Vec<IndexArg> {
    let on = |key: &str| doc.get(key).is_some_and(crate::entities::run::truthy);
    if on("autopilot") && !on("managed_externally") {
        text_of(doc, "project")
    } else {
        Vec::new()
    }
}

/// Registration point: the indexes this entity declares. `card_project` is v1's `board_cards.project` column;
/// [`AUTOPILOT_INDEX`] serves the board tick.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: "card_project",
            kind: KIND,
            columns: &["project"],
            extract: by_project,
        },
        IndexSpec {
            name: "card_run",
            kind: KIND,
            columns: &["run_id"],
            extract: by_run,
        },
        IndexSpec {
            name: AUTOPILOT_INDEX,
            kind: KIND,
            columns: &["project"],
            extract: by_autopilot,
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
    fn the_autopilot_index_holds_the_cards_on_autopilot_that_are_not_managed_elsewhere() {
        let key = |doc: serde_json::Value| by_autopilot(&doc);
        assert_eq!(
            key(json!({"project": "demo", "autopilot": true})),
            [IndexArg::from("demo")]
        );
        assert_eq!(
            key(json!({"project": "demo", "autopilot": 1})),
            [IndexArg::from("demo")]
        );
        assert!(key(json!({"project": "demo", "autopilot": false})).is_empty());
        assert!(key(json!({"project": "demo"})).is_empty());
        assert!(key(json!({"project": "demo", "autopilot": true, "managed_externally": true})).is_empty());
        assert!(key(json!({"autopilot": true})).is_empty(), "no project, no key");
    }

    #[test]
    fn a_new_card_round_trips() {
        let row = json!({"id": "card-1", "project": "demo", "title": "T", "description": "", "lane": "backlog",
            "assignee": {"harness": "codex", "worker_id": null}, "target_branch": null, "assignment_explicit": false,
            "completion_action": "merge", "autopilot": true, "ci_autofix": true, "run_id": null, "revision": 0,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"});
        let card = Card::from_v1(&row).unwrap();
        assert_eq!(card.id(), "card-1");
        assert!(card.run_id.is_null());
        assert_round_trip::<Card>(&row);
        assert_eq!(indexes()[0].key(&row), Some(vec![IndexArg::from("demo")]));
        assert_eq!(indexes()[1].key(&row), None);
    }

    proptest! {
        #[test]
        fn synthetic_cards_round_trip(row in v1_row(<Card as V1Entity>::FIELDS)) {
            assert_round_trip::<Card>(&row);
        }
    }
}
