//! The v1 `events` table, and the journal operations every import module produces.
//!
//! v1 events are appended one by one with their v1 time (`created_at`), so the journal's `v1_cursor` is the v1
//! `events.id` as long as every v1 event is journaled in order: v1 never deletes events and its ids come from
//! `AUTOINCREMENT`. A kind this binary does not know is kept verbatim as a passthrough row instead, and every id whose
//! cursor differs is reported.
//!
//! Known gap: the plan wraps an unknown kind as a v1-visible `v1.event` with the payload verbatim. `kordlet-types`
//! has no v1-visible event for an arbitrary kind (`Event::Opaque` is not v1-visible) and the journal assigns
//! `v1_cursor` as the highest plus one, so an unknown-kind row in the middle of the history shifts the cursor of
//! every later event; it is reported in `cursor_mismatches` and needs a v1-visible generic event or a cursor
//! override on append before the flip.
//!
//! `worker.registered` rows are counted into liveness buckets and kept in compressed blobs (`import::nodes`), and, unlike the plan's
//! "not journaled", also journaled as v1 events: skipping them would leave gaps in `v1_cursor` that the journal
//! cannot represent. `created_at` is re-rendered from the event time the way Python's
//! `datetime.isoformat()` writes it; a value that does not round-trip that way is kept in the setting
//! [`CREATED_AT_KEY`].
//!
//! The redaction patterns (`kordlet_secrets::redact`, by layer) and the canary marker scan run over every string of
//! every copied event and every journaled document change ([`record_doc_hits`]); a hit is reported by journal
//! sequence, v1 id and rule, never by text.

use std::collections::BTreeSet;

use kordlet_domain::view::{stream_of, v1_event};
use kordlet_journal::Journal;
use kordlet_journal::ReadPool;
use kordlet_types::events::fields::FieldsSet;
use kordlet_types::events::v1::V1Kind;
use kordlet_types::{EntityDoc, EntityKind, Envelope, Event, LeaseState, NewEvent, TsUs, parse_rfc3339};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::manifest::{CURSOR_KEY, ImportError, TableInfo, V1Row, hash_form, read_rows};

/// The actor of everything the importer journals.
pub const ACTOR: &str = "system";
/// The cause of everything the importer journals.
pub const CAUSE: &str = "v1-import";
/// The setting with the `created_at` texts that Python's `isoformat()` of the event time does not reproduce.
pub const CREATED_AT_KEY: &str = "v1.import.created_at";
/// The setting with the redaction-pattern and canary hits of every copied event, counted per rule:
/// `{rule: count}`. It commits with the events it counts.
pub const REDACTION_HITS_KEY: &str = "v1.import.redaction_hits";

/// One journal operation of the importer.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// The document an entity must have: a field change is journaled for the keys that differ.
    Doc {
        kind: EntityKind,
        id: String,
        doc: Map<String, Value>,
    },
    /// An entity whose v1 row is gone: every key is unset.
    Clear { kind: EntityKind, id: String },
    /// A non-journaled value (`ARCHITECTURE.md` 3.4); `None` removes it.
    Volatile {
        kind: EntityKind,
        id: String,
        key: String,
        value: Option<Value>,
    },
    /// A worker's last contact.
    Seen { worker: String, at: TsUs },
    /// A live lease (hash only).
    Lease(LeaseState),
    /// The lease row of a step that is no longer running, if any.
    LeaseClear { step: String },
    /// A v1 event, appended at its v1 time.
    V1 { v1_id: i64, event: NewEvent, ts: TsUs },
    /// A journal setting (importer bookkeeping, not an event).
    Setting { key: String, value: Value },
}

/// What applying operations did.
#[derive(Debug, Default)]
pub struct Applied {
    /// Events appended.
    pub appended: usize,
    /// The appended envelopes.
    pub envelopes: Vec<Envelope>,
    /// v1 ids whose journal cursor differs from the id.
    pub cursor_mismatches: Vec<i64>,
}

/// Operations per writer job.
const OPS_PER_JOB: usize = 512;
/// Event rows per writer job: each row is one operation, and the cursor, `created_at` and bucket settings are
/// three more, so a chunk and the cursor that covers it always commit together whatever batch a caller reads.
const EVENT_ROWS_PER_JOB: usize = OPS_PER_JOB - 8;

