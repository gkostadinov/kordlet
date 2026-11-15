//! The canary (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! A variant that passed the gate is promoted (the scope's pointer moves to it, `reason: promoted`, journaled) and
//! then serves only a slice of new cards for its canary window: [`CANARY_PCT`] of the cards in its scope, chosen by
//! hash of the card id, while the rest keep the champion before it. A card keeps the kit it started with: the
//! assignment is made once, at the card's first step, and recorded, so a promotion, a graduation or a rollback never
//! switches a card mid-flight.
//!
//! The canary graduates to every new card after [`CANARY_CARDS`] candidate cards, or after [`CANARY_DAYS`] days with
//! at least [`CANARY_MIN_CARDS`] of them, without a monitor trip, and then stays on probation for [`PROBATION_CARDS`]
//! more candidate cards with the monitors still armed against the pre-promotion baseline (`crate::monitor`). Time
//! alone is no evidence: a canary with fewer cards keeps running on its slice, and one that still has too few after
//! [`CANARY_MAX_DAYS`] days rolls back. A trip at any point before it settles rolls the pointer back in one journaled
//! move (`crate::rollback`). A scope whose promotions are paused (the sealed audit failed) starts no canary, and a
//! scope runs one rollout at a time.
//!
//! The live champion pointer is the truth: every step takes it, and a rollout whose candidate is no longer the
//! champion (the owner's undo, the audit's revert, a rollback journaled just before a crash) is over at once: no new
//! card gets the candidate, nothing more is counted, and the caller saves it closed ([`Phase::Superseded`]).
//!
//! Everything here but the rollback acts only in `auto` (`crate::modes::serving`): in `off`, `observe` and `shadow`
//! no canary starts, no card is assigned to a candidate, no outcome is counted and nothing graduates. A scope that
//! leaves `auto` while its rollout is open (the owner set another mode, custody isolation was lost, or the power test
//! stopped passing) does not keep the candidate as an unwatched champion: [`Rollout::left_auto`] ends the rollout and
//! rolls the pointer back to the champion before the promotion, through `crate::rollback::rollback`, which refuses
//! when the pointer moved since (an owner's undo stands). A rollback only restores a kit already in force before, so
//! it is allowed outside `auto`. Cards already running on the candidate finish on it; new cards get the champion
//! restored.
//!
//! A rollout is persisted in `eval.db` as the loop fact `loop:rollout:<scope>`, so a restart resumes it.
//!
//! The controller serves the cards, so the rollout it needs is journaled: [`Rollout::start`] answers one
//! `StartCanary` (the promotion and the opened canary in one decision), a graduation and a settling one `SetCanary`
//! each, and a rollback one pointer move that ends the journaled rollout in its fold. The controller picks each
//! card's kit as of the card's start with `kordlet_domain::command::kit::choose`, which [`Rollout::kit_for`] and
//! [`in_slice`] use too. [`drive`] is one pass of the eval role over a scope: it starts a canary after a gate pass,
//! feeds the monitors from finished cards (each card's kit read back from the journal), ticks graduation, rolls
//! back on a trip or on leaving `auto`, runs the sealed audit when due and journals what it decided through a
//! [`KitJournal`]; [`Rollout::catch_up`] repeats a command the journal missed.

use std::collections::{BTreeMap, BTreeSet};

use kordlet_domain::command::kit::{self as journal, Canary as Journaled, CanaryPhase, Cmd};
use kordlet_types::events::eval::EvalEvent;
use kordlet_types::{Event, TsUs};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audit::{Ancestor, AuditError, AuditRun};
use crate::gate::GateDecision;
use crate::modes::{Inert, Mode, serving};
use crate::monitor::{Baseline, CardOutcome, Monitors, Trip, promote};
use crate::rollback::{ACTOR, Pointer, Refused, rollback, short};
use crate::store::{EvalStore, StoreError};

/// The canary's share, in percent: the domain's, so the controller's per-card choice is this one.
pub use kordlet_domain::command::kit::CANARY_PCT;
/// Candidate cards without a trip after which the canary graduates.
pub const CANARY_CARDS: u32 = 15;
/// Days without a trip after which the canary graduates, given [`CANARY_MIN_CARDS`].
pub const CANARY_DAYS: f64 = 7.0;
/// The fewest counted candidate cards a canary graduates on after [`CANARY_DAYS`].
pub const CANARY_MIN_CARDS: u32 = 5;
/// Days after which a canary still short of [`CANARY_MIN_CARDS`] rolls back: too few cards to judge.
pub const CANARY_MAX_DAYS: f64 = 30.0;
/// Candidate cards on probation after graduation.
pub const PROBATION_CARDS: u32 = 20;
/// The most candidate cards a planted regression (first-pass failures up by half the cards) may reach before its
/// rollback: the tests hold the monitors to it.
pub const EXPOSURE_LIMIT: u32 = 20;

const DAY_US: f64 = 86_400_000_000.0;

/// Whether a card of `scope` falls in the canary slice: [`CANARY_PCT`] of cards, by hash of the card id
/// (`kordlet_domain::command::kit::in_slice`, which the controller's kit resolution uses too).
pub fn in_slice(card_id: &str, scope: &str) -> bool {
    journal::in_slice(card_id, scope, CANARY_PCT)
}

/// Which kit a new card of `scope` gets: the candidate for 20% of cards by hash, the champion otherwise.
pub fn assign(card_id: &str, scope: &str, champion: &str, candidate: Option<&str>) -> String {
    match candidate {
        Some(candidate) if in_slice(card_id, scope) => candidate.to_string(),
        _ => champion.to_string(),
    }
}

/// The kits cards started with; a card never switches mid-flight.
#[derive(Debug, Default, Clone)]
pub struct Assignments(BTreeMap<String, String>);

impl Assignments {
    /// The card's kit: the one recorded at its start, or a new assignment recorded now.
    pub fn kit_for(&mut self, card_id: &str, scope: &str, champion: &str, candidate: Option<&str>) -> String {
        self.0
            .entry(card_id.to_string())
            .or_insert_with(|| assign(card_id, scope, champion, candidate))
            .clone()
    }
}

/// Where a rollout is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Serving [`CANARY_PCT`] of new cards.
    Canary,
    /// Serving every new card, monitors still armed.
    Probation,
    /// Done: the candidate is the champion.
    Settled,
    /// A monitor tripped, the scope left `auto`, or too few cards came to judge: the pointer moves back.
    RolledBack,
    /// The candidate stopped being the live champion while the rollout was open (the owner's undo, the audit's
    /// revert, a rollback journaled before the rollout was saved): over, and nothing to move.
    Superseded,
}

/// What one step of a rollout did.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The scope is not in `auto`: nothing was counted and nothing moved.
    Inert,
    /// Counted, or not a candidate card; nothing changed phase.
    Nothing,
    /// The canary graduated: every new card gets the candidate, on probation.
    Graduated,
    /// Probation ended without a trip.
    Settled,
    /// A monitor tripped: roll back ([`Rollout::rollback`]).
    Tripped(Trip),
    /// The canary ran [`CANARY_MAX_DAYS`] days with too few cards to judge: roll back ([`Rollout::rollback`]).
    TooFewCards,
    /// The candidate is no longer the live champion: the rollout is over (save it).
    Superseded,
}

/// Why a canary did not start.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum NotStarted {
    #[error(transparent)]
    Inert(#[from] Inert),
    #[error("the gate did not pass this variant")]
    NotPassed,
    #[error("promotions are paused in this scope until the owner looks at the sealed audit")]
    Paused,
    #[error("the variant already is the champion")]
    AlreadyChampion,
    #[error("a canary is already running in this scope")]
    Running,
}

/// One promoted variant on its way from canary to champion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rollout {
    pub scope: String,
    pub candidate: String,
    /// The champion before the promotion, which the other cards keep during the canary (`None`: the less specific
    /// layers).
    pub baseline_kit: Option<String>,
    pub started_us: i64,
    pub phase: Phase,
    pub canary_cards: u32,
    pub probation_cards: u32,
    /// What rolled it back, in plain words: a monitor trip, the scope leaving `auto`, or too few cards to judge.
    pub tripped: Option<String>,
    monitors: Monitors,
    /// Cards that started while the rollout was open, with the kit they got (`None`: the less specific layers).
    started: BTreeMap<String, Option<String>>,
    /// Cards whose finish this rollout observed: each card is counted at most once, also when a later pass hands it
    /// over again.
    #[serde(default)]
    finished: BTreeSet<String>,
    /// The candidate's cards the monitors took, in order, each with the outcome counted: a card that finishes again
    /// (reopened, retried) replaces its outcome here, and the monitors are run again over the list, so the canary
    /// counts a card's final outcome once, as the baseline's history does.
    #[serde(default)]
    counted: Vec<(String, CardOutcome)>,
}

