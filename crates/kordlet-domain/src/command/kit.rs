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
//!
//! **Learning modes.** `SetMode` is the owner's switch of a scope's learning mode (`off`, `observe`, `shadow`,
//! `auto`; the eval role serves what it journals, `eval.mode_set`), decided by the rules of the eval plane's mode
//! table: `shadow` and `auto` only where custody is isolated (the controller's journaled custody fact, which the
//! caller reads and passes; never the client), `auto` only with a passing power test, and never the mode the scope is
//! in already. The power test's evidence is what the eval role measured and reported (`RecordPower`, the
//! `learning_power:<scope>` document): the eval directory may belong to another OS user, so the controller decides on
//! what the role journaled, not on files it may not read. A refusal names what is missing. The current mode is the
//! `learning_mode:<scope>` document; a scope never set is in `observe`, as the role runs it. `DemoteModes` is the
//! controller's own answer to losing custody isolation: every scope in `shadow` or `auto` goes back to `observe`,
//! journaled with the reason, and stays there until the owner sets it again on an isolated host. Power reports are
//! kept for at most [`POWER_SCOPES_MAX`] scopes.

use kordlet_types::events::eval::{AuditFailed, EvalEvent, ModeSet};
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
    /// Records that the controller's content store holds `variant` (its files validated and stored by the caller,
    /// the eval channel's `kit-put`), proposed for `scope`: the `kit_variant:<variant>` document. Recording a variant
    /// already recorded changes nothing.
    RecordVariant {
        scope: String,
        variant: String,
        files: u64,
        bytes: u64,
        by: String,
    },
    /// The owner sets `scope`'s learning mode. `custody` is the controller's journaled custody isolation fact
    /// (`isolated`, `shared_user`; `None` when it was never checked), filled in by the controller, never by a client.
    SetMode {
        scope: String,
        mode: String,
        custody: Option<String>,
        by: String,
    },
    /// The controller lost custody isolation (`custody` is the new fact, never `isolated`): `scopes`, the ones it
    /// holds in `shadow` or `auto`, go back to `observe` with `reason`. A scope no longer in those modes is left alone.
    DemoteModes {
        scopes: Vec<String>,
        custody: String,
        reason: String,
        by: String,
    },
    /// The eval role reports `scope`'s power test: its power curve (`(cases, power)` points) and the replay cases it
    /// observes per gate window. Reporting the same evidence again changes nothing.
    RecordPower {
        scope: String,
        points: Vec<(u64, f64)>,
        volume: f64,
        by: String,
    },
}

/// Replies of the `kit` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    ChampionSet {
        scope: String,
        previous: Option<String>,
    },
    CanarySet {
        scope: String,
        phase: String,
    },
    PromotionsSet {
        scope: String,
        paused: bool,
    },
    /// `new` is false when the variant was recorded before.
    VariantRecorded {
        variant: String,
        new: bool,
    },
    ModeSet {
        scope: String,
        mode: String,
        previous: String,
    },
    /// `new` is false when the evidence was the same as recorded.
    PowerRecorded {
        scope: String,
        new: bool,
    },
    /// The scopes that went back to `observe`.
    ModesDemoted {
        scopes: Vec<String>,
    },
}

/// The learning modes, least to most.
pub const MODES: [&str; 4] = ["off", "observe", "shadow", "auto"];
/// The entity kind of a scope's learning mode ([`Cmd::SetMode`]).
pub const MODE_KIND: &str = "learning_mode";
/// The entity kind of a scope's power-test evidence ([`Cmd::RecordPower`]).
pub const POWER_KIND: &str = "learning_power";
/// The power `auto` needs at the scope's observed volume (the eval plane's `gate::POWER_TARGET`).
pub const POWER_TARGET: f64 = 0.8;
/// The most points a reported power curve may hold.
pub const POWER_POINTS_MAX: usize = 32;
/// The most scopes the controller keeps a power report for.
pub const POWER_SCOPES_MAX: usize = 256;
/// The setting that lists the scopes with a power report, which bounds them.
pub const POWER_SCOPES_SETTING: &str = "learning_power_scopes";

/// A scope's learning mode: `observe` until the owner sets one.
pub fn learning_mode(view: &dyn View, scope: &str) -> String {
    view.entity(kordlet_types::EntityKind::new(MODE_KIND), scope)
        .and_then(|d| d.get("mode").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "observe".to_string())
}

/// A scope's reported power evidence: the curve and the volume.
pub fn power_evidence(view: &dyn View, scope: &str) -> Option<(Vec<(u64, f64)>, f64)> {
    let d = view.entity(kordlet_types::EntityKind::new(POWER_KIND), scope)?;
    let points = serde_json::from_value(d.get("points")?.clone()).ok()?;
    Some((points, d.get("volume")?.as_f64()?))
}

/// The power at `volume` replay cases per gate window, read from the curve: the stored point with the most cases not
/// above the volume (the curve rises with the cases, so this never overstates it); zero when there is none. The same
/// reading as the eval plane's `modes::PowerEvidence::at_volume`.
pub fn power_at_volume(points: &[(u64, f64)], volume: f64) -> f64 {
    let at = if volume.is_finite() {
        volume.max(0.0).floor() as u64
    } else {
        0
    };
    points
        .iter()
        .filter(|(n, p)| *n <= at && p.is_finite())
        .max_by_key(|(n, _)| *n)
        .map_or(0.0, |(_, p)| *p)
}

/// The entity kind of a variant whose content the controller's content store holds ([`Cmd::RecordVariant`]).
pub const VARIANT_KIND: &str = "kit_variant";

/// Whether the controller recorded that its content store holds `variant`.
pub fn variant_recorded(view: &dyn View, variant: &str) -> bool {
    view.entity(kordlet_types::EntityKind::new(VARIANT_KIND), variant)
        .is_some_and(|d| d.as_object().is_some_and(|m| !m.is_empty()))
}

