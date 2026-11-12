//! The target driver contract: plan purely, observe, perform once.

use kordlet_net::LiveGrant;
use kordlet_types::{BoxFut, FailureCode};

use crate::facts::Facts;

/// A refusal with the reason in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub reason: String,
}

/// What a driver can do.
#[derive(Debug, Clone)]
pub struct TargetManifest;

/// One configured target.
#[derive(Debug, Clone)]
pub struct TargetSpec;

/// A requested effect.
#[derive(Debug, Clone)]
pub struct EffectRequest;

/// Preconditions, steps, postconditions and rollback of an effect.
#[derive(Debug, Clone)]
pub struct EffectPlan;

/// One step of a plan.
#[derive(Debug, Clone)]
pub struct PlanStep;

/// The acknowledgement of a performed step.
#[derive(Debug, Clone)]
pub struct Ack;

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
