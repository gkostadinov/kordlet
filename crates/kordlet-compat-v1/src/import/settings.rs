//! v1's `settings(key, data)` namespaces, and the passthrough table for every row without a typed home.
//!
//! A setting in one of the namespaces v1 writes (every `set_setting` and `store.setting` key in `swarmhub/`, listed
//! in [`KNOWN_KEYS`] and [`KNOWN_PREFIXES`]; `ARCHITECTURE.md` 11.3) becomes the domain's `settings` entity, which `View::setting` answers. Any other key, a row of a table this binary
//! does not know, a module table without a typed v2 entity yet (`auth_*`, `submissions`, `board_submissions`,
//! `brainstorm_requests`), an event of an unknown kind, and a typed row whose columns cannot be rebuilt from its
//! document, is kept verbatim in the passthrough entity: `{"table", "key", "row"}`, the row in hash form (a job's
//! lease token as its hash). Passthrough documents are journaled like every other document, so a rebuild restores
//! them and every v1 row stays reachable. The deciders keep the idempotency receipts they write in v1's form here
//! too (`kordlet_domain::view::v1_row_event`), so the mirror carries them back at handback. `hub_intake_origins` and
//! `session_history_imports` are typed (`manifest::COLUMNAR`).

use std::collections::BTreeSet;

use kordlet_journal::{Journal, ReadPool};
use kordlet_types::canonical::canonical_string;
use kordlet_types::{EntityKind, canonical_json};
use serde_json::{Map, Value, json};

use crate::import::events::Op;
use crate::manifest::{ImportError, TYPED, TableInfo, V1Row};

/// The kind of passthrough documents.
pub const PASSTHROUGH: EntityKind = EntityKind::new("v1_passthrough");

/// Setting keys v1 writes, exactly.
pub const KNOWN_KEYS: &[&str] = &[
    "paused",
    "execution_defaults",
    "managed_projects",
    "project_catalog",
    "project_catalog_sources",
    "project_history_bindings",
    "archived_projects",
    "history_worker_projects",
    "session_history:cursor",
    "session_history:status",
    "hub_intake:status",
];

/// Setting key prefixes v1 writes.
pub const KNOWN_PREFIXES: &[&str] = &[
    "recovery:",
    "ci_recovery:",
    "task_lifecycle:",
    "task_request:",
    "followup:",
    "operator-retry:",
    "operator-repair:",
    "publication-completion:",
    "publication-reconcile:",
    "accounts:",
    "github:",
    "project_enrollment:",
    "project_request:",
    "catalog_request:",
    "execution_request:",
    "history_followup:",
    "history_context:",
];

/// Setting keys the Rust controller writes outside v1's namespaces. v1 never writes them, but a handback mirrors every
/// setting into v1's `settings` table, which v1 keeps as it is; typed here, a flip after a handback gives them back to
/// the deciders. Kept as passthrough rows, `View::setting` did not answer them: the model calls' caps ledger and
/// backoff, the bounded list of learning scopes and the owner's Paseo execution defaults were lost on the way back.
pub const V2_KEYS: &[&str] = &[
    kordlet_domain::model_call::STATE_SETTING,
    kordlet_domain::command::kit::POWER_SCOPES_SETTING,
    kordlet_domain::exec_settings::PASEO_DEFAULTS_KEY,
    // RETRY-DISPLAY-01: the routes that just failed their sign-in or the context-only safety check.
    kordlet_domain::sched::route::CAUTION_SETTING,
    // DEST-UPDATE-01: the updates waiting their turn per destination; lost, their cards would wait for nothing.
    kordlet_domain::destination::QUEUE_KEY,
];

/// Whether a setting key is in a namespace v1 writes, or is one of the Rust controller's own ([`V2_KEYS`]).
pub fn is_known(key: &str) -> bool {
    KNOWN_KEYS.contains(&key) || KNOWN_PREFIXES.iter().any(|p| key.starts_with(p)) || V2_KEYS.contains(&key)
}

/// The settings document of a row in a known namespace.
pub fn typed_op(row: &V1Row) -> Option<Op> {
    let key = row.key.get(0)?.as_str()?;
    if !is_known(key) {
        return None;
    }
    let mut doc = Map::new();
    doc.insert("key".to_string(), Value::String(key.to_string()));
    doc.insert(
        "data".to_string(),
        row.columns.get("data").cloned().unwrap_or(Value::Null),
    );
    Some(Op::Doc {
        kind: kordlet_domain::entities::settings::KIND,
        id: key.to_string(),
        doc,
    })
}

/// The settings rows the journal holds, in hash form: `(key, form)`.
pub fn typed_rows(read: &ReadPool) -> Result<Vec<(Value, Value)>, ImportError> {
    let mut out = Vec::new();
    for doc in read.entities_of(kordlet_domain::entities::settings::KIND)? {
        let Value::Object(map) = &doc.doc else { continue };
        if map.is_empty() {
            continue;
        }
        let data = map.get("data").cloned().unwrap_or(Value::Null);
        out.push((json!([doc.id]), json!({"key": doc.id, "data": data})));
    }
    Ok(out)
}

/// The passthrough id of a row: its table and canonical primary key.
pub fn passthrough_id(table: &str, key: &Value) -> String {
    format!("{table}/{}", canonical_string(key))
}

