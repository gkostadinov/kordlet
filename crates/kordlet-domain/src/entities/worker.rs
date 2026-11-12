//! Entity `worker`: a registered worker process (`workers.data`).

use kordlet_types::{EntityKind, IndexSpec};
use serde_json::{Map, Number, Value};

use crate::entities::run::v1_entity;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("worker");

v1_entity! {
    /// A `workers.data` row (`swarmhub/store.py:39`; `controller.py:385-444`). `enabled`, `status`, `online` and `active_jobs` are
    /// derived by v1's snapshot and are not stored; `last_seen` is an epoch float that v2 keeps in `worker_liveness`
    /// and renders back for v1.
    pub struct Worker [KIND] {
        id: String,
        machine: String,
        harnesses: Vec<String>,
        projects: Vec<String>,
        capacity: i64,
        evidence_answers: bool,
        evidence_harnesses: Vec<String>,
        private_history: bool,
        private_history_node: String,
        local_harness_profiles: Map<String, Value>,
        publication_scopes: Vec<Value>,
        capabilities: Vec<String>,
        interactive_lane: bool,
        version: String,
        last_seen: Number,
        registered_at: String,
        update: Map<String, Value>,
    }
}

impl Worker {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
}

/// Registration point: the indexes this entity declares. Workers have no status column in v1; every filter is a scan.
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
    fn a_registered_worker_round_trips() {
        let row = json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
            "capacity": 2, "last_seen": 1700000000.5, "registered_at": "2026-01-01T00:00:00Z",
            "publication_scopes": [{"repo": "acme/demo", "branches": ["main"], "policy": "pr"}], "x_new": 1});
        let worker = Worker::from_v1(&row).unwrap();
        assert_eq!(worker.id(), "worker-1");
        assert_eq!(worker.capacity.get(), Some(&2));
        assert_eq!(worker.ext.get("x_new"), Some(&json!(1)));
        assert_round_trip::<Worker>(&row);
    }

    proptest! {
        #[test]
        fn synthetic_workers_round_trip(row in v1_row(<Worker as V1Entity>::FIELDS)) {
            assert_round_trip::<Worker>(&row);
        }
    }
}