/// Applies operations in order, in writer jobs of at most [`OPS_PER_JOB`] operations each. Field changes are folded
/// into the entity documents with the domain's `apply`, in the same transaction.
pub fn apply_ops(journal: &Journal, ops: Vec<Op>, now: TsUs) -> Result<Applied, ImportError> {
    let mut out = Applied::default();
    let mut ops = ops.into_iter().peekable();
    while ops.peek().is_some() {
        let chunk: Vec<Op> = ops.by_ref().take(OPS_PER_JOB).collect();
        let committed = journal.writer().submit(move |tx| {
            let mut mismatches = Vec::new();
            for op in chunk {
                apply_one(tx, op, now, &mut mismatches)?;
            }
            Ok(mismatches)
        });
        let committed = committed.wait()?;
        out.appended += committed.events.len();
        out.cursor_mismatches.extend(committed.value);
        out.envelopes.extend(committed.events);
    }
    Ok(out)
}

fn object(doc: &Value) -> Map<String, Value> {
    doc.as_object().cloned().unwrap_or_default()
}

/// The field change that turns `before` into `after`: changed and new keys set, missing keys unset.
pub fn delta(before: &Map<String, Value>, after: &Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let set = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let unset = before.keys().filter(|k| !after.contains_key(*k)).cloned().collect();
    (set, unset)
}

fn fields_event(kind: &EntityKind, id: &str, set: Map<String, Value>, unset: Vec<String>) -> NewEvent {
    NewEvent {
        stream: stream_of(kind, id),
        event: Event::Fields(FieldsSet {
            kind: kind.clone(),
            id: id.to_string(),
            set,
            unset,
        }),
        actor: ACTOR.to_string(),
        cause: Some(CAUSE.to_string()),
        corr: None,
    }
}

fn write_doc(
    tx: &mut kordlet_journal::Tx<'_>,
    kind: &EntityKind,
    id: &str,
    current: Option<EntityDoc>,
    set: Map<String, Value>,
    unset: Vec<String>,
    now: TsUs,
) -> Result<(), kordlet_journal::TxError> {
    let event = fields_event(kind, id, set, unset);
    let folded = event.event.clone();
    tx.append(vec![event], now)?;
    let mut doc = current.unwrap_or(EntityDoc {
        kind: kind.clone(),
        id: id.to_string(),
        rev: 0,
        status: None,
        doc: Value::Object(Map::new()),
    });
    kordlet_domain::apply(&mut doc, &folded);
    doc.rev += 1;
    tx.put_entity(&doc)
}

fn apply_one(
    tx: &mut kordlet_journal::Tx<'_>,
    op: Op,
    now: TsUs,
    mismatches: &mut Vec<i64>,
) -> Result<(), kordlet_journal::TxError> {
    match op {
        Op::Doc { kind, id, doc } => {
            let current = tx.entity(kind.clone(), &id)?;
            let before = current.as_ref().map(|d| object(&d.doc)).unwrap_or_default();
            let (set, unset) = delta(&before, &doc);
            if current.is_some() && set.is_empty() && unset.is_empty() {
                return Ok(());
            }
            write_doc(tx, &kind, &id, current, set, unset, now)?;
        }
        Op::Clear { kind, id } => {
            let Some(current) = tx.entity(kind.clone(), &id)? else {
                return Ok(());
            };
            let unset: Vec<String> = object(&current.doc).keys().cloned().collect();
            if unset.is_empty() {
                return Ok(());
            }
            write_doc(tx, &kind, &id, Some(current), Map::new(), unset, now)?;
        }
        Op::Volatile { kind, id, key, value } => {
            if tx.volatile(kind.clone(), &id, &key)? != value {
                tx.volatile_put(kind, &id, &key, value.as_ref())?;
            }
        }
        Op::Seen { worker, at } => {
            if tx.seen(&worker)?.map(|(t, _)| t) != Some(at) {
                tx.seen_put(&worker, at, "")?;
            }
        }
        Op::Lease(lease) => {
            if tx.lease(&lease.step)?.as_ref() != Some(&lease) {
                if let Some(old) = tx.lease(&lease.step)?
                    && old.attempt != lease.attempt
                {
                    tx.lease_drop(&old.step, old.attempt)?;
                }
                tx.lease_put(&lease)?;
            }
        }
        Op::LeaseClear { step } => {
            if let Some(old) = tx.lease(&step)? {
                tx.lease_drop(&step, old.attempt)?;
            }
        }
        Op::V1 { v1_id, event, ts } => {
            let envelopes = tx.append(vec![event], ts)?;
            if envelopes.first().and_then(|e| e.v1_cursor) != Some(v1_id) {
                mismatches.push(v1_id);
            }
        }
        Op::Setting { key, value } => {
            if tx.setting(&key)?.as_ref() != Some(&value) {
                tx.put_setting(&key, &value)?;
            }
        }
    }
    Ok(())
}

