//! Command family `kit`: the champion pointer, the rollout and the promotions pause of each kit scope
//! (`ARCHITECTURE.md` 7.2, 7.8, P7-01, P7-07).
//!
//! `SetChampion` moves a scope's pointer to a variant (or back to none). The caller (the gate, a monitor's rollback,
//! the owner) has already stored and validated the variant in the content store; the domain checks the scope key and
//! the hash's shape and keeps the history. A move may say why in plain words (`cause`, at most [`CAUSE_MAX`]
//! characters, one line); a rollback must.
//!
//! `StartCanary` is the eval plane's promotion: in one decision it moves the pointer to the candidate (`promoted`)
//! and opens the scope's rollout (`kit.canary_set`, phase `canary`), so no card ever sees the candidate without the
//! slice. `SetCanary` graduates it (`probation`, every new card) and settles it. A pointer move away from an open
//! rollout's candidate (a rollback, the owner's undo, the audit's revert) ends that rollout in the same fold
//! (`rolled_back` or `superseded`): there is no second event to lose. `SetPromotions` pauses a scope's promotions
//! with a needs-you text in plain words (the sealed audit failed; journaled with its `eval.audit_failed` record) or
//! resumes them (the owner); a paused scope starts no canary.
//!
//! Which kit a card runs on is one pure function both planes use, [`choose`]: the candidate for the [`in_slice`]
//! cards during a canary, the baseline for the others, the champion otherwise. The controller asks it as of the
//! card's start ([`kit_for_card`]), so a card keeps its kit through a graduation, a rollback or a later promotion.
//! Without a rollout the answer is the champion as of that time, exactly as before.
//!
//! The document on `kit:<scope>`: `scope`, `champion`, `history` (a list of `{variant, previous, reason, at_us,
//! cause?}`), `canary` and `canary_history` (`{candidate, baseline, phase, pct, at_us, cause?}`), and `promotions`
//! (`{paused, needs_you?, by, at_us}`).

use kordlet_types::events::eval::{AuditFailed, EvalEvent};
use kordlet_types::events::kit::{CanarySet, ChampionSet, KitEvent, PromotionsSet};
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// The entity kind and stream prefix of a kit scope.
pub const KIND: &str = "kit";
/// The most history entries a scope keeps.
pub const HISTORY: usize = 50;
/// The longest cause a move may carry.
pub const CAUSE_MAX: usize = 500;
/// The longest needs-you text a pause may carry.
pub const NEEDS_YOU_MAX: usize = 2_000;
/// The canary's share of new cards, in percent.
pub const CANARY_PCT: u32 = 20;

/// Commands of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    SetChampion {
        scope: String,
        variant: Option<String>,
        reason: String,
        /// Why, in plain words; required for `rolled_back`.
        cause: Option<String>,
        by: String,
        /// When set, the move applies only if the scope's latest move happened at this time (an undo of a change that
        /// is no longer the latest is refused instead of overwriting the newer one).
        expect_latest_us: Option<i64>,
    },
    /// Promotes `candidate` and opens its canary in one decision.
    StartCanary {
        scope: String,
        candidate: String,
        cause: Option<String>,
        by: String,
        /// As for `SetChampion`: the time of the scope's latest move the promotion was decided against.
        expect_latest_us: Option<i64>,
    },
    /// Moves the open rollout of `candidate` to `probation` or `settled`.
    SetCanary {
        scope: String,
        candidate: String,
        phase: String,
        cause: Option<String>,
        by: String,
    },
    /// Pauses (with the needs-you text, and the audit's record when it is the audit) or resumes promotions.
    SetPromotions {
        scope: String,
        paused: bool,
        needs_you: Option<String>,
        audit: Option<Box<AuditFailed>>,
        by: String,
    },
}

/// Replies of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    ChampionSet { scope: String, previous: Option<String> },
    CanarySet { scope: String, phase: String },
    PromotionsSet { scope: String, paused: bool },
}

/// Where a rollout is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryPhase {
    /// The candidate serves the [`in_slice`] cards; the others keep the baseline.
    Canary,
    /// The candidate serves every new card, monitors still armed.
    Probation,
    /// Done: the candidate is the champion.
    Settled,
    /// The pointer moved back (a monitor trip, the scope leaving `auto`, too few cards).
    RolledBack,
    /// The pointer moved elsewhere (the owner, the audit).
    Superseded,
}

impl CanaryPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            CanaryPhase::Canary => "canary",
            CanaryPhase::Probation => "probation",
            CanaryPhase::Settled => "settled",
            CanaryPhase::RolledBack => "rolled_back",
            CanaryPhase::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Option<CanaryPhase> {
        Some(match s {
            "canary" => CanaryPhase::Canary,
            "probation" => CanaryPhase::Probation,
            "settled" => CanaryPhase::Settled,
            "rolled_back" => CanaryPhase::RolledBack,
            "superseded" => CanaryPhase::Superseded,
            _ => return None,
        })
    }

    /// Whether the rollout still needs watching.
    pub fn open(self) -> bool {
        matches!(self, CanaryPhase::Canary | CanaryPhase::Probation)
    }
}

/// A scope's rollout as journaled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canary {
    pub candidate: String,
    pub baseline: Option<String>,
    pub phase: CanaryPhase,
    pub pct: u32,
}

impl Canary {
    /// A `canary` or `canary_history` entry of the scope document.
    pub fn from_value(v: &Value) -> Option<Canary> {
        Some(Canary {
            candidate: v.get("candidate")?.as_str()?.to_string(),
            baseline: v.get("baseline").and_then(Value::as_str).map(str::to_string),
            phase: CanaryPhase::parse(v.get("phase")?.as_str()?)?,
            pct: v
                .get("pct")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .unwrap_or(CANARY_PCT),
        })
    }
}

/// Whether a card of `scope` falls in a canary slice of `pct` percent, by hash of the card id.
pub fn in_slice(card_id: &str, scope: &str, pct: u32) -> bool {
    let h = kordlet_types::sha256(format!("{scope}:{card_id}").as_bytes());
    u32::from(u16::from_be_bytes([h[0], h[1]])) % 100 < pct
}

/// The kit a card of `scope` starting now runs on, given the live `champion` and the scope's rollout: during a
/// canary of the champion, the candidate for the cards in the slice and the baseline for the others; otherwise the
/// champion (on probation and once settled that is the candidate; after a rollback, or once the rollout was
/// superseded, whatever the pointer says now). `None` falls back to the less specific layers.
pub fn choose(scope: &str, card_id: &str, champion: Option<&str>, canary: Option<&Canary>) -> Option<String> {
    match canary {
        Some(c) if c.phase == CanaryPhase::Canary && champion == Some(c.candidate.as_str()) => {
            if in_slice(card_id, scope, c.pct) {
                Some(c.candidate.clone())
            } else {
                c.baseline.clone()
            }
        }
        _ => champion.map(str::to_string),
    }
}

