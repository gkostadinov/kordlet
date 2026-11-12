//! Entity documents: the folded state of each entity as JSON, keyed by kind and id, plus the index rows each
//! document produces (`index.rs`). They are a projection of the journal: [`rebuild`] recreates them from the events
//! alone and never reads or changes `lease_state`, `worker_liveness` or `volatile`.

use kordlet_types::{EntityDoc, EntityKind, Envelope};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::db::{Journal, JournalError};
use crate::index::Registry;
use crate::tx::{Tx, TxError};

fn read_doc(r: &Row<'_>) -> rusqlite::Result<(String, String, i64, Option<String>, String)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

pub(crate) fn to_doc(row: (String, String, i64, Option<String>, String)) -> Result<EntityDoc, TxError> {
    let (kind, id, rev, status, doc) = row;
    Ok(EntityDoc {
        kind: EntityKind::owned(kind),
        id,
        rev,
        status,
        doc: serde_json::from_str(&doc)?,
    })
}

/// The columns [`to_doc`] reads, in order.
pub(crate) const DOC_COLUMNS: &str = "kind, id, rev, status, doc";

/// One document.
pub fn get(conn: &Connection, kind: &EntityKind, id: &str) -> Result<Option<EntityDoc>, TxError> {
    let row = conn
        .query_row(
            &format!("SELECT {DOC_COLUMNS} FROM entities WHERE kind = ?1 AND id = ?2"),
            params![kind.as_str(), id],
            read_doc,
        )
        .optional()?;
    row.map(to_doc).transpose()
}

/// Every document of a kind, in insertion order.
pub fn of_kind(conn: &Connection, kind: &EntityKind) -> Result<Vec<EntityDoc>, TxError> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DOC_COLUMNS} FROM entities WHERE kind = ?1 ORDER BY rowid"
    ))?;
    let rows = stmt.query_map(params![kind.as_str()], read_doc)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_doc(row?)?);
    }
    Ok(out)
}

/// Every document, ordered by kind and id (for comparisons).
pub fn all(conn: &Connection) -> Result<Vec<EntityDoc>, TxError> {
    let mut stmt = conn.prepare(&format!("SELECT {DOC_COLUMNS} FROM entities ORDER BY kind, id"))?;
    let rows = stmt.query_map([], read_doc)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_doc(row?)?);
    }
    Ok(out)
}

/// Writes a document and its index rows. The caller sets `rev`.
pub fn put(conn: &Connection, registry: &Registry, doc: &EntityDoc) -> Result<(), TxError> {
    if !EntityKind::is_valid_name(doc.kind.as_str()) {
        return Err(TxError::Invalid(format!(
            "entity kind {:?} is not lower snake case",
            doc.kind.as_str()
        )));
    }
    if doc.id.is_empty() {
        return Err(TxError::Invalid("an entity needs an id".into()));
    }
    let text = kordlet_types::canonical::canonical_string(&doc.doc);
    conn.prepare_cached(
        "INSERT INTO entities (kind, id, rev, status, doc) VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (kind, id) DO UPDATE SET rev = excluded.rev, status = excluded.status, doc = excluded.doc",
    )?
    .execute(params![doc.kind.as_str(), doc.id, doc.rev, doc.status, text])?;
    crate::index::write(conn, registry, doc)
}

/// What a rebuild did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildReport {
    /// Events folded.
    pub events: i64,
    /// Documents after the rebuild.
    pub documents: i64,
}

/// Rebuilds every entity document and index row from the journal: clears them, then calls `fold` for each event
/// in sequence order. `fold` reads and writes documents through the `Tx` (the domain's `apply`); it must not append
/// events. Runs as one writer job, so readers see the old documents until the rebuild commits. Non-journaled state
/// (`lease_state`, `worker_liveness`, `volatile`) is neither read nor changed.
pub fn rebuild<F>(journal: &Journal, mut fold: F) -> Result<RebuildReport, JournalError>
where
    F: FnMut(&mut Tx<'_>, &Envelope) -> Result<(), TxError> + Send + 'static,
{
    let committed = journal
        .writer()
        .submit(move |tx| {
            let conn = tx.conn();
            conn.execute("DELETE FROM entities", [])?;
            crate::index::clear_all(conn, &tx.shared().registry)?;
            let mut after = 0i64;
            let mut events = 0i64;
            loop {
                let batch = crate::events::after(conn, after, 1024)?;
                let Some(last) = batch.last() else { break };
                after = last.seq;
                for e in &batch {
                    fold(tx, e)?;
                    events += 1;
                }
            }
            if !tx.take_appended().is_empty() {
                return Err(TxError::Invalid("a rebuild fold must not append events".into()));
            }
            let documents: i64 = tx.conn().query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0))?;
            Ok(RebuildReport { events, documents })
        })
        .wait()?;
    Ok(committed.value)
}

impl Journal {
    /// Rebuilds the entity documents from the journal (see [`rebuild`]).
    pub fn rebuild<F>(&self, fold: F) -> Result<RebuildReport, JournalError>
    where
        F: FnMut(&mut Tx<'_>, &Envelope) -> Result<(), TxError> + Send + 'static,
    {
        rebuild(self, fold)
    }
}
