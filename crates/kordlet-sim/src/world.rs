//! The simulated world and the simulation driver (`ARCHITECTURE.md` 4.14).
//!
//! [`World`] is the controller's state without SQLite: the entity documents in insertion order with the declared
//! indexes, the non-journaled tables (leases, worker contact, volatile stamps, idempotency receipts), the durable
//! timers, the outbox, and a hash-chained event log in the journal's envelope format. Documents change only by
//! folding committed events through `kordlet_domain::apply`, the one fold the journal and the live state use, so
//! [`World::rebuild`] can fold the log again from nothing and compare.
//!
//! Beside the controller's state the world keeps the facts the invariants judge it against, which no decider can
//! see: every lease grant with the interval it was live for, every step that was marked done with the forge head at
//! that moment, every budget the cards carried, and every usage report a provider actually produced.
//!
//! [`Sim`] runs a [`Script`] against a world: it hands each submission to a [`Decider`] (the real engine, or the
//! stubbed protocol of [`crate::worker::StubProtocol`] until the domain packages fill their seams), commits the
//! decision, lets the scripted workers and providers act, injects [`Fault`]s, and checks every [`Invariant`] after
//! each action. One seed makes one schedule: everything random draws from [`SimRng`] forks of the seed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kordlet_domain::config::Config;
use kordlet_domain::engine::{Decision, LeaseOp, Outbound, TimerOp};
use kordlet_domain::entities::card::{self, Card};
use kordlet_domain::entities::message::{self, Message};
use kordlet_domain::entities::node::Node;
use kordlet_domain::entities::project::{self, Project};
use kordlet_domain::entities::run::{self, Run, V1Entity, is_terminal_text};
use kordlet_domain::entities::settings;
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::view::fields_set;
use kordlet_domain::{Ctx, PromptKey, PromptVars, Prompts, Rejection, Rendered, Reply, Submission, View};
use kordlet_types::{
    Clock, EntityDoc, EntityKind, Envelope, Event, Flags, IdemReceipt, IndexArg, IndexSpec, LeaseState, NewEvent, TsUs,
    rfc3339,
};
use serde_json::{Map, Value, json};

use crate::clock::{DEFAULT_START, SimClock, SimRng};
use crate::fault::Fault;
use crate::invariant::{self, Caps, Invariant, Violation};
use crate::provider::{ProviderProfile, ScriptedProvider};
use crate::worker::{ScriptedWorker, StubProtocol};

/// The indexes that `View::query` serves in the simulated world: every index a family declares.
pub fn declared_indexes() -> Vec<IndexSpec> {
    kordlet_domain::indexes()
}

/// The kind of the simulator's forge observations: one document per target with the `head` the controller last
/// observed there. In production a read-back probe brings this back as a submission; the world commits it directly.
pub const TARGET_KIND: EntityKind = EntityKind::new("sim_target");

/// The kinds of document a flip or a handback moves in parity mode: the ones v1's own tables hold
/// ([`World::handed_over`]).
pub const HANDED_OVER_KINDS: [&str; 11] = [
    "run",
    "step",
    "card",
    "message",
    "worker",
    "node",
    "project",
    "settings",
    "brainstorm",
    "session",
    // v1's own rows kept verbatim (idempotency receipts, sign-in and module tables): the mirror writes them back as
    // they were imported (`kordlet-compat-v1/src/mirror.rs`).
    "v1_passthrough",
];

/// The actor of everything the world itself commits: seeds and forge observations.
pub const WORLD_ACTOR: &str = "system";

/// Why the world refused to commit a decision. Nothing of a refused decision is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// The disk is full: SQLite cannot write, so neither events nor lease rows land.
    DiskFull,
    /// The decision is malformed (an event without a stream or an actor).
    Invalid(String),
}

/// A durable timer the world holds until it is cancelled or replaced.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingTimer {
    pub due: TsUs,
    pub stream: String,
    pub kind: String,
    pub payload: Value,
}

/// One lease grant and the interval it was live for. A grant is live from `granted_at` until `until_us` (moved by
/// renewals) unless a drop ended it first.
#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    pub step: String,
    pub attempt: i64,
    pub worker: Option<String>,
    pub token_hash: Vec<u8>,
    pub granted_at: TsUs,
    pub until_us: u64,
    pub ended_at: Option<TsUs>,
}

impl Grant {
    /// Whether the grant still holds at `now`.
    pub fn live_at(&self, now: TsUs) -> bool {
        self.ended_at.is_none() && self.until_us > now_us(now)
    }
}

/// A step that a commit moved to `done`: the proof it carried and the forge's head at that moment.
#[derive(Debug, Clone, PartialEq)]
pub struct DoneRecord {
    pub step: String,
    pub seq: i64,
    pub proof_target: Option<String>,
    pub proof_head: Option<String>,
    pub forge_head: Option<String>,
}

/// One usage report a provider actually produced, under its unique label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub card: String,
    pub spend_micro_usd: u64,
    pub active_us: u64,
}

/// The simulated controller state, plus the facts the invariants judge it against.
#[derive(Debug, Clone)]
pub struct World {
    clock: SimClock,
    docs: Vec<EntityDoc>,
    at: BTreeMap<(String, String), usize>,
    specs: Vec<IndexSpec>,
    index: BTreeMap<&'static str, BTreeMap<Vec<IndexArg>, BTreeSet<usize>>>,
    /// Not journaled: one lease row per running step.
    pub leases: BTreeMap<String, LeaseState>,
    /// Not journaled: each worker's last contact.
    pub seen: BTreeMap<String, TsUs>,
    /// Not journaled: throttle stamps and poll counters, by (kind, id, key).
    pub volatile: BTreeMap<(String, String, String), Value>,
    /// Idempotency receipts, by (scope, key).
    pub idem: BTreeMap<(String, String), IdemReceipt>,
    /// Durable timers by id.
    pub timers: BTreeMap<String, PendingTimer>,
    /// Requests for I/O after commit, in order; lost on a controller restart, as the in-memory queue is.
    pub outbox: VecDeque<Outbound>,
    log: Vec<Envelope>,
    stream_revs: BTreeMap<String, i64>,
    v1_cursor: i64,
    epoch: i64,
    grants: Vec<Grant>,
    done: Vec<DoneRecord>,
    caps_history: BTreeMap<String, Vec<Caps>>,
    usage: BTreeMap<String, Usage>,
    forge: BTreeMap<String, String>,
    pending_observations: BTreeMap<String, String>,
    disk_full_until: Option<TsUs>,
    /// The configuration the deciders read.
    pub config: Config,
    /// The flags the deciders read; parity mode has none.
    pub flags: Flags,
}

fn key_of(kind: &EntityKind, id: &str) -> (String, String) {
    (kind.as_str().to_string(), id.to_string())
}

fn text<'v>(doc: &'v Value, key: &str) -> Option<&'v str> {
    doc.get(key).and_then(Value::as_str)
}

fn typed<T: V1Entity>(doc: &EntityDoc) -> Option<T> {
    T::from_v1(&doc.doc).ok()
}

fn now_us(now: TsUs) -> u64 {
    u64::try_from(now.0).unwrap_or(0)
}

