//! The hypervisor guest target (`ARCHITECTURE.md` 8.2, P8-06): commands inside a VM through the guest agent.
//!
//! Guest exec (`vm.guest_exec`) is classified like an SSH command, by the guest profile's read-only and mutating
//! prefixes (`crate::ssh::SshProfile::tier_of`, the same rule as `kordlet_domain::tier::classify`, which the controller
//! rates it by), and runs through the node's enrolled tool ([`crate::hv::node::HvApi::guest_exec`]): the guest argv's
//! elements become the tool's arguments one by one, never a shell string. `probe.read` runs a read-only command.
//!
//! [`GuestTarget`] observes the node's inventory for its VM (`vm:<vmid>`, `agent:<vmid>`) and, while the guest agent
//! answers, the profile's `observe` commands inside the guest (each one of the profile's read-only commands; the
//! `boot_id` fact names the guest's boot). A tier 2 or higher command needs those facts fresh and read under the
//! current boot, every protected child observed, and the agent `ok`; a protected child that changed since the
//! baseline blocks it. A dry run sends nothing. A command is sent once: a dead agent or a lost answer is `unknown`, to
//! be observed by the payload's expect rules (facts of the guest's `observe` commands or of the inventory), never
//! resent. The tiers and the never-resend rule are the SSH target's.

use std::collections::BTreeMap;
use std::sync::Arc;

use kordlet_net::LiveGrant;
use kordlet_types::BoxFut;
use kordlet_types::failure::{FailureClass, FailureCode};

use crate::driver::{
    Ack, EffectPlan, EffectRequest, Outcome, PlanStep, Refusal, TargetDriver, TargetManifest, TargetSpec,
};
use crate::facts::{Expect, Facts, preserved};
use crate::hv::node::HvApi;
use crate::ssh::SshProfile;

/// The effect types of a guest.
pub const GUEST_EFFECTS: &[&str] = &["vm.guest_exec", "probe.read"];

/// The longest argument of a guest command, in bytes.
pub const GUEST_ARG_MAX: usize = 4_096;

/// The most arguments of a guest command.
pub const GUEST_ARGS_MAX: usize = 256;

/// A guest: its VM id on a node and the profile that classifies its commands.
#[derive(Debug, Clone, PartialEq)]
pub struct HvGuest {
    pub node_uri: String,
    pub vmid: u32,
    pub profile: SshProfile,
}

impl HvGuest {
    /// The URI of the guest: `<node>/vm/<vmid>`.
    pub fn uri(&self) -> String {
        format!("{}/vm/{}", self.node_uri, self.vmid)
    }

    /// The tier of a command inside the guest.
    pub fn tier_of(&self, argv: &[String]) -> u8 {
        self.profile.tier_of(argv)
    }
}

/// Whether `argv` can be handed to the node's tool as the guest command: 1 to [`GUEST_ARGS_MAX`] arguments of 1 to
/// [`GUEST_ARG_MAX`] bytes, none with a control character, the command not looking like an option.
pub fn guest_argv_ok(argv: &[String]) -> bool {
    !argv.is_empty()
        && argv.len() <= GUEST_ARGS_MAX
        && !argv[0].starts_with('-')
        && argv
            .iter()
            .all(|a| !a.is_empty() && a.len() <= GUEST_ARG_MAX && !a.chars().any(char::is_control))
}

fn fail(detail: &str) -> FailureCode {
    FailureCode::new(FailureClass::Effect, "readback_mismatch")
        .unwrap_or_else(|_| FailureCode::unclassified())
        .with_param("detail", detail.to_string())
}

/// The guest driver: a guest of a node whose enrolled tool runs its commands.
pub struct GuestTarget {
    pub guest: HvGuest,
    api: Arc<dyn HvApi>,
    manifest: TargetManifest,
}