/// The champion of the scope document `doc` as of `at_us` (`None` before its first move).
pub fn champion_at(doc: &Value, at_us: i64) -> Option<String> {
    entry_at(doc, "history", at_us).and_then(|h| h.get("variant").and_then(Value::as_str).map(str::to_string))
}

/// The rollout of the scope document `doc` as of `at_us`.
pub fn canary_at(doc: &Value, at_us: i64) -> Option<Canary> {
    entry_at(doc, "canary_history", at_us).and_then(Canary::from_value)
}

fn entry_at<'a>(doc: &'a Value, list: &str, at_us: i64) -> Option<&'a Value> {
    doc.get(list)?
        .as_array()?
        .iter()
        .rev()
        .find(|h| h.get("at_us").and_then(Value::as_i64).unwrap_or(0) <= at_us)
}

fn doc(view: &dyn View, scope: &str) -> Option<Value> {
    view.entity(kordlet_types::EntityKind::new(KIND), scope)
}

/// The kit card `card_id` of `scope` runs on, the card having started at `started`: [`choose`] as of that time. A
/// card's start never changes, so neither does its kit. Without a rollout this is the champion as of `started`.
pub fn kit_for_card(view: &dyn View, scope: &str, card_id: &str, started: TsUs) -> Option<String> {
    let d = doc(view, scope)?;
    choose(
        scope,
        card_id,
        champion_at(&d, started.0).as_deref(),
        canary_at(&d, started.0).as_ref(),
    )
}

/// The pointer key of each layer above L0 for a step that runs on `executor` in `project`, least specific first, as
/// `(layer number, key)`: the keys `kordlet_kit::layers::KitScope::keys` answers.
pub fn layer_keys(executor: &str, project: &str) -> [(u8, String); 4] {
    [
        (1, "global".to_string()),
        (2, format!("executor:{executor}")),
        (3, format!("project:{project}")),
        (4, format!("project:{project}/executor:{executor}")),
    ]
}

/// The card a run belongs to and when that card started. The card is the run's board card (`card_id`), or the run
/// itself when it has none; it started when its first run was created (the card's earlier runs, `run_id` and
/// `run_history`, and this one), so a retried card keeps its start. `None` when no creation time parses.
pub fn card_of_run(view: &dyn View, run: &Map<String, Value>) -> Option<(String, TsUs)> {
    let created = |r: &Map<String, Value>| {
        r.get("created_at")
            .and_then(Value::as_str)
            .and_then(|t| kordlet_types::parse_rfc3339(&t.replace('Z', "+00:00")))
    };
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
    let card_id = run.get("card_id").and_then(Value::as_str).filter(|c| !c.is_empty());
    let mut started = created(run);
    if let Some(card) = card_id.and_then(|c| view.card(c)) {
        let card = crate::entities::run::V1Entity::to_v1(&card);
        let earlier = card
            .get("run_history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .chain(card.get("run_id"))
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty() && *id != run_id);
        for id in earlier {
            let at = view
                .run(id)
                .and_then(|r| crate::entities::run::V1Entity::to_v1(&r).as_object().and_then(created));
            started = match (started, at) {
                (Some(a), Some(b)) => Some(TsUs(a.0.min(b.0))),
                (a, b) => a.or(b),
            };
        }
    }
    Some((card_id.unwrap_or(run_id).to_string(), started?))
}

/// The variant of each layer above L0 a step of `run` that runs on `executor` uses, least specific first, as
/// `(layer number, variant)`: [`kit_for_card`] for each of [`layer_keys`] as of the card's start ([`card_of_run`]).
/// Empty means the builtin kit alone, which is every installation without a champion pointer.
pub fn step_layers(view: &dyn View, run: &Map<String, Value>, executor: &str) -> Vec<(u8, String)> {
    let project = run.get("project").and_then(Value::as_str).unwrap_or_default();
    let keys = layer_keys(executor, project);
    // Without a kit document in scope there is nothing to choose: the common case answers before reading the card.
    if keys.iter().all(|(_, key)| doc(view, key).is_none()) {
        return Vec::new();
    }
    let Some((card, started)) = card_of_run(view, run) else {
        return Vec::new();
    };
    keys.into_iter()
        .filter_map(|(layer, key)| kit_for_card(view, &key, &card, started).map(|v| (layer, v)))
        .collect()
}

/// The current champion of a scope.
pub fn champion(view: &dyn View, scope: &str) -> Option<String> {
    doc(view, scope).and_then(|d| d.get("champion").and_then(Value::as_str).map(str::to_string))
}

/// The current rollout of a scope.
pub fn canary(view: &dyn View, scope: &str) -> Option<Canary> {
    doc(view, scope).and_then(|d| d.get("canary").and_then(Canary::from_value))
}