impl World {
    /// An empty world on `clock`.
    pub fn new(clock: SimClock, config: Config, flags: Flags) -> World {
        World {
            clock,
            docs: Vec::new(),
            at: BTreeMap::new(),
            specs: declared_indexes(),
            index: BTreeMap::new(),
            leases: BTreeMap::new(),
            seen: BTreeMap::new(),
            volatile: BTreeMap::new(),
            idem: BTreeMap::new(),
            timers: BTreeMap::new(),
            outbox: VecDeque::new(),
            log: Vec::new(),
            stream_revs: BTreeMap::new(),
            v1_cursor: 0,
            epoch: 1,
            grants: Vec::new(),
            done: Vec::new(),
            caps_history: BTreeMap::new(),
            usage: BTreeMap::new(),
            forge: BTreeMap::new(),
            pending_observations: BTreeMap::new(),
            disk_full_until: None,
            config,
            flags,
        }
    }

    /// The virtual clock.
    pub fn clock(&self) -> &SimClock {
        &self.clock
    }

    /// The current wall-clock time.
    pub fn now(&self) -> TsUs {
        self.clock.now()
    }

    /// The controller epoch: 1, plus one per restart.
    pub fn epoch(&self) -> i64 {
        self.epoch
    }

    /// Declares an index beyond the domain's, as a family added later would; existing documents are indexed.
    pub fn add_index(&mut self, spec: IndexSpec) {
        self.specs.retain(|s| s.name != spec.name);
        self.specs.push(spec);
        self.reindex();
    }

    // ---- documents ------------------------------------------------------------------------------------------------

    /// Every stored document, in insertion order.
    pub fn docs(&self) -> &[EntityDoc] {
        &self.docs
    }

    /// A stored document.
    pub fn doc(&self, kind: &EntityKind, id: &str) -> Option<&EntityDoc> {
        self.at.get(&key_of(kind, id)).map(|&i| &self.docs[i])
    }

