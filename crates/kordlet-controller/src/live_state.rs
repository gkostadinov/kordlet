//! The derived cache of state that the API reads without touching the writer.
//!
//! `LiveState` holds every entity document in insertion order, the index keys of every declared index, the lease
//! rows, and the non-journaled values the writer changed since start. It is rebuilt from the entity documents and
//! the non-journaled tables at start (and on any doubt), and after each commit the writer loop folds the committed
//! envelopes into it with `kordlet_domain::apply`, the same fold the journal's documents went through, and applies
//! the decision's lease and volatile operations. It is never a second source of truth: a test rebuilds it after
//! every step and compares it with the journal's documents.
//!
//! A worker's last contact and a volatile value that this process has not written yet are read through the read
//! pool, so the cache never has to enumerate those tables. Idempotency receipts are read through the read pool too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::RwLock;

use kordlet_domain::View;
use kordlet_domain::engine::{LeaseOp, VolatileOp};
use kordlet_domain::entities::card::Card;
use kordlet_domain::entities::message::{self, Message};
use kordlet_domain::entities::node::Node;
use kordlet_domain::entities::project::Project;
use kordlet_domain::entities::run::{Run, V1Entity, is_terminal_text};
use kordlet_domain::entities::settings;
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::entities::worker::Worker;
use kordlet_journal::{JournalError, ReadPool};
use kordlet_types::{EntityDoc, EntityKind, Envelope, IdemReceipt, IndexArg, IndexSpec, LeaseState, TsUs};
use serde_json::{Map, Value};

/// The indexes that `View::query` serves over this cache: every index a family declares.
pub fn declared_indexes() -> Vec<IndexSpec> {
    kordlet_domain::indexes()
}

type Key = (String, String);

fn key(kind: &EntityKind, id: &str) -> Key {
    (kind.as_str().to_string(), id.to_string())
}

/// A degraded mode the controller is in.
#[derive(Debug, Clone, PartialEq)]
pub struct Degraded {
    /// The mode, for example `disk_full`.
    pub mode: String,
    /// Structured facts (free bytes, the floor).
    pub detail: Map<String, Value>,
}

#[derive(Debug, Clone)]
struct Slot {
    ordinal: u64,
    doc: EntityDoc,
}

#[derive(Default)]
struct Inner {
    next: u64,
    docs: HashMap<Key, Slot>,
    by_kind: HashMap<String, BTreeMap<u64, String>>,
    /// Per declared index: key -> ordinals of the documents with that key.
    index_rows: HashMap<&'static str, BTreeMap<Vec<IndexArg>, BTreeSet<u64>>>,
    /// Per declared index: ordinal -> the key it is stored under.
    index_keys: HashMap<&'static str, HashMap<u64, Vec<IndexArg>>>,
    leases: BTreeMap<String, BTreeMap<i64, LeaseState>>,
    seen: HashMap<String, TsUs>,
    volatile: HashMap<(String, String, String), Option<Value>>,
    last_seq: i64,
    degraded: Vec<Degraded>,
}

/// Read-only state derived from the journal.
pub struct LiveState {
    inner: RwLock<Inner>,
    indexes: Vec<IndexSpec>,
    readers: Option<ReadPool>,
}

impl std::fmt::Debug for LiveState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.read();
        f.debug_struct("LiveState")
            .field("documents", &inner.docs.len())
            .field("last_seq", &inner.last_seq)
            .finish_non_exhaustive()
    }
}

/// Every entity document, kind by kind, each kind in table order: the order `LiveState` and the catalog keep.
pub fn load_documents(readers: &ReadPool) -> Result<Vec<EntityDoc>, JournalError> {
    let mut kinds: Vec<EntityKind> = readers.all_entities()?.into_iter().map(|d| d.kind).collect();
    kinds.dedup();
    let mut out = Vec::new();
    for kind in kinds {
        out.extend(readers.entities_of(kind)?);
    }
    Ok(out)
}

