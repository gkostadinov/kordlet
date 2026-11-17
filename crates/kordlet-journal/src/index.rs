//! Index tables declared by `IndexSpec { name, kind, columns, extract }`.
//!
//! Each index is a table `ix_<name> (id TEXT PRIMARY KEY, c_<column> ANY, ...)` holding the key `extract` returns
//! for every document of its kind that is in the index. `put_entity` keeps the rows current in the same savepoint
//! as the document. At open, [`ensure`] creates missing tables, recreates and refills a table whose declaration
//! changed, and drops index tables this binary does not declare (a newer release recreates and refills its own, so
//! no table is ever stale). Index tables are rebuildable and are not part of the chain.

use std::collections::HashMap;

use kordlet_types::{EntityDoc, EntityKind, IndexArg, IndexSpec};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params, params_from_iter};

use crate::db::{JournalError, meta_delete, meta_get, meta_put};
use crate::entities::{DOC_COLUMNS, to_doc};
use crate::tx::TxError;

const META_PREFIX: &str = "index:";

/// The declared indexes, by name and by entity kind.
#[derive(Debug, Default)]
pub struct Registry {
    by_name: HashMap<&'static str, IndexSpec>,
    by_kind: HashMap<String, Vec<IndexSpec>>,
}

fn valid_ident(s: &str) -> bool {
    let mut b = s.bytes();
    s.len() <= 48 && matches!(b.next(), Some(b'a'..=b'z')) && b.all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

impl Registry {
    /// Checks and collects the specs: names and columns are lower snake case, names are unique.
    pub fn new(specs: Vec<IndexSpec>) -> Result<Self, JournalError> {
        let mut r = Registry::default();
        for spec in specs {
            if !valid_ident(spec.name) {
                return Err(JournalError::Invalid(format!(
                    "index name {:?} is not lower snake case",
                    spec.name
                )));
            }
            if spec.columns.is_empty() || spec.columns.iter().any(|c| !valid_ident(c)) {
                return Err(JournalError::Invalid(format!(
                    "index {} has a bad column list",
                    spec.name
                )));
            }
            if r.by_name.contains_key(spec.name) {
                return Err(JournalError::Invalid(format!("index {} is declared twice", spec.name)));
            }
            r.by_kind
                .entry(spec.kind.as_str().to_string())
                .or_default()
                .push(spec.clone());
            r.by_name.insert(spec.name, spec);
        }
        Ok(r)
    }

    /// The spec of an index.
    pub fn get(&self, name: &str) -> Option<&IndexSpec> {
        self.by_name.get(name)
    }

    fn of_kind(&self, kind: &str) -> &[IndexSpec] {
        self.by_kind.get(kind).map(Vec::as_slice).unwrap_or(&[])
    }

    fn all(&self) -> impl Iterator<Item = &IndexSpec> {
        self.by_name.values()
    }
}

fn table(spec: &IndexSpec) -> String {
    format!("ix_{}", spec.name)
}

fn signature(spec: &IndexSpec) -> String {
    format!("{}|{}", spec.kind.as_str(), spec.columns.join(","))
}

fn to_sql(arg: &IndexArg) -> SqlValue {
    match arg {
        IndexArg::Text(s) => SqlValue::Text(s.clone()),
        IndexArg::Int(i) => SqlValue::Integer(*i),
    }
}

/// Creates, refreshes and prunes the index tables at open.
pub fn ensure(conn: &Connection, registry: &Registry) -> Result<(), JournalError> {
    let tx = conn.unchecked_transaction()?;
    // Drop index tables this binary does not declare.
    let existing: Vec<String> = {
        let mut stmt =
            tx.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'ix\\_%' ESCAPE '\\'")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for name in existing {
        let Some(short) = name.strip_prefix("ix_") else {
            continue;
        };
        if registry.get(short).is_some() {
            continue;
        }
        // Only a table an index declaration created (it has its `index:<name>` meta entry) is dropped; its owner
        // refills it at its next open. Any other table is left alone, as unknown tables are (`ARCHITECTURE.md` 3.6).
        let key = format!("{META_PREFIX}{short}");
        if meta_get(&tx, &key)?.is_none() {
            continue;
        }
        tx.execute_batch(&format!("DROP TABLE IF EXISTS \"{name}\""))?;
        meta_delete(&tx, &key)?;
    }
    for spec in registry.all() {
        let key = format!("{META_PREFIX}{}", spec.name);
        let sig = signature(spec);
        let current = meta_get(&tx, &key)?;
        let table_exists: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table(spec)],
            |r| r.get(0),
        )?;
        if table_exists && current.as_deref() == Some(sig.as_bytes()) {
            continue;
        }
        let t = table(spec);
        let cols: Vec<String> = spec.columns.iter().map(|c| format!("c_{c} ANY")).collect();
        let key_cols: Vec<String> = spec.columns.iter().map(|c| format!("c_{c}")).collect();
        tx.execute_batch(&format!(
            "DROP TABLE IF EXISTS {t}; CREATE TABLE {t} (id TEXT PRIMARY KEY, {}) STRICT; \
             CREATE INDEX {t}_key ON {t} ({});",
            cols.join(", "),
            key_cols.join(", ")
        ))?;
        let docs = crate::entities::of_kind(&tx, &spec.kind)?;
        for doc in &docs {
            write_one(&tx, spec, doc)?;
        }
        meta_put(&tx, &key, sig.as_bytes())?;
    }
    tx.commit()?;
    Ok(())
}

