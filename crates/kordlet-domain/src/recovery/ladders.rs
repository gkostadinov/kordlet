//! Recovery ladders as data (`ARCHITECTURE.md` 4.8). Flag `RecoveryLadders`.
//!
//! For each failure code the policy holds an ordered ladder of remedies with a budget class: code-specific ladders
//! first, then one default per failure class, so every code in `kordlet_types::failure::CODES` has one. The table is
//! the card's kit's [`KIT_FILE`] when a champion layer resolves for it and the file parses ([`apply_on`]), else
//! `kits/builtin/recovery.toml`, compiled in ([`apply`]); either way its budgets are clamped by the frozen ceilings
//! here, when parsed and again when applied, so a kit narrows below them and never above. A ladder ends in
//! success (a remedy that works), a wait (`park_until`), or one of the six owner stops (`owner_item:<class>`); a ladder
//! that ends in an owner decision names the default taken after a bounded wait.
//!
//! [`step`] walks a ladder from the first remedy not yet used for the failure's lineage and maps it to the v1 recovery
//! action the wrapper already performs. Waits consume no budget. [`renew`] is the one policy renewal of a budget
//! while progress is being made.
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

/// The builtin table.
pub fn builtin() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        parse(include_str!("../../../../kits/builtin/recovery.toml")).unwrap_or(Table {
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

/// The next remedy for a failure lineage that has already used `used` rungs (applied remedies; waits are not
/// counted). Past the end of the ladder, its last rung holds (an owner stop, or a wait that keeps waiting).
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

/// [`apply`] by the ladder table `table` (a card's kit's, from [`parse`]): whether a ladder decided, so the caller
/// records the kit only when its table was used. The ceilings hold here too: a ladder's limit is clamped by its budget
/// class's ceiling, and a ladder whose budget class has none leaves v1's decision standing.
pub fn apply_on(
    table: &Table,
    decision: &mut super::decide::RecoveryDecision,
    history: &[serde_json::Value],
    failure_code: Option<&str>,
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
    let used = history
        .iter()
        .filter(|e| e.get("fingerprint").and_then(serde_json::Value::as_str) == Some(decision.fingerprint.as_str()))
        .filter(|e| {
            e.get("action")
                .and_then(serde_json::Value::as_str)
                .and_then(RecoveryAction::parse)
                .is_some_and(RecoveryAction::is_applied)
        })
        .count();
    let next = step(ladder, used);
    let mut action = next.action;
    if action.is_applied() && limit > 0 && used as i64 >= limit {
        action = RecoveryAction::Stop;
    }
    action = match action {
        RecoveryAction::Failover if decision.target.is_none() => RecoveryAction::Retry,
        RecoveryAction::Repair if decision.checkpoint.is_none() => RecoveryAction::Retry,
        other => other,
    };
    decision.action = action;
    decision.budget = Some(ladder.budget.clone());
    decision.reason = format!("ladder:{}.{code}:{}", class.as_str(), next.rung);
    true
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
        // Quota spends no budget and ends waiting for the reset.
        let quota = table.ladder_for(FailureClass::Quota, "window_exhausted").unwrap();
        assert_eq!(quota.limit, 0);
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
        assert_eq!(d.budget.as_deref(), Some("unclassified"));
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