/// Keeps a row verbatim (in hash form).
pub fn passthrough_op(row: &V1Row, form: &Value) -> Op {
    let mut doc = Map::new();
    doc.insert("table".to_string(), Value::String(row.table.clone()));
    doc.insert("key".to_string(), row.key.clone());
    doc.insert("row".to_string(), form.clone());
    Op::Doc {
        kind: PASSTHROUGH,
        id: passthrough_id(&row.table, &row.key),
        doc,
    }
}

/// Removes a verbatim copy a typed row no longer needs.
pub fn clear_passthrough_op(row: &V1Row) -> Op {
    Op::Clear {
        kind: PASSTHROUGH,
        id: passthrough_id(&row.table, &row.key),
    }
}

/// The passthrough rows the journal holds: `(table, key, form)`.
pub fn passthrough_rows(read: &ReadPool) -> Result<Vec<(String, Value, Value)>, ImportError> {
    let mut out = Vec::new();
    for doc in read.entities_of(PASSTHROUGH)? {
        let (Some(table), Some(key), Some(row)) = (
            doc.doc.get("table").and_then(Value::as_str),
            doc.doc.get("key"),
            doc.doc.get("row"),
        ) else {
            continue;
        };
        out.push((table.to_string(), key.clone(), row.clone()));
    }
    Ok(out)
}

/// Clears for every document of `info`'s table whose v1 row is not in `seen` (canonical primary keys): v1 deleted
/// it (`auth_challenges`, `auth_sessions` and revoked `auth_credentials` are deleted by v1).
pub fn clears_for_missing(
    journal: &Journal,
    info: &TableInfo,
    seen: &BTreeSet<Vec<u8>>,
) -> Result<Vec<Op>, ImportError> {
    let read = journal.readers();
    let mut out = Vec::new();
    let present = |doc: &Value| doc.as_object().is_some_and(|m| !m.is_empty());
    for doc in read.entities_of(PASSTHROUGH)? {
        if doc.doc.get("table").and_then(Value::as_str) != Some(info.name.as_str()) {
            continue;
        }
        let key = doc.doc.get("key").cloned().unwrap_or(Value::Null);
        if !seen.contains(&canonical_json(&key)) {
            out.push(Op::Clear {
                kind: PASSTHROUGH,
                id: doc.id,
            });
        }
    }
    let kind = if info.name == "settings" {
        Some(kordlet_domain::entities::settings::KIND)
    } else {
        TYPED.iter().find(|t| t.table == info.name).map(|t| t.kind.clone())
    };
    if let Some(kind) = kind {
        for doc in read.entities_of(kind.clone())? {
            if present(&doc.doc) && !seen.contains(&canonical_json(&json!([doc.id]))) {
                out.push(Op::Clear {
                    kind: kind.clone(),
                    id: doc.id,
                });
            }
        }
    }
    if let Some(spec) = crate::manifest::COLUMNAR.iter().find(|t| t.table == info.name) {
        for doc in read.entities_of(spec.kind.clone())? {
            let Value::Object(map) = &doc.doc else { continue };
            if map.is_empty() {
                continue;
            }
            let key = crate::manifest::columnar_row(spec, &doc.id, map)
                .remove(spec.key)
                .unwrap_or(Value::Null);
            if !seen.contains(&canonical_json(&json!([key]))) {
                out.push(Op::Clear {
                    kind: spec.kind.clone(),
                    id: doc.id,
                });
            }
        }
    }
    Ok(out)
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

    fn setting(key: &str, data: Value) -> V1Row {
        V1Row {
            table: "settings".into(),
            key: json!([key]),
            columns: serde_json::from_value(json!({"key": key, "data": data})).unwrap(),
            nonfinite: false,
        }
    }

    #[test]
    fn known_namespaces_are_typed_and_others_pass_through() {
        assert!(is_known("paused"));
        assert!(is_known("recovery:run-1"));
        assert!(is_known("operator-retry:abc"));
        assert!(!is_known("custom:thing"));
        assert!(!is_known("pause"));
        // DEST-UPDATE-01: the waiting updates come back typed after a handback.
        assert!(is_known("destination_update_queue"));
        let Some(Op::Doc { kind, id, doc }) = typed_op(&setting("paused", json!(true))) else {
            panic!("typed")
        };
        assert_eq!(kind, kordlet_domain::entities::settings::KIND);
        assert_eq!(id, "paused");
        assert_eq!(Value::Object(doc), json!({"key": "paused", "data": true}));
        assert!(typed_op(&setting("custom:thing", json!(1))).is_none());
    }

    #[test]
    fn the_domain_writes_v1_receipts_as_these_passthrough_documents() {
        // The deciders keep v1's idempotency rows (`board_submissions`, `submissions`) as passthrough documents, so
        // the mirror writes them back at handback: the kind and the id must be these.
        assert_eq!(PASSTHROUGH, kordlet_domain::view::V1_PASSTHROUGH);
        let key = json!(["logical-card"]);
        assert_eq!(
            passthrough_id("board_submissions", &key),
            kordlet_domain::view::v1_passthrough_id("board_submissions", &key)
        );
    }

    #[test]
    fn passthrough_documents_name_table_and_key() {
        let row = setting("custom:thing", json!({"a": 1}));
        let Op::Doc { kind, id, doc } = passthrough_op(&row, &json!({"key": "custom:thing", "data": {"a": 1}})) else {
            panic!("doc")
        };
        assert_eq!(kind, PASSTHROUGH);
        assert_eq!(id, "settings/[\"custom:thing\"]");
        assert_eq!(doc.get("table"), Some(&json!("settings")));
        assert_eq!(doc.get("key"), Some(&json!(["custom:thing"])));
    }
}
