//! Entity `node`: an enrolled machine credential (`nodes.data`).

use kordlet_types::{EntityKind, IndexSpec};

use crate::entities::run::v1_entity;

/// The kind of document this file owns.
pub const KIND: EntityKind = EntityKind::new("node");

v1_entity! {
    /// A `nodes.data` row (`swarmhub/store.py:40`; `management.py:76-150`). Only the sha256 of the credential is stored.
    pub struct Node [KIND] {
        id: String,
        machine: String,
        projects: Vec<String>,
        enabled: bool,
        revoked: bool,
        credential_hash: String,
        created_at: String,
        created_by: String,
        revoked_at: String,
    }
}

impl Node {
    /// The id, or the empty string.
    pub fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
}

/// Registration point: the indexes this entity declares. Nodes have no status column in v1.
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
    fn an_enrolled_node_round_trips() {
        let row = json!({"id": "worker-1", "machine": "host-a", "projects": ["demo"], "enabled": true, "revoked": false,
            "credential_hash": "ab", "created_at": "2026-01-01T00:00:00Z", "created_by": "operator", "revoked_at": null});
        let node = Node::from_v1(&row).unwrap();
        assert_eq!(node.id(), "worker-1");
        assert!(node.revoked_at.is_null());
        assert_round_trip::<Node>(&row);
    }

    proptest! {
        #[test]
        fn synthetic_nodes_round_trip(row in v1_row(<Node as V1Entity>::FIELDS)) {
            assert_round_trip::<Node>(&row);
        }
    }
}