    /// Every stored document of a kind, in insertion order.
    pub fn docs_of<'a>(&'a self, kind: &'a EntityKind) -> impl Iterator<Item = &'a EntityDoc> + 'a {
        self.docs.iter().filter(move |d| d.kind == *kind)
    }

    fn put_doc(&mut self, doc: EntityDoc) {
        let position = match self.at.get(&key_of(&doc.kind, &doc.id)) {
            Some(&i) => {
                let old = std::mem::replace(&mut self.docs[i], doc);
                self.unindex(i, &old);
                i
            }
            None => {
                let i = self.docs.len();
                self.at.insert(key_of(&doc.kind, &doc.id), i);
                self.docs.push(doc);
                i
            }
        };
        self.index_doc(position);
    }

    fn unindex(&mut self, position: usize, old: &EntityDoc) {
        for spec in self.specs.iter().filter(|s| s.kind == old.kind) {
            if let Some(key) = spec.key(&old.doc)
                && let Some(keys) = self.index.get_mut(spec.name)
                && let Some(set) = keys.get_mut(&key)
            {
                set.remove(&position);
                if set.is_empty() {
                    keys.remove(&key);
                }
            }
        }
    }

    fn index_doc(&mut self, position: usize) {
        let doc = &self.docs[position];
        for spec in self.specs.iter().filter(|s| s.kind == doc.kind) {
            if let Some(key) = spec.key(&doc.doc) {
                self.index
                    .entry(spec.name)
                    .or_default()
                    .entry(key)
                    .or_default()
                    .insert(position);
            }
        }
    }

    fn reindex(&mut self) {
        self.index.clear();
        for position in 0..self.docs.len() {
            self.index_doc(position);
        }
    }

    fn all<T: V1Entity>(&self, keep: impl Fn(&Value) -> bool) -> Vec<T> {
        self.docs_of(&T::KIND)
            .filter(|d| keep(&d.doc))
            .filter_map(typed)
            .collect()
    }

    fn one<T: V1Entity>(&self, id: &str) -> Option<T> {
        self.doc(&T::KIND, id).and_then(typed)
    }

    // ---- the log and commits --------------------------------------------------------------------------------------

    /// The event log, in commit order.
    pub fn log(&self) -> &[Envelope] {
        &self.log
    }

    /// The chain hash of the last event, lower hex; the genesis hash when the log is empty.
    pub fn head_hash(&self) -> String {
        hex::encode(self.log.last().map_or([0u8; 32], |e| e.hash))
    }

    /// Whether the disk is full now.
    pub fn disk_full(&self) -> bool {
        self.disk_full_until.is_some_and(|until| self.now() < until)
    }

    /// Fills the disk until `until`: every write is refused before then.
    pub fn fill_disk(&mut self, until: TsUs) {
        self.disk_full_until = Some(until);
    }

    fn writes(decision: &Decision) -> bool {
        !(decision.events.is_empty()
            && decision.leases.is_empty()
            && decision.volatile.is_empty()
            && decision.timers.is_empty()
            && decision.idem.is_none())
    }

    /// Commits a decision atomically: appends and folds its events, then applies its lease, volatile, receipt,
    /// timer and outbox work, as the writer does in one transaction.
    pub fn commit(&mut self, decision: &Decision) -> Result<Vec<Envelope>, CommitError> {
        if Self::writes(decision) && self.disk_full() {
            return Err(CommitError::DiskFull);
        }
        for event in &decision.events {
            if event.stream.is_empty() {
                return Err(CommitError::Invalid("an event needs a stream".into()));
            }
            if event.actor.is_empty() {
                return Err(CommitError::Invalid("an event needs an actor".into()));
            }
        }
        let now = self.now();
        let mut envelopes = Vec::with_capacity(decision.events.len());
        let mut touched_cards = BTreeSet::new();
        for event in &decision.events {
            let envelope = self.append(event, now);
            if let Some((kind, id)) = kordlet_domain::engine::subject(&event.stream, &event.event) {
                if kind == card::KIND {
                    touched_cards.insert(id.clone());
                }
                self.fold(&kind, &id, &event.event, envelope.seq);
            }
            envelopes.push(envelope);
        }
        for op in &decision.leases {
            self.lease_op(op, now);
        }
        for op in &decision.volatile {
            let key = (op.kind.as_str().to_string(), op.id.clone(), op.key.clone());
            match &op.value {
                Some(value) => self.volatile.insert(key, value.clone()),
                None => self.volatile.remove(&key),
            };
        }
        if let Some(record) = &decision.idem {
            self.idem
                .insert((record.scope.clone(), record.key.clone()), record.receipt.clone());
        }
        for timer in &decision.timers {
            match timer {
                TimerOp::Set {
                    id,
                    due,
                    stream,
                    kind,
                    payload,
                } => {
                    let pending = PendingTimer {
                        due: *due,
                        stream: stream.clone(),
                        kind: kind.clone(),
                        payload: payload.clone(),
                    };
                    self.timers.insert(id.clone(), pending);
                }
                TimerOp::Cancel { id } => {
                    self.timers.remove(id);
                }
            }
        }
        self.outbox.extend(decision.outbox.iter().cloned());
        for id in touched_cards {
            self.note_caps(&id);
        }
        Ok(envelopes)
    }

    /// Commits events as the world itself (seeds, forge observations), with the world actor where none is set.
    pub fn commit_events(&mut self, mut events: Vec<NewEvent>) -> Result<Vec<Envelope>, CommitError> {
        for event in &mut events {
            if event.actor.is_empty() {
                event.actor = WORLD_ACTOR.to_string();
            }
        }
        self.commit(&Decision::events(events))
    }

    fn append(&mut self, event: &NewEvent, now: TsUs) -> Envelope {
        let seq = self.log.last().map_or(0, |e| e.seq) + 1;
        let prev_hash = self.log.last().map_or([0u8; 32], |e| e.hash);
        let stream_rev = {
            let rev = self.stream_revs.entry(event.stream.clone()).or_insert(0);
            *rev += 1;
            *rev
        };
        let v1_cursor = event.event.v1_visible().then(|| {
            self.v1_cursor += 1;
            self.v1_cursor
        });
        let mut envelope = Envelope {
            seq,
            v1_cursor,
            id: format!("evt-{seq:032x}"),
            ts: now,
            stream: event.stream.clone(),
            stream_rev,
            kind: event.event.kind_name().into_owned(),
            ver: event.event.ver(),
            actor: event.actor.clone(),
            cause: event.cause.clone(),
            corr: event.corr.clone(),
            epoch: self.epoch,
            payload: event.event.payload(),
            payload_sha256: [0; 32],
            prev_hash,
            hash: [0; 32],
        };
        envelope.seal();
        self.log.push(envelope.clone());
        envelope
    }

    fn fold(&mut self, kind: &EntityKind, id: &str, event: &Event, seq: i64) {
        let mut doc = self.doc(kind, id).cloned().unwrap_or_else(|| EntityDoc {
            kind: kind.clone(),
            id: id.to_string(),
            rev: 0,
            status: None,
            doc: Value::Object(Map::new()),
        });
        let before = doc.status.clone();
        kordlet_domain::apply(&mut doc, event);
        doc.rev += 1;
        if *kind == step::KIND && before.as_deref() != Some("done") && doc.status.as_deref() == Some("done") {
            let proof = doc.doc.get("result").and_then(|r| r.get("proof"));
            let proof_target = proof.and_then(|p| text(p, "target")).map(str::to_string);
            let forge_head = proof_target.as_ref().and_then(|t| self.forge.get(t).cloned());
            self.done.push(DoneRecord {
                step: id.to_string(),
                seq,
                proof_target,
                proof_head: proof.and_then(|p| text(p, "head")).map(str::to_string),
                forge_head,
            });
        }
        self.put_doc(doc);
    }

    fn lease_op(&mut self, op: &LeaseOp, now: TsUs) {
        match op {
            LeaseOp::Put(lease) => {
                let worker = self
                    .doc(&step::KIND, &lease.step)
                    .and_then(|d| text(&d.doc, "worker_id"))
                    .map(str::to_string);
                self.grants.push(Grant {
                    step: lease.step.clone(),
                    attempt: lease.attempt,
                    worker,
                    token_hash: lease.token_hash.clone(),
                    granted_at: now,
                    until_us: lease.lease_until_us,
                    ended_at: None,
                });
                self.leases.insert(lease.step.clone(), lease.clone());
            }
            LeaseOp::Renew {
                step,
                attempt,
                lease_until_us,
                last_beat_us,
            } => {
                if let Some(row) = self.leases.get_mut(step)
                    && row.attempt == *attempt
                {
                    row.lease_until_us = *lease_until_us;
                    row.last_beat_us = *last_beat_us;
                    for grant in self
                        .grants
                        .iter_mut()
                        .filter(|g| g.step == *step && g.attempt == *attempt && g.ended_at.is_none())
                    {
                        grant.until_us = *lease_until_us;
                    }
                }
            }
            LeaseOp::Drop { step, attempt } => {
                if self.leases.get(step).is_some_and(|row| row.attempt == *attempt) {
                    self.leases.remove(step);
                }
                for grant in self
                    .grants
                    .iter_mut()
                    .filter(|g| g.step == *step && g.attempt == *attempt && g.ended_at.is_none())
                {
                    grant.ended_at = Some(now);
                }
            }
            LeaseOp::Seen { worker, at, .. } => {
                self.seen.insert(worker.clone(), *at);
            }
        }
    }

    // ---- rebuild and restart --------------------------------------------------------------------------------------

    /// The documents folded again from the log alone, each event decoded from its stored kind, version and payload
    /// first, in insertion order. A live state that differs from this is a projection bug.
    pub fn rebuild(&self) -> Result<Vec<EntityDoc>, String> {
        let mut docs: Vec<EntityDoc> = Vec::new();
        let mut at: BTreeMap<(String, String), usize> = BTreeMap::new();
        for envelope in &self.log {
            if !envelope.hash_ok() || !envelope.payload_ok() {
                return Err(format!("event {} fails its chain hash or payload digest", envelope.seq));
            }
            let event = Event::decode(&envelope.kind, envelope.ver, &envelope.payload)
                .map_err(|e| format!("event {} does not decode: {e}", envelope.seq))?;
            let Some((kind, id)) = kordlet_domain::engine::subject(&envelope.stream, &event) else {
                continue;
            };
            let position = *at.entry(key_of(&kind, &id)).or_insert_with(|| {
                docs.push(EntityDoc {
                    kind: kind.clone(),
                    id: id.clone(),
                    rev: 0,
                    status: None,
                    doc: Value::Object(Map::new()),
                });
                docs.len() - 1
            });
            kordlet_domain::apply(&mut docs[position], &event);
            docs[position].rev += 1;
        }
        Ok(docs)
    }

    /// A controller restart: the in-memory outbox is lost, the documents are rebuilt from the log, and the epoch
    /// moves on. The stored tables (leases, contact, volatile, receipts, timers) survive, as SQLite keeps them.
    pub fn restart(&mut self) -> Result<(), String> {
        let docs = self.rebuild()?;
        self.at = docs
            .iter()
            .enumerate()
            .map(|(i, d)| (key_of(&d.kind, &d.id), i))
            .collect();
        self.docs = docs;
        self.reindex();
        self.outbox.clear();
        self.epoch += 1;
        Ok(())
    }

    // ---- authority moving to another controller ------------------------------------------------------------------

    /// The world the controller that takes authority from this one starts with: a flip (v1 to Rust) or a handback
    /// (Rust to v1, `ARCHITECTURE.md` 11.4 and 11.5). It is built only from what moves across:
    ///
    /// - every document, imported as one set of field writes, the way an import journals the rows it read;
    /// - the live leases with their deadlines, so a running job keeps its token (the mirror restores the plaintext
    ///   token of a live lease, and the import keeps v1's);
    /// - each worker's last contact and the idempotency receipts, which both controllers keep in their database.
    ///
    /// What lives only in one process stays behind: the outbox, the throttle stamps and counters, the timers. The
    /// forge is outside both controllers, so it is the same forge, observations not yet seen included; its read-back
    /// observations ([`TARGET_KIND`]) come along, as the next controller's probe reads the same heads again. The
    /// epoch moves on.
    ///
    /// This is the parity model: only kinds v1's tables hold ([`HANDED_OVER_KINDS`]) move. A document of any other
    /// kind is Rust-only state that only a mirror map translates (`kordlet-compat-v1/src/mirror_map`), so it is
    /// refused here rather than copied.
    pub fn handed_over(&self) -> Result<World, String> {
        if let Some(d) = self
            .docs
            .iter()
            .find(|d| !HANDED_OVER_KINDS.contains(&d.kind.as_str()) && d.kind != TARGET_KIND)
        {
            return Err(format!(
                "a {} document is Rust-only state; a handback of it needs its mirror map",
                d.kind.as_str()
            ));
        }
        let mut next = World::new(self.clock.clone(), self.config.clone(), self.flags.clone());
        next.epoch = self.epoch + 1;
        next.forge = self.forge.clone();
        next.pending_observations = self.pending_observations.clone();
        let rows: Vec<NewEvent> = self
            .docs
            .iter()
            .map(|d| {
                fields_set(
                    d.kind.clone(),
                    &d.id,
                    d.doc.as_object().cloned().unwrap_or_default(),
                    Vec::new(),
                )
            })
            .collect();
        next.commit_events(rows)
            .map_err(|e| format!("the import was refused: {e:?}"))?;
        let mut leases = Decision::empty();
        leases.leases.extend(self.leases.values().cloned().map(LeaseOp::Put));
        next.commit(&leases)
            .map_err(|e| format!("the leases were refused: {e:?}"))?;
        next.seen = self.seen.clone();
        next.idem = self.idem.clone();
        Ok(next)
    }

    // ---- facts the invariants judge against -----------------------------------------------------------------------

    /// Every lease grant, in grant order.
    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    /// Every step a commit moved to `done`.
    pub fn done_records(&self) -> &[DoneRecord] {
        &self.done
    }

    /// The caps each card carried, one entry per change, oldest first.
    pub fn caps_history(&self) -> &BTreeMap<String, Vec<Caps>> {
        &self.caps_history
    }

    fn note_caps(&mut self, card_id: &str) {
        let Some(caps) = self.doc(&card::KIND, card_id).map(|d| Caps::of(&d.doc)) else {
            return;
        };
        let history = self.caps_history.entry(card_id.to_string()).or_default();
        if history.last() != Some(&caps) {
            history.push(caps);
        }
    }

    /// Records a usage report a provider produced. A label is produced once; a second report under the same label
    /// is refused, because a provider that reused a label would make double counting undetectable.
    pub fn record_usage(&mut self, label: &str, usage: Usage) -> Result<(), String> {
        if self.usage.contains_key(label) {
            return Err(format!("usage label {label} was produced twice"));
        }
        self.usage.insert(label.to_string(), usage);
        Ok(())
    }

    /// Every usage report providers produced, by label.
    pub fn usage(&self) -> &BTreeMap<String, Usage> {
        &self.usage
    }

    /// The head the forge really has for a target.
    pub fn forge_head(&self, target: &str) -> Option<&str> {
        self.forge.get(target).map(String::as_str)
    }

    /// Moves a target's head on the forge (a push, or someone else's) and commits the observation the controller's
    /// read-back probe would bring back. When the observation cannot be committed (a full disk) it stays pending and
    /// is committed before the next decision, as a probe answer that is retried: a decider never judges a proof
    /// against an observation older than the forge's last move.
    pub fn set_forge_head(&mut self, target: &str, head: &str) -> Result<(), CommitError> {
        self.forge.insert(target.to_string(), head.to_string());
        self.pending_observations.insert(target.to_string(), head.to_string());
        self.flush_observations()
    }

    /// Commits the forge observations still pending; they stay pending while commits are refused.
    pub fn flush_observations(&mut self) -> Result<(), CommitError> {
        if self.pending_observations.is_empty() {
            return Ok(());
        }
        let events = self
            .pending_observations
            .iter()
            .map(|(target, head)| {
                let mut set = Map::new();
                set.insert("id".into(), json!(target));
                set.insert("head".into(), json!(head));
                fields_set(TARGET_KIND, target, set, Vec::new())
            })
            .collect();
        self.commit_events(events)?;
        self.pending_observations.clear();
        Ok(())
    }

    /// Whether a forge move has not reached the controller yet.
    pub fn observations_pending(&self) -> bool {
        !self.pending_observations.is_empty()
    }
}

