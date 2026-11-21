//! Recovery ladders as data (`ARCHITECTURE.md` 4.8). Flag `RecoveryLadders`.
//!
//! For each failure code the policy holds an ordered ladder of remedies with a budget class: code-specific ladders
//! first, then one default per failure class, so every code in `kordlet_types::failure::CODES` has one. The table is
//! the card's kit's [`KIT_FILE`] when a champion layer resolves for it and the file passes [`parse_variant`]
//! ([`apply_on`]), else `kits/builtin/recovery.toml`, compiled in ([`apply`]); either way its budgets are clamped by
//! the frozen ceilings here, when parsed and again when applied. A ladder ends in
//! success (a remedy that works), a wait (`park_until`), or one of the six owner stops (`owner_item:<class>`); a ladder
//! that ends in an owner decision names the default taken after a bounded wait.
//!
//! [`step`] walks a ladder from the first remedy not yet used for the failure's lineage and maps it to the v1 recovery
//! action the wrapper already performs. A wait takes a rung but consumes no budget. [`renew`] is the one policy
//! renewal of a budget while progress is being made.
//!
//! A kit never makes recovery longer or less bounded than the builtin. A variant's table is the builtin's with the
//! variant's entries laid over it (budgets by class, ladders by code, class defaults by class), and every ladder it
//! changes ([`admissible`]) keeps the builtin's budget class for that code, uses a wait remedy only where the builtin
//! ladder for that code already waits, and ends in a wait or a stop when its budget is zero. Every ladder applied, the
//! builtin's included, follows the same rules: a limit of zero is zero attempts (so a `none` ladder holds only waits
//! and stops), the decision keeps v1's budget label so v1's own totals (infrastructure 8, code repairs, replans)
//! still count it, a spent budget takes the ladder's wait when it has one (a recoverable failure parks instead of
//! stopping for the owner) and is a stop otherwise, and a replan counts as one against the replan ceiling whatever
//! ladder produced it. Every ladder therefore ends in success, a wait or a stop, inside v1's totals. Quota and
//! capacity ladders ([`unbudgeted`]) spend none of v1's totals: their own limit and their wait bound them. A
//! `park_until` wait has a deadline (a quota failure's reported reset when it is in the future, else a bounded
//! backoff; at least a minute, never past the elapsed limit) after which the step is retried, as an applied attempt
//! within the ladder's limit; the limit counts the fingerprint's attempts across every code's ladder, and once it is
//! spent the ladder only parks, with the longest backoff ([`apply_with`]).
//!
//! This file is a frozen safety surface (`frozen.d/`): the ceilings and the stop rule live here.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use kordlet_types::FailureClass;
use kordlet_types::events::wait::StopClass;
use serde::Deserialize;

use super::decide::RecoveryAction;

/// The kit data file that holds the ladder table.
pub const KIT_FILE: &str = "recovery.toml";

/// The frozen ceilings of each budget class; a kit tunes below them, never above.
pub const CEILINGS: [(&str, i64); 8] = [
    ("infrastructure", 8),
    ("code", 10),
    ("replan", 1),
    ("integrity", 2),
    ("unclassified", 2),
    ("integrations", 4),
    ("quick", 12),
    ("none", 0),
];

/// One remedy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Remedy {
    NudgeSession,
    InterruptResume,
    ResumeOtherAccount,
    OtherProvider,
    ExcludeRoute,
    OtherNode,
    Compact,
    NewSessionFromCheckpoint,
    RepairTurn,
    EscalateRole,
    IntegrateTurn,
    LandingIteration,
    Reconcile,
    EvictDisk,
    ParkUntil,
    OwnerItem(StopClass),
}

impl Remedy {
    /// Parses the table's name.
    pub fn parse(text: &str) -> Option<Remedy> {
        if let Some(class) = text.strip_prefix("owner_item:") {
            return StopClass::ALL
                .into_iter()
                .find(|c| c.as_str() == class)
                .map(Remedy::OwnerItem);
        }
        Some(match text {
            "nudge_session" => Remedy::NudgeSession,
            "interrupt_resume" => Remedy::InterruptResume,
            "resume_other_account" => Remedy::ResumeOtherAccount,
            "other_provider" => Remedy::OtherProvider,
            "exclude_route" => Remedy::ExcludeRoute,
            "other_node" => Remedy::OtherNode,
            "compact" => Remedy::Compact,
            "new_session_from_checkpoint" => Remedy::NewSessionFromCheckpoint,
            "repair_turn" => Remedy::RepairTurn,
            "escalate_role" => Remedy::EscalateRole,
            "integrate_turn" => Remedy::IntegrateTurn,
            "landing_iteration" => Remedy::LandingIteration,
            "reconcile" => Remedy::Reconcile,
            "evict_disk" => Remedy::EvictDisk,
            "park_until" => Remedy::ParkUntil,
            _ => return None,
        })
    }

    /// The table's name of a remedy ([`Remedy::parse`] reads it back).
    pub fn name(self) -> String {
        match self {
            Remedy::OwnerItem(class) => return format!("owner_item:{}", class.as_str()),
            Remedy::NudgeSession => "nudge_session",
            Remedy::InterruptResume => "interrupt_resume",
            Remedy::ResumeOtherAccount => "resume_other_account",
            Remedy::OtherProvider => "other_provider",
            Remedy::ExcludeRoute => "exclude_route",
            Remedy::OtherNode => "other_node",
            Remedy::Compact => "compact",
            Remedy::NewSessionFromCheckpoint => "new_session_from_checkpoint",
            Remedy::RepairTurn => "repair_turn",
            Remedy::EscalateRole => "escalate_role",
            Remedy::IntegrateTurn => "integrate_turn",
            Remedy::LandingIteration => "landing_iteration",
            Remedy::Reconcile => "reconcile",
            Remedy::EvictDisk => "evict_disk",
            Remedy::ParkUntil => "park_until",
        }
        .to_string()
    }

    /// What the remedy does, in the owner's words: the label of a stop's default button.
    pub fn label(self) -> &'static str {
        match self {
            Remedy::NudgeSession | Remedy::InterruptResume => "Resume the session",
            Remedy::ResumeOtherAccount => "Resume on another account",
            Remedy::OtherProvider => "Try another provider",
            Remedy::ExcludeRoute | Remedy::OtherNode => "Move to another machine",
            Remedy::Compact => "Compact the session and continue",
            Remedy::NewSessionFromCheckpoint => "Retry from the last checkpoint",
            Remedy::RepairTurn => "Start a repair turn",
            Remedy::EscalateRole => "Plan the step again",
            Remedy::IntegrateTurn => "Start an integration turn",
            Remedy::LandingIteration => "Run the landing step again",
            Remedy::Reconcile => "Check the outcome again",
            Remedy::EvictDisk => "Free disk space",
            Remedy::ParkUntil => "Wait and retry",
            Remedy::OwnerItem(_) => "Ask the owner",
        }
    }

    /// The v1 recovery action that performs this remedy today.
    pub fn action(self) -> RecoveryAction {
        match self {
            Remedy::NudgeSession | Remedy::InterruptResume | Remedy::Compact | Remedy::NewSessionFromCheckpoint => {
                RecoveryAction::Retry
            }
            Remedy::ResumeOtherAccount | Remedy::OtherProvider | Remedy::ExcludeRoute | Remedy::OtherNode => {
                RecoveryAction::Failover
            }
            Remedy::RepairTurn | Remedy::IntegrateTurn | Remedy::LandingIteration => RecoveryAction::Repair,
            Remedy::EscalateRole => RecoveryAction::Replan,
            Remedy::Reconcile | Remedy::EvictDisk | Remedy::ParkUntil => RecoveryAction::Wait,
            Remedy::OwnerItem(_) => RecoveryAction::Stop,
        }
    }
}

/// One ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ladder {
    pub remedies: Vec<Remedy>,
    pub budget: String,
    /// The limit of its budget class, clamped by the ceiling.
    pub limit: i64,
    /// For a ladder that ends in an owner decision: the default taken after `default_after_s`.
    pub default: Option<(Remedy, i64)>,
}

#[derive(Debug, Deserialize)]
struct RawLadder {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    class: Option<String>,
    remedies: Vec<String>,
    budget: String,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    default_after_s: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawTable {
    budgets: BTreeMap<String, i64>,
    #[serde(default)]
    ladder: Vec<RawLadder>,
    #[serde(default)]
    class: Vec<RawLadder>,
}

/// The parsed table: ladders by code (`class.code`) and by class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub by_code: BTreeMap<String, Ladder>,
    pub by_class: BTreeMap<String, Ladder>,
}

/// A kit variant's ladder table, as written: every part may be left out.
#[derive(Debug, Deserialize)]
struct RawOverlay {
    #[serde(default)]
    budgets: BTreeMap<String, i64>,
    #[serde(default)]
    ladder: Vec<RawLadder>,
    #[serde(default)]
    class: Vec<RawLadder>,
}

const BUILTIN_TEXT: &str = include_str!("../../../../kits/builtin/recovery.toml");

fn ceiling(budget: &str) -> Option<i64> {
    CEILINGS.iter().find(|(name, _)| *name == budget).map(|(_, c)| *c)
}

