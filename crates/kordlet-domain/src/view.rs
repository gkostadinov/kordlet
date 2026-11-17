//! The read-only view of state that deciders see, the scratch overlay that composes deciders, an in-memory view
//! for tests and tools, and the event builders every decider uses.
//!
//! Composition: v1's controller mutates rows in place and a later step of the same command reads what an earlier
//! step wrote (`_recover` expires a lease and then retries the job in one pass). A pure decider gets the same
//! behaviour by running the later step on an [`Overlay`]: the base view with the earlier step's events folded in by
//! [`crate::engine::apply`], the one fold. `engine::on_top` and `Decision::then` wrap that. The overlay folds
//! documents only: the non-journaled reads (`lease`, `worker_seen`, `volatile`) and idempotency receipts come from
//! the base, so a later part does not see an earlier part's `LeaseOp`, `VolatileOp` or receipt (see
//! `Decision::then`).
//!
//! Lists keep v1's table order (insertion order, SQLite's rowid) across the overlay: a document that enters a list
//! because of a folded event takes its place by [`View::ordinal`], so a step requeued earlier in the same command is
//! claimed in its original FIFO position. Documents the overlay creates come after every stored one, in the order
//! they were created.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kordlet_types::events::fields::FieldsSet;
use kordlet_types::events::v1::V1Event;
use kordlet_types::{EntityDoc, EntityKind, Event, IdemReceipt, IndexArg, IndexSpec, LeaseState, NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::entities::card::{self, Card};
use crate::entities::message::{self, Message};
use crate::entities::node::{self, Node};
use crate::entities::project::{self, Project};
use crate::entities::run::{self, Run, V1Entity, is_terminal_text};
use crate::entities::settings;
use crate::entities::step::{self, Step};
use crate::entities::worker::{self, Worker};

/// Owned values; implementations cache per transaction.
pub trait View {
    fn run(&self, id: &str) -> Option<Run>;
    fn step(&self, id: &str) -> Option<Step>;
    fn steps_of_run(&self, run_id: &str) -> Vec<Step>;
    fn card(&self, id: &str) -> Option<Card>;
    fn worker(&self, id: &str) -> Option<Worker>;
    fn workers(&self) -> Vec<Worker>;
    fn node(&self, id: &str) -> Option<Node>;
    fn project(&self, id: &str) -> Option<Project>;
    /// The `data` of a v1 setting.
    fn setting(&self, key: &str) -> Option<serde_json::Value>;
    /// Insertion order, as v1's table order.
    fn queued_steps(&self) -> Vec<Step>;
    fn running_steps(&self) -> Vec<Step>;
    /// Runs whose status is not in v1's `TERMINAL`; a status this binary does not know counts as not terminal.
    fn nonterminal_runs(&self) -> Vec<Run>;
    fn messages_of_run(&self, run_id: &str) -> Vec<Message>;
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt>;
    /// Any entity kind, as its stored document. Implementations answer the kinds with typed methods too.
    fn entity(&self, kind: EntityKind, id: &str) -> Option<serde_json::Value>;
    /// Any index a family declares; no family adds a `View` method.
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc>;
    /// Not journaled: token hash, deadline, last beat.
    fn lease(&self, step_id: &str) -> Option<LeaseState>;
    /// Not journaled: last contact.
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs>;
    /// Not journaled: throttle stamps and poll counters.
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<serde_json::Value>;
    /// The stored document's position in v1's table order (insertion order; the journal's `entities` rowid):
    /// smaller was inserted first. `None` when it is not stored.
    ///
    /// Every view over stored documents must answer it (`TxView` and `LiveState` in P1-14, the simulator's world in
    /// P1-22): the ordinal is the rowid of the `entities` row, and an upsert must keep it (`ON CONFLICT DO UPDATE`,
    /// never `REPLACE`). A view that keeps this default silently loses v1's order: a document that enters a list
    /// through a composed decision (a step requeued and then claimed in one command) is listed last instead of in
    /// its table position, and claim's insertion-order queue scan picks the wrong step. The default exists only for
    /// views that hold no documents.
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        let _ = (kind, id);
        None
    }
    /// The declaration of an index this view serves: `engine::indexes()` by default; a view that serves more
    /// indexes answers those too, so an overlay folds them as well.
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        spec_named(name)
    }
}