#[cfg(test)]
impl World {
    /// Replaces the last event's payload without resealing it, as a corrupted row would look.
    pub(crate) fn tamper_last_payload(&mut self, payload: Value) {
        if let Some(last) = self.log.last_mut() {
            last.payload = payload;
        }
    }

    /// Changes a live document without an event, as a projection bug would.
    pub(crate) fn tamper_live_doc(&mut self, kind: &EntityKind, id: &str, doc: Value) {
        if let Some(&i) = self.at.get(&key_of(kind, id)) {
            self.docs[i].doc = doc;
        }
    }
}

impl View for World {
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
        self.doc(&settings::KIND, key)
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
        self.doc(&kind, id).map(|d| d.doc.clone())
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<EntityDoc> {
        let Some(name) = self.specs.iter().find(|s| s.name == index).map(|s| s.name) else {
            return Vec::new();
        };
        self.index
            .get(name)
            .and_then(|keys| keys.get(args))
            .map(|positions| positions.iter().map(|&i| self.docs[i].clone()).collect())
            .unwrap_or_default()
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
        self.specs.iter().find(|s| s.name == name).cloned()
    }
}

// ---- deciders and lenses ------------------------------------------------------------------------------------------

/// What turns a submission into a decision. The simulator runs whatever it is given; the deciders themselves are
/// pure and never see the world's hidden facts.
pub trait Decider {
    /// Decides one submission.
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection>;
    /// What the deciders react with after events were applied.
    fn react(
        &mut self,
        view: &dyn View,
        applied: &[Envelope],
        now: TsUs,
        flags: &Flags,
        config: &Config,
    ) -> Vec<Submission> {
        let _ = (view, applied, now, flags, config);
        Vec::new()
    }
}

/// The real domain engine: `kordlet_domain::decide` and `kordlet_domain::react`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Engine;

impl Decider for Engine {
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
        kordlet_domain::decide(ctx, sub)
    }
    fn react(
        &mut self,
        view: &dyn View,
        applied: &[Envelope],
        now: TsUs,
        flags: &Flags,
        config: &Config,
    ) -> Vec<Submission> {
        kordlet_domain::react(view, applied, now, flags, config)
    }
}

/// A lens over the view the decider reads. Bugs are planted through a lens inside the simulator (a view that hides
/// a lease row, say), never through a switch in a frozen domain file.
pub trait Lens {
    /// Wraps the world's view for one decision.
    fn wrap<'w>(&self, base: &'w dyn View) -> Box<dyn View + 'w>;
}

/// The prompts the simulator hands deciders: the key's name, no kit.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPrompts;

impl Prompts for NoPrompts {
    fn render(&self, key: PromptKey, _vars: &PromptVars) -> Rendered {
        Rendered {
            text: key.name().to_string(),
            kit_hash: "sim".into(),
        }
    }
    fn data(&self, _path: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _prefix: &str) -> Vec<&str> {
        Vec::new()
    }
}

// ---- scripts ------------------------------------------------------------------------------------------------------

/// One step of a script.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Commits events as the world (setup).
    Seed(Vec<NewEvent>),
    /// Sets a target's forge head and commits the observation.
    Target { target: String, head: String },
    /// A submission through the decider.
    Submit(Submission),
    /// Scripted worker `n` makes one contact.
    Poll(usize),
    /// One pass of the controller's clock thread.
    Tick,
    /// Awake time passes.
    Advance(u64),
    /// A fault.
    Fault(Fault),
    /// `steps` actions chosen by the seed.
    Random { steps: usize },
    /// Runs every invariant, the expensive ones too.
    Check,
}

/// A named list of actions.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Script {
    pub name: String,
    pub actions: Vec<Action>,
}

/// The shape of a seeded flow: one project, cards with one running run each, queued steps, and a forge target.
#[derive(Debug, Clone, PartialEq)]
pub struct Flow {
    pub cards: usize,
    pub steps_per_card: usize,
    pub max_attempts: i64,
    /// The spend cap of each card in micro-USD.
    pub spend_cap_micro_usd: u64,
    /// The active-time cap of each card in microseconds.
    pub active_cap_us: u64,
}