fn ladder(raw: &RawLadder, budgets: &BTreeMap<String, i64>) -> Result<Ladder, String> {
    let remedies = raw
        .remedies
        .iter()
        .map(|r| Remedy::parse(r).ok_or_else(|| format!("unknown remedy {r:?}")))
        .collect::<Result<Vec<_>, _>>()?;
    if remedies.is_empty() {
        return Err("a ladder has no remedy".into());
    }
    let cap = ceiling(&raw.budget).ok_or_else(|| format!("unknown budget class {:?}", raw.budget))?;
    let limit = budgets.get(&raw.budget).copied().unwrap_or(cap).clamp(0, cap);
    let ends_in_decision = remedies.last() == Some(&Remedy::OwnerItem(StopClass::Decision));
    let default = match (&raw.default, raw.default_after_s) {
        (Some(d), Some(after)) if after > 0 => {
            Some((Remedy::parse(d).ok_or_else(|| format!("unknown default {d:?}"))?, after))
        }
        (None, None) => None,
        _ => return Err("a default needs both a remedy and default_after_s".into()),
    };
    if ends_in_decision && default.is_none() {
        return Err("a ladder that ends in an owner decision must name its default".into());
    }
    Ok(Ladder {
        remedies,
        budget: raw.budget.clone(),
        limit,
        default,
    })
}

/// Parses a ladder table.
pub fn parse(text: &str) -> Result<Table, String> {
    let raw: RawTable = toml::from_str(text).map_err(|e| e.to_string())?;
    table_of(&raw)
}

fn table_of(raw: &RawTable) -> Result<Table, String> {
    let mut table = Table {
        by_code: BTreeMap::new(),
        by_class: BTreeMap::new(),
    };
    for r in &raw.ladder {
        let code = r.code.clone().ok_or("a ladder names no code")?;
        table.by_code.insert(code, ladder(r, &raw.budgets)?);
    }
    for r in &raw.class {
        let class = r.class.clone().ok_or("a class default names no class")?;
        table.by_class.insert(class, ladder(r, &raw.budgets)?);
    }
    Ok(table)
}

/// Lays `overlay` over `entries` by the name `name_of` gives each: an entry replaces the one with its name, or is added.
fn overlay(
    entries: &mut Vec<RawLadder>,
    overlay: Vec<RawLadder>,
    name_of: fn(&RawLadder) -> Option<&String>,
    what: &str,
) -> Result<(), String> {
    for entry in overlay {
        let name = name_of(&entry)
            .cloned()
            .ok_or_else(|| format!("a ladder names no {what}"))?;
        match entries.iter_mut().find(|e| name_of(e) == Some(&name)) {
            Some(slot) => *slot = entry,
            None => entries.push(entry),
        }
    }
    Ok(())
}

/// Parses a kit variant's ladder table, narrowed to the builtin: the builtin table with the variant's budgets laid over
/// by class, its ladders by code and its class defaults by class (so one variant ladder replaces only its own code's),
/// then refused unless the ladder of every failure code is the builtin's or [`admissible`] against it. A refusal
/// leaves the card on the builtin table.
pub fn parse_variant(text: &str) -> Result<Table, String> {
    let over: RawOverlay = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut raw: RawTable = toml::from_str(BUILTIN_TEXT).map_err(|e| e.to_string())?;
    raw.budgets.extend(over.budgets);
    overlay(&mut raw.ladder, over.ladder, |e| e.code.as_ref(), "code")?;
    overlay(&mut raw.class, over.class, |e| e.class.as_ref(), "class")?;
    let table = table_of(&raw)?;
    for (class, code) in kordlet_types::failure::CODES {
        let (variant, base) = (table.ladder_for(*class, code), builtin().ladder_for(*class, code));
        if variant != base {
            match (variant, base) {
                (Some(v), Some(b)) => admissible(v, b).map_err(|e| format!("{}.{code}: {e}", class.as_str()))?,
                _ => {
                    return Err(format!(
                        "{}.{code}: the ladder differs from the builtin's",
                        class.as_str()
                    ));
                }
            }
        }
    }
    Ok(table)
}

/// Whether a kit's ladder `variant` for a failure code may replace the builtin's ladder `base` for it: it keeps the
/// budget class (so it cannot move to a looser or uncounted one), uses a wait remedy only where `base` already does
/// (a wait is never counted and is not bounded by v1's wait limit), and, with a budget of zero (the class `none`, or
/// a budget tuned to zero), ends in a wait or a stop rather than an applied remedy that would repeat.
pub fn admissible(variant: &Ladder, base: &Ladder) -> Result<(), String> {
    if variant.budget != base.budget {
        return Err(format!(
            "budget class {:?} instead of the builtin's {:?}",
            variant.budget, base.budget
        ));
    }
    let waits = variant
        .remedies
        .iter()
        .chain(variant.default.as_ref().map(|(r, _)| r))
        .filter(|r| r.action() == RecoveryAction::Wait);
    for r in waits {
        if !base.remedies.contains(r) {
            return Err(format!("a wait remedy {r:?} the builtin ladder does not use"));
        }
    }
    let zero = variant.budget == "none" || variant.limit <= 0;
    if zero && variant.remedies.last().is_some_and(|r| r.action().is_applied()) {
        return Err("a ladder without a budget ends in an applied remedy".into());
    }
    Ok(())
}

/// The builtin table.
pub fn builtin() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        parse(BUILTIN_TEXT).unwrap_or(Table {
            by_code: BTreeMap::new(),
            by_class: BTreeMap::new(),
        })
    })
}

impl Table {
    /// The ladder of `class.code`: its own, else its class's.
    pub fn ladder_for(&self, class: FailureClass, code: &str) -> Option<&Ladder> {
        self.by_code
            .get(&format!("{}.{code}", class.as_str()))
            .or_else(|| self.by_class.get(class.as_str()))
    }
}

/// What the ladder does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub remedy: Remedy,
    pub action: RecoveryAction,
    pub budget: String,
    /// The position of the remedy on the ladder.
    pub rung: usize,
}

/// The next remedy for a failure lineage that has already taken `used` rungs ([`apply_on`] counts every earlier
/// ladder decision of the lineage, waits included). Past the end of the ladder, its last rung holds (an owner stop, a
/// wait that keeps waiting, or an applied remedy until the budget is spent).
pub fn step(ladder: &Ladder, used: usize) -> Step {
    let rung = used.min(ladder.remedies.len() - 1);
    let remedy = ladder.remedies[rung];
    Step {
        remedy,
        action: remedy.action(),
        budget: ladder.budget.clone(),
        rung,
    }
}

/// The one policy renewal: a budget that ran out while the failure fingerprint changed or open findings fell since
/// the last renewal is renewed once, by half, never past its ceiling. A metered-cost cap is never renewed.
pub fn renew(budget: &str, limit: i64, renewed_before: bool, progress: bool) -> Option<i64> {
    if renewed_before || !progress || budget == "metered_cost" {
        return None;
    }
    let cap = ceiling(budget)?;
    let renewed = (limit + (limit / 2).max(1)).min(cap.max(limit));
    (renewed > limit).then_some(renewed)
}

/// The failure code a recovery decision is about: the Rust worker's `data.failure_code` (`class.code`) when present,
/// else the nearest code for v1's category (`compat` maps summaries; this sees only the category).
pub fn code_of(failure_code: Option<&str>, category: &str) -> (FailureClass, String) {
    if let Some((class, code)) = failure_code.and_then(|c| c.split_once('.'))
        && let Some(class) = FailureClass::ALL.into_iter().find(|k| k.as_str() == class)
    {
        return (class, code.to_string());
    }
    let (class, code) = match category {
        "authentication" => (FailureClass::Auth, "login_expired"),
        "quota" => (FailureClass::Quota, "window_exhausted"),
        "model" => (FailureClass::Model, "not_available_on_account"),
        "network" => (FailureClass::Transient, "network_unreachable"),
        "runtime" => (FailureClass::Env, "tool_missing"),
        "sandbox" => (FailureClass::Env, "sandbox_denied"),
        "dependency" => (FailureClass::Env, "dependency_install_failed"),
        "context" => (FailureClass::Model, "context_overflow"),
        "lease" => (FailureClass::Lease, "expired"),
        "integrity" => (FailureClass::Integrity, "evidence_invalid"),
        "code" => (FailureClass::Code, "tests_failed"),
        _ => (FailureClass::Code, "command_failed"),
    };
    (class, code.to_string())
}

/// With `RecoveryLadders` on and a failure code reported at the source: replaces v1's action with the ladder's next
/// remedy for the failure's lineage (the
/// applied decisions with the same fingerprint in `history`). An action that needs what v1 did not prepare (a target
/// for a failover, a checkpoint for a repair) falls back to a retry; a spent budget is an `owner.budget` stop unless
/// it is renewed. The ladder only rewrites an action v1 would apply (a retry, failover, repair or replan): it may
/// tighten it into a wait or an owner stop, but it never loosens one. A v1 wait (an outcome still uncertain, an agent
/// that may still run) stays a wait, a v1 stop (a cost or integrity budget, a bounded replan) stays a stop, and a
/// decision v1 found nothing to do about is left alone.
pub fn apply(
    decision: &mut super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
) {
    apply_on(builtin(), decision, history, failure_code);
}

/// [`apply`] by the ladder table `table` (a card's kit's, from [`parse_variant`]): whether a ladder decided, so the
/// caller records the kit only when its table was used. The ceilings hold here too: a ladder's limit is clamped by its
/// budget class's ceiling, and a ladder whose budget class has none leaves v1's decision standing. Every ladder, the
/// builtin's included, is checked again ([`admissible`], against the builtin's ladder for the code; one that fails
/// leaves v1's decision standing) and applied by the same rules: zero is zero attempts, a spent budget takes the
/// ladder's first wait when it has one and is a stop otherwise, the decision keeps v1's budget label (a replan's is
/// `replan`), and a replan past the replan ceiling is a stop.
pub fn apply_on(
    table: &Table,
    decision: &mut super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
) -> bool {
    apply_with(table, decision, history, failure_code, ParkHints::default())
}