impl GuestTarget {
    /// The driver of `guest`, reached through its node's `api`. Refused when the profile is not this guest's, a tier
    /// is out of order, or an `observe` command is not one of the profile's read-only commands.
    pub fn new(guest: HvGuest, api: Arc<dyn HvApi>) -> Result<GuestTarget, String> {
        let p = &guest.profile;
        if p.uri != guest.uri() {
            return Err(format!("a guest's URI is {}", guest.uri()));
        }
        if p.highest_tier > 4 || p.mutating_tier > p.highest_tier || p.facts_ttl_s <= 0 {
            return Err(
                "the tiers are 0 to 4, the mutating one not above the highest, and facts_ttl_s is positive".into(),
            );
        }
        if let Some((key, _)) = p
            .observe
            .iter()
            .find(|(_, argv)| !guest_argv_ok(argv) || p.tier_of(argv) != 0)
        {
            return Err(format!(
                "the guest's {key} observation is not one of its read-only commands"
            ));
        }
        Ok(GuestTarget {
            guest,
            api,
            manifest: TargetManifest {
                kind: "hv_guest".into(),
                effects: GUEST_EFFECTS.iter().map(|e| e.to_string()).collect(),
            },
        })
    }

    fn agent_key(&self) -> String {
        format!("agent:{}", self.guest.vmid)
    }
}