impl Rollout {
    /// Starts the canary of `candidate`, which the gate passed: answers the promotion to journal (one
    /// `StartCanary`, which moves the pointer and opens the journaled canary in one decision, guarded by the time of
    /// the scope's latest move) and the rollout to keep. `history` is the champion's recent
    /// cards, the baseline its monitors test against. `current` is the scope's kept rollout ([`Rollout::load`]):
    /// while it is open and its candidate is still the champion, no second canary starts, so a baseline is never an
    /// unproven candidate and a kept rollout is never overwritten.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        pointer: &Pointer,
        current: Option<&Rollout>,
        candidate: &str,
        decision: &GateDecision,
        history: &[CardOutcome],
        mode: Mode,
        paused: bool,
        now: TsUs,
    ) -> Result<(Cmd, Rollout), NotStarted> {
        serving(mode)?;
        if !matches!(decision, GateDecision::Pass { .. }) {
            return Err(NotStarted::NotPassed);
        }
        if paused {
            return Err(NotStarted::Paused);
        }
        if current.is_some_and(|r| r.scope == pointer.scope && r.open() && r.is_champion(pointer)) {
            return Err(NotStarted::Running);
        }
        if pointer.champion.as_deref() == Some(candidate) {
            return Err(NotStarted::AlreadyChampion);
        }
        let cmd = Cmd::StartCanary {
            scope: pointer.scope.clone(),
            candidate: candidate.to_string(),
            cause: Some(format!(
                "passed the gate; serves {CANARY_PCT}% of new cards until {CANARY_CARDS} of them, or {CANARY_DAYS:.0} days with at least {CANARY_MIN_CARDS}, pass without a monitor trip"
            )),
            by: ACTOR.into(),
            expect_latest_us: pointer.latest().map(|m| m.at_us),
        };
        let rollout = Rollout {
            scope: pointer.scope.clone(),
            candidate: candidate.to_string(),
            baseline_kit: pointer.champion.clone(),
            started_us: now.0,
            phase: Phase::Canary,
            canary_cards: 0,
            probation_cards: 0,
            tripped: None,
            monitors: Monitors::new(Baseline::from_outcomes(history)),
            started: BTreeMap::new(),
            finished: BTreeSet::new(),
            counted: Vec::new(),
        };
        Ok((cmd, rollout))
    }

    /// Whether the rollout still needs watching.
    pub fn open(&self) -> bool {
        matches!(self.phase, Phase::Canary | Phase::Probation)
    }

    fn is_champion(&self, pointer: &Pointer) -> bool {
        pointer.champion.as_deref() == Some(self.candidate.as_str())
    }

    /// Ends an open rollout whose candidate is no longer the live champion of `pointer` ([`Phase::Superseded`]);
    /// answers whether it ended now, so the caller saves it closed. Every step below makes this check first.
    pub fn supersede_if_moved(&mut self, pointer: &Pointer) -> bool {
        debug_assert_eq!(pointer.scope, self.scope, "the pointer of the rollout's own scope");
        if self.open() && !self.is_champion(pointer) {
            self.phase = Phase::Superseded;
            true
        } else {
            false
        }
    }

    /// The kit card `card_id` runs on (`None`: the less specific layers), given the live champion `pointer`. A card
    /// that started under this rollout keeps what it got. A new card gets the candidate in the canary slice, the
    /// baseline outside it, and the candidate once graduated. Outside `auto` a new card is never put on the
    /// candidate during the canary. Once the rollout is over a new card gets the live champion, except the baseline
    /// while a rollback is still to be journaled.
    pub fn kit_for(&mut self, card_id: &str, pointer: &Pointer, mode: Mode) -> Option<String> {
        if let Some(kit) = self.started.get(card_id) {
            return kit.clone();
        }
        self.supersede_if_moved(pointer);
        let kit = match self.phase {
            // The controller's choice (`kordlet_domain::command::kit::choose`) for the journaled canary.
            Phase::Canary if mode.serves() => journal::choose(
                &self.scope,
                card_id,
                Some(self.candidate.as_str()),
                Some(&self.journaled(CanaryPhase::Canary)),
            ),
            Phase::Canary => self.baseline_kit.clone(),
            Phase::Probation => Some(self.candidate.clone()),
            Phase::RolledBack if self.is_champion(pointer) => self.baseline_kit.clone(),
            Phase::RolledBack | Phase::Settled | Phase::Superseded => pointer.champion.clone(),
        };
        if self.open() && !self.finished.contains(card_id) {
            self.started.insert(card_id.to_string(), kit.clone());
        }
        kit
    }

    /// Cards that started under this rollout and have not finished.
    pub fn in_flight(&self) -> usize {
        self.started.len()
    }

    /// The rollout as the journal holds it (`kit.canary_set`).
    fn journaled(&self, phase: CanaryPhase) -> Journaled {
        Journaled {
            candidate: self.candidate.clone(),
            baseline: self.baseline_kit.clone(),
            phase,
            pct: CANARY_PCT,
        }
    }

    /// Records that card `card_id` started on `kit`, the controller's choice read back from the journal
    /// (`kordlet_domain::command::kit::kit_for_card`); a card already recorded keeps its first record, and a card
    /// whose finish was already observed is not recorded again.
    pub fn record_start(&mut self, card_id: &str, kit: Option<String>) {
        if self.open() && !self.finished.contains(card_id) {
            self.started.entry(card_id.to_string()).or_insert(kit);
        }
    }

    /// The one kit command that brings the journal up to this rollout, if it is behind: a graduation or a settling
    /// not journaled yet, or a rollback whose pointer move is still to be made (allowed in every mode, refused when
    /// the pointer moved since). `journaled` is the scope's journaled rollout. Repeating it is harmless: once the
    /// journal caught up this answers `None`.
    pub fn catch_up(&self, pointer: &Pointer, journaled: Option<&Journaled>) -> Option<Cmd> {
        let live = journaled
            .filter(|c| c.candidate == self.candidate && self.is_champion(pointer))
            .map(|c| c.phase);
        let set = |phase: CanaryPhase| Cmd::SetCanary {
            scope: self.scope.clone(),
            candidate: self.candidate.clone(),
            phase: phase.as_str().into(),
            cause: None,
            by: ACTOR.into(),
        };
        match (self.phase, live) {
            (Phase::Probation | Phase::Settled, Some(CanaryPhase::Canary)) => Some(set(CanaryPhase::Probation)),
            (Phase::Settled, Some(CanaryPhase::Probation)) => Some(set(CanaryPhase::Settled)),
            (Phase::RolledBack, _) if self.is_champion(pointer) => self.rollback(pointer).ok(),
            _ => None,
        }
    }

    /// A card finished with `outcome`. Only a card that ran on the candidate, while the candidate is the live
    /// champion of `pointer`, feeds the monitors, and each card once: a card whose finish was observed already is not
    /// counted again, and when it finished again with another outcome, that outcome replaces the first
    /// ([`Rollout::recount`]).
    pub fn observe(&mut self, card_id: &str, outcome: &CardOutcome, pointer: &Pointer, mode: Mode, now: TsUs) -> Step {
        if self.supersede_if_moved(pointer) {
            return Step::Superseded;
        }
        if !mode.serves() {
            return Step::Inert;
        }
        // Recorded as finished before anything else, also when its start was never recorded, so a late
        // `record_start` cannot hold it in flight again.
        if !self.finished.insert(card_id.to_string()) {
            return self.recount(card_id, outcome);
        }
        let Some(kit) = self.started.remove(card_id) else {
            return Step::Nothing;
        };
        if !self.open() || kit.as_deref() != Some(self.candidate.as_str()) {
            return Step::Nothing;
        }
        self.counted.push((card_id.to_string(), *outcome));
        if let Some(trip) = self.monitors.observe(outcome) {
            let when = if self.phase == Phase::Canary {
                "in its canary"
            } else {
                "on probation"
            };
            self.phase = Phase::RolledBack;
            self.tripped = Some(format!("{when}: {}", trip.cause));
            return Step::Tripped(trip);
        }
        if outcome.infrastructure {
            return Step::Nothing;
        }
        match self.phase {
            Phase::Canary => {
                self.canary_cards += 1;
                self.graduate_if_due(now)
            }
            _ => {
                self.probation_cards += 1;
                if self.probation_cards >= PROBATION_CARDS {
                    self.phase = Phase::Settled;
                    Step::Settled
                } else {
                    Step::Nothing
                }
            }
        }
    }

    /// A candidate card counted before finished again with `outcome`: its outcome is replaced and the monitors are
    /// run again from the baseline over every counted card, so a card weighs once with its final outcome. A card the
    /// rollout counted for nothing (not the candidate's), the same outcome, or a closed rollout changes nothing. A
    /// card that counted as an infrastructure failure and no longer is (or the other way) moves the phase's count.
    fn recount(&mut self, card_id: &str, outcome: &CardOutcome) -> Step {
        if !self.open() {
            return Step::Nothing;
        }
        let Some(i) = self.counted.iter().position(|(id, _)| id == card_id) else {
            return Step::Nothing;
        };
        let before = self.counted[i].1;
        if before == *outcome {
            return Step::Nothing;
        }
        self.counted[i].1 = *outcome;
        let mut monitors = Monitors::new(self.monitors.baseline());
        let mut tripped = None;
        for (_, o) in &self.counted {
            if let Some(trip) = monitors.observe(o) {
                tripped = Some(trip);
                break;
            }
        }
        self.monitors = monitors;
        let count = match self.phase {
            Phase::Canary => &mut self.canary_cards,
            _ => &mut self.probation_cards,
        };
        match (before.infrastructure, outcome.infrastructure) {
            (true, false) => *count += 1,
            (false, true) => *count = count.saturating_sub(1),
            _ => {}
        }
        if let Some(trip) = tripped {
            let when = if self.phase == Phase::Canary {
                "in its canary"
            } else {
                "on probation"
            };
            self.phase = Phase::RolledBack;
            self.tripped = Some(format!("{when}: {}", trip.cause));
            return Step::Tripped(trip);
        }
        Step::Nothing
    }

    /// The clock moved: a canary that ran [`CANARY_DAYS`] with at least [`CANARY_MIN_CARDS`] candidate cards and
    /// without a trip graduates; one still short of them after [`CANARY_MAX_DAYS`] rolls back.
    pub fn tick(&mut self, pointer: &Pointer, mode: Mode, now: TsUs) -> Step {
        if self.supersede_if_moved(pointer) {
            return Step::Superseded;
        }
        if !mode.serves() {
            return Step::Inert;
        }
        self.graduate_if_due(now)
    }

    fn graduate_if_due(&mut self, now: TsUs) -> Step {
        if self.phase != Phase::Canary {
            return Step::Nothing;
        }
        let days = (now.0 - self.started_us) as f64 / DAY_US;
        if promote(self.canary_cards, days, false) {
            self.phase = Phase::Probation;
            Step::Graduated
        } else if days >= CANARY_MAX_DAYS && self.canary_cards < CANARY_MIN_CARDS {
            self.phase = Phase::RolledBack;
            self.tripped = Some(format!(
                "because there were too few cards to judge: {} candidate cards in {days:.0} days, {CANARY_MIN_CARDS} needed",
                self.canary_cards
            ));
            Step::TooFewCards
        } else {
            Step::Nothing
        }
    }

    /// The pointer move that rolls the tripped rollout back, with its cause in plain words. Allowed in every mode
    /// (`crate::rollback::rollback`); refused when the pointer moved since the promotion.
    pub fn rollback(&self, pointer: &Pointer) -> Result<Cmd, Refused> {
        let trip = self.tripped.as_deref().ok_or(Refused::NoCause)?;
        rollback(
            pointer,
            &self.candidate,
            &format!("Rolled back kit {} {trip}.", short(&self.candidate)),
        )
    }

    /// The scope is in `mode`. When that is not `auto` and the rollout is still open (canary or probation), the
    /// rollout ends and this answers the one pointer move back to the champion before the promotion, its cause
    /// "learning for <scope> left auto during the canary of <variant>"; `Err(Refused::Moved)` when the pointer moved
    /// since (the owner's undo stands and nothing is journaled). `None` in `auto` or once the rollout is over: there
    /// is nothing to do. Cards already started keep their kits; new cards get the restored champion.
    pub fn left_auto(&mut self, pointer: &Pointer, mode: Mode) -> Option<Result<Cmd, Refused>> {
        if mode.serves() || !self.open() {
            return None;
        }
        self.phase = Phase::RolledBack;
        self.tripped = Some(format!(
            "because learning for {} left auto during the canary of {}",
            self.scope,
            short(&self.candidate)
        ));
        Some(self.rollback(pointer))
    }

    /// Keeps the rollout in `store` (`loop:rollout:<scope>`).
    pub fn save(&self, store: &EvalStore) -> Result<(), StoreError> {
        store.record_fact(
            &format!("{ROLLOUT}{}", self.scope),
            &serde_json::to_string(self).map_err(|e| StoreError::Db(e.to_string()))?,
        )
    }

    /// The rollout of `scope` kept in `store`.
    pub fn load(store: &EvalStore, scope: &str) -> Option<Rollout> {
        let key = format!("{ROLLOUT}{scope}");
        store
            .facts(&key)
            .into_iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| serde_json::from_str(&v).ok())
    }
}

