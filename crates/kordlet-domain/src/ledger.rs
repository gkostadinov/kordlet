//! The time ledger: where a card's wall-clock time went (`ARCHITECTURE.md` 4.13).
//!
//! Two parts live here.
//!
//! * [`spans_for`] is the one place the engine derives spans from state changes, after every `decide` while
//!   `TimeLedger` is on: it closes a card's open primary span and opens the next (`span.closed`, `span.opened`), so the
//!   controller's own cards get a ledger with the real `ready_at` (a queued span opens when the step became ready).
//!   [`ledger`] folds a card's span events back into spans and [`metrics`] derives the measures of 4.13. Turning the
//!   flag off and on again leaves the stored open span stale over the off period: that time is credited to the span
//!   that was open when the flag went off. The flag is meant to stay on once on.
//! * [`LedgerIndex`] folds the history of a v1 database, as the importer journals it, into a gapless ledger per card
//!   ([`LedgerIndex::card`]). It is what `GET /api/v2/time` serves in sidecar mode. It is pure: events arrive as
//!   arguments and the answer is a function of them.
//!
//! # What v1 history can say
//!
//! v1 records no `ready_at` and no spans, only events (`run.created`, `job.queued`, `job.started`, `job.succeeded`,
//! `recovery.<action>`, `publication.waiting`, `approval.requested`, `run.<status>`, ...). A card's timeline starts at
//! its creation and ends when the card is finished or deleted (or now, while it is open). At every instant exactly one
//! span is open, chosen by precedence from what the events say is going on:
//!
//! | Precedence | Span kind | When |
//! |---|---|---|
//! | 1 | `executing.agent` | a plan, implement, review or brainstorm step is running |
//! | 2 | `executing.command` | a test or deploy step is running |
//! | 3 | `recovering` | a `recovery.<action>` decision is open: from it until the next step starts |
//! | 4 | `landing` | a merge step is queued or running |
//! | 5 | `queued` | a step is queued, or the card has not had a run yet (see below) |
//! | 6 | `waiting.external` | a publication poll is waiting for the forge |
//! | 7 | `waiting.owner` | the run stopped (blocked, failed, cancelled), a deploy approval is pending, or a run that is open has had nothing to do for longer than the autopilot throttle |
//! | 8 | `controller` | a run is open and nothing runs, for at most the autopilot throttle |
//!
//! `unattributed` is never produced: the table is total, so a card's spans are gapless and sum to its wall-clock by
//! construction (a test checks it on arbitrary event sequences).
//!
//! **Queue from creation.** v1 has no `ready_at`, so until a card's first run is created its time is `queued` with the
//! cause `from_creation`: queue wait is measured from the card's creation, the only instant v1 recorded. The answer
//! says so (`queue_basis`). The v2 controller records the real instant (P4-07).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kordlet_types::events::span::{SpanClosed, SpanEvent, SpanOpened};
use kordlet_types::{EntityDoc, EntityKind, Envelope, Event, Flags, IndexArg, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::Submission;
use crate::view::View;

/// The kind of the document that holds a card's open primary span and its totals; its id is the card's.
pub const KIND: EntityKind = EntityKind::new("span");

/// The primary span a card's state calls for: its kind, cause and the step it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub kind: SpanKind,
    pub cause: String,
    pub step_id: Option<String>,
}

impl Want {
    fn new(kind: SpanKind, cause: impl Into<String>, step_id: Option<String>) -> Want {
        Want {
            kind,
            cause: cause.into(),
            step_id,
        }
    }
}

fn field<'v>(doc: &'v Value, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Whether a card is over: done or in the trash. An ended card has no open span.
fn card_over(card: &Value) -> bool {
    field(card, "lane") == "done" || !field(card, "deleted_at").is_empty()
}

fn is_landing_stage(stage: &str) -> bool {
    matches!(stage, "merge" | "land" | "landing")
}

/// The primary span `card_id`'s state calls for in `view`, by precedence: executing, recovering, landing, queued,
/// waiting; `controller` when a run is open and nothing is going on. `None` when the card is absent or over.
///
/// It reads only what every family leaves in the documents (the card, its run, the run's steps and its open waits),
/// so a family added later gets spans without a change here.
pub fn primary(view: &dyn View, card_id: &str) -> Option<Want> {
    let card = view.card(card_id)?.to_v1();
    if card_over(&card) {
        return None;
    }
    let run_id = field(&card, "run_id");
    let Some(run) = (!run_id.is_empty())
        .then(|| view.run(run_id))
        .flatten()
        .map(|r| r.to_v1())
    else {
        return Some(match field(&card, "lane") {
            "backlog" | "" => Want::new(SpanKind::WaitingOwner, "backlog", None),
            _ => Want::new(SpanKind::Queued, "not_started", None),
        });
    };
    let steps: Vec<Value> = view.steps_of_run(run_id).iter().map(|s| s.to_v1()).collect();
    let step_id = |s: &Value| Some(field(s, "id").to_string());
    let running = steps.iter().filter(|s| field(s, "status") == "running");
    let queued: Vec<&Value> = steps.iter().filter(|s| field(s, "status") == "queued").collect();
    // 1. Executing: a step other than the landing step is running.
    if let Some(s) = running.clone().find(|s| !is_landing_stage(field(s, "stage"))) {
        let stage = field(s, "stage");
        let kind = if is_command_stage(stage) {
            SpanKind::ExecutingCommand
        } else {
            SpanKind::ExecutingAgent
        };
        let machine = field(s, "machine");
        let cause = if machine.is_empty() {
            stage.to_string()
        } else {
            format!("{stage}@{machine}")
        };
        return Some(Want::new(kind, cause, step_id(s)));
    }
    // 2. Recovering: a step is queued again by a recovery decision.
    if let Some(s) = queued.iter().find(|s| !field(s, "recovery_action").is_empty()) {
        return Some(Want::new(
            SpanKind::Recovering,
            field(s, "recovery_action").to_string(),
            step_id(s),
        ));
    }
    // 3. Landing: the card's entry on its target's landing train, the landing step, or a run in the train.
    let entries = view.query(crate::entities::landing::CARD_INDEX, &[IndexArg::from(card_id)]);
    let entry_state = |d: &&EntityDoc| field(&d.doc, "state").to_string();
    let live_entry = entries
        .iter()
        .rfind(|d| !matches!(entry_state(d).as_str(), "landed" | "ejected" | "parked"));
    if let Some(e) = live_entry {
        let cause = match entry_state(&e).as_str() {
            "queued" | "ready" => "waiting_turn",
            "integrating" | "conflict" => "integrating",
            "testing" => "testing",
            _ => "pr_checks",
        };
        return Some(Want::new(SpanKind::Landing, cause, None));
    }
    if let Some(s) = running.clone().find(|s| is_landing_stage(field(s, "stage"))) {
        return Some(Want::new(SpanKind::Landing, "integrating", step_id(s)));
    }
    if let Some(s) = queued.iter().find(|s| is_landing_stage(field(s, "stage"))) {
        return Some(Want::new(SpanKind::Landing, "waiting_turn", step_id(s)));
    }
    let status = field(&run, "status");
    let parked = entries.iter().any(|d| field(&d.doc, "state") == "parked");
    if status == "landing" && !parked {
        return Some(Want::new(SpanKind::Landing, "waiting_turn", None));
    }
    // 4. Queued: a step is ready and waits for a slot. With `Slots` the scheduler's explain record on the step names
    // the binding constraint (`queued.quota` is cause `quota`); without one the cause is `no_slot`, as before.
    if let Some(s) = queued.first() {
        let cause = s
            .get(crate::sched::lanes::EXPLAIN_FIELD)
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .map(|code| code.strip_prefix("queued.").unwrap_or(code))
            .filter(|c| !c.is_empty())
            .unwrap_or("no_slot");
        return Some(Want::new(SpanKind::Queued, cause, step_id(s)));
    }
    // 5. Waiting: a parked landing entry, or an open wait of the run, the owner's or the world's.
    if let Some(e) = entries.iter().rfind(|d| field(&d.doc, "state") == "parked") {
        let reason = field(&e.doc, "park_reason");
        return Some(Want::new(
            SpanKind::WaitingOwner,
            if reason.is_empty() { "landing_parked" } else { reason },
            None,
        ));
    }
    let waits = view.query(crate::entities::wait::RUN_INDEX, &[IndexArg::from(run_id)]);
    if let Some(w) = waits.iter().find(|w| field(&w.doc, "status") == "open") {
        let owner = field(&w.doc, "clears_by") == "owner" || w.doc.get("stop").is_some_and(|s| !s.is_null());
        let cause = w
            .doc
            .get("stop")
            .and_then(|s| s.get("class"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| field(&w.doc, "kind"))
            .to_string();
        let kind = if owner {
            SpanKind::WaitingOwner
        } else {
            SpanKind::WaitingExternal
        };
        let step = Some(field(&w.doc, "step_id").to_string()).filter(|s| !s.is_empty());
        return Some(Want::new(kind, cause, step));
    }
    match status {
        "completed" | "failed" | "blocked" | "cancelled" | "parked" | "planned" | "brainstorm_ready" => {
            Some(Want::new(SpanKind::WaitingOwner, status, None))
        }
        _ => Some(Want::new(SpanKind::Controller, "dispatch", None)),
    }
}

/// The card an entity document belongs to: its own id for a card; otherwise its `card_id`, or the card of its
/// `run_id`, or of its `step_id`'s run. Read generically, so a family added later is found without a change here.
fn card_of(view: &dyn View, kind: &EntityKind, id: &str) -> Option<String> {
    if *kind == crate::entities::card::KIND {
        return Some(id.to_string());
    }
    if *kind == KIND {
        return None;
    }
    let card_of_run = |run_id: &str| {
        view.run(run_id)
            .map(|r| field(&r.to_v1(), "card_id").to_string())
            .filter(|c| !c.is_empty())
    };
    if *kind == crate::entities::run::KIND {
        return card_of_run(id);
    }
    let doc = view.entity(kind.clone(), id)?;
    let card = field(&doc, "card_id");
    if !card.is_empty() {
        return Some(card.to_string());
    }
    let run = field(&doc, "run_id");
    if !run.is_empty() {
        return card_of_run(run);
    }
    let step = field(&doc, "step_id");
    if !step.is_empty() {
        return view.step(step).and_then(|s| card_of_run(field(&s.to_v1(), "run_id")));
    }
    None
}

/// The cards the events touched, in first-touched order.
fn touched(before: &dyn View, after: &dyn View, events: &[NewEvent]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |card: Option<String>| {
        if let Some(card) = card
            && !out.contains(&card)
        {
            out.push(card);
        }
    };
    for e in events {
        if let Event::V1(v1) = &e.event {
            let body = v1.body();
            push(body.data.get("card_id").and_then(Value::as_str).map(str::to_string));
            if let Some(run) = &body.run_id {
                push(
                    card_of(after, &crate::entities::run::KIND, run)
                        .or_else(|| card_of(before, &crate::entities::run::KIND, run)),
                );
            }
            continue;
        }
        if let Some((kind, id)) = crate::engine::subject(&e.stream, &e.event) {
            push(card_of(after, &kind, &id).or_else(|| card_of(before, &kind, &id)));
        }
    }
    out
}

/// The open span stored for a card: kind, cause, step and start.
fn open_span(view: &dyn View, card_id: &str) -> Option<(Want, TsUs)> {
    let doc = view.entity(KIND, card_id)?;
    let open = doc.get("open").filter(|o| !o.is_null())?;
    let kind = SpanKind::parse(field(open, "kind"))?;
    let step = open.get("step_id").and_then(Value::as_str).map(str::to_string);
    let start = TsUs(open.get("start").and_then(Value::as_i64)?);
    Some((Want::new(kind, field(open, "cause"), step), start))
}

fn span_event(card_id: &str, event: SpanEvent) -> NewEvent {
    NewEvent {
        stream: format!("{}:{card_id}", KIND.as_str()),
        event: Event::Span(event),
        actor: String::new(),
        cause: None,
        corr: None,
    }
}

/// Spans that opened or closed between two views. Deciders never write spans; `decide` calls this once, when
/// `TimeLedger` is on.
///
/// For every card the events touched it compares the card's open span with what its state now calls for
/// ([`primary`]); when they differ it closes the open one at `now` and opens the next at `now`, so a card's spans
/// are gapless and sum to its wall-clock by construction. A card that is over gets its span closed and no new one.
/// The imported-history ledger ([`LedgerIndex`]) does not go through it.
pub fn spans_for(before: &dyn View, after: &dyn View, events: &[NewEvent], now: TsUs) -> Vec<NewEvent> {
    let mut out = Vec::new();
    for card_id in touched(before, after, events) {
        let open = open_span(after, &card_id);
        let want = primary(after, &card_id);
        if open.as_ref().map(|(w, _)| w) == want.as_ref() {
            continue;
        }
        if let Some((w, start)) = open {
            out.push(span_event(
                &card_id,
                SpanEvent::Closed(SpanClosed {
                    card_id: card_id.clone(),
                    step_id: w.step_id,
                    kind: w.kind.as_str().to_string(),
                    cause: w.cause,
                    start,
                    end: now.max(start),
                }),
            ));
        }
        if let Some(w) = want {
            out.push(span_event(
                &card_id,
                SpanEvent::Opened(SpanOpened {
                    card_id: card_id.clone(),
                    step_id: w.step_id,
                    kind: w.kind.as_str().to_string(),
                    cause: w.cause,
                    start: now,
                }),
            ));
        }
    }
    out
}

/// Registration point: folds one event of the `SpanEvent` family into the card's span document: the open span, and
/// microseconds per kind of the closed ones.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SpanEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        SpanEvent::Opened(o) => {
            map.insert("card_id".into(), json!(o.card_id));
            map.insert(
                "open".into(),
                json!({"kind": o.kind, "cause": o.cause, "step_id": o.step_id, "start": o.start.0}),
            );
            map.entry("first_start").or_insert(json!(o.start.0));
        }
        SpanEvent::Closed(c) => {
            map.insert("card_id".into(), json!(c.card_id));
            map.insert("open".into(), Value::Null);
            let totals = map.entry("totals").or_insert_with(|| json!({}));
            if let Some(totals) = totals.as_object_mut() {
                let sum = totals.get(&c.kind).and_then(Value::as_i64).unwrap_or(0) + c.end.since(c.start);
                totals.insert(c.kind.clone(), json!(sum));
            }
            map.insert("last_end".into(), json!(c.end.0));
            add_weekly(&mut map, c);
        }
    }
    doc.status = Some(
        if map.get("open").is_some_and(|o| !o.is_null()) {
            "open"
        } else {
            "closed"
        }
        .to_string(),
    );
    doc.doc = Value::Object(map);
}

