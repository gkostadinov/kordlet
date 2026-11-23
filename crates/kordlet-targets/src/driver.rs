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
pub const TARGET_KINDS: &[&str] = &["ssh", "hv_node", "hv_guest", "device", "git_remote", "forge", "deploy"];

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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHvGuest {
    uri: String,
    node: String,
    vmid: u32,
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

fn default_username() -> String {
    "x-access-token".into()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGitRemote {
    uri: String,
    remote: String,
    source: std::path::PathBuf,
    branches: Vec<String>,
    #[serde(default)]
    protected: Vec<String>,
    #[serde(default)]
    token_slot: Option<String>,
    #[serde(default = "default_username")]
    username: String,
}

fn default_host() -> String {
    "github.com".into()
}

fn default_program() -> String {
    "gh".into()
}

fn default_merge_methods() -> Vec<String> {
    vec!["merge".into()]
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawForge {
    uri: String,
    repo: String,
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_program")]
    program: String,
    token_slot: String,
    bases: Vec<String>,
    heads: Vec<String>,
    #[serde(default = "default_merge_methods")]
    merge_methods: Vec<String>,
}

fn default_deadline_s() -> u64 {
    1_800
}

fn default_settle_s() -> u64 {
    120
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDeploy {
    uri: String,
    environment: String,
    command: Vec<String>,
    #[serde(default)]
    cwd: Option<std::path::PathBuf>,
    #[serde(default = "default_deadline_s")]
    deadline_s: u64,
    #[serde(default = "default_settle_s")]
    settle_s: u64,
    health_url: String,
    #[serde(default)]
    health_field: Option<String>,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    token_slot: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
}

fn slot(name: &str, what: &str) -> Result<kordlet_secrets::Slot, String> {
    name.parse()
        .map_err(|_| format!("{what} is not a custody store slot name"))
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
/// - `hv_guest`: `uri` (`<node>/vm/<vmid>`), the `node` whose enrolled tool runs its commands (its `guest_exec`
///   operation), `vmid`, and the SSH host's tier profile, protected children and `observe` commands (each one of its
///   read-only commands, run in the guest) ([`crate::hv::guest::GuestTarget`]);
/// - `device`: the device profile ([`crate::device::profile::DeviceProfile`]);
/// - `git_remote`: `uri`, `remote`, the `source` repository pushed from, the `branches` prefixes a push may name, the
///   `protected` branches it never names, and for an HTTPS remote the custody store `token_slot` (and `username`)
///   ([`GitRemote`]);
/// - `forge`: `uri`, `repo` (`<owner>/<name>`), `host`, the `gh` `program`, the custody store `token_slot`, the
///   `bases` a pull request may target, the `heads` prefixes it may come from, and the `merge_methods` ([`ForgeRepo`]);
/// - `deploy`: `uri`, `environment`, the deploy `command` argv (with `{revision}`), `cwd`, `deadline_s`, `settle_s`,
///   the `health_url` (and `health_field`) that reports the deployed revision, `production`, and a custody store
///   credential `token_slot` set as `token_env` for the command ([`crate::deploy::DeployTarget`]).
///
/// Every command runs through `runner`; `stage` is the custody process's private directory hash-pinned artifacts are
/// staged in; `secrets` is the custody process's own store, the only place a target's credential is read from.
/// Answers the targets and, per target, what the controller classifies its effects by: `{uri, kind, effects}`, and for
/// an SSH host or a guest its tier profile (`read_only`, `mutating`, `mutating_tier`, `highest_tier`).
pub fn configured(
    entries: &[serde_json::Value],
    runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
    stage: &std::path::Path,
    secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
) -> Result<(Targets, Vec<serde_json::Value>), String> {
    use serde_json::json;
    let mut targets = Targets::new();
    let mut described = Vec::new();
    let tiers_ok = |mutating: u8, highest: u8, ttl: i64| highest <= 4 && mutating <= highest && ttl > 0;
    let tiers_error = |i: usize| {
        format!(
            "custody target {i}: the tiers are 0 to 4, the mutating one not above the highest, and facts_ttl_s is \
             positive"
        )
    };
    // Each node's tool, by URI: a guest's commands run through its node's.
    let mut nodes: BTreeMap<String, std::sync::Arc<crate::hv::node::CommandHvApi>> = BTreeMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if entry.get("kind").and_then(serde_json::Value::as_str) != Some("hv_node") {
            continue;
        }
        let mut fields = entry.as_object().cloned().unwrap_or_default();
        fields.remove("kind");
        let raw: RawHvNode = serde_json::from_value(serde_json::Value::Object(fields))
            .map_err(|e| format!("custody target {i} (hv_node): {e}"))?;
        let api = crate::hv::node::CommandHvApi::new(runner.clone(), raw.ops)
            .map_err(|e| format!("custody target {i}: {e}"))?;
        nodes.insert(raw.uri, std::sync::Arc::new(api));
    }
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
        let invalid = |e: String| format!("custody target {i} ({kind}): {e}");
        let (driver, uri, tiers): (std::sync::Arc<dyn TargetDriver>, String, serde_json::Value) = match kind.as_str() {
            "ssh" => {
                let raw: RawSsh = serde_json::from_value(body).map_err(bad)?;
                if !tiers_ok(raw.mutating_tier, raw.highest_tier, raw.facts_ttl_s) {
                    return Err(tiers_error(i));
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
                let api = nodes
                    .get(&raw.uri)
                    .cloned()
                    .ok_or_else(|| format!("custody target {i}: the node's tool was not built"))?;
                let profile = crate::hv::node::HvProfile {
                    uri: raw.uri.clone(),
                    resettable: raw.resettable,
                    controller_host: raw.controller_host,
                };
                (
                    std::sync::Arc::new(crate::hv::node::HvNode::new(profile, api, stage.to_path_buf())),
                    raw.uri,
                    serde_json::Value::Null,
                )
            }
            "hv_guest" => {
                let raw: RawHvGuest = serde_json::from_value(body).map_err(bad)?;
                if !tiers_ok(raw.mutating_tier, raw.highest_tier, raw.facts_ttl_s) {
                    return Err(tiers_error(i));
                }
                let api = nodes.get(&raw.node).cloned().ok_or_else(|| {
                    format!(
                        "custody target {i}: the guest's node {} is not configured here",
                        raw.node
                    )
                })?;
                if !api.runs_guest_commands() {
                    return Err(format!(
                        "custody target {i}: the guest's node {} enrolls no guest_exec operation",
                        raw.node
                    ));
                }
                let tiers = json!({"read_only": raw.read_only, "mutating": raw.mutating,
                    "mutating_tier": raw.mutating_tier, "highest_tier": raw.highest_tier});
                let guest = crate::hv::guest::HvGuest {
                    node_uri: raw.node,
                    vmid: raw.vmid,
                    profile: crate::ssh::SshProfile {
                        host: String::new(),
                        uri: raw.uri.clone(),
                        read_only: raw.read_only,
                        mutating: raw.mutating,
                        mutating_tier: raw.mutating_tier,
                        highest_tier: raw.highest_tier,
                        protected_children: raw.protected_children,
                        blast_radius: raw.blast_radius,
                        observe: raw.observe.into_iter().collect(),
                        facts_ttl_s: raw.facts_ttl_s,
                    },
                };
                let driver = crate::hv::guest::GuestTarget::new(guest, api).map_err(invalid)?;
                (std::sync::Arc::new(driver), raw.uri, tiers)
            }
            "git_remote" => {
                let raw: RawGitRemote = serde_json::from_value(body).map_err(bad)?;
                let profile = GitRemoteProfile {
                    uri: raw.uri.clone(),
                    remote: raw.remote,
                    source: raw.source,
                    branches: raw.branches,
                    protected: raw.protected,
                    token_slot: raw
                        .token_slot
                        .as_deref()
                        .map(|s| slot(s, "token_slot"))
                        .transpose()
                        .map_err(invalid)?,
                    username: raw.username,
                };
                let driver = GitRemote::new(profile, runner.clone(), secrets.clone()).map_err(invalid)?;
                (std::sync::Arc::new(driver), raw.uri, serde_json::Value::Null)
            }
            "forge" => {
                let raw: RawForge = serde_json::from_value(body).map_err(bad)?;
                let profile = ForgeProfile {
                    uri: raw.uri.clone(),
                    repo: raw.repo,
                    host: raw.host,
                    program: raw.program,
                    token_slot: slot(&raw.token_slot, "token_slot").map_err(invalid)?,
                    bases: raw.bases,
                    heads: raw.heads,
                    merge_methods: raw.merge_methods,
                };
                let driver = ForgeRepo::new(profile, runner.clone(), secrets.clone()).map_err(invalid)?;
                (std::sync::Arc::new(driver), raw.uri, serde_json::Value::Null)
            }
            "deploy" => {
                let raw: RawDeploy = serde_json::from_value(body).map_err(bad)?;
                let health = if raw.production {
                    crate::deploy::HttpRevision::production(&raw.health_url, raw.health_field)
                } else {
                    crate::deploy::HttpRevision::new(&raw.health_url, raw.health_field)
                }
                .map_err(invalid)?;
                let profile = crate::deploy::DeployProfile {
                    uri: raw.uri.clone(),
                    environment: raw.environment,
                    command: raw.command,
                    cwd: raw.cwd,
                    deadline_s: raw.deadline_s,
                    settle_s: raw.settle_s,
                    production: raw.production,
                    token_slot: raw
                        .token_slot
                        .as_deref()
                        .map(|s| slot(s, "token_slot"))
                        .transpose()
                        .map_err(invalid)?,
                    token_env: raw.token_env,
                };
                let driver = crate::deploy::DeployTarget::new(
                    profile,
                    runner.clone(),
                    std::sync::Arc::new(health),
                    secrets.clone(),
                )
                .map_err(invalid)?;
                (std::sync::Arc::new(driver), raw.uri, serde_json::Value::Null)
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

// ------------------------------------------------------------------------------------------- publication targets
//
// `git.push` and `forge.*` (`ARCHITECTURE.md` 8.1, P8-02): the custody process pushes a revision to an enrolled branch
// of a git remote ([`GitRemote`]) and opens or merges a pull request on the code forge ([`ForgeRepo`]) with
// credentials from its own custody store, set only in the environment of the one child that uses them, never in an
// argv, a URL, a receipt or a log, and never the worker's: every child's environment is the custody process's own,
// stripped of secret-shaped variables. Nothing is forced, no hook runs, and each mutation is sent once; an answer that
// did not come is `unknown` and is proven by reading the remote back against the effect's read-back rule
// ([`read_back_rule`], the rule `policy/effect_classes.toml` names under `[read_back]`), which every payload must carry
// so that a lost answer can be proven: the remote ref after a push, the pull request's state and head after an open or
// a merge.

/// How long one git or forge command may take.
pub const PUBLISH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

/// How long a read of a remote or of the forge may take.
pub const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// The read-back rule that proves an effect of a publication or deploy target from its parameters: the observation a
/// lost answer is proven by (`policy/effect_classes.toml`, `[read_back]`). `None` for another effect type or
/// parameters that name no such observation.
pub fn read_back_rule(effect_type: &str, params: &serde_json::Value) -> Option<crate::facts::Expect> {
    let text = |k: &str| params.get(k).and_then(serde_json::Value::as_str);
    let (key, equals) = match effect_type {
        "git.push" => (format!("ref:{}", text("branch")?), text("revision")?.to_string()),
        "forge.pr_open" => (
            format!("pr:{}:{}", text("base")?, text("head")?),
            format!("open@{}", text("revision")?),
        ),
        "forge.pr_merge" => (
            format!("pr:{}:{}", text("base")?, text("head")?),
            format!("merged@{}", text("revision")?),
        ),
        "deploy.run" | "deploy.production" => ("deployed_revision".to_string(), text("revision")?.to_string()),
        _ => return None,
    };
    Some(crate::facts::Expect {
        key,
        equals: Some(equals),
    })
}

/// The effect's read-back rule ([`read_back_rule`]), which its payload's expect rules must hold: an effect whose lost
/// answer could not be proven is never planned.
pub(crate) fn require_read_back(effect: &EffectRequest) -> Result<crate::facts::Expect, Refusal> {
    let rule = read_back_rule(&effect.effect_type, &effect.params)
        .ok_or_else(|| Refusal::new("the effect's parameters name nothing its outcome could be read back by"))?;
    if !effect.expect.contains(&rule) {
        return Err(Refusal::new(format!(
            "the payload's expect rules do not hold its read-back rule ({} = {}), so a lost answer could not be \
             proven",
            rule.key,
            rule.equals.as_deref().unwrap_or_default()
        )));
    }
    Ok(rule)
}

/// Whether `params` holds only `allowed` keys, each a string.
pub(crate) fn only_text(params: &serde_json::Value, allowed: &[&str]) -> Result<(), Refusal> {
    match params {
        serde_json::Value::Object(map) if map.iter().all(|(k, v)| allowed.contains(&k.as_str()) && v.is_string()) => {
            Ok(())
        }
        _ => Err(Refusal::new(format!(
            "the effect takes the text parameters {} only",
            allowed.join(", ")
        ))),
    }
}

/// A full commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex characters.
pub fn full_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A branch name git accepts and no tool reads as an option: letters, digits, `.`, `_`, `-` and `/`, no empty,
/// dotted or `.lock` component, at most 200 characters.
pub fn branch_ok(name: &str) -> bool {
    (1..=200).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !name.starts_with('-')
        && name != "HEAD"
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && !name.contains("..")
        && !name.ends_with('.')
}

/// The environment of a child the custody process runs for a target: its own, stripped of every secret-shaped
/// variable (never a token it or the worker holds), with `vars` set last (a credential from its custody store, for
/// this one child only).
pub(crate) fn child_env(vars: Vec<(String, String)>) -> kordlet_proc::EnvSpec {
    kordlet_proc::EnvSpec::InheritStripped.with_job(kordlet_proc::env::JobVars {
        metadata: vars,
        ..Default::default()
    })
}

/// Reads a credential from the custody store: its text, or why it cannot be had (never the value).
pub(crate) fn credential(
    secrets: &dyn kordlet_secrets::SecretStore,
    g: &LiveGrant,
    slot: &kordlet_secrets::Slot,
) -> Result<String, String> {
    let secret = secrets
        .read(g, slot)
        .map_err(|e| format!("the credential in {slot} cannot be read: {e}"))?;
    secret
        .expose_str()
        .map(str::to_string)
        .ok_or_else(|| format!("the credential in {slot} is not text"))
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What one bounded child answered: its exit code (none when it timed out or was killed), its standard output, and
/// whether it could not be started at all (nothing ran).
pub(crate) struct ChildRun {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub not_started: bool,
}

/// Runs one child once through `runner`.
pub(crate) fn run_child(
    runner: &dyn kordlet_proc::run::Runner,
    argv: Vec<String>,
    cwd: &std::path::Path,
    env: kordlet_proc::EnvSpec,
    stdin: Option<Vec<u8>>,
    deadline: std::time::Duration,
) -> ChildRun {
    use kordlet_proc::run::{BoundedCommand, CollectSink, RunError, StdinSpec};
    let mut cmd = BoundedCommand::new(argv, cwd, deadline);
    cmd.env = env;
    if let Some(bytes) = stdin {
        cmd.stdin = StdinSpec::Bytes(bytes);
    }
    let mut sink = CollectSink::default();
    match runner.run(&cmd, &mut sink, &kordlet_proc::CancelToken::new()) {
        Ok(r) => ChildRun {
            code: if r.timed_out { None } else { r.exit_code },
            stdout: sink.stdout,
            not_started: false,
        },
        Err(RunError::Spawn(_)) => ChildRun {
            code: None,
            stdout: Vec::new(),
            not_started: true,
        },
        Err(_) => ChildRun {
            code: None,
            stdout: sink.stdout,
            not_started: false,
        },
    }
}

pub(crate) fn read_failed(detail: impl Into<String>) -> FailureCode {
    FailureCode::new(kordlet_types::failure::FailureClass::Effect, "readback_mismatch")
        .unwrap_or_else(|_| FailureCode::unclassified())
        .with_param("detail", detail.into())
}

pub(crate) fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as i64)
}

pub(crate) fn not_sent() -> Ack {
    Ack {
        outcome: Outcome::NotSent,
        stdout_sha256: None,
    }
}

/// A private, empty working directory for one child the custody process runs: made fresh below the system's
/// temporary directory (never one that already exists, so nobody else's), for the custody user alone (0700, a
/// protected DACL on Windows), and removed with whatever the child left in it when dropped.
pub(crate) struct PrivateCwd(std::path::PathBuf);

impl PrivateCwd {
    pub(crate) fn new() -> std::io::Result<PrivateCwd> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut last = None;
        for _ in 0..8 {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("kordlet-fx-{}-{}-{n}", std::process::id(), now_us()));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let dir = PrivateCwd(path);
                    kordlet_proc::fs::private_dir(&dir.0)?;
                    return Ok(dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no fresh directory name")))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for PrivateCwd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How long the facts of a publication or deploy target are good for.
pub const PUBLICATION_FACTS_TTL_S: i64 = 60;

/// A git remote's profile (private configuration).
#[derive(Debug, Clone, PartialEq)]
pub struct GitRemoteProfile {
    pub uri: String,
    /// The remote: an `https://` or `ssh://` URL, with no credential in it. Never a local repository (`file://` or a
    /// path): git starts a local remote's `receive-pack` itself, without the push's own configuration, so that
    /// repository's hooks and configuration would run as the custody user.
    pub remote: String,
    /// The local repository the revisions are pushed from (absolute): one only the custody user writes.
    pub source: std::path::PathBuf,
    /// The branch prefixes a push may name (at least one).
    pub branches: Vec<String>,
    /// Branches never pushed to, whatever the prefixes say (the default branch goes through a pull request).
    pub protected: Vec<String>,
    /// The custody store slot of an HTTPS token for the remote; without one the custody user's own git configuration
    /// and keys reach it (an SSH remote).
    pub token_slot: Option<kordlet_secrets::Slot>,
    /// The user name sent with the token.
    pub username: String,
}

impl GitRemoteProfile {
    /// Checks the profile: a remote of an allowed transport (HTTPS or SSH, never a local repository) with no user
    /// information in an HTTPS URL, an absolute source, branch prefixes, and a token only for an HTTPS remote.
    pub fn check(&self) -> Result<(), String> {
        let r = &self.remote;
        let https = r
            .strip_prefix("https://")
            .is_some_and(|rest| !rest.is_empty() && !rest.split('/').next().unwrap_or_default().contains('@'));
        let ssh = r
            .strip_prefix("ssh://")
            .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
        if !(https || ssh) || r.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(
                "a git remote is an https:// or ssh:// URL, with no user name or password in an HTTPS URL; never a \
                 local repository (file:// or a path), whose hooks and configuration git would run as the custody \
                 user"
                    .into(),
            );
        }
        if !self.source.is_absolute() {
            return Err("a git remote's source is an absolute path".into());
        }
        if self.branches.is_empty() || !self.branches.iter().all(|b| !b.is_empty() && !b.starts_with('-')) {
            return Err("a git remote names the branch prefixes a push may use".into());
        }
        if self.token_slot.is_some() && !https {
            return Err("a git remote's token is sent to an HTTPS remote only".into());
        }
        if self.username.is_empty() || self.username.contains(':') || self.username.chars().any(char::is_control) {
            return Err("a git remote's user name is plain text without ':'".into());
        }
        Ok(())
    }

    /// Whether a push may name `branch`.
    pub fn may_push(&self, branch: &str) -> bool {
        branch_ok(branch)
            && self.branches.iter().any(|p| branch.starts_with(p.as_str()))
            && !self.protected.iter().any(|p| p == branch)
    }
}

/// A git remote the custody process pushes to (`git.push`): a full revision of its source repository to an enrolled,
/// unprotected branch, as a fast-forward (never forced, no hook run). Its facts are the remote's branch heads
/// (`ref:<branch>`, from `git ls-remote --heads`), so a lost answer is proven by the branch's head.
pub struct GitRemote {
    pub profile: GitRemoteProfile,
    runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
    secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    manifest: TargetManifest,
}

impl GitRemote {
    pub fn new(
        profile: GitRemoteProfile,
        runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
        secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    ) -> Result<GitRemote, String> {
        profile.check()?;
        Ok(GitRemote {
            profile,
            runner,
            secrets,
            manifest: TargetManifest {
                kind: "git_remote".into(),
                effects: vec!["git.push".into()],
            },
        })
    }

    /// The git options every command runs with: no credential helper or prompt of the custody user's, no redirect,
    /// no `ext::` transport, no local transport (a `file://` URL or a path, which an `insteadOf` rule of the custody
    /// user's configuration could still rewrite the remote to: git starts a local remote's `receive-pack` without
    /// these options, so its hooks would run here), no hook.
    fn git(&self, args: &[&str]) -> Vec<String> {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let mut argv: Vec<String> = [
            "git",
            "-c",
            "credential.helper=",
            "-c",
            "credential.interactive=false",
            "-c",
            "core.askPass=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "protocol.file.allow=never",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        argv.push("-c".into());
        argv.push(format!("core.hooksPath={null}"));
        argv.extend(args.iter().map(|s| s.to_string()));
        argv
    }

    /// The environment of a git child: with a token, an `Authorization` header for exactly the remote's URL, in git's
    /// environment configuration (never its argv or the URL).
    fn env(&self, g: &LiveGrant) -> Result<kordlet_proc::EnvSpec, String> {
        // No prompt and no ask-pass program of the custody user's environment: a credential comes from the custody
        // store or the custody user's own SSH keys, never from a helper that would ask someone.
        let mut vars: Vec<(String, String)> = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("SSH_ASKPASS", "")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some(slot) = &self.profile.token_slot {
            let token = credential(&*self.secrets, g, slot)?;
            let basic = base64(format!("{}:{token}", self.profile.username).as_bytes());
            vars.push(("GIT_CONFIG_COUNT".into(), "1".into()));
            vars.push((
                "GIT_CONFIG_KEY_0".into(),
                format!("http.{}.extraHeader", self.profile.remote),
            ));
            vars.push(("GIT_CONFIG_VALUE_0".into(), format!("Authorization: Basic {basic}")));
        }
        Ok(child_env(vars))
    }
}

impl TargetDriver for GitRemote {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        (target.uri == self.profile.uri)
            .then_some(())
            .ok_or_else(|| Refusal::new("the target is not this remote"))
    }

    fn plan(&self, effect: &EffectRequest, _facts: &Facts) -> Result<EffectPlan, Refusal> {
        if effect.effect_type != "git.push" || !effect.argv.is_empty() {
            return Err(Refusal::new("a git remote plans git.push, with typed parameters only"));
        }
        only_text(&effect.params, &["branch", "revision"])?;
        let text = |k: &str| {
            effect
                .params
                .get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        };
        let (branch, revision) = (text("branch"), text("revision"));
        if !full_revision(revision) {
            return Err(Refusal::new("a push names a full revision"));
        }
        if !self.profile.may_push(branch) {
            return Err(Refusal::new(format!(
                "{branch} is not a branch this remote takes a push to (its enrolled prefixes, never a protected branch)"
            )));
        }
        require_read_back(effect)?;
        Ok(EffectPlan {
            tier: 2,
            preconditions: vec![],
            steps: vec![PlanStep {
                effect_type: effect.effect_type.clone(),
                target: effect.target.clone(),
                argv: vec![
                    "git".into(),
                    "push".into(),
                    self.profile.remote.clone(),
                    format!("{revision}:refs/heads/{branch}"),
                ],
                stdin: None,
                dry_run: effect.dry_run,
            }],
            postconditions: effect.expect.clone(),
            rollback: vec![],
        })
    }

    fn refusal(&self, _effect: &EffectRequest, _facts: &Facts) -> Option<Refusal> {
        None
    }

    fn observe<'a>(&'a self, g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let env = self.env(g).map_err(read_failed)?;
            let argv = self.git(&["ls-remote", "--heads", "--", &self.profile.remote]);
            let run = run_child(&*self.runner, argv, &self.profile.source, env, None, READ_DEADLINE);
            if run.code != Some(0) {
                return Err(read_failed("the remote's branches could not be read"));
            }
            let mut values = BTreeMap::new();
            for line in String::from_utf8_lossy(&run.stdout).lines() {
                // Only the branches this remote's effects name or protect: a large remote's other heads stay out of
                // the receipts.
                if let Some((sha, name)) = line.split_once('\t')
                    && let Some(branch) = name.trim().strip_prefix("refs/heads/")
                    && (self.profile.may_push(branch) || self.profile.protected.iter().any(|p| p == branch))
                {
                    values.insert(format!("ref:{branch}"), sha.trim().to_ascii_lowercase());
                }
            }
            Ok(Facts {
                values,
                read_at_us: now_us(),
                ttl_s: PUBLICATION_FACTS_TTL_S,
                boot_id: String::new(),
            })
        })
    }

    fn perform<'a>(&'a self, g: &'a LiveGrant, step: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
        Box::pin(async move {
            // A dry run, and a step this driver did not plan, send nothing.
            let planned = match step.argv.as_slice() {
                [git, push, remote, refspec] if git == "git" && push == "push" && *remote == self.profile.remote => {
                    refspec.split_once(":refs/heads/")
                }
                _ => None,
            };
            let Some((revision, branch)) = planned else {
                return Ok(not_sent());
            };
            if step.dry_run || !full_revision(revision) || !self.profile.may_push(branch) {
                return Ok(not_sent());
            }
            let source = &self.profile.source;
            // The revision must be a commit of the source: otherwise nothing is sent.
            let object = format!("{revision}^{{commit}}");
            let local = run_child(
                &*self.runner,
                self.git(&["cat-file", "-e", &object]),
                source,
                child_env(vec![]),
                None,
                READ_DEADLINE,
            );
            if local.code != Some(0) {
                return Ok(not_sent());
            }
            let Ok(env) = self.env(g) else {
                return Ok(not_sent());
            };
            let refspec = format!("{revision}:refs/heads/{branch}");
            let argv = self.git(&[
                "push",
                "--porcelain",
                "--no-verify",
                "--",
                &self.profile.remote,
                &refspec,
            ]);
            let run = run_child(&*self.runner, argv, source, env, None, PUBLISH_DEADLINE);
            if run.not_started {
                return Ok(not_sent());
            }
            // `--porcelain`: one line per ref, `<flag>\t<from>:<to>\t<summary>`; `!` is a refusal by the remote.
            let out = String::from_utf8_lossy(&run.stdout).into_owned();
            let to = format!(":refs/heads/{branch}");
            let flag = out
                .lines()
                .find(|l| l.split('\t').nth(1).is_some_and(|r| r.ends_with(&to)))
                .and_then(|l| l.chars().next());
            let outcome = match (run.code, flag) {
                (Some(0), Some(' ' | '*' | '=')) => Outcome::Exited(0),
                (Some(code), Some('!')) if code != 0 => Outcome::Exited(code),
                // Anything else (no answer, a lost connection, a line not seen) may or may not have moved the branch.
                _ => Outcome::Unknown,
            };
            Ok(Ack {
                outcome,
                stdout_sha256: Some(kordlet_types::hash::sha256_hex(out.as_bytes())),
            })
        })
    }
}

/// The pull request merge methods a forge profile may allow.
pub const MERGE_METHODS: &[&str] = &["merge", "squash", "rebase"];

/// The longest pull request title, in characters.
pub const PR_TITLE_MAX: usize = 256;
/// The longest pull request body, in characters.
pub const PR_BODY_MAX: usize = 16_384;

/// A code forge repository's profile (private configuration): GitHub's REST API through the `gh` command.
#[derive(Debug, Clone, PartialEq)]
pub struct ForgeProfile {
    pub uri: String,
    /// `<owner>/<name>`.
    pub repo: String,
    /// The forge's host (`github.com`).
    pub host: String,
    /// The `gh` command to run.
    pub program: String,
    /// The custody store slot of the forge token (required: the custody process never uses another login).
    pub token_slot: kordlet_secrets::Slot,
    /// The base branches a pull request may target.
    pub bases: Vec<String>,
    /// The head branch prefixes a pull request may come from.
    pub heads: Vec<String>,
    /// The merge methods allowed, the first the default.
    pub merge_methods: Vec<String>,
}

impl ForgeProfile {
    pub fn check(&self) -> Result<(), String> {
        let part = |p: &str| {
            !p.is_empty()
                && !p.starts_with(['.', '-'])
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        };
        if !self.repo.split_once('/').is_some_and(|(o, n)| part(o) && part(n)) {
            return Err("a forge repository is <owner>/<name>".into());
        }
        if !part(&self.host) || !self.host.contains('.') {
            return Err("a forge host is a plain host name".into());
        }
        if self.program.is_empty() || self.program.starts_with('-') {
            return Err("a forge names the gh command it runs".into());
        }
        if self.bases.is_empty() || !self.bases.iter().all(|b| branch_ok(b)) {
            return Err("a forge names the base branches a pull request may target".into());
        }
        if self.heads.is_empty() || !self.heads.iter().all(|h| !h.is_empty() && !h.starts_with('-')) {
            return Err("a forge names the head branch prefixes a pull request may come from".into());
        }
        if self.merge_methods.is_empty() || !self.merge_methods.iter().all(|m| MERGE_METHODS.contains(&m.as_str())) {
            return Err(format!(
                "a forge's merge methods are among {}",
                MERGE_METHODS.join(", ")
            ));
        }
        Ok(())
    }
}

/// A code forge repository the custody process opens and merges pull requests on (`forge.pr_open`,
/// `forge.pr_merge`), with the token of its custody store. Its facts are the newest pull request per base and head
/// branch of the repository's own branches: `pr:<base>:<head>` = `<state>@<head revision>` (state `open`, `closed` or
/// `merged`) and `pr:<base>:<head>:number`, so a lost answer is proven by the pull request's state and head. A merge
/// names the head revision it merges (the forge refuses it when the head moved) and needs the pull request open on
/// exactly that revision.
pub struct ForgeRepo {
    pub profile: ForgeProfile,
    runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
    secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    manifest: TargetManifest,
}

/// What a pull request row says: `<state>@<head revision>`, `merged` when it was merged.
fn pr_state(row: &serde_json::Value) -> Option<String> {
    let merged = row.get("merged") == Some(&serde_json::Value::Bool(true))
        || row.get("merged_at").and_then(serde_json::Value::as_str).is_some();
    let state = if merged {
        "merged"
    } else {
        row.get("state").and_then(serde_json::Value::as_str)?
    };
    let head = row.pointer("/head/sha").and_then(serde_json::Value::as_str)?;
    Some(format!("{state}@{}", head.to_ascii_lowercase()))
}

impl ForgeRepo {
    pub fn new(
        profile: ForgeProfile,
        runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
        secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    ) -> Result<ForgeRepo, String> {
        profile.check()?;
        Ok(ForgeRepo {
            profile,
            runner,
            secrets,
            manifest: TargetManifest {
                kind: "forge".into(),
                effects: vec!["forge.pr_open".into(), "forge.pr_merge".into()],
            },
        })
    }

    /// Runs `gh api` once: `method` on `path`, with `body` as the request.
    fn api(&self, g: &LiveGrant, method: &str, path: &str, body: Option<Vec<u8>>) -> Result<ChildRun, String> {
        let token = credential(&*self.secrets, g, &self.profile.token_slot)?;
        let mut vars = vec![
            ("GH_TOKEN".to_string(), token.clone()),
            ("GH_PROMPT_DISABLED".to_string(), "1".to_string()),
            ("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string()),
        ];
        if self.profile.host != "github.com" {
            vars.push(("GH_ENTERPRISE_TOKEN".into(), token));
        }
        let mut argv: Vec<String> = [
            self.profile.program.as_str(),
            "api",
            "--hostname",
            &self.profile.host,
            "--method",
            method,
            path,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if body.is_some() {
            argv.extend(["--input".to_string(), "-".to_string()]);
        }
        let deadline = if method == "GET" {
            READ_DEADLINE
        } else {
            PUBLISH_DEADLINE
        };
        // A private working directory of its own, never the shared temporary directory, where any user could leave
        // files the command would pick up (a `.git` or a configuration it reads from its working directory).
        let cwd = PrivateCwd::new().map_err(|e| format!("gh's private working directory cannot be made: {e}"))?;
        Ok(run_child(
            &*self.runner,
            argv,
            cwd.path(),
            child_env(vars),
            body,
            deadline,
        ))
    }

    fn pair(&self, effect: &EffectRequest) -> Result<(String, String, String), Refusal> {
        let text = |k: &str| {
            effect
                .params
                .get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (base, head, revision) = (text("base"), text("head"), text("revision"));
        if !full_revision(&revision) {
            return Err(Refusal::new("a pull request effect names its full head revision"));
        }
        if !self.profile.bases.contains(&base) {
            return Err(Refusal::new(format!("{base} is not a base branch this forge enrolls")));
        }
        if !branch_ok(&head) || head == base || !self.profile.heads.iter().any(|p| head.starts_with(p.as_str())) {
            return Err(Refusal::new(format!("{head} is not a head branch this forge enrolls")));
        }
        Ok((base, head, revision))
    }
}

impl TargetDriver for ForgeRepo {
    fn manifest(&self) -> &TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &TargetSpec) -> Result<(), Refusal> {
        (target.uri == self.profile.uri)
            .then_some(())
            .ok_or_else(|| Refusal::new("the target is not this forge repository"))
    }

    fn plan(&self, effect: &EffectRequest, facts: &Facts) -> Result<EffectPlan, Refusal> {
        if !effect.argv.is_empty() {
            return Err(Refusal::new("a forge effect takes typed parameters only"));
        }
        let repo = &self.profile.repo;
        let (preconditions, argv, body) = match effect.effect_type.as_str() {
            "forge.pr_open" => {
                only_text(&effect.params, &["base", "head", "revision", "title", "body"])?;
                let (base, head, _) = self.pair(effect)?;
                let text = |k: &str| {
                    effect
                        .params
                        .get(k)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                };
                let (title, body) = (text("title"), text("body"));
                if title.trim().is_empty()
                    || title.chars().count() > PR_TITLE_MAX
                    || title.chars().any(char::is_control)
                {
                    return Err(Refusal::new(format!(
                        "a pull request's title is 1 to {PR_TITLE_MAX} characters on one line"
                    )));
                }
                if body.chars().count() > PR_BODY_MAX
                    || body.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
                {
                    return Err(Refusal::new(format!(
                        "a pull request's body is at most {PR_BODY_MAX} characters of text"
                    )));
                }
                let key = format!("pr:{base}:{head}");
                if !effect.dry_run && facts.get(&key).is_some_and(|s| s.starts_with("open@")) {
                    return Err(Refusal::new(format!(
                        "a pull request from {head} to {base} is open already"
                    )));
                }
                let mut request = serde_json::json!({"title": title, "head": head, "base": base});
                if !body.is_empty() {
                    request["body"] = serde_json::json!(body);
                }
                (
                    vec![],
                    vec!["gh".to_string(), "POST".into(), format!("repos/{repo}/pulls")],
                    request,
                )
            }
            "forge.pr_merge" => {
                only_text(&effect.params, &["base", "head", "revision", "method"])?;
                let (base, head, revision) = self.pair(effect)?;
                let method = effect
                    .params
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&self.profile.merge_methods[0]);
                if !self.profile.merge_methods.iter().any(|m| m == method) {
                    return Err(Refusal::new(format!(
                        "{method} is not a merge method this forge allows"
                    )));
                }
                let key = format!("pr:{base}:{head}");
                // The pull request must be open on exactly the revision the merge names when it is sent.
                let open = crate::facts::Expect {
                    key: key.clone(),
                    equals: Some(format!("open@{revision}")),
                };
                let number = match facts.get(&format!("{key}:number")) {
                    Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => n.to_string(),
                    _ if effect.dry_run => "<number>".to_string(),
                    _ => {
                        return Err(Refusal::new(format!(
                            "no pull request from {head} to {base} was observed"
                        )));
                    }
                };
                let request = serde_json::json!({"sha": revision, "merge_method": method});
                (
                    vec![open],
                    vec![
                        "gh".to_string(),
                        "PUT".into(),
                        format!("repos/{repo}/pulls/{number}/merge"),
                    ],
                    request,
                )
            }
            _ => {
                return Err(Refusal::new("a forge plans forge.pr_open and forge.pr_merge only"));
            }
        };
        require_read_back(effect)?;
        Ok(EffectPlan {
            tier: 2,
            preconditions,
            steps: vec![PlanStep {
                effect_type: effect.effect_type.clone(),
                target: effect.target.clone(),
                argv,
                stdin: Some(body.to_string()),
                dry_run: effect.dry_run,
            }],
            postconditions: effect.expect.clone(),
            rollback: vec![],
        })
    }

    fn refusal(&self, _effect: &EffectRequest, _facts: &Facts) -> Option<Refusal> {
        None
    }

    fn observe<'a>(&'a self, g: &'a LiveGrant, _target: &'a TargetSpec) -> BoxFut<'a, Result<Facts, FailureCode>> {
        Box::pin(async move {
            let path = format!(
                "repos/{}/pulls?state=all&per_page=100&sort=created&direction=desc",
                self.profile.repo
            );
            let run = self.api(g, "GET", &path, None).map_err(read_failed)?;
            let rows: Vec<serde_json::Value> = match (run.code, serde_json::from_slice(&run.stdout)) {
                (Some(0), Ok(serde_json::Value::Array(rows))) => rows,
                _ => return Err(read_failed("the forge's pull requests could not be read")),
            };
            // A side is the repository's own only when it names the repository: a pull request whose head repository
            // was deleted (`"repo": null`, a removed fork) is never taken for one of its own branches.
            let own = |row: &serde_json::Value, side: &str| {
                row.pointer(&format!("/{side}/repo/full_name"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(&self.profile.repo))
            };
            // The newest pull request per base and head of this repository's own branches.
            let mut newest: BTreeMap<String, (u64, String)> = BTreeMap::new();
            for row in rows.iter().filter(|r| own(r, "base") && own(r, "head")) {
                let base = row
                    .pointer("/base/ref")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let head = row
                    .pointer("/head/ref")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                // Only pull requests between enrolled branches, as this forge's effects name them.
                if !self.profile.bases.iter().any(|b| b == base)
                    || !self.profile.heads.iter().any(|p| head.starts_with(p.as_str()))
                {
                    continue;
                }
                let (Some(number), Some(base), Some(head), Some(state)) = (
                    row.get("number").and_then(serde_json::Value::as_u64),
                    row.pointer("/base/ref").and_then(serde_json::Value::as_str),
                    row.pointer("/head/ref").and_then(serde_json::Value::as_str),
                    pr_state(row),
                ) else {
                    continue;
                };
                let key = format!("pr:{base}:{head}");
                if newest.get(&key).is_none_or(|(n, _)| *n < number) {
                    newest.insert(key, (number, state));
                }
            }
            let mut values = BTreeMap::new();
            for (key, (number, state)) in newest {
                values.insert(format!("{key}:number"), number.to_string());
                values.insert(key, state);
            }
            Ok(Facts {
                values,
                read_at_us: now_us(),
                ttl_s: PUBLICATION_FACTS_TTL_S,
                boot_id: String::new(),
            })
        })
    }

    fn perform<'a>(&'a self, g: &'a LiveGrant, step: &'a PlanStep) -> BoxFut<'a, Result<Ack, FailureCode>> {
        Box::pin(async move {
            // Only the two requests this driver plans, with a JSON body: anything else sends nothing.
            let pulls = format!("repos/{}/pulls", self.profile.repo);
            let merge = |path: &str| {
                path.strip_prefix(&format!("{pulls}/"))
                    .and_then(|r| r.strip_suffix("/merge"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            };
            let request = match step.argv.as_slice() {
                [gh, method, path] if gh == "gh" && method == "POST" && *path == pulls => Some((method, path)),
                [gh, method, path] if gh == "gh" && method == "PUT" && merge(path) => Some((method, path)),
                _ => None,
            };
            let body = step
                .stdin
                .as_deref()
                .filter(|b| serde_json::from_str::<serde_json::Value>(b).is_ok_and(|v| v.is_object()));
            let (Some((method, path)), Some(body), false) = (request, body, step.dry_run) else {
                return Ok(not_sent());
            };
            let Ok(run) = self.api(g, method, path, Some(body.as_bytes().to_vec())) else {
                return Ok(not_sent());
            };
            if run.not_started {
                return Ok(not_sent());
            }
            // A clean exit is the forge's yes; an HTTP refusal of the request itself (a 4xx the forge answered,
            // except a timeout) is its no. Anything else (no exit, a server error, a lost connection) may or may not
            // have happened: observe, never resend.
            let status = serde_json::from_slice::<serde_json::Value>(&run.stdout)
                .ok()
                .and_then(|v| match v.get("status") {
                    Some(serde_json::Value::String(s)) => s.parse::<u16>().ok(),
                    Some(serde_json::Value::Number(n)) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
                    _ => None,
                });
            let outcome = match (run.code, status) {
                (Some(0), _) => Outcome::Exited(0),
                (Some(code), Some(s)) if code != 0 && (400..500).contains(&s) && s != 408 => Outcome::Exited(code),
                _ => Outcome::Unknown,
            };
            Ok(Ack {
                outcome,
                stdout_sha256: Some(kordlet_types::hash::sha256_hex(&run.stdout)),
            })
        })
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

    // The custody configuration's targets build their drivers: an SSH host (with the tier profile the controller
    // classifies by), a hypervisor node over its enrolled tool, a device; an unknown kind, an unknown field, unsound
    // tiers, a node tool without an inventory and a device whose URI does not name its serial are refused; any target
    // is observable, while an effect resolves only where its driver plans it.
    #[test]
    fn the_custody_configuration_builds_each_targets_driver() {
        let runner: Arc<dyn kordlet_proc::run::Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let stage = std::path::Path::new("/var/kordlet/fx/stage");
        let secrets = || -> Arc<dyn kordlet_secrets::SecretStore> {
            Arc::new(kordlet_secrets::file::FileStore::new("/var/kordlet/fx/store"))
        };
        let ssh = serde_json::json!({"kind": "ssh", "uri": "ssh:lab:host-a", "host": "host-a",
            "read_only": [["uptime"]], "mutating": [["systemctl", "restart"]], "mutating_tier": 2, "highest_tier": 3,
            "blast_radius": "host", "observe": {"boot_id": ["cat", "/proc/sys/kernel/random/boot_id"]},
            "facts_ttl_s": 300});
        let node = serde_json::json!({"kind": "hv_node", "uri": "hv:lab:node:n1", "resettable": [101],
            "ops": {"inventory": ["nodetool", "list"], "start": ["nodetool", "start", "{vmid}"]}});
        let device = serde_json::json!({"kind": "device", "uri": "device:lab:board:SN42", "port": "/dev/ttyUSB0",
            "serial": "SN42", "blast_radius": "bench", "read_identity": ["devtool", "id", "{port}"],
            "flash": ["devtool", "flash", "{port}", "{file}"], "dispatch": [], "read_firmware": ["devtool", "fw"]});
        let (targets, described) = configured(
            &[ssh.clone(), node.clone(), device.clone()],
            runner.clone(),
            stage,
            secrets(),
        )
        .unwrap();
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
                configured(std::slice::from_ref(&bad), runner.clone(), stage, secrets()).is_err(),
                "{bad}"
            );
        }
        assert!(
            configured(&[ssh.clone(), ssh], runner, stage, secrets()).is_err(),
            "a target is configured once"
        );
    }

    // The custody drivers' targets build from the configuration: a guest through its node's guest_exec (described with
    // its tier profile, which the controller rates its commands by), a git remote, a forge and a deploy target; a guest
    // whose node has no guest_exec, a forge without its token slot, a token for a remote that is not HTTPS, credentials
    // in a remote's URL, a deploy command without its revision and a production deploy target that would plan
    // deploy.run are refused.
    #[test]
    fn the_custody_drivers_targets_build_from_the_configuration() {
        let runner: Arc<dyn kordlet_proc::run::Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let stage = std::path::Path::new("/var/kordlet/fx/stage");
        let secrets: Arc<dyn kordlet_secrets::SecretStore> =
            Arc::new(kordlet_secrets::file::FileStore::new("/var/kordlet/fx/store"));
        let node = serde_json::json!({"kind": "hv_node", "uri": "hv:lab:node:n1",
            "ops": {"inventory": ["nodetool", "list"], "guest_exec": ["nodetool", "exec", "{vmid}", "--", "{argv}"]}});
        let guest = serde_json::json!({"kind": "hv_guest", "uri": "hv:lab:node:n1/vm/101", "node": "hv:lab:node:n1",
            "vmid": 101, "read_only": [["uptime"]], "mutating": [["systemctl", "restart"]], "mutating_tier": 2,
            "highest_tier": 3, "blast_radius": "vm", "observe": {"boot_id": ["uptime"]}, "facts_ttl_s": 60});
        let remote = serde_json::json!({"kind": "git_remote", "uri": "git:lab:project",
            "remote": "https://forge.example/owner/repo.git", "source": "/var/kordlet/fx/mirror.git",
            "branches": ["kordlet/"], "protected": ["main"], "token_slot": "forge/token"});
        let forge = serde_json::json!({"kind": "forge", "uri": "forge:lab:project", "repo": "owner/repo",
            "token_slot": "forge/token", "bases": ["main"], "heads": ["kordlet/"]});
        let deploy = serde_json::json!({"kind": "deploy", "uri": "deploy:lab:staging", "environment": "staging",
            "command": ["/opt/deploy/deploytool", "--rev={revision}", "{environment}"], "health_url": "https://app.example/health"});
        let all = [
            node.clone(),
            guest.clone(),
            remote.clone(),
            forge.clone(),
            deploy.clone(),
        ];
        let (targets, described) = configured(&all, runner.clone(), stage, secrets.clone()).unwrap();
        assert_eq!(
            targets.uris(),
            [
                "deploy:lab:staging",
                "forge:lab:project",
                "git:lab:project",
                "hv:lab:node:n1",
                "hv:lab:node:n1/vm/101"
            ]
        );
        assert_eq!(
            described[1]["effects"],
            serde_json::json!(["vm.guest_exec", "probe.read"])
        );
        assert_eq!(
            described[1]["tiers"]["mutating"],
            serde_json::json!([["systemctl", "restart"]])
        );
        assert_eq!(described[2]["effects"], serde_json::json!(["git.push"]));
        assert_eq!(
            described[3]["effects"],
            serde_json::json!(["forge.pr_open", "forge.pr_merge"])
        );
        assert_eq!(described[4]["effects"], serde_json::json!(["deploy.run"]));
        assert!(described[2].get("tiers").is_none());
        let with = |mut v: serde_json::Value, k: &str, x: serde_json::Value| {
            v[k] = x;
            v
        };
        let bare_node = serde_json::json!({"kind": "hv_node", "uri": "hv:lab:node:n1",
            "ops": {"inventory": ["nodetool", "list"]}});
        for bad in [
            vec![bare_node, guest.clone()],
            vec![
                node.clone(),
                with(
                    guest.clone(),
                    "observe",
                    serde_json::json!({"x": ["systemctl", "restart", "a"]}),
                ),
            ],
            vec![with(forge.clone(), "token_slot", serde_json::Value::Null)],
            vec![with(
                remote.clone(),
                "remote",
                serde_json::json!("ssh://forge.example/owner/repo.git"),
            )],
            vec![with(
                remote.clone(),
                "remote",
                serde_json::json!("https://user:pw@forge.example/repo.git"),
            )],
            vec![with(remote.clone(), "remote", serde_json::json!("ext::sh -c id"))],
            vec![with(
                deploy.clone(),
                "command",
                serde_json::json!(["/opt/deploy/deploytool", "now"]),
            )],
            vec![with(
                deploy.clone(),
                "health_url",
                serde_json::json!("ftp://app.example/health"),
            )],
            vec![with(deploy.clone(), "token_env", serde_json::json!("PATH"))],
        ] {
            assert!(
                configured(&bad, runner.clone(), stage, secrets.clone()).is_err(),
                "{bad:?}"
            );
        }
        let (prod, described) = configured(
            &[with(deploy, "production", serde_json::json!(true))],
            runner,
            stage,
            secrets,
        )
        .unwrap();
        assert_eq!(described[0]["effects"], serde_json::json!(["deploy.production"]));
        assert!(prod.resolve("deploy:lab:staging", "deploy.run").is_err());
    }

    /// A child's argv and the environment it was given.
    type Child = (Vec<String>, Vec<(std::ffi::OsString, std::ffi::OsString)>);

    /// Records each child's argv and environment, and its working directory with that directory's mode while it ran;
    /// answers `ls-remote` with one branch and `gh api` with [`PULLS`].
    struct Recording {
        children: std::sync::Mutex<Vec<Child>>,
        cwds: std::sync::Mutex<Vec<(std::path::PathBuf, Option<u32>)>>,
    }

    /// A forge's pull requests: one of its own, one whose head repository was deleted, one from a fork.
    const PULLS: &str = r#"[
        {"number": 3, "state": "open", "head": {"sha": "cccccccccccccccccccccccccccccccccccccccc", "ref": "kordlet/c",
         "repo": {"full_name": "fork/repo"}}, "base": {"ref": "main", "repo": {"full_name": "owner/repo"}}},
        {"number": 2, "state": "open", "head": {"sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "ref": "kordlet/b",
         "repo": null}, "base": {"ref": "main", "repo": {"full_name": "owner/repo"}}},
        {"number": 1, "state": "open", "head": {"sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "ref": "kordlet/a",
         "repo": {"full_name": "Owner/Repo"}}, "base": {"ref": "main", "repo": {"full_name": "owner/repo"}}}
    ]"#;

    impl kordlet_proc::run::Runner for Recording {
        fn run(
            &self,
            cmd: &kordlet_proc::run::BoundedCommand,
            sink: &mut dyn kordlet_proc::run::OutputSink,
            _: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::run::RunResult, kordlet_proc::run::RunError> {
            let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let env = kordlet_proc::env::build_env(&cmd.env, std::env::vars_os(), &Default::default());
            if argv.iter().any(|a| a == "ls-remote") {
                sink.stdout(format!("{}\trefs/heads/kordlet/x\n", "ab".repeat(20)).as_bytes());
            }
            if argv.get(1).is_some_and(|a| a == "api") {
                sink.stdout(PULLS.as_bytes());
            }
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(&cmd.cwd).ok().map(|m| m.permissions().mode() & 0o777)
            };
            #[cfg(not(unix))]
            let mode = std::fs::metadata(&cmd.cwd).ok().map(|_| 0o700);
            self.cwds.lock().unwrap().push((cmd.cwd.clone(), mode));
            self.children.lock().unwrap().push((argv, env));
            Ok(kordlet_proc::run::RunResult {
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    // An HTTPS remote's token reaches git as an Authorization header for exactly that remote, in the child's
    // environment configuration only: never its argv, never the remote's URL; no credential helper of the custody
    // user's runs, and the remote's heads are its facts.
    #[test]
    fn a_remote_token_is_a_header_in_the_git_childs_environment_only() {
        use kordlet_secrets::SecretStore as _;
        let tmp = tempfile::tempdir().unwrap();
        let token = "remote-token-0123456789abcdef";
        let g = kordlet_testkit::sut::test_grant();
        let store = kordlet_secrets::file::FileStore::new(tmp.path().join("store"));
        store
            .write(
                &g,
                &"git/token".parse().unwrap(),
                &kordlet_secrets::Secret::from_string(token.into()),
            )
            .unwrap();
        let runner = Arc::new(Recording {
            children: Default::default(),
            cwds: Default::default(),
        });
        let remote = GitRemote::new(
            GitRemoteProfile {
                uri: "git:lab:project".into(),
                remote: "https://forge.example/owner/repo.git".into(),
                source: tmp.path().to_path_buf(),
                branches: vec!["kordlet/".into()],
                protected: vec![],
                token_slot: Some("git/token".parse().unwrap()),
                username: "x-access-token".into(),
            },
            runner.clone(),
            Arc::new(store),
        )
        .unwrap();
        let facts = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(remote.observe(&g, &spec("git:lab:project")))
            .unwrap();
        assert_eq!(facts.get("ref:kordlet/x"), Some("ab".repeat(20).as_str()));
        let children = runner.children.lock().unwrap();
        let (argv, env) = &children[0];
        assert!(argv.iter().all(|a| !a.contains(token)));
        assert!(argv.windows(2).any(|w| w[0] == "-c" && w[1] == "credential.helper="));
        let get = |k: &str| {
            env.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(
            get("GIT_CONFIG_KEY_0").as_deref(),
            Some("http.https://forge.example/owner/repo.git.extraHeader")
        );
        assert_eq!(
            get("GIT_CONFIG_VALUE_0"),
            Some(format!(
                "Authorization: Basic {}",
                base64(format!("x-access-token:{token}").as_bytes())
            ))
        );
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"a"), "YQ==");
    }

    /// Asserts the children ran in fresh private directories of their own, gone after them.
    fn private_cwds(runner: &Recording) {
        let cwds = runner.cwds.lock().unwrap();
        assert!(!cwds.is_empty());
        for (cwd, mode) in cwds.iter() {
            assert_ne!(cwd, &std::env::temp_dir(), "never the shared temporary directory");
            assert!(cwd.starts_with(std::env::temp_dir()), "{}", cwd.display());
            assert_eq!(*mode, Some(0o700), "{}", cwd.display());
            assert!(!cwd.exists(), "removed after the child: {}", cwd.display());
        }
    }

    // The forge's facts are its own pull requests only: one whose head repository was deleted (`"repo": null`) or
    // lives in a fork is never taken for one of the repository's branches. `gh` runs in a private directory of its
    // own, never the shared temporary directory.
    #[test]
    fn a_forge_reads_only_its_own_pull_requests_and_gh_runs_in_a_private_directory() {
        use kordlet_secrets::SecretStore as _;
        let tmp = tempfile::tempdir().unwrap();
        let g = kordlet_testkit::sut::test_grant();
        let store = kordlet_secrets::file::FileStore::new(tmp.path().join("store"));
        store
            .write(
                &g,
                &"forge/token".parse().unwrap(),
                &kordlet_secrets::Secret::from_string("forge-token-0123456789".into()),
            )
            .unwrap();
        let runner = Arc::new(Recording {
            children: Default::default(),
            cwds: Default::default(),
        });
        let forge = ForgeRepo::new(
            ForgeProfile {
                uri: "forge:lab:project".into(),
                repo: "owner/repo".into(),
                host: "github.com".into(),
                program: "gh".into(),
                token_slot: "forge/token".parse().unwrap(),
                bases: vec!["main".into()],
                heads: vec!["kordlet/".into()],
                merge_methods: vec!["merge".into()],
            },
            runner.clone(),
            Arc::new(store),
        )
        .unwrap();
        let facts = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(forge.observe(&g, &spec("forge:lab:project")))
            .unwrap();
        assert_eq!(
            facts.get("pr:main:kordlet/a"),
            Some(format!("open@{}", "a".repeat(40)).as_str())
        );
        assert_eq!(
            facts.get("pr:main:kordlet/b"),
            None,
            "a deleted head repository is not the repository's own"
        );
        assert_eq!(
            facts.get("pr:main:kordlet/c"),
            None,
            "a fork's branch is not the repository's own"
        );
        private_cwds(&runner);
    }

    /// A health address that reports nothing.
    struct Silent;

    impl crate::deploy::RevisionRead for Silent {
        fn read<'a>(&'a self, _: &'a LiveGrant) -> BoxFut<'a, Result<(u16, Option<String>), String>> {
            Box::pin(async { Ok((503, None)) })
        }
    }

    // A deploy command's program is an absolute path (never looked up on the custody process's PATH) and, with no
    // directory enrolled, runs in a private directory of its own; a production deploy's health address, which proves a
    // tier 3 deploy, is HTTPS unless it is on this machine.
    #[test]
    fn a_deploy_command_is_absolute_in_a_private_directory_and_a_production_health_address_is_https_or_local() {
        let profile = |command: &[&str], production: bool| crate::deploy::DeployProfile {
            uri: "deploy:lab:prod".into(),
            environment: "prod".into(),
            command: command.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            deadline_s: 5,
            settle_s: 0,
            production,
            token_slot: None,
            token_env: None,
        };
        for relative in [
            &["deploytool", "{revision}"][..],
            &["./deploy.sh", "{revision}"],
            &["bin/deploy", "{revision}"],
        ] {
            assert!(profile(relative, false).check().is_err(), "{relative:?}");
        }
        assert!(profile(&["/opt/deploy/deploytool", "{revision}"], true).check().is_ok());
        for bad in [
            "http://app.example/health",
            "http://intranet.example:8080/health",
            "http://127.0.0.1.example/health",
        ] {
            assert!(crate::deploy::HttpRevision::production(bad, None).is_err(), "{bad}");
            assert!(
                crate::deploy::HttpRevision::new(bad, None).is_ok(),
                "{bad} is fine for a non-production target"
            );
        }
        for good in [
            "https://app.example/health",
            "http://127.0.0.1:8080/health",
            "http://localhost/health",
            "http://[::1]:9/health",
        ] {
            assert!(crate::deploy::HttpRevision::production(good, None).is_ok(), "{good}");
        }
        let deploy = |production: bool, url: &str| {
            serde_json::json!({"kind": "deploy", "uri": "deploy:lab:prod", "environment": "prod",
                "command": ["/opt/deploy/deploytool", "{revision}"], "health_url": url, "production": production})
        };
        let runner: Arc<dyn kordlet_proc::run::Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let secrets: Arc<dyn kordlet_secrets::SecretStore> =
            Arc::new(kordlet_secrets::file::FileStore::new("/var/kordlet/fx/store"));
        let stage = std::path::Path::new("/var/kordlet/fx/stage");
        let build = |v| configured(&[v], runner.clone(), stage, secrets.clone()).map(|_| ());
        assert!(build(deploy(true, "http://app.example/health")).is_err());
        assert!(build(deploy(false, "http://app.example/health")).is_ok());
        assert!(build(deploy(true, "https://app.example/health")).is_ok());

        let recording = Arc::new(Recording {
            children: Default::default(),
            cwds: Default::default(),
        });
        let target = crate::deploy::DeployTarget::new(
            profile(&["/opt/deploy/deploytool", "{revision}"], false),
            recording.clone(),
            Arc::new(Silent),
            secrets,
        )
        .unwrap();
        let revision = "d".repeat(40);
        let step = PlanStep {
            effect_type: "deploy.run".into(),
            target: "deploy:lab:prod".into(),
            argv: target.profile.argv(&revision),
            stdin: None,
            dry_run: false,
        };
        let g = kordlet_testkit::sut::test_grant();
        let ack = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(target.perform(&g, &step))
            .unwrap();
        assert_eq!(ack.outcome, Outcome::Exited(0));
        private_cwds(&recording);
    }

    // The read-back rule each driver requires is the one `policy/effect_classes.toml` names for its effect type, filled
    // from the same parameters, so the payload the controller builds always carries what the custody process requires.
    #[test]
    fn the_drivers_read_back_rules_are_the_policys() {
        let policy: toml::Table = toml::from_str(include_str!("../../../policy/effect_classes.toml")).unwrap();
        let table = policy["read_back"].as_table().unwrap();
        let rev = "d".repeat(40);
        let params = serde_json::json!({"branch": "kordlet/x", "base": "main", "head": "kordlet/x", "revision": rev});
        let fill = |t: &str| {
            ["branch", "base", "head", "revision"]
                .iter()
                .fold(t.to_string(), |t, k| {
                    t.replace(&format!("{{{k}}}"), params[*k].as_str().unwrap())
                })
        };
        for effect in [
            "git.push",
            "forge.pr_open",
            "forge.pr_merge",
            "deploy.run",
            "deploy.production",
        ] {
            let rules = table[effect].as_array().unwrap();
            assert_eq!(rules.len(), 1, "{effect}");
            let key = fill(rules[0]["key"].as_str().unwrap());
            let equals = rules[0].get("equals").and_then(|e| e.as_str()).map(fill);
            assert_eq!(
                read_back_rule(effect, &params),
                Some(crate::facts::Expect { key, equals }),
                "{effect}"
            );
        }
        assert_eq!(table.len(), 5, "every rule has its driver");
        assert_eq!(read_back_rule("vm.guest_exec", &params), None);
    }
}