/// The needs-you text while a scope's promotions are paused.
pub fn promotions_paused(view: &dyn View, scope: &str) -> Option<String> {
    let d = doc(view, scope)?;
    let p = d.get("promotions")?;
    p.get("paused")
        .and_then(Value::as_bool)
        .filter(|paused| *paused)
        .map(|_| {
            p.get("needs_you")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
}

/// The layer (1 to 4) a scope key belongs to, if it is well formed: `global` (1), `executor:<family>` (2),
/// `project:<id>` (3), `project:<id>/executor:<family>` (4).
pub fn scope_layer(key: &str) -> Option<u8> {
    let name_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 80
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if key == "global" {
        return Some(1);
    }
    if let Some(e) = key.strip_prefix("executor:") {
        return name_ok(e).then_some(2);
    }
    let rest = key.strip_prefix("project:")?;
    match rest.split_once("/executor:") {
        Some((p, e)) => (name_ok(p) && name_ok(e)).then_some(4),
        None => name_ok(rest).then_some(3),
    }
}

fn hash_ok(h: &str) -> bool {
    h.len() == 64 && h.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn one_line(text: Option<String>, max: usize, what: &str) -> Result<Option<String>, Rejection> {
    let text = text.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
    if text
        .as_deref()
        .is_some_and(|c| c.chars().count() > max || c.chars().any(char::is_control))
    {
        return Err(Rejection::BadRequest(format!(
            "{what} is one line of at most {max} characters"
        )));
    }
    Ok(text)
}

fn check_scope(scope: &str) -> Result<(), Rejection> {
    if scope_layer(scope).is_none() {
        return Err(Rejection::BadRequest("unknown kit scope".into()));
    }
    Ok(())
}

fn check_latest(view: &dyn View, scope: &str, expect_latest_us: Option<i64>) -> Result<(), Rejection> {
    let Some(expected) = expect_latest_us else {
        return Ok(());
    };
    let latest = doc(view, scope)
        .and_then(|d| {
            d.get("history")
                .and_then(Value::as_array)
                .and_then(|h| h.last().cloned())
        })
        .and_then(|h| h.get("at_us").and_then(Value::as_i64));
    if latest != Some(expected) {
        return Err(Rejection::Conflict("the scope changed since; look again".into()));
    }
    Ok(())
}

fn event(scope: &str, e: KitEvent, by: &str) -> NewEvent {
    NewEvent {
        stream: format!("{KIND}:{scope}"),
        event: Event::Kit(e),
        actor: by.to_string(),
        cause: None,
        corr: None,
    }
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::SetChampion {
            scope,
            variant,
            reason,
            cause,
            by,
            expect_latest_us,
        } => set_champion(ctx, scope, variant, reason, cause, by, expect_latest_us),
        Cmd::StartCanary {
            scope,
            candidate,
            cause,
            by,
            expect_latest_us,
        } => start_canary(ctx, scope, candidate, cause, by, expect_latest_us),
        Cmd::SetCanary {
            scope,
            candidate,
            phase,
            cause,
            by,
        } => set_canary(ctx, scope, candidate, phase, cause, by),
        Cmd::SetPromotions {
            scope,
            paused,
            needs_you,
            audit,
            by,
        } => set_promotions(ctx, scope, paused, needs_you, audit, by),
    }
}

fn set_champion(
    ctx: &mut Ctx<'_>,
    scope: String,
    variant: Option<String>,
    reason: String,
    cause: Option<String>,
    by: String,
    expect_latest_us: Option<i64>,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    if variant.as_deref().is_some_and(|v| !hash_ok(v)) {
        return Err(Rejection::BadRequest("a variant is a 64 hex hash".into()));
    }
    if !matches!(reason.as_str(), "promoted" | "rolled_back" | "owner") {
        return Err(Rejection::BadRequest("reason is promoted, rolled_back or owner".into()));
    }
    let cause = one_line(cause, CAUSE_MAX, "a cause")?;
    if reason == "rolled_back" && cause.is_none() {
        return Err(Rejection::BadRequest("a rollback says why in plain words".into()));
    }
    check_latest(ctx.view, &scope, expect_latest_us)?;
    let previous = champion(ctx.view, &scope);
    if previous == variant {
        return Err(Rejection::Conflict("that variant is already the champion".into()));
    }
    let e = KitEvent::ChampionSet(ChampionSet {
        scope: scope.clone(),
        variant,
        previous: previous.clone(),
        reason,
        at_us: ctx.now.0,
        cause,
    });
    let mut d = Decision::events(vec![event(&scope, e, &by)]);
    d.reply = crate::Reply::Kit(Reply::ChampionSet { scope, previous });
    Ok(d)
}

fn start_canary(
    ctx: &mut Ctx<'_>,
    scope: String,
    candidate: String,
    cause: Option<String>,
    by: String,
    expect_latest_us: Option<i64>,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    if !hash_ok(&candidate) {
        return Err(Rejection::BadRequest("a variant is a 64 hex hash".into()));
    }
    let cause = one_line(cause, CAUSE_MAX, "a cause")?;
    if promotions_paused(ctx.view, &scope).is_some() {
        return Err(Rejection::Conflict(
            "promotions are paused in this scope until the owner looks at the sealed audit".into(),
        ));
    }
    let previous = champion(ctx.view, &scope);
    if canary(ctx.view, &scope).is_some_and(|c| c.phase.open() && previous.as_deref() == Some(c.candidate.as_str())) {
        return Err(Rejection::Conflict("a canary is already running in this scope".into()));
    }
    check_latest(ctx.view, &scope, expect_latest_us)?;
    if previous.as_deref() == Some(candidate.as_str()) {
        return Err(Rejection::Conflict("that variant is already the champion".into()));
    }
    let promoted = KitEvent::ChampionSet(ChampionSet {
        scope: scope.clone(),
        variant: Some(candidate.clone()),
        previous: previous.clone(),
        reason: "promoted".into(),
        at_us: ctx.now.0,
        cause: cause.clone(),
    });
    let opened = KitEvent::CanarySet(CanarySet {
        scope: scope.clone(),
        candidate,
        baseline: previous.clone(),
        phase: CanaryPhase::Canary.as_str().into(),
        pct: CANARY_PCT,
        at_us: ctx.now.0,
        cause: None,
    });
    let mut d = Decision::events(vec![event(&scope, promoted, &by), event(&scope, opened, &by)]);
    d.reply = crate::Reply::Kit(Reply::ChampionSet { scope, previous });
    Ok(d)
}

fn set_canary(
    ctx: &mut Ctx<'_>,
    scope: String,
    candidate: String,
    phase: String,
    cause: Option<String>,
    by: String,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    let to = CanaryPhase::parse(&phase)
        .filter(|p| matches!(p, CanaryPhase::Probation | CanaryPhase::Settled))
        .ok_or_else(|| Rejection::BadRequest("a rollout moves to probation or settled".into()))?;
    let cause = one_line(cause, CAUSE_MAX, "a cause")?;
    let current = canary(ctx.view, &scope)
        .filter(|c| c.candidate == candidate && c.phase.open())
        .ok_or_else(|| Rejection::Conflict("no open rollout of that variant in this scope".into()))?;
    if champion(ctx.view, &scope).as_deref() != Some(candidate.as_str()) {
        return Err(Rejection::Conflict("that variant is no longer the champion".into()));
    }
    let legal = matches!(
        (current.phase, to),
        (CanaryPhase::Canary, CanaryPhase::Probation) | (CanaryPhase::Probation, CanaryPhase::Settled)
    );
    if !legal {
        return Err(Rejection::Conflict(format!(
            "a rollout in {} does not move to {}",
            current.phase.as_str(),
            to.as_str()
        )));
    }
    let e = KitEvent::CanarySet(CanarySet {
        scope: scope.clone(),
        candidate,
        baseline: current.baseline,
        phase: to.as_str().into(),
        pct: current.pct,
        at_us: ctx.now.0,
        cause,
    });
    let mut d = Decision::events(vec![event(&scope, e, &by)]);
    d.reply = crate::Reply::Kit(Reply::CanarySet { scope, phase });
    Ok(d)
}

fn set_promotions(
    ctx: &mut Ctx<'_>,
    scope: String,
    paused: bool,
    needs_you: Option<String>,
    audit: Option<Box<AuditFailed>>,
    by: String,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    let needs_you = one_line(needs_you, NEEDS_YOU_MAX, "a needs-you text")?;
    let mut events = Vec::new();
    if paused {
        if needs_you.is_none() {
            return Err(Rejection::BadRequest("a pause says why in plain words".into()));
        }
        if let Some(a) = audit {
            if a.scope != scope {
                return Err(Rejection::BadRequest("the audit is of another scope".into()));
            }
            events.push(NewEvent {
                stream: format!("eval:audit:{scope}"),
                event: Event::Eval(EvalEvent::AuditFailed(*a)),
                actor: by.clone(),
                cause: None,
                corr: None,
            });
        }
    } else {
        if audit.is_some() {
            return Err(Rejection::BadRequest("a resume carries no audit".into()));
        }
        if promotions_paused(ctx.view, &scope).is_none() {
            return Err(Rejection::Conflict("promotions are not paused in this scope".into()));
        }
    }
    let e = KitEvent::PromotionsSet(PromotionsSet {
        scope: scope.clone(),
        paused,
        needs_you: needs_you.filter(|_| paused),
        by: by.clone(),
        at_us: ctx.now.0,
    });
    events.push(event(&scope, e, &by));
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Kit(Reply::PromotionsSet { scope, paused });
    Ok(d)
}

fn push_bounded(map: &mut Map<String, Value>, list: &str, entry: Value) {
    let mut history: Vec<Value> = map.get(list).and_then(Value::as_array).cloned().unwrap_or_default();
    history.push(entry);
    if history.len() > HISTORY {
        history.drain(..history.len() - HISTORY);
    }
    map.insert(list.into(), Value::Array(history));
}

/// Registration point: folds one event of the `KitEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &KitEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    match event {
        KitEvent::ChampionSet(e) => {
            map.insert("scope".into(), json!(e.scope));
            map.insert("champion".into(), json!(e.variant));
            let mut entry = json!({"variant": e.variant, "previous": e.previous, "reason": e.reason, "at_us": e.at_us});
            if let Some(cause) = &e.cause {
                entry["cause"] = json!(cause);
            }
            push_bounded(&mut map, "history", entry);
            // A move away from an open rollout's candidate ends that rollout in the same fold.
            let ended = map
                .get("canary")
                .and_then(Canary::from_value)
                .filter(|c| c.phase.open() && e.variant.as_deref() != Some(c.candidate.as_str()));
            if let Some(mut c) = map.get("canary").cloned().filter(|_| ended.is_some()) {
                let phase = if e.reason == "rolled_back" {
                    CanaryPhase::RolledBack
                } else {
                    CanaryPhase::Superseded
                };
                c["phase"] = json!(phase.as_str());
                c["at_us"] = json!(e.at_us);
                if let Some(cause) = &e.cause {
                    c["cause"] = json!(cause);
                } else if let Some(o) = c.as_object_mut() {
                    o.remove("cause");
                }
                map.insert("canary".into(), c.clone());
                push_bounded(&mut map, "canary_history", c);
            }
        }
        KitEvent::CanarySet(e) => {
            map.insert("scope".into(), json!(e.scope));
            let mut entry = json!({"candidate": e.candidate, "baseline": e.baseline, "phase": e.phase, "pct": e.pct,
                "at_us": e.at_us});
            if let Some(cause) = &e.cause {
                entry["cause"] = json!(cause);
            }
            map.insert("canary".into(), entry.clone());
            push_bounded(&mut map, "canary_history", entry);
        }
        KitEvent::PromotionsSet(e) => {
            map.insert("scope".into(), json!(e.scope));
            let mut entry = json!({"paused": e.paused, "by": e.by, "at_us": e.at_us});
            if let Some(text) = &e.needs_you {
                entry["needs_you"] = json!(text);
            }
            map.insert("promotions".into(), entry);
        }
    }
    doc.doc = Value::Object(map);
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

/// The scopes whose promotions are paused (key `paused`): the needs-you list reads it.
pub const PAUSED_INDEX: &str = "kit_paused";

fn by_pause(doc: &Value) -> Vec<kordlet_types::IndexArg> {
    let paused = doc
        .get("promotions")
        .and_then(|p| p.get("paused"))
        .and_then(Value::as_bool)
        == Some(true);
    if paused {
        vec![kordlet_types::IndexArg::from("paused")]
    } else {
        Vec::new()
    }
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![IndexSpec {
        name: PAUSED_INDEX,
        kind: kordlet_types::EntityKind::new(KIND),
        columns: &["paused"],
        extract: by_pause,
    }]
}

// ---- The wire form, for the eval role's channel. ----

/// The longest JSON a kit command may arrive as.
pub const WIRE_MAX: usize = 16 * 1024;

fn wire_str(o: &Map<String, Value>, key: &str) -> Result<String, String> {
    o.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{key} must be a string"))
}

fn wire_opt_str(o: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a string or null")),
    }
}

