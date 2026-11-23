//! Deploy health: after an environment's deploy commands ran, did the enrolled health address report the exact revision
//! that was deployed?
//!
//! A deploy is healthy only with exact evidence: the enrolled URL answers 2xx and, when the environment names a revision
//! field, the JSON answer carries the deployed head in it. Anything short of that is never "the new revision is
//! serving", and a refusal is never "the old revision is serving" either. A 403 or a refused connection means the
//! probing address is probably not on the environment's allowlist: the receipt says `health_unverified` with the cause,
//! so the owner can check from an allowlisted node instead of reading a failed deploy. Where the probe runs is part of
//! the environment (`health_from`): the deploying worker (v1's behaviour, kept for imported environments), the
//! controller, or a named node.
//!
//! [`DeployTarget`] is the custody process's deploy driver (`deploy.run`, `deploy.production`, P8-02): the enrolled
//! deploy command run once for a full revision, its outcome read back from the same health address.
//!
//! Ported from `swarmhub/worker.py:1587-1614` (the health request) and `swarmhub/environments.py:156-186` (what the
//! controller accepts as healthy). [`DeployReceipt::to_v1`] produces v1's result shape at the v1 boundary.

use std::str::FromStr;
use std::time::Duration;

use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

/// The largest health answer read when a revision field is checked.
pub const HEALTH_BODY_MAX: usize = 65_536;
/// How long one health request may take.
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(20);

/// Where an environment's health probe runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum HealthFrom {
    /// The worker that deployed. v1's behaviour.
    Worker,
    /// The controller's own address.
    Controller,
    /// A named node whose address is on the environment's allowlist.
    Node(String),
}

impl FromStr for HealthFrom {
    type Err = DeployError;

    fn from_str(text: &str) -> Result<Self, DeployError> {
        match text {
            "worker" => Ok(HealthFrom::Worker),
            "controller" => Ok(HealthFrom::Controller),
            _ => match text.strip_prefix("node:") {
                Some(id)
                    if (1..=96).contains(&id.len())
                        && id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) =>
                {
                    Ok(HealthFrom::Node(id.to_string()))
                }
                _ => Err(DeployError::Invalid("Invalid health probe origin".into())),
            },
        }
    }
}

impl TryFrom<String> for HealthFrom {
    type Error = DeployError;
    fn try_from(text: String) -> Result<Self, DeployError> {
        text.parse()
    }
}

impl From<HealthFrom> for String {
    fn from(from: HealthFrom) -> String {
        match from {
            HealthFrom::Worker => "worker".into(),
            HealthFrom::Controller => "controller".into(),
            HealthFrom::Node(id) => format!("node:{id}"),
        }
    }
}

/// Where the code that calls [`run`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeSite {
    /// A worker, with the node identifier the environment may name.
    Worker {
        node: String,
    },
    Controller,
}

impl ProbeSite {
    /// Whether an environment's probe runs from here.
    pub fn serves(&self, from: &HealthFrom) -> bool {
        match (self, from) {
            (ProbeSite::Worker { .. }, HealthFrom::Worker) | (ProbeSite::Controller, HealthFrom::Controller) => true,
            (ProbeSite::Worker { node }, HealthFrom::Node(id)) => node == id,
            _ => false,
        }
    }
}

/// An enrolled environment's health settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub name: String,
    pub health_url: String,
    /// The JSON field of the answer that holds the deployed revision. Without one only the status is checked.
    #[serde(default)]
    pub health_commit_field: Option<String>,
    pub health_from: HealthFrom,
}

/// A deploy that cannot be checked at all.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeployError {
    #[error("{0}")]
    Invalid(String),
}

