//! Invariants the simulator checks after every action (`ARCHITECTURE.md` 4.14, 7.4).
//!
//! An invariant judges the world against facts no decider sees: the interval every lease grant was live for, the
//! forge's real head when a step was marked done, every budget a card carried, and every usage report a provider
//! really produced. The built-ins:
//!
//! - [`OneLiveLease`]: at most one live lease per step (fencing).
//! - [`DoneWithProof`]: a step is done only with proof for the exact head the forge has.
//! - [`BudgetsOnlyIncrease`]: a card's caps never go down.
//! - [`CapsNeedBudgetStop`]: a card's metered spend and active time never pass their caps without a budget stop.
//! - [`BudgetIdentity`]: every metered usage label was produced exactly once and is counted exactly once, so the
//!   metered totals are the sum of what providers reported (the ledger rule of Harness², `ARCHITECTURE.md` 7.4).
//! - [`RebuiltEqualsLive`]: folding the log again from nothing gives the live documents.
//! - [`GaplessSpans`]: every card's journaled spans are gapless and never unattributed (`TimeLedger`).
//!
//! Budget fields: v1 has no card budgets, and the packages that add them (P4-02, P5-02) have not named their fields
//! yet, so the simulator fixes the shape its stubbed deciders write and these invariants read, in the constants
//! below. A package that adds the real fields changes the constants and [`Caps::of`] and [`Metered::of`] only.

use std::collections::BTreeSet;
use std::fmt;

use kordlet_domain::entities::card;
use kordlet_types::TsUs;
use serde_json::Value;

use crate::world::World;

/// The card field holding the caps.
pub const BUDGET: &str = "budget";
/// The spend cap inside [`BUDGET`], in micro-USD.
pub const SPEND_CAP: &str = "spend_cap_micro_usd";
/// The active-time cap inside [`BUDGET`], in microseconds.
pub const ACTIVE_CAP: &str = "active_cap_us";
/// The card field holding what was metered.
pub const METERED: &str = "metered";
/// Metered spend inside [`METERED`], in micro-USD.
pub const SPEND: &str = "spend_micro_usd";
/// Metered active time inside [`METERED`], in microseconds.
pub const ACTIVE: &str = "active_us";
/// The usage labels counted so far, inside [`METERED`].
pub const LABELS: &str = "labels";
/// The card field a budget stop writes; any non-null value is a stop.
pub const BUDGET_STOP: &str = "budget_stop";

/// A card's caps; `None` is no cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Caps {
    pub spend_micro_usd: Option<u64>,
    pub active_us: Option<u64>,
}

impl Caps {
    /// The caps of a card document.
    pub fn of(card: &Value) -> Caps {
        let budget = card.get(BUDGET);
        let cap = |key: &str| budget.and_then(|b| b.get(key)).and_then(Value::as_u64);
        Caps {
            spend_micro_usd: cap(SPEND_CAP),
            active_us: cap(ACTIVE_CAP),
        }
    }
}

/// What a card has metered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Metered {
    pub spend_micro_usd: u64,
    pub active_us: u64,
    pub labels: Vec<String>,
}

impl Metered {
    /// The metered usage of a card document.
    pub fn of(card: &Value) -> Metered {
        let metered = card.get(METERED);
        let amount = |key: &str| metered.and_then(|m| m.get(key)).and_then(Value::as_u64).unwrap_or(0);
        let labels = metered
            .and_then(|m| m.get(LABELS))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        Metered {
            spend_micro_usd: amount(SPEND),
            active_us: amount(ACTIVE),
            labels,
        }
    }
}

/// A failed invariant: which, why, and where in the run.
#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    pub invariant: &'static str,
    pub detail: String,
    /// The world's time when it was found.
    pub at: TsUs,
    /// The last committed event when it was found.
    pub seq: i64,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at seq {}: {}", self.invariant, self.seq, self.detail)
    }
}

/// A property the world must keep.
pub trait Invariant {
    /// A short name for reports.
    fn name(&self) -> &'static str;
    /// Checks the world.
    fn check(&self, world: &World) -> Result<(), Violation>;
    /// Whether it is cheap enough to run after every action; the others run at checkpoints, restarts and the end.
    fn every_step(&self) -> bool {
        true
    }
}

/// A violation of `invariant` found in `world`.
pub fn violation(invariant: &'static str, world: &World, detail: String) -> Violation {
    Violation {
        invariant,
        detail,
        at: world.now(),
        seq: world.log().last().map_or(0, |e| e.seq),
    }
}