impl TargetDriver for GuestTarget {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        (target.uri == self.guest.uri())
            .then_some(())
            .ok_or_else(|| Refusal::new("the target is not this guest"))
    }

    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal> {
        if !self.manifest.effects.contains(&effect.effect_type) {
            return Err(Refusal::new("this guest does not plan that effect"));
        }
        if !guest_argv_ok(&effect.argv) {
            return Err(Refusal::new(
                "a guest command is an argv of plain arguments: none empty, none with a control character, the \
                 command not an option",
            ));
        }
        let tier = self.guest.tier_of(&effect.argv);
        if effect.effect_type == "probe.read" && tier != 0 {
            return Err(Refusal::new(
                "a probe may only observe: this command is not read-only in this guest",
            ));
        }
        let profile = &self.guest.profile;
        // A dry run only plans: freshness, the agent and preservation wait for the real run, which re-observes.
        if !effect.dry_run {
            if let Some(r) = self.refusal(effect, facts) {
                return Err(r);
            }
            if tier >= 2 {
                if !facts.usable_for(tier, effect.now_us, &effect.boot_id) {
                    return Err(Refusal::new("the facts are stale or from another boot: observe first"));
                }
                if let Some(missing) = profile
                    .protected_children
                    .iter()
                    .find(|c| facts.get(&format!("protected:{c}")).is_none())
                {
                    return Err(Refusal::new(format!("protected child {missing} was not observed")));
                }
            }
        }
        // The guest agent answers, and the protected children still read as observed, when the command starts.
        let mut preconditions = vec![Expect {
            key: self.agent_key(),
            equals: Some("ok".into()),
        }];
        preconditions.extend(profile.protected_children.iter().filter_map(|c| {
            let key = format!("protected:{c}");
            facts.get(&key).map(|v| Expect {
                key: key.clone(),
                equals: Some(v.to_string()),
            })
        }));
        Ok(EffectPlan {
            tier,
            preconditions,
            steps: vec![PlanStep {
                effect_type: effect.effect_type.clone(),
                target: effect.target.clone(),
                argv: effect.argv.clone(),
                stdin: None,
                dry_run: effect.dry_run,
            }],
            postconditions: effect.expect.clone(),
            rollback: Vec::new(),
        })
    }

    fn refusal(&self, effect: &EffectRequest, facts: &Facts) -> Option<Refusal> {
        let children = &self.guest.profile.protected_children;
        let baseline = Facts {
            values: effect
                .protected_baseline
                .iter()
                .map(|(k, v)| (format!("protected:{k}"), v.clone()))
                .collect(),
            ..Facts::default()
        };
        let current = Facts {
            values: facts
                .values
                .iter()
                .filter(|(k, _)| {
                    k.strip_prefix("protected:")
                        .is_some_and(|c| children.iter().any(|p| p == c))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ..Facts::default()
        };
        let changed = preserved(&baseline, &current);
        (!effect.protected_baseline.is_empty() && !changed.is_empty())
            .then(|| Refusal::new(format!("protected children changed: {}", changed.join(", "))))
    }

    fn observe<'a>(&'a self, _g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let vmid = self.guest.vmid;
            let inventory = self.api.inventory().map_err(|e| fail(&e))?;
            let (_, state, agent) = inventory
                .into_iter()
                .find(|(v, _, _)| *v == vmid)
                .ok_or_else(|| fail("the node's inventory does not hold this guest"))?;
            let mut values = BTreeMap::new();
            values.insert(format!("vm:{vmid}"), state);
            values.insert(self.agent_key(), agent.clone());
            // Inside the guest only while its agent answers: without the guest's facts (its boot id) no tier 2 or
            // higher command plans.
            if agent == "ok" {
                for (key, argv) in &self.guest.profile.observe {
                    match self.api.guest_exec(vmid, argv) {
                        Ok((0, out)) => {
                            values.insert(key.clone(), out.trim().to_string());
                        }
                        _ => return Err(fail(&format!("observing {key} in the guest failed"))),
                    }
                }
            }
            let boot_id = values.get("boot_id").cloned().unwrap_or_default();
            Ok(Facts {
                values,
                read_at_us: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as i64),
                ttl_s: self.guest.profile.facts_ttl_s,
                boot_id,
            })
        })
    }

    fn perform<'a>(&'a self, _g: &'a LiveGrant, step: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
        Box::pin(async move {
            // A dry run, and a step this driver did not plan, send nothing.
            if step.dry_run || !guest_argv_ok(&step.argv) {
                return Ok(Ack {
                    outcome: Outcome::NotSent,
                    stdout_sha256: None,
                });
            }
            Ok(match self.api.guest_exec(self.guest.vmid, &step.argv) {
                Ok((code, out)) => Ack {
                    outcome: Outcome::Exited(code),
                    stdout_sha256: Some(kordlet_types::hash::sha256_hex(out.as_bytes())),
                },
                // A dead agent, a lost call: the command may or may not have run. Observe, never resend.
                Err(_) => Ack {
                    outcome: Outcome::Unknown,
                    stdout_sha256: None,
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> SshProfile {
        SshProfile {
            host: "unused".into(),
            uri: "hv:lab/vm/101".into(),
            read_only: vec![
                vec!["uptime".into()],
                vec!["cat".into(), "/proc/sys/kernel/random/boot_id".into()],
            ],
            mutating: vec![vec!["systemctl".into(), "restart".into()]],
            mutating_tier: 2,
            highest_tier: 3,
            protected_children: vec![],
            blast_radius: "vm".into(),
            observe: vec![],
            facts_ttl_s: 60,
        }
    }

    #[test]
    fn guest_commands_are_classified_like_ssh_commands() {
        let g = HvGuest {
            node_uri: "hv:lab".into(),
            vmid: 101,
            profile: profile(),
        };
        assert_eq!(g.uri(), "hv:lab/vm/101");
        assert_eq!(g.tier_of(&["uptime".into()]), 0);
        assert_eq!(g.tier_of(&["shutdown".into(), "-h".into(), "now".into()]), 3);
    }

    /// A node that records every guest command and answers from a script; a guest whose agent is dead answers nothing.
    struct Node {
        agent: &'static str,
        ran: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl HvApi for Node {
        fn inventory(&self) -> Result<Vec<(u32, String, String)>, String> {
            Ok(vec![(101, "running".into(), self.agent.into())])
        }
        fn start(&self, _: u32) -> Result<(), String> {
            unreachable!()
        }
        fn shutdown_synced(&self, _: u32) -> Result<(), String> {
            unreachable!()
        }
        fn reset(&self, _: u32) -> Result<(), String> {
            unreachable!()
        }
        fn snapshot(&self, _: u32, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn write_image(&self, _: u32, _: &str, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn disk_sha256(&self, _: u32, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn console(&self, _: u32) -> Result<String, String> {
            unreachable!()
        }
        fn reboot_host(&self) -> Result<(), String> {
            unreachable!()
        }
        fn guest_exec(&self, _: u32, argv: &[String]) -> Result<(i32, String), String> {
            self.ran.lock().unwrap().push(argv.to_vec());
            if self.agent != "ok" {
                return Err("the agent does not answer".into());
            }
            Ok(match argv[0].as_str() {
                "cat" => (0, "boot-1\n".into()),
                "systemctl" => (0, String::new()),
                _ => (3, String::new()),
            })
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    // Guest exec runs through the node's tool once, as an argv; a tier 2 command plans only on fresh facts of the
    // current boot with the agent answering; a command the guest's profile does not declare gets its highest tier; an
    // unsafe argv never plans; an observation that is not read-only is refused at enrollment; a dead agent's answer is
    // unknown and the facts then carry no boot, so no tier 2 command plans.
    #[test]
    fn a_guest_command_runs_once_through_the_node_and_a_dead_agent_is_unknown() {
        let mut p = profile();
        p.observe = vec![("boot_id".into(), v(&["cat", "/proc/sys/kernel/random/boot_id"]))];
        let guest = HvGuest {
            node_uri: "hv:lab".into(),
            vmid: 101,
            profile: p.clone(),
        };
        let node = Arc::new(Node {
            agent: "ok",
            ran: Default::default(),
        });
        let t = GuestTarget::new(guest.clone(), node.clone()).unwrap();
        let g = kordlet_testkit::sut::test_grant();
        let spec = TargetSpec {
            uri: "hv:lab/vm/101".into(),
        };
        let facts = block(t.observe(&g, &spec)).unwrap();
        assert_eq!(facts.get("agent:101"), Some("ok"));
        assert_eq!(facts.boot_id, "boot-1");
        let req = |argv: Vec<String>, now_us: i64, boot: &str| EffectRequest {
            effect_type: "vm.guest_exec".into(),
            target: "hv:lab/vm/101".into(),
            argv,
            params: serde_json::Value::Null,
            expect: vec![],
            protected_baseline: BTreeMap::new(),
            now_us,
            boot_id: boot.into(),
            dry_run: false,
        };
        let now = facts.read_at_us;
        let plan = t
            .plan(&req(v(&["systemctl", "restart", "app"]), now, "boot-1"), &facts)
            .unwrap();
        assert_eq!(plan.tier, 2);
        assert!(plan.preconditions.iter().all(|p| p.holds(&facts)));
        assert_eq!(
            block(t.perform(&g, &plan.steps[0])).unwrap().outcome,
            Outcome::Exited(0)
        );
        assert_eq!(
            node.ran.lock().unwrap().last().unwrap(),
            &v(&["systemctl", "restart", "app"])
        );
        assert!(
            t.plan(
                &req(v(&["systemctl", "restart", "app"]), now + 61_000_000, "boot-1"),
                &facts
            )
            .is_err(),
            "stale facts"
        );
        assert!(
            t.plan(&req(v(&["systemctl", "restart", "app"]), now, "boot-2"), &facts)
                .is_err()
        );
        assert_eq!(
            t.plan(&req(v(&["rm", "-rf", "/srv"]), now, "boot-1"), &facts)
                .unwrap()
                .tier,
            3
        );
        for bad in [v(&[]), v(&["-x"]), v(&["echo", "a\nb"]), v(&["echo", ""])] {
            assert!(t.plan(&req(bad.clone(), now, "boot-1"), &facts).is_err(), "{bad:?}");
        }
        let mut probe = req(v(&["systemctl", "restart", "app"]), now, "boot-1");
        probe.effect_type = "probe.read".into();
        assert!(t.plan(&probe, &facts).is_err(), "a probe only reads");
        let mut writes = p.clone();
        writes.observe = vec![("x".into(), v(&["systemctl", "restart", "app"]))];
        assert!(
            GuestTarget::new(
                HvGuest {
                    profile: writes,
                    ..guest.clone()
                },
                node.clone()
            )
            .is_err()
        );
        let dead = Arc::new(Node {
            agent: "dead",
            ran: Default::default(),
        });
        let t = GuestTarget::new(guest, dead.clone()).unwrap();
        let facts = block(t.observe(&g, &spec)).unwrap();
        assert_eq!((facts.get("agent:101"), facts.boot_id.as_str()), (Some("dead"), ""));
        assert!(
            dead.ran.lock().unwrap().is_empty(),
            "nothing is run in a guest whose agent is dead"
        );
        assert!(
            t.plan(&req(v(&["systemctl", "restart", "app"]), now, ""), &facts)
                .is_err()
        );
        let step = PlanStep {
            effect_type: "vm.guest_exec".into(),
            target: "hv:lab/vm/101".into(),
            argv: v(&["uptime"]),
            stdin: None,
            dry_run: false,
        };
        assert_eq!(block(t.perform(&g, &step)).unwrap().outcome, Outcome::Unknown);
        assert_eq!(dead.ran.lock().unwrap().len(), 1, "sent once");
    }
}
