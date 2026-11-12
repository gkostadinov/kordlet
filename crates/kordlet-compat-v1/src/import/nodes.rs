//! v1 `workers`, `nodes`, worker liveness and node permission profiles.
//!
//! * A worker row becomes the domain's `worker` document. `last_seen`, which v1 rewrites on every claim and
//!   heartbeat, is not a document field: its exact value stays in the `volatile` table and the instant goes to
//!   `worker_liveness` (`ARCHITECTURE.md` 3.4).
//! * A node row becomes a `node` document; only the credential's SHA-256 is stored, as in v1.
//! * Node permission settings become explicit bypass enrollments: for every enrolled, unrevoked node the effective
//!   permission mode of each harness is computed (its `execution_profiles` override, else v1's default,
//!   `swarmhub/worker_modes.py`), and every mode that skips the harness's own permission checks is reported.
//! * `worker.registered` events (72.5% of v1's event bytes) are counted into hourly liveness buckets (setting
//!   [`LIVENESS_KEY`]) and their raw rows are stored as one gzip JSON-lines blob per import in the content-addressed
//!   store (setting [`REGISTERED_BLOBS_KEY`]). Nothing is discarded.

use std::io::Write;

use kordlet_journal::Journal;
use kordlet_types::{TsUs, canonical_json, parse_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::import::events::Op;
use crate::manifest::{ImportError, RowOps, Split, Typed, V1Row, hash_form};

/// `workers(id, data)` (`swarmhub/store.py:39`).
pub const WORKERS: Typed = Typed {
    table: "workers",
    kind: kordlet_domain::entities::worker::KIND,
    columns: &[],
    volatile: &["last_seen"],
};

/// `nodes(id, data)` (`swarmhub/store.py:40`).
pub const NODES: Typed = Typed {
    table: "nodes",
    kind: kordlet_domain::entities::node::KIND,
    columns: &[],
    volatile: &[],
};

/// The setting with the hourly `worker.registered` counts: `{worker: {hour start in unix microseconds: count}}`.
pub const LIVENESS_KEY: &str = "v1.import.liveness";
/// The setting with the compressed raw `worker.registered` rows: `[{sha256, rows, from_id, through_id}]`.
pub const REGISTERED_BLOBS_KEY: &str = "v1.import.worker_registered_blobs";

/// v1's default permission mode per harness (`swarmhub/worker_modes.py:7`).
pub const DEFAULT_MODES: &[(&str, &str)] = &[("codex", "full_access"), ("claude", "bypass_permissions")];
/// Modes that skip the harness's own permission checks.
pub const BYPASS_MODES: &[&str] = &["full_access", "bypass_permissions"];

/// The instant a worker was last seen goes to `worker_liveness`.
pub fn extra_ops(split: &Split, out: &mut RowOps) {
    let seen = split
        .volatile
        .iter()
        .find(|(k, _)| k == "last_seen")
        .and_then(|(_, v)| v.as_ref())
        .and_then(crate::import::jobs::epoch_us);
    if let Some(us) = seen {
        out.ops.push(Op::Seen {
            worker: split.id.clone(),
            at: TsUs(i64::try_from(us).unwrap_or(i64::MAX)),
        });
    }
}

/// A node whose harness runs without its own permission checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BypassEnrollment {
    pub node: String,
    pub harness: String,
    pub mode: String,
    /// The node's own profile chose the mode (otherwise v1's default applies).
    pub explicit: bool,
}

/// The bypass enrollments of one `nodes` row.
pub fn bypass_enrollments(row: &V1Row) -> Vec<BypassEnrollment> {
    let Some(id) = row.key.get(0).and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(Value::Object(data)) = row.columns.get("data") else {
        return Vec::new();
    };
    if data.get("revoked").is_some_and(kordlet_domain::entities::run::truthy) {
        return Vec::new();
    }
    let profiles = data.get("execution_profiles").and_then(Value::as_object);
    DEFAULT_MODES
        .iter()
        .filter_map(|(harness, default)| {
            let chosen = profiles
                .and_then(|p| p.get(*harness))
                .and_then(|p| p.get("permission_mode"))
                .and_then(Value::as_str);
            let mode = chosen.unwrap_or(default);
            BYPASS_MODES.contains(&mode).then(|| BypassEnrollment {
                node: id.to_string(),
                harness: harness.to_string(),
                mode: mode.to_string(),
                explicit: chosen.is_some(),
            })
        })
        .collect()
}

/// Liveness buckets and raw rows of `worker.registered` events, collected while events are copied.
#[derive(Debug, Default)]
pub struct Liveness {
    buckets: Map<String, Value>,
    changed: bool,
    lines: Vec<u8>,
    rows: u64,
    from_id: Option<i64>,
    through_id: i64,
    blobs: Vec<Value>,
}

impl Liveness {
    /// The buckets and blob list stored so far.
    pub fn load(journal: &Journal) -> Result<Self, ImportError> {
        let read = journal.readers();
        Ok(Liveness {
            buckets: read
                .setting(LIVENESS_KEY)?
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            blobs: read
                .setting(REGISTERED_BLOBS_KEY)?
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default(),
            ..Liveness::default()
        })
    }

