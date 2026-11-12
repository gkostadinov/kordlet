//! The view that deciders see inside a transaction: one implementation of `View` over a `Tx`.
//!
//! Point reads go to the transaction (and are cached for the life of the view, which is one decision). Lists that a
//! declared index answers (`steps_of_run`, `queued_steps`, `running_steps`, `messages_of_run`, `query`) read the
//! index tables, in insertion order.
//!
//! Two reads have no index and no `Tx` method: every document of a kind (`workers`, `nonterminal_runs`) and a
//! document's position in v1's table order (`View::ordinal`, the `entities` rowid). The [`Catalog`] answers both. It
//! knows every stored `(kind, id)` with its ordinal and status: the committed ones, loaded at start in rowid order
//! and promoted after each commit, and the ones staged by jobs whose group has not committed yet. A job sees the
//! staged entries of earlier jobs, as SQLite shows it their rows; a job that rolls back has its entries discarded.
//! The catalog only proposes candidates: every listed document is read from the transaction and checked again, and
//! the candidate set is a superset (every id whose committed status matches, plus every id a staged job touched),
//! so a list is exact even while a rolled-back job's entries are still staged.
//!
//! A storage error while reading panics. The writer runs every job under `catch_unwind`, so the job rolls back,
//! answers an internal error and is recorded as an invariant violation: a decider never decides on a read it could
//! not make.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use kordlet_domain::View;
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::message::{self, Message};
use kordlet_domain::entities::node::Node;
use kordlet_domain::entities::project::Project;
use kordlet_domain::entities::run::{self, Run, V1Entity, is_terminal_text};
use kordlet_domain::entities::settings;
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::entities::worker::{self, Worker};
use kordlet_journal::{JournalError, ReadPool, Tx, TxError};
use kordlet_types::{EntityDoc, EntityKind, IdemReceipt, IndexArg, IndexSpec, LeaseState, TsUs};
use serde_json::Value;

/// The indexes that `View::query` serves inside a transaction: every index a family declares.
pub fn declared_indexes() -> Vec<IndexSpec> {
    kordlet_domain::indexes()
}

type Key = (String, String);

fn key(kind: &EntityKind, id: &str) -> Key {
    (kind.as_str().to_string(), id.to_string())
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    ordinal: u64,
    status: Option<String>,
}

#[derive(Debug, Default)]
struct CatalogInner {
    next: u64,
    committed: HashMap<Key, Entry>,
    /// Committed ids per kind, by ordinal.
    by_kind: HashMap<String, BTreeMap<u64, String>>,
    /// Entries of jobs whose commit has not been confirmed, by job, in the order the jobs ran.
    staged: BTreeMap<u64, Vec<(Key, Entry)>>,
}

/// What a job wrote to one document, for the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct Touched {
    pub kind: EntityKind,
    pub id: String,
    pub status: Option<String>,
    /// The document did not exist before this job.
    pub created: bool,
}

/// Every stored `(kind, id)` with its insertion ordinal and status (see the module documentation).
#[derive(Debug, Default)]
pub struct Catalog {
    inner: Mutex<CatalogInner>,
}

impl Catalog {
    /// An empty catalog (an empty journal).
    pub fn new() -> Catalog {
        Catalog::default()
    }