/// Python's `datetime.isoformat()` of a UTC time, as v1's `now()` writes it.
pub fn python_isoformat(ts: TsUs) -> String {
    let secs = ts.0.div_euclid(1_000_000);
    let micros = ts.0.rem_euclid(1_000_000);
    let base = jiff::Timestamp::from_second(secs)
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

/// The time of the newest v1 event, if the table exists and has one.
pub fn newest_time(conn: &Connection) -> Result<Option<TsUs>, ImportError> {
    let text: Option<String> = match conn
        .query_row("SELECT created_at FROM events ORDER BY id DESC LIMIT 1", [], |r| {
            r.get(0)
        })
        .optional()
    {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    Ok(text.as_deref().and_then(parse_rfc3339))
}

/// A redaction-pattern or canary hit in a copied event: where, and which rule; never the text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretHit {
    pub seq: i64,
    pub v1_id: Option<i64>,
    pub rule: String,
}

fn strings<'v>(value: &'v Value, out: &mut Vec<&'v str>) {
    match value {
        Value::String(s) => out.push(s),
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k);
                strings(v, out);
            }
        }
        _ => {}
    }
}

/// The rules that match anywhere in a value's strings: `worker_layer`, `feed_layer`, `provider_layer`, `canary`.
pub fn secret_rules(value: &Value) -> Vec<&'static str> {
    let mut texts = Vec::new();
    strings(value, &mut texts);
    let mut rules = Vec::new();
    let mut hit = |rule: &'static str| {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    };
    for text in texts {
        if matches!(
            kordlet_secrets::redact::worker_layer(text, &[]),
            std::borrow::Cow::Owned(_)
        ) {
            hit("worker_layer");
        }
        if matches!(kordlet_secrets::redact::feed_layer(text), std::borrow::Cow::Owned(_)) {
            hit("feed_layer");
        }
        if matches!(
            kordlet_secrets::redact::provider_layer(text),
            std::borrow::Cow::Owned(_)
        ) {
            hit("provider_layer");
        }
        if text.contains(kordlet_secrets::canary::MARKER_PREFIX) {
            hit("canary");
        }
    }
    rules
}

/// Scans the document changes of `applied` (envelopes without a v1 cursor: job results and prompts, messages, card
/// and draft text, settings, passthrough rows) with [`secret_rules`], adds the hits to the per-rule counts in
/// [`REDACTION_HITS_KEY`] and returns them by sequence number and rule. The counts are written in a commit of their
/// own right after the documents'.
pub fn record_doc_hits(journal: &Journal, applied: &Applied, now: TsUs) -> Result<Vec<SecretHit>, ImportError> {
    let mut hits = Vec::new();
    for env in applied.envelopes.iter().filter(|e| e.v1_cursor.is_none()) {
        for rule in secret_rules(&env.payload) {
            hits.push(SecretHit {
                seq: env.seq,
                v1_id: None,
                rule: rule.to_string(),
            });
        }
    }
    if hits.is_empty() {
        return Ok(hits);
    }
    let mut counts = journal
        .readers()
        .setting(REDACTION_HITS_KEY)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for hit in &hits {
        let count = counts.get(&hit.rule).and_then(Value::as_u64).unwrap_or(0) + 1;
        counts.insert(hit.rule.clone(), json!(count));
    }
    apply_ops(
        journal,
        vec![Op::Setting {
            key: REDACTION_HITS_KEY.to_string(),
            value: Value::Object(counts),
        }],
        now,
    )?;
    Ok(hits)
}

