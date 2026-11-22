//! The hypervisor node target (`ARCHITECTURE.md` 8.2, P8-06).
//!
//! A closed catalogue over the node's API ([`HvApi`]): inventory, snapshot, `vm.start`, `vm.shutdown_synced` (the
//! guest agent syncs and shuts down), `vm.reset_guarded`, `disk.write_image{sha256}` (the image read as a hash-pinned
//! artifact and staged as a private copy before any traffic, re-checked right before the write, and the disk's hash
//! read back after it: a different read-back is a failed step, and the disk's `disk:<vmid>:<disk>` fact is observed
//! so the receipt's postcondition sees it), console capture and `host.reboot` (tier 3, and controller-affecting when the
//! controller runs on that host). Every effect takes typed parameters; nothing builds a command from text.
//!
//! A dead guest agent yields `unknown`, then observation, then the guarded VM-only reset path: a reset is planned only
//! when the observed agent state is `dead` and the VM is one the profile allows to be reset (the grant's targets),
//! never as a blind retry. Guest and host identity in observations (VM names, UUIDs, MAC addresses) is evidence the
//! receipts keep and exports mask (`kordlet_types::receipt::without_identity`).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kordlet_net::LiveGrant;
use kordlet_types::BoxFut;
use kordlet_types::failure::{FailureClass, FailureCode};
use serde_json::Value;

