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

/// The targets one custody process can act on: each configured target with the driver its private profile built.
///
/// An effect reaches a driver only through [`Targets::resolve`], which refuses a target nobody configured and an effect
/// type the target's driver does not plan, so a permit for an unknown target or a catalogue type the driver lacks
/// never reaches `perform`. Targets are added once, each checked by its driver ([`TargetDriver::validate`]).
#[derive(Default)]
pub struct Targets {
    by_uri: BTreeMap<String, (std::sync::Arc<dyn TargetDriver>, TargetSpec)>,
}

impl std::fmt::Debug for Targets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Targets")
            .field("targets", &self.by_uri.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Targets {
    pub fn new() -> Targets {
        Targets::default()
    }

    /// Adds one target and its driver. Refused when the driver does not accept the target or the URI is taken.
    pub fn add(&mut self, driver: std::sync::Arc<dyn TargetDriver>, target: TargetSpec) -> Result<(), Refusal> {
        driver.validate(&target)?;
        if self.by_uri.contains_key(&target.uri) {
            return Err(Refusal::new(format!("the target {} is configured twice", target.uri)));
        }
        self.by_uri.insert(target.uri.clone(), (driver, target));
        Ok(())
    }

    /// The configured target URIs, sorted.
    pub fn uris(&self) -> Vec<&str> {
        self.by_uri.keys().map(String::as_str).collect()
    }

    /// The driver and target an effect of `effect_type` on `uri` runs through.
    pub fn resolve(&self, uri: &str, effect_type: &str) -> Result<(&dyn TargetDriver, &TargetSpec), Refusal> {
        let (driver, target) = self
            .by_uri
            .get(uri)
            .ok_or_else(|| Refusal::new(format!("no target {uri} is configured here")))?;
        if !driver.manifest().effects.iter().any(|e| e == effect_type) {
            return Err(Refusal::new(format!(
                "the {} driver of {uri} does not plan {effect_type}",
                driver.manifest().kind
            )));
        }
        Ok((driver.as_ref(), target))
    }
}

impl Outcome {
    /// Whether the caller must observe the target before anything else happens (the answer was lost).
    pub fn needs_observation(self) -> bool {
        self == Outcome::Unknown
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A driver of one target that plans `probe.read` and `ssh.exec`; it never sends anything.
    struct Stub {
        manifest: TargetManifest,
        uri: String,
    }

    impl Stub {
        fn new(uri: &str) -> Arc<Stub> {
            Arc::new(Stub {
                manifest: TargetManifest {
                    kind: "stub".into(),
                    effects: vec!["probe.read".into(), "ssh.exec".into()],
                },
                uri: uri.into(),
            })
        }
    }

    impl TargetDriver for Stub {
        fn manifest(&self) -> &TargetManifest {
            &self.manifest
        }
        fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
            (target.uri == self.uri)
                .then_some(())
                .ok_or_else(|| Refusal::new("the target is not this stub's"))
        }
        fn plan(&self, _: &EffectRequest, _: &Facts) -> Result<EffectPlan, Refusal> {
            Err(Refusal::new("a stub plans nothing"))
        }
        fn refusal(&self, _: &EffectRequest, _: &Facts) -> Option<Refusal> {
            None
        }
        fn observe<'a>(&'a self, _: &'a LiveGrant, _: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
            unreachable!("never observed in these tests")
        }
        fn perform<'a>(&'a self, _: &'a LiveGrant, _: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
            unreachable!("never performed in these tests")
        }
    }

    fn spec(uri: &str) -> TargetSpec {
        TargetSpec { uri: uri.into() }
    }

    // A target is reachable only when configured, once, accepted by its driver, and for an effect its driver plans.
    #[test]
    fn an_effect_resolves_only_to_a_configured_target_whose_driver_plans_it() {
        let mut targets = Targets::new();
        targets
            .add(Stub::new("host:lab:host-a"), spec("host:lab:host-a"))
            .unwrap();
        assert_eq!(
            targets.add(Stub::new("host:lab:host-a"), spec("host:lab:host-a")),
            Err(Refusal::new("the target host:lab:host-a is configured twice"))
        );
        assert_eq!(
            targets.add(Stub::new("host:lab:host-b"), spec("host:lab:worker-1")),
            Err(Refusal::new("the target is not this stub's"))
        );
        assert_eq!(targets.uris(), ["host:lab:host-a"]);
        let (driver, target) = targets.resolve("host:lab:host-a", "ssh.exec").unwrap();
        assert_eq!(
            (driver.manifest().kind.as_str(), target.uri.as_str()),
            ("stub", "host:lab:host-a")
        );
        assert_eq!(
            targets.resolve("host:lab:host-a", "vm.start").err(),
            Some(Refusal::new(
                "the stub driver of host:lab:host-a does not plan vm.start"
            ))
        );
        assert_eq!(
            targets.resolve("host:lab:worker-1", "ssh.exec").err(),
            Some(Refusal::new("no target host:lab:worker-1 is configured here"))
        );
    }

    // Only a lost answer sends the caller to observation; a dry run and an exit code are known outcomes.
    #[test]
    fn only_an_unknown_outcome_needs_observation() {
        assert!(Outcome::Unknown.needs_observation());
        assert!(!Outcome::NotSent.needs_observation());
        assert!(!Outcome::Exited(0).needs_observation());
        assert!(!Outcome::Exited(255).needs_observation());
    }
}