/// Folds one span event into a card's span document, as the writer does; for tools and services that keep span
/// documents of their own (the objectives tests, the simulator).
pub fn fold_span(doc: &mut EntityDoc, event: &SpanEvent) {
    apply(doc, event);
}

/// A card's spans from its `span` events in journal order: every closed span of some length, then the open one cut
/// at `now`. A card that ended and was reopened (moved back from `done`, restored from the trash) has a gap there:
/// the time it was over is not its time.
pub fn ledger(card_id: &str, events: &[SpanEvent], now: TsUs) -> Vec<Span> {
    let mut out = Vec::new();
    let mut open: Option<&SpanOpened> = None;
    for e in events {
        match e {
            SpanEvent::Opened(o) if o.card_id == card_id => open = Some(o),
            SpanEvent::Closed(c) if c.card_id == card_id => {
                open = None;
                // Several decisions in one instant open and close spans of no length: they are not time.
                if c.end <= c.start {
                    continue;
                }
                if let Some(kind) = SpanKind::parse(&c.kind) {
                    out.push(Span {
                        card_id: c.card_id.clone(),
                        step_id: c.step_id.clone(),
                        kind,
                        cause: c.cause.clone(),
                        start: c.start,
                        end: c.end,
                    });
                }
            }
            _ => {}
        }
    }
    if let Some(o) = open
        && let Some(kind) = SpanKind::parse(&o.kind)
    {
        out.push(Span {
            card_id: o.card_id.clone(),
            step_id: o.step_id.clone(),
            kind,
            cause: o.cause.clone(),
            start: o.start,
            end: now.max(o.start),
        });
    }
    out
}

/// Why a card's spans are not a gapless cover of its time, if they are not.
pub fn gap_in(spans: &[Span]) -> Option<String> {
    for pair in spans.windows(2) {
        if pair[0].end != pair[1].start {
            return Some(format!(
                "{} ends at {} and {} starts at {}",
                pair[0].kind.as_str(),
                pair[0].end.0,
                pair[1].kind.as_str(),
                pair[1].start.0
            ));
        }
    }
    spans
        .iter()
        .find(|s| s.end < s.start || s.kind == SpanKind::Unattributed)
        .map(|s| format!("bad span {} {}..{}", s.kind.as_str(), s.start.0, s.end.0))
}

/// One day in microseconds.
const DAY_US: i64 = 86_400 * TsUs::SECOND;

/// How many weeks of buckets a card's span document keeps.
pub const KEEP_WEEKS: usize = 12;

/// The Monday 00:00 UTC that starts the ISO week `ts` falls in.
pub fn week_of(ts: TsUs) -> TsUs {
    let days = ts.0.div_euclid(DAY_US);
    TsUs((days - (days + 3).rem_euclid(7)) * DAY_US)
}

fn add_to(map: &mut Map<String, Value>, key: &str, n: i64) {
    let sum = map.get(key).and_then(Value::as_i64).unwrap_or(0) + n;
    map.insert(key.to_string(), json!(sum));
}

fn bucket<'m>(weeks: &'m mut Map<String, Value>, week: TsUs, part: &str) -> &'m mut Map<String, Value> {
    let w = weeks.entry(week.0.to_string()).or_insert_with(|| json!({}));
    if !w.is_object() {
        *w = json!({});
    }
    let Some(obj) = w.as_object_mut() else {
        unreachable!("made an object above")
    };
    let p = obj.entry(part).or_insert_with(|| json!({}));
    if !p.is_object() {
        *p = json!({});
    }
    p.as_object_mut()
        .unwrap_or_else(|| unreachable!("made an object above"))
}

/// Adds a closed span to the weekly buckets of a span document: microseconds per kind and per kind and cause, cut
/// at week boundaries, and one count per kind in the week it started. Keeps the latest [`KEEP_WEEKS`] weeks.
fn add_weekly(map: &mut Map<String, Value>, c: &SpanClosed) {
    let weeks = map.entry("weeks").or_insert_with(|| json!({}));
    if !weeks.is_object() {
        *weeks = json!({});
    }
    let Some(weeks) = weeks.as_object_mut() else { return };
    let cause_key = format!("{}|{}", c.kind, c.cause);
    let mut from = c.start;
    while from < c.end {
        let week = week_of(from);
        let to = c.end.min(TsUs(week.0 + 7 * DAY_US));
        add_to(bucket(weeks, week, "us"), &c.kind, to.since(from));
        add_to(bucket(weeks, week, "cause_us"), &cause_key, to.since(from));
        from = to;
    }
    if c.end > c.start {
        add_to(bucket(weeks, week_of(c.start), "count"), &c.kind, 1);
    }
    let mut keys: Vec<i64> = weeks.keys().filter_map(|k| k.parse().ok()).collect();
    keys.sort_unstable();
    for old in keys.iter().rev().skip(KEEP_WEEKS) {
        weeks.remove(&old.to_string());
    }
}