/// The stream an entity's events go to: `<kind>:<id>`.
pub fn stream_of(kind: &EntityKind, id: &str) -> String {
    format!("{}:{id}", kind.as_str())
}

/// The stream of a v1 event: its run, or `system` when it has none.
pub fn v1_stream(run_id: Option<&str>) -> String {
    match run_id {
        Some(id) => stream_of(&run::KIND, id),
        None => "system".to_string(),
    }
}

/// The kind of the documents that keep a v1 row verbatim (`{table, key, row}`; `kordlet_compat_v1::import::settings`
/// writes them on import, and the mirror writes their rows back into v1's tables at handback).
pub const V1_PASSTHROUGH: EntityKind = EntityKind::new("v1_passthrough");

/// The id of the passthrough document of a v1 row: `<table>/<canonical JSON of its key>`.
pub fn v1_passthrough_id(table: &str, key: &Value) -> String {
    format!("{table}/{}", kordlet_types::canonical::canonical_string(key))
}

/// A v1 idempotency receipt as v1's own table holds it (`submissions(key, run_id, digest)`,
/// `board_submissions(id, card_id, digest)`): what the key answered and the hex digest of its first input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1Receipt {
    pub response: String,
    pub digest_hex: String,
}

/// The v1 receipt of `key` in `table`, whose answer is in column `response`, if a v1 row of it is kept: imported from
/// v1, or written with a receipt of this controller ([`v1_receipt_event`]).
///
/// The journal keeps its own receipts by the key's hash only, which v1 cannot read; v1's tables are keyed by the key
/// itself. Without the row, a key used under one authority is unknown to the other after a flip or a handback, and
/// the same key is then answered as a new request (a duplicate card or run) instead of a replay or a conflict.
pub fn v1_receipt(view: &dyn View, table: &str, response: &str, key: &str) -> Option<V1Receipt> {
    let row = v1_row(view, table, key)?;
    Some(V1Receipt {
        response: row.get(response)?.as_str()?.to_string(),
        digest_hex: row.get("digest")?.as_str()?.to_string(),
    })
}

/// The kept v1 row of `table` whose one-column key is `key` (its columns; a JSON column as its value), if any.
pub fn v1_row(view: &dyn View, table: &str, key: &str) -> Option<Map<String, Value>> {
    let doc = view.entity(V1_PASSTHROUGH, &v1_passthrough_id(table, &Value::from(vec![key])))?;
    doc.get("row")?.as_object().cloned()
}

/// Keeps `row` as the v1 row of `table` whose one-column key is `key` ([`v1_row`]), which the mirror writes into v1's
/// table at handback.
pub fn v1_row_event(table: &str, key: &str, row: Map<String, Value>) -> NewEvent {
    let key_value = Value::from(vec![key]);
    let mut set = Map::new();
    set.insert("table".to_string(), Value::from(table));
    set.insert("key".to_string(), key_value.clone());
    set.insert("row".to_string(), Value::Object(row));
    fields_set(V1_PASSTHROUGH, &v1_passthrough_id(table, &key_value), set, Vec::new())
}

/// The v1 row of a receipt this controller writes, in v1's form (`key_column`, `response_column`, `digest`), so the
/// mirror carries it into v1's table at handback and a later flip finds it ([`v1_receipt`]).
pub fn v1_receipt_event(
    table: &str,
    key_column: &str,
    response_column: &str,
    key: &str,
    response: &str,
    digest_hex: &str,
) -> NewEvent {
    let mut row = Map::new();
    row.insert(key_column.to_string(), Value::from(key));
    row.insert(response_column.to_string(), Value::from(response));
    row.insert("digest".to_string(), Value::from(digest_hex));
    v1_row_event(table, key, row)
}

/// A field change. The actor is left empty: `decide` fills it with the submitter.
pub fn fields_set(kind: EntityKind, id: &str, set: Map<String, Value>, unset: Vec<String>) -> NewEvent {
    NewEvent {
        stream: stream_of(&kind, id),
        event: Event::Fields(FieldsSet {
            kind,
            id: id.to_string(),
            set,
            unset,
        }),
        actor: String::new(),
        cause: None,
        corr: None,
    }
}