impl LiveState {
    /// An empty cache that serves `indexes` and reads what it does not hold through `readers`.
    pub fn empty(indexes: Vec<IndexSpec>, readers: Option<ReadPool>) -> LiveState {
        LiveState {
            inner: RwLock::new(Inner::default()),
            indexes,
            readers,
        }
    }

    /// Rebuilds the cache from the journal's documents, leases and head.
    ///
    /// The cache holds every entity document, terminal ones included (plan: "non-terminal"); keeping terminal
    /// documents out needs a status-filtered read in the journal and is recorded as a follow-up.
    pub fn rebuild(readers: &ReadPool, indexes: Vec<IndexSpec>) -> Result<LiveState, JournalError> {
        let live = LiveState::empty(indexes, Some(readers.clone()));
        live.reload(readers)?;
        Ok(live)
    }

    /// Replaces the cache's contents with the journal's. The caller makes sure nothing commits meanwhile (it runs
    /// as a writer job, or before the writer loop starts), so the documents and the head belong together.
    pub fn reload(&self, readers: &ReadPool) -> Result<(), JournalError> {
        let docs = load_documents(readers)?;
        self.reload_with(readers, docs)
    }

    /// [`LiveState::reload`] with the documents already read by [`load_documents`] (start-up shares one read with
    /// the catalog).
    pub fn reload_with(&self, readers: &ReadPool, docs: Vec<EntityDoc>) -> Result<(), JournalError> {
        let head = readers.head()?.map_or(0, |c| c.seq);
        let mut fresh = Inner {
            last_seq: head,
            ..Inner::default()
        };
        for doc in docs {
            fresh.put(&self.indexes, doc);
        }
        for lease in readers.leases()? {
            fresh
                .leases
                .entry(lease.step.clone())
                .or_default()
                .insert(lease.attempt, lease);
        }
        let mut inner = self.write();
        fresh.degraded = std::mem::take(&mut inner.degraded);
        *inner = fresh;
        Ok(())
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|p| p.into_inner())
    }

    /// The last sequence folded in.
    pub fn last_seq(&self) -> i64 {
        self.read().last_seq
    }

    /// Folds committed envelopes in, in order; envelopes at or below the last folded sequence are skipped.
    pub fn apply_envelopes(&self, envelopes: &[Envelope]) {
        let mut inner = self.write();
        for e in envelopes {
            if e.seq <= inner.last_seq {
                continue;
            }
            inner.last_seq = e.seq;
            let Some((kind, id, event)) = crate::writer_loop::subject_of(e) else {
                continue;
            };
            let k = key(&kind, &id);
            let mut doc = inner.docs.get(&k).map(|s| s.doc.clone()).unwrap_or_else(|| EntityDoc {
                kind: kind.clone(),
                id: id.clone(),
                rev: 0,
                status: None,
                doc: Value::Object(Map::new()),
            });
            kordlet_domain::apply(&mut doc, &event);
            doc.rev += 1;
            inner.put(&self.indexes, doc);
        }
    }

    /// Applies a committed decision's lease and volatile operations.
    pub fn apply_ops(&self, leases: &[LeaseOp], volatile: &[VolatileOp]) {
        let mut inner = self.write();
        for op in leases {
            match op {
                LeaseOp::Put(l) => {
                    inner
                        .leases
                        .entry(l.step.clone())
                        .or_default()
                        .insert(l.attempt, l.clone());
                }
                LeaseOp::Renew {
                    step,
                    attempt,
                    lease_until_us,
                    last_beat_us,
                } => {
                    if let Some(l) = inner.leases.get_mut(step).and_then(|m| m.get_mut(attempt)) {
                        l.lease_until_us = *lease_until_us;
                        l.last_beat_us = *last_beat_us;
                    }
                }
                LeaseOp::Drop { step, attempt } => {
                    if let Some(m) = inner.leases.get_mut(step) {
                        m.remove(attempt);
                        if m.is_empty() {
                            inner.leases.remove(step);
                        }
                    }
                }
                LeaseOp::Seen { worker, at, .. } => {
                    inner.seen.insert(worker.clone(), *at);
                }
            }
        }
        for op in volatile {
            inner.volatile.insert(
                (op.kind.as_str().to_string(), op.id.clone(), op.key.clone()),
                op.value.clone(),
            );
        }
    }

    /// Enters (`Some`) or leaves a degraded mode.
    pub fn set_degraded(&self, mode: &str, detail: Option<Map<String, Value>>) {
        let mut inner = self.write();
        inner.degraded.retain(|d| d.mode != mode);
        if let Some(detail) = detail {
            inner.degraded.push(Degraded {
                mode: mode.to_string(),
                detail,
            });
        }
    }

    /// The degraded modes the controller is in, for status answers and the sentinel heartbeat.
    pub fn degraded(&self) -> Vec<Degraded> {
        self.read().degraded.clone()
    }

    /// Every document, ordered by kind and id: the shape `ReadPool::all_entities` answers, for comparisons.
    pub fn documents(&self) -> Vec<EntityDoc> {
        let inner = self.read();
        let mut docs: Vec<EntityDoc> = inner.docs.values().map(|s| s.doc.clone()).collect();
        docs.sort_by(|a, b| (a.kind.as_str(), a.id.as_str()).cmp(&(b.kind.as_str(), b.id.as_str())));
        docs
    }

    /// Every lease row, ordered by step and attempt: the shape `ReadPool::leases` answers.
    pub fn leases(&self) -> Vec<LeaseState> {
        self.read().leases.values().flat_map(|m| m.values().cloned()).collect()
    }

    /// One stored document.
    pub fn doc(&self, kind: &EntityKind, id: &str) -> Option<EntityDoc> {
        self.read().docs.get(&key(kind, id)).map(|s| s.doc.clone())
    }

    /// Every document of a kind, in insertion order.
    pub fn docs_of(&self, kind: &EntityKind) -> Vec<EntityDoc> {
        let inner = self.read();
        inner.of_kind(kind.as_str()).map(|s| s.doc.clone()).collect()
    }

    /// The kit a step of card `card_id` runs on in `scope`: the variant of each layer above L0, least specific
    /// first, as of the card's start `started` (`kordlet_kit::store::card_variants`). During a canary (P7-07) a card
    /// in the slice gets the candidate and the others the baseline; a card keeps what it started with through a
    /// graduation, a rollback or a later promotion; without a rollout it is each layer's champion, as before.
    pub fn card_kit(
        &self,
        scope: &kordlet_kit::layers::KitScope,
        card_id: &str,
        started: TsUs,
    ) -> Vec<(kordlet_kit::format::Layer, String)> {
        kordlet_kit::store::card_variants(self, scope, card_id, started)
    }

    fn one<T: V1Entity>(&self, id: &str) -> Option<T> {
        self.read()
            .docs
            .get(&key(&T::KIND, id))
            .and_then(|s| T::from_v1(&s.doc.doc).ok())
    }

    fn all<T: V1Entity>(&self, keep: impl Fn(&Value) -> bool) -> Vec<T> {
        let inner = self.read();
        inner
            .of_kind(T::KIND.as_str())
            .filter(|s| keep(&s.doc.doc))
            .filter_map(|s| T::from_v1(&s.doc.doc).ok())
            .collect()
    }

    fn by_index<T: V1Entity>(&self, index: &str, args: &[IndexArg]) -> Vec<T> {
        self.query(index, args)
            .iter()
            .filter_map(|d| T::from_v1(&d.doc).ok())
            .collect()
    }
}