/// The measures of `ARCHITECTURE.md` 4.13 over a set of cards (the scope) and one week (the window).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Metrics {
    /// Cards with time in the window.
    pub cards: usize,
    /// Microseconds of card time in the window.
    pub wall_us: i64,
    /// Microseconds per span kind.
    pub totals: BTreeMap<SpanKind, i64>,
    /// Spans per kind that started in the window.
    pub counts: BTreeMap<SpanKind, i64>,
    /// Microseconds per kind and cause.
    pub by_cause: BTreeMap<(SpanKind, String), i64>,
}

impl Metrics {
    fn total(&self, kind: SpanKind) -> i64 {
        self.totals.get(&kind).copied().unwrap_or(0)
    }

    /// The share of card time spent executing; `None` with no time.
    pub fn flow_efficiency(&self) -> Option<f64> {
        let executing = self.total(SpanKind::ExecutingAgent) + self.total(SpanKind::ExecutingCommand);
        (self.wall_us > 0).then(|| executing as f64 / self.wall_us as f64)
    }

    /// The share of card time of one kind; `None` with no time.
    pub fn share(&self, kind: SpanKind) -> Option<f64> {
        (self.wall_us > 0).then(|| self.total(kind) as f64 / self.wall_us as f64)
    }

    /// Microseconds per cause of one kind, for example the queue wait by cause (measured from `ready_at`).
    pub fn causes(&self, kind: SpanKind) -> BTreeMap<String, i64> {
        self.by_cause
            .iter()
            .filter(|((k, _), _)| *k == kind)
            .map(|((_, cause), us)| (cause.clone(), *us))
            .collect()
    }

    /// Landing spans that started: one per landing iteration.
    pub fn landing_iterations(&self) -> i64 {
        self.counts.get(&SpanKind::Landing).copied().unwrap_or(0)
    }

    /// Recovering spans that started: one per repair round.
    pub fn repair_rounds(&self) -> i64 {
        self.counts.get(&SpanKind::Recovering).copied().unwrap_or(0)
    }

    /// Owner waits that started: one per time the owner was needed.
    pub fn owner_waits(&self) -> i64 {
        self.counts.get(&SpanKind::WaitingOwner).copied().unwrap_or(0)
    }

    /// Microseconds no span kind accounts for; must be zero.
    pub fn unattributed_us(&self) -> i64 {
        self.total(SpanKind::Unattributed)
    }

    fn add(&mut self, kind: SpanKind, cause: &str, us: i64) {
        if us <= 0 {
            return;
        }
        self.wall_us += us;
        *self.totals.entry(kind).or_insert(0) += us;
        *self.by_cause.entry((kind, cause.to_string())).or_insert(0) += us;
    }
}

/// The metrics of the cards whose span documents are `docs` (the scope) over the week that starts at `week`, with
/// the open spans counted up to `now`. Read from the documents' weekly buckets, so it needs no journal scan.
pub fn metrics(docs: &[Value], week: TsUs, now: TsUs) -> Metrics {
    let week = week_of(week);
    let end = TsUs(week.0 + 7 * DAY_US);
    let key = week.0.to_string();
    let mut m = Metrics::default();
    for doc in docs {
        let before = m.wall_us;
        let mut started_in = false;
        if let Some(b) = doc.get("weeks").and_then(|w| w.get(&key)) {
            for (name, us) in b.get("cause_us").and_then(Value::as_object).into_iter().flatten() {
                let (kind, cause) = name.split_once('|').unwrap_or((name.as_str(), ""));
                if let Some(kind) = SpanKind::parse(kind) {
                    m.add(kind, cause, us.as_i64().unwrap_or(0));
                }
            }
            for (name, n) in b.get("count").and_then(Value::as_object).into_iter().flatten() {
                if let Some(kind) = SpanKind::parse(name) {
                    *m.counts.entry(kind).or_insert(0) += n.as_i64().unwrap_or(0);
                    started_in = true;
                }
            }
        }
        if let Some(open) = doc.get("open").filter(|o| !o.is_null())
            && let (Some(kind), Some(start)) = (
                SpanKind::parse(field(open, "kind")),
                open.get("start").and_then(Value::as_i64).map(TsUs),
            )
        {
            let (from, to) = (start.max(week), now.min(end));
            if to > from {
                m.add(kind, field(open, "cause"), to.since(from));
            }
            if start >= week && start < end {
                *m.counts.entry(kind).or_insert(0) += 1;
                started_in = true;
            }
        }
        if m.wall_us > before || started_in {
            m.cards += 1;
        }
    }
    m
}

/// An objective of the improvement loop: a bound on one measure.
#[derive(Debug, Clone, Copy)]
pub struct Objective {
    pub name: &'static str,
    /// `true`: the measure must stay at or below `limit`; `false`: at or above.
    pub at_most: bool,
    pub limit: f64,
    pub measure: fn(&Metrics) -> Option<f64>,
}

fn unattributed_s(m: &Metrics) -> Option<f64> {
    Some(m.unattributed_us() as f64 / TsUs::SECOND as f64)
}

fn flow_efficiency(m: &Metrics) -> Option<f64> {
    m.flow_efficiency()
}

fn owner_wait_share(m: &Metrics) -> Option<f64> {
    m.share(SpanKind::WaitingOwner)
}

fn recovering_share(m: &Metrics) -> Option<f64> {
    m.share(SpanKind::Recovering)
}

fn owner_waits_per_card(m: &Metrics) -> Option<f64> {
    (m.cards > 0).then(|| m.owner_waits() as f64 / m.cards as f64)
}

/// The objectives the weekly report checks.
pub const OBJECTIVES: [Objective; 5] = [
    Objective {
        name: "unattributed_time",
        at_most: true,
        limit: 0.0,
        measure: unattributed_s,
    },
    Objective {
        name: "flow_efficiency",
        at_most: false,
        limit: 0.2,
        measure: flow_efficiency,
    },
    Objective {
        name: "owner_wait_share",
        at_most: true,
        limit: 0.5,
        measure: owner_wait_share,
    },
    Objective {
        name: "recovering_share",
        at_most: true,
        limit: 0.15,
        measure: recovering_share,
    },
    Objective {
        name: "owner_waits_per_card",
        at_most: true,
        limit: 2.0,
        measure: owner_waits_per_card,
    },
];

/// An objective the measures broke.
#[derive(Debug, Clone, PartialEq)]
pub struct Breach {
    pub objective: &'static str,
    pub value: f64,
    pub limit: f64,
    pub at_most: bool,
}

/// The objectives `m` breaks. A measure with no data (no card time) breaks nothing.
pub fn breaches(m: &Metrics) -> Vec<Breach> {
    OBJECTIVES
        .iter()
        .filter_map(|o| {
            let value = (o.measure)(m)?;
            let broken = if o.at_most { value > o.limit } else { value < o.limit };
            broken.then_some(Breach {
                objective: o.name,
                value,
                limit: o.limit,
                at_most: o.at_most,
            })
        })
        .collect()
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// The longest an open run may have nothing queued or running and still be the controller's own overhead. v1's
/// autopilot looks at each card at most every 30 seconds; a longer idle stretch is a
/// gate waiting for the owner.
pub const IDLE_CONTROLLER_US: i64 = 30 * TsUs::SECOND;

/// The cause of the queue time before a card's first run.
pub const FROM_CREATION: &str = "from_creation";

/// The kind of a span (`ARCHITECTURE.md` 4.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpanKind {
    ExecutingAgent,
    ExecutingCommand,
    Setup,
    Queued,
    Landing,
    Recovering,
    WaitingExternal,
    WaitingOwner,
    Controller,
    Unattributed,
}

impl SpanKind {
    /// Every kind, in the order of the architecture's table.
    pub const ALL: [SpanKind; 10] = [
        SpanKind::ExecutingAgent,
        SpanKind::ExecutingCommand,
        SpanKind::Setup,
        SpanKind::Queued,
        SpanKind::Landing,
        SpanKind::Recovering,
        SpanKind::WaitingExternal,
        SpanKind::WaitingOwner,
        SpanKind::Controller,
        SpanKind::Unattributed,
    ];

    /// The name on the wire, for example `executing.agent`.
    pub const fn as_str(self) -> &'static str {
        match self {
            SpanKind::ExecutingAgent => "executing.agent",
            SpanKind::ExecutingCommand => "executing.command",
            SpanKind::Setup => "setup",
            SpanKind::Queued => "queued",
            SpanKind::Landing => "landing",
            SpanKind::Recovering => "recovering",
            SpanKind::WaitingExternal => "waiting.external",
            SpanKind::WaitingOwner => "waiting.owner",
            SpanKind::Controller => "controller",
            SpanKind::Unattributed => "unattributed",
        }
    }

    /// The kind with this wire name.
    pub fn parse(name: &str) -> Option<SpanKind> {
        SpanKind::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

/// One interval of a card's time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub card_id: String,
    /// The step the span is about, when one is.
    pub step_id: Option<String>,
    pub kind: SpanKind,
    /// Why: a stage and machine, a recovery action, a stop reason; short and without free text.
    pub cause: String,
    pub start: TsUs,
    pub end: TsUs,
}

impl Span {
    /// Length in microseconds.
    pub fn micros(&self) -> i64 {
        self.end.since(self.start)
    }
}

/// What the ledger needs to know about a card that its events do not say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardFacts {
    pub card_id: String,
    /// The card's runs, the current one and `run_history`.
    pub run_ids: Vec<String>,
    /// When the card was created.
    pub created: TsUs,
    /// When the card finished or was deleted, if it did.
    pub ended: Option<TsUs>,
}

