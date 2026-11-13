//! The hypervisor node target (`ARCHITECTURE.md` 8.2, P8-06).
//!
//! A closed catalogue over the node's API ([`HvApi`]): inventory, snapshot, `vm.start`, `vm.shutdown_synced` (the
//! guest agent syncs and shuts down), `vm.reset_guarded`, `disk.write_image{sha256}` (the image's hash asserted before
//! the write and read back after it), console capture and `host.reboot` (tier 3, and controller-affecting when the
//! controller runs on that host). Every effect takes typed parameters; nothing builds a command from text.
//!
//! A dead guest agent yields `unknown`, then observation, then the guarded VM-only reset path: a reset is planned only
//! when the observed agent state is `dead` and the VM is one the profile allows to be reset (the grant's targets),
//! never as a blind retry. Guest and host identity in observations (VM names, UUIDs, MAC addresses) is evidence the
//! receipts keep and exports mask (`kordlet_types::receipt::without_identity`).

use std::sync::Arc;

use kordlet_net::LiveGrant;
use kordlet_types::BoxFut;
use kordlet_types::failure::{FailureClass, FailureCode};
use serde_json::Value;

use crate::driver::{
    Ack, EffectPlan, EffectRequest, Outcome, PlanStep, Refusal, TargetDriver, TargetManifest, TargetSpec,
};
use crate::facts::{Expect, Facts};

/// The node's API, as the driver uses it (the real one over the hypervisor's API; a fake in tests).
pub trait HvApi: Send + Sync {
    /// `(vmid, state, agent)` of every VM: state `running`/`stopped`, agent `ok`/`dead`/`none`.
    fn inventory(&self) -> Result<Vec<(u32, String, String)>, String>;
    fn start(&self, vmid: u32) -> Result<(), String>;
    /// Asks the guest agent to sync and shut down; `Err` when the agent does not answer.
    fn shutdown_synced(&self, vmid: u32) -> Result<(), String>;
    fn reset(&self, vmid: u32) -> Result<(), String>;
    fn snapshot(&self, vmid: u32, name: &str) -> Result<(), String>;
    fn write_image(&self, vmid: u32, disk: &str, image: &str) -> Result<(), String>;
    fn disk_sha256(&self, vmid: u32, disk: &str) -> Result<String, String>;
    fn console(&self, vmid: u32) -> Result<String, String>;
    fn reboot_host(&self) -> Result<(), String>;
}

/// What the node profile declares.
#[derive(Debug, Clone, PartialEq)]
pub struct HvProfile {
    pub uri: String,
    /// VMs a guarded reset may touch.
    pub resettable: Vec<u32>,
    /// Whether the controller runs on this host (a reboot then needs a pre-signed permit and a local receipt).
    pub controller_host: bool,
}

/// A hypervisor node.
pub struct HvNode {
    pub profile: HvProfile,
    api: Arc<dyn HvApi>,
    manifest: TargetManifest,
}

/// The effect types of the node.
pub const NODE_EFFECTS: &[&str] = &[
    "probe.inventory",
    "vm.snapshot",
    "vm.start",
    "vm.shutdown_synced",
    "vm.reset_guarded",
    "disk.write_image",
    "probe.console",
    "host.reboot",
];

