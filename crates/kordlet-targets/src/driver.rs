//! The target driver contract: plan purely, observe, perform once (`ARCHITECTURE.md` 8.2, P8-05).
//!
//! A driver plans an effect without touching the target (preconditions, steps, postconditions, rollback), observes
//! facts, and performs one step at a time, once: it never retries, and an answer it did not get is
//! [`Outcome::Unknown`], which the caller resolves by observing, never by sending again. A dry run sends nothing.

use std::collections::BTreeMap;

use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, FailureCode};

use crate::facts::{Expect, Facts};

/// A refusal with the reason in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub reason: String,
}

impl Refusal {
    pub fn new(reason: impl Into<String>) -> Refusal {
        Refusal { reason: reason.into() }
    }
}

/// What a driver can do: its kind and the effect types it plans.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetManifest {
    pub kind: String,
    pub effects: Vec<String>,
}

/// One configured target.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetSpec {
    pub uri: String,
}

/// A requested effect.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectRequest {
    pub effect_type: String,
    pub target: String,
    /// For exec effects: the command, as an argv.
    pub argv: Vec<String>,
    /// Typed parameters (an image or job file and its sha256, a mode): the payload's `params`.
    pub params: serde_json::Value,
    /// Observations that prove the effect.
    pub expect: Vec<Expect>,
    /// The protected children as observed before the effect (`protected:<child>` facts).
    pub protected_baseline: BTreeMap<String, String>,
    /// The time and the target's current boot id, for the freshness of the facts.
    pub now_us: i64,
    pub boot_id: String,
    /// Plan the effect, send nothing.
    pub dry_run: bool,
}

/// One step of a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub effect_type: String,
    pub target: String,
    pub argv: Vec<String>,
    /// A structured script piped on standard input, never built into a remote shell string.
    pub stdin: Option<String>,
    pub dry_run: bool,
}

/// Preconditions, steps, postconditions and rollback of an effect.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectPlan {
    /// The tier the target's profile gives the effect (0 to 4).
    pub tier: u8,
    pub preconditions: Vec<Expect>,
    pub steps: Vec<PlanStep>,
    pub postconditions: Vec<Expect>,
    pub rollback: Vec<PlanStep>,
}

/// Whether a step's outcome is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing was sent (a dry run).
    NotSent,
    /// The target answered with this exit code.
    Exited(i32),
    /// The step may or may not have happened: observe, never resend.
    Unknown,
}

/// The acknowledgement of a performed step.
#[derive(Debug, Clone, PartialEq)]
pub struct Ack {
    pub outcome: Outcome,
    /// The sha256 of what the step printed.
    pub stdout_sha256: Option<String>,
}

/// One kind of target, such as an SSH host or a hypervisor.
pub trait TargetDriver: Send + Sync {
    fn manifest(&self) -> &TargetManifest;
    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal>;
    /// Pure: preconditions, steps, postconditions and rollback.
    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal>;
    /// Pure.
    fn refusal(&self, effect: &EffectRequest, facts: &Facts) -> Option<Refusal>;
    fn observe<'a>(&'a self, g: &'a LiveGrant, target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>>;
    /// Sends once and never retries.
    fn perform<'a>(&'a self, g: &'a LiveGrant, step: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>>;
}