/// The built-in invariants.
pub fn builtins() -> Vec<Box<dyn Invariant>> {
    vec![
        Box::new(OneLiveLease),
        Box::new(DoneWithProof),
        Box::new(BudgetsOnlyIncrease),
        Box::new(CapsNeedBudgetStop),
        Box::new(BudgetIdentity),
        Box::new(RebuiltEqualsLive),
        Box::new(GaplessSpans),
    ]
}

/// At most one live lease per step: a grant made while another grant of the same step is still live means two
/// workers may both act on the step.
#[derive(Debug, Clone, Copy, Default)]
pub struct OneLiveLease;

impl Invariant for OneLiveLease {
    fn name(&self) -> &'static str {
        "one_live_lease"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        let now = world.now();
        let mut live = BTreeSet::new();
        for grant in world.grants().iter().filter(|g| g.live_at(now)) {
            if !live.insert(grant.step.as_str()) {
                let holders: Vec<String> = world
                    .grants()
                    .iter()
                    .filter(|g| g.step == grant.step && g.live_at(now))
                    .map(|g| format!("{} (attempt {})", g.worker.as_deref().unwrap_or("?"), g.attempt))
                    .collect();
                return Err(violation(
                    self.name(),
                    world,
                    format!("step {} has live leases held by {}", grant.step, holders.join(", ")),
                ));
            }
        }
        Ok(())
    }
}

/// A step is done only with proof for the exact head the forge had when it was marked done.
#[derive(Debug, Clone, Copy, Default)]
pub struct DoneWithProof;

impl Invariant for DoneWithProof {
    fn name(&self) -> &'static str {
        "done_with_proof"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        for record in world.done_records() {
            let fail = |why: String| {
                Err(violation(
                    self.name(),
                    world,
                    format!("step {} done at seq {}: {why}", record.step, record.seq),
                ))
            };
            let (Some(target), Some(head)) = (&record.proof_target, &record.proof_head) else {
                return fail("no proof".into());
            };
            if record.forge_head.as_deref() != Some(head.as_str()) {
                return fail(format!(
                    "proof for head {head} but {target} was at {}",
                    record.forge_head.as_deref().unwrap_or("nothing")
                ));
            }
        }
        Ok(())
    }
}

/// A card's caps only rise: a cap that once allowed some spend never allows less later. Removing a cap is a rise.
#[derive(Debug, Clone, Copy, Default)]
pub struct BudgetsOnlyIncrease;