/// A v1-visible event, as `store.event(kind, data, run_id)` writes it; `None` for a kind v1 does not have.
pub fn v1_event(kind: &str, data: Map<String, Value>, run_id: Option<&str>) -> Option<NewEvent> {
    let event = V1Event::from_v1(kind, run_id, data)?;
    Some(NewEvent {
        stream: v1_stream(run_id),
        event: Event::V1(event),
        actor: String::new(),
        cause: None,
        corr: None,
    })
}

/// The field change that turns `before` into `after`, as v1's `store.put(table, row)` after mutating the dict:
/// changed and new keys are set, removed keys are unset. `None` when nothing changed or `after` has no id.
pub fn put<T: V1Entity>(before: Option<&T>, after: &T) -> Option<NewEvent> {
    let id = after.doc_id()?;
    let new = after.to_v1();
    let old = before.map(V1Entity::to_v1).unwrap_or(Value::Object(Map::new()));
    let (Value::Object(new), Value::Object(old)) = (new, old) else {
        return None;
    };
    let set: Map<String, Value> = new
        .iter()
        .filter(|(key, value)| old.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let unset: Vec<String> = old.keys().filter(|key| !new.contains_key(*key)).cloned().collect();
    if set.is_empty() && unset.is_empty() {
        return None;
    }
    Some(fields_set(T::KIND, &id, set, unset))
}

fn typed<T: V1Entity>(doc: &EntityDoc) -> Option<T> {
    T::from_v1(&doc.doc).ok()
}

fn text<'v>(doc: &'v Value, key: &str) -> Option<&'v str> {
    doc.get(key).and_then(Value::as_str)
}

fn key_of(kind: &EntityKind, id: &str) -> (String, String) {
    (kind.as_str().to_string(), id.to_string())
}

/// Reads a document of any kind from a view, through the typed method where the kind has one.
pub fn doc_from_view(view: &dyn View, kind: &EntityKind, id: &str) -> Option<EntityDoc> {
    let value = if *kind == run::KIND {
        view.run(id).map(|e| e.to_v1())
    } else if *kind == step::KIND {
        view.step(id).map(|e| e.to_v1())
    } else if *kind == card::KIND {
        view.card(id).map(|e| e.to_v1())
    } else if *kind == worker::KIND {
        view.worker(id).map(|e| e.to_v1())
    } else if *kind == node::KIND {
        view.node(id).map(|e| e.to_v1())
    } else if *kind == project::KIND {
        view.project(id).map(|e| e.to_v1())
    } else if *kind == settings::KIND {
        view.setting(id).map(|data| settings::Setting::new(id, data).to_v1())
    } else {
        None
    };
    let value = value.or_else(|| view.entity(kind.clone(), id))?;
    let status = text(&value, "status").map(str::to_string);
    Some(EntityDoc {
        kind: kind.clone(),
        id: id.to_string(),
        rev: 0,
        status,
        doc: value,
    })
}

/// The indexes `engine::indexes` declares, built once.
fn declared_indexes() -> &'static [IndexSpec] {
    static DECLARED: OnceLock<Vec<IndexSpec>> = OnceLock::new();
    DECLARED.get_or_init(crate::engine::indexes)
}

/// The indexes `engine::indexes` declares, by name.
fn spec_named(name: &str) -> Option<IndexSpec> {
    declared_indexes().iter().find(|s| s.name == name).cloned()
}

/// A view with a decision's events folded in, over a base view that stays untouched.
pub struct Overlay<'a> {
    base: &'a dyn View,
    docs: Vec<EntityDoc>,
    at: BTreeMap<(String, String), usize>,
}