impl Environment {
    /// The enrolled address and field are acceptable: `http` or `https`, a host, no credentials and no fragment; a
    /// revision field of 1 to 128 characters.
    pub fn validate(&self) -> Result<Url, DeployError> {
        let url =
            Url::parse(&self.health_url).map_err(|_| DeployError::Invalid("Invalid enrolled health URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(DeployError::Invalid("Invalid enrolled health URL".into()));
        }
        if let Some(field) = &self.health_commit_field
            && !(1..=128).contains(&field.chars().count())
        {
            return Err(DeployError::Invalid(
                "Health revision field differs from local enrollment".into(),
            ));
        }
        Ok(url)
    }
}

/// What the health address answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReply {
    pub status: u16,
    /// At most [`HEALTH_BODY_MAX`] + 1 bytes.
    pub body: Vec<u8>,
}

/// Why the health address could not be asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeError {
    /// The connection was refused or could not be made.
    Refused,
    Timeout,
    Failed,
}

/// One bounded request for the health address, without following a redirect.
pub trait HealthGet: Send + Sync {
    fn get(&self, url: &str) -> Result<HealthReply, ProbeError>;
}

/// The health request over `kordlet-net`. The enrolled address is trusted, so its host may be reached over plain HTTP.
pub struct NetHealth {
    grant: LiveGrant,
    runtime: tokio::runtime::Handle,
}

impl NetHealth {
    pub fn new(grant: LiveGrant, runtime: tokio::runtime::Handle) -> NetHealth {
        NetHealth { grant, runtime }
    }
}

impl HealthGet for NetHealth {
    fn get(&self, url: &str) -> Result<HealthReply, ProbeError> {
        let parsed = Url::parse(url).map_err(|_| ProbeError::Failed)?;
        let host = parsed.host_str().ok_or(ProbeError::Failed)?;
        let client = Client::try_new(NetPolicy::new().allow_http(host, parsed.port_or_known_default()))
            .map_err(|_| ProbeError::Failed)?;
        let request = Request::get(url)
            .map_err(|_| ProbeError::Failed)?
            .timeout(HEALTH_TIMEOUT)
            .max_body(HEALTH_BODY_MAX + 1)
            .allow_truncated();
        match self.runtime.block_on(client.send(&self.grant, request)) {
            Ok(reply) => Ok(HealthReply {
                status: reply.status.as_u16(),
                body: reply.body.to_vec(),
            }),
            // v1 refuses a redirect and keeps its status.
            Err(NetError::Redirect { status }) => Ok(HealthReply {
                status,
                body: Vec::new(),
            }),
            Err(NetError::Connect) => Err(ProbeError::Refused),
            Err(NetError::Timeout) => Err(ProbeError::Timeout),
            Err(_) => Err(ProbeError::Failed),
        }
    }
}

/// What the health probe established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployStatus {
    /// The address answered 2xx and, where a field is named, with the deployed head.
    Healthy,
    /// The address answered, and not with the deployed head or a 2xx.
    Unhealthy,
    /// The address could not be asked (a 403, a refused connection, a timeout) or the probe runs elsewhere. Nothing is
    /// known about which revision serves.
    HealthUnverified,
}

/// The health evidence of one deploy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub url: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// What the answer reported in the revision field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For `health_unverified`: what probably went wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probable_cause: Option<String>,
}

/// The receipt of a deploy's health check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployReceipt {
    pub environment: String,
    /// The head that was deployed.
    pub head: String,
    pub status: DeployStatus,
    pub health: Health,
    pub probed_from: HealthFrom,
}

/// The cause of a refused or forbidden health request.
pub const ADDRESS_NOT_ALLOWLISTED: &str = "address_not_allowlisted";

impl DeployReceipt {
    pub fn is_healthy(&self) -> bool {
        self.status == DeployStatus::Healthy
    }