impl Default for Flow {
    fn default() -> Flow {
        Flow {
            cards: 1,
            steps_per_card: 2,
            max_attempts: 3,
            spend_cap_micro_usd: 50_000_000,
            active_cap_us: 3_600_000_000,
        }
    }
}

/// The forge target every seeded flow pushes to.
pub const FLOW_TARGET: &str = "acme/demo:main";

fn obj(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

impl Flow {
    /// The setup actions: the forge target, then the documents as field changes of the world.
    pub fn setup(&self) -> Vec<Action> {
        let created = rfc3339(DEFAULT_START);
        let mut events = vec![fields_set(
            project::KIND,
            "demo",
            obj(json!({"id": "demo", "name": "demo", "repo": "acme/demo"})),
            Vec::new(),
        )];
        for c in 1..=self.cards {
            let card_id = format!("card-{c}");
            let run_id = format!("run-{c}");
            events.push(fields_set(
                card::KIND,
                &card_id,
                obj(json!({
                    "id": card_id, "project": "demo", "title": format!("Card {c}"), "lane": "in_progress",
                    "run_id": run_id, "revision": 0, "created_at": created, "updated_at": created,
                    invariant::BUDGET: {
                        invariant::SPEND_CAP: self.spend_cap_micro_usd,
                        invariant::ACTIVE_CAP: self.active_cap_us,
                    },
                })),
                Vec::new(),
            ));
            events.push(fields_set(
                run::KIND,
                &run_id,
                obj(
                    json!({"id": run_id, "project": "demo", "status": "running", "card_id": card_id,
                    "created_at": created, "updated_at": created}),
                ),
                Vec::new(),
            ));
            for s in 1..=self.steps_per_card {
                let step_id = format!("job-{c}-{s}");
                events.push(fields_set(
                    step::KIND,
                    &step_id,
                    obj(json!({
                        "id": step_id, "run_id": run_id, "project": "demo", "stage": "implement",
                        "title": "Implement", "prompt": "", "status": "queued", "attempt": 0,
                        "max_attempts": self.max_attempts, "worker_id": null, "lease_token": null,
                        "lease_until": null, "result": {}, "created_at": created,
                        "card_id": card_id, "target": FLOW_TARGET,
                    })),
                    Vec::new(),
                ));
            }
        }
        vec![
            Action::Target {
                target: FLOW_TARGET.to_string(),
                head: "0".repeat(40),
            },
            Action::Seed(events),
        ]
    }
}

impl Script {
    /// An empty script.
    pub fn new(name: &str) -> Script {
        Script {
            name: name.to_string(),
            actions: Vec::new(),
        }
    }

    /// Appends actions.
    pub fn then(mut self, actions: impl IntoIterator<Item = Action>) -> Script {
        self.actions.extend(actions);
        self
    }

    /// A seeded flow followed by `steps` random actions and a full check.
    pub fn random(name: &str, flow: &Flow, steps: usize) -> Script {
        Script::new(name)
            .then(flow.setup())
            .then([Action::Random { steps }, Action::Check])
    }
}

// ---- the driver ---------------------------------------------------------------------------------------------------

/// Which decider a new simulation uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deciders {
    /// `kordlet_domain::decide`. Until the domain packages fill their seams it reaches `todo!()`.
    Engine,
    /// The stubbed protocol of [`StubProtocol`]: claim, heartbeat with metered usage, completion with proof, expiry.
    Stub,
}

/// How a simulation is set up.
#[derive(Debug, Clone)]
pub struct SimConfig {
    /// Scripted workers, each with its own provider.
    pub workers: usize,
    /// The provider each worker uses.
    pub provider: ProviderProfile,
    /// Chance that a random action is a fault, per mille.
    pub fault_per_mille: u32,
    /// The longest a random `Advance` moves the clock, in microseconds.
    pub max_advance_us: u64,
    /// The decider a new simulation uses.
    pub deciders: Deciders,
    /// The configuration the deciders read.
    pub domain: Config,
    /// The flags the deciders read.
    pub flags: Flags,
    /// The wall-clock start.
    pub start: TsUs,
    /// How many rounds of reactions one commit may cause before the simulation calls it a loop.
    pub max_reaction_rounds: usize,
}

impl Default for SimConfig {
    fn default() -> SimConfig {
        SimConfig {
            workers: 2,
            provider: ProviderProfile::default(),
            fault_per_mille: 80,
            max_advance_us: 20_000_000,
            deciders: Deciders::Stub,
            domain: Config::default(),
            flags: Flags::none(),
            start: DEFAULT_START,
            max_reaction_rounds: 8,
        }
    }
}

/// Why a submission did not produce a reply.
#[derive(Debug, Clone, PartialEq)]
pub enum SubmitError {
    /// The decider refused it.
    Rejected(Rejection),
    /// The controller could not commit (disk full, malformed decision).
    Unavailable(String),
}

/// What a script run did.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub seed: u64,
    pub script: String,
    pub actions: usize,
    pub submissions: usize,
    pub rejections: usize,
    pub commits: usize,
    pub events: usize,
    pub faults: Vec<Fault>,
    /// Steps that ended `done`.
    pub done_steps: usize,
    /// Runs that ended `completed`.
    pub completed_runs: usize,
    /// The first invariant that failed, if any; the run stops there.
    pub violation: Option<Violation>,
    /// The chain hash of the last event: equal seeds give equal digests.
    pub digest: String,
}

/// A deterministic simulation.
pub struct Sim {
    seed: u64,
    config: SimConfig,
    world: World,
    schedule: SimRng,
    entropy: SimRng,
    decider: Box<dyn Decider>,
    lens: Option<Box<dyn Lens>>,
    invariants: Vec<Box<dyn Invariant>>,
    workers: Vec<ScriptedWorker>,
    providers: Vec<ScriptedProvider>,
    lose_next_answer: bool,
    stats: Stats,
}

#[derive(Debug, Clone, Default)]
struct Stats {
    actions: usize,
    submissions: usize,
    rejections: usize,
    commits: usize,
    faults: Vec<Fault>,
}

impl Sim {
    /// A simulation for one seed.
    pub fn new(seed: u64, config: SimConfig) -> Sim {
        let mut root = SimRng::new(seed);
        let clock = SimClock::new(config.start);
        let world = World::new(clock, config.domain.clone(), config.flags.clone());
        let workers = (0..config.workers)
            .map(|i| ScriptedWorker::new(&format!("worker-{}", i + 1)))
            .collect();
        let providers = (0..config.workers)
            .map(|i| {
                ScriptedProvider::new(
                    &format!("provider-{}", i + 1),
                    config.provider.clone(),
                    root.fork("provider"),
                )
            })
            .collect();
        let decider: Box<dyn Decider> = match config.deciders {
            Deciders::Engine => Box::new(Engine),
            Deciders::Stub => Box::new(StubProtocol),
        };
        Sim {
            seed,
            schedule: root.fork("schedule"),
            entropy: root.fork("entropy"),
            config,
            world,
            decider,
            lens: None,
            invariants: invariant::builtins(),
            workers,
            providers,
            lose_next_answer: false,
            stats: Stats::default(),
        }
    }

    /// Replaces the decider.
    pub fn with_decider(mut self, decider: Box<dyn Decider>) -> Sim {
        self.decider = decider;
        self
    }

    /// Puts a lens between the world and the decider.
    pub fn with_lens(mut self, lens: Box<dyn Lens>) -> Sim {
        self.lens = Some(lens);
        self
    }