    /// Loads every committed document in insertion order, kind by kind.
    pub fn load(readers: &ReadPool) -> Result<Catalog, JournalError> {
        let mut kinds: Vec<EntityKind> = readers.all_entities()?.into_iter().map(|d| d.kind).collect();
        kinds.dedup();
        let mut inner = CatalogInner::default();
        for kind in kinds {
            for doc in readers.entities_of(kind.clone())? {
                inner.insert_committed(
                    key(&doc.kind, &doc.id),
                    Entry {
                        ordinal: inner.next,
                        status: doc.status.clone(),
                    },
                );
                inner.next += 1;
            }
        }
        Ok(Catalog {
            inner: Mutex::new(inner),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CatalogInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records what a job wrote, visible to later jobs at once; confirmed by [`Catalog::promote`] after the commit.
    pub fn stage(&self, job: u64, touched: &[Touched]) {
        if touched.is_empty() {
            return;
        }
        let mut inner = self.lock();
        let mut entries = Vec::with_capacity(touched.len());
        for t in touched {
            let k = key(&t.kind, &t.id);
            let ordinal = match (t.created, inner.ordinal_of(&k)) {
                (false, Some(existing)) => existing,
                _ => {
                    let next = inner.next;
                    inner.next += 1;
                    next
                }
            };
            entries.push((
                k,
                Entry {
                    ordinal,
                    status: t.status.clone(),
                },
            ));
        }
        inner.staged.entry(job).or_default().extend(entries);
    }

    /// The job committed: its entries become committed.
    pub fn promote(&self, job: u64) {
        let mut inner = self.lock();
        if let Some(entries) = inner.staged.remove(&job) {
            for (k, e) in entries {
                inner.insert_committed(k, e);
            }
        }
    }

    /// The job rolled back: its entries are dropped.
    pub fn discard(&self, job: u64) {
        self.lock().staged.remove(&job);
    }

    /// The position of a stored or staged document in insertion order.
    pub fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.lock().ordinal_of(&key(kind, id))
    }

    /// Candidate ids of a kind, by ordinal: committed ids that `keep` accepts by status, and every staged id.
    pub fn candidates(&self, kind: &EntityKind, keep: impl Fn(Option<&str>) -> bool) -> Vec<String> {
        let inner = self.lock();
        let mut out: BTreeMap<u64, String> = BTreeMap::new();
        if let Some(ids) = inner.by_kind.get(kind.as_str()) {
            for (ordinal, id) in ids {
                let status = inner.committed.get(&key(kind, id)).and_then(|e| e.status.as_deref());
                if keep(status) {
                    out.insert(*ordinal, id.clone());
                }
            }
        }
        for entries in inner.staged.values() {
            for ((k, id), e) in entries {
                if k == kind.as_str() {
                    let ordinal = inner
                        .committed
                        .get(&(k.clone(), id.clone()))
                        .map_or(e.ordinal, |c| c.ordinal);
                    out.insert(ordinal, id.clone());
                }
            }
        }
        out.into_values().collect()
    }

    /// Committed documents of every kind, for tests and diagnostics.
    pub fn committed_len(&self) -> usize {
        self.lock().committed.len()
    }
}

impl CatalogInner {
    fn ordinal_of(&self, k: &Key) -> Option<u64> {
        for entries in self.staged.values().rev() {
            if let Some((_, e)) = entries.iter().rev().find(|(sk, _)| sk == k) {
                return Some(self.committed.get(k).map_or(e.ordinal, |c| c.ordinal));
            }
        }
        self.committed.get(k).map(|e| e.ordinal)
    }

    fn insert_committed(&mut self, k: Key, e: Entry) {
        let ordinal = match self.committed.get(&k) {
            Some(existing) => existing.ordinal,
            None => {
                self.by_kind
                    .entry(k.0.clone())
                    .or_default()
                    .insert(e.ordinal, k.1.clone());
                e.ordinal
            }
        };
        self.next = self.next.max(ordinal + 1);
        self.committed.insert(
            k,
            Entry {
                ordinal,
                status: e.status,
            },
        );
    }
}

fn read<T>(what: &str, r: Result<T, TxError>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("the transaction view could not read {what}: {e}"),
    }
}

fn typed<T: V1Entity>(doc: &EntityDoc) -> Option<T> {
    T::from_v1(&doc.doc).ok()
}

fn text<'v>(doc: &'v Value, k: &str) -> Option<&'v str> {
    doc.get(k).and_then(Value::as_str)
}

/// `View` over a writer transaction, with a per-transaction cache of documents.
pub struct TxView<'a, 'c> {
    tx: &'a Tx<'c>,
    catalog: &'a Catalog,
    docs: RefCell<HashMap<Key, Option<EntityDoc>>>,
}

impl<'a, 'c> TxView<'a, 'c> {
    /// A view over `tx`.
    pub fn new(tx: &'a Tx<'c>, catalog: &'a Catalog) -> Self {
        TxView {
            tx,
            catalog,
            docs: RefCell::new(HashMap::new()),
        }
    }

    fn doc(&self, kind: &EntityKind, id: &str) -> Option<EntityDoc> {
        let k = key(kind, id);
        if let Some(cached) = self.docs.borrow().get(&k) {
            return cached.clone();
        }
        let doc = read("a document", self.tx.entity(kind.clone(), id));
        self.docs.borrow_mut().insert(k, doc.clone());
        doc
    }

    fn one<T: V1Entity>(&self, id: &str) -> Option<T> {
        self.doc(&T::KIND, id).as_ref().and_then(typed)
    }