    /// The receipt in v1's job result shape: `ok`, `summary` and `data.health`. v1 has no "unverified": its health
    /// is not ok, and `health_unverified` with the cause rides along for anything that understands it.
    pub fn to_v1(&self) -> Value {
        let ok = self.health.ok;
        let mut health = json!({"url": self.health.url, "ok": ok});
        if let Some(status) = self.health.status {
            health["status"] = json!(status);
        }
        if let Some(revision) = &self.health.revision {
            health["revision"] = revision.clone();
        }
        if let Some(error) = &self.health.error {
            health["error"] = json!(error);
        }
        if self.status == DeployStatus::HealthUnverified {
            health["health_unverified"] = json!(true);
            if let Some(cause) = &self.health.probable_cause {
                health["probable_cause"] = json!(cause);
            }
        }
        json!({
            "ok": ok,
            "summary": if ok { "Deployment commands and configured health check passed." }
                else { "Deployment commands completed, but configured health check failed." },
            "data": {"health": health},
        })
    }
}

fn receipt(env: &Environment, head: &str, status: DeployStatus, health: Health) -> DeployReceipt {
    DeployReceipt {
        environment: env.name.clone(),
        head: head.to_string(),
        status,
        health,
        probed_from: env.health_from.clone(),
    }
}

/// Checks the health of a deploy of `head` to `env` from `site`. An environment whose probe runs elsewhere is not
/// asked from here: its receipt is `health_unverified`, and the probe belongs where `health_from` says.
pub fn run(
    env: &Environment,
    head: &str,
    site: &ProbeSite,
    probe: &dyn HealthGet,
) -> Result<DeployReceipt, DeployError> {
    env.validate()?;
    let mut health = Health {
        url: env.health_url.clone(),
        ok: false,
        status: None,
        revision: None,
        error: None,
        probable_cause: None,
    };
    if !site.serves(&env.health_from) {
        health.probable_cause = Some("probe_runs_elsewhere".into());
        return Ok(receipt(env, head, DeployStatus::HealthUnverified, health));
    }
    let reply = match probe.get(&env.health_url) {
        Ok(reply) => reply,
        Err(error) => {
            health.error = Some("health_request_failed".into());
            health.probable_cause = Some(
                match error {
                    ProbeError::Refused => ADDRESS_NOT_ALLOWLISTED,
                    ProbeError::Timeout | ProbeError::Failed => "unreachable",
                }
                .into(),
            );
            return Ok(receipt(env, head, DeployStatus::HealthUnverified, health));
        }
    };
    health.status = Some(reply.status);
    if reply.status == 403 {
        health.probable_cause = Some(ADDRESS_NOT_ALLOWLISTED.into());
        return Ok(receipt(env, head, DeployStatus::HealthUnverified, health));
    }
    if !(200..300).contains(&reply.status) {
        return Ok(receipt(env, head, DeployStatus::Unhealthy, health));
    }
    let Some(field) = &env.health_commit_field else {
        health.ok = true;
        return Ok(receipt(env, head, DeployStatus::Healthy, health));
    };
    if reply.body.len() > HEALTH_BODY_MAX {
        health.error = Some("health_response_too_large".into());
        return Ok(receipt(env, head, DeployStatus::Unhealthy, health));
    }
    match serde_json::from_slice::<Value>(&reply.body) {
        Ok(Value::Object(object)) => {
            let observed = object.get(field).cloned().unwrap_or(Value::Null);
            health.ok = observed.as_str() == Some(head);
            health.revision = Some(observed);
        }
        _ => health.error = Some("health_response_invalid".into()),
    }
    let status = if health.ok {
        DeployStatus::Healthy
    } else {
        DeployStatus::Unhealthy
    };
    Ok(receipt(env, head, status, health))
}

// ------------------------------------------------------------------------------------------------- the deploy target

/// Reads the revision an environment's health address reports: its status and the revision, if it answered 2xx with
/// one. `Err` when it could not be asked (a refused connection, a timeout): nothing is then known about what serves.
pub trait RevisionRead: Send + Sync {
    fn read<'a>(&'a self, g: &'a LiveGrant) -> kordlet_types::BoxFut<'a, Result<(u16, Option<String>), String>>;
}