impl<'a> Overlay<'a> {
    /// An overlay with nothing folded in yet.
    pub fn new(base: &'a dyn View) -> Overlay<'a> {
        Overlay {
            base,
            docs: Vec::new(),
            at: BTreeMap::new(),
        }
    }

    /// Folds events in, in order. An event whose stream or field change names no entity changes nothing.
    pub fn apply_events(&mut self, events: &[NewEvent]) {
        for event in events {
            let Some((kind, id)) = crate::engine::subject(&event.stream, &event.event) else {
                continue;
            };
            let mut doc = self.doc(&kind, &id).unwrap_or_else(|| EntityDoc {
                kind: kind.clone(),
                id: id.clone(),
                rev: 0,
                status: None,
                doc: Value::Object(Map::new()),
            });
            crate::engine::apply(&mut doc, &event.event);
            doc.rev += 1;
            match self.at.get(&key_of(&kind, &id)) {
                Some(&i) => self.docs[i] = doc,
                None => {
                    self.at.insert(key_of(&kind, &id), self.docs.len());
                    self.docs.push(doc);
                }
            }
        }
    }

    /// The documents events changed or created, in the order they were first touched.
    pub fn touched(&self) -> &[EntityDoc] {
        &self.docs
    }

    /// The document as it is after the folded events.
    pub fn doc(&self, kind: &EntityKind, id: &str) -> Option<EntityDoc> {
        match self.at.get(&key_of(kind, id)) {
            Some(&i) => Some(self.docs[i].clone()),
            None => doc_from_view(self.base, kind, id),
        }
    }

    fn changed(&self, kind: &EntityKind, id: &str) -> Option<&EntityDoc> {
        self.at.get(&key_of(kind, id)).map(|&i| &self.docs[i])
    }

    fn one<T: V1Entity>(&self, id: &str, base: impl FnOnce() -> Option<T>) -> Option<T> {
        match self.changed(&T::KIND, id) {
            Some(doc) => typed(doc),
            None => base(),
        }
    }

    /// A base list with changed members replaced (or dropped when they no longer match) and new matches merged in
    /// at their table position.
    fn list<T: V1Entity>(&self, base: Vec<T>, keep: impl Fn(&Value) -> bool) -> Vec<T> {
        let mut seen = BTreeSet::new();
        // (stored position, overlay position): a document the overlay created sorts after every stored one.
        let mut out: Vec<((u64, usize), T)> = Vec::new();
        let mut last = 0;
        for item in base {
            let id = item.doc_id().unwrap_or_default();
            // A base list is in table order; a view that cannot say where keeps that order.
            let at = self.base.ordinal(&T::KIND, &id).unwrap_or(last);
            last = at;
            match self.changed(&T::KIND, &id) {
                Some(doc) => {
                    if keep(&doc.doc)
                        && let Some(entity) = typed(doc)
                    {
                        out.push(((at, 0), entity));
                    }
                }
                None => out.push(((at, 0), item)),
            }
            seen.insert(id);
        }
        for (i, doc) in self.docs.iter().enumerate() {
            if doc.kind != T::KIND || seen.contains(&doc.id) || !keep(&doc.doc) {
                continue;
            }
            if let Some(entity) = typed(doc) {
                let at = self.base.ordinal(&T::KIND, &doc.id).map_or((u64::MAX, i), |at| (at, 0));
                out.push((at, entity));
            }
        }
        // Stable: equal positions keep the base order.
        out.sort_by_key(|(at, _)| *at);
        out.into_iter().map(|(_, entity)| entity).collect()
    }
}

impl View for Overlay<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.one(id, || self.base.run(id))
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.one(id, || self.base.step(id))
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.list(self.base.steps_of_run(run_id), |d| text(d, "run_id") == Some(run_id))
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.one(id, || self.base.card(id))
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.one(id, || self.base.worker(id))
    }
    fn workers(&self) -> Vec<Worker> {
        self.list(self.base.workers(), |_| true)
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.one(id, || self.base.node(id))
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.one(id, || self.base.project(id))
    }
    fn setting(&self, key: &str) -> Option<Value> {
        match self.changed(&settings::KIND, key) {
            Some(doc) => Some(doc.doc.get("data").cloned().unwrap_or(Value::Null)),
            None => self.base.setting(key),
        }
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.list(self.base.queued_steps(), |d| text(d, "status") == Some("queued"))
    }
    fn running_steps(&self) -> Vec<Step> {
        self.list(self.base.running_steps(), |d| text(d, "status") == Some("running"))
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.list(self.base.nonterminal_runs(), |d| !is_terminal_text(text(d, "status")))
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.list(self.base.messages_of_run(run_id), |d| text(d, "run_id") == Some(run_id))
    }
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt> {
        self.base.idem(scope, key)
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        match self.changed(&kind, id) {
            Some(doc) => Some(doc.doc.clone()),
            None => self.base.entity(kind, id),
        }
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        let base = self.base.query(index, args);
        let Some(spec) = self.base.index_spec(index) else {
            return base;
        };
        let matches = |doc: &EntityDoc| spec.key(&doc.doc).as_deref() == Some(args);
        let mut out: Vec<((u64, usize), EntityDoc)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut last = 0;
        for doc in base {
            let at = self.base.ordinal(&doc.kind, &doc.id).unwrap_or(last);
            last = at;
            match self.changed(&doc.kind, &doc.id) {
                Some(changed) if matches(changed) => out.push(((at, 0), changed.clone())),
                Some(_) => {}
                None => out.push(((at, 0), doc.clone())),
            }
            seen.insert(doc.id);
        }
        for (i, doc) in self.docs.iter().enumerate() {
            if doc.kind == spec.kind && !seen.contains(&doc.id) && matches(doc) {
                let at = self
                    .base
                    .ordinal(&doc.kind, &doc.id)
                    .map_or((u64::MAX, i), |at| (at, 0));
                out.push((at, doc.clone()));
            }
        }
        out.sort_by_key(|(at, _)| *at);
        out.into_iter().map(|(_, doc)| doc).collect()
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.base.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        self.base.worker_seen(worker_id)
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.base.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.base.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.base.index_spec(name)
    }
}