/// What copying v1 events did.
#[derive(Debug, Default)]
pub struct EventSync {
    pub v1_events: usize,
    pub appended: usize,
    pub secret_hits: Vec<SecretHit>,
    pub cursor_mismatches: Vec<i64>,
    /// The rows the copied events name (only for a copier made with [`EventCopier::naming`]), for callers that
    /// re-read them; the rows themselves are not kept.
    pub named: BTreeSet<(&'static str, &'static str, String)>,
    /// The highest v1 id copied.
    pub last_id: i64,
}

/// The stored cursor: the last v1 event id copied.
pub fn cursor(journal: &Journal) -> Result<i64, ImportError> {
    Ok(journal
        .readers()
        .setting(CURSOR_KEY)?
        .and_then(|v| v.as_i64())
        .unwrap_or(0))
}

/// The time of a v1 event and whether `created_at` round-trips through it.
fn event_time(created_at: Option<&str>, fallback: TsUs) -> (TsUs, bool) {
    match created_at.and_then(parse_rfc3339) {
        Some(ts) => (ts, created_at == Some(python_isoformat(ts).as_str())),
        None => (fallback, false),
    }
}

/// The operations of one v1 event row.
pub fn event_ops(row: &V1Row, last_ts: &mut TsUs, created: &mut Map<String, Value>) -> Vec<Op> {
    let id = row.key.get(0).and_then(Value::as_i64).unwrap_or(0);
    let kind = row.text("kind").unwrap_or_default();
    let run_id = row.text("run_id");
    let (ts, exact) = event_time(row.text("created_at"), *last_ts);
    let data = match row.columns.get("data") {
        Some(Value::Object(d)) => Some(d.clone()),
        _ => None,
    };
    let known = V1Kind::from_v1(kind).is_some();
    let run_ok = matches!(
        row.columns.get("run_id"),
        Some(Value::String(_)) | Some(Value::Null) | None
    );
    match (data, known && run_ok) {
        (Some(data), true) => {
            let Some(mut event) = v1_event(kind, data, run_id) else {
                return vec![crate::import::settings::passthrough_op(row, &hash_form(row))];
            };
            event.actor = ACTOR.to_string();
            event.cause = Some(CAUSE.to_string());
            *last_ts = ts;
            if !exact {
                created.insert(
                    id.to_string(),
                    row.columns.get("created_at").cloned().unwrap_or(Value::Null),
                );
            }
            vec![Op::V1 { v1_id: id, event, ts }]
        }
        // A kind this binary does not know, or a row whose data is not an object: kept verbatim.
        _ => vec![crate::import::settings::passthrough_op(row, &hash_form(row))],
    }
}

/// Copies v1 event rows into the journal batch by batch, carrying what the batches share.
pub struct EventCopier {
    created: Map<String, Value>,
    hits: Map<String, Value>,
    last_ts: TsUs,
    liveness: crate::import::nodes::Liveness,
    keep_named: bool,
    out: EventSync,
}

impl EventCopier {
    /// A copier that continues after the stored cursor.
    pub fn new(journal: &Journal) -> Result<Self, ImportError> {
        let after = cursor(journal)?;
        let read = journal.readers();
        let created = read
            .setting(CREATED_AT_KEY)?
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let hits = read
            .setting(REDACTION_HITS_KEY)?
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let last_ts = read
            .events_after_v1(after.saturating_sub(1), 1)?
            .first()
            .map_or(TsUs(0), |e| e.ts);
        Ok(EventCopier {
            created,
            hits,
            last_ts,
            liveness: crate::import::nodes::Liveness::load(journal)?,
            keep_named: false,
            out: EventSync {
                last_id: after,
                ..EventSync::default()
            },
        })
    }

    /// A copier that also collects the rows the copied events name (the tailer re-reads them).
    pub fn naming(journal: &Journal) -> Result<Self, ImportError> {
        let mut copier = EventCopier::new(journal)?;
        copier.keep_named = true;
        Ok(copier)
    }

    /// The last v1 id copied: read rows after it.
    pub fn after(&self) -> i64 {
        self.out.last_id
    }

    /// Copies one batch of rows (with their rowids, which are the v1 ids) in writer jobs of at most
    /// `EVENT_ROWS_PER_JOB` rows; each job also moves the stored cursor to its last row, so a crash between jobs
    /// never separates rows from the cursor that covers them.
    pub fn copy(&mut self, journal: &Journal, rows: Vec<(i64, V1Row)>) -> Result<(), ImportError> {
        let mut rows = rows;
        while !rows.is_empty() {
            let rest = rows.split_off(rows.len().min(EVENT_ROWS_PER_JOB));
            self.copy_chunk(journal, rows)?;
            rows = rest;
        }
        Ok(())
    }