/// The scope a recorded variant was admitted for ([`Cmd::RecordVariant`]); `None` when it was never recorded.
pub fn variant_scope(view: &dyn View, variant: &str) -> Option<String> {
    view.entity(kordlet_types::EntityKind::new(VARIANT_KIND), variant)
        .and_then(|d| d.get("scope").and_then(Value::as_str).map(str::to_string))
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

/// The most continuation links [`card_of_run`] follows back to the card an integration continues.
pub const LINEAGE_DEPTH: usize = 16;

/// Whether `run` is a project's workspace conversation (`kind: workspace`): a question about the whole project, not
/// about a card.
pub fn is_workspace(run: &Map<String, Value>) -> bool {
    run.get("kind").and_then(Value::as_str) == Some("workspace")
}

/// The card a run belongs to and when that card started. The card is the run's board card (`card_id`), or the run
/// itself when it has none; it started when its first run was created (the card's earlier runs, `run_id` and
/// `run_history`, and this one), so a retried card keeps its start. An integration created from a verified run (a CI
/// repair or a destination update: `continuation.seed_mode` `integration`, `continuation.source_run_id`) continues
/// that run's card, so it runs on the kit of the work it carries on, and the text its parent rendered for it agrees
/// with what its attempts record. A snapshot follow-up is new work and its own card. The lineage is followed at most
/// [`LINEAGE_DEPTH`] links, never into a workspace conversation and never into another project's run. `None` when no
/// creation time parses.
pub fn card_of_run(view: &dyn View, run: &Map<String, Value>) -> Option<(String, TsUs)> {
    let mut current = run.clone();
    let mut seen = vec![
        current
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    ];
    for _ in 0..LINEAGE_DEPTH {
        let continuation = current.get("continuation");
        let source = continuation
            .filter(|c| c.get("seed_mode").and_then(Value::as_str) == Some("integration"))
            .and_then(|c| c.get("source_run_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && !seen.iter().any(|s| s == id));
        let Some(parent) = source
            .and_then(|id| view.run(id))
            .and_then(|r| crate::entities::run::V1Entity::to_v1(&r).as_object().cloned())
            .filter(|p| !is_workspace(p) && p.get("project") == current.get("project"))
        else {
            break;
        };
        seen.push(parent.get("id").and_then(Value::as_str).unwrap_or_default().to_string());
        current = parent;
    }
    own_card(view, &current)
}

/// [`card_of_run`] of the run itself, without following a continuation.
fn own_card(view: &dyn View, run: &Map<String, Value>) -> Option<(String, TsUs)> {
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

/// The kit a step without a card runs on in `scope` as of `at`: the champion, or during a canary the baseline, since
/// only cards are in a slice.
pub fn kit_without_card(view: &dyn View, scope: &str, at: TsUs) -> Option<String> {
    let d = doc(view, scope)?;
    let champion = champion_at(&d, at.0);
    match canary_at(&d, at.0) {
        Some(c) if c.phase == CanaryPhase::Canary && champion.as_deref() == Some(c.candidate.as_str()) => c.baseline,
        _ => champion,
    }
}

/// The variant of each layer above L0 a step of `run` that runs on `executor` uses, least specific first, as
/// `(layer number, variant)`: [`kit_for_card`] for each of [`layer_keys`] as of the card's start ([`card_of_run`]).
/// A step without a card, an evidence answer in a project's workspace conversation ([`is_workspace`]), uses the
/// project's kit as of `at`, the step's creation ([`kit_without_card`]): no card is chosen, sliced or recorded for it,
/// only the kit. `at` is not read for any other run. Empty means the builtin kit alone, which is every installation
/// without a champion pointer.
pub fn step_layers(view: &dyn View, run: &Map<String, Value>, executor: &str, at: TsUs) -> Vec<(u8, String)> {
    let project = run.get("project").and_then(Value::as_str).unwrap_or_default();
    let keys = layer_keys(executor, project);
    // Without a kit document in scope there is nothing to choose: the common case answers before reading the card.
    if keys.iter().all(|(_, key)| doc(view, key).is_none()) {
        return Vec::new();
    }
    if is_workspace(run) {
        return keys
            .into_iter()
            .filter_map(|(layer, key)| kit_without_card(view, &key, at).map(|v| (layer, v)))
            .collect();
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
        Cmd::RecordVariant {
            scope,
            variant,
            files,
            bytes,
            by,
        } => record_variant(ctx, scope, variant, files, bytes, by),
        Cmd::SetMode {
            scope,
            mode,
            custody,
            by,
        } => set_mode(ctx, scope, mode, custody, by),
        Cmd::RecordPower {
            scope,
            points,
            volume,
            by,
        } => record_power(ctx, scope, points, volume, by),
        Cmd::DemoteModes {
            scopes,
            custody,
            reason,
            by,
        } => demote_modes(ctx, scopes, custody, reason, by),
    }
}

fn demote_modes(
    ctx: &mut Ctx<'_>,
    scopes: Vec<String>,
    custody: String,
    reason: String,
    by: String,
) -> Result<Decision, Rejection> {
    if custody == "isolated" {
        return Err(Rejection::BadRequest(
            "modes are demoted only when custody isolation is lost".into(),
        ));
    }
    let reason = one_line(Some(reason), CAUSE_MAX, "a reason")?.unwrap_or_default();
    if reason.is_empty() {
        return Err(Rejection::BadRequest("a demotion says why in plain words".into()));
    }
    let mut events = Vec::new();
    let mut demoted = Vec::new();
    for scope in scopes {
        check_scope(&scope)?;
        let previous = learning_mode(ctx.view, &scope);
        if previous != "shadow" && previous != "auto" {
            continue;
        }
        let mut set = Map::new();
        set.insert("scope".into(), json!(scope));
        set.insert("mode".into(), json!("observe"));
        set.insert("previous".into(), json!(previous));
        set.insert("custody".into(), json!(custody));
        set.insert("by".into(), json!(by));
        set.insert("at_us".into(), json!(ctx.now.0));
        set.insert("demoted".into(), json!(reason));
        let mut doc = crate::view::fields_set(kordlet_types::EntityKind::new(MODE_KIND), &scope, set, Vec::new());
        doc.actor = by.clone();
        events.push(NewEvent {
            stream: format!("eval:mode:{scope}"),
            event: Event::Eval(EvalEvent::ModeSet(ModeSet {
                scope: scope.clone(),
                mode: "observe".into(),
                previous,
                custody: custody.clone(),
                by: by.clone(),
                at_us: ctx.now.0,
            })),
            actor: by.clone(),
            cause: Some(reason.clone()),
            corr: None,
        });
        events.push(doc);
        demoted.push(scope);
    }
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Kit(Reply::ModesDemoted { scopes: demoted });
    Ok(d)
}

fn set_mode(
    ctx: &mut Ctx<'_>,
    scope: String,
    mode: String,
    custody: Option<String>,
    by: String,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    if by != "owner" {
        return Err(Rejection::BadRequest(
            "only the owner sets a scope's learning mode".into(),
        ));
    }
    if !MODES.contains(&mode.as_str()) {
        return Err(Rejection::BadRequest(
            "a learning mode is off, observe, shadow or auto".into(),
        ));
    }
    if mode == "shadow" || mode == "auto" {
        match custody.as_deref() {
            Some("isolated") => {}
            Some(other) => {
                return Err(Rejection::BadRequest(format!(
                    "{mode} needs custody isolation; this host is {other}: the cases held back for checking are not \
                     kept apart from agent sessions"
                )));
            }
            None => {
                return Err(Rejection::BadRequest(format!(
                    "{mode} needs custody isolation, and this controller has not checked custody yet"
                )));
            }
        }
    }
    if mode == "auto" {
        match power_evidence(ctx.view, &scope) {
            None => {
                return Err(Rejection::BadRequest(
                    "auto needs a passing power test: no power curve and case volume are stored for this scope yet; \
                     the eval role reports them once it has observed the scope"
                        .into(),
                ));
            }
            Some((points, volume)) if power_at_volume(&points, volume) < POWER_TARGET => {
                return Err(Rejection::BadRequest(format!(
                    "auto needs a passing power test: at {:.0} replay cases per gate window the gate detects a real \
                     improvement {:.0}% of the time, below {:.0}%",
                    volume.max(0.0),
                    100.0 * power_at_volume(&points, volume),
                    100.0 * POWER_TARGET
                )));
            }
            Some(_) => {}
        }
    }
    let previous = learning_mode(ctx.view, &scope);
    if previous == mode {
        return Err(Rejection::Conflict(format!("the scope already is in {mode}")));
    }
    let custody = custody.unwrap_or_else(|| "unchecked".to_string());
    let mut set = Map::new();
    set.insert("scope".into(), json!(scope));
    set.insert("mode".into(), json!(mode));
    set.insert("previous".into(), json!(previous));
    set.insert("custody".into(), json!(custody));
    set.insert("by".into(), json!(by));
    set.insert("at_us".into(), json!(ctx.now.0));
    let mut doc = crate::view::fields_set(
        kordlet_types::EntityKind::new(MODE_KIND),
        &scope,
        set,
        vec!["demoted".to_string()],
    );
    doc.actor = by.clone();
    let journaled = NewEvent {
        stream: format!("eval:mode:{scope}"),
        event: Event::Eval(EvalEvent::ModeSet(ModeSet {
            scope: scope.clone(),
            mode: mode.clone(),
            previous: previous.clone(),
            custody,
            by: by.clone(),
            at_us: ctx.now.0,
        })),
        actor: by,
        cause: None,
        corr: None,
    };
    let mut d = Decision::events(vec![journaled, doc]);
    d.reply = crate::Reply::Kit(Reply::ModeSet { scope, mode, previous });
    Ok(d)
}

fn record_power(
    ctx: &mut Ctx<'_>,
    scope: String,
    points: Vec<(u64, f64)>,
    volume: f64,
    by: String,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    if points.is_empty() || points.len() > POWER_POINTS_MAX {
        return Err(Rejection::BadRequest(format!(
            "a power curve has 1 to {POWER_POINTS_MAX} points"
        )));
    }
    if points.iter().any(|(_, p)| !p.is_finite() || !(0.0..=1.0).contains(p)) {
        return Err(Rejection::BadRequest("a power is between 0 and 1".into()));
    }
    if !volume.is_finite() || volume < 0.0 {
        return Err(Rejection::BadRequest("a volume is a count of cases, 0 or more".into()));
    }
    let reply = |new| {
        crate::Reply::Kit(Reply::PowerRecorded {
            scope: scope.clone(),
            new,
        })
    };
    if power_evidence(ctx.view, &scope).is_some_and(|(p, v)| p == points && v == volume) {
        return Ok(Decision::reply(reply(false)));
    }
    let mut known: Vec<String> = ctx
        .view
        .setting(POWER_SCOPES_SETTING)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let mut events = Vec::new();
    if !known.contains(&scope) {
        if known.len() >= POWER_SCOPES_MAX {
            return Err(Rejection::BadRequest(format!(
                "power reports are kept for at most {POWER_SCOPES_MAX} scopes"
            )));
        }
        known.push(scope.clone());
        let mut list = crate::entities::settings::put(POWER_SCOPES_SETTING, json!(known));
        list.actor = by.clone();
        events.push(list);
    }
    let mut set = Map::new();
    set.insert("scope".into(), json!(scope));
    set.insert("points".into(), json!(points));
    set.insert("volume".into(), json!(volume));
    set.insert("passes".into(), json!(power_at_volume(&points, volume) >= POWER_TARGET));
    set.insert("by".into(), json!(by));
    set.insert("at_us".into(), json!(ctx.now.0));
    let mut event = crate::view::fields_set(kordlet_types::EntityKind::new(POWER_KIND), &scope, set, Vec::new());
    event.actor = by;
    events.push(event);
    let mut d = Decision::events(events);
    d.reply = reply(true);
    Ok(d)
}

fn record_variant(
    ctx: &mut Ctx<'_>,
    scope: String,
    variant: String,
    files: u64,
    bytes: u64,
    by: String,
) -> Result<Decision, Rejection> {
    check_scope(&scope)?;
    if !hash_ok(&variant) {
        return Err(Rejection::BadRequest("a variant is a 64 hex hash".into()));
    }
    let reply = |new| {
        crate::reply::Reply::Kit(Reply::VariantRecorded {
            variant: variant.clone(),
            new,
        })
    };
    if variant_recorded(ctx.view, &variant) {
        return Ok(Decision::reply(reply(false)));
    }
    let mut set = Map::new();
    set.insert("variant".into(), json!(variant));
    set.insert("scope".into(), json!(scope));
    set.insert("files".into(), json!(files));
    set.insert("bytes".into(), json!(bytes));
    set.insert("by".into(), json!(by));
    set.insert("at_us".into(), json!(ctx.now.0));
    let mut event = crate::view::fields_set(kordlet_types::EntityKind::new(VARIANT_KIND), &variant, set, Vec::new());
    event.actor = by;
    let mut decision = Decision::events(vec![event]);
    decision.reply = reply(true);
    Ok(decision)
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
    // Only content the controller admitted for this scope (`kit-put`, recorded by `RecordVariant`) may be promoted:
    // the store would rebuild any tree whose blobs it holds, including one a file of an admitted variant spells out,
    // which never went through admission; and a variant admitted for one scope's layer would not render in another.
    if variant_scope(ctx.view, &candidate).as_deref() != Some(scope.as_str()) {
        return Err(Rejection::Conflict(
            "that variant was not admitted for this scope; put its content first".into(),
        ));
    }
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
            Cmd::RecordVariant {
                scope,
                variant,
                files,
                bytes,
                by,
            } => json!({"op": "record_variant", "scope": scope, "variant": variant, "files": files, "bytes": bytes,
                "by": by}),
            Cmd::SetMode {
                scope,
                mode,
                custody,
                by,
            } => json!({"op": "set_mode", "scope": scope, "mode": mode, "custody": custody, "by": by}),
            Cmd::RecordPower {
                scope,
                points,
                volume,
                by,
            } => json!({"op": "record_power", "scope": scope, "points": points, "volume": volume, "by": by}),
            Cmd::DemoteModes {
                scopes,
                custody,
                reason,
                by,
            } => json!({"op": "demote_modes", "scopes": scopes, "custody": custody, "reason": reason, "by": by}),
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
            "record_variant" => &["op", "scope", "variant", "files", "bytes", "by"],
            "set_mode" => &["op", "scope", "mode", "custody", "by"],
            "record_power" => &["op", "scope", "points", "volume", "by"],
            "demote_modes" => &["op", "scopes", "custody", "reason", "by"],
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
            "record_variant" => Cmd::RecordVariant {
                scope: wire_str(o, "scope")?,
                variant: wire_str(o, "variant")?,
                files: o.get("files").and_then(Value::as_u64).ok_or("files must be a count")?,
                bytes: o.get("bytes").and_then(Value::as_u64).ok_or("bytes must be a count")?,
                by: wire_str(o, "by")?,
            },
            "set_mode" => Cmd::SetMode {
                scope: wire_str(o, "scope")?,
                mode: wire_str(o, "mode")?,
                custody: wire_opt_str(o, "custody")?,
                by: wire_str(o, "by")?,
            },
            "record_power" => Cmd::RecordPower {
                scope: wire_str(o, "scope")?,
                points: o
                    .get("points")
                    .cloned()
                    .and_then(|p| serde_json::from_value(p).ok())
                    .ok_or("points must be a list of [cases, power]")?,
                volume: o
                    .get("volume")
                    .and_then(Value::as_f64)
                    .ok_or("volume must be a number")?,
                by: wire_str(o, "by")?,
            },
            "demote_modes" => Cmd::DemoteModes {
                scopes: o
                    .get("scopes")
                    .cloned()
                    .and_then(|s| serde_json::from_value(s).ok())
                    .ok_or("scopes must be a list of scopes")?,
                custody: wire_str(o, "custody")?,
                reason: wire_str(o, "reason")?,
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
            | Cmd::SetPromotions { scope, .. }
            | Cmd::RecordVariant { scope, .. }
            | Cmd::SetMode { scope, .. }
            | Cmd::RecordPower { scope, .. } => scope,
            Cmd::DemoteModes { scopes, .. } => scopes.first().map_or("", String::as_str),
        }
    }

    /// Sets who issued the command (`by`), for a channel that knows its peer better than the peer's own claim.
    pub fn set_by(&mut self, who: &str) {
        match self {
            Cmd::SetChampion { by, .. }
            | Cmd::StartCanary { by, .. }
            | Cmd::SetCanary { by, .. }
            | Cmd::SetPromotions { by, .. }
            | Cmd::RecordVariant { by, .. }
            | Cmd::SetMode { by, .. }
            | Cmd::RecordPower { by, .. }
            | Cmd::DemoteModes { by, .. } => *by = who.to_string(),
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
            // Only with its content, through the channel's `kit-put`, which stores and validates it first.
            Cmd::RecordVariant { .. } => Err("a variant is recorded only with its content, by kit-put"),
            // What the role measured is the role's to report; which mode a scope runs in is the owner's alone.
            Cmd::RecordPower { .. } => Ok(()),
            Cmd::SetMode { .. } => Err("only the owner sets a scope's learning mode"),
            Cmd::DemoteModes { .. } => Err("only the controller demotes modes, on its own custody check"),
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
            Cmd::SetMode {
                scope: "project:demo".into(),
                mode: "auto".into(),
                custody: Some("isolated".into()),
                by: "owner".into(),
            },
            Cmd::RecordPower {
                scope: "project:demo".into(),
                points: vec![(12, 0.4), (60, 0.85)],
                volume: 62.5,
                by: "eval".into(),
            },
            Cmd::DemoteModes {
                scopes: vec!["project:demo".into(), "global".into()],
                custody: "shared_user".into(),
                reason: "custody isolation was lost".into(),
                by: "controller".into(),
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
        assert_eq!(allowed, vec![true, false, true, true, true, false, false, true, false]);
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

    // The owner's learning mode, by the eval plane's rules: shadow and auto only on an isolated host, auto only with a
    // passing power test the role reported, never the mode the scope is in, and each refusal names what is missing.
    #[test]
    fn the_owner_sets_a_learning_mode_only_where_its_rules_allow() {
        let mut view = MemView::new();
        let scope = "project:demo";
        let set = |mode: &str, custody: Option<&str>, by: &str| Cmd::SetMode {
            scope: scope.into(),
            mode: mode.into(),
            custody: custody.map(str::to_string),
            by: by.into(),
        };
        let power = |points: Vec<(u64, f64)>, volume: f64| Cmd::RecordPower {
            scope: scope.into(),
            points,
            volume,
            by: "eval".into(),
        };
        let refusal = |r: Result<Vec<NewEvent>, Rejection>| match r {
            Err(Rejection::BadRequest(m) | Rejection::Conflict(m)) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(learning_mode(&view, scope), "observe", "observe until set");
        assert!(refusal(submit(&mut view, set("shadow", Some("isolated"), "eval"), 1)).contains("only the owner"));
        assert!(refusal(submit(&mut view, set("fast", Some("isolated"), "owner"), 1)).contains("off, observe"));
        assert!(
            submit(
                &mut view,
                Cmd::SetMode {
                    scope: "nowhere".into(),
                    mode: "off".into(),
                    custody: None,
                    by: "owner".into(),
                },
                1
            )
            .is_err()
        );
        assert!(refusal(submit(&mut view, set("shadow", None, "owner"), 1)).contains("has not checked custody"));
        assert!(refusal(submit(&mut view, set("auto", Some("shared_user"), "owner"), 1)).contains("shared_user"));

        let events = submit(&mut view, set("shadow", Some("isolated"), "owner"), 2).unwrap();
        assert_eq!(events[0].event.kind(), "eval.mode_set");
        assert_eq!(events[0].stream, format!("eval:mode:{scope}"));
        assert_eq!(events[0].actor, "owner");
        let Event::Eval(EvalEvent::ModeSet(m)) = &events[0].event else {
            panic!("{events:?}")
        };
        assert_eq!(
            (m.mode.as_str(), m.previous.as_str(), m.custody.as_str(), m.at_us),
            ("shadow", "observe", "isolated", 2)
        );
        assert_eq!(learning_mode(&view, scope), "shadow");
        assert!(
            refusal(submit(&mut view, set("shadow", Some("isolated"), "owner"), 3)).contains("already is in shadow")
        );

        assert!(refusal(submit(&mut view, set("auto", Some("isolated"), "owner"), 3)).contains("no power curve"));
        assert_eq!(
            submit(&mut view, power(vec![(12, 0.3), (60, 0.5)], 62.4), 4)
                .unwrap()
                .len(),
            2,
            "the report and the bounded list of scopes with one"
        );
        let why = refusal(submit(&mut view, set("auto", Some("isolated"), "owner"), 5));
        assert!(
            why.contains("at 62 replay cases") && why.contains("50%") && why.contains("below 80%"),
            "{why}"
        );
        assert_eq!(
            submit(&mut view, power(vec![(12, 0.3), (60, 0.85)], 62.4), 6)
                .unwrap()
                .len(),
            1
        );
        assert!(
            submit(&mut view, power(vec![(12, 0.3), (60, 0.85)], 62.4), 7)
                .unwrap()
                .is_empty(),
            "the same evidence again changes nothing"
        );
        submit(&mut view, set("auto", Some("isolated"), "owner"), 8).unwrap();
        assert_eq!(learning_mode(&view, scope), "auto");
        // Turning learning down needs nothing.
        submit(&mut view, set("off", None, "owner"), 9).unwrap();
        assert_eq!(learning_mode(&view, scope), "off");

        for bad in [
            power(Vec::new(), 1.0),
            power(vec![(12, 1.5)], 1.0),
            power(vec![(12, 0.5)], -1.0),
            power(vec![(12, f64::NAN)], 1.0),
            power((0..=POWER_POINTS_MAX as u64).map(|n| (n, 0.5)).collect(), 1.0),
        ] {
            assert!(submit(&mut view, bad, 10).is_err());
        }
        assert_eq!(power_at_volume(&[(12, 0.3), (60, 0.85)], 59.9), 0.3);
        assert_eq!(power_at_volume(&[(12, 0.3), (60, 0.85)], 11.0), 0.0);
    }

    // Losing custody isolation sends every scope in shadow or auto back to observe, journaled with the reason; it
    // stays there when isolation returns, until the owner sets the mode again, which clears the reason.
    #[test]
    fn a_lost_custody_demotes_shadow_and_auto_until_the_owner_sets_them_again() {
        let mut view = MemView::new();
        let set = |scope: &str, mode: &str| Cmd::SetMode {
            scope: scope.into(),
            mode: mode.into(),
            custody: Some("isolated".into()),
            by: "owner".into(),
        };
        submit(&mut view, set("project:demo", "shadow"), 1).unwrap();
        submit(&mut view, set("global", "off"), 1).unwrap();
        let demote = |custody: &str| Cmd::DemoteModes {
            scopes: vec!["project:demo".into(), "global".into(), "project:other".into()],
            custody: custody.into(),
            reason: "custody isolation was lost: the custody store is readable by agents".into(),
            by: "controller".into(),
        };
        assert!(
            submit(&mut view, demote("isolated"), 2).is_err(),
            "only on a lost isolation"
        );
        let events = submit(&mut view, demote("shared_user"), 3).unwrap();
        assert_eq!(events.len(), 2, "one scope was in shadow: {events:?}");
        let Event::Eval(EvalEvent::ModeSet(m)) = &events[0].event else {
            panic!("{events:?}")
        };
        assert_eq!(
            (
                m.scope.as_str(),
                m.mode.as_str(),
                m.previous.as_str(),
                m.custody.as_str()
            ),
            ("project:demo", "observe", "shadow", "shared_user")
        );
        assert!(
            events[0]
                .cause
                .as_deref()
                .unwrap()
                .starts_with("custody isolation was lost")
        );
        assert_eq!(learning_mode(&view, "project:demo"), "observe");
        assert_eq!(learning_mode(&view, "global"), "off", "off is left alone");
        let doc = view
            .entity(kordlet_types::EntityKind::new(MODE_KIND), "project:demo")
            .unwrap();
        assert!(doc["demoted"].as_str().is_some());
        assert!(
            submit(&mut view, demote("shared_user"), 4).unwrap().is_empty(),
            "nothing left to demote"
        );
        // Isolation back: nothing returns by itself; the owner's setting clears the reason.
        submit(&mut view, set("project:demo", "shadow"), 5).unwrap();
        let doc = view
            .entity(kordlet_types::EntityKind::new(MODE_KIND), "project:demo")
            .unwrap();
        assert!(doc.get("demoted").is_none(), "{doc}");
    }

    // Power reports are kept for a bounded number of scopes.
    #[test]
    fn power_reports_are_kept_for_a_bounded_number_of_scopes() {
        let mut view = MemView::new();
        let report = |scope: String| Cmd::RecordPower {
            scope,
            points: vec![(12, 0.5)],
            volume: 3.0,
            by: "eval".into(),
        };
        for n in 0..POWER_SCOPES_MAX {
            submit(&mut view, report(format!("project:p{n}")), 1).unwrap();
        }
        let refused = submit(&mut view, report("project:one-more".into()), 2);
        assert!(
            matches!(refused, Err(Rejection::BadRequest(ref m)) if m.contains("at most")),
            "{refused:?}"
        );
        assert!(
            submit(&mut view, report("project:p0".into()), 3).is_ok(),
            "a known scope reports again"
        );
    }

    // A variant whose content the controller stored is recorded once, under the actor that stored it; recording it
    // again writes nothing; a bad hash or scope is refused; the eval plane cannot record one without its content.
    #[test]
    fn a_stored_variant_is_recorded_once_by_its_actor() {
        let mut view = MemView::new();
        let variant = "a".repeat(64);
        let record = |scope: &str, variant: &str| Cmd::RecordVariant {
            scope: scope.into(),
            variant: variant.into(),
            files: 2,
            bytes: 120,
            by: "eval".into(),
        };
        assert!(!variant_recorded(&view, &variant));
        let events = submit(&mut view, record("project:demo", &variant), 5).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor, "eval");
        assert_eq!(events[0].stream, format!("{VARIANT_KIND}:{variant}"));
        assert!(variant_recorded(&view, &variant));
        let doc = view
            .entity(kordlet_types::EntityKind::new(VARIANT_KIND), &variant)
            .unwrap();
        assert_eq!(
            (doc["scope"].as_str(), doc["files"].as_u64(), doc["at_us"].as_i64()),
            (Some("project:demo"), Some(2), Some(5))
        );
        assert!(
            submit(&mut view, record("project:demo", &variant), 6)
                .unwrap()
                .is_empty(),
            "idempotent"
        );
        assert!(submit(&mut view, record("project:demo", "not-a-hash"), 7).is_err());
        assert!(submit(&mut view, record("nowhere", &"b".repeat(64)), 7).is_err());
        assert!(record("project:demo", &variant).eval_may_issue().is_err());
        assert_eq!(
            Cmd::from_json(&record("project:demo", &variant).to_json()).unwrap(),
            record("project:demo", &variant)
        );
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

    fn admit(view: &mut MemView, scope: &str, variant: &str, now: i64) {
        submit(
            view,
            Cmd::RecordVariant {
                scope: scope.into(),
                variant: variant.into(),
                files: 1,
                bytes: 10,
                by: "eval".into(),
            },
            now,
        )
        .expect("recorded");
    }

    fn start(view: &mut MemView, candidate: &str, now: i64) -> Result<Vec<NewEvent>, Rejection> {
        if variant_scope(view, candidate).is_none() && hash_ok(candidate) {
            admit(view, S, candidate, now);
        }
        start_unadmitted(view, candidate, now)
    }

    fn start_unadmitted(view: &mut MemView, candidate: &str, now: i64) -> Result<Vec<NewEvent>, Rejection> {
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

    // Only a variant the controller admitted for this very scope may be promoted: one never put, or put for
    // another scope (another layer), is refused before anything moves.
    #[test]
    fn a_canary_starts_only_from_content_admitted_for_its_scope() {
        let mut view = MemView::default();
        let v = "c".repeat(64);
        let refused = start_unadmitted(&mut view, &v, 1).unwrap_err();
        assert!(
            matches!(refused, Rejection::Conflict(ref m) if m.contains("not admitted")),
            "{refused:?}"
        );
        admit(&mut view, "project:other", &v, 2);
        let refused = start_unadmitted(&mut view, &v, 3).unwrap_err();
        assert!(
            matches!(refused, Rejection::Conflict(ref m) if m.contains("not admitted")),
            "{refused:?}"
        );
        assert_eq!(champion(&view, S), None, "nothing moved");
        let w = "d".repeat(64);
        admit(&mut view, S, &w, 4);
        start_unadmitted(&mut view, &w, 5).expect("admitted for this scope");
        assert_eq!(champion(&view, S), Some(w));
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
        fn data(&self, path: &str) -> Option<&str> {
            (path == crate::pipeline::RUBRIC_PATH).then_some("the builtin rubric")
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
        fn data_layered(&self, layers: &Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
            let from: Vec<String> = layers.iter().map(|(n, v)| format!("L{n}:{}", &v[..4])).collect();
            let text = match path {
                crate::pipeline::STANDARDS_PATH => {
                    format!(
                        "[destination_update]\naddition = \" integrate from {}\"\n",
                        from.join(",")
                    )
                }
                _ => format!("{path} from {}", from.join(",")),
            };
            Some(std::borrow::Cow::Owned(text))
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
    /// `run-0` (if any) was created at `earlier`. The step's prompt is marked as rendered by codex's kit, as the
    /// render path marks it when layers rendered it (with none, the marker names layers that are not there).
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
            "prompt": "plan", "limits": {"timeout_s": 1800}, "kit_executor": "codex"}),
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

    /// Every prompt key, with empty variables.
    fn every_prompt() -> Vec<PromptVars> {
        use crate::prompts::*;
        vec![
            PromptVars::PlanBrief(PlanBriefVars::default()),
            PromptVars::ImplementTask(ImplementTaskVars::default()),
            PromptVars::RepairPrefix(RepairPrefixVars::default()),
            PromptVars::ReviewBrief(ReviewBriefVars::default()),
            PromptVars::EvidenceAnswer(EvidenceAnswerVars::default()),
            PromptVars::BrainstormRound(BrainstormRoundVars::default()),
            PromptVars::CombineParallel(CombineParallelVars::default()),
            PromptVars::DestinationUpdate(DestinationUpdateVars::default()),
            PromptVars::CiRepair(CiRepairVars::default()),
        ]
    }

    fn with_ctx<T>(w: &mut World, prompts: &dyn Prompts, f: impl FnOnce(&Ctx<'_>) -> T) -> T {
        let ctx = Ctx {
            view: &w.view,
            now: w.now,
            config: &w.config,
            flags: &w.flags,
            prompts,
            entropy: &mut w.entropy,
        };
        f(&ctx)
    }

    /// The world of [`world`] with its queued step at `stage`, in a workspace conversation when `workspace`.
    fn staged(card: Option<&str>, stage: &str, workspace: bool) -> World {
        let mut w = world(card, T0 - 10 * MIN, None);
        let mut step = w.view.step("job-1").unwrap().to_v1();
        step["stage"] = json!(stage);
        if stage == "answer" {
            // An evidence answer is routed by policy at once; an agent answer waits on the router.
            step["evidence_only"] = json!(true);
        }
        step["created_at"] = json!(crate::lease::v1_now(w.now));
        w.put_step(step);
        if workspace {
            let mut run = w.view.run("run-1").unwrap().to_v1();
            run["kind"] = json!("workspace");
            w.put_run(run);
        }
        w
    }

    // The paths this follow-up moved onto the card's kit (a brainstorm round, an answer, a workspace answer, the text
    // of a CI repair or a destination update, the review rubric) are byte-identical without a champion: the overlay
    // is never asked, and every claim is exactly the plain kit's (an implement or a review claim waits on the
    // router; the earlier test and `step_kit` cover those stages).
    #[test]
    fn without_a_champion_every_prompt_data_file_and_claim_is_exactly_the_plain_kits() {
        for (card, stage, workspace) in [
            (Some(slice_card(true)), "brainstorm", false),
            (Some(slice_card(false)), "answer", false),
            (None, "answer", true),
        ] {
            let build = || {
                let mut w = staged(card.as_deref(), stage, workspace);
                w.view
                    .apply_events(&[moved_in("project:other", &"a".repeat(64), T0 - 120 * MIN)]);
                w
            };
            let (mut plain, mut layered) = (build(), build());
            let a = claim(&mut plain, &NoKit);
            let b = claim(&mut layered, &Overlay);
            assert!(a == b, "{stage}: {a:?} != {b:?}");
            let granted = job(&b);
            assert!(granted.get("kit_hash").is_none() && granted.get("kit_layers").is_none());
            assert_eq!(
                serde_json::to_string(&job(&a)).unwrap(),
                serde_json::to_string(&granted).unwrap()
            );
            let run = layered.view.run("run-1").unwrap().to_v1();
            let run = run.as_object().unwrap();
            for vars in every_prompt() {
                let ours = with_ctx(&mut layered, &Overlay, |c| {
                    crate::prompts::render_step(c, run, "codex", &vars)
                });
                assert_eq!(ours, NoKit.render(vars.key(), &vars), "{stage} {:?}", vars.key());
            }
            with_ctx(&mut layered, &Overlay, |c| {
                for path in [crate::pipeline::RUBRIC_PATH, crate::pipeline::STANDARDS_PATH] {
                    assert_eq!(
                        crate::prompts::step_data(c, run, "codex", path).as_deref(),
                        Overlay.data(path)
                    );
                }
                let mut update = run.clone();
                update.insert("recovery_kind".into(), json!("destination_update"));
                for r in [run, &update] {
                    assert_eq!(
                        crate::pipeline::review_brief_on_kit(c, r, "codex"),
                        crate::pipeline::review_brief(c.view, r)
                    );
                }
            });
        }
    }

    // With a champion, a brainstorm round, an answer (a workspace one too) and a review read the card's kit, and the
    // attempt records it (an implement or a review claim waits on the router; `step_kit` covers those stages).
    #[test]
    fn with_a_champion_the_new_paths_render_and_read_from_the_cards_kit_and_record_it() {
        let a = "a".repeat(64);
        let card = slice_card(true);
        for (stage, workspace) in [
            ("brainstorm", false),
            ("answer", false),
            ("answer", true),
            ("plan", false),
        ] {
            let mut w = staged(Some(&card), stage, workspace);
            w.view.apply_events(&[moved(&a, T0 - 120 * MIN)]);
            let run = w.view.run("run-1").unwrap().to_v1();
            let run = run.as_object().unwrap().clone();
            for vars in every_prompt() {
                let ours = with_ctx(&mut w, &Overlay, |c| {
                    crate::prompts::render_step(c, &run, "codex", &vars)
                });
                assert_eq!(ours.text, format!("{} from L3:aaaa", vars.key().name()));
            }
            with_ctx(&mut w, &Overlay, |c| {
                let plain = crate::pipeline::review_brief(c.view, &run);
                let brief = crate::pipeline::review_brief_on_kit(c, &run, "codex");
                assert_eq!(brief.standard, "review/rubric.md from L3:aaaa");
                assert_eq!(brief.destination_update, "", "no destination update, no addition");
                assert_eq!((brief.repair_rounds, brief.idea), (plain.repair_rounds, plain.idea));
                let mut update = run.clone();
                update.insert("recovery_kind".into(), json!("destination_update"));
                assert_eq!(
                    crate::pipeline::review_brief_on_kit(c, &update, "codex").destination_update,
                    " integrate from L3:aaaa"
                );
            });
            let granted = job(&claim(&mut w, &Overlay));
            assert_eq!(granted["kit_layers"], json!(["L0", format!("L3:{a}")]), "{stage}");
            let step = w.view.step("job-1").unwrap().to_v1();
            assert_eq!(step["kit_hash"], granted["kit_hash"]);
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
        assert_eq!(step_layers(&w.view, run, "codex", TsUs(T0)), vec![(3, "a".repeat(64))]);
        // Every stage whose prompt is rendered from the card's kit records it, a brainstorm round and an answer
        // included; a stage that renders no prompt records none.
        use crate::prompts::step_kit;
        let step = |stage: &str| {
            json!({"stage": stage, "created_at": iso(T0), "kit_executor": "codex"})
                .as_object()
                .cloned()
                .unwrap()
        };
        for stage in ["plan", "implement", "review", "brainstorm", "answer"] {
            assert!(
                step_kit(&w.view, &Overlay, run, &step(stage), "codex").is_some(),
                "{stage}"
            );
        }
        for stage in ["test", "merge", "deploy", ""] {
            assert!(
                step_kit(&w.view, &Overlay, run, &step(stage), "codex").is_none(),
                "{stage}"
            );
        }
        let mut bad = run.clone();
        bad.insert("created_at".into(), json!("yesterday"));
        assert!(step_layers(&w.view, &bad, "codex", TsUs(T0)).is_empty());
    }

    // An answer in a project's workspace conversation has no card: it runs on the project's kit as of the step's
    // creation, never on a canary candidate, and the conversation's own age does not freeze it.
    #[test]
    fn a_workspace_answer_runs_on_the_projects_kit_as_of_the_step_and_its_attempt_records_it() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let promoted = T0 - 30 * MIN;
        let mut w = world(None, T0 - 600 * MIN, None);
        let mut run = w.view.run("run-1").unwrap().to_v1();
        run["kind"] = json!("workspace");
        w.put_run(run.clone());
        let run = run.as_object().unwrap();
        w.view.apply_events(&[moved(&a, T0 - 120 * MIN)]);
        // Created long before the champion moved in, a card would be on the builtin kit; the workspace is not.
        assert_eq!(step_layers(&w.view, run, "codex", TsUs(T0)), vec![(3, a.clone())]);
        assert!(step_layers(&w.view, run, "codex", TsUs(T0 - 121 * MIN)).is_empty());
        // During a canary of b the workspace stays on the baseline; once it graduates it follows the champion.
        w.view
            .apply_events(&[moved(&b, promoted), canary(&b, &a, "canary", promoted)]);
        assert_eq!(step_layers(&w.view, run, "codex", TsUs(T0)), vec![(3, a.clone())]);
        w.view.apply_events(&[canary(&b, &a, "probation", T0 - 5 * MIN)]);
        assert_eq!(step_layers(&w.view, run, "codex", TsUs(T0)), vec![(3, b.clone())]);
        assert_eq!(
            step_layers(&w.view, run, "codex", TsUs(T0 - 10 * MIN)),
            vec![(3, a.clone())]
        );
        // The claim records the kit as of the step's creation, which is when its prompt was rendered.
        use crate::prompts::step_kit;
        let step = |at: i64| {
            json!({"stage": "answer", "created_at": iso(at), "kit_executor": "codex"})
                .as_object()
                .cloned()
                .unwrap()
        };
        assert_eq!(
            step_kit(&w.view, &Overlay, run, &step(T0 - 10 * MIN), "codex").map(|k| k.layers),
            Some(vec!["L0".to_string(), format!("L3:{a}")])
        );
        assert_eq!(
            step_kit(&w.view, &Overlay, run, &step(T0), "codex").map(|k| k.layers),
            Some(vec!["L0".to_string(), format!("L3:{b}")])
        );
    }

    // A CI repair or a destination update continues the card whose work it carries on: the text its parent rendered
    // and its own attempts are on that card's kit. A snapshot follow-up is new work, its own card.
    #[test]
    fn an_integration_continues_its_source_card_and_a_snapshot_follow_up_is_its_own_card() {
        let card = slice_card(true);
        let mut w = world(Some(&card), T0 - 60 * MIN, None);
        let child = |id: &str, source: &str, seed: &str, created: i64| {
            json!({"id": id, "project": "demo", "status": "planning", "cycle": 0, "created_at": iso(created),
                "summary": "s", "card_id": format!("card-{id}"),
                "continuation": {"source_run_id": source, "seed_mode": seed}})
        };
        w.put_run(child("run-2", "run-1", "integration", T0 - 5 * MIN));
        w.put_run(child("run-3", "run-2", "integration", T0 - 2 * MIN));
        w.put_run(child("run-4", "run-1", "snapshot", T0 - MIN));
        w.put_run(child("run-5", "run-5", "integration", T0 - MIN));
        let of = |w: &World, id: &str| card_of_run(&w.view, w.view.run(id).unwrap().to_v1().as_object().unwrap());
        let root = Some((card.clone(), TsUs(T0 - 60 * MIN)));
        assert_eq!(of(&w, "run-1"), root);
        assert_eq!(of(&w, "run-2"), root, "a CI repair continues the card");
        assert_eq!(of(&w, "run-3"), root, "a repair of a repair too");
        assert_eq!(of(&w, "run-4"), Some(("card-run-4".to_string(), TsUs(T0 - MIN))));
        assert_eq!(
            of(&w, "run-5"),
            Some(("card-run-5".to_string(), TsUs(T0 - MIN))),
            "a loop ends"
        );
        // Never into a workspace conversation: a follow-up of one is its own card.
        let mut ws = w.view.run("run-1").unwrap().to_v1();
        ws["kind"] = json!("workspace");
        w.put_run(ws);
        assert_eq!(of(&w, "run-2"), Some(("card-run-2".to_string(), TsUs(T0 - 5 * MIN))));
        // Never into another project's run: an integration names its source, and only a source in its own project
        // lends its card.
        let mut stranger = child("run-6", "run-3", "integration", T0 - MIN);
        stranger["project"] = json!("other");
        w.put_run(stranger);
        assert_eq!(of(&w, "run-6"), Some(("card-run-6".to_string(), TsUs(T0 - MIN))));
    }

    // Only a step whose prompt the card's kit rendered records a kit: a step of a kit stage queued with fixed text
    // (an imported-session discussion, an answer about an approved task group, a follow-up's planner) carries no
    // marker, and an empty marker counts as none.
    #[test]
    fn only_a_step_the_kit_rendered_records_a_kit_and_an_empty_marker_is_none() {
        use crate::prompts::{KIT_EXECUTOR, step_kit};
        let mut w = world(Some(&slice_card(true)), T0 - 10 * MIN, None);
        w.view.apply_events(&[moved(&"a".repeat(64), T0 - 120 * MIN)]);
        let run = w.view.run("run-1").unwrap().to_v1();
        let run = run.as_object().unwrap();
        let step = |marker: Option<&str>| {
            let mut s = json!({"stage": "answer", "created_at": iso(T0)});
            if let Some(m) = marker {
                s[KIT_EXECUTOR] = json!(m);
            }
            s.as_object().cloned().unwrap()
        };
        assert!(step_kit(&w.view, &Overlay, run, &step(Some("codex")), "codex").is_some());
        assert!(
            step_kit(&w.view, &Overlay, run, &step(None), "codex").is_none(),
            "fixed text"
        );
        assert!(
            step_kit(&w.view, &Overlay, run, &step(Some("")), "codex").is_none(),
            "empty"
        );
        // The plain claim of a fixed-text step: nothing recorded although its card has a champion.
        let mut unmarked = w.view.step("job-1").unwrap().to_v1();
        unmarked.as_object_mut().unwrap().remove(KIT_EXECUTOR);
        w.put_step(unmarked);
        let granted = job(&claim(&mut w, &Overlay));
        assert!(granted.get("kit_hash").is_none() && granted.get("kit_layers").is_none());
        // The render path marks only what layers rendered, never with an empty executor; the queue stores exactly
        // that marker and nothing for none.
        let marked = |w: &mut World, executor: &str| {
            let vars = PromptVars::ImplementTask(ImplementTaskVars::default());
            with_ctx(w, &Overlay, |c| {
                crate::prompts::render_step_marked(c, run, executor, &vars).1
            })
        };
        assert_eq!(marked(&mut w, "codex"), Some("codex".to_string()));
        assert_eq!(marked(&mut w, ""), None);
        let mut plain = world(Some(&slice_card(true)), T0 - 10 * MIN, None);
        assert_eq!(marked(&mut plain, "codex"), None, "no champion, no marker");
        for (given, stored) in [(None, None), (Some(""), None), (Some("claude"), Some("claude"))] {
            let mut doc = serde_json::Map::new();
            crate::prompts::mark(&mut doc, given.map(str::to_string));
            assert_eq!(doc.get(KIT_EXECUTOR).and_then(Value::as_str), stored);
        }
    }

    // A variant's review texts replace v1's only when they say something: an empty or blank rubric or addition keeps
    // the builtin text, so a kit cannot drop the blocking standard.
    #[test]
    fn a_blank_variant_rubric_or_addition_keeps_the_builtin_review_text() {
        struct Blank;
        impl Prompts for Blank {
            fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
                NoKit.render(key, vars)
            }
            fn data(&self, _: &str) -> Option<&str> {
                None
            }
            fn data_paths(&self, _: &str) -> Vec<&str> {
                Vec::new()
            }
            fn data_layered(&self, _: &Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
                Some(std::borrow::Cow::Borrowed(match path {
                    crate::pipeline::STANDARDS_PATH => "[destination_update]\naddition = \"  \"\n",
                    _ => " \n\t",
                }))
            }
        }
        let mut w = world(Some(&slice_card(true)), T0 - 10 * MIN, None);
        w.view.apply_events(&[moved(&"a".repeat(64), T0 - 120 * MIN)]);
        let mut run = w.view.run("run-1").unwrap().to_v1();
        run["recovery_kind"] = json!("destination_update");
        let run = run.as_object().unwrap().clone();
        with_ctx(&mut w, &Blank, |c| {
            let brief = crate::pipeline::review_brief_on_kit(c, &run, "codex");
            assert_eq!(brief.standard, crate::pipeline::REVIEW_STANDARD);
            assert_eq!(brief.destination_update, crate::pipeline::DESTINATION_UPDATE_STANDARD);
            assert_eq!(brief, crate::pipeline::review_brief(c.view, &run));
        });
    }
}
