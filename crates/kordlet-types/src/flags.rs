//! Feature flags for every behaviour that differs from v1. A frozen safety surface.
//!
//! Until a flag says otherwise the Rust controller behaves exactly as v1 ("parity mode"). Every deliberate
//! difference is a flag here, off by default, and each flag has a handback class that says how its state is carried
//! back if the fleet returns to v1:
//!
//! * `Exact`: v1 can represent everything the flag produces.
//! * `Degrade`: the handback maps the flag's states to the nearest v1 state (for example a parked run becomes a
//!   blocked run with the wait's reason).
//! * `Park`: v2-only work is parked and stays in the Rust journal.
//!
//! Names are forward compatible: a later release may add a flag, so a stored list of flag names that holds a name
//! this release does not know is not an error. [`Flags`] deserialisation ignores such names, and
//! [`Flags::from_names`] returns them so the caller can report them.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// A flag that guards one behaviour difference from v1. All flags are off by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Flag {
    WaitsStops,
    RecoveryLadders,
    ActiveTimeBudget,
    EffectReconcile,
    LandingTrain,
    R1DeployNeedsLandedProof,
    R2UnknownCostBlocks,
    R5TerminalPermissionDefault,
    LinkV2,
    Slots,
    RestartGrace,
    PartitionGrace,
    LeadSession,
    ParallelGates,
    QuotaDispatch,
    RoutedPermissionPrompts,
    EnvAllowlist,
    TokenDeltas,
    SteerLimit,
    WarmWorktrees,
    WorkflowTemplates,
    MemoryBriefs,
    StallWatchdog,
    TimeLedger,
    PlanDedupe,
    RoleRouting,
    /// An implementation whose head is still its base is not a completed change: the step fails instead of going on
    /// to test and review its unchanged base (the incident regression set's `unchanged-base`).
    ChangeRequired,
}

/// How a flag's state is carried back to v1 at handback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandbackClass {
    Exact,
    Degrade,
    Park,
}

impl HandbackClass {
    /// The name: `exact`, `degrade` or `park`.
    pub const fn as_str(self) -> &'static str {
        match self {
            HandbackClass::Exact => "exact",
            HandbackClass::Degrade => "degrade",
            HandbackClass::Park => "park",
        }
    }
}

impl Flag {
    /// Every flag, in declaration order.
    pub const ALL: [Flag; 27] = [
        Flag::WaitsStops,
        Flag::RecoveryLadders,
        Flag::ActiveTimeBudget,
        Flag::EffectReconcile,
        Flag::LandingTrain,
        Flag::R1DeployNeedsLandedProof,
        Flag::R2UnknownCostBlocks,
        Flag::R5TerminalPermissionDefault,
        Flag::LinkV2,
        Flag::Slots,
        Flag::RestartGrace,
        Flag::PartitionGrace,
        Flag::LeadSession,
        Flag::ParallelGates,
        Flag::QuotaDispatch,
        Flag::RoutedPermissionPrompts,
        Flag::EnvAllowlist,
        Flag::TokenDeltas,
        Flag::SteerLimit,
        Flag::WarmWorktrees,
        Flag::WorkflowTemplates,
        Flag::MemoryBriefs,
        Flag::StallWatchdog,
        Flag::TimeLedger,
        Flag::PlanDedupe,
        Flag::RoleRouting,
        Flag::ChangeRequired,
    ];

    /// The handback class of this flag.
    pub const fn handback(self) -> HandbackClass {
        use HandbackClass::{Degrade, Exact, Park};
        match self {
            Flag::WaitsStops => Degrade,
            Flag::RecoveryLadders => Exact,
            Flag::ActiveTimeBudget => Degrade,
            Flag::EffectReconcile => Exact,
            Flag::LandingTrain => Degrade,
            Flag::R1DeployNeedsLandedProof | Flag::R2UnknownCostBlocks | Flag::R5TerminalPermissionDefault => Exact,
            Flag::LinkV2 | Flag::Slots | Flag::RestartGrace | Flag::PartitionGrace => Exact,
            Flag::LeadSession | Flag::ParallelGates => Degrade,
            Flag::QuotaDispatch => Degrade,
            Flag::RoutedPermissionPrompts | Flag::EnvAllowlist | Flag::TokenDeltas | Flag::SteerLimit => Exact,
            Flag::WarmWorktrees | Flag::StallWatchdog | Flag::TimeLedger => Exact,
            // The brief rides only on the claim reply (`memory: {retrieval_id, text}`), never in a journaled step,
            // and `memory.db` with its retrievals stays beside the journal: no row v1 reads differs.
            Flag::MemoryBriefs => Exact,
            Flag::PlanDedupe => Degrade,
            // v1 picks a card's reviewer against the card's assigned harness, not the one a routed implementation ran
            // on: the handback aligns the assignee with that implementation (`mirror_map::routing`).
            Flag::RoleRouting => Degrade,
            Flag::WorkflowTemplates => Park,
            // An implementation that left its base unchanged is recorded as a failed implement step with a v1 reason
            // and category (`no_source_change`, `code`): a row v1 writes itself for any failed implementation.
            Flag::ChangeRequired => Exact,
        }
    }

