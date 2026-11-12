//! Entity `project`: an enrolled project's policy, as v1 keeps it in `config["projects"][id]`.

use kordlet_types::{EntityKind, IndexSpec};
use serde_json::{Map, Value};

use crate::entities::run::v1_entity;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("project");

v1_entity! {
    /// One project policy (`swarmhub/config.py`, `swarmhub/projects.py`), with its id.
    pub struct Project [KIND] {
        id: String,
        name: String,
        authorization: String,
        planner_harness: String,
        review_harness: String,
        allowed_harnesses: Vec<String>,
        max_attempts: i64,
        max_parallel: i64,
        max_repairs: i64,
        timeout_s: i64,
        implement_timeout_s: i64,
        parallel_steps: bool,
        auto_deploy: bool,
        auto_merge: bool,
        ci_autofix: bool,
        completion_action: String,
        test_commands: Vec<Value>,
        github_repo: String,
        health_url: String,
        managed: bool,
        history_only: bool,
        recovery: Map<String, Value>,
        environments: Value,
        history_directories: Vec<Value>,
        archived: bool,
    }
}

impl Project {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }

    /// `allowed_harnesses`, with v1's default `["codex", "claude"]`.
    pub fn allowed_harnesses(&self) -> Vec<String> {
        self.allowed_harnesses
            .get()
            .cloned()
            .unwrap_or_else(|| vec!["codex".to_string(), "claude".to_string()])
    }
}

/// Registration point: the indexes this entity declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::entities::run::V1Entity;
    use crate::entities::run::testing::{assert_round_trip, v1_row};

    #[test]
    fn a_policy_round_trips_with_v1_defaults() {
        let row = json!({"id": "demo", "authorization": "Work on the demo repository.", "max_attempts": 2,
            "test_commands": [["make", "test"]], "recovery": {"enabled": true}});
        let project = Project::from_v1(&row).unwrap();
        assert_eq!(project.id(), "demo");
        assert_eq!(project.allowed_harnesses(), ["codex", "claude"]);
        assert_round_trip::<Project>(&row);
    }

    proptest! {
        #[test]
        fn synthetic_projects_round_trip(row in v1_row(<Project as V1Entity>::FIELDS)) {
            assert_round_trip::<Project>(&row);
        }
    }
}
