//! v1 `workers`, `nodes`, worker liveness and node permission profiles.
//!
//! * A worker row becomes the domain's `worker` document. `last_seen`, which v1 rewrites on every claim and
//!   heartbeat, is not a document field: its exact value stays in the `volatile` table and the instant goes to
//!   `worker_liveness` (`ARCHITECTURE.md` 3.4).
//! * A node row becomes a `node` document; only the credential's SHA-256 is stored, as in v1.
//! * Node permission settings become explicit bypass enrollments: for every enrolled, unrevoked node the effective
//!   permission mode of each harness is computed as v1's `effective_profile` does (`swarmhub/execution_settings.py`
//!   `_defaults` and `effective_profile`): the built-in default (`swarmhub/worker_modes.py`), overlaid by the
//!   `execution_defaults` setting, overlaid by the node's `execution_profiles` override; a `null` mode at either
//!   level means the built-in default, as v1's `validate_permission_mode` reads it. Every mode that skips the
//!   harness's own permission checks becomes an enrollment, stored in the journal setting [`BYPASS_KEY`] and
//!   reported.
//! * `worker.registered` events (72.5% of v1's event bytes) are counted into hourly liveness buckets (setting
//!   [`LIVENESS_KEY`]) and their raw rows are stored as gzip JSON-lines blobs in the content-addressed store
//!   (setting [`REGISTERED_BLOBS_KEY`]): one per import, and in the tailer one per [`REGISTERED_ROWS_PER_BLOB`]
//!   registrations (the range not yet stored is the setting [`REGISTERED_PENDING_KEY`]). Nothing is discarded.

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
/// The setting with the `worker.registered` rows copied but not yet in a blob: a [`Pending`].
pub const REGISTERED_PENDING_KEY: &str = "v1.import.worker_registered_pending";
/// How many registrations the tailer collects before it stores them as a blob.
pub const REGISTERED_ROWS_PER_BLOB: u64 = 10_000;

/// The setting with the bypass enrollments of the last import or sweep: a list of [`BypassEnrollment`].
pub const BYPASS_KEY: &str = "v1.import.bypass_enrollments";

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
    /// The node's own profile chose the mode (otherwise the defaults apply).
    pub explicit: bool,
    /// Where the mode came from: `node`, `defaults` (the `execution_defaults` setting) or `builtin`.
    pub source: String,
}

/// The mode a profile sets for a harness, if it sets one; `null` means the built-in default.
fn profile_mode<'v>(profiles: Option<&'v Value>, harness: &str, builtin: &'v str) -> Option<&'v str> {
    let mode = profiles?.get(harness)?.as_object()?.get("permission_mode")?;
    Some(mode.as_str().unwrap_or(builtin))
}

/// The bypass enrollments of one `nodes` row, given the `execution_defaults` setting's value (if any).
pub fn bypass_enrollments(row: &V1Row, defaults: Option<&Value>) -> Vec<BypassEnrollment> {
    let Some(id) = row.key.get(0).and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(Value::Object(data)) = row.columns.get("data") else {
        return Vec::new();
    };
    if data.get("revoked").is_some_and(kordlet_domain::entities::run::truthy) {
        return Vec::new();
    }
    let profiles = data.get("execution_profiles");
    DEFAULT_MODES
        .iter()
        .filter_map(|(harness, builtin)| {
            let (mode, source) = match (
                profile_mode(profiles, harness, builtin),
                profile_mode(defaults, harness, builtin),
            ) {
                (Some(m), _) => (m, "node"),
                (None, Some(m)) => (m, "defaults"),
                (None, None) => (*builtin, "builtin"),
            };
            BYPASS_MODES.contains(&mode).then(|| BypassEnrollment {
                node: id.to_string(),
                harness: harness.to_string(),
                mode: mode.to_string(),
                explicit: source == "node",
                source: source.to_string(),
            })
        })
        .collect()
}