impl Inner {
    fn of_kind<'s>(&'s self, kind: &str) -> impl Iterator<Item = &'s Slot> + 's {
        let kind = kind.to_string();
        self.by_kind
            .get(&kind)
            .into_iter()
            .flat_map(|ids| ids.values())
            .filter_map(move |id| self.docs.get(&(kind.clone(), id.clone())))
    }

    /// Stores a document, keeping its first ordinal, and refreshes its index keys.
    fn put(&mut self, indexes: &[IndexSpec], doc: EntityDoc) {
        let k = key(&doc.kind, &doc.id);
        let ordinal = match self.docs.get(&k) {
            Some(slot) => slot.ordinal,
            None => {
                let ordinal = self.next;
                self.next += 1;
                self.by_kind
                    .entry(k.0.clone())
                    .or_default()
                    .insert(ordinal, k.1.clone());
                ordinal
            }
        };
        for spec in indexes.iter().filter(|s| s.kind == doc.kind) {
            let keys = self.index_keys.entry(spec.name).or_default();
            let rows = self.index_rows.entry(spec.name).or_default();
            if let Some(old) = keys.remove(&ordinal)
                && let Some(set) = rows.get_mut(&old)
            {
                set.remove(&ordinal);
                if set.is_empty() {
                    rows.remove(&old);
                }
            }
            if let Some(new) = spec.key(&doc.doc) {
                rows.entry(new.clone()).or_default().insert(ordinal);
                keys.insert(ordinal, new);
            }
        }
        self.docs.insert(k, Slot { ordinal, doc });
    }
}