    fn copy_chunk(&mut self, journal: &Journal, rows: Vec<(i64, V1Row)>) -> Result<(), ImportError> {
        let Some((last, _)) = rows.last() else {
            return Ok(());
        };
        let last = *last;
        let created_before = self.created.len();
        let mut ops = Vec::with_capacity(rows.len() + 4);
        // Rules per v1 event, in order; they are counted before the append so the counts commit with the events.
        let mut v1_rules: Vec<Vec<&'static str>> = Vec::new();
        let mut hits_changed = false;
        for (_, row) in &rows {
            self.liveness.observe(row);
            for op in event_ops(row, &mut self.last_ts, &mut self.created) {
                let rules = match &op {
                    Op::V1 { event, .. } => {
                        let rules = secret_rules(&event.event.payload());
                        v1_rules.push(rules.clone());
                        rules
                    }
                    Op::Doc { doc, .. } => secret_rules(&Value::Object(doc.clone())),
                    _ => Vec::new(),
                };
                for rule in rules {
                    let count = self.hits.get(rule).and_then(Value::as_u64).unwrap_or(0) + 1;
                    self.hits.insert(rule.to_string(), json!(count));
                    hits_changed = true;
                }
                ops.push(op);
            }
        }
        ops.push(Op::Setting {
            key: CURSOR_KEY.to_string(),
            value: json!(last),
        });
        if self.created.len() != created_before {
            ops.push(Op::Setting {
                key: CREATED_AT_KEY.to_string(),
                value: Value::Object(self.created.clone()),
            });
        }
        if hits_changed {
            ops.push(Op::Setting {
                key: REDACTION_HITS_KEY.to_string(),
                value: Value::Object(self.hits.clone()),
            });
        }
        ops.extend(self.liveness.bucket_ops());
        let applied = apply_ops(journal, ops, self.last_ts)?;
        let v1_envelopes = applied.envelopes.iter().filter(|e| e.v1_cursor.is_some());
        let mut pre = v1_rules.into_iter();
        for env in v1_envelopes {
            let rules = pre.next().unwrap_or_else(|| secret_rules(&env.payload));
            for rule in rules {
                self.out.secret_hits.push(SecretHit {
                    seq: env.seq,
                    v1_id: env.v1_cursor,
                    rule: rule.to_string(),
                });
            }
        }
        // Field changes of event rows kept verbatim (an unknown kind) are scanned as journaled.
        for env in applied.envelopes.iter().filter(|e| e.v1_cursor.is_none()) {
            for rule in secret_rules(&env.payload) {
                self.out.secret_hits.push(SecretHit {
                    seq: env.seq,
                    v1_id: None,
                    rule: rule.to_string(),
                });
            }
        }
        self.out.appended += applied.appended;
        self.out.cursor_mismatches.extend(applied.cursor_mismatches);
        self.out.v1_events += rows.len();
        if self.keep_named {
            let copied: Vec<V1Row> = rows.into_iter().map(|(_, r)| r).collect();
            self.out.named.extend(crate::manifest::named_rows(&copied));
        }
        self.out.last_id = last;
        Ok(())
    }

    /// Stores the pending raw `worker.registered` rows as one compressed blob once at least `min_rows` are pending
    /// (re-read from `events` on `conn`), and returns the totals.
    pub fn finish(
        mut self,
        journal: &Journal,
        conn: &Connection,
        events: &TableInfo,
        min_rows: u64,
    ) -> Result<EventSync, ImportError> {
        let ops = self.liveness.flush(conn, events, journal, min_rows)?;
        self.out.appended += apply_ops(journal, ops, self.last_ts)?.appended;
        Ok(self.out)
    }
}

/// Copies the v1 events after the stored cursor, `batch` rows per read.
pub fn sync_events(
    conn: &Connection,
    info: &TableInfo,
    journal: &Journal,
    batch: usize,
) -> Result<EventSync, ImportError> {
    let mut copier = EventCopier::new(journal)?;
    loop {
        let rows = read_rows(conn, info, copier.after(), batch.max(1))?;
        if rows.is_empty() {
            break;
        }
        copier.copy(journal, rows)?;
    }
    copier.finish(journal, conn, info, 1)
}