/// Computes the bypass enrollments of every node from the `nodes` table and the `execution_defaults` setting, and
/// stores them in the setting [`BYPASS_KEY`] (written only when they changed). Reads are paged.
pub fn sync_bypass(
    conn: &rusqlite::Connection,
    infos: &[crate::manifest::TableInfo],
    journal: &Journal,
    now: TsUs,
) -> Result<Vec<BypassEnrollment>, ImportError> {
    let Some(nodes) = infos.iter().find(|t| t.name == "nodes") else {
        return Ok(Vec::new());
    };
    let defaults = match infos.iter().find(|t| t.name == "settings") {
        Some(settings) => crate::manifest::read_where(conn, settings, "key", "execution_defaults", 1)?
            .into_iter()
            .next()
            .and_then(|r| r.columns.get("data").cloned()),
        None => None,
    };
    let mut out = Vec::new();
    let mut after = 0;
    loop {
        let rows = crate::manifest::read_rows(conn, nodes, after, 500)?;
        let Some((last, _)) = rows.last() else { break };
        after = *last;
        for (_, row) in &rows {
            out.extend(bypass_enrollments(row, defaults.as_ref()));
        }
    }
    let value = serde_json::to_value(&out).map_err(|e| ImportError::Invalid(e.to_string()))?;
    crate::import::events::apply_ops(
        journal,
        vec![Op::Setting {
            key: BYPASS_KEY.to_string(),
            value,
        }],
        now,
    )?;
    Ok(out)
}

/// The `worker.registered` rows copied but not yet in a blob: the first and last v1 id and how many there are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub from_id: Option<i64>,
    pub through_id: i64,
    pub rows: u64,
}

/// Liveness buckets of `worker.registered` events, and the range of their raw rows not yet stored as a blob,
/// collected while events are copied. The raw rows are never held in memory between passes: a flush re-reads the
/// pending id range from the v1 database (v1 never deletes events), so a tail pass that sees one registration writes
/// two small settings of a fixed size and no blob.
#[derive(Debug, Default)]
pub struct Liveness {
    buckets: Map<String, Value>,
    pending: Pending,
    changed: bool,
}

impl Liveness {
    /// The buckets and pending range stored so far.
    pub fn load(journal: &Journal) -> Result<Self, ImportError> {
        let read = journal.readers();
        Ok(Liveness {
            buckets: read
                .setting(LIVENESS_KEY)?
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            pending: read
                .setting(REGISTERED_PENDING_KEY)?
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            changed: false,
        })
    }

    /// The registrations copied and not yet stored in a blob.
    pub fn pending(&self) -> &Pending {
        &self.pending
    }

    /// Counts one event row if it is a `worker.registered`.
    pub fn observe(&mut self, row: &V1Row) {
        if row.text("kind") != Some("worker.registered") {
            return;
        }
        let id = row.key.get(0).and_then(Value::as_i64).unwrap_or(0);
        self.pending.from_id.get_or_insert(id);
        self.pending.through_id = id;
        self.pending.rows += 1;
        self.changed = true;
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
    }

    /// The bucket and pending-range settings, when they changed since the last call. They commit with the event
    /// cursor, so a crash never loses or double-counts a registration.
    pub fn bucket_ops(&mut self) -> Vec<Op> {
        if !std::mem::take(&mut self.changed) {
            return Vec::new();
        }
        vec![
            Op::Setting {
                key: LIVENESS_KEY.to_string(),
                value: Value::Object(self.buckets.clone()),
            },
            Op::Setting {
                key: REGISTERED_PENDING_KEY.to_string(),
                value: serde_json::to_value(&self.pending).unwrap_or(Value::Null),
            },
        ]
    }

