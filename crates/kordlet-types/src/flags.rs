//! Feature flags for every behaviour that differs from v1.

use std::collections::BTreeSet;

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
}

/// How a flag's state is carried back to v1 at handback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandbackClass {
    Exact,
    Degrade,
    Park,
}

impl Flag {
    /// The handback class of this flag.
    #[allow(unused)]
    pub fn handback(self) -> HandbackClass {
        todo!()
    }
}

/// The set of flags that are on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags(BTreeSet<Flag>);

impl Flags {
    /// Whether the flag is on.
    #[allow(unused)]
    pub fn on(&self, f: Flag) -> bool {
        todo!()
    }
}