    /// Whether the handback is refused while a precondition does not hold. For the worker link and lease flags it
    /// is refused while any attempt is `disconnected` or `suspended`, and a Rust worker holding several attempts
    /// drains to one before it takes new work.
    pub const fn handback_has_precondition(self) -> bool {
        matches!(
            self,
            Flag::LinkV2 | Flag::Slots | Flag::RestartGrace | Flag::PartitionGrace
        )
    }

    /// The configuration and journal name, lower snake case (`waits_stops`, `r1_deploy_needs_landed_proof`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Flag::WaitsStops => "waits_stops",
            Flag::RecoveryLadders => "recovery_ladders",
            Flag::ActiveTimeBudget => "active_time_budget",
            Flag::EffectReconcile => "effect_reconcile",
            Flag::LandingTrain => "landing_train",
            Flag::R1DeployNeedsLandedProof => "r1_deploy_needs_landed_proof",
            Flag::R2UnknownCostBlocks => "r2_unknown_cost_blocks",
            Flag::R5TerminalPermissionDefault => "r5_terminal_permission_default",
            Flag::LinkV2 => "link_v2",
            Flag::Slots => "slots",
            Flag::RestartGrace => "restart_grace",
            Flag::PartitionGrace => "partition_grace",
            Flag::LeadSession => "lead_session",
            Flag::ParallelGates => "parallel_gates",
            Flag::QuotaDispatch => "quota_dispatch",
            Flag::RoutedPermissionPrompts => "routed_permission_prompts",
            Flag::EnvAllowlist => "env_allowlist",
            Flag::TokenDeltas => "token_deltas",
            Flag::SteerLimit => "steer_limit",
            Flag::WarmWorktrees => "warm_worktrees",
            Flag::WorkflowTemplates => "workflow_templates",
            Flag::MemoryBriefs => "memory_briefs",
            Flag::StallWatchdog => "stall_watchdog",
            Flag::TimeLedger => "time_ledger",
            Flag::PlanDedupe => "plan_dedupe",
            Flag::RoleRouting => "role_routing",
            Flag::ChangeRequired => "change_required",
        }
    }
}

impl fmt::Display for Flag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A name that is not a flag.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown flag {0:?}")]
pub struct UnknownFlag(pub String);

impl FromStr for Flag {
    type Err = UnknownFlag;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Flag::ALL
            .into_iter()
            .find(|f| f.as_str() == s)
            .ok_or_else(|| UnknownFlag(s.to_string()))
    }
}

impl serde::Serialize for Flag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for Flag {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.parse().map_err(serde::de::Error::custom)
    }
}

/// The set of flags that are on. The default is the empty set: parity mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags(BTreeSet<Flag>);

impl Flags {
    /// Parity mode: every flag off.
    pub fn none() -> Self {
        Flags(BTreeSet::new())
    }

    /// Whether the flag is on.
    pub fn on(&self, f: Flag) -> bool {
        self.0.contains(&f)
    }

    /// Turns a flag on or off.
    pub fn set(&mut self, f: Flag, on: bool) {
        if on {
            self.0.insert(f);
        } else {
            self.0.remove(&f);
        }
    }

    /// The flags that are on, in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = Flag> + '_ {
        self.0.iter().copied()
    }

    /// Whether no flag is on (parity mode).
    pub fn is_parity(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<Flag> for Flags {
    fn from_iter<I: IntoIterator<Item = Flag>>(iter: I) -> Self {
        Flags(iter.into_iter().collect())
    }
}

/// Serialised as the sorted list of the names of the flags that are on.
impl serde::Serialize for Flags {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut names: Vec<&str> = self.0.iter().map(|f| f.as_str()).collect();
        names.sort_unstable();
        names.serialize(serializer)
    }
}