/// What the caller knows that bounds a park: the time until the failure's reported reset (worker data, never trusted
/// beyond the caps below) and the time left before the run's elapsed limit.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParkHints {
    pub reset_in_s: Option<f64>,
    pub elapsed_left_s: Option<f64>,
}

/// How long a quota park lasts when the failure reports no reset time.
pub const QUOTA_PARK_DEFAULT_S: f64 = 900.0;
/// The longest park a reported reset time may ask for: seven days, the longest real provider window.
pub const QUOTA_PARK_MAX_S: f64 = 7.0 * 86_400.0;
/// The shortest park, whatever the reset or backoff says, so no park loops fast.
pub const PARK_MIN_S: f64 = 60.0;
/// The first park of a lineage that is not a quota failure, doubled on each later park up to [`PARK_BACKOFF_MAX_S`].
pub const PARK_BACKOFF_S: f64 = 60.0;
/// The longest backoff park, and the park a spent ladder takes.
pub const PARK_BACKOFF_MAX_S: f64 = 900.0;

/// How long a `park_until` lasts: for quota the reported reset when it is in the future (capped at
/// [`QUOTA_PARK_MAX_S`]), else [`QUOTA_PARK_DEFAULT_S`]; otherwise a backoff from [`PARK_BACKOFF_S`] doubling per
/// earlier park of the lineage, or [`PARK_BACKOFF_MAX_S`] once the ladder's budget is spent. Never shorter than
/// [`PARK_MIN_S`], and never past the run's elapsed limit.
fn park_length(class: FailureClass, hints: ParkHints, parks_before: usize, spent: bool) -> f64 {
    let base = if class == FailureClass::Quota {
        hints
            .reset_in_s
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(QUOTA_PARK_DEFAULT_S, |s| s.min(QUOTA_PARK_MAX_S))
    } else if spent {
        PARK_BACKOFF_MAX_S
    } else {
        let doublings = i32::try_from(parks_before.min(16)).unwrap_or(16);
        (PARK_BACKOFF_S * 2f64.powi(doublings)).min(PARK_BACKOFF_MAX_S)
    };
    cap_to_elapsed(base.max(PARK_MIN_S), hints)
}

/// `park` cut to the time left before the run's elapsed limit, so a waiting step is checked again before it.
fn cap_to_elapsed(park: f64, hints: ParkHints) -> f64 {
    match hints.elapsed_left_s.filter(|l| l.is_finite()) {
        Some(left) => park.min(left.max(1.0)),
        None => park,
    }
}

/// Whether a ladder's decisions spend no v1 budget: quota has no retry budget and capacity is never a failure of the
/// work (4.8), so waiting out a quota window, a busy or locked workspace or a full node never stops a card through
/// v1's infrastructure total. The ladder itself bounds them: its moves within its own limit, then its wait.
pub fn unbudgeted(class: FailureClass, code: &str) -> bool {
    matches!(class, FailureClass::Quota | FailureClass::Capacity)
        || (class == FailureClass::Workspace && code == "locked")
}

/// [`apply_on`] with what bounds a park ([`ParkHints`]). A `park_until` wait carries a deadline (`retry_after_s`,
/// [`park_length`]). Asked again about the same failure before the deadline, the ladder keeps the park for the time
/// left; after it, the ladder takes its next rung, and where that would be the park again (the park is the last rung)
/// it retries the step. That retry is an applied attempt like any other: the ladder's limit counts the applied
/// attempts of the fingerprint across every failure code's ladder, and once it is spent the ladder takes its last
/// wait with the spent backoff (or stops when it has no wait) and never retries again. The rung stays per code.
pub fn apply_with(
    table: &Table,
    decision: &mut super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
    hints: ParkHints,
) -> bool {
    if !decision.action.is_applied() {
        return false;
    }
    // Only a failure code the worker reported at the source (a Rust worker's `data.failure_code`) picks a ladder; a
    // category alone (a Python worker) is too coarse to tell a test failure from an invalid plan, so v1's decision
    // stands.
    let Some(reported) = failure_code.filter(|c| c.contains('.')) else {
        return false;
    };
    let (class, code) = code_of(Some(reported), &decision.category);
    let Some(ladder) = table.ladder_for(class, &code).filter(|l| !l.remedies.is_empty()) else {
        return false;
    };
    let Some(cap) = ceiling(&ladder.budget) else {
        return false;
    };
    let limit = ladder.limit.clamp(0, cap);
    // The builtin's own ladder is held to the same rules as a kit's (against itself), so every ladder applied here is
    // admissible: it ends in a wait or a stop when its budget is zero.
    let base = builtin().ladder_for(class, &code).unwrap_or(ladder);
    if admissible(ladder, base).is_err() {
        return false;
    }
    // The failure's lineage: the earlier decisions with its fingerprint, leaving out those another failure code's ladder
    // made (v1's fingerprint does not tell a lock from a provider stall with the same summary), so one ladder never
    // spends another's rungs or budget.
    let own = format!("ladder:{}.{code}:", class.as_str());
    let lineage: Vec<&serde_json::Value> = history
        .iter()
        .filter(|e| e.get("fingerprint").and_then(serde_json::Value::as_str) == Some(decision.fingerprint.as_str()))
        .filter(|e| {
            let reason = e.get("reason").and_then(serde_json::Value::as_str).unwrap_or_default();
            !reason.starts_with("ladder:") || reason.starts_with(&own)
        })
        .collect();
    let text = |e: &serde_json::Value, key: &str| e.get(key).and_then(serde_json::Value::as_str).map(str::to_string);
    let number = |e: &serde_json::Value, key: &str| e.get(key).and_then(serde_json::Value::as_f64);
    let ladder_wait = |e: &&serde_json::Value| {
        text(e, "action").as_deref() == Some("wait") && text(e, "reason").is_some_and(|r| r.starts_with("ladder:"))
    };
    let rung_of = |e: &serde_json::Value| -> Option<usize> { text(e, "reason")?.rsplit_once(':')?.1.parse().ok() };
    let now = decision.at.as_f64();
    // This failure's own park, if the ladder parked it before: the deadline it set.
    let own_park = lineage
        .iter()
        .find(|e| ladder_wait(e) && text(e, "failure_id").as_deref() == Some(decision.failure_id.as_str()))
        .filter(|e| rung_of(e).and_then(|r| ladder.remedies.get(r)) == Some(&Remedy::ParkUntil))
        .map(|e| number(e, "at").unwrap_or(now) + number(e, "retry_after_s").unwrap_or(0.0));
    let parks_before = lineage
        .iter()
        .filter(|e| ladder_wait(e))
        .filter(|e| rung_of(e).and_then(|r| ladder.remedies.get(r)) == Some(&Remedy::ParkUntil))
        .count();
    if let Some(deadline) = own_park.filter(|d| now < *d) {
        let rung = ladder
            .remedies
            .iter()
            .position(|r| *r == Remedy::ParkUntil)
            .unwrap_or(0);
        decision.action = RecoveryAction::Wait;
        decision.retry_after_s = Some(super::classify::py::PyNum::Float(cap_to_elapsed(deadline - now, hints)));
        label(decision, class, &code);
        decision.reason = format!("ladder:{}.{code}:{rung}", class.as_str());
        return true;
    }
    // The budget counts the applied attempts of the fingerprint, whichever failure code's ladder made them, so
    // alternating codes never multiply it. The rung counts this code's earlier decisions (and v1's), its waits included,
    // so a ladder that starts with a wait waits once and then moves on.
    let applied = |e: &&serde_json::Value| {
        text(e, "action")
            .and_then(|a| RecoveryAction::parse(&a))
            .is_some_and(RecoveryAction::is_applied)
    };
    let used = history
        .iter()
        .filter(|e| e.get("fingerprint").and_then(serde_json::Value::as_str) == Some(decision.fingerprint.as_str()))
        .filter(applied)
        .count();
    let position = lineage.iter().filter(|e| applied(e)).count() + lineage.iter().filter(|e| ladder_wait(e)).count();
    let spent = used as i64 >= limit;
    let next = step(ladder, position);
    let mut action = next.action;
    let mut rung = next.rung;
    // A zero limit is zero attempts, for the builtin's ladders as for a kit's. A spent budget on a ladder that can wait
    // (a busy or locked workspace parks until the holder ends) takes its first wait instead of stopping for the owner:
    // the failure recovers by waiting, uncounted, still bounded by the elapsed limit and liveness. A ladder without a
    // wait stops.
    if action.is_applied() && spent {
        match ladder.remedies.iter().rposition(|r| r.action() == RecoveryAction::Wait) {
            Some(wait) => {
                action = RecoveryAction::Wait;
                rung = wait;
            }
            None => action = RecoveryAction::Stop,
        }
    }
    let parking = action == RecoveryAction::Wait && ladder.remedies[rung] == Remedy::ParkUntil;
    if parking && own_park.is_some() && !spent {
        // The park this failure waited out has ended: retry the step rather than park it again (an applied attempt,
        // counted against the limit).
        action = RecoveryAction::Retry;
    }
    let replan_cap = ceiling("replan").unwrap_or(0);
    if action == RecoveryAction::Replan && decision.counts.replan >= replan_cap {
        action = RecoveryAction::Stop;
    }
    action = match action {
        RecoveryAction::Failover if decision.target.is_none() => RecoveryAction::Retry,
        RecoveryAction::Repair if decision.checkpoint.is_none() => RecoveryAction::Retry,
        other => other,
    };
    decision.action = action;
    if action == RecoveryAction::Wait && ladder.remedies[rung] == Remedy::ParkUntil {
        let park = park_length(class, hints, parks_before, spent);
        decision.retry_after_s = Some(super::classify::py::PyNum::Float(park));
    }
    label(decision, class, &code);
    decision.reason = format!("ladder:{}.{code}:{rung}", class.as_str());
    true
}