/// A card's ledger: gapless spans from `start` to `end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardLedger {
    pub card_id: String,
    pub start: TsUs,
    pub end: TsUs,
    /// Whether the card is still open (`end` is then the time of the question).
    pub open: bool,
    pub spans: Vec<Span>,
}

impl CardLedger {
    /// Wall-clock microseconds from `start` to `end`.
    pub fn wall_us(&self) -> i64 {
        self.end.since(self.start)
    }

    /// Microseconds per span kind; kinds with no time are absent.
    pub fn totals(&self) -> BTreeMap<SpanKind, i64> {
        let mut totals = BTreeMap::new();
        for span in &self.spans {
            *totals.entry(span.kind).or_insert(0) += span.micros();
        }
        totals
    }

    /// The spans cut to `[from, to)`; spans outside it are dropped.
    pub fn clipped(&self, from: TsUs, to: TsUs) -> Vec<Span> {
        self.spans
            .iter()
            .filter_map(|s| {
                let start = s.start.max(from);
                let end = s.end.min(to);
                (end > start).then(|| Span {
                    card_id: s.card_id.clone(),
                    step_id: s.step_id.clone(),
                    kind: s.kind,
                    cause: s.cause.clone(),
                    start,
                    end,
                })
            })
            .collect()
    }
}

/// What one v1 event says about a card's progress, reduced to what the ledger reads.
#[derive(Debug, Clone, PartialEq)]
enum Fact {
    RunOpened,
    RunEnded(String),
    RunReopened,
    JobQueued {
        job: String,
        stage: String,
    },
    JobStarted {
        job: String,
        stage: String,
        machine: String,
    },
    JobEnded {
        job: String,
    },
    JobRequeued {
        job: String,
    },
    RecoveryOpened(String),
    ExternalWait(String),
    ExternalWaitOver,
    OwnerWait(String),
    OwnerWaitOver,
    CardEnded,
}

#[derive(Debug, Clone, PartialEq)]
struct Rec {
    ts: TsUs,
    seq: i64,
    run: String,
    fact: Fact,
}

/// Median and 90th percentile of how long a stage's succeeded steps ran.
#[derive(Debug, Clone, PartialEq)]
pub struct StageEstimate {
    pub count: usize,
    pub median_s: f64,
    pub p90_s: f64,
}

/// How many durations per stage the index keeps for estimates.
const KEEP_DURATIONS: usize = 200;

/// The facts of every run and card, folded from v1 events in sequence order.
#[derive(Debug, Default, Clone)]
pub struct LedgerIndex {
    by_run: HashMap<String, Vec<Rec>>,
    by_card: HashMap<String, Vec<Rec>>,
    /// The highest journal sequence ingested.
    pub last_seq: i64,
    started: HashMap<String, (TsUs, String)>,
    /// The span events the controller journaled, per card.
    native: HashMap<String, Vec<SpanEvent>>,
    durations: HashMap<String, Vec<i64>>,
}

fn text<'v>(data: &'v Map<String, Value>, key: &str) -> Option<&'v str> {
    data.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

impl LedgerIndex {
    /// An empty index.
    pub fn new() -> LedgerIndex {
        LedgerIndex::default()
    }

    /// Reads one journal envelope: a `span` event the controller journaled, or a v1 event. Other envelopes, and v1
    /// kinds the ledger does not read, only move [`LedgerIndex::last_seq`]. A redacted payload carries no facts.
    pub fn ingest_envelope(&mut self, e: &Envelope) {
        if e.seq <= self.last_seq {
            return;
        }
        self.last_seq = e.seq;
        if e.kind.starts_with("span.") {
            if let Ok(Event::Span(span)) = Event::decode(&e.kind, e.ver, &e.payload) {
                self.ingest_span(span);
            }
            return;
        }
        let Some(object) = e.payload.as_object() else { return };
        if e.v1_cursor.is_none() {
            return;
        }
        let run = object.get("run_id").and_then(Value::as_str);
        let empty = Map::new();
        let data = object.get("data").and_then(Value::as_object).unwrap_or(&empty);
        self.ingest(e.ts, e.seq, &e.kind, run, data);
    }

    /// Reads one span event the controller journaled.
    pub fn ingest_span(&mut self, span: SpanEvent) {
        let card = match &span {
            SpanEvent::Opened(o) => o.card_id.clone(),
            SpanEvent::Closed(c) => c.card_id.clone(),
        };
        self.native.entry(card).or_default().push(span);
    }

    /// Reads one v1 event: its time, sequence, kind, run and data.
    pub fn ingest(&mut self, ts: TsUs, seq: i64, kind: &str, run: Option<&str>, data: &Map<String, Value>) {
        self.last_seq = self.last_seq.max(seq);
        let job = text(data, "job_id").map(str::to_string);
        let stage = text(data, "stage").map(str::to_string);
        let in_run = |fact: Fact| run.map(|r| (r.to_string(), fact));
        // Answer jobs (a follow-up question on a finished task) are not card work.
        if stage.as_deref() == Some("answer") {
            return;
        }
        let pair = match kind {
            "run.created" => in_run(Fact::RunOpened),
            "run.completed" | "run.failed" | "run.blocked" | "run.cancelled" => {
                in_run(Fact::RunEnded(kind.trim_start_matches("run.").to_string()))
            }
            "run.retry_requested" | "run.repair_requested" => in_run(Fact::RunReopened),
            "job.queued" => job.zip(run).map(|(job, run)| {
                (
                    run.to_string(),
                    Fact::JobQueued {
                        job,
                        stage: stage.clone().unwrap_or_default(),
                    },
                )
            }),
            "job.started" => job.zip(run).map(|(job, run)| {
                let machine = text(data, "machine").unwrap_or_default().to_string();
                self.started
                    .insert(job.clone(), (ts, stage.clone().unwrap_or_default()));
                (
                    run.to_string(),
                    Fact::JobStarted {
                        job,
                        stage: stage.clone().unwrap_or_default(),
                        machine,
                    },
                )
            }),
            "job.succeeded" | "job.failed" | "job.blocked" | "job.dispatch_blocked" | "job.cancel_acknowledged" => {
                if let Some(job) = &job
                    && kind == "job.succeeded"
                    && let Some((begin, stage)) = self.started.get(job)
                {
                    let seconds = ts.since(*begin);
                    let list = self.durations.entry(stage.clone()).or_default();
                    list.push(seconds);
                    if list.len() > KEEP_DURATIONS {
                        list.remove(0);
                    }
                }
                job.zip(run).map(|(job, run)| (run.to_string(), Fact::JobEnded { job }))
            }
            "job.publication_pending" => {
                if let (Some(job), Some(run)) = (job, run) {
                    self.push_run(run, ts, seq, Fact::JobEnded { job });
                    self.push_run(run, ts, seq, Fact::ExternalWait("pr_checks".into()));
                }
                None
            }
            "job.lease_expired" => {
                if let (Some(job), Some(run)) = (job, run) {
                    self.push_run(run, ts, seq, Fact::JobEnded { job });
                    self.push_run(run, ts, seq, Fact::RecoveryOpened("lease_expired".into()));
                }
                None
            }
            // SCREEN-GUARD-01: a step requeued for the screen waits as one requeued after a flip does; so does one the
            // owner restarted on the current settings (RESTART-STEP-01).
            "job.failover_queued" | "job.screen_requeued" | "job.restart_queued" => job
                .zip(run)
                .map(|(job, run)| (run.to_string(), Fact::JobRequeued { job })),
            "publication.waiting" => in_run(Fact::ExternalWait("pr_checks".into())),
            "publication.wait_stopped" | "publication.reconciled" | "publication.reconciliation_required" => {
                in_run(Fact::ExternalWaitOver)
            }
            "approval.requested" => in_run(Fact::OwnerWait("approval".into())),
            "approval.approved" | "approval.rejected" => in_run(Fact::OwnerWaitOver),
            "card.completed" => {
                if let Some(card) = text(data, "card_id") {
                    self.by_card.entry(card.to_string()).or_default().push(Rec {
                        ts,
                        seq,
                        run: String::new(),
                        fact: Fact::CardEnded,
                    });
                }
                None
            }
            "card.deleted" => {
                if let Some(card) = text(data, "card_id") {
                    self.by_card.entry(card.to_string()).or_default().push(Rec {
                        ts,
                        seq,
                        run: String::new(),
                        fact: Fact::CardEnded,
                    });
                }
                None
            }
            other => match other.strip_prefix("recovery.") {
                Some(action @ ("wait" | "retry" | "failover" | "repair" | "replan")) => {
                    in_run(Fact::RecoveryOpened(action.to_string()))
                }
                _ => None,
            },
        };
        if let Some((run, fact)) = pair {
            self.push_run(&run, ts, seq, fact);
        }
    }

    fn push_run(&mut self, run: &str, ts: TsUs, seq: i64, fact: Fact) {
        self.by_run.entry(run.to_string()).or_default().push(Rec {
            ts,
            seq,
            run: run.to_string(),
            fact,
        });
    }

    /// The facts of a card's runs and its own card-level facts, in time order.
    fn facts(&self, card: &CardFacts) -> Vec<&Rec> {
        let mut out: Vec<&Rec> = Vec::new();
        for run in &card.run_ids {
            if let Some(list) = self.by_run.get(run) {
                out.extend(list.iter());
            }
        }
        if let Some(list) = self.by_card.get(&card.card_id) {
            out.extend(list.iter());
        }
        out.sort_by_key(|r| (r.ts, r.seq));
        out
    }

    /// When a card's own events say it finished or was deleted (the first such event), if any.
    pub fn card_ended(&self, card_id: &str) -> Option<TsUs> {
        self.by_card
            .get(card_id)
            .and_then(|list| list.iter().map(|r| r.ts).min())
    }