/// The journal the loop writes through: the scope's `kit` document as the controller folded it, and one kit
/// command at a time, which the controller decides (and may refuse).
pub trait KitJournal {
    fn doc(&self, scope: &str) -> Option<Value>;
    fn submit(&mut self, cmd: Cmd) -> Result<(), String>;
}

/// A card of the scope that finished, with when it started: its kit is the one the controller gave it then.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub card_id: String,
    pub started_us: i64,
    pub outcome: CardOutcome,
}

/// A variant the gate decided for the scope, with the champion's recent cards (the monitors' baseline).
#[derive(Debug, Clone, Copy)]
pub struct Gated<'a> {
    pub candidate: &'a str,
    pub decision: &'a GateDecision,
    pub history: &'a [CardOutcome],
}

/// What one pass of [`drive`] did for a scope, in plain words, in order.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Drove {
    pub actions: Vec<String>,
    /// Commands the journal accepted.
    pub journaled: usize,
}

/// Why a pass stopped short; the next pass picks up where it stopped (the rollout is saved before its commands are
/// journaled, and [`Rollout::catch_up`] repeats what the journal missed).
#[derive(Debug, thiserror::Error)]
pub enum DriveError {
    #[error("the journal did not take a kit command: {0}")]
    Journal(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn submit(journal: &mut dyn KitJournal, cmd: Cmd, out: &mut Drove) -> Result<(), DriveError> {
    journal.submit(cmd).map_err(DriveError::Journal)?;
    out.journaled += 1;
    Ok(())
}

fn journal_paused(doc: Option<&Value>) -> Option<bool> {
    doc?.get("promotions")?.get("paused").and_then(Value::as_bool)
}

/// One pass of the loop over `scope` in `mode`, journaling through `journal`:
///
/// 1. a pause the owner lifted in the journal is lifted in `store`;
/// 2. the scope's rollout follows the live champion, counts the `finished` cards that ran on its candidate (each
///    card's kit read back from the journal as of its start, the controller's own choice), graduates, settles or
///    rolls back on a trip or too few cards, and rolls back when the scope left `auto`;
/// 3. the journal catches up with the saved rollout ([`Rollout::catch_up`]);
/// 4. a variant the gate passed starts a canary (one `StartCanary`), unless a rollout is open or promotions are
///    paused;
/// 5. the sealed audit runs when due; a failure journals its revert and its needs-you item (`SetPromotions`, with
///    the `eval.audit_failed` record) before it is recorded and the scope paused in `store`.
///
/// Only the rollback of an open rollout acts outside `auto`; nothing else is started, counted, journaled or
/// recorded there.
#[allow(clippy::too_many_arguments)]
pub fn drive(
    store: &EvalStore,
    journal: &mut dyn KitJournal,
    scope: &str,
    mode: Mode,
    gated: Option<Gated<'_>>,
    finished: &[Finished],
    lineage: &[Ancestor],
    now: TsUs,
) -> Result<Drove, DriveError> {
    let mut out = Drove::default();
    let doc = journal.doc(scope);
    let in_journal = journal_paused(doc.as_ref());
    if in_journal == Some(false) && paused(store, scope) {
        set_paused(store, scope, false)?;
        out.actions.push(format!("the owner resumed promotions in {scope}"));
    }
    if let Some(mut r) = Rollout::load(store, scope) {
        let pointer = Pointer::from_doc(scope, doc.as_ref());
        if r.supersede_if_moved(&pointer) {
            out.actions.push(format!(
                "the canary of kit {} is over: it is no longer the champion",
                short(&r.candidate)
            ));
        } else if r.open() && !mode.serves() {
            // The pointer move back is journaled below, by the catch-up, like every other rollback.
            r.left_auto(&pointer, mode);
            out.actions.push(format!(
                "kit {} rolls back {}",
                short(&r.candidate),
                r.tripped.as_deref().unwrap_or_default()
            ));
        } else if r.open() {
            for f in finished {
                if !r.open() {
                    break;
                }
                let kit = doc.as_ref().and_then(|d| {
                    journal::choose(
                        scope,
                        &f.card_id,
                        journal::champion_at(d, f.started_us).as_deref(),
                        journal::canary_at(d, f.started_us).as_ref(),
                    )
                });
                r.record_start(&f.card_id, kit);
                let step = r.observe(&f.card_id, &f.outcome, &pointer, mode, now);
                note(&r, &step, &mut out);
            }
            if r.open() {
                let step = r.tick(&pointer, mode, now);
                note(&r, &step, &mut out);
            }
        }
        r.save(store)?;
        for _ in 0..3 {
            let doc = journal.doc(scope);
            let pointer = Pointer::from_doc(scope, doc.as_ref());
            let canary = doc
                .as_ref()
                .and_then(|d| d.get("canary"))
                .and_then(Journaled::from_value);
            let Some(cmd) = r.catch_up(&pointer, canary.as_ref()) else {
                break;
            };
            submit(journal, cmd, &mut out)?;
        }
    }
    if !mode.serves() {
        return Ok(out);
    }
    if let Some(g) = gated {
        let doc = journal.doc(scope);
        let pointer = Pointer::from_doc(scope, doc.as_ref());
        let is_paused = journal_paused(doc.as_ref()) == Some(true) || paused(store, scope);
        let current = Rollout::load(store, scope);
        match Rollout::start(
            &pointer,
            current.as_ref(),
            g.candidate,
            g.decision,
            g.history,
            mode,
            is_paused,
            now,
        ) {
            Ok((cmd, rollout)) => {
                rollout.save(store)?;
                submit(journal, cmd, &mut out)?;
                out.actions.push(format!(
                    "promoted kit {} in {scope}: it serves {CANARY_PCT}% of new cards",
                    short(g.candidate)
                ));
            }
            Err(why) => out
                .actions
                .push(format!("kit {} not promoted: {why}", short(g.candidate))),
        }
    }
    let pointer = Pointer::from_doc(scope, journal.doc(scope).as_ref());
    match crate::audit::run(store, &pointer, lineage, mode, now) {
        Ok(AuditRun::NotDue) | Err(AuditError::Inert(_)) => {}
        Err(AuditError::Store(e)) => return Err(e.into()),
        Ok(AuditRun::Done(done)) => {
            if let Some(cmd) = done.revert.clone() {
                submit(journal, cmd, &mut out)?;
            }
            if let Some(Event::Eval(EvalEvent::AuditFailed(a))) = done.needs_you.as_ref().map(|e| e.event.clone()) {
                let text = a.needs_you.clone();
                submit(
                    journal,
                    Cmd::SetPromotions {
                        scope: scope.to_string(),
                        paused: true,
                        needs_you: Some(text.clone()),
                        audit: Some(Box::new(a)),
                        by: ACTOR.into(),
                    },
                    &mut out,
                )?;
                done.record(store)?;
                out.actions.push(text);
            }
        }
    }
    Ok(out)
}

fn note(r: &Rollout, step: &Step, out: &mut Drove) {
    let kit = short(&r.candidate);
    match step {
        Step::Graduated => out
            .actions
            .push(format!("kit {kit} graduated: it serves every new card on probation")),
        Step::Settled => out.actions.push(format!("kit {kit} settled as the champion")),
        Step::Tripped(_) | Step::TooFewCards => out.actions.push(format!(
            "kit {kit} rolls back {}",
            r.tripped.as_deref().unwrap_or_default()
        )),
        Step::Superseded => out
            .actions
            .push(format!("the canary of kit {kit} is over: it is no longer the champion")),
        Step::Inert | Step::Nothing => {}
    }
}

const ROLLOUT: &str = "loop:rollout:";
const PAUSED: &str = "loop:promotions_paused:";

/// Whether promotions are paused in `scope` (the sealed audit failed and the owner has not looked yet).
pub fn paused(store: &EvalStore, scope: &str) -> bool {
    let key = format!("{PAUSED}{scope}");
    store.facts(&key).into_iter().any(|(k, v)| k == key && v == "paused")
}

/// Pauses or resumes promotions in `scope`.
pub fn set_paused(store: &EvalStore, scope: &str, on: bool) -> Result<(), StoreError> {
    store.record_fact(&format!("{PAUSED}{scope}"), if on { "paused" } else { "resumed" })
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
    use kordlet_domain::View;

    use super::*;
    use crate::monitor::fixture::{card, history};
    use crate::rollback::journal::Kits;
    use crate::stats::Rng;

    const DAY: i64 = 86_400_000_000;

    #[test]
    fn about_a_fifth_of_cards_take_the_canary_and_a_card_never_switches() {
        let canary = (0..1000)
            .filter(|n| assign(&format!("card-{n}"), "demo", "champ", Some("cand")) == "cand")
            .count();
        assert!((140..=260).contains(&canary), "{canary}");
        let mut a = Assignments::default();
        let first = a.kit_for("card-7", "demo", "champ", Some("cand"));
        // The candidate is promoted mid-flight; the card keeps what it started with.
        assert_eq!(a.kit_for("card-7", "demo", "cand", None), first);
        assert_eq!(assign("x", "demo", "champ", None), "champ");
    }

    fn pass() -> GateDecision {
        GateDecision::Pass {
            reasons: vec!["G2a".into()],
        }
    }

    /// A scope with champion `a`, and the loop's canary of `b` started and journaled.
    fn started(kits: &mut Kits) -> Rollout {
        let a = "a".repeat(64);
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some(a),
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            DAY,
        )
        .unwrap();
        let (cmd, rollout) = Rollout::start(
            &kits.pointer("project:demo"),
            None,
            &"b".repeat(64),
            &pass(),
            &history(11),
            Mode::Auto,
            false,
            TsUs(2 * DAY),
        )
        .unwrap();
        kits.submit(cmd, 2 * DAY).unwrap();
        rollout
    }

    #[test]
    fn a_planted_regressing_variant_is_rolled_back_within_the_exposure_limit_on_a_fixture_stream() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let (a, b) = (Some("a".repeat(64)), "b".repeat(64));
        assert_eq!(kits.pointer("project:demo").champion.as_deref(), Some(b.as_str()));
        let mut rng = Rng::new(42);
        let mut exposed = 0;
        let mut step = Step::Nothing;
        for n in 0..400 {
            let id = format!("card-{n}");
            let kit = r.kit_for(&id, &kits.pointer("project:demo"), Mode::Auto);
            // The regressing kit fails its first pass 70% of the time; the champion 20%.
            let fail = if kit.as_deref() == Some(b.as_str()) {
                exposed += 1;
                0.7
            } else {
                0.2
            };
            step = r.observe(
                &id,
                &card(&mut rng, fail),
                &kits.pointer("project:demo"),
                Mode::Auto,
                TsUs(2 * DAY + n * 600_000_000),
            );
            if matches!(step, Step::Tripped(_)) {
                break;
            }
        }
        let Step::Tripped(trip) = step else {
            panic!("never tripped: {step:?}");
        };
        assert!(exposed <= EXPOSURE_LIMIT, "exposed {exposed} cards");
        assert_eq!(r.phase, Phase::RolledBack);
        assert!(r.tripped.as_deref().is_some_and(|t| t.starts_with("in its canary")));
        let cmd = r.rollback(&kits.pointer("project:demo")).unwrap();
        let journaled = kits.journaled.len();
        kits.submit(cmd, 3 * DAY).unwrap();
        assert_eq!(kits.journaled.len(), journaled + 1, "one journaled pointer move");
        let pointer = kits.pointer("project:demo");
        assert_eq!(pointer.champion, a);
        assert_eq!(pointer.latest().unwrap().reason, "rolled_back");
        let doc = kits
            .view
            .entity(kordlet_types::EntityKind::new("kit"), "project:demo")
            .unwrap();
        let cause = doc["history"][2]["cause"].as_str().unwrap();
        assert!(
            cause.contains(&trip.cause) && cause.contains("in its canary"),
            "{cause}"
        );
        // New cards get the champion back.
        assert_eq!(
            r.kit_for("after-rollback", &kits.pointer("project:demo"), Mode::Auto),
            a
        );
    }