    /// Stores the pending raw rows as one blob (gzip, no timestamp in the header, so the bytes are deterministic)
    /// once at least `min_rows` are pending; the import flushes with 1, the tailer with
    /// [`REGISTERED_ROWS_PER_BLOB`], so the blob list grows by one entry per that many registrations.
    pub fn flush(
        &mut self,
        conn: &rusqlite::Connection,
        events: &crate::manifest::TableInfo,
        journal: &Journal,
        min_rows: u64,
    ) -> Result<Vec<Op>, ImportError> {
        let Some(from_id) = self.pending.from_id else {
            return Ok(Vec::new());
        };
        if self.pending.rows == 0 || self.pending.rows < min_rows.max(1) {
            return Ok(Vec::new());
        }
        let through_id = self.pending.through_id;
        let mut lines = Vec::new();
        let mut rows = 0u64;
        let mut after = from_id.saturating_sub(1);
        'read: loop {
            let batch = crate::manifest::read_rows(conn, events, after, 500)?;
            let Some((last, _)) = batch.last() else { break };
            after = *last;
            for (id, row) in &batch {
                if *id > through_id {
                    break 'read;
                }
                if row.text("kind") == Some("worker.registered") {
                    lines.extend_from_slice(&canonical_json(&hash_form(row)));
                    lines.push(b'\n');
                    rows += 1;
                }
            }
        }
        let mut gz = flate2::GzBuilder::new()
            .mtime(0)
            .write(Vec::new(), flate2::Compression::default());
        gz.write_all(&lines)?;
        let bytes = gz.finish()?;
        let digest = journal.cas().put(&bytes)?;
        let mut blobs = journal
            .readers()
            .setting(REGISTERED_BLOBS_KEY)?
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        blobs.push(json!({
            "sha256": digest.hex(),
            "rows": rows,
            "from_id": from_id,
            "through_id": through_id,
        }));
        self.pending = Pending::default();
        Ok(vec![
            Op::Setting {
                key: REGISTERED_BLOBS_KEY.to_string(),
                value: Value::Array(blobs),
            },
            Op::Setting {
                key: REGISTERED_PENDING_KEY.to_string(),
                value: serde_json::to_value(&self.pending).unwrap_or(Value::Null),
            },
        ])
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
        let defaults = bypass_enrollments(&node(json!({"id": "worker-1"})), None);
        assert_eq!(defaults.len(), 2);
        assert!(defaults.iter().all(|e| !e.explicit && e.source == "builtin"));
        let chosen = bypass_enrollments(
            &node(json!({
                "id": "worker-1",
                "execution_profiles": {"codex": {"permission_mode": "read_only"},
                                       "claude": {"permission_mode": "bypass_permissions"}}
            })),
            None,
        );
        assert_eq!(
            chosen,
            vec![BypassEnrollment {
                node: "worker-1".into(),
                harness: "claude".into(),
                mode: "bypass_permissions".into(),
                explicit: true,
                source: "node".into(),
            }]
        );
        assert!(bypass_enrollments(&node(json!({"revoked": true})), None).is_empty());
    }

    #[test]
    fn the_execution_defaults_setting_applies_under_the_node_override() {
        let settings = json!({"claude": {"permission_mode": "accept_edits"}, "codex": {"model": "m"}});
        // The setting turns claude's bypass off; codex keeps the built-in full access.
        let plain = bypass_enrollments(&node(json!({"id": "worker-1"})), Some(&settings));
        assert_eq!(plain.len(), 1);
        assert_eq!(
            (plain[0].harness.as_str(), plain[0].source.as_str()),
            ("codex", "builtin")
        );
        // A node override wins over the setting, and a null mode means the built-in default.
        let node_on = bypass_enrollments(
            &node(json!({"execution_profiles": {"claude": {"permission_mode": null}}})),
            Some(&settings),
        );
        assert!(node_on.iter().any(|e| e.harness == "claude" && e.source == "node"));
        let settings_on = json!({"codex": {"permission_mode": "full_access"}});
        let from_settings = bypass_enrollments(&node(json!({})), Some(&settings_on));
        assert!(
            from_settings
                .iter()
                .any(|e| e.harness == "codex" && e.source == "defaults")
        );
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
        let [Op::Setting { value, .. }, Op::Setting { key, .. }] = &ops[..] else {
            panic!("the buckets and the pending range")
        };
        assert_eq!(key, REGISTERED_PENDING_KEY);
        assert_eq!(
            value,
            &json!({"worker-1": {"1767225600000000": 2, "1767229200000000": 1}})
        );
        assert!(l.bucket_ops().is_empty());
        assert_eq!(
            l.pending(),
            &Pending {
                from_id: Some(1),
                through_id: 3,
                rows: 3
            }
        );
    }
}