    /// Whether the controller journaled spans for this card (`TimeLedger`): its queue is then measured from
    /// `ready_at`, not from the card's creation.
    pub fn has_native(&self, card_id: &str) -> bool {
        self.native.get(card_id).is_some_and(|e| !e.is_empty())
    }

    /// The card's ledger: gapless spans from its creation to its end, or to `now` while it is open.
    ///
    /// Where the controller journaled spans for the card, they are the ledger from the first of them on; the time
    /// before it (the card's v1 history, before `TimeLedger` was on) is folded from v1 events as before.
    pub fn card(&self, card: &CardFacts, now: TsUs) -> CardLedger {
        let start = card.created;
        let native = self
            .native
            .get(&card.card_id)
            .map(|events| ledger(&card.card_id, events, now))
            .unwrap_or_default();
        let ended = card.ended.or_else(|| self.card_ended(&card.card_id));
        let (end, open) = match (native.last(), ended) {
            (Some(last), _) => {
                let still_open = matches!(self.native[&card.card_id].last(), Some(SpanEvent::Opened(_)));
                if still_open {
                    (now.max(start), true)
                } else {
                    (last.end.max(start), false)
                }
            }
            (None, Some(end)) => (end.max(start), false),
            (None, None) => (now.max(start), true),
        };
        let cut = native.first().map_or(end, |first| first.start.clamp(start, end));
        let mut raw = self.v1_spans(card, start, cut);
        raw.extend(native.into_iter().filter_map(|s| {
            let (from, to) = (s.start.max(cut), s.end.min(end));
            (to > from).then_some(Span {
                start: from,
                end: to,
                ..s
            })
        }));
        CardLedger {
            card_id: card.card_id.clone(),
            start,
            end,
            open,
            spans: raw,
        }
    }

    /// Spans from v1 events over `[start, end)`.
    fn v1_spans(&self, card: &CardFacts, start: TsUs, end: TsUs) -> Vec<Span> {
        let facts = self.facts(card);
        let mut state = State::default();
        let mut raw: Vec<Span> = Vec::new();
        let mut cursor = start;
        let push = |raw: &mut Vec<Span>, from: TsUs, to: TsUs, class: Class| {
            if to <= from {
                return;
            }
            let (kind, cause) = class.resolve(to.since(from));
            if let Some(last) = raw.last_mut()
                && last.kind == kind
                && last.cause == cause
                && last.end == from
            {
                last.end = to;
                return;
            }
            raw.push(Span {
                card_id: card.card_id.clone(),
                step_id: None,
                kind,
                cause,
                start: from,
                end: to,
            });
        };
        for rec in facts {
            if rec.ts > end {
                break;
            }
            if rec.ts > cursor {
                push(&mut raw, cursor, rec.ts, state.class());
                cursor = rec.ts;
            }
            state.apply(rec);
        }
        push(&mut raw, cursor, end, state.class());
        raw
    }

    /// Median and 90th percentile run time of succeeded steps per stage, from the history folded so far.
    pub fn estimates(&self) -> BTreeMap<String, StageEstimate> {
        let mut out = BTreeMap::new();
        for (stage, list) in &self.durations {
            if stage.is_empty() || list.is_empty() {
                continue;
            }
            let mut sorted = list.clone();
            sorted.sort_unstable();
            let at = |q: f64| {
                let index = ((sorted.len() as f64 - 1.0) * q).round() as usize;
                sorted[index.min(sorted.len() - 1)] as f64 / TsUs::SECOND as f64
            };
            out.insert(
                stage.clone(),
                StageEstimate {
                    count: sorted.len(),
                    median_s: at(0.5),
                    p90_s: at(0.9),
                },
            );
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
struct JobState {
    stage: String,
    machine: String,
    running: bool,
}

#[derive(Debug, Default)]
struct State {
    jobs: BTreeMap<String, JobState>,
    open_runs: BTreeSet<String>,
    ever_run: bool,
    last_status: Option<String>,
    recovering: Option<String>,
    external: Option<String>,
    owner: Option<String>,
}

/// What the state means, before the length of the interval is known.
enum Class {
    Span(SpanKind, String),
    /// A run is open and nothing queued or running: the controller's overhead if short, a gate if long.
    Idle,
}

impl Class {
    fn resolve(self, length_us: i64) -> (SpanKind, String) {
        match self {
            Class::Span(kind, cause) => (kind, cause),
            Class::Idle if length_us <= IDLE_CONTROLLER_US => (SpanKind::Controller, "dispatch".to_string()),
            Class::Idle => (SpanKind::WaitingOwner, "lane_gate".to_string()),
        }
    }
}

fn is_command_stage(stage: &str) -> bool {
    matches!(stage, "test" | "deploy")
}

impl State {
    fn apply(&mut self, rec: &Rec) {
        match &rec.fact {
            Fact::RunOpened => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.last_status = None;
            }
            Fact::RunReopened => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.last_status = None;
                self.owner = None;
            }
            Fact::RunEnded(status) => {
                self.open_runs.remove(&rec.run);
                self.ever_run = true;
                self.last_status = Some(status.clone());
                self.recovering = None;
                self.external = None;
                // v1 cancels what is still queued when a run ends; a running step reports its own end.
                self.jobs.retain(|_, job| job.running);
            }
            Fact::JobQueued { job, stage } => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.jobs.insert(
                    job.clone(),
                    JobState {
                        stage: stage.clone(),
                        machine: String::new(),
                        running: false,
                    },
                );
            }
            Fact::JobStarted { job, stage, machine } => {
                self.open_runs.insert(rec.run.clone());
                self.ever_run = true;
                self.recovering = None;
                self.external = None;
                self.jobs.insert(
                    job.clone(),
                    JobState {
                        stage: stage.clone(),
                        machine: machine.clone(),
                        running: true,
                    },
                );
            }
            Fact::JobEnded { job } => {
                self.jobs.remove(job);
            }
            Fact::JobRequeued { job } => {
                if let Some(state) = self.jobs.get_mut(job) {
                    state.running = false;
                } else {
                    self.jobs.insert(
                        job.clone(),
                        JobState {
                            stage: String::new(),
                            machine: String::new(),
                            running: false,
                        },
                    );
                }
            }
            Fact::RecoveryOpened(action) => self.recovering = Some(action.clone()),
            Fact::ExternalWait(cause) => self.external = Some(cause.clone()),
            Fact::ExternalWaitOver => self.external = None,
            Fact::OwnerWait(cause) => self.owner = Some(cause.clone()),
            Fact::OwnerWaitOver => self.owner = None,
            Fact::CardEnded => {}
        }
    }

    fn class(&self) -> Class {
        let running = |agent: bool| {
            self.jobs
                .values()
                .find(|j| j.running && j.stage != "merge" && is_command_stage(&j.stage) != agent)
        };
        if let Some(job) = running(true) {
            return Class::Span(SpanKind::ExecutingAgent, stage_at(job));
        }
        if let Some(job) = running(false) {
            return Class::Span(SpanKind::ExecutingCommand, stage_at(job));
        }
        if let Some(action) = &self.recovering {
            return Class::Span(SpanKind::Recovering, action.clone());
        }
        if let Some(job) = self.jobs.values().find(|j| j.stage == "merge") {
            let cause = if job.running { "integrating" } else { "waiting_turn" };
            return Class::Span(SpanKind::Landing, cause.to_string());
        }
        if !self.jobs.is_empty() {
            return Class::Span(SpanKind::Queued, "no_slot".to_string());
        }
        if !self.ever_run {
            return Class::Span(SpanKind::Queued, FROM_CREATION.to_string());
        }
        if let Some(cause) = &self.external {
            return Class::Span(SpanKind::WaitingExternal, cause.clone());
        }
        if let Some(cause) = &self.owner {
            return Class::Span(SpanKind::WaitingOwner, cause.clone());
        }
        if self.open_runs.is_empty() {
            let cause = match self.last_status.as_deref() {
                Some("completed") => "review",
                Some("blocked") => "blocked",
                Some("failed") => "failed",
                Some("cancelled") => "backlog",
                _ => "backlog",
            };
            return Class::Span(SpanKind::WaitingOwner, cause.to_string());
        }
        Class::Idle
    }
}