    /// Counts one event row if it is a `worker.registered`.
    pub fn observe(&mut self, row: &V1Row) {
        if row.text("kind") != Some("worker.registered") {
            return;
        }
        let id = row.key.get(0).and_then(Value::as_i64).unwrap_or(0);
        self.from_id.get_or_insert(id);
        self.through_id = id;
        self.rows += 1;
        self.lines.extend_from_slice(&canonical_json(&hash_form(row)));
        self.lines.push(b'\n');
        let worker = row
            .columns
            .get("data")
            .and_then(|d| d.get("worker_id"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let Some(ts) = row.text("created_at").and_then(parse_rfc3339) else {
            return;
        };
        let hour = ts.0.div_euclid(3_600_000_000) * 3_600_000_000;
        let per = self.buckets.entry(worker).or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(per) = per {
            let count = per.get(&hour.to_string()).and_then(Value::as_u64).unwrap_or(0) + 1;
            per.insert(hour.to_string(), json!(count));
        }
        self.changed = true;
    }

    /// The bucket setting, when it changed since the last call.
    pub fn bucket_ops(&mut self) -> Vec<Op> {
        if !std::mem::take(&mut self.changed) {
            return Vec::new();
        }
        vec![Op::Setting {
            key: LIVENESS_KEY.to_string(),
            value: Value::Object(self.buckets.clone()),
        }]
    }

    /// Stores the raw rows seen as one blob (gzip, no timestamp in the header, so the bytes are deterministic).
    pub fn blob_ops(&mut self, journal: &Journal) -> Result<Vec<Op>, ImportError> {
        if self.rows == 0 {
            return Ok(Vec::new());
        }
        let mut gz = flate2::GzBuilder::new()
            .mtime(0)
            .write(Vec::new(), flate2::Compression::default());
        gz.write_all(&self.lines)?;
        let bytes = gz.finish()?;
        let digest = journal.cas().put(&bytes)?;
        self.blobs.push(json!({
            "sha256": digest.hex(),
            "rows": self.rows,
            "from_id": self.from_id,
            "through_id": self.through_id,
        }));
        self.rows = 0;
        self.lines.clear();
        self.from_id = None;
        Ok(vec![Op::Setting {
            key: REGISTERED_BLOBS_KEY.to_string(),
            value: Value::Array(self.blobs.clone()),
        }])
    }
}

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
    use super::*;
    use crate::manifest::ops_for_row;

    fn node(data: Value) -> V1Row {
        V1Row {
            table: "nodes".into(),
            key: json!(["worker-1"]),
            columns: serde_json::from_value(json!({"id": "worker-1", "data": data})).unwrap(),
            nonfinite: false,
        }
    }

    #[test]
    fn permission_profiles_become_explicit_enrollments() {
        let defaults = bypass_enrollments(&node(json!({"id": "worker-1"})));
        assert_eq!(defaults.len(), 2);
        assert!(defaults.iter().all(|e| !e.explicit));
        let chosen = bypass_enrollments(&node(json!({
            "id": "worker-1",
            "execution_profiles": {"codex": {"permission_mode": "read_only"},
                                   "claude": {"permission_mode": "bypass_permissions"}}
        })));
        assert_eq!(
            chosen,
            vec![BypassEnrollment {
                node: "worker-1".into(),
                harness: "claude".into(),
                mode: "bypass_permissions".into(),
                explicit: true
            }]
        );
        assert!(bypass_enrollments(&node(json!({"revoked": true}))).is_empty());
    }

    #[test]
    fn last_seen_goes_to_liveness_not_the_document() {
        let row = V1Row {
            table: "workers".into(),
            key: json!(["worker-1"]),
            columns: serde_json::from_value(json!({
                "id": "worker-1", "data": {"id": "worker-1", "machine": "host-a", "last_seen": 1767225600.25}
            }))
            .unwrap(),
            nonfinite: false,
        };
        let ops = ops_for_row(&row).ops;
        assert!(ops.contains(&Op::Seen {
            worker: "worker-1".into(),
            at: TsUs(1_767_225_600_250_000)
        }));
        let doc = ops
            .iter()
            .find_map(|op| match op {
                Op::Doc { doc, .. } => Some(doc.clone()),
                _ => None,
            })
            .unwrap();
        assert!(!doc.contains_key("last_seen"));
        assert!(
            ops.iter()
                .any(|op| matches!(op, Op::Volatile { key, value: Some(_), .. } if key == "last_seen"))
        );
    }

    #[test]
    fn registrations_are_counted_per_worker_and_hour() {
        let mut l = Liveness::default();
        for (id, at) in [
            (1, "2026-01-01T00:10:00+00:00"),
            (2, "2026-01-01T00:50:00+00:00"),
            (3, "2026-01-01T01:00:00+00:00"),
        ] {
            l.observe(&V1Row {
                table: "events".into(),
                key: json!([id]),
                columns: serde_json::from_value(json!({
                    "id": id, "run_id": null, "kind": "worker.registered",
                    "data": {"worker_id": "worker-1", "machine": "host-a"}, "created_at": at
                }))
                .unwrap(),
                nonfinite: false,
            });
        }
        let ops = l.bucket_ops();
        let [Op::Setting { value, .. }] = &ops[..] else {
            panic!("one setting")
        };
        assert_eq!(
            value,
            &json!({"worker-1": {"1767225600000000": 2, "1767229200000000": 1}})
        );
        assert!(l.bucket_ops().is_empty());
        assert_eq!(l.rows, 3);
    }
}