fn vmid(params: &Value) -> Option<u32> {
    params
        .get("vmid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

impl HvNode {
    pub fn new(profile: HvProfile, api: Arc<dyn HvApi>) -> HvNode {
        HvNode {
            profile,
            api,
            manifest: TargetManifest {
                kind: "hv_node".into(),
                effects: NODE_EFFECTS.iter().map(|e| e.to_string()).collect(),
            },
        }
    }

    /// The tier of an effect on this node.
    pub fn tier_of(effect_type: &str) -> u8 {
        match effect_type {
            "probe.inventory" | "probe.console" => 0,
            "vm.snapshot" => 1,
            "vm.start" | "vm.shutdown_synced" | "vm.reset_guarded" => 2,
            _ => 3,
        }
    }

    /// Whether a reboot of this host affects the controller.
    pub fn controller_affecting(&self, effect_type: &str) -> bool {
        effect_type == "host.reboot" && self.profile.controller_host
    }
}

fn step(effect: &EffectRequest, op: &str, args: &[String]) -> PlanStep {
    let mut argv = vec!["hv".to_string(), op.to_string()];
    argv.extend(args.iter().cloned());
    PlanStep {
        effect_type: effect.effect_type.clone(),
        target: effect.target.clone(),
        argv,
        stdin: None,
        dry_run: effect.dry_run,
    }
}

impl TargetDriver for HvNode {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        (target.uri == self.profile.uri)
            .then_some(())
            .ok_or_else(|| Refusal::new("the target is not this node"))
    }

    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal> {
        if !self.manifest.effects.contains(&effect.effect_type) {
            return Err(Refusal::new("the node's catalogue has no such effect"));
        }
        if !effect.argv.is_empty() {
            return Err(Refusal::new("node effects take typed parameters, never a command"));
        }
        let tier = Self::tier_of(&effect.effect_type);
        let p = &effect.params;
        let need_vm = || vmid(p).ok_or_else(|| Refusal::new("the effect names no vmid"));
        let (steps, pre, post) = match effect.effect_type.as_str() {
            "probe.inventory" => (vec![step(effect, "inventory", &[])], vec![], vec![]),
            "probe.console" => {
                let v = need_vm()?;
                (vec![step(effect, "console", &[v.to_string()])], vec![], vec![])
            }
            "vm.snapshot" => {
                let v = need_vm()?;
                let name = p.get("name").and_then(Value::as_str).unwrap_or("kordlet");
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    return Err(Refusal::new("a snapshot name is letters, digits, '-' and '_'"));
                }
                (
                    vec![step(effect, "snapshot", &[v.to_string(), name.to_string()])],
                    vec![],
                    vec![],
                )
            }
            "vm.start" => {
                let v = need_vm()?;
                let post = vec![Expect {
                    key: format!("vm:{v}"),
                    equals: Some("running".into()),
                }];
                (vec![step(effect, "start", &[v.to_string()])], vec![], post)
            }
            "vm.shutdown_synced" => {
                let v = need_vm()?;
                let pre = vec![Expect {
                    key: format!("agent:{v}"),
                    equals: Some("ok".into()),
                }];
                let post = vec![Expect {
                    key: format!("vm:{v}"),
                    equals: Some("stopped".into()),
                }];
                (vec![step(effect, "shutdown_synced", &[v.to_string()])], pre, post)
            }
            "vm.reset_guarded" => {
                let v = need_vm()?;
                if !self.profile.resettable.contains(&v) {
                    return Err(Refusal::new("this VM is outside the guarded reset's targets"));
                }
                // Only the guarded path: the agent was observed dead; never a blind retry of a shutdown.
                if !effect.dry_run && facts.get(&format!("agent:{v}")) != Some("dead") {
                    return Err(Refusal::new(
                        "a guarded reset follows only an observed dead guest agent",
                    ));
                }
                let pre = vec![Expect {
                    key: format!("agent:{v}"),
                    equals: Some("dead".into()),
                }];
                (vec![step(effect, "reset", &[v.to_string()])], pre, vec![])
            }
            "disk.write_image" => {
                let v = need_vm()?;
                let disk = p.get("disk").and_then(Value::as_str).unwrap_or("");
                let image = p.get("image").and_then(Value::as_str).unwrap_or("");
                let sha = p.get("sha256").and_then(Value::as_str).unwrap_or("");
                if disk.is_empty() || !disk.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    return Err(Refusal::new("the effect names no disk"));
                }
                // The image's hash is asserted before any traffic.
                let bytes = std::fs::read(image).map_err(|_| Refusal::new("the image cannot be read"))?;
                if kordlet_types::hash::sha256_hex(&bytes) != sha {
                    return Err(Refusal::new("the image does not hash to the permitted sha256"));
                }
                let post = vec![Expect {
                    key: format!("disk:{v}:{disk}"),
                    equals: Some(sha.to_string()),
                }];
                (
                    vec![step(
                        effect,
                        "write_image",
                        &[v.to_string(), disk.to_string(), image.to_string()],
                    )],
                    vec![],
                    post,
                )
            }
            "host.reboot" => (vec![step(effect, "reboot_host", &[])], vec![], vec![]),
            _ => return Err(Refusal::new("the node's catalogue has no such effect")),
        };
        Ok(EffectPlan {
            tier,
            preconditions: pre,
            steps,
            postconditions: post,
            rollback: vec![],
        })
    }

    fn refusal(&self, _effect: &EffectRequest, _facts: &Facts) -> Option<Refusal> {
        None
    }

    fn observe<'a>(&'a self, _g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let inv = self.api.inventory().map_err(|e| {
                FailureCode::new(FailureClass::Effect, "readback_mismatch")
                    .unwrap_or_else(|_| FailureCode::unclassified())
                    .with_param("detail", e)
            })?;
            let mut facts = Facts::default();
            for (v, state, agent) in inv {
                facts.values.insert(format!("vm:{v}"), state);
                facts.values.insert(format!("agent:{v}"), agent);
            }
            Ok(facts)
        })
    }

    fn perform<'a>(&'a self, _g: &'a LiveGrant, s: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
        Box::pin(async move {
            if s.dry_run {
                return Ok(Ack {
                    outcome: Outcome::NotSent,
                    stdout_sha256: None,
                });
            }
            let arg = |i: usize| s.argv.get(i).cloned().unwrap_or_default();
            let vm = || arg(2).parse::<u32>().unwrap_or(0);
            let result = match arg(1).as_str() {
                "inventory" => self.api.inventory().map(|_| ()),
                "console" => self.api.console(vm()).map(|_| ()),
                "snapshot" => self.api.snapshot(vm(), &arg(3)),
                "start" => self.api.start(vm()),
                "shutdown_synced" => self.api.shutdown_synced(vm()),
                "reset" => self.api.reset(vm()),
                "write_image" => {
                    let r = self.api.write_image(vm(), &arg(3), &arg(4));
                    // The hash is read back after the write; the receipt's postcondition compares it.
                    r.and_then(|()| self.api.disk_sha256(vm(), &arg(3)).map(|_| ()))
                }
                "reboot_host" => self.api.reboot_host(),
                _ => Err("not in the catalogue".into()),
            };
            // An answer that did not come (a dead agent, a lost API call) is unknown: observe, never resend.
            Ok(Ack {
                outcome: if result.is_ok() {
                    Outcome::Exited(0)
                } else {
                    Outcome::Unknown
                },
                stdout_sha256: None,
            })
        })
    }
}
