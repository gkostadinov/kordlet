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

    /// The driver and target an observation of `uri` reads through: any configured target can be observed.
    pub fn observer(&self, uri: &str) -> Result<(&dyn TargetDriver, &TargetSpec), Refusal> {
        self.by_uri
            .get(uri)
            .map(|(driver, target)| (driver.as_ref(), target))
            .ok_or_else(|| Refusal::new(format!("no target {uri} is configured here")))
    }
}

/// The target kinds a custody process's configuration may enroll.
pub const TARGET_KINDS: &[&str] = &["ssh", "hv_node", "device"];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSsh {
    uri: String,
    host: String,
    #[serde(default)]
    read_only: Vec<Vec<String>>,
    #[serde(default)]
    mutating: Vec<Vec<String>>,
    mutating_tier: u8,
    highest_tier: u8,
    #[serde(default)]
    protected_children: Vec<String>,
    blast_radius: String,
    #[serde(default)]
    observe: BTreeMap<String, Vec<String>>,
    facts_ttl_s: i64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHvNode {
    uri: String,
    #[serde(default)]
    resettable: Vec<u32>,
    #[serde(default)]
    controller_host: bool,
    ops: BTreeMap<String, Vec<String>>,
}

/// Builds the targets a custody process's configuration enrolls (`[[custody.targets]]`, private configuration): each
/// entry names its `kind` (one of [`TARGET_KINDS`]) and its profile, with unknown fields refused.
///
/// - `ssh`: `uri`, `host` (an alias of the custody user's ssh configuration, whose keys only that user reads),
///   `read_only` and `mutating` argv prefixes, `mutating_tier` and `highest_tier` (0 to 4, the first not above the
///   second), `protected_children`, `blast_radius`, `observe` (fact name to the argv that prints it; a tier 2 or higher
///   command needs a `boot_id` fact) and `facts_ttl_s`;
/// - `hv_node`: `uri`, `resettable` VM ids, `controller_host`, and the node tool's enrolled argv per operation (`ops`,
///   [`crate::hv::node::CommandHvApi`]);
/// - `device`: the device profile ([`crate::device::profile::DeviceProfile`]).
///
/// Every command runs through `runner`; `stage` is the custody process's private directory hash-pinned artifacts are
/// staged in. Answers the targets and, per target, what the controller classifies its effects by: `{uri, kind,
/// effects}`, and for an SSH host its tier profile (`read_only`, `mutating`, `mutating_tier`, `highest_tier`).
pub fn configured(
    entries: &[serde_json::Value],
    runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
    stage: &std::path::Path,
) -> Result<(Targets, Vec<serde_json::Value>), String> {
    use serde_json::json;
    let mut targets = Targets::new();
    let mut described = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let mut fields = entry
            .as_object()
            .cloned()
            .ok_or_else(|| format!("custody target {i} is not a table"))?;
        let kind = fields
            .remove("kind")
            .and_then(|k| k.as_str().map(str::to_string))
            .filter(|k| TARGET_KINDS.contains(&k.as_str()))
            .ok_or_else(|| format!("custody target {i} names no kind of {}", TARGET_KINDS.join(", ")))?;
        let body = serde_json::Value::Object(fields);
        let bad = |e: serde_json::Error| format!("custody target {i} ({kind}): {e}");
        let (driver, uri, tiers): (std::sync::Arc<dyn TargetDriver>, String, serde_json::Value) = match kind.as_str() {
            "ssh" => {
                let raw: RawSsh = serde_json::from_value(body).map_err(bad)?;
                if raw.highest_tier > 4 || raw.mutating_tier > raw.highest_tier || raw.facts_ttl_s <= 0 {
                    return Err(format!(
                        "custody target {i}: the tiers are 0 to 4, the mutating one not above the highest, and \
                         facts_ttl_s is positive"
                    ));
                }
                let tiers = json!({"read_only": raw.read_only, "mutating": raw.mutating,
                    "mutating_tier": raw.mutating_tier, "highest_tier": raw.highest_tier});
                let profile = crate::ssh::SshProfile {
                    host: raw.host,
                    uri: raw.uri.clone(),
                    read_only: raw.read_only,
                    mutating: raw.mutating,
                    mutating_tier: raw.mutating_tier,
                    highest_tier: raw.highest_tier,
                    protected_children: raw.protected_children,
                    blast_radius: raw.blast_radius,
                    observe: raw.observe.into_iter().collect(),
                    facts_ttl_s: raw.facts_ttl_s,
                };
                (
                    std::sync::Arc::new(crate::ssh::SshHost::new(profile, runner.clone())),
                    raw.uri,
                    tiers,
                )
            }
            "hv_node" => {
                let raw: RawHvNode = serde_json::from_value(body).map_err(bad)?;
                let api = crate::hv::node::CommandHvApi::new(runner.clone(), raw.ops)
                    .map_err(|e| format!("custody target {i}: {e}"))?;
                let profile = crate::hv::node::HvProfile {
                    uri: raw.uri.clone(),
                    resettable: raw.resettable,
                    controller_host: raw.controller_host,
                };
                (
                    std::sync::Arc::new(crate::hv::node::HvNode::new(
                        profile,
                        std::sync::Arc::new(api),
                        stage.to_path_buf(),
                    )),
                    raw.uri,
                    serde_json::Value::Null,
                )
            }
            _ => {
                let profile: crate::device::profile::DeviceProfile = serde_json::from_value(body).map_err(bad)?;
                let uri = profile.uri.clone();
                (
                    std::sync::Arc::new(crate::device::serial::DeviceTarget::new(
                        profile,
                        runner.clone(),
                        stage.to_path_buf(),
                    )),
                    uri,
                    serde_json::Value::Null,
                )
            }
        };
        let effects = driver.manifest().effects.clone();
        targets
            .add(driver, TargetSpec { uri: uri.clone() })
            .map_err(|r| format!("custody target {i}: {}", r.reason))?;
        let mut d = json!({"uri": uri, "kind": kind, "effects": effects});
        if !tiers.is_null() {
            d["tiers"] = tiers;
        }
        described.push(d);
    }
    Ok((targets, described))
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

    // The custody configuration's targets build their drivers: an SSH host (with the tier profile the controller
    // classifies by), a hypervisor node over its enrolled tool, a device; an unknown kind, an unknown field, unsound
    // tiers, a node tool without an inventory and a device whose URI does not name its serial are refused; any target
    // is observable, while an effect resolves only where its driver plans it.
    #[test]
    fn the_custody_configuration_builds_each_targets_driver() {
        let runner: Arc<dyn kordlet_proc::run::Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let stage = std::path::Path::new("/var/kordlet/fx/stage");
        let ssh = serde_json::json!({"kind": "ssh", "uri": "ssh:lab:host-a", "host": "host-a",
            "read_only": [["uptime"]], "mutating": [["systemctl", "restart"]], "mutating_tier": 2, "highest_tier": 3,
            "blast_radius": "host", "observe": {"boot_id": ["cat", "/proc/sys/kernel/random/boot_id"]},
            "facts_ttl_s": 300});
        let node = serde_json::json!({"kind": "hv_node", "uri": "hv:lab:node:n1", "resettable": [101],
            "ops": {"inventory": ["nodetool", "list"], "start": ["nodetool", "start", "{vmid}"]}});
        let device = serde_json::json!({"kind": "device", "uri": "device:lab:board:SN42", "port": "/dev/ttyUSB0",
            "serial": "SN42", "blast_radius": "bench", "read_identity": ["devtool", "id", "{port}"],
            "flash": ["devtool", "flash", "{port}", "{file}"], "dispatch": [], "read_firmware": ["devtool", "fw"]});
        let (targets, described) =
            configured(&[ssh.clone(), node.clone(), device.clone()], runner.clone(), stage).unwrap();
        assert_eq!(
            targets.uris(),
            ["device:lab:board:SN42", "hv:lab:node:n1", "ssh:lab:host-a"]
        );
        assert_eq!(described[0]["tiers"]["mutating_tier"], 2);
        assert_eq!(described[0]["effects"], serde_json::json!(["ssh.exec", "probe.read"]));
        assert!(described[1].get("tiers").is_none());
        assert!(targets.resolve("hv:lab:node:n1", "vm.start").is_ok());
        assert!(targets.resolve("hv:lab:node:n1", "ssh.exec").is_err());
        assert!(targets.observer("device:lab:board:SN42").is_ok());
        assert!(targets.observer("ssh:lab:host-b").is_err());
        let with = |mut v: serde_json::Value, k: &str, x: serde_json::Value| {
            v[k] = x;
            v
        };
        for bad in [
            with(ssh.clone(), "kind", serde_json::json!("ftp")),
            with(ssh.clone(), "extra", serde_json::json!(1)),
            with(ssh.clone(), "mutating_tier", serde_json::json!(4)),
            with(ssh.clone(), "host", serde_json::json!("-oProxyCommand=x")),
            with(node.clone(), "ops", serde_json::json!({"start": ["nodetool"]})),
            with(device.clone(), "uri", serde_json::json!("device:lab:board:SN43")),
        ] {
            assert!(
                configured(std::slice::from_ref(&bad), runner.clone(), stage).is_err(),
                "{bad}"
            );
        }
        assert!(
            configured(&[ssh.clone(), ssh], runner, stage).is_err(),
            "a target is configured once"
        );
    }
}