/// An in-memory view: documents in insertion order, the non-journaled tables, and the declared indexes. For tests,
/// tools and anything else that needs a `View` without a journal.
#[derive(Debug, Clone, Default)]
pub struct MemView {
    docs: Vec<EntityDoc>,
    at: BTreeMap<(String, String), usize>,
    extra_indexes: Vec<IndexSpec>,
    pub leases: BTreeMap<String, LeaseState>,
    pub seen: BTreeMap<String, TsUs>,
    pub volatile: BTreeMap<(String, String, String), Value>,
    pub idem: BTreeMap<(String, String), IdemReceipt>,
}

impl MemView {
    /// An empty view.
    pub fn new() -> MemView {
        MemView::default()
    }

    /// Stores a document, keeping its first insertion position.
    pub fn put_doc(&mut self, doc: EntityDoc) {
        match self.at.get(&key_of(&doc.kind, &doc.id)) {
            Some(&i) => self.docs[i] = doc,
            None => {
                self.at.insert(key_of(&doc.kind, &doc.id), self.docs.len());
                self.docs.push(doc);
            }
        }
    }

    /// Stores a typed document under its own id; a document without an id is ignored.
    pub fn put<T: V1Entity>(&mut self, entity: &T) {
        if let Some(id) = entity.doc_id() {
            let rev = self.get_doc(&T::KIND, &id).map_or(1, |d| d.rev + 1);
            self.put_doc(entity.to_doc(&id, rev));
        }
    }

    /// Stores a v1 setting.
    pub fn put_setting(&mut self, key: &str, data: Value) {
        let rev = self.get_doc(&settings::KIND, key).map_or(1, |d| d.rev + 1);
        self.put_doc(settings::Setting::new(key, data).to_doc(key, rev));
    }

    /// Declares an index beyond `engine::indexes()`, as a family added later would.
    pub fn add_index(&mut self, spec: IndexSpec) {
        self.extra_indexes.push(spec);
    }

    /// Folds committed events into the documents, as the writer does.
    pub fn apply_events(&mut self, events: &[NewEvent]) {
        for event in events {
            let Some((kind, id)) = crate::engine::subject(&event.stream, &event.event) else {
                continue;
            };
            let mut doc = self.get_doc(&kind, &id).cloned().unwrap_or_else(|| EntityDoc {
                kind: kind.clone(),
                id: id.clone(),
                rev: 0,
                status: None,
                doc: Value::Object(Map::new()),
            });
            crate::engine::apply(&mut doc, &event.event);
            doc.rev += 1;
            self.put_doc(doc);
        }
    }

    /// A stored document.
    pub fn get_doc(&self, kind: &EntityKind, id: &str) -> Option<&EntityDoc> {
        self.at.get(&key_of(kind, id)).map(|&i| &self.docs[i])
    }