fn stage_at(job: &JobState) -> String {
    if job.machine.is_empty() {
        job.stage.clone()
    } else {
        format!("{}@{}", job.stage, job.machine)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    const T0: i64 = 1_800_000_000 * TsUs::SECOND;

    fn at(seconds: i64) -> TsUs {
        TsUs(T0 + seconds * TsUs::SECOND)
    }

    fn data(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    struct Feed {
        index: LedgerIndex,
        seq: i64,
    }

    impl Feed {
        fn new() -> Feed {
            Feed {
                index: LedgerIndex::new(),
                seq: 0,
            }
        }

        fn event(&mut self, seconds: i64, kind: &str, run: Option<&str>, body: Value) {
            self.seq += 1;
            self.index.ingest(at(seconds), self.seq, kind, run, &data(body));
        }
    }

    fn facts(created: i64, runs: &[&str]) -> CardFacts {
        CardFacts {
            card_id: "card-1".into(),
            run_ids: runs.iter().map(|r| r.to_string()).collect(),
            created: at(created),
            ended: None,
        }
    }

    fn kinds(ledger: &CardLedger) -> Vec<(&'static str, String, i64)> {
        ledger
            .spans
            .iter()
            .map(|s| (s.kind.as_str(), s.cause.clone(), s.micros() / TsUs::SECOND))
            .collect()
    }

    fn pipeline() -> Feed {
        let mut feed = Feed::new();
        feed.event(100, "run.created", Some("run-1"), json!({}));
        feed.event(
            100,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan"}),
        );
        feed.event(
            110,
            "job.started",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan", "machine": "host-a"}),
        );
        feed.event(
            200,
            "job.succeeded",
            Some("run-1"),
            json!({"job_id": "j1", "stage": "plan"}),
        );
        feed.event(
            201,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement"}),
        );
        feed.event(
            260,
            "job.started",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement", "machine": "host-a"}),
        );
        feed.event(
            1000,
            "job.succeeded",
            Some("run-1"),
            json!({"job_id": "j2", "stage": "implement"}),
        );
        feed.event(1010, "run.completed", Some("run-1"), json!({}));
        feed
    }

    #[test]
    fn a_card_that_never_ran_is_queued_from_its_creation() {
        let feed = Feed::new();
        let ledger = feed.index.card(&facts(0, &[]), at(500));
        assert_eq!(kinds(&ledger), [("queued", FROM_CREATION.to_string(), 500)]);
        assert!(ledger.open);
        assert_eq!(ledger.wall_us(), 500 * TsUs::SECOND);
    }

    #[test]
    fn a_pipeline_is_split_by_what_ran_and_sums_to_the_wall_clock() {
        let feed = pipeline();
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(1100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", FROM_CREATION.to_string(), 100),
                ("queued", "no_slot".to_string(), 10),
                ("executing.agent", "plan@host-a".to_string(), 90),
                ("controller", "dispatch".to_string(), 1),
                ("queued", "no_slot".to_string(), 59),
                ("executing.agent", "implement@host-a".to_string(), 740),
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "review".to_string(), 90),
            ]
        );
        let sum: i64 = ledger.spans.iter().map(Span::micros).sum();
        assert_eq!(sum, ledger.wall_us());
        assert_eq!(ledger.totals()[&SpanKind::ExecutingAgent], 830 * TsUs::SECOND);
    }

    #[test]
    fn a_finished_card_ends_where_its_events_say() {
        let mut feed = pipeline();
        feed.event(1020, "card.completed", Some("run-1"), json!({"card_id": "card-1"}));
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(9999));
        assert!(!ledger.open);
        assert_eq!(ledger.end, at(1020));
        assert_eq!(ledger.wall_us(), 1020 * TsUs::SECOND);
        // The card document can state the end too, and it wins.
        let mut with_doc = facts(0, &["run-1"]);
        with_doc.ended = Some(at(1015));
        assert_eq!(feed.index.card(&with_doc, at(9999)).end, at(1015));
    }

    #[test]
    fn command_stages_and_the_merge_have_their_own_kinds() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "t", "stage": "test"}));
        feed.event(
            5,
            "job.started",
            Some("r"),
            json!({"job_id": "t", "stage": "test", "machine": "host-a"}),
        );
        feed.event(65, "job.succeeded", Some("r"), json!({"job_id": "t", "stage": "test"}));
        feed.event(65, "job.queued", Some("r"), json!({"job_id": "m", "stage": "merge"}));
        feed.event(
            70,
            "job.started",
            Some("r"),
            json!({"job_id": "m", "stage": "merge", "machine": "host-a"}),
        );
        feed.event(
            80,
            "job.publication_pending",
            Some("r"),
            json!({"job_id": "m", "stage": "merge"}),
        );
        feed.event(200, "run.completed", Some("r"), json!({}));
        let mut card = facts(0, &["r"]);
        card.ended = Some(at(210));
        let ledger = feed.index.card(&card, at(300));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 5),
                ("executing.command", "test@host-a".to_string(), 60),
                ("landing", "waiting_turn".to_string(), 5),
                ("landing", "integrating".to_string(), 10),
                ("waiting.external", "pr_checks".to_string(), 120),
                ("waiting.owner", "review".to_string(), 10),
            ]
        );
    }

    #[test]
    fn recovery_outranks_queueing_until_the_next_step_starts() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "a", "stage": "implement"}));
        feed.event(
            1,
            "job.started",
            Some("r"),
            json!({"job_id": "a", "stage": "implement", "machine": "host-a"}),
        );
        feed.event(
            50,
            "job.failed",
            Some("r"),
            json!({"job_id": "a", "stage": "implement"}),
        );
        feed.event(50, "recovery.retry", Some("r"), json!({"job_id": "a"}));
        feed.event(
            50,
            "job.queued",
            Some("r"),
            json!({"job_id": "b", "stage": "implement"}),
        );
        feed.event(
            80,
            "job.started",
            Some("r"),
            json!({"job_id": "b", "stage": "implement", "machine": "host-b"}),
        );
        let ledger = feed.index.card(&facts(0, &["r"]), at(100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 1),
                ("executing.agent", "implement@host-a".to_string(), 49),
                ("recovering", "retry".to_string(), 30),
                ("executing.agent", "implement@host-b".to_string(), 20),
            ]
        );
    }

    #[test]
    fn a_blocked_run_waits_for_the_owner_until_it_is_retried() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(0, "job.queued", Some("r"), json!({"job_id": "a", "stage": "implement"}));
        feed.event(
            1,
            "job.started",
            Some("r"),
            json!({"job_id": "a", "stage": "implement", "machine": "m"}),
        );
        feed.event(
            10,
            "job.failed",
            Some("r"),
            json!({"job_id": "a", "stage": "implement"}),
        );
        feed.event(10, "run.blocked", Some("r"), json!({}));
        feed.event(4000, "run.retry_requested", Some("r"), json!({"job_id": "a"}));
        feed.event(
            4000,
            "job.queued",
            Some("r"),
            json!({"job_id": "b", "stage": "implement"}),
        );
        let ledger = feed.index.card(&facts(0, &["r"]), at(4100));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", "no_slot".to_string(), 1),
                ("executing.agent", "implement@m".to_string(), 9),
                ("waiting.owner", "blocked".to_string(), 3990),
                ("queued", "no_slot".to_string(), 100),
            ]
        );
    }

    #[test]
    fn a_pending_deploy_approval_is_an_owner_wait() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        feed.event(10, "approval.requested", Some("r"), json!({"approval_id": "x"}));
        feed.event(70, "approval.approved", Some("r"), json!({"approval_id": "x"}));
        let ledger = feed.index.card(&facts(0, &["r"]), at(75));
        assert_eq!(
            kinds(&ledger),
            [
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "approval".to_string(), 60),
                ("controller", "dispatch".to_string(), 5),
            ]
        );
    }

    #[test]
    fn a_long_idle_stretch_of_an_open_run_is_a_gate_not_the_controller() {
        let mut feed = Feed::new();
        feed.event(0, "run.created", Some("r"), json!({}));
        let ledger = feed.index.card(&facts(0, &["r"]), at(3600));
        assert_eq!(kinds(&ledger), [("waiting.owner", "lane_gate".to_string(), 3600)]);
    }

    #[test]
    fn answer_jobs_are_not_card_work() {
        let mut feed = pipeline();
        feed.event(
            1050,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "q", "stage": "answer"}),
        );
        feed.event(
            1060,
            "job.started",
            Some("run-1"),
            json!({"job_id": "q", "stage": "answer", "machine": "host-a"}),
        );
        let with = feed.index.card(&facts(0, &["run-1"]), at(1100));
        let without = pipeline().index.card(&facts(0, &["run-1"]), at(1100));
        assert_eq!(with.spans, without.spans);
    }

    #[test]
    fn two_runs_of_one_card_share_one_timeline() {
        let mut feed = Feed::new();
        feed.event(10, "run.created", Some("r1"), json!({}));
        feed.event(20, "run.cancelled", Some("r1"), json!({}));
        feed.event(500, "run.created", Some("r2"), json!({}));
        feed.event(500, "job.queued", Some("r2"), json!({"job_id": "a", "stage": "plan"}));
        let ledger = feed.index.card(&facts(0, &["r1", "r2"]), at(520));
        assert_eq!(
            kinds(&ledger),
            [
                ("queued", FROM_CREATION.to_string(), 10),
                ("controller", "dispatch".to_string(), 10),
                ("waiting.owner", "backlog".to_string(), 480),
                ("queued", "no_slot".to_string(), 20),
            ]
        );
    }

    #[test]
    fn clipping_keeps_only_the_window() {
        let feed = pipeline();
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(1100));
        let window = ledger.clipped(at(150), at(300));
        let total: i64 = window.iter().map(Span::micros).sum();
        assert_eq!(total, 150 * TsUs::SECOND);
        assert_eq!(window.first().map(|s| s.start), Some(at(150)));
        assert_eq!(window.last().map(|s| s.end), Some(at(300)));
    }

    #[test]
    fn envelopes_that_are_not_v1_events_move_only_the_sequence() {
        let mut index = LedgerIndex::new();
        let mut e = Envelope {
            seq: 7,
            v1_cursor: None,
            id: "evt-1".into(),
            ts: at(5),
            stream: "run:r".into(),
            stream_rev: 1,
            kind: "job.queued".into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 0,
            payload: json!({"run_id": "r", "data": {"job_id": "a", "stage": "plan"}}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        };
        index.ingest_envelope(&e);
        assert_eq!(index.last_seq, 7);
        assert!(index.by_run.is_empty());
        e.seq = 8;
        e.v1_cursor = Some(3);
        index.ingest_envelope(&e);
        assert_eq!(index.by_run["r"].len(), 1);
        // An envelope already folded is skipped.
        index.ingest_envelope(&e);
        assert_eq!(index.by_run["r"].len(), 1);
    }

    #[test]
    fn estimates_use_succeeded_steps_only() {
        let mut feed = Feed::new();
        for (i, seconds) in [60, 120, 180].into_iter().enumerate() {
            let job = format!("j{i}");
            let base = (i as i64) * 1000;
            feed.event(base, "run.created", Some("r"), json!({}));
            feed.event(
                base,
                "job.started",
                Some("r"),
                json!({"job_id": job, "stage": "implement", "machine": "m"}),
            );
            feed.event(
                base + seconds,
                "job.succeeded",
                Some("r"),
                json!({"job_id": job, "stage": "implement"}),
            );
        }
        feed.event(
            9000,
            "job.started",
            Some("r"),
            json!({"job_id": "bad", "stage": "implement", "machine": "m"}),
        );
        feed.event(
            9500,
            "job.failed",
            Some("r"),
            json!({"job_id": "bad", "stage": "implement"}),
        );
        let estimates = feed.index.estimates();
        let implement = &estimates["implement"];
        assert_eq!(implement.count, 3);
        assert_eq!(implement.median_s, 120.0);
        assert_eq!(implement.p90_s, 180.0);
    }

    /// A card's life driven through `spans_for` exactly as the engine drives it: every change is a decision whose
    /// events are folded into an overlay, the spans are derived from the view before and the overlay, and both are
    /// committed.
    struct Life {
        view: crate::view::MemView,
        log: Vec<SpanEvent>,
    }

    fn set(kind: EntityKind, id: &str, fields: Value) -> NewEvent {
        crate::view::fields_set(kind, id, data(fields), vec![])
    }

    const GIZMO: EntityKind = EntityKind::new("gizmo");

    impl Life {
        fn new() -> Life {
            Life {
                view: crate::view::MemView::new(),
                log: Vec::new(),
            }
        }

        fn decide(&mut self, seconds: i64, events: Vec<NewEvent>) {
            let mut after = crate::view::Overlay::new(&self.view);
            after.apply_events(&events);
            let spans = spans_for(&self.view, &after, &events, at(seconds));
            drop(after);
            for e in &spans {
                if let Event::Span(s) = &e.event {
                    self.log.push(s.clone());
                }
            }
            self.view.apply_events(&events);
            self.view.apply_events(&spans);
        }

        fn card(&mut self, seconds: i64, fields: Value) {
            let mut f = json!({"id": "card-1", "project": "demo", "title": "T", "description": "",
                "created_at": "2027-01-15T08:00:00Z"});
            for (k, v) in fields.as_object().into_iter().flatten() {
                f[k] = v.clone();
            }
            self.decide(seconds, vec![set(crate::entities::card::KIND, "card-1", f)]);
        }

        fn run(&mut self, seconds: i64, status: &str) {
            let f = json!({"id": "run-1", "card_id": "card-1", "project": "demo", "status": status});
            self.decide(seconds, vec![set(crate::entities::run::KIND, "run-1", f)]);
        }

        fn step(&mut self, seconds: i64, id: &str, stage: &str, status: &str, extra: Value) {
            let mut f = json!({"id": id, "run_id": "run-1", "project": "demo", "stage": stage, "status": status});
            for (k, v) in extra.as_object().into_iter().flatten() {
                f[k] = v.clone();
            }
            self.decide(seconds, vec![set(crate::entities::step::KIND, id, f)]);
        }

        fn spans(&self, now: i64) -> Vec<Span> {
            ledger("card-1", &self.log, at(now))
        }
    }

    #[test]
    fn spans_follow_a_card_by_precedence_and_queue_wait_starts_at_ready_at() {
        let mut life = Life::new();
        life.card(0, json!({"lane": "backlog"}));
        life.card(10, json!({"lane": "plan", "run_id": "run-1"}));
        life.run(10, "planning");
        life.step(10, "s1", "plan", "queued", json!({}));
        life.step(40, "s1", "plan", "running", json!({"machine": "m1"}));
        // A second step queued while the first runs: executing wins.
        life.step(50, "s2", "test", "queued", json!({}));
        life.step(100, "s1", "plan", "succeeded", json!({}));
        life.step(110, "s2", "test", "running", json!({"machine": "m2"}));
        life.step(130, "s2", "test", "queued", json!({"recovery_action": "retry"}));
        life.step(140, "s2", "test", "succeeded", json!({"recovery_action": "retry"}));
        life.step(140, "s3", "merge", "queued", json!({}));
        life.step(150, "s3", "merge", "running", json!({}));
        life.step(170, "s3", "merge", "succeeded", json!({}));
        life.run(170, "completed");
        life.card(200, json!({"lane": "done"}));
        let spans = life.spans(500);
        assert_eq!(gap_in(&spans), None);
        let shape: Vec<(SpanKind, &str, i64, i64)> = spans
            .iter()
            .map(|s| {
                (
                    s.kind,
                    s.cause.as_str(),
                    s.start.since(at(0)) / TsUs::SECOND,
                    s.end.since(at(0)) / TsUs::SECOND,
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (SpanKind::WaitingOwner, "backlog", 0, 10),
                (SpanKind::Queued, "no_slot", 10, 40),
                (SpanKind::ExecutingAgent, "plan@m1", 40, 100),
                (SpanKind::Queued, "no_slot", 100, 110),
                (SpanKind::ExecutingCommand, "test@m2", 110, 130),
                (SpanKind::Recovering, "retry", 130, 140),
                (SpanKind::Landing, "waiting_turn", 140, 150),
                (SpanKind::Landing, "integrating", 150, 170),
                (SpanKind::WaitingOwner, "completed", 170, 200),
            ]
        );
        // The card is over: no open span, and the spans sum to its wall-clock.
        let sum: i64 = spans.iter().map(Span::micros).sum();
        assert_eq!(sum, at(200).since(at(0)));
        let doc = life.view.entity(KIND, "card-1").unwrap();
        assert!(doc["open"].is_null());
        assert_eq!(doc["totals"]["queued"], json!(40 * TsUs::SECOND));
        assert_eq!(
            spans
                .iter()
                .filter(|s| s.kind == SpanKind::Queued && s.step_id.as_deref() == Some("s1"))
                .count(),
            1
        );
    }

    #[test]
    fn journaled_spans_take_over_from_the_v1_history() {
        let mut feed = Feed::new();
        feed.event(10, "run.created", Some("run-1"), json!({}));
        feed.event(
            10,
            "job.queued",
            Some("run-1"),
            json!({"job_id": "a", "stage": "implement"}),
        );
        // TimeLedger turned on at 60 s: the controller journals spans from there.
        let mut life = Life::new();
        life.card(60, json!({"lane": "plan", "run_id": "run-1"}));
        life.run(60, "implementing");
        life.step(60, "a", "implement", "running", json!({"machine": "m"}));
        for span in life.log.clone() {
            feed.index.ingest_span(span);
        }
        assert!(feed.index.has_native("card-1"));
        let ledger = feed.index.card(&facts(0, &["run-1"]), at(100));
        assert!(ledger.open);
        assert_eq!(gap_in(&ledger.spans), None);
        assert_eq!(ledger.spans.first().map(|s| s.start), Some(at(0)));
        assert_eq!(ledger.spans.iter().map(Span::micros).sum::<i64>(), ledger.wall_us());
        let last = ledger.spans.last().unwrap();
        assert_eq!(
            (last.kind, last.start, last.end),
            (SpanKind::ExecutingAgent, at(60), at(100))
        );
        // Before 60 s the v1 history says the card queued.
        assert!(
            ledger
                .spans
                .iter()
                .any(|s| s.kind == SpanKind::Queued && s.end <= at(60))
        );
    }

    #[test]
    fn a_landing_entry_names_the_landing_span_and_a_parked_one_waits_on_the_owner() {
        let mut life = Life::new();
        life.card(0, json!({"lane": "review", "run_id": "run-1"}));
        life.run(0, "verified");
        let entry = |state: &str, reason: Value| {
            set(
                crate::entities::landing::KIND,
                "land-1",
                json!({"id": "land-1", "card_id": "card-1", "target": "acme/demo#main", "state": state,
                    "park_reason": reason}),
            )
        };
        life.decide(10, vec![entry("queued", Value::Null)]);
        life.decide(20, vec![entry("testing", Value::Null)]);
        life.decide(30, vec![entry("waiting_checks", Value::Null)]);
        life.decide(40, vec![entry("parked", json!("destination.churn"))]);
        let spans = life.spans(50);
        assert_eq!(gap_in(&spans), None);
        let shape: Vec<(SpanKind, &str)> = spans.iter().map(|s| (s.kind, s.cause.as_str())).collect();
        assert_eq!(
            shape,
            [
                (SpanKind::Controller, "dispatch"),
                (SpanKind::Landing, "waiting_turn"),
                (SpanKind::Landing, "testing"),
                (SpanKind::Landing, "pr_checks"),
                (SpanKind::WaitingOwner, "destination.churn"),
            ]
        );
    }

    #[test]
    fn a_card_that_ends_and_is_reopened_has_two_lives() {
        let mut life = Life::new();
        life.card(0, json!({"lane": "plan"}));
        life.card(30, json!({"lane": "done"}));
        assert!(life.view.entity(KIND, "card-1").unwrap()["open"].is_null());
        life.card(100, json!({"lane": "plan"}));
        life.card(110, json!({"deleted_at": "2027-01-15T09:00:00Z"}));
        life.card(150, json!({"deleted_at": ""}));
        let spans = life.spans(170);
        let lives: Vec<(i64, i64)> = spans
            .iter()
            .map(|s| (s.start.since(at(0)) / TsUs::SECOND, s.end.since(at(0)) / TsUs::SECOND))
            .collect();
        assert_eq!(lives, [(0, 30), (100, 110), (150, 170)]);
        for life in [&spans[0..1], &spans[1..2], &spans[2..3]] {
            assert_eq!(gap_in(life), None);
        }
    }

    #[test]
    fn open_waits_are_the_owners_or_the_worlds() {
        let mut life = Life::new();
        life.card(0, json!({"lane": "plan", "run_id": "run-1"}));
        life.run(0, "parked");
        let wait = |id: &str, clears_by: &str, stop: Value| {
            set(
                crate::entities::wait::KIND,
                id,
                json!({"id": id, "run_id": "run-1", "kind": "external", "clears_by": clears_by,
                    "status": "open", "stop": stop}),
            )
        };
        life.decide(5, vec![wait("w1", "poll", Value::Null)]);
        life.decide(
            20,
            vec![set(crate::entities::wait::KIND, "w1", json!({"status": "cleared"}))],
        );
        life.decide(30, vec![wait("w2", "owner", json!({"class": "decide"}))]);
        let spans = life.spans(60);
        assert_eq!(gap_in(&spans), None);
        let kinds: Vec<(SpanKind, &str)> = spans.iter().map(|s| (s.kind, s.cause.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (SpanKind::WaitingOwner, "parked"),
                (SpanKind::WaitingExternal, "external"),
                (SpanKind::WaitingOwner, "parked"),
                (SpanKind::WaitingOwner, "decide"),
            ]
        );
        assert_eq!(spans.last().unwrap().end, at(60), "the open span runs to now");
    }

    #[test]
    fn a_family_the_ledger_has_never_seen_is_followed_through_its_run() {
        let mut life = Life::new();
        life.card(0, json!({"lane": "plan", "run_id": "run-1"}));
        life.run(0, "planning");
        life.step(0, "s1", "implement", "queued", json!({}));
        let before = life.log.len();
        // A gizmo that names only a step: the ledger finds the card through the step's run, sees no change, and
        // writes nothing.
        life.decide(5, vec![set(GIZMO, "g1", json!({"step_id": "s1"}))]);
        assert_eq!(life.log.len(), before);
        // A gizmo decision that also starts the step: the change is seen.
        life.decide(
            9,
            vec![
                set(GIZMO, "g1", json!({"run_id": "run-1", "phase": 2})),
                set(
                    crate::entities::step::KIND,
                    "s1",
                    json!({"status": "running", "machine": "m"}),
                ),
            ],
        );
        let spans = life.spans(12);
        assert_eq!(gap_in(&spans), None);
        assert_eq!(spans.last().map(|s| s.kind), Some(SpanKind::ExecutingAgent));
        assert_eq!(spans.iter().map(Span::micros).sum::<i64>(), at(12).since(at(0)));
    }

    #[test]
    fn weekly_buckets_split_at_monday_and_feed_the_metrics() {
        // A Sunday 23:00 UTC; the span runs two hours, into Monday.
        let monday = week_of(at(0));
        let next = TsUs(monday.0 + 7 * DAY_US);
        let sunday_23 = TsUs(next.0 - 3600 * TsUs::SECOND);
        let mut doc = EntityDoc {
            kind: KIND,
            id: "card-1".into(),
            rev: 0,
            status: None,
            doc: json!({}),
        };
        let close = |kind: &str, cause: &str, start: TsUs, end: TsUs| {
            SpanEvent::Closed(SpanClosed {
                card_id: "card-1".into(),
                step_id: None,
                kind: kind.into(),
                cause: cause.into(),
                start,
                end,
            })
        };
        apply(
            &mut doc,
            &close("queued", "no_slot", sunday_23, TsUs(next.0 + 3600 * TsUs::SECOND)),
        );
        apply(
            &mut doc,
            &close(
                "executing.agent",
                "plan@m",
                TsUs(next.0 + 3600 * TsUs::SECOND),
                TsUs(next.0 + 7200 * TsUs::SECOND),
            ),
        );
        let docs = [doc.doc.clone()];
        let first = metrics(&docs, monday, next);
        assert_eq!(first.wall_us, 3600 * TsUs::SECOND);
        assert_eq!(first.counts.get(&SpanKind::Queued), Some(&1));
        let second = metrics(&docs, next, TsUs(next.0 + 7 * DAY_US));
        assert_eq!(second.wall_us, 7200 * TsUs::SECOND);
        assert_eq!(
            second.causes(SpanKind::Queued).get("no_slot"),
            Some(&(3600 * TsUs::SECOND))
        );
        assert_eq!(second.flow_efficiency(), Some(0.5));
        assert_eq!(second.cards, 1);
        // An open span counts up to now.
        apply(
            &mut doc,
            &SpanEvent::Opened(SpanOpened {
                card_id: "card-1".into(),
                step_id: None,
                kind: "waiting.owner".into(),
                cause: "decide".into(),
                start: TsUs(next.0 + 7200 * TsUs::SECOND),
            }),
        );
        let open = metrics(&[doc.doc.clone()], next, TsUs(next.0 + 9000 * TsUs::SECOND));
        assert_eq!(open.wall_us, 9000 * TsUs::SECOND);
        assert_eq!(open.owner_waits(), 1);
        // Only the latest weeks are kept.
        for w in 0..(KEEP_WEEKS as i64 + 3) {
            let s = TsUs(next.0 + (w + 1) * 7 * DAY_US);
            apply(&mut doc, &close("queued", "no_slot", s, TsUs(s.0 + 1)));
        }
        assert_eq!(doc.doc["weeks"].as_object().unwrap().len(), KEEP_WEEKS);
    }

    #[test]
    fn breaches_name_the_objectives_a_week_broke() {
        let mut m = Metrics::default();
        assert!(breaches(&m).is_empty(), "no data breaks nothing");
        m.cards = 1;
        m.add(SpanKind::WaitingOwner, "decide", 80);
        m.add(SpanKind::ExecutingAgent, "plan@m", 20);
        *m.counts.entry(SpanKind::WaitingOwner).or_insert(0) += 3;
        let names: Vec<&str> = breaches(&m).iter().map(|b| b.objective).collect();
        assert_eq!(names, ["owner_wait_share", "owner_waits_per_card"]);
        m.add(SpanKind::Unattributed, "", 1);
        assert!(breaches(&m).iter().any(|b| b.objective == "unattributed_time"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Arbitrary changes to a card, its run, its steps, its waits and a family the ledger does not know: the
        /// spans stay gapless from the first, sum to the card's wall-clock, and are never unattributed.
        #[test]
        fn spans_are_gapless_whatever_happens(ops in proptest::collection::vec((0u8..9, 0u8..4, 1i64..50), 1..40)) {
            let mut life = Life::new();
            life.card(0, json!({"lane": "plan", "run_id": "run-1"}));
            let mut now = 0;
            let statuses = ["queued", "running", "succeeded", "failed"];
            let stages = ["plan", "implement", "test", "merge"];
            // The card never ends here: an ended and reopened card has two lives (a test of its own).
            let lanes = ["plan", "review", "backlog", "test"];
            let runs = ["planning", "landing", "blocked", "parked"];
            for (op, pick, dt) in ops {
                now += dt;
                let i = pick as usize;
                match op {
                    0 => life.run(now, runs[i]),
                    1 | 2 => life.step(now, &format!("s{i}"), stages[i], statuses[(i + op as usize) % 4], json!({})),
                    3 => life.step(now, "s0", "plan", "queued", json!({"recovery_action": "repair"})),
                    4 => life.card(now, json!({"lane": lanes[i]})),
                    5 => life.decide(now, vec![set(crate::entities::wait::KIND, "w", json!({"id": "w", "run_id": "run-1",
                        "kind": "timer", "clears_by": if i.is_multiple_of(2) { "owner" } else { "timer" },
                        "status": if i < 2 { "open" } else { "cleared" }}))]),
                    6 => life.decide(now, vec![set(GIZMO, &format!("g{i}"), json!({"run_id": "run-1", "n": now}))]),
                    7 => life.card(now, json!({"deleted_at": "", "lane": lanes[i]})),
                    _ => life.decide(now, vec![set(GIZMO, "g", json!({"card_id": "card-1"}))]),
                }
            }
            let spans = life.spans(now + 5);
            prop_assert_eq!(gap_in(&spans), None);
            prop_assert!(!spans.is_empty());
            prop_assert_eq!(spans[0].start, at(0));
            let sum: i64 = spans.iter().map(Span::micros).sum();
            prop_assert_eq!(sum, spans.last().unwrap().end.since(at(0)));
            let open = life.view.entity(KIND, "card-1").and_then(|d| d.get("open").cloned()).is_some_and(|o| !o.is_null());
            if open {
                prop_assert_eq!(spans.last().unwrap().end, at(now + 5));
            }
        }
    }

    const KINDS: [&str; 14] = [
        "run.created",
        "run.completed",
        "run.blocked",
        "run.retry_requested",
        "job.queued",
        "job.started",
        "job.succeeded",
        "job.failed",
        "job.lease_expired",
        "job.failover_queued",
        "job.publication_pending",
        "recovery.retry",
        "publication.waiting",
        "approval.requested",
    ];

    proptest! {
        /// However the events arrive, a card's spans are gapless and sum to its wall-clock, with nothing
        /// unattributed.
        #[test]
        fn spans_are_gapless_and_sum_to_the_wall_clock(
            events in proptest::collection::vec((0i64..4000, 0usize..KINDS.len(), 0usize..4, 0usize..4), 0..60),
            created in 0i64..500,
            span in 1i64..6000,
            ended in proptest::option::of(0i64..6000),
        ) {
            let stages = ["plan", "implement", "test", "merge"];
            let mut feed = Feed::new();
            for (seconds, kind, job, stage) in events {
                feed.event(
                    seconds,
                    KINDS[kind],
                    Some("r"),
                    json!({"job_id": format!("j{job}"), "stage": stages[stage], "machine": "m"}),
                );
            }
            let mut card = facts(created, &["r"]);
            card.ended = ended.map(at);
            let ledger = feed.index.card(&card, at(created + span));
            let sum: i64 = ledger.spans.iter().map(Span::micros).sum();
            prop_assert_eq!(sum, ledger.wall_us());
            let mut cursor = ledger.start;
            for s in &ledger.spans {
                prop_assert_eq!(s.start, cursor);
                prop_assert!(s.end > s.start);
                prop_assert!(s.kind != SpanKind::Unattributed);
                cursor = s.end;
            }
            if !ledger.spans.is_empty() {
                prop_assert_eq!(cursor, ledger.end);
            }
        }
    }
}