/// [`RevisionRead`] over `kordlet-net`: one bounded GET of the enrolled health address, no redirect followed, the
/// revision read from `field` when the profile names one, otherwise from the usual keys
/// ([`crate::probe::REVISION_KEYS`]).
pub struct HttpRevision {
    pub url: String,
    pub field: Option<String>,
}

impl HttpRevision {
    /// The reader of a production environment's health address: as [`HttpRevision::new`], and over HTTPS unless the
    /// address is on this machine (`localhost`, `127.0.0.0/8`, `[::1]`), since what it reports proves a tier 3 deploy
    /// and plain HTTP across a network can be answered by anyone on the path.
    pub fn production(url: &str, field: Option<String>) -> Result<HttpRevision, String> {
        let reader = HttpRevision::new(url, field)?;
        let parsed = Url::parse(url).map_err(|_| "Invalid enrolled health URL".to_string())?;
        let loopback = match parsed.host() {
            Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if parsed.scheme() != "https" && !loopback {
            return Err(
                "a production deploy's health address is an https:// URL (plain http only on this machine)".into(),
            );
        }
        Ok(reader)
    }

    /// The reader of an enrolled health address, checked as an environment's (`http` or `https`, no credentials).
    pub fn new(url: &str, field: Option<String>) -> Result<HttpRevision, String> {
        Environment {
            name: "deploy".into(),
            health_url: url.to_string(),
            health_commit_field: field.clone(),
            health_from: HealthFrom::Controller,
        }
        .validate()
        .map_err(|e| e.to_string())?;
        Ok(HttpRevision {
            url: url.to_string(),
            field,
        })
    }
}

impl RevisionRead for HttpRevision {
    fn read<'a>(&'a self, g: &'a LiveGrant) -> kordlet_types::BoxFut<'a, Result<(u16, Option<String>), String>> {
        Box::pin(async move {
            let parsed = Url::parse(&self.url).map_err(|_| "the health address is not a URL".to_string())?;
            let host = parsed.host_str().ok_or("the health address names no host")?;
            let client = Client::try_new(NetPolicy::new().allow_http(host, parsed.port_or_known_default()))
                .map_err(|e| e.to_string())?;
            let request = Request::get(&self.url)
                .map_err(|e| e.to_string())?
                .timeout(HEALTH_TIMEOUT)
                .max_body(HEALTH_BODY_MAX + 1)
                .allow_truncated();
            match client.send(g, request).await {
                Ok(reply) => {
                    let status = reply.status.as_u16();
                    let revision = if (200..300).contains(&status) {
                        match &self.field {
                            Some(field) => serde_json::from_slice::<Value>(&reply.body)
                                .ok()
                                .and_then(|d| d.get(field).and_then(Value::as_str).map(str::to_string)),
                            None => crate::probe::revision_of(&reply.body),
                        }
                    } else {
                        None
                    };
                    Ok((status, revision))
                }
                Err(NetError::Redirect { status }) => Ok((status, None)),
                Err(e) => Err(e.to_string()),
            }
        })
    }
}

/// A deploy target's profile (private configuration).
#[derive(Debug, Clone, PartialEq)]
pub struct DeployProfile {
    pub uri: String,
    /// The environment's name (filled in for `{environment}`).
    pub environment: String,
    /// The enrolled deploy command: an argv in which Kordlet fills in `{revision}` (required) and `{environment}`,
    /// never a model, and which never passes through a shell. Its program is an absolute path, never looked up on the
    /// custody process's `PATH`.
    pub command: Vec<String>,
    /// Where the command runs (absolute); a fresh private directory of its own, removed after it, when unset (never
    /// the shared temporary directory).
    pub cwd: Option<std::path::PathBuf>,
    /// How long the command may take.
    pub deadline_s: u64,
    /// How long after the command exits 0 the health address is watched for the revision.
    pub settle_s: u64,
    /// A production environment: its deploy is `deploy.production` (tier 3, the owner's passkey); otherwise
    /// `deploy.run` (tier 2).
    pub production: bool,
    /// A credential from the custody store, set as `token_env` for the command alone.
    pub token_slot: Option<kordlet_secrets::Slot>,
    pub token_env: Option<String>,
}

/// The longest a deploy command may run.
pub const DEPLOY_DEADLINE_MAX_S: u64 = 7_200;

/// How often the health address is read while a deploy settles.
pub const SETTLE_EVERY: Duration = Duration::from_secs(2);

impl DeployProfile {
    /// The effect type a deploy of this environment is.
    pub fn effect_type(&self) -> &'static str {
        if self.production {
            "deploy.production"
        } else {
            "deploy.run"
        }
    }