fn wire_opt_i64(o: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer or null")),
    }
}

impl Cmd {
    /// The command as one JSON object (`{"op": "set_champion" | "start_canary" | "set_canary" | "set_promotions",
    /// ...the fields}`), for a client outside the controller process. [`Cmd::from_json`] reads it back.
    pub fn to_json(&self) -> Value {
        match self {
            Cmd::SetChampion {
                scope,
                variant,
                reason,
                cause,
                by,
                expect_latest_us,
            } => json!({"op": "set_champion", "scope": scope, "variant": variant, "reason": reason,
                "cause": cause, "by": by, "expect_latest_us": expect_latest_us}),
            Cmd::StartCanary {
                scope,
                candidate,
                cause,
                by,
                expect_latest_us,
            } => json!({"op": "start_canary", "scope": scope, "candidate": candidate, "cause": cause, "by": by,
                "expect_latest_us": expect_latest_us}),
            Cmd::SetCanary {
                scope,
                candidate,
                phase,
                cause,
                by,
            } => json!({"op": "set_canary", "scope": scope, "candidate": candidate, "phase": phase,
                "cause": cause, "by": by}),
            Cmd::SetPromotions {
                scope,
                paused,
                needs_you,
                audit,
                by,
            } => json!({"op": "set_promotions", "scope": scope, "paused": paused, "needs_you": needs_you,
                "audit": audit.as_deref().map(|a| serde_json::to_value(a).unwrap_or(Value::Null)), "by": by}),
        }
    }