use crate::driver::{
    Ack, EffectPlan, EffectRequest, Outcome, PlanStep, Refusal, TargetDriver, TargetManifest, TargetSpec,
};
use crate::effects::catalogue::{read_pinned, recheck_staged, stage_pinned};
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
    /// The custody process's private directory checked images are staged in (absolute).
    stage: PathBuf,
    /// Disks a write was planned for: their hashes are observed (`disk:<vmid>:<disk>`).
    disks: Mutex<BTreeSet<(u32, String)>>,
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
    pub fn new(profile: HvProfile, api: Arc<dyn HvApi>, stage: PathBuf) -> HvNode {
        HvNode {
            profile,
            api,
            stage,
            disks: Mutex::new(BTreeSet::new()),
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
                // The image's hash is asserted before any traffic, and the write uses the checked copy.
                let bytes = read_pinned(image, sha).map_err(|e| Refusal::new(e.to_string()))?;
                let staged = stage_pinned(&self.stage, sha, &bytes).map_err(|e| Refusal::new(e.to_string()))?;
                if let Ok(mut d) = self.disks.lock() {
                    d.insert((v, disk.to_string()));
                }
                let post = vec![Expect {
                    key: format!("disk:{v}:{disk}"),
                    equals: Some(sha.to_string()),
                }];
                (
                    vec![step(
                        effect,
                        "write_image",
                        &[v.to_string(), disk.to_string(), staged.to_string_lossy().into_owned()],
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
            let disks: Vec<(u32, String)> = self
                .disks
                .lock()
                .map(|d| d.iter().cloned().collect())
                .unwrap_or_default();
            for (v, disk) in disks {
                if let Ok(sha) = self.api.disk_sha256(v, &disk) {
                    facts.values.insert(format!("disk:{v}:{disk}"), sha);
                }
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
            let not_sent = Ok(Ack {
                outcome: Outcome::NotSent,
                stdout_sha256: None,
            });
            // A step this driver did not plan (a missing or garbled argument) is never sent.
            let arg = |i: usize| s.argv.get(i).filter(|a| !a.is_empty()).cloned();
            let op = arg(1).unwrap_or_default();
            let vm = match (op.as_str(), arg(2).map(|a| a.parse::<u32>())) {
                ("inventory" | "reboot_host", _) => 0,
                (_, Some(Ok(v))) => v,
                _ => return not_sent,
            };
            let result = match op.as_str() {
                "inventory" => self.api.inventory().map(|_| ()),
                "console" => self.api.console(vm).map(|_| ()),
                "snapshot" => match arg(3) {
                    Some(name) => self.api.snapshot(vm, &name),
                    None => return not_sent,
                },
                "start" => self.api.start(vm),
                "shutdown_synced" => self.api.shutdown_synced(vm),
                "reset" => self.api.reset(vm),
                "write_image" => {
                    let (Some(disk), Some(image)) = (arg(3), arg(4)) else {
                        return not_sent;
                    };
                    // Right before the write: the staged copy is still the checked image.
                    let Ok(sha) = recheck_staged(&self.stage, &image) else {
                        return not_sent;
                    };
                    if let Err(e) = self.api.write_image(vm, &disk, &image) {
                        Err(e)
                    } else {
                        // The hash is read back after the write: a different one is a failed write.
                        return Ok(Ack {
                            outcome: match self.api.disk_sha256(vm, &disk) {
                                Ok(read) if read == sha => Outcome::Exited(0),
                                Ok(_) => Outcome::Exited(1),
                                Err(_) => Outcome::Unknown,
                            },
                            stdout_sha256: None,
                        });
                    }
                }
                "reboot_host" => self.api.reboot_host(),
                _ => return not_sent,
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

/// How long one enrolled hypervisor tool run may take (a disk write is the longest).
pub const HV_TOOL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1_800);

/// The operations an enrolled hypervisor tool answers ([`CommandHvApi`]).
pub const HV_OPS: &[&str] = &[
    "inventory",
    "start",
    "shutdown_synced",
    "reset",
    "snapshot",
    "write_image",
    "disk_sha256",
    "console",
    "reboot_host",
];

/// [`HvApi`] over the node's own tool, run by the custody process with an enrolled argv per operation (the node
/// profile's `ops`, private configuration; a missing operation is refused). Kordlet fills in `{vmid}`, `{name}`,
/// `{disk}` and `{image}`, never a model, each already checked by the driver's plan (a number, a plain name, a staged
/// image path), and nothing is built into a shell string. The tool authenticates with what the custody process's own
/// OS user holds, so no hypervisor credential reaches a worker or an agent. Answers: `inventory` prints one JSON object
/// per line, `{"vmid", "state", "agent"}`; `disk_sha256` prints the disk's sha256 first; `console` prints the text;
/// every other operation's exit code is its answer. A run that did not exit 0 in time is an error, which the driver
/// reads as `unknown` (observed, never resent).
pub struct CommandHvApi {
    runner: Arc<dyn kordlet_proc::run::Runner>,
    ops: std::collections::BTreeMap<String, Vec<String>>,
}

impl CommandHvApi {
    /// The tool's enrolled argv per operation: every name is one of [`HV_OPS`], every argv names a command, and
    /// `inventory` is enrolled (every observation reads it).
    pub fn new(
        runner: Arc<dyn kordlet_proc::run::Runner>,
        ops: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<CommandHvApi, String> {
        if let Some(op) = ops.keys().find(|op| !HV_OPS.contains(&op.as_str())) {
            return Err(format!("the hypervisor tool has no operation {op}"));
        }
        if let Some((op, _)) = ops.iter().find(|(_, argv)| argv.first().is_none_or(String::is_empty)) {
            return Err(format!("the hypervisor tool's {op} names no command"));
        }
        if !ops.contains_key("inventory") {
            return Err("the hypervisor tool needs an inventory operation: every observation reads it".into());
        }
        Ok(CommandHvApi { runner, ops })
    }

    fn run(&self, op: &str, fill: &[(&str, &str)]) -> Result<String, String> {
        use kordlet_proc::run::{BoundedCommand, CollectSink};
        let template = self
            .ops
            .get(op)
            .ok_or_else(|| format!("the node's tool enrolls no {op} operation"))?;
        let argv: Vec<String> = template
            .iter()
            .map(|a| fill.iter().fold(a.clone(), |a, (k, v)| a.replace(k, v)))
            .collect();
        let cmd = BoundedCommand::new(argv, std::env::temp_dir(), HV_TOOL_DEADLINE);
        let mut sink = CollectSink::default();
        let result = self
            .runner
            .run(&cmd, &mut sink, &kordlet_proc::CancelToken::new())
            .map_err(|e| format!("the node's tool did not run: {e}"))?;
        if result.timed_out || result.exit_code != Some(0) {
            return Err(format!("the node's {op} did not succeed"));
        }
        Ok(String::from_utf8_lossy(&sink.stdout).trim().to_string())
    }
}

impl HvApi for CommandHvApi {
    fn inventory(&self) -> Result<Vec<(u32, String, String)>, String> {
        let out = self.run("inventory", &[])?;
        out.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let v: Value = serde_json::from_str(line).map_err(|_| "an inventory line is not JSON".to_string())?;
                let vm = vmid(&v).ok_or("an inventory line names no vmid")?;
                let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
                match (text("state"), text("agent")) {
                    (Some(state), Some(agent)) => Ok((vm, state, agent)),
                    _ => Err("an inventory line names no state or agent".to_string()),
                }
            })
            .collect()
    }
    fn start(&self, vmid: u32) -> Result<(), String> {
        self.run("start", &[("{vmid}", &vmid.to_string())]).map(|_| ())
    }
    fn shutdown_synced(&self, vmid: u32) -> Result<(), String> {
        self.run("shutdown_synced", &[("{vmid}", &vmid.to_string())])
            .map(|_| ())
    }
    fn reset(&self, vmid: u32) -> Result<(), String> {
        self.run("reset", &[("{vmid}", &vmid.to_string())]).map(|_| ())
    }
    fn snapshot(&self, vmid: u32, name: &str) -> Result<(), String> {
        self.run("snapshot", &[("{vmid}", &vmid.to_string()), ("{name}", name)])
            .map(|_| ())
    }
    fn write_image(&self, vmid: u32, disk: &str, image: &str) -> Result<(), String> {
        self.run(
            "write_image",
            &[("{vmid}", &vmid.to_string()), ("{disk}", disk), ("{image}", image)],
        )
        .map(|_| ())
    }
    fn disk_sha256(&self, vmid: u32, disk: &str) -> Result<String, String> {
        let out = self.run("disk_sha256", &[("{vmid}", &vmid.to_string()), ("{disk}", disk)])?;
        let sha = out.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
        (sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()))
            .then_some(sha)
            .ok_or_else(|| "the node's tool printed no sha256".to_string())
    }
    fn console(&self, vmid: u32) -> Result<String, String> {
        self.run("console", &[("{vmid}", &vmid.to_string())])
    }
    fn reboot_host(&self) -> Result<(), String> {
        self.run("reboot_host", &[]).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_proc::run::{BoundedCommand, OutputSink, RunError, RunResult, Runner};

    /// A node tool that answers by its second argument and records every argv.
    struct Tool {
        runs: Mutex<Vec<Vec<String>>>,
    }

    impl Runner for Tool {
        fn run(
            &self,
            cmd: &BoundedCommand,
            sink: &mut dyn OutputSink,
            _: &kordlet_proc::CancelToken,
        ) -> Result<RunResult, RunError> {
            let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().to_string()).collect();
            self.runs.lock().unwrap().push(argv.clone());
            let (code, out) = match argv.get(1).map(String::as_str) {
                Some("list") => (
                    0,
                    "{\"vmid\": 101, \"state\": \"running\", \"agent\": \"ok\"}\n\n\
                     {\"vmid\": 102, \"state\": \"stopped\", \"agent\": \"none\"}\n"
                        .to_string(),
                ),
                Some("hash") => (0, format!("{}  disk0\n", "ab".repeat(32))),
                Some("start") => (0, String::new()),
                _ => (1, String::new()),
            };
            sink.stdout(out.as_bytes());
            Ok(RunResult {
                exit_code: Some(code),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    fn ops(pairs: &[(&str, &[&str])]) -> std::collections::BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.iter().map(|a| a.to_string()).collect()))
            .collect()
    }

    // The node's tool runs with its enrolled argv, the values filled in by Kordlet; its inventory is read line by
    // line, a disk's hash from its first word; an operation it does not enroll is refused and runs nothing, as is a
    // tool without an inventory or with an operation the catalogue does not know; a failed run is an error.
    #[test]
    fn the_node_tool_runs_its_enrolled_argv_per_operation() {
        let tool = Arc::new(Tool {
            runs: Mutex::new(Vec::new()),
        });
        let api = CommandHvApi::new(
            tool.clone(),
            ops(&[
                ("inventory", &["nodetool", "list"]),
                ("start", &["nodetool", "start", "--vm={vmid}"]),
                ("disk_sha256", &["nodetool", "hash", "{vmid}", "{disk}"]),
                ("reset", &["nodetool", "reset", "{vmid}"]),
            ]),
        )
        .unwrap();
        assert_eq!(
            api.inventory().unwrap(),
            vec![
                (101, "running".to_string(), "ok".to_string()),
                (102, "stopped".to_string(), "none".to_string())
            ]
        );
        api.start(101).unwrap();
        assert_eq!(api.disk_sha256(101, "disk0").unwrap(), "ab".repeat(32));
        assert!(api.reset(101).is_err(), "a failed run is an error");
        assert!(api.snapshot(101, "pre").unwrap_err().contains("enrolls no snapshot"));
        let runs = tool.runs.lock().unwrap().clone();
        assert_eq!(runs[1], ["nodetool", "start", "--vm=101"]);
        assert_eq!(runs[2], ["nodetool", "hash", "101", "disk0"]);
        assert_eq!(runs.len(), 4, "the unenrolled snapshot ran nothing");
        assert!(CommandHvApi::new(tool.clone(), ops(&[("start", &["nodetool"])])).is_err());
        assert!(CommandHvApi::new(tool.clone(), ops(&[("inventory", &["t"]), ("format", &["t"])])).is_err());
        assert!(CommandHvApi::new(tool, ops(&[("inventory", &[])])).is_err());
    }
}