/// The budget label of a ladder decision: v1's stays, so v1's own totals count it; a replan counts as a replan
/// whatever produced it; an [`unbudgeted`] ladder's decision carries none.
fn label(decision: &mut super::decide::RecoveryDecision, class: FailureClass, code: &str) {
    if decision.action == RecoveryAction::Replan {
        decision.budget = Some("replan".to_string());
    } else if unbudgeted(class, code) {
        decision.budget = None;
    }
}

/// The last part of the reason of a decision that took a ladder's default: `ladder:<class>.<code>:default`.
pub const DEFAULT_RUNG: &str = "default";
/// The earliest a default is taken after its stop opened, whatever a kit's `default_after_s` says: the owner always
/// gets the first reminder (15 minutes) before Kordlet acts on its own.
pub const DEFAULT_AFTER_MIN_S: i64 = 15 * 60;
/// The latest a default is taken after its stop opened.
pub const DEFAULT_AFTER_MAX_S: i64 = 7 * 86_400;

/// The ladder of a decision whose failure code was reported at the source (as [`apply_with`] finds it).
fn reported_ladder<'t>(
    table: &'t Table,
    decision: &super::decide::RecoveryDecision,
    failure_code: Option<&str>,
) -> Option<(FailureClass, String, &'t Ladder)> {
    let reported = failure_code.filter(|c| c.contains('.'))?;
    let (class, code) = code_of(Some(reported), &decision.category);
    let ladder = table.ladder_for(class, &code).filter(|l| !l.remedies.is_empty())?;
    Some((class, code, ladder))
}

/// The reason of a decision that took the default of `class.code`'s ladder.
pub fn default_reason(class: FailureClass, code: &str) -> String {
    format!("ladder:{}.{code}:{DEFAULT_RUNG}", class.as_str())
}

/// With `RecoveryLadders`: the default the owner decision of a ladder names, when [`apply_with`] just stopped
/// `decision` on that rung, as `(remedy, seconds after the stop opened)`. A ladder that ends in an owner decision
/// names a default that is taken after a bounded wait and reported (`ARCHITECTURE.md` 4.10): the stop waits for the
/// owner until then. `None` for every other stop (a budget, an approval, a stop v1 decided), for a default that is
/// not something Kordlet does by itself (a wait or another owner item), and once the failure's lineage (its
/// fingerprint, on this code's ladder) already took the default: a default is taken at most once per lineage, so the
/// next stop of the same failure waits for the owner as v1's does. The wait is clamped to
/// [`DEFAULT_AFTER_MIN_S`]..=[`DEFAULT_AFTER_MAX_S`].
pub fn default_for(
    table: &Table,
    decision: &super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
) -> Option<(Remedy, i64)> {
    if decision.action != RecoveryAction::Stop {
        return None;
    }
    let (class, code, ladder) = reported_ladder(table, decision, failure_code)?;
    let rung: usize = decision
        .reason
        .strip_prefix(&format!("ladder:{}.{code}:", class.as_str()))?
        .parse()
        .ok()?;
    if ladder.remedies.get(rung) != Some(&Remedy::OwnerItem(StopClass::Decision)) {
        return None;
    }
    let (remedy, after) = ladder.default?;
    if !remedy.action().is_applied() || after <= 0 {
        return None;
    }
    let taken = default_reason(class, &code);
    let already = history.iter().any(|e| {
        e.get("fingerprint").and_then(serde_json::Value::as_str) == Some(decision.fingerprint.as_str())
            && e.get("reason").and_then(serde_json::Value::as_str) == Some(taken.as_str())
    });
    if already {
        return None;
    }
    Some((remedy, after.clamp(DEFAULT_AFTER_MIN_S, DEFAULT_AFTER_MAX_S)))
}

/// Takes the default `remedy` of the stop [`default_for`] offered for `decision`, which [`apply_with`] has just
/// decided again for the same failure: the decision becomes the remedy's action (a failover without a prepared
/// target retries, a repair without a verified checkpoint retries, as in [`apply_with`]), with the reason
/// [`default_reason`] and v1's budget label, so v1's own totals count it like any applied attempt. Nothing changes
/// (`false`) when the decision is no longer that stop: v1 now stops for a budget, the elapsed or cost limit, or waits,
/// or the lineage already took its default. A default never resets a budget and never loosens a v1 stop.
pub fn take_default(
    table: &Table,
    decision: &mut super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
    remedy: Remedy,
) -> bool {
    if default_for(table, decision, history, failure_code).map(|(r, _)| r) != Some(remedy) {
        return false;
    }
    let Some((class, code, _)) = reported_ladder(table, decision, failure_code) else {
        return false;
    };
    let action = match remedy.action() {
        RecoveryAction::Failover if decision.target.is_none() => RecoveryAction::Retry,
        RecoveryAction::Repair if decision.checkpoint.is_none() => RecoveryAction::Retry,
        other => other,
    };
    if !action.is_applied()
        || (action == RecoveryAction::Replan && decision.counts.replan >= ceiling("replan").unwrap_or(0))
    {
        return false;
    }
    decision.action = action;
    label(decision, class, &code);
    decision.reason = default_reason(class, &code);
    true
}

/// v1 stops that end a spent recovery budget the policy may renew once ([`renewal`]): the stop's reason, the
/// policy key of the limit, and the budget class.
pub const RENEWABLE: [(&str, &str, &str); 2] = [
    ("code_repair_budget_exhausted", "max_code_repairs", "code"),
    (
        "infrastructure_budget_exhausted",
        "max_infrastructure_retries",
        "infrastructure",
    ),
];

/// The action of the recovery history entry that records a renewal ([`renewal_entry`]). It is never applied, so
/// v1's totals do not count it.
pub const RENEWED: &str = "renewed";

/// One renewal of a spent budget: the policy key whose limit it raises, and the raised limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewal {
    pub budget: String,
    pub key: &'static str,
    pub limit: i64,
}

/// The limits earlier renewals of the run raised, by policy key: what every later decision of the run is held to.
pub fn renewed_limits(history: &[serde_json::Value], run_id: &str) -> BTreeMap<&'static str, i64> {
    let mut out = BTreeMap::new();
    for entry in history {
        let text = |k: &str| entry.get(k).and_then(serde_json::Value::as_str);
        if text("action") != Some(RENEWED) || text("run_id") != Some(run_id) {
            continue;
        }
        let Some((_, key, budget)) = RENEWABLE.iter().find(|(_, _, b)| Some(*b) == text("budget")) else {
            continue;
        };
        if let Some(limit) = entry.get("limit").and_then(serde_json::Value::as_i64) {
            let capped = limit.min(ceiling(budget).unwrap_or(limit));
            let slot = out.entry(*key).or_insert(capped);
            *slot = (*slot).max(capped);
        }
    }
    out
}

/// With `RecoveryLadders`: the one policy renewal of 4.8, when v1 just stopped `decision` because a recovery budget
/// ran out (`limit` attempts) while the card was still making progress: the failure's fingerprint is not the one the
/// last counted attempt of that budget failed with. It renews by half ([`renew`]), never past the class's frozen
/// ceiling, once per budget per run; a metered-cost cap, the elapsed limit and every other stop are never renewed.
/// [`renewal_by`] also counts open review findings that fell as progress.
pub fn renewal(
    decision: &super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    limit: i64,
) -> Option<Renewal> {
    renewal_by(decision, history, limit, &|_| None)
}

/// The open findings a review step (a v1 step document) lists in its result (`result.data.findings`, the list a
/// repair turn is given, `workflow::lead::merged_repair`): `None` for a step that is not a review, or a result that
/// lists none, so nothing is compared. Each review sees the whole change again, so its list is what is still open.
pub fn open_findings(step: &serde_json::Value) -> Option<usize> {
    if step.get("stage").and_then(serde_json::Value::as_str) != Some("review") {
        return None;
    }
    step.pointer("/result/data/findings")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
}

/// [`renewal`], where progress is also the open findings falling: `findings` answers the open findings of a step by
/// its id ([`open_findings`]), and when the step `decision` failed on lists fewer than the step the last counted
/// attempt of the budget failed on, the card is making progress even if the failure's fingerprint stayed the same.
/// Both counts must be known; a step that counts none (a test step, a review without a list) never counts as fewer.
pub fn renewal_by(
    decision: &super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    limit: i64,
    findings: &dyn Fn(&str) -> Option<usize>,
) -> Option<Renewal> {
    if decision.action != RecoveryAction::Stop {
        return None;
    }
    let (_, key, budget) = RENEWABLE.iter().find(|(reason, _, _)| *reason == decision.reason)?;
    let text = |e: &serde_json::Value, k: &str| e.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
    let of_run: Vec<&serde_json::Value> = history
        .iter()
        .filter(|e| text(e, "run_id").as_deref() == Some(decision.run_id.as_str()))
        .collect();
    let renewed_before = of_run
        .iter()
        .any(|e| text(e, "action").as_deref() == Some(RENEWED) && text(e, "budget").as_deref() == Some(budget));
    let last_counted = of_run.iter().rev().find(|e| {
        e.get("applied") == Some(&serde_json::Value::Bool(true)) && text(e, "budget").as_deref() == Some(budget)
    });
    let changed =
        last_counted.is_some_and(|e| text(e, "fingerprint").as_deref() != Some(decision.fingerprint.as_str()));
    let fell = || {
        let before = last_counted
            .and_then(|e| text(e, "job_id"))
            .and_then(|id| findings(&id));
        matches!((before, findings(&decision.job_id)), (Some(before), Some(now)) if now < before)
    };
    let progress = changed || fell();
    let raised = renew(budget, limit, renewed_before, progress)?;
    Some(Renewal {
        budget: (*budget).to_string(),
        key,
        limit: raised,
    })
}