    fn indexed<T: V1Entity>(&self, index: &str, args: &[IndexArg]) -> Vec<T> {
        read("an index", self.tx.by_index(index, args))
            .iter()
            .filter_map(typed)
            .collect()
    }

    /// Every candidate of a kind from the catalog, read and checked again.
    fn listed<T: V1Entity>(&self, keep: impl Fn(Option<&str>) -> bool + Copy) -> Vec<T> {
        self.catalog
            .candidates(&T::KIND, keep)
            .iter()
            .filter_map(|id| self.doc(&T::KIND, id))
            .filter(|d| keep(text(&d.doc, "status")))
            .filter_map(|d| typed(&d))
            .collect()
    }
}

impl View for TxView<'_, '_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.one(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.one(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.indexed("step_run", &[IndexArg::from(run_id)])
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.one(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.one(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.listed(|_| true)
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.one(id)
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.one(id)
    }
    fn setting(&self, k: &str) -> Option<Value> {
        self.doc(&settings::KIND, k)
            .map(|d| d.doc.get("data").cloned().unwrap_or(Value::Null))
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.indexed("step_status", &[IndexArg::from("queued")])
    }
    fn running_steps(&self) -> Vec<Step> {
        self.indexed("step_status", &[IndexArg::from("running")])
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.listed(|status| !is_terminal_text(status))
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.indexed("message_run", &[IndexArg::from(run_id)])
    }
    fn idem(&self, scope: &str, k: &str) -> Option<IdemReceipt> {
        read("an idempotency receipt", self.tx.idem(scope, k))
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.doc(&kind, id).map(|d| d.doc)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        match self.tx.by_index(index, args) {
            Ok(docs) => docs,
            // An index this journal does not declare answers nothing, as `MemView` does.
            Err(TxError::Invalid(_)) => Vec::new(),
            Err(e) => panic!("the transaction view could not read an index: {e}"),
        }
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        read("a lease", self.tx.lease(step_id))
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        read("a worker's last contact", self.tx.seen(worker_id)).map(|(at, _)| at)
    }
    fn volatile(&self, kind: EntityKind, id: &str, k: &str) -> Option<Value> {
        read("a volatile value", self.tx.volatile(kind, id, k))
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.catalog.ordinal(kind, id)
    }
}

// Keep the kinds the typed lists rely on named here, so a renamed kind fails to compile in this file.
const _: [&EntityKind; 4] = [&run::KIND, &step::KIND, &worker::KIND, &message::KIND];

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

    fn touched(kind: &EntityKind, id: &str, status: &str, created: bool) -> Touched {
        Touched {
            kind: kind.clone(),
            id: id.to_string(),
            status: Some(status.to_string()),
            created,
        }
    }

    #[test]
    fn staged_entries_are_visible_until_promoted_or_discarded() {
        let c = Catalog::new();
        c.stage(1, &[touched(&run::KIND, "run-1", "running", true)]);
        c.stage(2, &[touched(&run::KIND, "run-2", "queued", true)]);
        assert_eq!(
            c.candidates(&run::KIND, |_| false),
            ["run-1", "run-2"],
            "staged ids are always candidates"
        );
        assert_eq!(c.ordinal(&run::KIND, "run-1"), Some(0));
        assert_eq!(c.ordinal(&run::KIND, "run-2"), Some(1));
        c.promote(1);
        c.discard(2);
        assert_eq!(c.candidates(&run::KIND, |_| true), ["run-1"]);
        assert_eq!(c.ordinal(&run::KIND, "run-2"), None);
        assert_eq!(c.committed_len(), 1);
        // A new document after a discarded one still sorts after every earlier one.
        c.stage(3, &[touched(&run::KIND, "run-3", "queued", true)]);
        c.promote(3);
        assert_eq!(c.ordinal(&run::KIND, "run-3"), Some(2));
    }

    #[test]
    fn an_update_keeps_the_ordinal_and_moves_the_status() {
        let c = Catalog::new();
        c.stage(1, &[touched(&run::KIND, "run-1", "running", true)]);
        c.stage(1, &[touched(&run::KIND, "run-2", "running", true)]);
        c.promote(1);
        c.stage(2, &[touched(&run::KIND, "run-1", "completed", false)]);
        c.promote(2);
        assert_eq!(c.ordinal(&run::KIND, "run-1"), Some(0));
        assert_eq!(c.candidates(&run::KIND, |s| !is_terminal_text(s)), ["run-2"]);
        assert!(c.candidates(&worker::KIND, |_| true).is_empty());
    }
}