    /// Reads a command written by [`Cmd::to_json`]. Strict: an unknown op, an unknown key or a field of the wrong
    /// type is refused, so a client cannot smuggle a field the domain would silently ignore. The domain still decides
    /// the command as it decides every other.
    pub fn from_json(v: &Value) -> Result<Cmd, String> {
        let o = v.as_object().ok_or("a kit command must be a JSON object")?;
        let op = o.get("op").and_then(Value::as_str).ok_or("a kit command needs an op")?;
        let allowed: &[&str] = match op {
            "set_champion" => &["op", "scope", "variant", "reason", "cause", "by", "expect_latest_us"],
            "start_canary" => &["op", "scope", "candidate", "cause", "by", "expect_latest_us"],
            "set_canary" => &["op", "scope", "candidate", "phase", "cause", "by"],
            "set_promotions" => &["op", "scope", "paused", "needs_you", "audit", "by"],
            other => return Err(format!("unknown kit command {other:?}")),
        };
        if let Some(k) = o.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("unknown key {k:?} in {op}"));
        }
        Ok(match op {
            "set_champion" => Cmd::SetChampion {
                scope: wire_str(o, "scope")?,
                variant: wire_opt_str(o, "variant")?,
                reason: wire_str(o, "reason")?,
                cause: wire_opt_str(o, "cause")?,
                by: wire_str(o, "by")?,
                expect_latest_us: wire_opt_i64(o, "expect_latest_us")?,
            },
            "start_canary" => Cmd::StartCanary {
                scope: wire_str(o, "scope")?,
                candidate: wire_str(o, "candidate")?,
                cause: wire_opt_str(o, "cause")?,
                by: wire_str(o, "by")?,
                expect_latest_us: wire_opt_i64(o, "expect_latest_us")?,
            },
            "set_canary" => Cmd::SetCanary {
                scope: wire_str(o, "scope")?,
                candidate: wire_str(o, "candidate")?,
                phase: wire_str(o, "phase")?,
                cause: wire_opt_str(o, "cause")?,
                by: wire_str(o, "by")?,
            },
            _ => Cmd::SetPromotions {
                scope: wire_str(o, "scope")?,
                paused: o
                    .get("paused")
                    .and_then(Value::as_bool)
                    .ok_or("paused must be a boolean")?,
                needs_you: wire_opt_str(o, "needs_you")?,
                audit: match o.get("audit") {
                    None | Some(Value::Null) => None,
                    Some(a) => Some(Box::new(
                        AuditFailed::deserialize(a).map_err(|e| format!("audit is not an audit record: {e}"))?,
                    )),
                },
                by: wire_str(o, "by")?,
            },
        })
    }

    /// The scope the command acts on.
    pub fn scope(&self) -> &str {
        match self {
            Cmd::SetChampion { scope, .. }
            | Cmd::StartCanary { scope, .. }
            | Cmd::SetCanary { scope, .. }
            | Cmd::SetPromotions { scope, .. } => scope,
        }
    }

    /// Sets who issued the command (`by`), for a channel that knows its peer better than the peer's own claim.
    pub fn set_by(&mut self, who: &str) {
        match self {
            Cmd::SetChampion { by, .. }
            | Cmd::StartCanary { by, .. }
            | Cmd::SetCanary { by, .. }
            | Cmd::SetPromotions { by, .. } => *by = who.to_string(),
        }
    }

    /// Whether the eval plane may issue this command through its channel: a promotion with its canary, a canary
    /// phase move, a rollback (`SetChampion` with `rolled_back` and its cause) and a pause. Moving a pointer for
    /// another reason and lifting a pause stay the owner's.
    pub fn eval_may_issue(&self) -> Result<(), &'static str> {
        match self {
            Cmd::StartCanary { .. } | Cmd::SetCanary { .. } => Ok(()),
            Cmd::SetChampion { reason, .. } if reason == "rolled_back" => Ok(()),
            Cmd::SetChampion { .. } => Err("the eval plane moves a pointer only to roll back"),
            Cmd::SetPromotions { paused: true, .. } => Ok(()),
            Cmd::SetPromotions { .. } => Err("only the owner resumes promotions"),
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    fn audit() -> AuditFailed {
        AuditFailed {
            scope: "project:demo".into(),
            champion: "c".repeat(64),
            ancestor: "a".repeat(64),
            reverted_to: Some("b".repeat(64)),
            needs_you: "reverted".into(),
            at_us: 5,
        }
    }

    fn all() -> Vec<Cmd> {
        vec![
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: Some("a".repeat(64)),
                reason: "rolled_back".into(),
                cause: Some("first-pass failures rose".into()),
                by: "eval".into(),
                expect_latest_us: Some(7),
            },
            Cmd::SetChampion {
                scope: "project:demo".into(),
                variant: None,
                reason: "owner".into(),
                cause: None,
                by: "owner".into(),
                expect_latest_us: None,
            },
            Cmd::StartCanary {
                scope: "project:demo".into(),
                candidate: "b".repeat(64),
                cause: None,
                by: "eval".into(),
                expect_latest_us: Some(3),
            },
            Cmd::SetCanary {
                scope: "project:demo".into(),
                candidate: "b".repeat(64),
                phase: "probation".into(),
                cause: Some("15 cards".into()),
                by: "eval".into(),
            },
            Cmd::SetPromotions {
                scope: "project:demo".into(),
                paused: true,
                needs_you: Some("look".into()),
                audit: Some(Box::new(audit())),
                by: "eval".into(),
            },
            Cmd::SetPromotions {
                scope: "project:demo".into(),
                paused: false,
                needs_you: None,
                audit: None,
                by: "owner".into(),
            },
        ]
    }

    #[test]
    fn every_kit_command_round_trips_through_its_wire_form() {
        for c in all() {
            assert_eq!(Cmd::from_json(&c.to_json()).unwrap(), c);
            assert_eq!(c.scope(), "project:demo");
        }
    }

    #[test]
    fn the_wire_form_refuses_unknown_ops_keys_and_wrong_types() {
        let mut v = all()[2].to_json();
        v["extra"] = json!(1);
        assert!(Cmd::from_json(&v).unwrap_err().contains("unknown key"));
        assert!(Cmd::from_json(&json!({"op": "delete_everything"})).is_err());
        assert!(Cmd::from_json(&json!({"op": "start_canary", "scope": 1, "candidate": "x", "by": "e"})).is_err());
        assert!(Cmd::from_json(&json!({"op": "set_promotions", "scope": "s", "paused": "yes", "by": "e"})).is_err());
        assert!(
            Cmd::from_json(&json!({"op": "set_promotions", "scope": "s", "paused": true, "by": "e",
            "audit": {"scope": "s"}}))
            .is_err()
        );
        assert!(Cmd::from_json(&json!(["op"])).is_err());
    }

    #[test]
    fn the_eval_plane_may_roll_back_promote_and_pause_but_not_move_or_resume() {
        let allowed: Vec<bool> = all().iter().map(|c| c.eval_may_issue().is_ok()).collect();
        assert_eq!(allowed, vec![true, false, true, true, true, false]);
        let mut c = all()[1].clone();
        c.set_by("eval");
        assert!(matches!(c, Cmd::SetChampion { ref by, .. } if by == "eval"));
    }
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::engine::{Actor, Command};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(7);
        }
    }

    fn submit(view: &mut MemView, cmd: Cmd, now: i64) -> Result<Vec<NewEvent>, Rejection> {
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view,
            now: TsUs(now),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Kit(cmd), Actor::new("gate")))?;
        view.apply_events(&d.events);
        Ok(d.events)
    }

    fn run(view: &mut MemView, scope: &str, variant: Option<&str>, reason: &str) -> Result<(), Rejection> {
        let cmd = Cmd::SetChampion {
            scope: scope.into(),
            variant: variant.map(str::to_string),
            reason: reason.into(),
            cause: (reason == "rolled_back").then(|| "first-pass test failures rose after 9 cards".to_string()),
            by: "gate".into(),
            expect_latest_us: None,
        };
        submit(view, cmd, 1_800_000_000_000_000).map(|_| ())
    }

    #[test]
    fn a_champion_moves_with_its_history_and_bad_input_is_refused() {
        let mut view = MemView::new();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        run(&mut view, "project:demo", Some(&a), "promoted").unwrap();
        run(&mut view, "project:demo", Some(&b), "promoted").unwrap();
        assert_eq!(champion(&view, "project:demo"), Some(b.clone()));
        run(&mut view, "project:demo", Some(&a), "rolled_back").unwrap();
        let doc = view
            .entity(kordlet_types::EntityKind::new(KIND), "project:demo")
            .unwrap();
        assert_eq!(doc["history"].as_array().unwrap().len(), 3);
        assert_eq!(doc["history"][2]["previous"], json!(b));
        assert_eq!(
            doc["history"][2]["cause"],
            json!("first-pass test failures rose after 9 cards")
        );
        assert!(doc["history"][0].get("cause").is_none());
        assert!(run(&mut view, "project:../x", Some(&a), "promoted").is_err());
        assert!(run(&mut view, "project:demo", Some("nothex"), "promoted").is_err());
        assert!(run(&mut view, "project:demo", Some(&b), "because").is_err());
        assert!(
            run(&mut view, "project:demo", Some(&a), "promoted").is_err(),
            "already the champion"
        );
        assert_eq!(scope_layer("project:demo/executor:codex"), Some(4));
        assert_eq!(scope_layer("executor:codex"), Some(2));
    }

    const S: &str = "project:demo";

    fn start(view: &mut MemView, candidate: &str, now: i64) -> Result<Vec<NewEvent>, Rejection> {
        submit(
            view,
            Cmd::StartCanary {
                scope: S.into(),
                candidate: candidate.into(),
                cause: Some("passed the gate".into()),
                by: "eval".into(),
                expect_latest_us: None,
            },
            now,
        )
    }

    fn phase(view: &mut MemView, candidate: &str, to: &str, now: i64) -> Result<Vec<NewEvent>, Rejection> {
        submit(
            view,
            Cmd::SetCanary {
                scope: S.into(),
                candidate: candidate.into(),
                phase: to.into(),
                cause: None,
                by: "eval".into(),
            },
            now,
        )
    }

    /// A card id inside (or outside) the slice of `S`.
    fn card(inside: bool) -> String {
        (0..)
            .map(|n| format!("card-{n}"))
            .find(|id| in_slice(id, S, CANARY_PCT) == inside)
            .unwrap()
    }

    #[test]
    fn a_card_in_the_slice_gets_the_candidate_and_keeps_its_kit_through_graduation_and_rollback() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut view = MemView::new();
        run(&mut view, S, Some(&a), "owner").unwrap();
        let events = start(&mut view, &b, 10).unwrap();
        assert_eq!(events.len(), 2, "the promotion and the canary in one decision");
        let (inside, outside) = (card(true), card(false));
        assert_eq!(kit_for_card(&view, S, &inside, TsUs(11)), Some(b.clone()));
        assert_eq!(kit_for_card(&view, S, &outside, TsUs(11)), Some(a.clone()));
        assert!(start(&mut view, &"c".repeat(64), 12).is_err(), "one rollout per scope");
        assert!(phase(&mut view, &b, "settled", 12).is_err(), "a canary graduates first");
        phase(&mut view, &b, "probation", 20).unwrap();
        // Graduated: every new card gets the candidate; the cards started before keep theirs.
        assert_eq!(kit_for_card(&view, S, &outside, TsUs(21)), Some(b.clone()));
        assert_eq!(kit_for_card(&view, S, &outside, TsUs(11)), Some(a.clone()));
        assert_eq!(kit_for_card(&view, S, &inside, TsUs(11)), Some(b.clone()));
        // Rolled back on probation: one pointer move ends the rollout in its fold.
        let back = submit(
            &mut view,
            Cmd::SetChampion {
                scope: S.into(),
                variant: Some(a.clone()),
                reason: "rolled_back".into(),
                cause: Some("first-pass failures rose".into()),
                by: "eval".into(),
                expect_latest_us: None,
            },
            30,
        )
        .unwrap();
        assert_eq!(back.len(), 1, "one journaled move");
        assert_eq!(canary(&view, S).unwrap().phase, CanaryPhase::RolledBack);
        assert_eq!(kit_for_card(&view, S, &inside, TsUs(31)), Some(a.clone()));
        assert_eq!(
            kit_for_card(&view, S, &inside, TsUs(11)),
            Some(b.clone()),
            "a started card keeps it"
        );
        assert!(phase(&mut view, &b, "settled", 32).is_err(), "the rollout is over");
        // The owner promotes b again by hand: no canary is revived, every card gets the champion.
        run(&mut view, S, Some(&b), "owner").unwrap();
        assert_eq!(
            kit_for_card(&view, S, &outside, TsUs(1_900_000_000_000_000)),
            Some(b.clone())
        );
    }

    #[test]
    fn without_a_rollout_a_card_gets_the_champion_as_of_its_start() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut view = MemView::new();
        assert_eq!(kit_for_card(&view, S, "card-1", TsUs(5)), None);
        submit(
            &mut view,
            Cmd::SetChampion {
                scope: S.into(),
                variant: Some(a.clone()),
                reason: "promoted".into(),
                cause: None,
                by: "gate".into(),
                expect_latest_us: None,
            },
            10,
        )
        .unwrap();
        submit(
            &mut view,
            Cmd::SetChampion {
                scope: S.into(),
                variant: Some(b.clone()),
                reason: "promoted".into(),
                cause: None,
                by: "gate".into(),
                expect_latest_us: None,
            },
            20,
        )
        .unwrap();
        for n in 0..200 {
            let id = format!("card-{n}");
            assert_eq!(kit_for_card(&view, S, &id, TsUs(5)), None);
            assert_eq!(kit_for_card(&view, S, &id, TsUs(15)), Some(a.clone()));
            assert_eq!(kit_for_card(&view, S, &id, TsUs(25)), champion(&view, S));
        }
    }

    #[test]
    fn a_paused_scope_starts_no_canary_until_the_owner_resumes() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let mut view = MemView::new();
        run(&mut view, S, Some(&a), "owner").unwrap();
        let audit = AuditFailed {
            scope: S.into(),
            champion: a.clone(),
            ancestor: "c".repeat(64),
            reverted_to: None,
            needs_you: "The monthly sealed audit found kit aaaaaaaa worse.".into(),
            at_us: 10,
        };
        let pause = |view: &mut MemView, needs: Option<&str>, now| {
            submit(
                view,
                Cmd::SetPromotions {
                    scope: S.into(),
                    paused: true,
                    needs_you: needs.map(str::to_string),
                    audit: Some(Box::new(audit.clone())),
                    by: "eval".into(),
                },
                now,
            )
        };
        assert!(pause(&mut view, None, 10).is_err(), "a pause says why");
        let events = pause(&mut view, Some(&audit.needs_you), 10).unwrap();
        assert_eq!(events[0].stream, format!("eval:audit:{S}"));
        assert!(matches!(events[0].event, Event::Eval(EvalEvent::AuditFailed(_))));
        assert_eq!(promotions_paused(&view, S).as_deref(), Some(audit.needs_you.as_str()));
        assert!(matches!(start(&mut view, &b, 11), Err(Rejection::Conflict(_))));
        let resume = Cmd::SetPromotions {
            scope: S.into(),
            paused: false,
            needs_you: None,
            audit: None,
            by: "owner".into(),
        };
        submit(&mut view, resume.clone(), 12).unwrap();
        assert_eq!(promotions_paused(&view, S), None);
        assert!(submit(&mut view, resume, 13).is_err(), "not paused");
        start(&mut view, &b, 14).unwrap();
    }
}