/// The recovery history entry that records `renewal` of the budget `decision` ran out of: never applied, so v1's
/// totals do not count it, and named by its budget so [`renewed_limits`] finds it.
pub fn renewal_entry(decision: &super::decide::RecoveryDecision, renewal: &Renewal) -> serde_json::Value {
    serde_json::json!({"version": 1, "run_id": decision.run_id, "job_id": decision.job_id,
        "failure_id": decision.failure_id, "fingerprint": decision.fingerprint, "action": RENEWED,
        "reason": "ladder:renewal", "budget": renewal.budget, "limit": renewal.limit, "applied": false,
        "at": decision.at.to_value()})
}

#[cfg(test)]
mod tests {
    use kordlet_types::failure::CODES;

    use super::*;

    #[test]
    fn every_failure_code_has_a_ladder_and_every_ladder_ends_inside_the_six_stops() {
        let table = parse(include_str!("../../../../kits/builtin/recovery.toml")).expect("the table parses");
        for (class, code) in CODES {
            let ladder = table
                .ladder_for(*class, code)
                .unwrap_or_else(|| panic!("no ladder for {}.{code}", class.as_str()));
            for remedy in &ladder.remedies {
                if let Remedy::OwnerItem(c) = remedy {
                    assert!(StopClass::ALL.contains(c));
                }
            }
            assert!(ladder.limit <= ceiling(&ladder.budget).unwrap(), "{code}: clamped");
        }
        assert_eq!(table, *builtin());
    }

    #[test]
    fn an_unknown_command_failure_reruns_twice_then_stops_naming_a_default() {
        let table = builtin();
        let ladder = table.ladder_for(FailureClass::Code, "command_failed").unwrap();
        assert_eq!(ladder.budget, "unclassified");
        assert_eq!(ladder.limit, 2);
        assert_eq!(step(ladder, 0).action, RecoveryAction::Retry);
        assert_eq!(step(ladder, 1).remedy, Remedy::OtherNode);
        assert_eq!(step(ladder, 2).action, RecoveryAction::Stop);
        assert_eq!(
            step(ladder, 9).action,
            RecoveryAction::Stop,
            "past the end the stop holds"
        );
        assert!(ladder.default.is_some());
        // Quota switches account or provider within the infrastructure budget and ends waiting for the reset.
        let quota = table.ladder_for(FailureClass::Quota, "window_exhausted").unwrap();
        assert_eq!((quota.budget.as_str(), quota.limit), ("infrastructure", 8));
        assert_eq!(step(quota, 5).remedy, Remedy::ParkUntil);
    }

    fn decision(category: &str, action: RecoveryAction) -> super::super::decide::RecoveryDecision {
        use super::super::classify::py::PyNum;
        super::super::decide::RecoveryDecision {
            run_id: "run-1".into(),
            job_id: "job-1".into(),
            execution_identity: "job-1:1".into(),
            failure_id: "f-1".into(),
            fingerprint: "fp".into(),
            source_head: None,
            category: category.into(),
            action,
            reason: String::new(),
            budget: None,
            at: PyNum::Int(0),
            attempt_cost_usd: None,
            origin_worker_id: None,
            origin_harness: None,
            stage: "implement".into(),
            counts: super::super::decide::Counts {
                infrastructure: 0,
                code: PyNum::Int(0),
                replan: 0,
            },
            elapsed_s: PyNum::Int(0),
            observed_cost_usd: None,
            cost_complete: true,
            retry_after_s: None,
            target: None,
            checkpoint: None,
        }
    }

