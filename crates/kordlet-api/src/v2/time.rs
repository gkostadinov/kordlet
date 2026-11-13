//! `GET /api/v2/time?card=|week=`: the time ledger folded from imported v1 events (`ARCHITECTURE.md` 4.13).
//!
//! `card=<id>` answers one card's spans, gapless from its creation to its end (or now), with totals per span kind that
//! sum to its wall-clock. `week=<2026-W07 | 2026-02-16 | current | last>` answers the same for every card that was
//! open during an ISO week (Monday to Monday, UTC), cut to the window, with totals per kind and per card.
//!
//! v1 has no `ready_at`, so the queue is measured from the card's creation (`queue_basis: "creation"`). Once the
//! controller journals spans (`TimeLedger`), a card's ledger is its spans from the first of them on and the queue
//! is measured from `ready_at` (`queue_basis: "ready_at"`). `GET /api/v2/time/objectives?week=` answers the weekly
//! objectives report (`kordlet_controller::objectives`), last week by default. The fold is
//! `kordlet_domain::ledger::LedgerIndex`; this module keeps one index per journal in memory and catches it up from the
//! journal's head on each request, so a request costs the events written since the last one. The index is derived
//! state: it is validated against the journal's hash chain and rebuilt when the journal was replaced.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::entities::card;
use kordlet_domain::ledger::{CardFacts, CardLedger, LedgerIndex, SpanKind};
use kordlet_journal::{Journal, JournalError};
use kordlet_types::{TsUs, rfc3339};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ask::{headline, require_owner, text, when};
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::AppState;

struct Cached {
    index: LedgerIndex,
    last_hash: Option<[u8; 32]>,
}

type Caches = Mutex<HashMap<PathBuf, Arc<Mutex<Cached>>>>;

fn caches() -> &'static Caches {
    static CACHES: OnceLock<Caches> = OnceLock::new();
    CACHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Runs `f` on the ledger index of `journal`, after catching it up to the journal's head. Blocks: call it on a
/// blocking thread.
pub fn with_index<R>(journal: &Journal, f: impl FnOnce(&LedgerIndex) -> R) -> Result<R, JournalError> {
    let entry = {
        let mut all = lock(caches());
        all.entry(journal.dir().to_path_buf())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Cached {
                    index: LedgerIndex::new(),
                    last_hash: None,
                }))
            })
            .clone()
    };
    let mut cached = lock(&entry);
    let readers = journal.readers();
    let head = readers.head()?;
    let seq = cached.index.last_seq;
    // A journal that is shorter than the index, or whose event at the index's position changed, is another
    // journal (a rebuild, a restore): start over.
    let same = match (&head, cached.last_hash) {
        (Some(head), Some(hash)) => head.seq >= seq && readers.event(seq)?.is_some_and(|e| e.hash == hash),
        (Some(head), None) => seq == 0 && head.seq >= 0,
        (None, _) => seq == 0,
    };
    if !same {
        cached.index = LedgerIndex::new();
        cached.last_hash = None;
    }
    loop {
        let batch = readers.events_after(cached.index.last_seq, 2000)?;
        let Some(last) = batch.last() else { break };
        let (last_seq, last_hash) = (last.seq, last.hash);
        for event in &batch {
            cached.index.ingest_envelope(event);
        }
        cached.index.last_seq = cached.index.last_seq.max(last_seq);
        cached.last_hash = Some(last_hash);
        if batch.len() < 2000 {
            break;
        }
    }
    Ok(f(&cached.index))
}