/// Dispatch on the card's kit (P7-01, P7-07): the prompt is rendered from it and the attempt records it.
#[cfg(test)]
mod dispatch_tests {
    use kordlet_types::events::kit::{CanarySet, ChampionSet, KitEvent};
    use kordlet_types::{Event, NewEvent};
    use serde_json::{Value, json};

    use super::*;
    use crate::engine::Decision;
    use crate::entities::card::Card;
    use crate::lease::testing::{Fake, NoKit, T0, World};
    use crate::prompts::{ImplementTaskVars, KitRecord, Layers, PromptKey, PromptVars, Prompts, Rendered};
    use crate::reply::Reply;

    const S: &str = "project:demo";
    const MIN: i64 = 60_000_000;

    /// A kit that overlays: every answer says which layers it came from, so a test sees whether they were asked.
    struct Overlay;

    fn hash_of(layers: &Layers) -> String {
        hex::encode(kordlet_types::sha256(format!("{layers:?}").as_bytes()))
    }

    impl Prompts for Overlay {
        fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
            NoKit.render(key, vars)
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
        fn render_layered(&self, layers: &Layers, key: PromptKey, _: &PromptVars) -> Rendered {
            let from: Vec<String> = layers.iter().map(|(n, v)| format!("L{n}:{}", &v[..4])).collect();
            Rendered {
                text: format!("{} from {}", key.name(), from.join(",")),
                kit_hash: hash_of(layers),
            }
        }
        fn resolved(&self, layers: &Layers) -> Option<KitRecord> {
            let mut labels = vec!["L0".to_string()];
            labels.extend(layers.iter().map(|(n, v)| format!("L{n}:{v}")));
            Some(KitRecord {
                hash: hash_of(layers),
                layers: labels,
            })
        }
    }