fn write_one(conn: &Connection, spec: &IndexSpec, doc: &EntityDoc) -> Result<(), TxError> {
    let t = table(spec);
    conn.prepare_cached(&format!("DELETE FROM {t} WHERE id = ?1"))?
        .execute(params![doc.id])?;
    if let Some(key) = spec.key(&doc.doc) {
        let cols: Vec<String> = spec.columns.iter().map(|c| format!("c_{c}")).collect();
        let marks: Vec<String> = (0..=cols.len()).map(|i| format!("?{}", i + 1)).collect();
        let mut values = vec![SqlValue::Text(doc.id.clone())];
        values.extend(key.iter().map(to_sql));
        conn.prepare_cached(&format!(
            "INSERT INTO {t} (id, {}) VALUES ({})",
            cols.join(", "),
            marks.join(", ")
        ))?
        .execute(params_from_iter(values))?;
    }
    Ok(())
}

/// Updates every index of the document's kind.
pub fn write(conn: &Connection, registry: &Registry, doc: &EntityDoc) -> Result<(), TxError> {
    for spec in registry.of_kind(doc.kind.as_str()) {
        write_one(conn, spec, doc)?;
    }
    Ok(())
}

/// Empties every declared index table (before a rebuild).
pub fn clear_all(conn: &Connection, registry: &Registry) -> Result<(), TxError> {
    for spec in registry.all() {
        conn.execute(&format!("DELETE FROM {}", table(spec)), [])?;
    }
    Ok(())
}

/// The documents whose key starts with `args` (a prefix of the index's columns), in insertion order.
pub fn by_index(
    conn: &Connection,
    registry: &Registry,
    index: &str,
    args: &[IndexArg],
) -> Result<Vec<EntityDoc>, TxError> {
    let spec = registry
        .get(index)
        .ok_or_else(|| TxError::Invalid(format!("no index named {index:?}")))?;
    if args.len() > spec.columns.len() {
        return Err(TxError::Invalid(format!(
            "index {index} has {} columns, {} values given",
            spec.columns.len(),
            args.len()
        )));
    }
    let t = table(spec);
    // The matching rowids are found first and the documents are then read in rowid order, so the sort holds rowids
    // only: sorting whole documents made SQLite spill them to a temporary file on every large read.
    let mut sql = format!(
        "SELECT {} FROM entities e WHERE e.rowid IN (SELECT m.rowid FROM {t} x JOIN entities m \
         ON m.kind = ?1 AND m.id = x.id",
        DOC_COLUMNS
            .split(", ")
            .map(|c| format!("e.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut values = vec![SqlValue::Text(spec.kind.as_str().to_string())];
    for (i, (col, arg)) in spec.columns.iter().zip(args).enumerate() {
        sql.push_str(if i == 0 { " WHERE " } else { " AND " });
        sql.push_str(&format!("x.c_{col} = ?{}", i + 2));
        values.push(to_sql(arg));
    }
    sql.push_str(") ORDER BY e.rowid");
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_doc(row?)?);
    }
    Ok(out)
}

/// The kind of an index, for callers that only hold its name.
pub fn kind_of(registry: &Registry, index: &str) -> Option<EntityKind> {
    registry.get(index).map(|s| s.kind.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn by_status(doc: &Value) -> Vec<IndexArg> {
        doc.get("status")
            .and_then(Value::as_str)
            .map(|s| vec![s.into()])
            .unwrap_or_default()
    }

    #[test]
    fn registry_rejects_bad_names() {
        let bad = IndexSpec {
            name: "Bad",
            kind: EntityKind::new("run"),
            columns: &["status"],
            extract: by_status,
        };
        assert!(Registry::new(vec![bad]).is_err());
        let dup = IndexSpec {
            name: "run_status",
            kind: EntityKind::new("run"),
            columns: &["status"],
            extract: by_status,
        };
        assert!(Registry::new(vec![dup.clone(), dup]).is_err());
    }
}