impl Invariant for BudgetsOnlyIncrease {
    fn name(&self) -> &'static str {
        "budgets_only_increase"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        for (card, history) in world.caps_history() {
            for pair in history.windows(2) {
                let lowered = |old: Option<u64>, new: Option<u64>| matches!((old, new), (Some(o), Some(n)) if n < o);
                if lowered(pair[0].spend_micro_usd, pair[1].spend_micro_usd)
                    || lowered(pair[0].active_us, pair[1].active_us)
                {
                    return Err(violation(
                        self.name(),
                        world,
                        format!("card {card} caps went from {:?} to {:?}", pair[0], pair[1]),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A card's metered spend and active time never pass their caps unless the card carries a budget stop.
#[derive(Debug, Clone, Copy, Default)]
pub struct CapsNeedBudgetStop;

impl Invariant for CapsNeedBudgetStop {
    fn name(&self) -> &'static str {
        "caps_need_budget_stop"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        for doc in world.docs_of(&card::KIND) {
            let caps = Caps::of(&doc.doc);
            let metered = Metered::of(&doc.doc);
            let over = |cap: Option<u64>, used: u64| cap.is_some_and(|c| used > c);
            let passed = over(caps.spend_micro_usd, metered.spend_micro_usd) || over(caps.active_us, metered.active_us);
            let stopped = doc.doc.get(BUDGET_STOP).is_some_and(|v| !v.is_null());
            if passed && !stopped {
                return Err(violation(
                    self.name(),
                    world,
                    format!(
                        "card {} metered {} micro-USD and {} us against caps {:?} with no budget stop",
                        doc.id, metered.spend_micro_usd, metered.active_us, caps
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Every label a card counted was produced exactly once by a provider for that card, is counted once, and the
/// metered totals are exactly the sum of the counted reports. A duplicate label is double counting; a total that
/// differs from the sum is spend counted under no label, or a label counted with the wrong amount.
#[derive(Debug, Clone, Copy, Default)]
pub struct BudgetIdentity;

impl Invariant for BudgetIdentity {
    fn name(&self) -> &'static str {
        "budget_identity"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        for doc in world.docs_of(&card::KIND) {
            let metered = Metered::of(&doc.doc);
            let fail = |why: String| Err(violation(self.name(), world, format!("card {}: {why}", doc.id)));
            let mut seen = BTreeSet::new();
            let (mut spend, mut active) = (0u64, 0u64);
            for label in &metered.labels {
                if !seen.insert(label.as_str()) {
                    return fail(format!("label {label} counted twice"));
                }
                let Some(usage) = world.usage().get(label) else {
                    return fail(format!("label {label} was never produced"));
                };
                if usage.card != doc.id {
                    return fail(format!("label {label} belongs to card {}", usage.card));
                }
                spend = spend.saturating_add(usage.spend_micro_usd);
                active = active.saturating_add(usage.active_us);
            }
            if (spend, active) != (metered.spend_micro_usd, metered.active_us) {
                return fail(format!(
                    "metered {} micro-USD and {} us but the counted labels sum to {spend} and {active}",
                    metered.spend_micro_usd, metered.active_us
                ));
            }
        }
        Ok(())
    }
}

/// Folding the log again from nothing gives exactly the live documents, in the same order.
#[derive(Debug, Clone, Copy, Default)]
pub struct RebuiltEqualsLive;

impl Invariant for RebuiltEqualsLive {
    fn name(&self) -> &'static str {
        "rebuilt_equals_live"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        let rebuilt = world.rebuild().map_err(|e| violation(self.name(), world, e))?;
        if rebuilt.len() != world.docs().len() {
            return Err(violation(
                self.name(),
                world,
                format!("{} documents rebuilt, {} live", rebuilt.len(), world.docs().len()),
            ));
        }
        for (rebuilt, live) in rebuilt.iter().zip(world.docs()) {
            if rebuilt != live {
                return Err(violation(
                    self.name(),
                    world,
                    format!(
                        "{} {} differs: rebuilt rev {}, live rev {}",
                        live.kind, live.id, rebuilt.rev, live.rev
                    ),
                ));
            }
        }
        Ok(())
    }
    fn every_step(&self) -> bool {
        false
    }
}

/// Every card's journaled spans are gapless (`ARCHITECTURE.md` 4.13): a span opens only when none is open; a close
/// names the open span and ends no earlier than it started; a span that opens in the same commit as the close before
/// it starts where that one ended; no span is `unattributed`. The only gap is a card that ended (its span closed and
/// none opened with it) and was reopened later: the time it was over is not its time. With `TimeLedger` off the log
/// has no spans and the check is empty.
#[derive(Debug, Clone, Copy, Default)]
pub struct GaplessSpans;

impl Invariant for GaplessSpans {
    fn name(&self) -> &'static str {
        "gapless_spans"
    }
    fn check(&self, world: &World) -> Result<(), Violation> {
        use std::collections::BTreeMap;

        use kordlet_types::Event;
        use kordlet_types::events::span::{SpanClosed, SpanEvent, SpanOpened};

        let mut open: BTreeMap<String, SpanOpened> = BTreeMap::new();
        let mut closed: BTreeMap<String, (i64, SpanClosed)> = BTreeMap::new();
        let fail = |detail: String| Err(violation("gapless_spans", world, detail));
        for e in world.log().iter().filter(|e| e.kind.starts_with("span.")) {
            let Ok(Event::Span(span)) = Event::decode(&e.kind, e.ver, &e.payload) else {
                return fail(format!("seq {}: {} does not decode", e.seq, e.kind));
            };
            match span {
                SpanEvent::Opened(o) => {
                    if o.kind == "unattributed" {
                        return fail(format!("seq {}: card {} has unattributed time", e.seq, o.card_id));
                    }
                    if open.contains_key(&o.card_id) {
                        return fail(format!("seq {}: card {} opened a second span", e.seq, o.card_id));
                    }
                    if let Some((seq, c)) = closed.get(&o.card_id) {
                        let same_commit = *seq + 1 == e.seq;
                        if (same_commit && o.start != c.end) || o.start < c.end {
                            return fail(format!(
                                "seq {}: card {} span starts at {} after one that ended at {}",
                                e.seq, o.card_id, o.start.0, c.end.0
                            ));
                        }
                    }
                    open.insert(o.card_id.clone(), o);
                }
                SpanEvent::Closed(c) => {
                    let Some(o) = open.remove(&c.card_id) else {
                        return fail(format!(
                            "seq {}: card {} closed a span that is not open",
                            e.seq, c.card_id
                        ));
                    };
                    if (o.kind.as_str(), o.cause.as_str(), o.start) != (c.kind.as_str(), c.cause.as_str(), c.start)
                        || c.end < c.start
                    {
                        return fail(format!(
                            "seq {}: card {} closed {} {} but {} {} was open",
                            e.seq, c.card_id, c.kind, c.start.0, o.kind, o.start.0
                        ));
                    }
                    closed.insert(c.card_id.clone(), (e.seq, c));
                }
            }
        }
        Ok(())
    }
    fn every_step(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use kordlet_domain::config::Config;
    use kordlet_domain::engine::{Decision, LeaseOp};
    use kordlet_domain::entities::step;
    use kordlet_domain::view::fields_set;
    use kordlet_types::{Flags, LeaseState, NewEvent};
    use serde_json::{Map, json};

    use super::*;
    use crate::clock::{DEFAULT_START, SimClock};
    use crate::world::Usage;

    fn world() -> World {
        World::new(SimClock::new(DEFAULT_START), Config::default(), Flags::none())
    }

    fn put(kind: kordlet_types::EntityKind, id: &str, value: Value) -> NewEvent {
        fields_set(kind, id, value.as_object().cloned().unwrap_or_default(), Vec::new())
    }

    fn grant(w: &mut World, step: &str, attempt: i64) {
        let now = u64::try_from(w.now().0).unwrap();
        let mut d = Decision::empty();
        d.leases.push(LeaseOp::Put(LeaseState {
            step: step.into(),
            attempt,
            token_hash: vec![attempt as u8],
            lease_until_us: now + 60_000_000,
            last_beat_us: now,
        }));
        w.commit(&d).unwrap();
    }

    #[test]
    fn a_second_live_grant_breaks_fencing_and_an_expired_one_does_not() {
        let mut w = world();
        grant(&mut w, "job-1", 1);
        assert!(OneLiveLease.check(&w).is_ok());
        grant(&mut w, "job-1", 2);
        let v = OneLiveLease.check(&w).unwrap_err();
        assert_eq!(v.invariant, "one_live_lease");
        assert!(v.detail.contains("job-1"), "{v}");
        let mut w = world();
        grant(&mut w, "job-1", 1);
        w.clock().advance(60_000_000);
        grant(&mut w, "job-1", 2);
        assert!(OneLiveLease.check(&w).is_ok(), "the first grant had expired");
        grant(&mut w, "job-2", 1);
        assert!(OneLiveLease.check(&w).is_ok(), "other steps are independent");
    }

    #[test]
    fn done_needs_proof_for_the_forge_head() {
        let mut w = world();
        w.set_forge_head("t", "aaa").unwrap();
        w.commit_events(vec![put(
            step::KIND,
            "job-1",
            json!({"status": "done", "result": {"proof": {"target": "t", "head": "aaa"}}}),
        )])
        .unwrap();
        assert!(DoneWithProof.check(&w).is_ok());
        w.set_forge_head("t", "bbb").unwrap();
        assert!(
            DoneWithProof.check(&w).is_ok(),
            "a later move does not undo a proven done"
        );
        w.commit_events(vec![put(
            step::KIND,
            "job-2",
            json!({"status": "done", "result": {"proof": {"target": "t", "head": "aaa"}}}),
        )])
        .unwrap();
        assert!(DoneWithProof.check(&w).unwrap_err().detail.contains("bbb"));
        let mut w = world();
        w.commit_events(vec![put(step::KIND, "job-1", json!({"status": "done"}))])
            .unwrap();
        assert!(DoneWithProof.check(&w).unwrap_err().detail.contains("no proof"));
    }

    #[test]
    fn caps_may_rise_or_go_but_never_fall() {
        let mut w = world();
        let caps = |spend: u64| json!({BUDGET: {SPEND_CAP: spend, ACTIVE_CAP: 10}});
        w.commit_events(vec![put(card::KIND, "card-1", caps(100))]).unwrap();
        w.commit_events(vec![put(card::KIND, "card-1", caps(200))]).unwrap();
        w.commit_events(vec![put(card::KIND, "card-1", json!({"title": "same caps"}))])
            .unwrap();
        assert_eq!(w.caps_history()["card-1"].len(), 2);
        assert!(BudgetsOnlyIncrease.check(&w).is_ok());
        w.commit_events(vec![fields_set(card::KIND, "card-1", Map::new(), vec![BUDGET.into()])])
            .unwrap();
        assert!(BudgetsOnlyIncrease.check(&w).is_ok(), "no cap at all is a rise");
        w.commit_events(vec![put(card::KIND, "card-1", caps(300))]).unwrap();
        w.commit_events(vec![put(card::KIND, "card-1", caps(150))]).unwrap();
        assert!(BudgetsOnlyIncrease.check(&w).unwrap_err().detail.contains("card-1"));
    }

    #[test]
    fn passing_a_cap_needs_a_budget_stop() {
        let mut w = world();
        let card = |spend: u64, active: u64, stop: Value| {
            json!({BUDGET: {SPEND_CAP: 100, ACTIVE_CAP: 1000}, METERED: {SPEND: spend, ACTIVE: active, LABELS: []},
                BUDGET_STOP: stop})
        };
        w.commit_events(vec![put(card::KIND, "card-1", card(100, 1000, Value::Null))])
            .unwrap();
        assert!(CapsNeedBudgetStop.check(&w).is_ok(), "reaching a cap is not passing it");
        w.commit_events(vec![put(card::KIND, "card-1", card(101, 0, Value::Null))])
            .unwrap();
        assert!(CapsNeedBudgetStop.check(&w).is_err());
        w.commit_events(vec![put(card::KIND, "card-1", card(0, 1001, Value::Null))])
            .unwrap();
        assert!(CapsNeedBudgetStop.check(&w).is_err());
        w.commit_events(vec![put(
            card::KIND,
            "card-1",
            card(500, 5000, json!({"reason": "spend"})),
        )])
        .unwrap();
        assert!(CapsNeedBudgetStop.check(&w).is_ok());
    }

    #[test]
    fn metered_totals_are_the_sum_of_labels_produced_once() {
        let mut w = world();
        for (label, card) in [("a", "card-1"), ("b", "card-1"), ("c", "card-2")] {
            let usage = Usage {
                card: card.into(),
                spend_micro_usd: 10,
                active_us: 1,
            };
            w.record_usage(label, usage).unwrap();
        }
        let metered =
            |spend: u64, active: u64, labels: Value| json!({METERED: {SPEND: spend, ACTIVE: active, LABELS: labels}});
        w.commit_events(vec![put(card::KIND, "card-1", metered(20, 2, json!(["a", "b"])))])
            .unwrap();
        assert!(BudgetIdentity.check(&w).is_ok());
        for (bad, why) in [
            (metered(30, 3, json!(["a", "b", "a"])), "twice"),
            (metered(10, 1, json!(["z"])), "never produced"),
            (metered(10, 1, json!(["c"])), "belongs to card card-2"),
            (metered(25, 2, json!(["a", "b"])), "sum to 20"),
        ] {
            w.commit_events(vec![put(card::KIND, "card-1", bad)]).unwrap();
            let v = BudgetIdentity.check(&w).unwrap_err();
            assert!(v.detail.contains(why), "{why}: {v}");
        }
    }

    #[test]
    fn rebuilt_state_matches_and_a_tampered_log_does_not() {
        let mut w = world();
        w.commit_events(vec![put(step::KIND, "job-1", json!({"status": "queued"}))])
            .unwrap();
        assert!(RebuiltEqualsLive.check(&w).is_ok());
        assert!(!RebuiltEqualsLive.every_step());
        let mut tampered = w.clone();
        tampered.tamper_last_payload(json!({"kind": "step", "id": "job-1", "set": {"status": "done"}, "unset": []}));
        assert!(
            RebuiltEqualsLive
                .check(&tampered)
                .unwrap_err()
                .detail
                .contains("chain hash")
        );
        let mut drifted = w.clone();
        drifted.tamper_live_doc(&step::KIND, "job-1", json!({"status": "done"}));
        assert!(RebuiltEqualsLive.check(&drifted).unwrap_err().detail.contains("job-1"));
    }

    #[test]
    fn builtins_have_distinct_names_and_violations_display() {
        let mut names: Vec<_> = builtins().iter().map(|i| i.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 7);
        let v = violation("x", &world(), "why".into());
        assert_eq!(v.to_string(), "x at seq 0: why");
    }
}