impl Flags {
    /// The flags named in `names`, and the names that are not flags of this release (a newer release's flags),
    /// in the order given. Unknown names are left out of the set, never an error.
    pub fn from_names<'a, I: IntoIterator<Item = &'a str>>(names: I) -> (Flags, Vec<String>) {
        let mut flags = Flags::none();
        let mut unknown = Vec::new();
        for name in names {
            match name.parse::<Flag>() {
                Ok(f) => flags.set(f, true),
                Err(UnknownFlag(n)) => unknown.push(n),
            }
        }
        (flags, unknown)
    }
}

/// Reads a list of flag names. A name this release does not know is ignored (see [`Flags::from_names`] to report
/// it), so settings written by a newer release still load.
impl<'de> serde::Deserialize<'de> for Flags {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(deserializer)?;
        Ok(Flags::from_names(names.iter().map(String::as_str)).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The handback table, pinned flag by flag.
    #[test]
    fn handback_classes_are_frozen() {
        let expected = [
            ("waits_stops", "degrade"),
            ("recovery_ladders", "exact"),
            ("active_time_budget", "degrade"),
            ("effect_reconcile", "exact"),
            ("landing_train", "degrade"),
            ("r1_deploy_needs_landed_proof", "exact"),
            ("r2_unknown_cost_blocks", "exact"),
            ("r5_terminal_permission_default", "exact"),
            ("link_v2", "exact"),
            ("slots", "exact"),
            ("restart_grace", "exact"),
            ("partition_grace", "exact"),
            ("lead_session", "degrade"),
            ("parallel_gates", "degrade"),
            ("quota_dispatch", "degrade"),
            ("routed_permission_prompts", "exact"),
            ("env_allowlist", "exact"),
            ("token_deltas", "exact"),
            ("steer_limit", "exact"),
            ("warm_worktrees", "exact"),
            ("workflow_templates", "park"),
            ("memory_briefs", "exact"),
            ("stall_watchdog", "exact"),
            ("time_ledger", "exact"),
            ("plan_dedupe", "degrade"),
            ("role_routing", "degrade"),
            ("change_required", "exact"),
        ];
        let actual: Vec<(&str, &str)> = Flag::ALL.iter().map(|f| (f.as_str(), f.handback().as_str())).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn preconditions() {
        let with: Vec<Flag> = Flag::ALL
            .into_iter()
            .filter(|f| f.handback_has_precondition())
            .collect();
        assert_eq!(
            with,
            [Flag::LinkV2, Flag::Slots, Flag::RestartGrace, Flag::PartitionGrace]
        );
    }

    #[test]
    fn names_round_trip_and_are_unique() {
        let names: BTreeSet<&str> = Flag::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(names.len(), Flag::ALL.len());
        for f in Flag::ALL {
            assert_eq!(f.as_str().parse::<Flag>(), Ok(f));
            assert_eq!(f.to_string(), f.as_str());
        }
        assert!("waitsStops".parse::<Flag>().is_err());
    }

    #[test]
    fn default_is_parity() {
        let flags = Flags::default();
        assert!(flags.is_parity());
        assert!(Flag::ALL.iter().all(|f| !flags.on(*f)));
    }

    #[test]
    fn set_and_serde() {
        let mut flags = Flags::none();
        flags.set(Flag::TimeLedger, true);
        flags.set(Flag::WaitsStops, true);
        assert!(flags.on(Flag::TimeLedger) && !flags.on(Flag::Slots));
        assert_eq!(
            serde_json::to_string(&flags).unwrap(),
            r#"["time_ledger","waits_stops"]"#
        );
        let back: Flags = serde_json::from_str(r#"["waits_stops","time_ledger"]"#).unwrap();
        assert_eq!(back, flags);
        let newer: Flags = serde_json::from_str(r#"["no_such_flag","slots"]"#).unwrap();
        assert_eq!(newer.iter().collect::<Vec<_>>(), [Flag::Slots]);
        assert_eq!(
            Flags::from_names(["slots", "no_such_flag"]),
            ([Flag::Slots].into_iter().collect(), vec!["no_such_flag".to_string()])
        );
        assert!(serde_json::from_str::<Flags>(r#"[1]"#).is_err());
        flags.set(Flag::TimeLedger, false);
        assert_eq!(flags.iter().collect::<Vec<_>>(), [Flag::WaitsStops]);
    }
}