    /// `n` candidate cards of the canary slice finish without a problem on day 3.
    fn healthy(r: &mut Rollout, kits: &Kits, n: u32) {
        let pointer = kits.pointer("project:demo");
        let ids: Vec<String> = (0..2000)
            .map(|i| format!("healthy-{}-{i}", r.canary_cards))
            .filter(|id| in_slice(id, "project:demo"))
            .take(n as usize)
            .collect();
        for id in ids {
            assert_eq!(
                r.kit_for(&id, &pointer, Mode::Auto).as_deref(),
                Some(r.candidate.as_str())
            );
            let step = r.observe(&id, &CardOutcome::default(), &pointer, Mode::Auto, TsUs(3 * DAY));
            assert!(matches!(step, Step::Nothing | Step::Graduated), "{step:?}");
        }
    }

    #[test]
    fn a_mid_flight_card_never_switches_kit_through_graduation_or_rollback() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let (a, b) = (Some("a".repeat(64)), Some("b".repeat(64)));
        let on_candidate: Vec<String> = (0..200)
            .map(|n| format!("c-{n}"))
            .filter(|id| in_slice(id, "project:demo"))
            .take(3)
            .collect();
        let on_champion = (0..200)
            .map(|n| format!("c-{n}"))
            .find(|id| !in_slice(id, "project:demo"))
            .unwrap();
        for id in &on_candidate {
            assert_eq!(r.kit_for(id, &kits.pointer("project:demo"), Mode::Auto), b);
        }
        assert_eq!(r.kit_for(&on_champion, &kits.pointer("project:demo"), Mode::Auto), a);
        // Seven days pass with enough candidate cards: the canary graduates; in-flight cards keep their kits, new
        // cards get the candidate.
        healthy(&mut r, &kits, CANARY_MIN_CARDS);
        assert_eq!(
            r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(9 * DAY + 1)),
            Step::Graduated
        );
        assert_eq!(
            r.kit_for(&on_champion, &kits.pointer("project:demo"), Mode::Auto),
            a,
            "started on the champion, stays there"
        );
        assert_eq!(r.kit_for("brand-new", &kits.pointer("project:demo"), Mode::Auto), b);
        // A critical violation on probation: the rollout trips; the in-flight candidate cards keep the candidate.
        let critical = CardOutcome {
            critical_violation: true,
            ..CardOutcome::default()
        };
        assert!(matches!(
            r.observe(
                &on_candidate[0],
                &critical,
                &kits.pointer("project:demo"),
                Mode::Auto,
                TsUs(10 * DAY)
            ),
            Step::Tripped(_)
        ));
        assert_eq!(r.phase, Phase::RolledBack);
        assert_eq!(
            r.kit_for(&on_candidate[1], &kits.pointer("project:demo"), Mode::Auto),
            b,
            "mid-flight, it keeps the candidate"
        );
        assert_eq!(r.kit_for("after", &kits.pointer("project:demo"), Mode::Auto), a);
        assert!(
            r.rollback(&kits.pointer("project:demo"))
                .is_ok_and(|c| matches!(c, Cmd::SetChampion { ref variant, .. } if *variant == a))
        );
        // A healthy rollout settles: graduation, then twenty probation cards.
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let mut rng = Rng::new(9);
        let mut steps = Vec::new();
        for n in 0..2000 {
            let id = format!("h-{n}");
            r.kit_for(&id, &kits.pointer("project:demo"), Mode::Auto);
            match r.observe(
                &id,
                &card(&mut rng, 0.1),
                &kits.pointer("project:demo"),
                Mode::Auto,
                TsUs(2 * DAY + n),
            ) {
                Step::Nothing => {}
                s => steps.push(s),
            }
            if r.phase == Phase::Settled {
                break;
            }
        }
        assert_eq!(steps, vec![Step::Graduated, Step::Settled]);
        assert_eq!((r.canary_cards, r.probation_cards), (CANARY_CARDS, PROBATION_CARDS));
        assert_eq!(r.in_flight(), 0, "finished cards are forgotten");
    }

    #[test]
    fn in_observe_nothing_is_promoted_canaried_or_rolled_back() {
        let mut kits = Kits::new();
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some("a".repeat(64)),
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            DAY,
        )
        .unwrap();
        let before = kits.journaled.len();
        let pointer = kits.pointer("project:demo");
        let b = "b".repeat(64);
        for mode in [Mode::Off, Mode::Observe, Mode::Shadow] {
            assert!(matches!(
                Rollout::start(&pointer, None, &b, &pass(), &[], mode, false, TsUs(DAY)),
                Err(NotStarted::Inert(_))
            ));
        }
        assert_eq!(kits.journaled.len(), before, "no promotion");
        assert_eq!(
            Rollout::start(
                &pointer,
                None,
                &b,
                &GateDecision::Inconclusive { reasons: vec![] },
                &[],
                Mode::Auto,
                false,
                TsUs(DAY)
            ),
            Err(NotStarted::NotPassed)
        );
        assert_eq!(
            Rollout::start(&pointer, None, &b, &pass(), &[], Mode::Auto, true, TsUs(DAY)),
            Err(NotStarted::Paused)
        );
        // A canary started in auto, then the scope falls back to observe (the host lost isolation).
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let frozen = r.clone();
        let a = Some("a".repeat(64));
        assert!(
            (0..200).all(|n| r.kit_for(&format!("o-{n}"), &kits.pointer("project:demo"), Mode::Observe) == a),
            "no new card is canaried"
        );
        let critical = CardOutcome {
            critical_violation: true,
            ..CardOutcome::default()
        };
        let in_slice_card = (0..200)
            .map(|n| format!("s-{n}"))
            .find(|id| in_slice(id, "project:demo"))
            .unwrap();
        let mut r = frozen.clone();
        r.kit_for(&in_slice_card, &kits.pointer("project:demo"), Mode::Auto);
        let held = r.clone();
        assert_eq!(
            r.observe(
                &in_slice_card,
                &critical,
                &kits.pointer("project:demo"),
                Mode::Observe,
                TsUs(3 * DAY)
            ),
            Step::Inert
        );
        assert_eq!(
            r.tick(&kits.pointer("project:demo"), Mode::Observe, TsUs(30 * DAY)),
            Step::Inert
        );
        assert_eq!(r, held, "nothing counted, nothing graduated");
        assert_eq!(
            r.rollback(&kits.pointer("project:demo")),
            Err(Refused::NoCause),
            "nothing tripped, nothing to roll back"
        );
        // A trip seen in auto is still rolled back after the scope left auto: a rollback is a safety action.
        let mut tripped = held.clone();
        assert!(matches!(
            tripped.observe(
                &in_slice_card,
                &critical,
                &kits.pointer("project:demo"),
                Mode::Auto,
                TsUs(3 * DAY)
            ),
            Step::Tripped(_)
        ));
        assert!(
            tripped
                .rollback(&kits.pointer("project:demo"))
                .is_ok_and(|c| matches!(c, Cmd::SetChampion { ref variant, .. } if *variant == a))
        );
    }

    /// The cause of the scope's third pointer move (owner's champion, promotion, rollback).
    fn third_cause(kits: &Kits) -> String {
        let doc = kits
            .view
            .entity(kordlet_types::EntityKind::new("kit"), "project:demo")
            .unwrap();
        doc["history"][2]["cause"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_scope_that_leaves_auto_mid_canary_rolls_back_once_and_a_running_card_keeps_its_kit() {
        for mode in [Mode::Observe, Mode::Off, Mode::Shadow] {
            let mut kits = Kits::new();
            let mut r = started(&mut kits);
            let (a, b) = (Some("a".repeat(64)), Some("b".repeat(64)));
            let running = (0..200)
                .map(|n| format!("r-{n}"))
                .find(|id| in_slice(id, "project:demo"))
                .unwrap();
            assert_eq!(
                r.kit_for(&running, &kits.pointer("project:demo"), Mode::Auto),
                b,
                "started on the candidate"
            );
            assert_eq!(
                r.left_auto(&kits.pointer("project:demo"), Mode::Auto),
                None,
                "in auto the canary runs on"
            );
            // The scope leaves auto (the owner, lost isolation or a failing power test) while the canary runs.
            let before = kits.journaled.len();
            let cmd = r.left_auto(&kits.pointer("project:demo"), mode).unwrap().unwrap();
            kits.submit(cmd, 3 * DAY).unwrap();
            assert_eq!(kits.journaled.len(), before + 1, "one journaled pointer move");
            let pointer = kits.pointer("project:demo");
            assert_eq!(pointer.champion, a, "the champion before the promotion");
            assert_eq!(pointer.latest().unwrap().reason, "rolled_back");
            let cause = third_cause(&kits);
            assert!(
                cause.contains("learning for project:demo left auto during the canary of bbbbbbbbbbbb"),
                "{cause}"
            );
            assert_eq!(r.phase, Phase::RolledBack);
            assert!(!r.open(), "the rollout ended");
            // Once: nothing more to do, in this mode or back in auto.
            assert_eq!(r.left_auto(&kits.pointer("project:demo"), mode), None);
            assert_eq!(r.left_auto(&kits.pointer("project:demo"), Mode::Auto), None);
            assert!(matches!(
                r.rollback(&kits.pointer("project:demo")),
                Err(Refused::Moved(_))
            ));
            // The running card finishes on the kit it started with; new cards get the restored champion.
            assert_eq!(r.kit_for(&running, &kits.pointer("project:demo"), mode), b);
            assert!((0..200).all(|n| r.kit_for(&format!("n-{n}"), &kits.pointer("project:demo"), mode) == a));
            assert!(
                (0..200).all(|n| r.kit_for(&format!("m-{n}"), &kits.pointer("project:demo"), Mode::Auto) == a),
                "the canary never resumes"
            );
            // Outside auto nothing else is promoted, canaried, graduated or reverted.
            assert_eq!(r.tick(&kits.pointer("project:demo"), mode, TsUs(30 * DAY)), Step::Inert);
            assert_eq!(
                r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(30 * DAY)),
                Step::Nothing
            );
            let candidate = "b".repeat(64);
            assert!(matches!(
                Rollout::start(
                    &pointer,
                    None,
                    &candidate,
                    &pass(),
                    &history(11),
                    mode,
                    false,
                    TsUs(3 * DAY)
                ),
                Err(NotStarted::Inert(_))
            ));
            assert!(matches!(
                crate::rollback::revert_to(&pointer, b.clone(), "revert", mode),
                Err(Refused::Inert(_))
            ));
            assert_eq!(kits.journaled.len(), before + 1, "nothing else journaled");
        }
    }

    #[test]
    fn a_scope_that_leaves_auto_on_probation_rolls_back_and_a_settled_one_does_not() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        healthy(&mut r, &kits, CANARY_MIN_CARDS);
        assert_eq!(
            r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(9 * DAY + 1)),
            Step::Graduated
        );
        let cmd = r
            .left_auto(&kits.pointer("project:demo"), Mode::Observe)
            .unwrap()
            .unwrap();
        kits.submit(cmd, 10 * DAY).unwrap();
        assert_eq!(kits.pointer("project:demo").champion, Some("a".repeat(64)));
        assert_eq!(r.phase, Phase::RolledBack);
        // A rollout that settled made the candidate the champion for good: leaving auto then moves nothing.
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        r.phase = Phase::Settled;
        assert_eq!(r.left_auto(&kits.pointer("project:demo"), Mode::Observe), None);
        assert_eq!(r.phase, Phase::Settled);
    }

    #[test]
    fn leaving_auto_after_the_owner_undid_the_promotion_refuses_the_rollback_and_changes_nothing() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let b = Some("b".repeat(64));
        let running = (0..200)
            .map(|n| format!("u-{n}"))
            .find(|id| in_slice(id, "project:demo"))
            .unwrap();
        assert_eq!(r.kit_for(&running, &kits.pointer("project:demo"), Mode::Auto), b);
        // The owner undoes the promotion to a kit of their own, then sets the scope to observe.
        let c = "c".repeat(64);
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some(c.clone()),
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            3 * DAY,
        )
        .unwrap();
        let before = kits.journaled.len();
        let pointer = kits.pointer("project:demo");
        assert!(matches!(
            r.left_auto(&pointer, Mode::Observe),
            Some(Err(Refused::Moved(_)))
        ));
        assert_eq!(kits.journaled.len(), before, "nothing journaled");
        assert_eq!(kits.pointer("project:demo"), pointer, "the owner's undo stands");
        assert_eq!(kits.pointer("project:demo").champion, Some(c));
        assert!(!r.open(), "the rollout ended all the same");
        assert_eq!(r.left_auto(&pointer, Mode::Observe), None, "and is not retried");
        assert_eq!(
            r.kit_for(&running, &kits.pointer("project:demo"), Mode::Observe),
            b,
            "the running card keeps its kit"
        );
    }

    fn owner_sets(kits: &mut Kits, variant: Option<String>, now: i64) {
        kits.submit(
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant,
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            now,
        )
        .unwrap();
    }

    fn slice_card(prefix: &str) -> String {
        (0..500)
            .map(|n| format!("{prefix}-{n}"))
            .find(|id| in_slice(id, "project:demo"))
            .unwrap()
    }

    #[test]
    fn a_rollout_whose_candidate_is_no_longer_the_champion_serves_it_to_no_new_card() {
        let (a, b, c) = (Some("a".repeat(64)), Some("b".repeat(64)), Some("c".repeat(64)));
        // In the canary: the owner undoes the promotion.
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let running = slice_card("run");
        assert_eq!(r.kit_for(&running, &kits.pointer("project:demo"), Mode::Auto), b);
        owner_sets(&mut kits, a.clone(), 3 * DAY);
        let pointer = kits.pointer("project:demo");
        assert!(
            (0..300).all(|n| r.kit_for(&format!("new-{n}"), &pointer, Mode::Auto) == a),
            "no new card gets the candidate, in the slice or not"
        );
        assert_eq!(r.phase, Phase::Superseded);
        assert!(!r.open());
        assert_eq!(
            r.kit_for(&running, &pointer, Mode::Auto),
            b,
            "the running card keeps its kit"
        );
        let critical = CardOutcome {
            critical_violation: true,
            ..CardOutcome::default()
        };
        assert_eq!(
            r.observe(&running, &critical, &pointer, Mode::Auto, TsUs(4 * DAY)),
            Step::Nothing,
            "nothing more is counted or rolled back"
        );
        assert_eq!(r.rollback(&pointer), Err(Refused::NoCause));
        // On probation: the sealed audit reverts the scope to another kit; the first step to see it ends the rollout.
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        healthy(&mut r, &kits, CANARY_MIN_CARDS);
        assert_eq!(
            r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(9 * DAY + 1)),
            Step::Graduated
        );
        owner_sets(&mut kits, c.clone(), 10 * DAY);
        let pointer = kits.pointer("project:demo");
        assert_eq!(r.tick(&pointer, Mode::Auto, TsUs(10 * DAY)), Step::Superseded);
        assert_eq!(r.tick(&pointer, Mode::Auto, TsUs(11 * DAY)), Step::Nothing, "once");
        assert!((0..100).all(|n| r.kit_for(&format!("p-{n}"), &pointer, Mode::Auto) == c));
        // A crash after the rollback was journaled and before the rollout was saved: the kept rollout still says
        // canary; on restart the first step ends it and it is saved closed.
        let dir = tempfile::tempdir().unwrap();
        let store = EvalStore::open(
            dir.path(),
            crate::modes::Custody::SharedUser,
            crate::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap();
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let card = slice_card("crash");
        r.kit_for(&card, &kits.pointer("project:demo"), Mode::Auto);
        r.save(&store).unwrap();
        assert!(matches!(
            r.observe(
                &card,
                &critical,
                &kits.pointer("project:demo"),
                Mode::Auto,
                TsUs(3 * DAY)
            ),
            Step::Tripped(_)
        ));
        kits.submit(r.rollback(&kits.pointer("project:demo")).unwrap(), 3 * DAY)
            .unwrap();
        // (crash: the tripped rollout was never saved)
        let mut resumed = Rollout::load(&store, "project:demo").unwrap();
        assert_eq!(resumed.phase, Phase::Canary);
        let pointer = kits.pointer("project:demo");
        assert_eq!(resumed.kit_for(&slice_card("after"), &pointer, Mode::Auto), a);
        assert_eq!(resumed.phase, Phase::Superseded);
        resumed.save(&store).unwrap();
        assert_eq!(Rollout::load(&store, "project:demo").unwrap().phase, Phase::Superseded);
    }

    #[test]
    fn a_second_canary_does_not_start_while_one_is_open_in_the_scope() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let c = "c".repeat(64);
        let try_c = |kits: &Kits, current: &Rollout| {
            Rollout::start(
                &kits.pointer("project:demo"),
                Some(current),
                &c,
                &pass(),
                &history(11),
                Mode::Auto,
                false,
                TsUs(4 * DAY),
            )
        };
        assert_eq!(try_c(&kits, &r).map(|_| ()), Err(NotStarted::Running));
        healthy(&mut r, &kits, CANARY_MIN_CARDS);
        r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(9 * DAY + 1));
        assert_eq!(r.phase, Phase::Probation);
        assert_eq!(
            try_c(&kits, &r).map(|_| ()),
            Err(NotStarted::Running),
            "on probation too"
        );
        // Once it settled, the next canary starts, and its baseline is the proven kit.
        r.phase = Phase::Settled;
        let (_, next) = try_c(&kits, &r).unwrap();
        assert_eq!(next.baseline_kit, Some("b".repeat(64)));
        // A kept rollout whose candidate the owner already undid does not hold the scope.
        let mut kits = Kits::new();
        let r = started(&mut kits);
        owner_sets(&mut kits, Some("a".repeat(64)), 3 * DAY);
        let (_, next) = try_c(&kits, &r).unwrap();
        assert_eq!(next.baseline_kit, Some("a".repeat(64)));
    }

    #[test]
    fn time_alone_never_graduates_a_canary_and_too_few_cards_roll_it_back() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let pointer = kits.pointer("project:demo");
        let b = Some("b".repeat(64));
        // Seven days and more pass with no candidate card: the canary keeps running on its slice.
        assert_eq!(r.tick(&pointer, Mode::Auto, TsUs(10 * DAY)), Step::Nothing);
        assert_eq!(r.phase, Phase::Canary);
        assert_eq!(r.kit_for(&slice_card("still"), &pointer, Mode::Auto), b);
        healthy(&mut r, &kits, CANARY_MIN_CARDS - 1);
        assert_eq!(r.tick(&pointer, Mode::Auto, TsUs(31 * DAY)), Step::Nothing);
        // Thirty days after the promotion it still has too few cards to judge: it rolls back.
        assert_eq!(r.tick(&pointer, Mode::Auto, TsUs(32 * DAY)), Step::TooFewCards);
        assert_eq!(r.phase, Phase::RolledBack);
        kits.submit(r.rollback(&pointer).unwrap(), 32 * DAY).unwrap();
        let after = kits.pointer("project:demo");
        assert_eq!(after.champion, Some("a".repeat(64)));
        assert_eq!(after.latest().unwrap().reason, "rolled_back");
        let cause = third_cause(&kits);
        assert!(cause.contains("too few cards to judge"), "{cause}");
        // With the minimum it graduates after seven days.
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        healthy(&mut r, &kits, CANARY_MIN_CARDS);
        assert_eq!(
            r.tick(&kits.pointer("project:demo"), Mode::Auto, TsUs(9 * DAY)),
            Step::Graduated
        );
    }

    #[test]
    fn a_rollout_and_a_pause_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = EvalStore::open(
            dir.path(),
            crate::modes::Custody::SharedUser,
            crate::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap();
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let card = (0..200)
            .map(|n| format!("p-{n}"))
            .find(|id| in_slice(id, "project:demo"))
            .unwrap();
        r.kit_for(&card, &kits.pointer("project:demo"), Mode::Auto);
        r.save(&store).unwrap();
        assert_eq!(Rollout::load(&store, "project:demo"), Some(r.clone()));
        assert_eq!(Rollout::load(&store, "project:demo/executor:x"), None);
        assert!(!paused(&store, "project:demo"));
        set_paused(&store, "project:demo", true).unwrap();
        assert!(paused(&store, "project:demo") && !paused(&store, "project:demo2"));
        set_paused(&store, "project:demo", false).unwrap();
        assert!(!paused(&store, "project:demo"));
    }

    /// The controller as the loop sees it: the folded `kit` documents and the domain deciding each command.
    struct Live {
        kits: Kits,
        now: i64,
    }

    impl KitJournal for Live {
        fn doc(&self, scope: &str) -> Option<Value> {
            self.kits.view.entity(kordlet_types::EntityKind::new("kit"), scope)
        }
        fn submit(&mut self, cmd: Cmd) -> Result<(), String> {
            self.kits.submit(cmd, self.now).map_err(|e| format!("{e:?}"))
        }
    }

    const S: &str = "project:demo";

    fn eval_store(dir: &std::path::Path) -> EvalStore {
        EvalStore::open(
            dir,
            crate::modes::Custody::SharedUser,
            crate::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap()
    }

    /// A scope whose champion the owner set to `a` on day one.
    fn live_with(a: &str) -> Live {
        let mut live = Live {
            kits: Kits::new(),
            now: DAY,
        };
        owner_sets(&mut live.kits, Some(a.to_string()), DAY);
        live
    }

    fn good() -> CardOutcome {
        CardOutcome {
            first_pass_ok: true,
            time_to_done_s: 900.0,
            ..CardOutcome::default()
        }
    }

    fn ids(prefix: &str, inside: bool, n: usize) -> Vec<String> {
        (0..)
            .map(|i| format!("{prefix}-{i}"))
            .filter(|id| in_slice(id, S) == inside)
            .take(n)
            .collect()
    }

    fn finished(cards: &[String], started_us: i64, outcome: CardOutcome) -> Vec<Finished> {
        cards
            .iter()
            .map(|id| Finished {
                card_id: id.clone(),
                started_us,
                outcome,
            })
            .collect()
    }

    #[test]
    fn a_card_that_finishes_before_its_start_is_recorded_is_never_held_in_flight() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let (pointer, b) = (kits.pointer("project:demo"), "b".repeat(64));
        // The finish arrives first: nothing to count, but the card is finished.
        assert_eq!(
            r.observe("early", &good(), &pointer, Mode::Auto, TsUs(2 * DAY + 1)),
            Step::Nothing
        );
        // Its start, read back later, is ignored: the rollout never waits for it.
        r.record_start("early", Some(b.clone()));
        assert_eq!(r.in_flight(), 0);
        assert_eq!(
            r.observe("early", &good(), &pointer, Mode::Auto, TsUs(2 * DAY + 2)),
            Step::Nothing
        );
        assert_eq!((r.in_flight(), r.canary_cards), (0, 0));
        // A card whose start came first is still counted, once.
        r.record_start("on-time", Some(b));
        assert_eq!(r.in_flight(), 1);
        r.observe("on-time", &good(), &pointer, Mode::Auto, TsUs(2 * DAY + 3));
        r.observe("on-time", &good(), &pointer, Mode::Auto, TsUs(2 * DAY + 4));
        assert_eq!((r.in_flight(), r.canary_cards), (0, 1));
    }

    #[test]
    fn a_finished_card_handed_over_again_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = eval_store(dir.path());
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut live = live_with(&a);
        let (decision, hist) = (pass(), history(11));
        let gated = Gated {
            candidate: &b,
            decision: &decision,
            history: &hist,
        };
        live.now = 2 * DAY;
        drive(&store, &mut live, S, Mode::Auto, Some(gated), &[], &[], TsUs(2 * DAY)).unwrap();
        let t0 = 2 * DAY + 1;
        let mut done = finished(&ids("in", true, 3), t0, good());
        done.extend(finished(&ids("out", false, 2), t0, good()));
        // The same finished cards reach three passes (a re-read journal, a restart from the resume point): each
        // candidate card is counted once, and none is held as in flight again.
        for pass in 0..3 {
            live.now = 3 * DAY + pass;
            drive(&store, &mut live, S, Mode::Auto, None, &done, &[], TsUs(3 * DAY + pass)).unwrap();
            let kept = Rollout::load(&store, S).unwrap();
            assert_eq!(kept.canary_cards, 3, "pass {pass}");
            assert_eq!(kept.in_flight(), 0, "pass {pass}");
        }
        let mut kept = Rollout::load(&store, S).unwrap();
        assert_eq!(
            kept.observe(
                &done[0].card_id,
                &good(),
                &live.kits.pointer(S),
                Mode::Auto,
                TsUs(4 * DAY)
            ),
            Step::Nothing
        );
        kept.record_start(&done[0].card_id, Some(b.clone()));
        assert_eq!(kept.in_flight(), 0);
        // A rollout kept by an earlier release, without the counted cards, still loads.
        let mut old = serde_json::to_value(&kept).unwrap();
        old.as_object_mut().unwrap().remove("finished");
        let old: Rollout = serde_json::from_value(old).unwrap();
        assert_eq!(old.canary_cards, 3);
    }

    // A candidate card that finishes again (reopened, retried) counts once with its final outcome, as the baseline's
    // history holds it: its outcome replaces the first and the monitors are run again, so enough cards turning bad
    // trip them, and the count of canary cards does not grow.
    #[test]
    fn a_card_that_finishes_again_counts_once_with_its_final_outcome() {
        let mut kits = Kits::new();
        let mut r = started(&mut kits);
        let pointer = kits.pointer("project:demo");
        let b = "b".repeat(64);
        let ok = CardOutcome {
            first_pass_ok: true,
            time_to_done_s: 600.0,
            ..CardOutcome::default()
        };
        let mut bad = ok;
        bad.first_pass_ok = false;
        bad.failed = true;
        bad.repair_rounds = 3;
        let ids: Vec<String> = (0..12).map(|n| format!("c{n}")).collect();
        for id in &ids {
            r.record_start(id, Some(b.clone()));
            assert_eq!(r.observe(id, &ok, &pointer, Mode::Auto, TsUs(3 * DAY)), Step::Nothing);
        }
        assert_eq!(r.canary_cards, 12);
        assert_eq!(r.counted.len(), 12);
        // The same outcome again changes nothing.
        assert_eq!(
            r.observe(&ids[0], &ok, &pointer, Mode::Auto, TsUs(3 * DAY)),
            Step::Nothing
        );
        // The cards turn bad one by one: each replaces its first outcome; the monitors trip on the final outcomes.
        let mut tripped = None;
        for id in &ids {
            match r.observe(id, &bad, &pointer, Mode::Auto, TsUs(4 * DAY)) {
                Step::Tripped(t) => {
                    tripped = Some(t);
                    break;
                }
                Step::Nothing => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(tripped.is_some(), "the final outcomes trip the monitors");
        assert_eq!(r.canary_cards, 12, "no card counted twice");
        assert_eq!(r.counted.len(), 12);
        assert_eq!(r.phase, Phase::RolledBack);
        // A card the candidate did not serve, finishing again, counts for nothing.
        let mut other = started(&mut Kits::new());
        other.record_start("x", Some("a".repeat(64)));
        other.observe("x", &ok, &pointer, Mode::Auto, TsUs(3 * DAY));
        assert_eq!(
            other.observe("x", &bad, &pointer, Mode::Auto, TsUs(3 * DAY)),
            Step::Nothing
        );
        assert!(other.counted.is_empty());
    }

    #[test]
    fn the_role_promotes_on_a_pass_and_the_controller_follows_the_canary_through_graduation_and_rollback() {
        use kordlet_domain::command::kit::{canary, kit_for_card};
        let dir = tempfile::tempdir().unwrap();
        let store = eval_store(dir.path());
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut live = live_with(&a);
        let (decision, hist) = (pass(), history(11));
        let gated = Gated {
            candidate: &b,
            decision: &decision,
            history: &hist,
        };
        live.now = 2 * DAY;
        let drove = drive(&store, &mut live, S, Mode::Auto, Some(gated), &[], &[], TsUs(2 * DAY)).unwrap();
        assert_eq!(drove.journaled, 1, "one StartCanary: {:?}", drove.actions);
        let view = |live: &Live| live.kits.view.clone();
        let (inside, outside) = (ids("in", true, 16), ids("out", false, 1));
        let t0 = 2 * DAY + 1;
        assert_eq!(kit_for_card(&view(&live), S, &inside[0], TsUs(t0)), Some(b.clone()));
        assert_eq!(kit_for_card(&view(&live), S, &outside[0], TsUs(t0)), Some(a.clone()));
        let again = drive(&store, &mut live, S, Mode::Auto, Some(gated), &[], &[], TsUs(t0)).unwrap();
        assert_eq!(again.journaled, 0, "one rollout per scope");
        // Fifteen healthy candidate cards (and one baseline card, not counted) finish: the canary graduates.
        let mut done = finished(&inside[..15], t0, good());
        done.extend(finished(&outside, t0, good()));
        live.now = 3 * DAY;
        let drove = drive(&store, &mut live, S, Mode::Auto, None, &done, &[], TsUs(3 * DAY)).unwrap();
        assert_eq!(drove.journaled, 1, "{:?}", drove.actions);
        assert_eq!(canary(&view(&live), S).unwrap().phase, CanaryPhase::Probation);
        let t1 = 3 * DAY + 1;
        assert_eq!(kit_for_card(&view(&live), S, &outside[0], TsUs(t1)), Some(b.clone()));
        assert_eq!(
            kit_for_card(&view(&live), S, &outside[0], TsUs(t0)),
            Some(a.clone()),
            "a card keeps the kit it started with through the graduation"
        );
        // On probation a critical violation trips the monitors: one pointer move back to a.
        let bad = CardOutcome {
            critical_violation: true,
            ..good()
        };
        live.now = 4 * DAY;
        let before = live.kits.journaled.len();
        let drove = drive(
            &store,
            &mut live,
            S,
            Mode::Auto,
            None,
            &finished(&ids("late", false, 1), t1, bad),
            &[],
            TsUs(4 * DAY),
        )
        .unwrap();
        assert_eq!(drove.journaled, 1, "{:?}", drove.actions);
        assert_eq!(live.kits.journaled.len(), before + 1, "one journaled pointer move");
        assert_eq!(live.kits.pointer(S).champion, Some(a.clone()));
        assert_eq!(Rollout::load(&store, S).unwrap().phase, Phase::RolledBack);
        let t2 = 4 * DAY + 1;
        assert_eq!(kit_for_card(&view(&live), S, &inside[15], TsUs(t2)), Some(a.clone()));
        assert_eq!(
            kit_for_card(&view(&live), S, &inside[15], TsUs(t0)),
            Some(b.clone()),
            "a slice card that started in the canary keeps the candidate after the rollback"
        );
        // The next pass has nothing left to journal.
        let quiet = drive(&store, &mut live, S, Mode::Auto, None, &[], &[], TsUs(t2)).unwrap();
        assert_eq!(quiet.journaled, 0, "{:?}", quiet.actions);
    }

    /// A lineage whose champion (kit 4, since day 60) does worse on the sealed set than kit 3, in force on day 40.
    fn failing_lineage(live: &mut Live) -> Vec<crate::audit::Ancestor> {
        let sealed = [0.62, 0.66, 0.61, 0.57];
        let lineage: Vec<_> = ['1', '2', '3', '4']
            .iter()
            .enumerate()
            .map(|(i, c)| crate::audit::Ancestor {
                kit: c.to_string().repeat(64),
                since_us: (i as i64) * 20 * DAY,
                sealed: Some(sealed[i]),
            })
            .collect();
        for a in &lineage {
            owner_sets(&mut live.kits, Some(a.kit.clone()), a.since_us + 1);
        }
        lineage
    }

    #[test]
    fn outside_auto_the_role_starts_counts_audits_and_journals_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = eval_store(dir.path());
        let mut live = Live {
            kits: Kits::new(),
            now: 70 * DAY,
        };
        let lineage = failing_lineage(&mut live);
        let (decision, hist) = (pass(), history(11));
        let candidate = "b".repeat(64);
        let before = live.kits.journaled.len();
        for mode in [Mode::Off, Mode::Observe, Mode::Shadow] {
            let drove = drive(
                &store,
                &mut live,
                S,
                mode,
                Some(Gated {
                    candidate: &candidate,
                    decision: &decision,
                    history: &hist,
                }),
                &finished(&ids("c", true, 20), 69 * DAY, good()),
                &lineage,
                TsUs(70 * DAY),
            )
            .unwrap();
            assert_eq!(drove, Drove::default(), "{mode:?}");
        }
        assert_eq!(live.kits.journaled.len(), before, "nothing journaled");
        assert!(store.facts("loop:").is_empty(), "nothing recorded");
        assert!(Rollout::load(&store, S).is_none());
    }

    #[test]
    fn a_scope_that_leaves_auto_mid_canary_is_rolled_back_by_the_role() {
        let dir = tempfile::tempdir().unwrap();
        let store = eval_store(dir.path());
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut live = live_with(&a);
        let (decision, hist) = (pass(), history(11));
        live.now = 2 * DAY;
        let gated = Gated {
            candidate: &b,
            decision: &decision,
            history: &hist,
        };
        drive(&store, &mut live, S, Mode::Auto, Some(gated), &[], &[], TsUs(2 * DAY)).unwrap();
        live.now = 3 * DAY;
        let drove = drive(&store, &mut live, S, Mode::Observe, None, &[], &[], TsUs(3 * DAY)).unwrap();
        assert_eq!(drove.journaled, 1, "{:?}", drove.actions);
        assert!(drove.actions[0].contains("left auto"), "{:?}", drove.actions);
        assert_eq!(live.kits.pointer(S).champion, Some(a));
        let quiet = drive(&store, &mut live, S, Mode::Observe, None, &[], &[], TsUs(3 * DAY)).unwrap();
        assert_eq!(quiet.journaled, 0);
    }

    #[test]
    fn a_failed_audit_journals_its_revert_and_needs_you_item_and_the_owners_resume_reopens_promotions() {
        use kordlet_domain::command::kit::promotions_paused;
        let dir = tempfile::tempdir().unwrap();
        let store = eval_store(dir.path());
        let mut live = Live {
            kits: Kits::new(),
            now: 70 * DAY,
        };
        let lineage = failing_lineage(&mut live);
        let drove = drive(&store, &mut live, S, Mode::Auto, None, &[], &lineage, TsUs(70 * DAY)).unwrap();
        assert_eq!(
            drove.journaled, 2,
            "the revert and the needs-you item: {:?}",
            drove.actions
        );
        assert_eq!(live.kits.pointer(S).champion, Some("2".repeat(64)));
        let text = promotions_paused(&live.kits.view, S).expect("paused in the journal");
        assert!(text.contains("paused its promotions until you look"), "{text}");
        assert!(live.kits.journaled.iter().any(|e| matches!(
            &e.event,
            Event::Eval(EvalEvent::AuditFailed(a)) if a.scope == S
        )));
        assert!(paused(&store, S));
        // A passing candidate is not promoted while paused.
        let (decision, hist) = (pass(), history(11));
        let candidate = "b".repeat(64);
        let gated = Gated {
            candidate: &candidate,
            decision: &decision,
            history: &hist,
        };
        let held = drive(
            &store,
            &mut live,
            S,
            Mode::Auto,
            Some(gated),
            &[],
            &lineage,
            TsUs(71 * DAY),
        )
        .unwrap();
        assert_eq!(held.journaled, 0, "{:?}", held.actions);
        // The owner resumes in the journal; the role follows and the next pass promotes.
        live.now = 72 * DAY;
        live.kits
            .submit(
                Cmd::SetPromotions {
                    scope: S.into(),
                    paused: false,
                    needs_you: None,
                    audit: None,
                    by: "owner".into(),
                },
                72 * DAY,
            )
            .unwrap();
        let resumed = drive(
            &store,
            &mut live,
            S,
            Mode::Auto,
            Some(gated),
            &[],
            &lineage,
            TsUs(72 * DAY),
        )
        .unwrap();
        assert!(!paused(&store, S));
        assert_eq!(resumed.journaled, 1, "{:?}", resumed.actions);
        assert_eq!(live.kits.pointer(S).champion, Some(candidate));
    }
}