    fn kit_event(scope: &str, e: KitEvent) -> NewEvent {
        NewEvent {
            stream: format!("kit:{scope}"),
            event: Event::Kit(e),
            actor: "eval".into(),
            cause: None,
            corr: None,
        }
    }

    fn moved_in(scope: &str, variant: &str, at_us: i64) -> NewEvent {
        kit_event(
            scope,
            KitEvent::ChampionSet(ChampionSet {
                scope: scope.into(),
                variant: Some(variant.to_string()),
                previous: None,
                reason: "promoted".into(),
                at_us,
                cause: None,
            }),
        )
    }

    fn moved(variant: &str, at_us: i64) -> NewEvent {
        moved_in(S, variant, at_us)
    }

    fn canary(candidate: &str, baseline: &str, phase: &str, at_us: i64) -> NewEvent {
        kit_event(
            S,
            KitEvent::CanarySet(CanarySet {
                scope: S.into(),
                candidate: candidate.to_string(),
                baseline: Some(baseline.to_string()),
                phase: phase.into(),
                pct: CANARY_PCT,
                at_us,
                cause: None,
            }),
        )
    }

    fn iso(at_us: i64) -> String {
        kordlet_types::rfc3339(TsUs(at_us))
    }

    /// A world with one queued plan step of `run-1`, a run of `card` created at `created`; the card's earlier run
    /// `run-0` (if any) was created at `earlier`.
    fn world(card: Option<&str>, created: i64, earlier: Option<i64>) -> World {
        let mut w = World::new();
        let mut run = json!({"id": "run-1", "project": "demo", "status": "planning", "cycle": 0,
            "created_at": iso(created), "summary": "s"});
        if let Some(card) = card {
            run["card_id"] = json!(card);
            let mut doc = json!({"id": card, "project": "demo", "run_id": "run-1", "run_history": []});
            if let Some(at) = earlier {
                w.put_run(
                    json!({"id": "run-0", "project": "demo", "status": "failed", "card_id": card,
                    "created_at": iso(at), "summary": "s"}),
                );
                doc["run_history"] = json!(["run-0"]);
            }
            w.view.put(&Card::from_v1(&doc).unwrap());
        }
        w.put_run(run);
        w.put_worker("worker-1");
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {},
            "harness": "codex", "worker_id": null, "lease_token": null, "lease_until": null,
            "prompt": "plan", "limits": {"timeout_s": 1800}}),
        );
        w
    }

    fn claim(w: &mut World, prompts: &dyn Prompts) -> Decision {
        let fake = Fake::default();
        let mut ctx = Ctx {
            view: &w.view,
            now: w.now,
            config: &w.config,
            flags: &w.flags,
            prompts,
            entropy: &mut w.entropy,
        };
        let d = crate::claim::claim_with(&mut ctx, "worker-1", false, None, &fake).expect("claim");
        w.commit(&d);
        d
    }

    fn job(d: &Decision) -> Value {
        match &d.reply {
            Reply::Claim { job: Some(job) } => job.clone(),
            other => panic!("not granted: {other:?}"),
        }
    }

    fn rendered(w: &mut World, prompts: &dyn Prompts) -> Rendered {
        let run = w.view.run("run-1").unwrap().to_v1();
        let ctx = Ctx {
            view: &w.view,
            now: w.now,
            config: &w.config,
            flags: &w.flags,
            prompts,
            entropy: &mut w.entropy,
        };
        let vars = PromptVars::ImplementTask(ImplementTaskVars {
            task: "Add the page.".into(),
        });
        crate::prompts::render_step(&ctx, run.as_object().unwrap(), "codex", &vars)
    }

    fn slice_card(inside: bool) -> String {
        (0..)
            .map(|n| format!("card-{n}"))
            .find(|c| in_slice(c, S, CANARY_PCT) == inside)
            .unwrap()
    }

    // Every installation today: no champion pointer, no canary. The claim and the prompt are byte-identical to the
    // plain kit's, and the overlay is never asked, whatever card the run belongs to and whatever another project's
    // scope holds.
    #[test]
    fn without_a_champion_the_claim_and_the_prompt_are_exactly_the_plain_kits() {
        for card in [None, Some(slice_card(true)), Some(slice_card(false))] {
            for other_scope in [false, true] {
                let build = || {
                    let mut w = world(card.as_deref(), T0 - 10 * MIN, Some(T0 - 60 * MIN));
                    if other_scope {
                        w.view
                            .apply_events(&[moved_in("project:other", &"a".repeat(64), T0 - 120 * MIN)]);
                    }
                    w
                };
                let (mut plain, mut layered) = (build(), build());
                let a = claim(&mut plain, &NoKit);
                let b = claim(&mut layered, &Overlay);
                assert!(a == b, "{card:?} {other_scope}: {a:?} != {b:?}");
                let granted = job(&b);
                assert!(granted.get("kit_hash").is_none() && granted.get("kit_layers").is_none());
                assert_eq!(
                    serde_json::to_string(&job(&a)).unwrap(),
                    serde_json::to_string(&granted).unwrap()
                );
                assert_eq!(
                    serde_json::to_string(&plain.view.step("job-1").unwrap().to_v1()).unwrap(),
                    serde_json::to_string(&layered.view.step("job-1").unwrap().to_v1()).unwrap()
                );
                assert_eq!(rendered(&mut layered, &Overlay), rendered(&mut plain, &NoKit));
                assert_eq!(rendered(&mut layered, &Overlay).text, "implement");
            }
        }
    }

    #[test]
    fn a_card_in_the_canary_slice_gets_the_candidates_prompt_and_its_attempt_records_that_kit() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let promoted = T0 - 30 * MIN;
        let events = [
            moved(&a, T0 - 120 * MIN),
            moved(&b, promoted),
            canary(&b, &a, "canary", promoted),
        ];
        for (inside, expect) in [(true, &b), (false, &a)] {
            let card = slice_card(inside);
            let mut w = world(Some(&card), T0 - 10 * MIN, None);
            w.view.apply_events(&events);
            let layers = vec![(3u8, expect.to_string())];
            let prompt = rendered(&mut w, &Overlay);
            assert_eq!(prompt.text, format!("implement from L3:{}", &expect[..4]), "{card}");
            assert_eq!(prompt.kit_hash, hash_of(&layers));
            let granted = job(&claim(&mut w, &Overlay));
            assert_eq!(granted["kit_hash"], json!(hash_of(&layers)), "{card}");
            assert_eq!(granted["kit_layers"], json!(["L0", format!("L3:{expect}")]));
            // Recorded on the attempt: the step the eval reads back carries it too.
            let step = w.view.step("job-1").unwrap().to_v1();
            assert_eq!(step["kit_hash"], granted["kit_hash"]);
            assert_eq!(step["kit_layers"], granted["kit_layers"]);
        }
    }

    #[test]
    fn a_card_started_before_a_promotion_keeps_its_kit_in_a_later_run() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let promoted = T0 - 30 * MIN;
        let events = [
            moved(&a, T0 - 120 * MIN),
            moved(&b, promoted),
            canary(&b, &a, "probation", promoted),
        ];
        // In the slice and past the canary, so only its start keeps it off the new champion.
        let card = slice_card(true);
        let mut w = world(Some(&card), T0 - 10 * MIN, Some(T0 - 60 * MIN));
        w.view.apply_events(&events);
        let run = w.view.run("run-1").unwrap().to_v1();
        assert_eq!(
            card_of_run(&w.view, run.as_object().unwrap()),
            Some((card.clone(), TsUs(T0 - 60 * MIN)))
        );
        assert_eq!(
            rendered(&mut w, &Overlay).text,
            format!("implement from L3:{}", &a[..4])
        );
        assert_eq!(
            job(&claim(&mut w, &Overlay))["kit_layers"],
            json!(["L0", format!("L3:{a}")])
        );
        // A card that starts after the promotion runs on the new champion.
        let mut fresh = world(Some(&slice_card(false)), T0 - 10 * MIN, None);
        fresh.view.apply_events(&events);
        assert_eq!(
            job(&claim(&mut fresh, &Overlay))["kit_layers"],
            json!(["L0", format!("L3:{b}")])
        );
    }

    #[test]
    fn a_run_without_a_card_is_its_own_card_and_an_unparsable_start_runs_on_the_builtin_kit() {
        let mut w = world(None, T0 - 10 * MIN, None);
        w.view.apply_events(&[moved(&"a".repeat(64), T0 - 120 * MIN)]);
        let run = w.view.run("run-1").unwrap().to_v1();
        let run = run.as_object().unwrap();
        assert_eq!(
            card_of_run(&w.view, run),
            Some(("run-1".to_string(), TsUs(T0 - 10 * MIN)))
        );
        assert_eq!(step_layers(&w.view, run, "codex"), vec![(3, "a".repeat(64))]);
        // Only the stages rendered from the card's kit record it; an answer or a brainstorm round still renders
        // from the builtin kit, so its attempt records none.
        use crate::prompts::step_kit;
        assert!(step_kit(&w.view, &Overlay, run, "plan", "codex").is_some());
        assert!(step_kit(&w.view, &Overlay, run, "answer", "codex").is_none());
        assert!(step_kit(&w.view, &Overlay, run, "brainstorm", "codex").is_none());
        let mut bad = run.clone();
        bad.insert("created_at".into(), json!("yesterday"));
        assert!(step_layers(&w.view, &bad, "codex").is_empty());
    }
}