/// The facts of a card that its events do not say.
pub fn facts_of(index: &LedgerIndex, doc: &Value) -> Option<CardFacts> {
    let card_id = text(doc, "id");
    let created = when(doc, "created_at")?;
    if card_id.is_empty() {
        return None;
    }
    let mut run_ids: Vec<String> = doc
        .get("run_history")
        .and_then(Value::as_array)
        .map(|history| {
            history
                .iter()
                .filter_map(|h| h.get("run_id").and_then(Value::as_str).or_else(|| h.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let current = text(doc, "run_id");
    if !current.is_empty() && !run_ids.iter().any(|r| r == current) {
        run_ids.push(current.to_string());
    }
    let ended = when(doc, "deleted_at").or_else(|| {
        (text(doc, "lane") == "done")
            .then(|| index.card_ended(card_id).or_else(|| when(doc, "updated_at")))
            .flatten()
    });
    Some(CardFacts {
        card_id: card_id.to_string(),
        run_ids,
        created,
        ended,
    })
}

fn seconds(us: i64) -> f64 {
    us as f64 / TsUs::SECOND as f64
}

fn totals_json(totals: &BTreeMap<SpanKind, i64>) -> Value {
    let mut out = serde_json::Map::new();
    for kind in SpanKind::ALL {
        if let Some(us) = totals.get(&kind) {
            out.insert(kind.as_str().to_string(), json!(seconds(*us)));
        }
    }
    Value::Object(out)
}

fn card_json(doc: &Value, ledger: &CardLedger) -> Value {
    json!({"id": text(doc, "id"), "title": headline(&Value::Null, Some(doc), 120), "project": text(doc, "project"),
        "lane": text(doc, "lane"), "created_at": rfc3339(ledger.start),
        "ended_at": (!ledger.open).then(|| rfc3339(ledger.end)), "open": ledger.open})
}

/// One card's ledger as the route answers it.
pub fn card_answer(index: &LedgerIndex, doc: &Value, now: TsUs) -> Option<Value> {
    let facts = facts_of(index, doc)?;
    let ledger = index.card(&facts, now);
    let spans: Vec<Value> = ledger
        .spans
        .iter()
        .map(|s| {
            json!({"kind": s.kind.as_str(), "cause": s.cause, "start": rfc3339(s.start), "end": rfc3339(s.end),
                "seconds": seconds(s.micros())})
        })
        .collect();
    let totals = ledger.totals();
    // Once the controller journals spans for the card (`TimeLedger`), its queue is measured from `ready_at`.
    let (basis, source) = if index.has_native(&facts.card_id) {
        ("ready_at", "journal_spans")
    } else {
        ("creation", "v1_events")
    };
    Some(json!({
        "scope": "card", "card": card_json(doc, &ledger), "start": rfc3339(ledger.start), "end": rfc3339(ledger.end),
        "wall_clock_s": seconds(ledger.wall_us()), "totals": totals_json(&totals),
        "unattributed_s": seconds(totals.get(&SpanKind::Unattributed).copied().unwrap_or(0)),
        "spans": spans, "queue_basis": basis, "source": source,
    }))
}

/// A week window: `[start, end)` in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Week {
    pub start: TsUs,
    pub end: TsUs,
}

const DAY_US: i64 = 86_400 * TsUs::SECOND;

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The weekday of a day number, Monday as 0 (1970-01-01 was a Thursday).
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

fn valid_date(year: i64, month: i64, day: i64) -> bool {
    if !(1..=12).contains(&month) || day < 1 || !(1970..=9999).contains(&year) {
        return false;
    }
    // A day that rolls into the next month is not a date.
    let next = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    days_from_civil(year, month, day) < next
}

/// Reads `2026-W07`, a date `2026-02-16` (its week), `current` or `last`.
pub fn parse_week(spec: &str, now: TsUs) -> Option<Week> {
    let spec = spec.trim();
    let monday_of = |days: i64| days - weekday(days);
    let make = |monday: i64| Week {
        start: TsUs(monday * DAY_US),
        end: TsUs((monday + 7) * DAY_US),
    };
    let today = now.0.div_euclid(DAY_US);
    match spec {
        "current" => return Some(make(monday_of(today))),
        "last" => return Some(make(monday_of(today) - 7)),
        _ => {}
    }
    if let Some((year, week)) = spec.split_once("-W") {
        let year: i64 = year.parse().ok().filter(|y| (1970..=9999).contains(y))?;
        let week: i64 = week.parse().ok().filter(|w| (1..=53).contains(w))?;
        let first = monday_of(days_from_civil(year, 1, 4));
        let monday = first + 7 * (week - 1);
        // Week 53 exists only in some years.
        let last = monday_of(days_from_civil(year + 1, 1, 4));
        return (monday < last).then(|| make(monday));
    }
    let mut parts = spec.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    let (year, month, day): (i64, i64, i64) = (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    valid_date(year, month, day).then(|| make(monday_of(days_from_civil(year, month, day))))
}

/// The ledger of every card open during `week`, cut to it, with totals per kind and per card.
pub fn week_answer(index: &LedgerIndex, cards: &[Value], week: Week, now: TsUs) -> Value {
    let mut totals: BTreeMap<SpanKind, i64> = BTreeMap::new();
    let mut rows: Vec<Value> = Vec::new();
    for doc in cards {
        let Some(facts) = facts_of(index, doc) else { continue };
        let ledger = index.card(&facts, now);
        if ledger.start >= week.end || ledger.end <= week.start {
            continue;
        }
        let mut per_card: BTreeMap<SpanKind, i64> = BTreeMap::new();
        for span in ledger.clipped(week.start, week.end) {
            *per_card.entry(span.kind).or_insert(0) += span.micros();
            *totals.entry(span.kind).or_insert(0) += span.micros();
        }
        let wall: i64 = per_card.values().sum();
        rows.push(
            json!({"card": card_json(doc, &ledger), "wall_clock_s": seconds(wall), "totals": totals_json(&per_card)}),
        );
    }
    rows.sort_by(|a, b| {
        b["wall_clock_s"]
            .as_f64()
            .partial_cmp(&a["wall_clock_s"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let wall: i64 = totals.values().sum();
    let executing = totals.get(&SpanKind::ExecutingAgent).copied().unwrap_or(0)
        + totals.get(&SpanKind::ExecutingCommand).copied().unwrap_or(0);
    json!({
        "scope": "week", "week": {"start": rfc3339(week.start), "end": rfc3339(week.end)},
        "cards": rows.len(), "wall_clock_s": seconds(wall), "totals": totals_json(&totals),
        "flow_efficiency": if wall > 0 { json!(executing as f64 / wall as f64) } else { Value::Null },
        "unattributed_s": seconds(totals.get(&SpanKind::Unattributed).copied().unwrap_or(0)),
        "per_card": rows, "queue_basis": "creation", "source": "v1_events",
    })
}

/// The query of `GET /api/v2/time`.
#[derive(Debug, Deserialize)]
pub struct TimeQuery {
    pub card: Option<String>,
    pub week: Option<String>,
}

async fn get_time(
    State(state): State<AppState>,
    caller: Identity,
    Query(query): Query<TimeQuery>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let now = state.auth.now();
    let live = state.controller.live();
    let journal = state.journal.clone();
    let body: Result<Value, ApiError> = match (query.card, query.week) {
        (Some(card_id), None) => {
            let doc = live
                .doc(&card::KIND, &card_id)
                .map(|d| d.doc)
                .ok_or(ApiError::NotFound)?;
            tokio::task::spawn_blocking(move || {
                with_index(&journal, |index| card_answer(index, &doc, now))
                    .map_err(|_| ApiError::Internal)?
                    .ok_or_else(|| ApiError::BadRequest("The card has no creation time".to_string()))
            })
            .await
            .map_err(|_| ApiError::Internal)?
        }
        (None, Some(spec)) => {
            let week = parse_week(&spec, now).ok_or_else(|| {
                ApiError::BadRequest("week must look like 2026-W07, 2026-02-16, current or last".to_string())
            })?;
            let cards: Vec<Value> = live.docs_of(&card::KIND).into_iter().map(|d| d.doc).collect();
            tokio::task::spawn_blocking(move || {
                with_index(&journal, |index| week_answer(index, &cards, week, now)).map_err(|_| ApiError::Internal)
            })
            .await
            .map_err(|_| ApiError::Internal)?
        }
        _ => Err(ApiError::BadRequest("Pass either card=<id> or week=<week>".to_string())),
    };
    Ok(json_reply(StatusCode::OK, &body?))
}

/// The query of `GET /api/v2/time/objectives`.
#[derive(Debug, Deserialize)]
pub struct ObjectivesQuery {
    pub week: Option<String>,
}

/// The objectives report of a week (default: last week) over the cards' journaled spans.
pub fn objectives_answer(span_docs: &[Value], week: Week, now: TsUs) -> Value {
    let report = kordlet_controller::objectives::report(span_docs, week.start, now);
    serde_json::to_value(report).unwrap_or(Value::Null)
}

async fn get_objectives(
    State(state): State<AppState>,
    caller: Identity,
    Query(query): Query<ObjectivesQuery>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let now = state.auth.now();
    let spec = query.week.unwrap_or_else(|| "last".to_string());
    let week = parse_week(&spec, now)
        .ok_or_else(|| ApiError::BadRequest("week must look like 2026-W07, 2026-02-16, current or last".to_string()))?;
    let docs: Vec<Value> = state
        .controller
        .live()
        .docs_of(&kordlet_domain::ledger::KIND)
        .into_iter()
        .map(|d| d.doc)
        .collect();
    Ok(json_reply(StatusCode::OK, &objectives_answer(&docs, week, now)))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v2/time", get(get_time))
        .route("/api/v2/time/objectives", get(get_objectives))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000 * TsUs::SECOND;

    fn at(seconds: i64) -> TsUs {
        TsUs(T0 + seconds * TsUs::SECOND)
    }

    fn data(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn index() -> LedgerIndex {
        let mut index = LedgerIndex::new();
        let events: Vec<(i64, &str, Value)> = vec![
            (10, "run.created", json!({})),
            (10, "job.queued", json!({"job_id": "a", "stage": "implement"})),
            (
                40,
                "job.started",
                json!({"job_id": "a", "stage": "implement", "machine": "host-a"}),
            ),
            (340, "job.succeeded", json!({"job_id": "a", "stage": "implement"})),
            (350, "run.completed", json!({})),
        ];
        for (n, (seconds, kind, body)) in events.into_iter().enumerate() {
            index.ingest(at(seconds), n as i64 + 1, kind, Some("run-1"), &data(body));
        }
        index
    }

    fn card_doc() -> Value {
        json!({"id": "card-1", "title": "Add CSV export", "project": "demo", "lane": "done", "run_id": "run-1",
            "run_history": [], "created_at": rfc3339(at(0)), "updated_at": rfc3339(at(400))})
    }

    #[test]
    fn a_card_answer_sums_to_its_wall_clock() {
        let index = index();
        let answer = card_answer(&index, &card_doc(), at(1000)).unwrap();
        assert_eq!(answer["scope"], "card");
        assert_eq!(answer["queue_basis"], "creation");
        let spans = answer["spans"].as_array().unwrap();
        let sum: f64 = spans.iter().map(|s| s["seconds"].as_f64().unwrap()).sum();
        assert_eq!(sum, answer["wall_clock_s"].as_f64().unwrap());
        assert_eq!(answer["unattributed_s"], 0.0);
        assert_eq!(answer["totals"]["executing.agent"], 300.0);
        assert_eq!(answer["totals"]["queued"], 40.0);
        // The card is done, so it ends at its last update, not at the time of the question.
        assert_eq!(answer["card"]["open"], false);
        assert_eq!(answer["wall_clock_s"], 400.0);
    }

    #[test]
    fn an_open_card_runs_to_now() {
        let index = index();
        let mut doc = card_doc();
        doc["lane"] = json!("review");
        let answer = card_answer(&index, &doc, at(1000)).unwrap();
        assert_eq!(answer["card"]["open"], true);
        assert_eq!(answer["wall_clock_s"], 1000.0);
    }

    #[test]
    fn a_card_without_a_creation_time_has_no_ledger() {
        assert!(card_answer(&index(), &json!({"id": "card-1"}), at(0)).is_none());
    }

    #[test]
    fn weeks_parse_from_iso_weeks_dates_and_keywords() {
        // 2026-01-05 is a Monday and starts ISO week 2 of 2026.
        let monday = days_from_civil(2026, 1, 5) * DAY_US;
        let week = parse_week("2026-W02", TsUs(0)).unwrap();
        assert_eq!(week.start, TsUs(monday));
        assert_eq!(week.end, TsUs(monday + 7 * DAY_US));
        assert_eq!(parse_week("2026-01-07", TsUs(0)), Some(week));
        assert_eq!(parse_week("2026-01-11", TsUs(0)), Some(week));
        let now = TsUs(monday + 3 * DAY_US);
        assert_eq!(parse_week("current", now), Some(week));
        assert_eq!(parse_week("last", now).map(|w| w.end), Some(week.start));
        for bad in [
            "",
            "2026-W00",
            "2026-W54",
            "2026-13-01",
            "2026-02-30",
            "last week",
            "2026-W1x",
        ] {
            assert!(parse_week(bad, now).is_none(), "{bad}");
        }
        // 2020 has 53 ISO weeks, 2021 has 52.
        assert!(parse_week("2020-W53", now).is_some());
        assert!(parse_week("2021-W53", now).is_none());
    }

    #[test]
    fn a_week_answer_clips_each_card_to_the_window() {
        let index = index();
        let week = Week {
            start: at(100),
            end: at(200),
        };
        let answer = week_answer(&index, &[card_doc()], week, at(1000));
        assert_eq!(answer["cards"], 1);
        assert_eq!(answer["wall_clock_s"], 100.0);
        assert_eq!(answer["totals"]["executing.agent"], 100.0);
        assert_eq!(answer["flow_efficiency"], 1.0);
        let outside = Week {
            start: at(2000),
            end: at(3000),
        };
        let empty = week_answer(&index, &[card_doc()], outside, at(4000));
        assert_eq!(empty["cards"], 0);
        assert!(empty["flow_efficiency"].is_null());
    }

    #[test]
    fn journaled_spans_switch_the_queue_basis_to_ready_at() {
        use kordlet_types::events::span::{SpanEvent, SpanOpened};
        let mut index = index();
        let mut doc = card_doc();
        doc["lane"] = json!("review");
        index.ingest_span(SpanEvent::Opened(SpanOpened {
            card_id: "card-1".into(),
            step_id: None,
            kind: "waiting.owner".into(),
            cause: "completed".into(),
            start: at(350),
        }));
        let answer = card_answer(&index, &doc, at(1000)).unwrap();
        assert_eq!(answer["queue_basis"], "ready_at");
        assert_eq!(answer["source"], "journal_spans");
        assert_eq!(answer["wall_clock_s"], 1000.0);
        assert_eq!(answer["totals"]["waiting.owner"], 650.0);
    }

    #[test]
    fn the_objectives_answer_is_the_weekly_report() {
        let week = parse_week("2026-W46", TsUs(0)).unwrap();
        let answer = objectives_answer(&[], week, week.end);
        assert_eq!(answer["week"], "2026-W46");
        assert_eq!(answer["metrics"]["cards"], 0);
        assert_eq!(answer["breaches"], json!([]));
    }

    #[test]
    fn the_run_history_joins_the_timeline() {
        let mut index = LedgerIndex::new();
        index.ingest(at(5), 1, "run.created", Some("old"), &data(json!({})));
        index.ingest(at(6), 2, "run.cancelled", Some("old"), &data(json!({})));
        let mut doc = card_doc();
        doc["lane"] = json!("backlog");
        doc["run_id"] = Value::Null;
        doc["run_history"] = json!([{"run_id": "old", "at": rfc3339(at(7))}]);
        let facts = facts_of(&index, &doc).unwrap();
        assert_eq!(facts.run_ids, ["old"]);
        assert_eq!(facts.ended, None);
    }
}
