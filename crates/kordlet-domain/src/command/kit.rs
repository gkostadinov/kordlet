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