    #[test]
    fn the_ladder_replaces_v1s_action_rung_by_rung_and_never_invents_a_target() {
        let applied = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|_| serde_json::json!({"fingerprint": "fp", "action": "retry"}))
                .collect()
        };
        // An unknown command failure, as a Rust worker reports it: v1 would retry as infrastructure up to 8 times.
        let reported = {
            let (class, code) = code_of(None, "unknown");
            format!("{}.{code}", class.as_str())
        };
        let reported = Some(reported.as_str());
        let mut d = decision("unknown", RecoveryAction::Retry);
        apply(&mut d, &applied(0), reported);
        assert_eq!(d.action, RecoveryAction::Retry);
        assert_eq!(d.budget, None, "v1's label stays (this v1 decision has none)");
        let mut d = decision("unknown", RecoveryAction::Retry);
        apply(&mut d, &applied(1), reported);
        assert_eq!(
            d.action,
            RecoveryAction::Retry,
            "the other-node rung has no target, so it reruns"
        );
        let mut d = decision("unknown", RecoveryAction::Retry);
        apply(&mut d, &applied(2), reported);
        assert_eq!(d.action, RecoveryAction::Stop, "two reruns, then the stop");
        // A Rust worker's code wins over the category; quota parks without spending.
        let mut d = decision("unknown", RecoveryAction::Retry);
        apply(&mut d, &applied(5), Some("quota.window_exhausted"));
        assert_eq!(d.action, RecoveryAction::Wait);
        // Nothing to do stays nothing.
        let mut d = decision("network", RecoveryAction::None);
        apply(&mut d, &[], None);
        assert_eq!(d.action, RecoveryAction::None);
        assert_eq!(
            code_of(None, "authentication"),
            (FailureClass::Auth, "login_expired".into())
        );
    }

    #[test]
    fn the_ladder_never_loosens_a_wait_or_a_stop_and_needs_a_reported_code() {
        // A v1 wait (the agent may still run) and a v1 stop (a cost budget) stand, whatever the code says.
        for action in [RecoveryAction::Wait, RecoveryAction::Stop] {
            let mut d = decision("code", action);
            apply(&mut d, &[], Some("code.tests_failed"));
            assert_eq!(d.action, action);
            assert!(d.reason.is_empty(), "v1's reason kept");
        }
        // A Python worker reports no code: v1's decision stands.
        let mut d = decision("code", RecoveryAction::Replan);
        apply(&mut d, &[], None);
        assert_eq!(d.action, RecoveryAction::Replan);
        // With a reported code the ladder decides, and may tighten a retry into a stop.
        let mut d = decision("code", RecoveryAction::Retry);
        let many: Vec<serde_json::Value> = (0..20)
            .map(|_| serde_json::json!({"fingerprint": "fp", "action": "repair"}))
            .collect();
        apply(&mut d, &many, Some("code.tests_failed"));
        assert_eq!(d.action, RecoveryAction::Stop);
    }

    #[test]
    fn a_budget_is_renewed_once_while_progress_is_made_and_never_past_its_ceiling() {
        assert_eq!(renew("code", 6, false, true), Some(9));
        assert_eq!(renew("code", 9, true, true), None, "only once");
        assert_eq!(renew("code", 6, false, false), None, "no progress, no renewal");
        assert_eq!(renew("code", 10, false, true), None, "at the ceiling");
        assert_eq!(renew("metered_cost", 25, false, true), None);
    }

    // P7-01: a card's kit ladder table goes through the same ceilings. A variant that asks for 50 code repairs gets the
    // ceiling of 10, at parse and again when applied (a table built by hand cannot get past it either), and a ladder
    // whose budget class has no ceiling leaves v1's decision standing and is not reported as used.
    #[test]
    fn a_kit_ladder_that_asks_past_a_ceiling_is_clamped_when_applied() {
        let wider = "[budgets]\ncode = 50\n[[ladder]]\ncode = \"code.tests_failed\"\nremedies = [\"repair_turn\"]\n\
            budget = \"code\"\n";
        let table = parse(wider).unwrap();
        assert_eq!(table.ladder_for(FailureClass::Code, "tests_failed").unwrap().limit, 10);
        let mut by_hand = table.clone();
        by_hand.by_code.get_mut("code.tests_failed").unwrap().limit = 50;
        let repairs = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|_| serde_json::json!({"fingerprint": "fp", "action": "repair"}))
                .collect()
        };
        for t in [&table, &by_hand] {
            let mut d = decision("code", RecoveryAction::Retry);
            assert!(apply_on(t, &mut d, &repairs(9), Some("code.tests_failed")));
            assert_eq!(
                d.action,
                RecoveryAction::Retry,
                "the ninth repair (no checkpoint, so a rerun)"
            );
            let mut d = decision("code", RecoveryAction::Retry);
            assert!(apply_on(t, &mut d, &repairs(10), Some("code.tests_failed")));
            assert_eq!(d.action, RecoveryAction::Stop, "never past the ceiling of 10");
            assert_eq!(d.reason, "ladder:code.tests_failed:0");
        }
        let mut unbounded = table.clone();
        unbounded.by_code.get_mut("code.tests_failed").unwrap().budget = "forever".into();
        let mut d = decision("code", RecoveryAction::Retry);
        assert!(!apply_on(&unbounded, &mut d, &repairs(30), Some("code.tests_failed")));
        assert_eq!((d.action, d.reason.as_str()), (RecoveryAction::Retry, ""));
        // The builtin path is the builtin table through the same function.
        let (mut a, mut b) = (
            decision("code", RecoveryAction::Retry),
            decision("code", RecoveryAction::Retry),
        );
        apply(&mut a, &repairs(3), Some("code.tests_failed"));
        assert!(apply_on(builtin(), &mut b, &repairs(3), Some("code.tests_failed")));
        assert_eq!(a, b);
    }

    /// A v1 decision to apply `action`, labelled with the v1 budget `budget`, having seen `replans` replans.
    fn v1(action: RecoveryAction, budget: &str, replans: i64) -> super::super::decide::RecoveryDecision {
        let mut d = decision("unknown", action);
        d.budget = Some(budget.into());
        d.counts.replan = replans;
        d
    }

    fn applied(n: usize, action: &str) -> Vec<serde_json::Value> {
        (0..n)
            .map(|_| serde_json::json!({"fingerprint": "fp", "action": action}))
            .collect()
    }

    // A variant overlays the builtin by code: one ladder replaces only its own code's, the budgets it leaves out are
    // the builtin's, and with nothing laid over (or the builtin's own text) the table is the builtin's.
    #[test]
    fn a_variant_table_is_the_builtin_with_its_entries_laid_over_by_code() {
        assert_eq!(parse_variant("").unwrap(), *builtin());
        assert_eq!(parse_variant(BUILTIN_TEXT).unwrap(), *builtin());
        let one = "[[ladder]]\ncode = \"code.command_failed\"\nremedies = [\"owner_item:owner.human_action\"]\n\
            budget = \"unclassified\"\n";
        let table = parse_variant(one).unwrap();
        let ladder = table.ladder_for(FailureClass::Code, "command_failed").unwrap();
        assert_eq!(ladder.remedies, vec![Remedy::OwnerItem(StopClass::HumanAction)]);
        assert_eq!(ladder.limit, 2, "the builtin's budget");
        for (class, code) in CODES.iter().filter(|(_, c)| *c != "command_failed") {
            assert_eq!(
                table.ladder_for(*class, code),
                builtin().ladder_for(*class, code),
                "{code}"
            );
        }
        assert!(parse_variant("[[ladder]]\nremedies = [\"repair_turn\"]\nbudget = \"code\"\n").is_err());
    }

    // The attacks a variant could make on the bounds, each refused at parse (so the card stays on the builtin table)
    // or clamped when applied: a zero budget, the class `none`, a swap to a looser or uncounted class, a park on a
    // failure the builtin never parks, and repeated escalations.
    #[test]
    fn a_variant_cannot_make_recovery_longer_or_less_bounded_than_the_builtin() {
        let ladder = |code: &str, remedies: &str, budget: &str| {
            format!("[[ladder]]\ncode = \"{code}\"\nremedies = [{remedies}]\nbudget = \"{budget}\"\n")
        };
        // A zero budget is zero attempts: a ladder that would repeat an applied remedy is refused, one that ends in a
        // stop stops at once and keeps v1's label, so v1's own total still counts it.
        assert!(parse_variant("[budgets]\ninfrastructure = 0\n").is_err());
        let zero = parse_variant("[budgets]\nunclassified = 0\n").unwrap();
        let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
        assert!(apply_on(&zero, &mut d, &[], Some("code.command_failed")));
        assert_eq!(d.action, RecoveryAction::Stop);
        assert_eq!(d.budget.as_deref(), Some("infrastructure"));
        // The class `none`, a swap to `quick` or to `none`, and an applied ending without a budget are refused.
        for bad in [
            ladder("code.tests_failed", "\"repair_turn\"", "none"),
            ladder(
                "code.command_failed",
                "\"new_session_from_checkpoint\", \"other_node\"",
                "quick",
            ),
            ladder("transient.provider_stream_stalled", "\"nudge_session\"", "integrations"),
            ladder(
                "capacity.workspace_busy",
                "\"park_until\", \"other_node\", \"other_node\"",
                "none",
            ),
            ladder("code.tests_failed", "\"park_until\"", "code"),
            ladder("code.tests_failed", "\"repair_turn\", \"reconcile\"", "code"),
        ] {
            assert!(parse_variant(&bad).is_err(), "{bad}");
            // A table that skipped the check is refused again when applied: v1's decision stands.
            let mut by_hand = builtin().clone();
            by_hand
                .by_code
                .extend(parse(&format!("[budgets]\n{bad}")).unwrap().by_code);
            let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
            let code = if bad.contains("tests_failed") {
                "code.tests_failed"
            } else if bad.contains("command_failed") {
                "code.command_failed"
            } else if bad.contains("workspace_busy") {
                "capacity.workspace_busy"
            } else {
                "transient.provider_stream_stalled"
            };
            assert!(!apply_on(&by_hand, &mut d, &applied(30, "retry"), Some(code)), "{bad}");
            assert_eq!(d, v1(RecoveryAction::Retry, "infrastructure", 0));
        }
        // A park where the builtin parks is allowed, in its class.
        assert!(parse_variant(&ladder("quota.window_exhausted", "\"park_until\"", "infrastructure")).is_ok());
        // Escalations: each counts as a replan, and one past the replan ceiling is a stop, whatever the ladder.
        let escalate = parse_variant(&ladder(
            "code.tests_failed",
            "\"escalate_role\", \"escalate_role\", \"escalate_role\", \"escalate_role\", \"escalate_role\", \
             \"escalate_role\", \"owner_item:owner.budget\"",
            "code",
        ))
        .unwrap();
        let mut d = v1(RecoveryAction::Repair, "code", 0);
        assert!(apply_on(&escalate, &mut d, &[], Some("code.tests_failed")));
        assert_eq!(
            (d.action, d.budget.as_deref()),
            (RecoveryAction::Replan, Some("replan"))
        );
        for used in 1..6 {
            let mut d = v1(RecoveryAction::Repair, "code", 1);
            assert!(apply_on(
                &escalate,
                &mut d,
                &applied(used, "replan"),
                Some("code.tests_failed")
            ));
            assert_eq!(d.action, RecoveryAction::Stop, "escalation {}", used + 1);
        }
    }

    /// The remedies a lineage of `n` failures of `code` takes on the builtin table, each decision recorded in the
    /// history as the wrapper records it (with its fingerprint, action and reason).
    fn walk(code: &str, n: usize) -> Vec<Remedy> {
        let table = builtin();
        let (class, name) = code_of(Some(code), "");
        let ladder = table.ladder_for(class, &name).unwrap();
        let mut history = Vec::new();
        let mut taken = Vec::new();
        for _ in 0..n {
            let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
            assert!(apply_on(table, &mut d, &history, Some(code)));
            let rung: usize = d.reason.rsplit_once(':').unwrap().1.parse().unwrap();
            taken.push(if d.action == RecoveryAction::Stop {
                Remedy::OwnerItem(StopClass::Budget)
            } else {
                ladder.remedies[rung]
            });
            history.push(serde_json::json!({"fingerprint": "fp", "action": d.action.as_str(), "reason": d.reason}));
        }
        taken
    }

    /// What the wrapper and the expiry loop do with a lineage of failures of `codes` (taken in turn) on one
    /// fingerprint over 72 hours: each decision is recorded once per failure and action, a parked failure is asked
    /// again when its park ends, and an applied attempt fails again a second later as a new failure. Answers the
    /// applied attempts, the park lengths and whether the ladder stopped.
    fn simulate(codes: &[&str], hints: ParkHints) -> (usize, Vec<f64>, bool) {
        use super::super::classify::py::PyNum;
        let (mut history, mut parks, mut applied, mut t) = (Vec::new(), Vec::new(), 0, 0.0);
        for i in 0.. {
            let (code, failure) = (codes[i % codes.len()], format!("f{i}"));
            loop {
                if t > 72.0 * 3600.0 {
                    return (applied, parks, false);
                }
                let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
                d.failure_id = failure.clone();
                d.at = PyNum::Float(t);
                assert!(apply_with(builtin(), &mut d, &history, Some(code), hints), "{code}");
                let action = d.action.as_str();
                if !history
                    .iter()
                    .any(|e: &serde_json::Value| e["failure_id"] == failure.as_str() && e["action"] == action)
                {
                    history.push(
                        serde_json::json!({"fingerprint": "fp", "failure_id": failure, "action": action,
                        "reason": d.reason, "at": t, "retry_after_s": d.retry_after_s.map(PyNum::as_f64)}),
                    );
                }
                match d.action {
                    RecoveryAction::Wait => {
                        let park = d.retry_after_s.map_or(15.0, PyNum::as_f64);
                        parks.push(park);
                        t += park;
                    }
                    RecoveryAction::Stop => return (applied, parks, true),
                    _ => {
                        applied += 1;
                        t += 1.0;
                        break;
                    }
                }
            }
        }
        unreachable!()
    }

    // Every retry after an ended park is an applied attempt within the ladder's limit: once it is spent the ladder
    // only parks, with the spent backoff, and never loops fast. A quota reset that is not in the future (in the past,
    // zero) parks for the default; a tiny one for the minimum. Alternating codes on one fingerprint share one budget.
    #[test]
    fn retries_after_a_park_are_bounded_and_no_park_loops_fast() {
        let hints = |reset: Option<f64>| ParkHints {
            reset_in_s: reset,
            elapsed_left_s: None,
        };
        for reset in [Some(-5.0), Some(0.0), Some(f64::NAN), None] {
            let (applied, parks, stopped) = simulate(&["quota.window_exhausted"], hints(reset));
            assert!(applied <= 8 && !stopped, "{reset:?}: {applied}");
            assert!(parks.iter().all(|p| *p >= QUOTA_PARK_DEFAULT_S), "{reset:?}: {parks:?}");
        }
        let (_, parks, _) = simulate(&["quota.window_exhausted"], hints(Some(0.5)));
        assert!(parks.iter().all(|p| *p >= PARK_MIN_S), "{parks:?}");
        for codes in [
            &["capacity.workspace_busy"][..],
            &["workspace.locked"],
            &["lease.expired"],
            &["capacity.workspace_busy", "workspace.locked"],
            &["capacity.workspace_busy", "workspace.locked", "quota.window_exhausted"],
        ] {
            let (applied, parks, _) = simulate(codes, hints(None));
            assert!(applied <= 8, "{codes:?}: {applied} attempts");
            assert!(parks.iter().all(|p| *p >= PARK_MIN_S), "{codes:?}: {parks:?}");
            // Once spent, the parks are the spent backoff.
            assert!(
                parks.iter().rev().take(3).all(|p| *p >= PARK_BACKOFF_MAX_S),
                "{codes:?}: {parks:?}"
            );
        }
        // A park never outlasts the elapsed limit, whatever the reported reset says.
        let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
        let walked = applied(2, "retry");
        let forged = ParkHints {
            reset_in_s: Some(400.0 * 86_400.0),
            elapsed_left_s: Some(100.0),
        };
        assert!(apply_with(
            builtin(),
            &mut d,
            &walked,
            Some("quota.window_exhausted"),
            forged
        ));
        assert_eq!(d.action, RecoveryAction::Wait);
        assert_eq!(
            d.retry_after_s.map(super::super::classify::py::PyNum::as_f64),
            Some(100.0)
        );
        let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
        let week = ParkHints {
            reset_in_s: Some(400.0 * 86_400.0),
            elapsed_left_s: None,
        };
        assert!(apply_with(
            builtin(),
            &mut d,
            &walked,
            Some("quota.window_exhausted"),
            week
        ));
        assert_eq!(
            d.retry_after_s.map(super::super::classify::py::PyNum::as_f64),
            Some(QUOTA_PARK_MAX_S)
        );
    }

    // A ladder that starts with a wait waits once and then moves on: a busy workspace parks, then moves to another node
    // up to its budget of 8, then parks again until the holder ends (never an owner stop). A lease that expired parks,
    // starts a new session from the checkpoint, moves nodes within the same budget, then parks.
    #[test]
    fn a_ladder_that_starts_with_a_wait_moves_past_it() {
        use Remedy::*;
        for code in ["capacity.workspace_busy", "workspace.locked"] {
            let mut expected = vec![ParkUntil];
            expected.extend([OtherNode; 8]);
            expected.extend([ParkUntil; 3]);
            assert_eq!(walk(code, 12), expected, "{code}");
        }
        let mut expected = vec![ParkUntil, NewSessionFromCheckpoint];
        expected.extend([OtherNode; 7]);
        expected.extend([ParkUntil; 3]);
        assert_eq!(walk("lease.expired", 12), expected);
        // A low disk evicts, moves once, then stops for the owner.
        assert_eq!(
            walk("capacity.disk_low", 4),
            [
                EvictDisk,
                OtherNode,
                OwnerItem(StopClass::Budget),
                OwnerItem(StopClass::Budget)
            ]
        );
        // Quota switches account, then provider, then parks for the reset, and never spends v1's budget.
        assert_eq!(
            walk("quota.window_exhausted", 5),
            [ResumeOtherAccount, OtherProvider, ParkUntil, ParkUntil, ParkUntil]
        );
    }

    // With the flag on, every builtin ladder ends in success, a wait or a stop, inside v1's totals: it is admissible
    // against itself (a ladder without a budget holds only waits and stops), every ladder with an applied remedy has a
    // budget that stops it, the decision keeps v1's label so v1 counts it, and an escalation is a replan, one at most.
    #[test]
    fn every_builtin_ladder_ends_or_is_bounded_inside_v1s_totals() {
        let table = builtin();
        for (class, code) in CODES {
            let ladder = table.ladder_for(*class, code).unwrap();
            let name = format!("{}.{code}", class.as_str());
            admissible(ladder, ladder).unwrap_or_else(|e| panic!("{name}: {e}"));
            let applies = ladder.remedies.iter().any(|r| r.action().is_applied());
            assert!(!applies || ladder.limit > 0, "{name}: an applied remedy needs a budget");
            // Walked far past its end, the ladder has stopped, or waits; never another applied attempt.
            let mut d = v1(RecoveryAction::Retry, "infrastructure", 1);
            let walked = applied(ladder.limit.max(0) as usize + ladder.remedies.len(), "retry");
            assert!(apply_on(table, &mut d, &walked, Some(&name)), "{name}");
            assert!(
                matches!(d.action, RecoveryAction::Stop | RecoveryAction::Wait),
                "{name}: {:?}",
                d.action
            );
            let label = (!unbudgeted(*class, code)).then_some("infrastructure");
            assert_eq!(
                d.budget.as_deref(),
                label,
                "{name}: v1's label, none for quota and capacity"
            );
        }
        // The cases the review named. A busy workspace or a locked one, and a capacity failure in general, no longer
        // move nodes without end: other_node is bounded by the infrastructure budget, then a stop.
        for code in ["capacity.workspace_busy", "workspace.locked", "capacity.node_offline"] {
            let ladder = table
                .ladder_for(code_of(Some(code), "").0, code.split_once('.').unwrap().1)
                .unwrap();
            assert_eq!((ladder.budget.as_str(), ladder.limit), ("infrastructure", 8), "{code}");
            let mut d = v1(RecoveryAction::Failover, "infrastructure", 0);
            assert!(apply_on(table, &mut d, &applied(7, "failover"), Some(code)));
            assert!(
                d.action.is_applied() || d.action == RecoveryAction::Wait,
                "{code}: {:?}",
                d.action
            );
            // After 8 moves the ladder parks (its wait, uncounted) rather than stopping for the owner: waiting for the
            // holder recovers by itself.
            for moves in [8, 20] {
                let mut d = v1(RecoveryAction::Failover, "infrastructure", 0);
                assert!(apply_on(table, &mut d, &applied(moves, "failover"), Some(code)));
                assert_eq!(d.action, RecoveryAction::Wait, "{code} after {moves} moves");
                assert_eq!(ladder.remedies[0], Remedy::ParkUntil, "{code}");
                assert!(d.reason.ends_with(":0"), "{code}: {}", d.reason);
                assert_eq!(d.budget, None, "{code}: capacity spends no v1 budget");
            }
        }
        // A ladder without a wait still stops when its budget is spent: a moved destination after 12 iterations.
        let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
        assert!(apply_on(
            table,
            &mut d,
            &applied(12, "retry"),
            Some("destination.moved")
        ));
        assert_eq!(d.action, RecoveryAction::Stop);
        // A low disk keeps its owner stop however long it ran.
        let mut d = v1(RecoveryAction::Failover, "infrastructure", 0);
        assert!(apply_on(
            table,
            &mut d,
            &applied(8, "failover"),
            Some("capacity.disk_low")
        ));
        assert_eq!(d.action, RecoveryAction::Stop);
        // A low disk evicts, tries one other node, then stops for the owner; its other-node rung is budgeted too.
        let disk = table.ladder_for(FailureClass::Capacity, "disk_low").unwrap();
        assert_eq!((disk.budget.as_str(), disk.limit), ("infrastructure", 8));
        let mut d = v1(RecoveryAction::Failover, "infrastructure", 0);
        assert!(apply_on(
            table,
            &mut d,
            &applied(2, "failover"),
            Some("capacity.disk_low")
        ));
        assert_eq!(d.action, RecoveryAction::Stop);
        // A command failure's ladder is labelled with v1's budget, not `unclassified`, so v1's total of 8 counts it.
        let mut d = v1(RecoveryAction::Retry, "infrastructure", 0);
        assert!(apply_on(table, &mut d, &[], Some("code.command_failed")));
        assert_eq!(
            (d.action, d.budget.as_deref()),
            (RecoveryAction::Retry, Some("infrastructure"))
        );
        // The builtin escalation of a test failure is a replan, and a second replan in the run is a stop.
        let tests_failed = table.ladder_for(FailureClass::Code, "tests_failed").unwrap();
        let rung = tests_failed
            .remedies
            .iter()
            .position(|r| *r == Remedy::EscalateRole)
            .unwrap();
        let mut d = v1(RecoveryAction::Repair, "code", 0);
        assert!(apply_on(
            table,
            &mut d,
            &applied(rung, "repair"),
            Some("code.tests_failed")
        ));
        assert_eq!(
            (d.action, d.budget.as_deref()),
            (RecoveryAction::Replan, Some("replan"))
        );
        let mut d = v1(RecoveryAction::Repair, "code", 1);
        assert!(apply_on(
            table,
            &mut d,
            &applied(rung, "repair"),
            Some("code.tests_failed")
        ));
        assert_eq!((d.action, d.budget.as_deref()), (RecoveryAction::Stop, Some("code")));
    }

    // F3: the stop a ladder makes on its owner decision names the ladder's default, once per lineage; a stop on any
    // other rung (a budget, a login) or a decision that is not a stop names none, and a kit cannot shorten the wait
    // below the first reminder.
    #[test]
    fn an_owner_decision_names_its_default_once_per_lineage() {
        let table = builtin();
        let history = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|_| serde_json::json!({"fingerprint": "fp", "action": "retry", "applied": true}))
                .collect()
        };
        let mut d = decision("model", RecoveryAction::Retry);
        assert!(apply_on(table, &mut d, &history(2), Some("model.refusal")));
        assert_eq!(
            (d.action, d.reason.as_str()),
            (RecoveryAction::Stop, "ladder:model.refusal:2")
        );
        assert_eq!(
            default_for(table, &d, &history(2), Some("model.refusal")),
            Some((Remedy::OtherProvider, 3600))
        );
        assert_eq!(
            default_for(table, &d, &history(2), None),
            None,
            "a ladder needs a reported code"
        );
        let mut taken = history(2);
        taken.push(
            serde_json::json!({"fingerprint": "fp", "action": "retry", "applied": true,
            "reason": "ladder:model.refusal:default"}),
        );
        assert_eq!(
            default_for(table, &d, &taken, Some("model.refusal")),
            None,
            "once per lineage"
        );
        let mut other = taken.clone();
        other[2]["fingerprint"] = serde_json::json!("another");
        assert!(
            default_for(table, &d, &other, Some("model.refusal")).is_some(),
            "another lineage"
        );
        // A spent code budget stops on owner.budget: no default.
        let mut budget = decision("code", RecoveryAction::Repair);
        budget.checkpoint = Some(serde_json::json!({"job_id": "job-1"}));
        assert!(apply_on(table, &mut budget, &history(6), Some("code.tests_failed")));
        assert_eq!(budget.action, RecoveryAction::Stop);
        assert_eq!(
            default_for(table, &budget, &history(6), Some("code.tests_failed")),
            None
        );
        // A kit's default is never taken before the first reminder.
        let quick = parse_variant(
            "[[ladder]]\ncode = \"model.refusal\"\nremedies = [\"new_session_from_checkpoint\", \"other_provider\", \
             \"owner_item:owner.decision\"]\nbudget = \"infrastructure\"\ndefault = \"other_provider\"\ndefault_after_s = 1\n",
        )
        .unwrap();
        assert_eq!(
            default_for(&quick, &d, &history(2), Some("model.refusal")),
            Some((Remedy::OtherProvider, DEFAULT_AFTER_MIN_S))
        );
    }

    // F3: taking the default turns the same stop, decided again, into the default's action with v1's budget label;
    // without a prepared target a failover retries, and a decision that is no longer that stop is left alone.
    #[test]
    fn taking_a_default_applies_its_remedy_only_to_that_stop() {
        let table = builtin();
        let history: Vec<serde_json::Value> = (0..2)
            .map(|_| serde_json::json!({"fingerprint": "fp", "action": "retry", "applied": true}))
            .collect();
        let stopped = || {
            let mut d = decision("model", RecoveryAction::Retry);
            d.budget = Some("infrastructure".into());
            assert!(apply_on(table, &mut d, &history, Some("model.refusal")));
            d
        };
        let mut d = stopped();
        assert!(take_default(
            table,
            &mut d,
            &history,
            Some("model.refusal"),
            Remedy::OtherProvider
        ));
        assert_eq!(d.action, RecoveryAction::Retry, "no target was prepared");
        assert_eq!(d.reason, "ladder:model.refusal:default");
        assert_eq!(d.budget.as_deref(), Some("infrastructure"));
        let mut targeted = stopped();
        targeted.target = Some(super::super::decide::Target {
            worker_id: "worker-b".into(),
            harness: Some("codex".into()),
            stage: "implement".into(),
        });
        assert!(take_default(
            table,
            &mut targeted,
            &history,
            Some("model.refusal"),
            Remedy::OtherProvider
        ));
        assert_eq!(targeted.action, RecoveryAction::Failover);
        // Another remedy than the one offered, or a v1 stop, is not taken.
        let mut wrong = stopped();
        assert!(!take_default(
            table,
            &mut wrong,
            &history,
            Some("model.refusal"),
            Remedy::RepairTurn
        ));
        assert_eq!(wrong.action, RecoveryAction::Stop);
        let mut v1_stop = decision("model", RecoveryAction::Stop);
        v1_stop.reason = "elapsed_budget_exhausted".into();
        assert!(!take_default(
            table,
            &mut v1_stop,
            &history,
            Some("model.refusal"),
            Remedy::OtherProvider
        ));
        assert_eq!(v1_stop.reason, "elapsed_budget_exhausted");
    }

    // F4: a spent code budget is renewed once by half while the failure keeps changing, never past the ceiling; the
    // same failure again, a second renewal, an infrastructure budget already at its ceiling and every other stop are
    // never renewed. The renewal is recorded unapplied and holds every later decision of the run.
    #[test]
    fn a_spent_budget_is_renewed_once_while_the_failure_changes() {
        let spent = |reason: &str| {
            let mut d = decision("code", RecoveryAction::Stop);
            d.reason = reason.into();
            d
        };
        let counted = |fingerprint: &str| {
            serde_json::json!({"run_id": "run-1", "fingerprint": fingerprint, "action": "repair", "budget": "code",
                "applied": true})
        };
        let changed = vec![counted("fp"), counted("older")];
        let d = spent("code_repair_budget_exhausted");
        let renewed = renewal(&d, &changed, 6).expect("renewed");
        assert_eq!(
            renewed,
            Renewal {
                budget: "code".into(),
                key: "max_code_repairs",
                limit: 9
            }
        );
        assert_eq!(
            renewal(&d, &[counted("older"), counted("fp")], 6),
            None,
            "the same failure again"
        );
        let entry = renewal_entry(&d, &renewed);
        assert_eq!(entry["applied"], serde_json::json!(false));
        let mut after = changed.clone();
        after.push(entry);
        assert_eq!(renewal(&d, &after, 9), None, "once");
        assert_eq!(renewed_limits(&after, "run-1").get("max_code_repairs"), Some(&9));
        assert!(renewed_limits(&after, "run-2").is_empty());
        let infra = |fingerprint: &str| {
            serde_json::json!({"run_id": "run-1", "fingerprint": fingerprint, "action": "retry",
                "budget": "infrastructure", "applied": true})
        };
        assert_eq!(
            renewal(&spent("infrastructure_budget_exhausted"), &[infra("older")], 8),
            None,
            "8 is the frozen ceiling"
        );
        assert_eq!(
            renewal(&spent("infrastructure_budget_exhausted"), &[infra("older")], 4).map(|r| r.limit),
            Some(6)
        );
        for other in [
            "cost_budget_exhausted",
            "elapsed_budget_exhausted",
            "replan_budget_exhausted",
        ] {
            assert_eq!(renewal(&spent(other), &changed, 6), None, "{other}");
        }
    }

    // STOP-DEFAULT-UI-01 (F4): the same failure again is still progress when the open review findings fell since the
    // last counted attempt; equal or more findings, a step that counts none, or an unknown step are not.
    #[test]
    fn a_spent_budget_is_renewed_once_while_the_open_review_findings_fall() {
        let mut d = decision("code", RecoveryAction::Stop);
        d.reason = "code_repair_budget_exhausted".into();
        d.job_id = "review-2".into();
        // The last counted repair answered review-1 with the same fingerprint.
        let same = vec![
            serde_json::json!({"run_id": "run-1", "job_id": "review-1", "fingerprint": "fp",
            "action": "repair", "budget": "code", "applied": true}),
        ];
        let review = |n: usize| serde_json::json!({"stage": "review", "result": {"data": {"findings": vec![serde_json::json!({"file": "src/a.rs"}); n]}}});
        assert_eq!(open_findings(&review(3)), Some(3));
        assert_eq!(open_findings(&review(0)), Some(0));
        assert_eq!(
            open_findings(&serde_json::json!({"stage": "test", "result": {"data": {"findings": []}}})),
            None
        );
        assert_eq!(
            open_findings(&serde_json::json!({"stage": "review", "result": {}})),
            None
        );
        let counts = |before: Option<usize>, now: Option<usize>| {
            move |id: &str| match id {
                "review-1" => before,
                "review-2" => now,
                _ => None,
            }
        };
        let fell = renewal_by(&d, &same, 6, &counts(Some(4), Some(1))).expect("the findings fell");
        assert_eq!(fell.limit, 9);
        assert_eq!(renewal_by(&d, &same, 6, &counts(Some(2), Some(2))), None, "as many");
        assert_eq!(renewal_by(&d, &same, 6, &counts(Some(2), Some(3))), None, "more");
        assert_eq!(
            renewal_by(&d, &same, 6, &counts(None, Some(0))),
            None,
            "the earlier step counts none"
        );
        assert_eq!(
            renewal_by(&d, &same, 6, &counts(Some(2), None)),
            None,
            "this step counts none"
        );
        assert_eq!(
            renewal(&d, &same, 6),
            None,
            "without counts the same failure is no progress"
        );
        // Still once: a recorded renewal holds.
        let mut after = same.clone();
        after.push(renewal_entry(&d, &fell));
        assert_eq!(renewal_by(&d, &after, 9, &counts(Some(4), Some(0))), None, "once");
    }

    #[test]
    fn a_kit_cannot_raise_a_budget_past_its_ceiling_or_leave_a_decision_without_a_default() {
        let raised =
            "[budgets]\ncode = 50\n[[class]]\nclass = \"code\"\nremedies = [\"repair_turn\"]\nbudget = \"code\"\n";
        assert_eq!(parse(raised).unwrap().by_class["code"].limit, 10);
        let no_default =
            "[budgets]\n[[class]]\nclass = \"model\"\nremedies = [\"owner_item:owner.decision\"]\nbudget = \"none\"\n";
        assert!(parse(no_default).is_err());
        let seventh =
            "[budgets]\n[[class]]\nclass = \"model\"\nremedies = [\"owner_item:owner.vacation\"]\nbudget = \"none\"\n";
        assert!(parse(seventh).is_err());
    }
}