    pub fn check(&self) -> Result<(), String> {
        let first = self.command.first().map(String::as_str).unwrap_or_default();
        if first.is_empty() || first.starts_with('-') || first.contains("{revision}") {
            return Err("a deploy target names its deploy command first".into());
        }
        if !std::path::Path::new(first).is_absolute() || first.contains("{environment}") {
            return Err("a deploy command's program is an absolute path, never one looked up on PATH".into());
        }
        if !self.command.iter().any(|a| a.contains("{revision}")) {
            return Err("a deploy command names the {revision} it deploys".into());
        }
        if self
            .command
            .iter()
            .any(|a| a.chars().any(char::is_control) || a.is_empty())
        {
            return Err("a deploy command's arguments are plain text".into());
        }
        if self.environment.is_empty()
            || !self
                .environment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err("a deploy target's environment is a plain name".into());
        }
        if self.cwd.as_ref().is_some_and(|c| !c.is_absolute()) {
            return Err("a deploy command's cwd is an absolute path".into());
        }
        if !(1..=DEPLOY_DEADLINE_MAX_S).contains(&self.deadline_s) || self.settle_s > 600 {
            return Err(format!(
                "a deploy runs for 1 to {DEPLOY_DEADLINE_MAX_S} seconds and settles for at most 600"
            ));
        }
        match (&self.token_slot, &self.token_env) {
            (None, None) => {}
            (Some(_), Some(name))
                if !name.is_empty()
                    && name.starts_with(|c: char| c.is_ascii_uppercase())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    && !kordlet_proc::env::is_loader_name(name)
                    && !["PATH", "HOME", "SHELL", "USER", "TMPDIR"].contains(&name.as_str()) => {}
            _ => {
                return Err(
                    "a deploy credential names both its custody slot and the variable it is set as (upper case, \
                     not PATH, HOME or a loader variable)"
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// The command for `revision`.
    pub fn argv(&self, revision: &str) -> Vec<String> {
        self.command
            .iter()
            .map(|a| {
                a.replace("{environment}", &self.environment)
                    .replace("{revision}", revision)
            })
            .collect()
    }
}

/// A deploy target (`deploy.run`, or `deploy.production` for a production environment): the enrolled deploy command
/// run once by the custody process for a full revision, then the health address watched until it reports that
/// revision (at most the profile's settle time). Its facts are what the health address reports
/// (`deployed_revision`, `health_status`), so a lost answer is proven by the deployed revision; a health address that
/// cannot be asked fails the observation, and an effect whose answer was lost then stays unknown until it can.
pub struct DeployTarget {
    pub profile: DeployProfile,
    runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
    health: std::sync::Arc<dyn RevisionRead>,
    secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    manifest: crate::driver::TargetManifest,
}

impl DeployTarget {
    pub fn new(
        profile: DeployProfile,
        runner: std::sync::Arc<dyn kordlet_proc::run::Runner>,
        health: std::sync::Arc<dyn RevisionRead>,
        secrets: std::sync::Arc<dyn kordlet_secrets::SecretStore>,
    ) -> Result<DeployTarget, String> {
        profile.check()?;
        let effect = profile.effect_type().to_string();
        Ok(DeployTarget {
            profile,
            runner,
            health,
            secrets,
            manifest: crate::driver::TargetManifest {
                kind: "deploy".into(),
                effects: vec![effect],
            },
        })
    }

    /// The revision a planned step deploys: the one whose command is exactly the step's argv.
    fn revision_of(&self, argv: &[String]) -> Option<String> {
        let at = self.profile.command.iter().position(|a| a.contains("{revision}"))?;
        let (prefix, suffix) = self.profile.command[at].split_once("{revision}")?;
        let filled_prefix = prefix.replace("{environment}", &self.profile.environment);
        let filled_suffix = suffix.replace("{environment}", &self.profile.environment);
        let revision = argv
            .get(at)?
            .strip_prefix(filled_prefix.as_str())?
            .strip_suffix(filled_suffix.as_str())?;
        (crate::driver::full_revision(revision) && self.profile.argv(revision) == argv).then(|| revision.to_string())
    }
}

impl crate::driver::TargetDriver for DeployTarget {
    fn manifest(&self) -> &crate::driver::TargetManifest {
        &self.manifest
    }

    fn validate(&self, target: &crate::driver::TargetSpec) -> Result<(), crate::driver::Refusal> {
        (target.uri == self.profile.uri)
            .then_some(())
            .ok_or_else(|| crate::driver::Refusal::new("the target is not this deploy target"))
    }

    fn plan(
        &self,
        effect: &crate::driver::EffectRequest,
        _facts: &crate::facts::Facts,
    ) -> Result<crate::driver::EffectPlan, crate::driver::Refusal> {
        use crate::driver::Refusal;
        if effect.effect_type != self.profile.effect_type() || !effect.argv.is_empty() {
            return Err(Refusal::new(format!(
                "this deploy target plans {} with typed parameters only",
                self.profile.effect_type()
            )));
        }
        crate::driver::only_text(&effect.params, &["revision"])?;
        let revision = effect
            .params
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !crate::driver::full_revision(revision) {
            return Err(Refusal::new("a deploy names the full revision it deploys"));
        }
        crate::driver::require_read_back(effect)?;
        Ok(crate::driver::EffectPlan {
            tier: if self.profile.production { 3 } else { 2 },
            preconditions: vec![],
            steps: vec![crate::driver::PlanStep {
                effect_type: effect.effect_type.clone(),
                target: effect.target.clone(),
                argv: self.profile.argv(revision),
                stdin: None,
                dry_run: effect.dry_run,
            }],
            postconditions: effect.expect.clone(),
            rollback: vec![],
        })
    }

    fn refusal(
        &self,
        _effect: &crate::driver::EffectRequest,
        _facts: &crate::facts::Facts,
    ) -> Option<crate::driver::Refusal> {
        None
    }

    fn observe<'a>(
        &'a self,
        g: &'a LiveGrant,
        _target: &'a crate::driver::TargetSpec,
    ) -> kordlet_types::BoxFut<'a, Result<crate::facts::Facts, kordlet_types::FailureCode>> {
        Box::pin(async move {
            let (status, revision) = self
                .health
                .read(g)
                .await
                .map_err(|e| crate::driver::read_failed(format!("the health address could not be asked: {e}")))?;
            let mut values = std::collections::BTreeMap::new();
            values.insert("health_status".to_string(), status.to_string());
            if let Some(r) = revision {
                values.insert("deployed_revision".to_string(), r.trim().to_ascii_lowercase());
            }
            Ok(crate::facts::Facts {
                values,
                read_at_us: crate::driver::now_us(),
                ttl_s: crate::driver::PUBLICATION_FACTS_TTL_S,
                boot_id: String::new(),
            })
        })
    }

    fn perform<'a>(
        &'a self,
        g: &'a LiveGrant,
        step: &'a crate::driver::PlanStep,
    ) -> kordlet_types::BoxFut<'a, Result<crate::driver::Ack, kordlet_types::FailureCode>> {
        use crate::driver::{Ack, Outcome, not_sent};
        Box::pin(async move {
            // A dry run, and a step that is not this target's command for a full revision, send nothing.
            let Some(revision) = self.revision_of(&step.argv).filter(|_| !step.dry_run) else {
                return Ok(not_sent());
            };
            let mut vars = Vec::new();
            if let (Some(slot), Some(name)) = (&self.profile.token_slot, &self.profile.token_env) {
                match crate::driver::credential(&*self.secrets, g, slot) {
                    Ok(token) => vars.push((name.clone(), token)),
                    Err(_) => return Ok(not_sent()),
                }
            }
            // The enrolled directory, else a private one of its own (held until the command ended).
            let private = match &self.profile.cwd {
                Some(_) => None,
                None => match crate::driver::PrivateCwd::new() {
                    Ok(dir) => Some(dir),
                    Err(_) => return Ok(not_sent()),
                },
            };
            let cwd = match (&self.profile.cwd, &private) {
                (Some(enrolled), _) => enrolled.clone(),
                (None, Some(dir)) => dir.path().to_path_buf(),
                (None, None) => return Ok(not_sent()),
            };
            let run = crate::driver::run_child(
                &*self.runner,
                step.argv.clone(),
                &cwd,
                crate::driver::child_env(vars),
                None,
                Duration::from_secs(self.profile.deadline_s),
            );
            if run.not_started {
                return Ok(not_sent());
            }
            let outcome = match run.code {
                Some(code) => Outcome::Exited(code),
                // It timed out or was killed: the deploy may be half done. Observe, never resend.
                None => Outcome::Unknown,
            };
            // The command said yes: watch the health address (reads only) until it reports the revision, so the
            // receipt's read-back sees the deploy once it serves, within the settle time.
            if outcome == Outcome::Exited(0) {
                let until = std::time::Instant::now() + Duration::from_secs(self.profile.settle_s);
                while std::time::Instant::now() < until {
                    if let Ok((_, Some(r))) = self.health.read(g).await
                        && r.trim().eq_ignore_ascii_case(&revision)
                    {
                        break;
                    }
                    tokio::time::sleep(SETTLE_EVERY).await;
                }
            }
            Ok(Ack {
                outcome,
                stdout_sha256: Some(kordlet_types::hash::sha256_hex(&run.stdout)),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";

    struct Answer(Result<HealthReply, ProbeError>);

    impl HealthGet for Answer {
        fn get(&self, _: &str) -> Result<HealthReply, ProbeError> {
            self.0.clone()
        }
    }

    fn env(from: HealthFrom) -> Environment {
        Environment {
            name: "staging".into(),
            health_url: "https://staging.example.com/health".into(),
            health_commit_field: Some("revision".into()),
            health_from: from,
        }
    }

    fn reply(status: u16, body: &str) -> Answer {
        Answer(Ok(HealthReply {
            status,
            body: body.as_bytes().to_vec(),
        }))
    }

    fn worker() -> ProbeSite {
        ProbeSite::Worker {
            node: "worker-1".into(),
        }
    }

    #[test]
    fn only_the_deployed_revision_at_the_enrolled_address_is_healthy() {
        let env = env(HealthFrom::Worker);
        let good = run(
            &env,
            HEAD,
            &worker(),
            &reply(200, &format!("{{\"revision\":\"{HEAD}\"}}")),
        )
        .expect("checks");
        assert!(good.is_healthy() && good.to_v1()["ok"] == true);
        let old = run(
            &env,
            HEAD,
            &worker(),
            &reply(200, &format!("{{\"revision\":\"{OLD}\"}}")),
        )
        .expect("checks");
        assert_eq!(old.status, DeployStatus::Unhealthy);
        assert_eq!(old.to_v1()["data"]["health"]["revision"], OLD);
        let down = run(&env, HEAD, &worker(), &reply(500, "")).expect("checks");
        assert_eq!(down.status, DeployStatus::Unhealthy);
        let no_field = Environment {
            health_commit_field: None,
            ..env.clone()
        };
        assert!(
            run(&no_field, HEAD, &worker(), &reply(204, ""))
                .expect("checks")
                .is_healthy()
        );
        assert!(
            run(&env, HEAD, &worker(), &reply(200, "not json"))
                .expect("checks")
                .health
                .error
                .is_some()
        );
    }

    #[test]
    fn a_forbidden_or_refused_address_is_unverified_with_the_allowlist_cause_never_a_failed_deploy() {
        let env = env(HealthFrom::Worker);
        let forbidden = run(&env, HEAD, &worker(), &reply(403, "")).expect("checks");
        assert_eq!(forbidden.status, DeployStatus::HealthUnverified);
        assert_eq!(
            forbidden.health.probable_cause.as_deref(),
            Some(ADDRESS_NOT_ALLOWLISTED)
        );
        let v1 = forbidden.to_v1();
        assert_eq!(v1["ok"], false);
        assert_eq!(v1["data"]["health"]["probable_cause"], ADDRESS_NOT_ALLOWLISTED);
        let refused = run(&env, HEAD, &worker(), &Answer(Err(ProbeError::Refused))).expect("checks");
        assert_eq!(refused.status, DeployStatus::HealthUnverified);
        assert_eq!(refused.health.probable_cause.as_deref(), Some(ADDRESS_NOT_ALLOWLISTED));
        let slow = run(&env, HEAD, &worker(), &Answer(Err(ProbeError::Timeout))).expect("checks");
        assert_eq!(slow.health.probable_cause.as_deref(), Some("unreachable"));
    }

    #[test]
    fn a_probe_that_belongs_elsewhere_is_not_asked_from_here() {
        struct Never;
        impl HealthGet for Never {
            fn get(&self, _: &str) -> Result<HealthReply, ProbeError> {
                panic!("the probe must not run from here");
            }
        }
        for from in [HealthFrom::Controller, HealthFrom::Node("host-a".into())] {
            let out = run(&env(from.clone()), HEAD, &worker(), &Never).expect("checks");
            assert_eq!((out.status, out.probed_from), (DeployStatus::HealthUnverified, from));
        }
        let own = HealthFrom::Node("worker-1".into());
        assert!(
            run(
                &env(own),
                HEAD,
                &worker(),
                &reply(200, &format!("{{\"revision\":\"{HEAD}\"}}"))
            )
            .expect("checks")
            .is_healthy()
        );
        assert!(
            run(
                &env(HealthFrom::Controller),
                HEAD,
                &ProbeSite::Controller,
                &reply(204, "{}")
            )
            .is_ok()
        );
        assert_eq!(
            "node:host-a".parse::<HealthFrom>(),
            Ok(HealthFrom::Node("host-a".into()))
        );
        assert!("node:".parse::<HealthFrom>().is_err() && "anywhere".parse::<HealthFrom>().is_err());
    }

    #[test]
    fn an_enrolled_address_with_credentials_or_a_fragment_is_refused() {
        for url in [
            "ftp://example.com/h",
            "https://user:pw@example.com/h",
            "https://example.com/h#x",
            "nonsense",
        ] {
            let bad = Environment {
                health_url: url.into(),
                ..env(HealthFrom::Worker)
            };
            assert!(run(&bad, HEAD, &worker(), &reply(200, "{}")).is_err(), "{url}");
        }
    }

    #[test]
    fn a_connection_that_is_cut_is_unverified_through_the_real_client() {
        let dir = tempfile::tempdir().expect("temp dir");
        let Ok(trap) = kordlet_testkit::trap::Trap::start(dir.path()) else {
            eprintln!("python3 is not available; skipping");
            return;
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let probe = NetHealth::new(kordlet_testkit::sut::test_grant(), runtime.handle().clone());
        let live = Environment {
            health_url: trap.url("/health"),
            ..env(HealthFrom::Worker)
        };
        let out = run(&live, HEAD, &worker(), &probe).expect("checks");
        assert_eq!(out.status, DeployStatus::HealthUnverified);
        assert_eq!(trap.hits(), 1, "the real client reached the enrolled address");
    }
}