fn text<'v>(doc: &'v Value, k: &str) -> Option<&'v str> {
    doc.get(k).and_then(Value::as_str)
}

impl View for LiveState {
    fn run(&self, id: &str) -> Option<Run> {
        self.one(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.one(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.by_index("step_run", &[IndexArg::from(run_id)])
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
    fn setting(&self, k: &str) -> Option<Value> {
        self.read()
            .docs
            .get(&key(&settings::KIND, k))
            .map(|s| s.doc.doc.get("data").cloned().unwrap_or(Value::Null))
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.by_index("step_status", &[IndexArg::from("queued")])
    }
    fn running_steps(&self) -> Vec<Step> {
        self.by_index("step_status", &[IndexArg::from("running")])
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.all(|d| !is_terminal_text(text(d, "status")))
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<Message> {
        self.by_index("message_run", &[IndexArg::from(run_id)])
    }
    fn idem(&self, scope: &str, k: &str) -> Option<IdemReceipt> {
        self.readers.as_ref()?.idem(scope, k).ok().flatten()
    }
    fn entity(&self, kind: EntityKind, id: &str) -> Option<Value> {
        self.read().docs.get(&key(&kind, id)).map(|s| s.doc.doc.clone())
    }
    /// The documents whose key starts with `args`, in insertion order, as the journal's index tables answer.
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        let Some(spec) = self.indexes.iter().find(|s| s.name == index) else {
            return Vec::new();
        };
        if args.len() > spec.columns.len() {
            return Vec::new();
        }
        let inner = self.read();
        let Some(rows) = inner.index_rows.get(spec.name) else {
            return Vec::new();
        };
        let mut ordinals: Vec<u64> = rows
            .range(args.to_vec()..)
            .take_while(|(k, _)| k.starts_with(args))
            .flat_map(|(_, set)| set.iter().copied())
            .collect();
        ordinals.sort_unstable();
        let kind = spec.kind.as_str();
        ordinals
            .into_iter()
            .filter_map(|o| inner.by_kind.get(kind).and_then(|ids| ids.get(&o)))
            .filter_map(|id| inner.docs.get(&(kind.to_string(), id.clone())))
            .map(|s| s.doc.clone())
            .collect()
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.read()
            .leases
            .get(step_id)
            .and_then(|m| m.values().next_back().cloned())
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        if let Some(at) = self.read().seen.get(worker_id) {
            return Some(*at);
        }
        self.readers
            .as_ref()?
            .worker_seen(worker_id)
            .ok()
            .flatten()
            .map(|(at, _)| at)
    }
    fn volatile(&self, kind: EntityKind, id: &str, k: &str) -> Option<Value> {
        let cache_key = (kind.as_str().to_string(), id.to_string(), k.to_string());
        if let Some(value) = self.read().volatile.get(&cache_key) {
            return value.clone();
        }
        self.readers.as_ref()?.volatile(kind, id, k).ok().flatten()
    }
    fn ordinal(&self, kind: &EntityKind, id: &str) -> Option<u64> {
        self.read().docs.get(&key(kind, id)).map(|s| s.ordinal)
    }
    fn index_spec(&self, name: &str) -> Option<IndexSpec> {
        self.indexes.iter().find(|s| s.name == name).cloned()
    }
}

// The typed lists above rely on these kinds' declared indexes.
const _: [&EntityKind; 2] = [&step::KIND, &message::KIND];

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
    use kordlet_domain::view::fields_set;
    use kordlet_types::{Event, NewEvent};
    use serde_json::json;

    use super::*;

    fn envelope(seq: i64, e: NewEvent) -> Envelope {
        let payload = e.event.payload();
        Envelope {
            seq,
            v1_cursor: None,
            id: format!("evt-{seq}"),
            ts: TsUs(0),
            stream: e.stream,
            stream_rev: seq,
            kind: e.event.kind_name().to_string(),
            ver: e.event.ver(),
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 0,
            payload_sha256: kordlet_types::event::payload_sha256(&payload),
            payload,
            prev_hash: [0; 32],
            hash: [0; 32],
        }
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn folds_envelopes_and_serves_indexes_in_insertion_order() {
        let live = LiveState::empty(declared_indexes(), None);
        let events = [
            fields_set(
                step::KIND,
                "job-1",
                obj(json!({"id": "job-1", "run_id": "run-1", "status": "queued"})),
                vec![],
            ),
            fields_set(
                step::KIND,
                "job-2",
                obj(json!({"id": "job-2", "run_id": "run-1", "status": "running"})),
                vec![],
            ),
            fields_set(
                step::KIND,
                "job-3",
                obj(json!({"id": "job-3", "run_id": "run-1", "status": "queued"})),
                vec![],
            ),
            fields_set(step::KIND, "job-1", obj(json!({"status": "running"})), vec![]),
            fields_set(step::KIND, "job-1", obj(json!({"status": "queued"})), vec![]),
        ];
        let envs: Vec<Envelope> = events
            .into_iter()
            .enumerate()
            .map(|(i, e)| envelope(i as i64 + 1, e))
            .collect();
        live.apply_envelopes(&envs);
        live.apply_envelopes(&envs[..2]);
        let ids = |steps: Vec<Step>| steps.iter().map(|s| s.id().to_string()).collect::<Vec<_>>();
        assert_eq!(
            ids(live.queued_steps()),
            ["job-1", "job-3"],
            "job-1 keeps its table position"
        );
        assert_eq!(ids(live.running_steps()), ["job-2"]);
        assert_eq!(live.steps_of_run("run-1").len(), 3);
        assert_eq!(
            live.query("step_status", &[]).len(),
            3,
            "an empty prefix lists the whole index"
        );
        assert!(live.query("no_such_index", &[]).is_empty());
        assert_eq!(
            live.doc(&step::KIND, "job-1").map(|d| d.rev),
            Some(3),
            "a replayed batch is skipped"
        );
        assert_eq!(live.last_seq(), 5);
        assert!(matches!(
            Event::decode("x.unknown", 1, &json!({})),
            Ok(Event::Opaque(_))
        ));
    }

    #[test]
    fn lease_and_volatile_operations_are_cached() {
        let live = LiveState::empty(declared_indexes(), None);
        let lease = LeaseState {
            step: "job-1".into(),
            attempt: 1,
            token_hash: vec![1],
            lease_until_us: 10,
            last_beat_us: 5,
        };
        live.apply_ops(
            &[
                LeaseOp::Put(lease.clone()),
                LeaseOp::Renew {
                    step: "job-1".into(),
                    attempt: 1,
                    lease_until_us: 20,
                    last_beat_us: 15,
                },
                LeaseOp::Seen {
                    worker: "worker-1".into(),
                    at: TsUs(7),
                    telemetry: "{}".into(),
                },
            ],
            &[VolatileOp {
                kind: step::KIND,
                id: "job-1".into(),
                key: "poll".into(),
                value: Some(json!(2)),
            }],
        );
        assert_eq!(live.lease("job-1").map(|l| l.lease_until_us), Some(20));
        assert_eq!(live.worker_seen("worker-1"), Some(TsUs(7)));
        assert_eq!(live.volatile(step::KIND, "job-1", "poll"), Some(json!(2)));
        live.apply_ops(
            &[LeaseOp::Drop {
                step: "job-1".into(),
                attempt: 1,
            }],
            &[VolatileOp {
                kind: step::KIND,
                id: "job-1".into(),
                key: "poll".into(),
                value: None,
            }],
        );
        assert!(live.lease("job-1").is_none());
        assert!(live.leases().is_empty());
        assert_eq!(live.volatile(step::KIND, "job-1", "poll"), None);
    }

    #[test]
    fn a_cards_kit_is_the_champion_without_a_canary_and_its_slice_kit_during_one() {
        use kordlet_domain::command::kit::{CANARY_PCT, in_slice};
        use kordlet_kit::format::Layer;
        use kordlet_kit::layers::KitScope;
        use kordlet_types::events::kit::{CanarySet, ChampionSet, KitEvent};
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let kit = |e: KitEvent| NewEvent {
            stream: "kit:project:demo".into(),
            event: Event::Kit(e),
            actor: "eval".into(),
            cause: None,
            corr: None,
        };
        let moved = |variant: &str, reason: &str, at_us| {
            kit(KitEvent::ChampionSet(ChampionSet {
                scope: "project:demo".into(),
                variant: Some(variant.to_string()),
                previous: None,
                reason: reason.into(),
                at_us,
                cause: Some("why".into()),
            }))
        };
        let scope = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        let inside = (0..)
            .map(|n| format!("card-{n}"))
            .find(|c| in_slice(c, "project:demo", CANARY_PCT))
            .unwrap();
        let outside = (0..)
            .map(|n| format!("card-{n}"))
            .find(|c| !in_slice(c, "project:demo", CANARY_PCT))
            .unwrap();
        let live = LiveState::empty(declared_indexes(), None);
        assert!(
            live.card_kit(&scope, &inside, TsUs(10)).is_empty(),
            "the builtin kit alone"
        );
        live.apply_envelopes(&[envelope(1, moved(&a, "owner", 100))]);
        // Parity: no rollout, every card gets the champion.
        for card in [&inside, &outside] {
            assert_eq!(live.card_kit(&scope, card, TsUs(150)), vec![(Layer::L3, a.clone())]);
        }
        live.apply_envelopes(&[
            envelope(2, moved(&b, "promoted", 200)),
            envelope(
                3,
                kit(KitEvent::CanarySet(CanarySet {
                    scope: "project:demo".into(),
                    candidate: b.clone(),
                    baseline: Some(a.clone()),
                    phase: "canary".into(),
                    pct: CANARY_PCT,
                    at_us: 200,
                    cause: None,
                })),
            ),
        ]);
        assert_eq!(live.card_kit(&scope, &inside, TsUs(250)), vec![(Layer::L3, b.clone())]);
        assert_eq!(live.card_kit(&scope, &outside, TsUs(250)), vec![(Layer::L3, a.clone())]);
        // Rolled back: new cards get a; the slice card that started in the canary keeps b.
        live.apply_envelopes(&[envelope(4, moved(&a, "rolled_back", 300))]);
        assert_eq!(live.card_kit(&scope, &inside, TsUs(350)), vec![(Layer::L3, a.clone())]);
        assert_eq!(live.card_kit(&scope, &inside, TsUs(250)), vec![(Layer::L3, b)]);
    }
}