    /// Every document of a kind, in insertion order.
    pub fn docs_of(&self, kind: &EntityKind) -> impl Iterator<Item = &EntityDoc> {
        self.docs.iter().filter(move |d| d.kind == *kind)
    }

    fn all<T: V1Entity>(&self, keep: impl Fn(&Value) -> bool) -> Vec<T> {
        self.docs_of(&T::KIND)
            .filter(|d| keep(&d.doc))
            .filter_map(typed)
            .collect()
    }

    fn one<T: V1Entity>(&self, id: &str) -> Option<T> {
        self.get_doc(&T::KIND, id).and_then(typed)
    }
}

impl View for MemView {
    fn run(&self, id: &str) -> Option<Run> {
        self.one(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.one(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.all(|d| text(d, "run_id") == Some(run_id))
    }
    fn card(&self, id: &str) -> Option<Card> {
        self.one(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.one(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.all(|_| true)
    }
    fn node(&self, id: &str) -> Option<Node> {
        self.one(id)
    }
    fn project(&self, id: &str) -> Option<Project> {
        self.one(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.get_doc(&settings::KIND, key)
            .map(|d| d.doc.get("data").cloned().unwrap_or(Value::Null))
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.all(|d| text(d, "status") == Some("queued"))
    }
    fn running_steps(&self) -> Vec<Step> {
        self.all(|d| text(d, "status") == Some("running"))
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.all(|d| !is_terminal_text(text(d, "status")))
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.docs_of(&message::KIND)
            .filter(|d| text(&d.doc, "run_id") == Some(run_id))
            .filter_map(typed)
            .collect()
    }
    fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt> {
        self.idem.get(&(scope.to_string(), key.to_string())).cloned()
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.get_doc(&kind, id).map(|d| d.doc.clone())
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        let Some(spec) = self.index_spec(index) else {
            return Vec::new();
        };
        self.docs_of(&spec.kind)
            .filter(|d| spec.key(&d.doc).as_deref() == Some(args))
            .cloned()
            .collect()
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.leases.get(step_id).cloned()
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        self.seen.get(worker_id).copied()
    }
    fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
        self.volatile
            .get(&(kind.as_str().to_string(), id.to_string(), key.to_string()))
            .cloned()
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.at.get(&key_of(kind, id)).map(|&i| i as u64)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        spec_named(name).or_else(|| self.extra_indexes.iter().find(|s| s.name == name).cloned())
    }
}

/// A view that answers the indexes the periodic passes narrow their walks with as wide indexes: every step of a stage,
/// every setting of a family, every card of a project. A pass run on it reads what v1's whole-table walk reads, so
/// comparing its outcome with the same pass on the plain view checks that the narrowing changes nothing.
#[cfg(test)]
pub(crate) mod unnarrowed {
    use super::*;

    fn stage(doc: &Value) -> Vec<IndexArg> {
        text(doc, "stage").map(|s| vec![IndexArg::from(s)]).unwrap_or_default()
    }

    fn family(doc: &Value) -> Vec<IndexArg> {
        text(doc, "key")
            .and_then(|k| k.split_once(':'))
            .map(|(f, _)| vec![IndexArg::from(f)])
            .unwrap_or_default()
    }

    fn project(doc: &Value) -> Vec<IndexArg> {
        text(doc, "project")
            .map(|s| vec![IndexArg::from(s)])
            .unwrap_or_default()
    }

    /// See the module documentation.
    pub(crate) struct Unnarrowed<'a>(pub &'a MemView);

    impl View for Unnarrowed<'_> {
        fn run(&self, id: &str) -> Option<Run> {
            self.0.run(id)
        }
        fn step(&self, id: &str) -> Option<Step> {
            self.0.step(id)
        }
        fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
            self.0.steps_of_run(run_id)
        }
        fn card(&self, id: &str) -> Option<Card> {
            self.0.card(id)
        }
        fn worker(&self, id: &str) -> Option<Worker> {
            self.0.worker(id)
        }
        fn workers(&self) -> Vec<Worker> {
            self.0.workers()
        }
        fn node(&self, id: &str) -> Option<Node> {
            self.0.node(id)
        }
        fn project(&self, id: &str) -> Option<Project> {
            self.0.project(id)
        }
        fn setting(&self, key: &str) -> Option<Value> {
            self.0.setting(key)
        }
        fn queued_steps(&self) -> Vec<Step> {
            self.0.queued_steps()
        }
        fn running_steps(&self) -> Vec<Step> {
            self.0.running_steps()
        }
        fn nonterminal_runs(&self) -> Vec<Run> {
            self.0.nonterminal_runs()
        }
        fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
            self.0.messages_of_run(run_id)
        }
        fn idem(&self, scope: &str, key: &str) -> Option<IdemReceipt> {
            self.0.idem(scope, key)
        }
        fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
            self.0.entity(kind, id)
        }
        fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
            match self.index_spec(index) {
                Some(spec) => self
                    .0
                    .docs_of(&spec.kind)
                    .filter(|d| spec.key(&d.doc).as_deref() == Some(args))
                    .cloned()
                    .collect(),
                None => Vec::new(),
            }
        }
        fn lease(&self, step_id: &str) -> Option<LeaseState> {
            self.0.lease(step_id)
        }
        fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
            self.0.worker_seen(worker_id)
        }
        fn volatile(&self, kind: EntityKind, id: &str, key: &str) -> Option<Value> {
            self.0.volatile(kind, id, key)
        }
        fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
            self.0.ordinal(kind, id)
        }
        fn index_spec(&self, name: &str) -> Option<IndexSpec> {
            let wide = |kind: EntityKind, columns: &'static [&'static str], extract: fn(&Value) -> Vec<IndexArg>| {
                Some(IndexSpec {
                    name: spec_named(name)?.name,
                    kind,
                    columns,
                    extract,
                })
            };
            match name {
                step::RECOVER_INDEX => wide(step::KIND, &["stage"], stage),
                settings::PENDING_INDEX => wide(settings::KIND, &["family"], family),
                card::AUTOPILOT_INDEX => wide(card::KIND, &["project"], project),
                _ => self.0.index_spec(name),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn step(id: &str, run: &str, status: &str) -> Step {
        Step::from_v1(&json!({"id": id, "run_id": run, "status": status, "stage": "implement"})).unwrap()
    }

    fn base() -> MemView {
        let mut view = MemView::new();
        view.put(&Run::from_v1(&json!({"id": "run-1", "status": "running", "project": "demo"})).unwrap());
        view.put(&step("job-1", "run-1", "queued"));
        view.put(&step("job-2", "run-1", "running"));
        view.put(&step("job-3", "run-1", "queued"));
        view.put_setting("paused", json!(false));
        view
    }

    #[test]
    fn mem_view_keeps_insertion_order_and_filters() {
        let view = base();
        let queued: Vec<_> = view.queued_steps().iter().map(|s| s.id().to_string()).collect();
        assert_eq!(queued, ["job-1", "job-3"]);
        assert_eq!(view.running_steps().len(), 1);
        assert_eq!(view.steps_of_run("run-1").len(), 3);
        assert_eq!(view.nonterminal_runs().len(), 1);
        assert_eq!(view.setting("paused"), Some(json!(false)));
        assert_eq!(view.query("step_status", &[IndexArg::from("queued")]).len(), 2);
        assert!(view.query("no_such_index", &[]).is_empty());
        assert_eq!(
            view.entity(run::KIND, "run-1").and_then(|d| d.get("project").cloned()),
            Some(json!("demo"))
        );
    }

    #[test]
    fn overlay_sees_folded_events_and_leaves_the_base_alone() {
        let view = base();
        let mut overlay = Overlay::new(&view);
        overlay.apply_events(&[
            fields_set(
                step::KIND,
                "job-1",
                obj(json!({"status": "running", "worker_id": "worker-1"})),
                vec![],
            ),
            fields_set(
                step::KIND,
                "job-4",
                obj(json!({"id": "job-4", "run_id": "run-1", "status": "queued"})),
                vec![],
            ),
            fields_set(run::KIND, "run-1", obj(json!({"status": "blocked"})), vec![]),
            settings::put("paused", json!(true)),
        ]);
        let queued: Vec<_> = overlay.queued_steps().iter().map(|s| s.id().to_string()).collect();
        assert_eq!(queued, ["job-3", "job-4"]);
        // v1's table order: job-1 was inserted before job-2.
        let running: Vec<_> = overlay.running_steps().iter().map(|s| s.id().to_string()).collect();
        assert_eq!(running, ["job-1", "job-2"]);
        assert_eq!(
            overlay
                .step("job-1")
                .and_then(|s| s.worker_id.get().cloned())
                .as_deref(),
            Some("worker-1")
        );
        assert_eq!(overlay.steps_of_run("run-1").len(), 4);
        assert!(overlay.nonterminal_runs().is_empty());
        assert_eq!(overlay.setting("paused"), Some(json!(true)));
        let by_status = overlay.query("step_status", &[IndexArg::from("queued")]);
        assert_eq!(
            by_status.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["job-3", "job-4"]
        );
        assert_eq!(overlay.touched().len(), 4);
        assert_eq!(
            overlay.doc(&step::KIND, "job-1").map(|d| d.status),
            Some(Some("running".to_string()))
        );
        // The base is unchanged.
        assert_eq!(view.queued_steps().len(), 2);
        assert_eq!(view.setting("paused"), Some(json!(false)));
    }

    #[test]
    fn a_step_requeued_in_the_same_command_keeps_its_fifo_position() {
        // job-1 runs, job-2 and job-3 wait; expiry requeues job-1 and then claim scans the queue.
        let mut view = MemView::new();
        view.put(&step("job-1", "run-1", "running"));
        view.put(&step("job-2", "run-1", "queued"));
        view.put(&step("job-3", "run-1", "queued"));
        view.put(&Run::from_v1(&json!({"id": "run-1", "status": "running"})).unwrap());
        let mut overlay = Overlay::new(&view);
        overlay.apply_events(&[
            fields_set(step::KIND, "job-1", obj(json!({"status": "queued"})), vec![]),
            fields_set(
                step::KIND,
                "job-0",
                obj(json!({"id": "job-0", "run_id": "run-1", "status": "queued"})),
                vec![],
            ),
        ]);
        let ids = |steps: Vec<Step>| steps.iter().map(|s| s.id().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(overlay.queued_steps()), ["job-1", "job-2", "job-3", "job-0"]);
        assert_eq!(
            overlay
                .query("step_status", &[IndexArg::from("queued")])
                .iter()
                .map(|d| d.id.as_str())
                .collect::<Vec<_>>(),
            ["job-1", "job-2", "job-3", "job-0"]
        );
        // A second layer keeps the order too.
        let mut again = Overlay::new(&overlay);
        again.apply_events(&[fields_set(
            step::KIND,
            "job-2",
            obj(json!({"status": "running"})),
            vec![],
        )]);
        assert_eq!(ids(again.queued_steps()), ["job-1", "job-3", "job-0"]);
        assert!(overlay.running_steps().is_empty());
        let mut back = Overlay::new(&view);
        back.apply_events(&[fields_set(
            run::KIND,
            "run-1",
            obj(json!({"status": "completed"})),
            vec![],
        )]);
        assert!(back.nonterminal_runs().is_empty());
    }

    #[test]
    fn put_emits_the_difference_as_a_field_change() {
        let before = step("job-1", "run-1", "queued");
        let mut after = before.clone();
        after.status.set(crate::entities::step::StepStatus::Running);
        after.attempt.set(1);
        after.run_id.remove();
        let event = put(Some(&before), &after).expect("changed");
        let Event::Fields(fields) = &event.event else {
            panic!("a field change")
        };
        assert_eq!(fields.set, obj(json!({"status": "running", "attempt": 1})));
        assert_eq!(fields.unset, ["run_id"]);
        assert_eq!(event.stream, "step:job-1");
        assert!(put(Some(&before), &before).is_none());
        let created = put(None, &before).expect("created");
        let mut view = MemView::new();
        view.apply_events(&[created]);
        assert_eq!(view.step("job-1"), Some(before));
    }

    #[test]
    fn v1_events_go_to_their_run_stream() {
        let event = v1_event("job.queued", obj(json!({"job_id": "job-1"})), Some("run-1")).expect("a v1 kind");
        assert_eq!(event.stream, "run:run-1");
        assert_eq!(
            v1_event("controller.paused", Map::new(), None)
                .map(|e| e.stream)
                .as_deref(),
            Some("system")
        );
        assert!(v1_event("no.such_kind", Map::new(), None).is_none());
    }
}