    /// Adds an invariant to the built-in ones.
    pub fn with_invariant(mut self, invariant: Box<dyn Invariant>) -> Sim {
        self.invariants.push(invariant);
        self
    }

    /// The seed.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The world.
    pub fn world(&self) -> &World {
        &self.world
    }

    /// The world, for scripts and seeds that set up facts directly.
    pub fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// The scripted workers.
    pub fn workers(&self) -> &[ScriptedWorker] {
        &self.workers
    }

    /// The scripted providers, one per worker.
    pub fn providers(&self) -> &[ScriptedProvider] {
        &self.providers
    }

    /// Runs a script to its end or to the first violation.
    pub fn run(&mut self, script: &Script) -> Outcome {
        let mut violation = None;
        'actions: for action in &script.actions {
            let random = match action {
                Action::Random { steps } => *steps,
                _ => 0,
            };
            let chosen: Vec<Action> = if random > 0 {
                (0..random).map(|_| self.random_action()).collect()
            } else {
                vec![action.clone()]
            };
            for one in chosen {
                let full = matches!(one, Action::Check | Action::Fault(Fault::RestartController));
                if let Err(v) = self.step(one) {
                    violation = Some(v);
                    break 'actions;
                }
                if let Err(v) = self.check(full) {
                    violation = Some(v);
                    break 'actions;
                }
            }
        }
        if violation.is_none() {
            violation = self.check(true).err();
        }
        self.outcome(&script.name, violation)
    }

    fn outcome(&self, script: &str, violation: Option<Violation>) -> Outcome {
        let done_steps = self
            .world
            .docs_of(&step::KIND)
            .filter(|d| d.status.as_deref() == Some("done"))
            .count();
        let completed_runs = self
            .world
            .docs_of(&run::KIND)
            .filter(|d| d.status.as_deref() == Some("completed"))
            .count();
        Outcome {
            seed: self.seed,
            script: script.to_string(),
            actions: self.stats.actions,
            submissions: self.stats.submissions,
            rejections: self.stats.rejections,
            commits: self.stats.commits,
            events: self.world.log().len(),
            faults: self.stats.faults.clone(),
            done_steps,
            completed_runs,
            violation,
            digest: self.world.head_hash(),
        }
    }

    /// Runs the invariants: the cheap ones, or all of them.
    pub fn check(&self, full: bool) -> Result<(), Violation> {
        for invariant in self.invariants.iter().filter(|i| full || i.every_step()) {
            invariant.check(&self.world)?;
        }
        Ok(())
    }

    fn world_violation(&self, what: &str, detail: String) -> Violation {
        Violation {
            invariant: "world",
            detail: format!("{what}: {detail}"),
            at: self.world.now(),
            seq: self.world.log().last().map_or(0, |e| e.seq),
        }
    }

    /// Performs one action. An error is a violation of the world's own rules (a seed that does not commit).
    pub fn step(&mut self, action: Action) -> Result<(), Violation> {
        self.stats.actions += 1;
        match action {
            Action::Seed(events) => {
                self.world
                    .commit_events(events)
                    .map_err(|e| self.world_violation("seed", format!("{e:?}")))?;
            }
            Action::Target { target, head } => {
                self.world
                    .set_forge_head(&target, &head)
                    .map_err(|e| self.world_violation("target", format!("{e:?}")))?;
            }
            Action::Submit(sub) => {
                let _ = self.submit(sub);
            }
            Action::Poll(n) => self.poll(n),
            Action::Tick => {
                let tick = Submission::new(
                    kordlet_domain::Command::System(kordlet_domain::command::system::Cmd::Tick),
                    kordlet_domain::engine::Actor::system(),
                );
                let _ = self.submit(tick);
            }
            Action::Advance(us) => self.world.clock().advance(us),
            Action::Fault(fault) => {
                self.stats.faults.push(fault.clone());
                fault.inject(self)?;
            }
            Action::Random { steps } => {
                for _ in 0..steps {
                    let action = self.random_action();
                    self.step(action)?;
                }
            }
            Action::Check => {}
        }
        Ok(())
    }

    fn random_action(&mut self) -> Action {
        if self.schedule.chance(self.config.fault_per_mille) {
            let mut rng = self.schedule.fork("fault");
            return Action::Fault(Fault::random(&mut rng, self.workers.len(), self.providers.len()));
        }
        match self.schedule.below(100) {
            0..=54 => match self.schedule.index(self.workers.len()) {
                Some(n) => Action::Poll(n),
                None => Action::Tick,
            },
            55..=69 => Action::Tick,
            _ => Action::Advance(self.schedule.between(100_000, self.config.max_advance_us.max(100_000))),
        }
    }

    /// Hands a submission to the decider and commits the decision, then the reactions it causes.
    pub fn submit(&mut self, sub: Submission) -> Result<Reply, SubmitError> {
        self.stats.submissions += 1;
        // A probe answer that could not be recorded yet is recorded before anything is decided on it.
        if self.world.flush_observations().is_err() {
            return Err(SubmitError::Unavailable("forge observation pending".into()));
        }
        let now = self.world.now();
        let actor = sub.actor.id.clone();
        let decided = {
            let wrapped;
            let view: &dyn View = match &self.lens {
                Some(lens) => {
                    wrapped = lens.wrap(&self.world);
                    &*wrapped
                }
                None => &self.world,
            };
            let mut ctx = Ctx {
                view,
                now,
                config: &self.world.config,
                flags: &self.world.flags,
                prompts: &NoPrompts,
                entropy: &mut self.entropy,
            };
            self.decider.decide(&mut ctx, sub)
        };
        let mut decision = match decided {
            Ok(decision) => decision,
            Err(rejection) => {
                self.stats.rejections += 1;
                return Err(SubmitError::Rejected(rejection));
            }
        };
        // As the engine does: events with no actor get the submitter's.
        for event in decision.events.iter_mut().filter(|e| e.actor.is_empty()) {
            event.actor = actor.clone();
        }
        let applied = self
            .world
            .commit(&decision)
            .map_err(|e| SubmitError::Unavailable(format!("{e:?}")))?;
        self.stats.commits += 1;
        self.react(applied);
        match decision.reply {
            Reply::RejectedAfterCommit(rejection) => Err(SubmitError::Rejected(rejection)),
            reply => Ok(reply),
        }
    }

    fn react(&mut self, mut applied: Vec<Envelope>) {
        for _ in 0..self.config.max_reaction_rounds {
            if applied.is_empty() {
                return;
            }
            let now = self.world.now();
            let subs = self
                .decider
                .react(&self.world, &applied, now, &self.world.flags, &self.world.config);
            applied = Vec::new();
            for sub in subs {
                let before = self.world.log().len();
                let _ = self.submit_without_reactions(sub);
                applied.extend(self.world.log()[before..].iter().cloned());
            }
        }
    }

    fn submit_without_reactions(&mut self, sub: Submission) -> Result<Reply, SubmitError> {
        let rounds = std::mem::replace(&mut self.config.max_reaction_rounds, 0);
        let result = self.submit(sub);
        self.config.max_reaction_rounds = rounds;
        result
    }

    fn poll(&mut self, n: usize) {
        let Some(worker) = self.workers.get_mut(n) else {
            return;
        };
        let now = self.world.clock().now();
        let provider = &mut self.providers[n];
        let Some(request) = worker.next_request(now, provider, &mut self.world) else {
            return;
        };
        let result = self.submit(request);
        let lost = std::mem::take(&mut self.lose_next_answer);
        let worker = &mut self.workers[n];
        if lost {
            worker.on_lost();
        } else {
            worker.on_reply(result);
        }
    }

    // ---- what faults reach --------------------------------------------------------------------------------------

    /// The scripted worker `n`, for faults.
    pub(crate) fn worker_mut(&mut self, n: usize) -> Option<&mut ScriptedWorker> {
        self.workers.get_mut(n)
    }

    /// The scripted provider `n`, for faults.
    pub(crate) fn provider_mut(&mut self, n: usize) -> Option<&mut ScriptedProvider> {
        self.providers.get_mut(n)
    }

    /// Loses the answer to the next request after it commits.
    pub(crate) fn lose_next_answer(&mut self) {
        self.lose_next_answer = true;
    }

    /// A fresh random head from the schedule.
    pub(crate) fn random_head(&mut self) -> String {
        self.schedule.hex(20)
    }

    /// Restarts the controller: rebuild, a new epoch, and the start command through the decider.
    /// Authority moves to another controller ([`World::handed_over`]), which then starts as a restarted one does.
    pub fn hand_over(&mut self) -> Result<(), Violation> {
        let last_alive = self.world.log().last().map(|e| e.ts);
        let next = self
            .world
            .handed_over()
            .map_err(|e| self.world_violation("handover", e))?;
        self.world = next;
        let started = Submission::new(
            kordlet_domain::Command::System(kordlet_domain::command::system::Cmd::Started { last_alive }),
            kordlet_domain::engine::Actor::system(),
        );
        let _ = self.submit(started);
        Ok(())
    }

    pub(crate) fn restart_controller(&mut self) -> Result<(), Violation> {
        let last_alive = self.world.log().last().map(|e| e.ts);
        self.world.restart().map_err(|e| self.world_violation("restart", e))?;
        let started = Submission::new(
            kordlet_domain::Command::System(kordlet_domain::command::system::Cmd::Started { last_alive }),
            kordlet_domain::engine::Actor::system(),
        );
        let _ = self.submit(started);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kordlet_domain::entities::step::KIND as STEP;
    use kordlet_types::LeaseState;

    use super::*;

    fn world() -> World {
        World::new(SimClock::new(DEFAULT_START), Config::default(), Flags::none())
    }

    fn put(kind: EntityKind, id: &str, value: Value) -> NewEvent {
        fields_set(kind, id, obj(value), Vec::new())
    }

    #[test]
    fn commits_fold_documents_and_chain_the_log() {
        let mut w = world();
        let envs = w
            .commit_events(vec![
                put(
                    STEP,
                    "job-1",
                    json!({"id": "job-1", "run_id": "run-1", "status": "queued"}),
                ),
                put(
                    STEP,
                    "job-2",
                    json!({"id": "job-2", "run_id": "run-1", "status": "running"}),
                ),
                put(STEP, "job-1", json!({"status": "running"})),
            ])
            .unwrap();
        assert_eq!(envs.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(envs[2].stream_rev, 2, "job-1's stream has two events");
        assert_eq!(envs[1].prev_hash, envs[0].hash);
        assert!(envs.iter().all(Envelope::hash_ok));
        assert_eq!(w.doc(&STEP, "job-1").unwrap().rev, 2);
        assert_eq!(w.doc(&STEP, "job-1").unwrap().status.as_deref(), Some("running"));
        let running: Vec<_> = w.running_steps().into_iter().map(|s| s.to_v1()["id"].clone()).collect();
        assert_eq!(
            running,
            [json!("job-1"), json!("job-2")],
            "insertion order, as v1's table order"
        );
        assert_eq!(w.ordinal(&STEP, "job-2"), Some(1));
        assert_eq!(w.steps_of_run("run-1").len(), 2);
        assert_eq!(w.rebuild().unwrap(), w.docs());
    }

    #[test]
    fn query_serves_declared_indexes_and_follows_changes() {
        let mut w = world();
        w.commit_events(vec![
            put(STEP, "job-1", json!({"id": "job-1", "status": "queued"})),
            put(STEP, "job-2", json!({"id": "job-2", "status": "running"})),
            put(STEP, "job-3", json!({"id": "job-3", "status": "queued"})),
        ])
        .unwrap();
        let ids = |docs: Vec<EntityDoc>| docs.into_iter().map(|d| d.id).collect::<Vec<_>>();
        assert_eq!(
            ids(w.query("step_status", &[IndexArg::from("queued")])),
            ["job-1", "job-3"]
        );
        w.commit_events(vec![put(STEP, "job-1", json!({"status": "done"}))])
            .unwrap();
        assert_eq!(ids(w.query("step_status", &[IndexArg::from("queued")])), ["job-3"]);
        assert_eq!(ids(w.query("step_status", &[IndexArg::from("done")])), ["job-1"]);
        assert!(w.query("no_such_index", &[]).is_empty());
        // A family added later declares its own index and is served without any change here.
        fn by_colour(doc: &Value) -> Vec<IndexArg> {
            doc.get("colour")
                .and_then(Value::as_str)
                .map(|s| vec![IndexArg::from(s)])
                .unwrap_or_default()
        }
        let gadget = EntityKind::new("gadget");
        w.commit_events(vec![put(gadget.clone(), "g-1", json!({"colour": "red"}))])
            .unwrap();
        w.add_index(IndexSpec {
            name: "gadget_colour",
            kind: gadget,
            columns: &["colour"],
            extract: by_colour,
        });
        assert_eq!(ids(w.query("gadget_colour", &[IndexArg::from("red")])), ["g-1"]);
        assert!(w.index_spec("gadget_colour").is_some());
    }

    #[test]
    fn query_agrees_with_a_scan_over_every_declared_index() {
        let mut w = world();
        let mut sim = Sim::new(5, SimConfig::default());
        sim.run(&Script::random("scan", &Flow::default(), 40));
        for doc in sim.world().docs() {
            w.commit_events(vec![put(doc.kind.clone(), &doc.id, doc.doc.clone())])
                .unwrap();
        }
        for spec in declared_indexes() {
            let mut keys: Vec<Vec<IndexArg>> = w.docs_of(&spec.kind).filter_map(|d| spec.key(&d.doc)).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let scan: Vec<_> = w
                    .docs_of(&spec.kind)
                    .filter(|d| spec.key(&d.doc).as_deref() == Some(key.as_slice()))
                    .cloned()
                    .collect();
                assert_eq!(w.query(spec.name, &key), scan, "{}", spec.name);
            }
        }
    }

    #[test]
    fn lease_ops_track_rows_and_grants() {
        let mut w = world();
        w.commit_events(vec![put(
            STEP,
            "job-1",
            json!({"id": "job-1", "status": "running", "worker_id": "worker-1"}),
        )])
        .unwrap();
        let now = now_us(w.now());
        let lease = LeaseState {
            step: "job-1".into(),
            attempt: 1,
            token_hash: vec![1],
            lease_until_us: now + 10,
            last_beat_us: now,
        };
        let mut decision = Decision::empty();
        decision.leases.push(LeaseOp::Put(lease));
        w.commit(&decision).unwrap();
        assert_eq!(w.grants()[0].worker.as_deref(), Some("worker-1"));
        assert!(w.grants()[0].live_at(w.now()));
        let mut renew = Decision::empty();
        renew.leases.push(LeaseOp::Renew {
            step: "job-1".into(),
            attempt: 1,
            lease_until_us: now + 100,
            last_beat_us: now,
        });
        w.commit(&renew).unwrap();
        assert_eq!(w.leases["job-1"].lease_until_us, now + 100);
        assert_eq!(w.grants()[0].until_us, now + 100);
        w.clock().advance(50);
        assert!(w.grants()[0].live_at(w.now()));
        let mut drop = Decision::empty();
        drop.leases.push(LeaseOp::Drop {
            step: "job-1".into(),
            attempt: 1,
        });
        w.commit(&drop).unwrap();
        assert!(w.leases.is_empty());
        assert!(!w.grants()[0].live_at(w.now()));
    }

    #[test]
    fn a_forge_move_the_controller_could_not_record_is_recorded_before_the_next_decision() {
        // Found by the random schedules: a destination move during a full disk left the observation stale, and a
        // proof of the old head was accepted against it.
        let mut sim = Sim::new(1, SimConfig::default());
        sim.run(&Script::new("setup").then(Flow::default().setup()));
        let until = sim.world().now().add_us(1_000);
        sim.world_mut().fill_disk(until);
        assert_eq!(
            sim.world_mut().set_forge_head(FLOW_TARGET, "moved"),
            Err(CommitError::DiskFull)
        );
        assert_eq!(sim.world().forge_head(FLOW_TARGET), Some("moved"));
        assert!(sim.world().observations_pending());
        let tick = || {
            Submission::new(
                kordlet_domain::Command::System(kordlet_domain::command::system::Cmd::Tick),
                kordlet_domain::engine::Actor::system(),
            )
        };
        assert!(matches!(sim.submit(tick()), Err(SubmitError::Unavailable(_))));
        sim.world().clock().advance(1_000);
        assert!(sim.submit(tick()).is_ok());
        assert!(!sim.world().observations_pending());
        assert_eq!(
            sim.world().entity(TARGET_KIND, FLOW_TARGET).unwrap()["head"],
            json!("moved")
        );
    }

    #[test]
    fn a_full_disk_refuses_writes_and_applies_nothing() {
        let mut w = world();
        w.fill_disk(w.now().add_us(1_000));
        assert!(w.disk_full());
        let refused = w.commit_events(vec![put(STEP, "job-1", json!({"id": "job-1"}))]);
        assert_eq!(refused, Err(CommitError::DiskFull));
        assert!(w.log().is_empty() && w.docs().is_empty());
        assert_eq!(
            w.commit(&Decision::empty()),
            Ok(Vec::new()),
            "a decision that writes nothing still answers"
        );
        w.clock().advance(1_000);
        assert!(
            w.commit_events(vec![put(STEP, "job-1", json!({"id": "job-1"}))])
                .is_ok()
        );
    }

    #[test]
    fn malformed_events_are_refused_whole() {
        let mut w = world();
        let mut event = put(STEP, "job-1", json!({}));
        event.stream = String::new();
        assert!(matches!(w.commit_events(vec![event]), Err(CommitError::Invalid(_))));
        let event = put(STEP, "job-1", json!({}));
        assert!(matches!(
            w.commit(&Decision::events(vec![event])),
            Err(CommitError::Invalid(_))
        ));
        assert!(w.log().is_empty());
    }

    #[test]
    fn restart_rebuilds_from_the_log_and_keeps_stored_tables() {
        let mut w = world();
        w.commit_events(vec![put(STEP, "job-1", json!({"id": "job-1", "status": "queued"}))])
            .unwrap();
        w.seen.insert("worker-1".into(), TsUs(5));
        w.outbox.push_back(Outbound::Service {
            service: "push".into(),
            payload: json!({}),
        });
        let before = w.docs().to_vec();
        w.restart().unwrap();
        assert_eq!(w.docs(), before.as_slice());
        assert_eq!(w.epoch(), 2);
        assert!(w.outbox.is_empty());
        assert_eq!(w.worker_seen("worker-1"), Some(TsUs(5)));
        let envs = w
            .commit_events(vec![put(STEP, "job-1", json!({"status": "running"}))])
            .unwrap();
        assert_eq!(envs[0].epoch, 2);
    }

    #[test]
    fn done_transitions_record_the_proof_and_the_forge_head() {
        let mut w = world();
        w.set_forge_head("t", "abc").unwrap();
        assert_eq!(w.forge_head("t"), Some("abc"));
        assert_eq!(w.entity(TARGET_KIND, "t").unwrap()["head"], json!("abc"));
        w.commit_events(vec![put(
            STEP,
            "job-1",
            json!({"id": "job-1", "status": "done", "result": {"proof": {"target": "t", "head": "abc"}}}),
        )])
        .unwrap();
        let record = &w.done_records()[0];
        assert_eq!(record.proof_head.as_deref(), Some("abc"));
        assert_eq!(record.forge_head.as_deref(), Some("abc"));
        // Staying done records nothing more.
        w.commit_events(vec![put(STEP, "job-1", json!({"note": 1}))]).unwrap();
        assert_eq!(w.done_records().len(), 1);
    }

    #[test]
    fn usage_labels_are_produced_once() {
        let mut w = world();
        let usage = Usage {
            card: "card-1".into(),
            spend_micro_usd: 1,
            active_us: 2,
        };
        assert!(w.record_usage("a", usage.clone()).is_ok());
        assert!(w.record_usage("a", usage).is_err());
        assert_eq!(w.usage().len(), 1);
    }

    #[test]
    fn timers_volatile_and_receipts_land_with_the_decision() {
        let mut w = world();
        let mut d = Decision::empty();
        d.timers.push(TimerOp::Set {
            id: "t-1".into(),
            due: TsUs(9),
            stream: "system".into(),
            kind: "lease.expiry".into(),
            payload: json!({}),
        });
        d.volatile.push(kordlet_domain::engine::VolatileOp {
            kind: card::KIND,
            id: "card-1".into(),
            key: "checked".into(),
            value: Some(json!(1)),
        });
        d.idem = Some(kordlet_domain::engine::IdemRecord {
            scope: "submit".into(),
            key: "k".into(),
            receipt: IdemReceipt {
                digest: vec![1],
                response: "{}".into(),
                expires: None,
            },
        });
        w.commit(&d).unwrap();
        assert_eq!(w.timers["t-1"].due, TsUs(9));
        assert_eq!(w.volatile(card::KIND, "card-1", "checked"), Some(json!(1)));
        assert!(w.idem("submit", "k").is_some());
        let mut cancel = Decision::empty();
        cancel.timers.push(TimerOp::Cancel { id: "t-1".into() });
        cancel.volatile.push(kordlet_domain::engine::VolatileOp {
            kind: card::KIND,
            id: "card-1".into(),
            key: "checked".into(),
            value: None,
        });
        w.commit(&cancel).unwrap();
        assert!(w.timers.is_empty());
        assert_eq!(w.volatile(card::KIND, "card-1", "checked"), None);
    }

    #[test]
    fn the_flow_seed_parses_as_typed_documents() {
        let mut sim = Sim::new(1, SimConfig::default());
        let outcome = sim.run(&Script::new("setup").then(Flow::default().setup()));
        assert_eq!(outcome.violation, None);
        let w = sim.world();
        assert_eq!(w.queued_steps().len(), 2);
        assert_eq!(w.nonterminal_runs().len(), 1);
        assert!(w.card("card-1").is_some());
        assert!(w.project("demo").is_some());
        assert_eq!(w.caps_history()["card-1"].len(), 1);
    }
}