/// The v1 `events` rows the journal holds, rebuilt in hash form: `(key, form)`.
pub fn rows_from_journal(read: &ReadPool) -> Result<Vec<(Value, Value)>, ImportError> {
    let created: Map<String, Value> = read
        .setting(CREATED_AT_KEY)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut after = 0;
    loop {
        let batch = read.events_after_v1(after, 1000)?;
        let Some(last) = batch.last() else { break };
        after = last.v1_cursor.unwrap_or(after + 1);
        for env in batch {
            let Some(cursor) = env.v1_cursor else { continue };
            let created_at = created
                .get(&cursor.to_string())
                .cloned()
                .unwrap_or_else(|| Value::String(python_isoformat(env.ts)));
            let form = json!({
                "id": cursor,
                "run_id": env.payload.get("run_id").cloned().unwrap_or(Value::Null),
                "kind": env.kind,
                "data": env.payload.get("data").cloned().unwrap_or(Value::Null),
                "created_at": created_at,
            });
            out.push((json!([cursor]), form));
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

    #[test]
    fn isoformat_matches_python() {
        assert_eq!(
            python_isoformat(TsUs(1_767_225_600_000_000)),
            "2026-01-01T00:00:00+00:00"
        );
        assert_eq!(
            python_isoformat(TsUs(1_767_225_600_000_123)),
            "2026-01-01T00:00:00.000123+00:00"
        );
        let (ts, exact) = event_time(Some("2026-01-01T00:00:00.500000+00:00"), TsUs(0));
        assert_eq!(ts, TsUs(1_767_225_600_500_000));
        assert!(exact);
        let (_, exact) = event_time(Some("2026-01-01T00:00:00.500Z"), TsUs(0));
        assert!(!exact);
        assert_eq!(event_time(Some("garbage"), TsUs(7)), (TsUs(7), false));
    }

    #[test]
    fn deltas_set_changed_and_unset_missing() {
        let before = json!({"a": 1, "b": 2, "c": 3}).as_object().cloned().unwrap();
        let after = json!({"a": 1, "b": 5, "d": 4}).as_object().cloned().unwrap();
        let (set, unset) = delta(&before, &after);
        assert_eq!(Value::Object(set), json!({"b": 5, "d": 4}));
        assert_eq!(unset, vec!["c".to_string()]);
    }

    #[test]
    fn secret_rules_name_the_layer_not_the_text() {
        let token = ["sk", "-", "abcdefghijklmnopqrstuvwxyz0123"].concat();
        let rules = secret_rules(&json!({"data": {"note": format!("key {token}")}}));
        assert!(rules.contains(&"worker_layer"), "{rules:?}");
        assert!(rules.iter().all(|r| !r.contains(&token)));
        let marker = format!("{}0011", kordlet_secrets::canary::MARKER_PREFIX);
        assert_eq!(secret_rules(&json!([marker])), vec!["canary"]);
        assert!(secret_rules(&json!({"plain": "hello"})).is_empty());
    }

    #[test]
    fn unknown_kinds_and_odd_rows_are_kept_verbatim() {
        let row = |kind: &str, data: Value| V1Row {
            table: "events".into(),
            key: json!([3]),
            columns: serde_json::from_value(json!({
                "id": 3, "run_id": null, "kind": kind, "data": data, "created_at": "2026-01-01T00:00:00+00:00"
            }))
            .unwrap(),
            nonfinite: false,
        };
        let mut ts = TsUs(0);
        let mut created = Map::new();
        let ops = event_ops(&row("job.started", json!({"job_id": "j"})), &mut ts, &mut created);
        assert!(matches!(&ops[..], [Op::V1 { v1_id: 3, .. }]));
        assert_eq!(ts, TsUs(1_767_225_600_000_000));
        let ops = event_ops(&row("later.kind", json!({})), &mut ts, &mut created);
        assert!(matches!(&ops[..], [Op::Doc { .. }]));
        let ops = event_ops(&row("job.started", json!([1])), &mut ts, &mut created);
        assert!(matches!(&ops[..], [Op::Doc { .. }]));
        assert!(created.is_empty());
    }
}
