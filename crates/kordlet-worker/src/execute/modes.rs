//! Owner-selected harness permissions, kept apart from the fixed isolation of each stage, and the sandbox an
//! enrollment runs under.
//!
//! Ported from `swarmhub/worker_modes.py` (plan, review, answer and brainstorm are forced read-only whatever the owner
//! chose; evidence-only answers always use the strictest mode), `swarmhub/execution_settings.py:49-80` (the owner's
//! profile fields) and v1 `Worker._harness_settings` and `_local_harness_profiles` (`swarmhub/worker.py:628-640`).
//!
//! The sandbox is chosen per enrollment: an imported (v1) enrollment runs as v1 did, without an OS profile
//! (`bypass`), but with the stripped environment (`EnvSpec::InheritStripped`), so no key-shaped variable of the
//! service reaches an agent. Any other enrollment gets one layer, chosen from the route's attestation
//! ([`SandboxLayer::choose`]); a phase that needs a layer the node cannot give is refused, never run unconfined.
//!
//! A session under Kordlet's OS profile also gets places of its own ([`SessionPlaces`]): a private temporary directory
//! and, for Claude Code and Codex, a private CLI home holding only a copy of the login and the worker's minimal
//! settings ([`CliHome`]), never the CLI's shared home, which a later unconfined session or the owner would run. The
//! profile denies the worker's own places and every relocated CLI home besides its standard denies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kordlet_exec::contract::SandboxMode;
use kordlet_proc::EnvSpec;
use kordlet_proc::env::JobVars;
use kordlet_proc::run::Runner;
use kordlet_proc::sandbox::profile::{SandboxLayer, SandboxProfile};
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

/// The harnesses a v1 controller names, and Kordlet's own API tool loop (`api-loop`).
pub const HARNESSES: [&str; 5] = ["codex", "claude", "omp", "paseo", "api-loop"];

/// The default permission mode of each harness (v1 `DEFAULT_PERMISSION_MODES`).
pub fn default_permission_mode(harness: &str) -> Option<&'static str> {
    match harness {
        "codex" => Some("full_access"),
        "claude" => Some("bypass_permissions"),
        "omp" => Some("full_access"),
        "paseo" => Some("full_access"),
        // The API loop never runs unconfined: its widest mode writes the workspace under Kordlet's OS profile.
        "api-loop" => Some("workspace_write"),
        _ => None,
    }
}

fn modes(harness: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match harness {
        "codex" => &[
            (
                "full_access",
                "Full access",
                "Run coding commands without the Codex sandbox or approval prompts.",
            ),
            (
                "workspace_write",
                "Workspace write",
                "Allow coding changes within the assigned workspace, without approval prompts.",
            ),
            (
                "read_only",
                "Read only",
                "Keep coding sessions in the Codex read-only sandbox.",
            ),
        ],
        "claude" => &[
            (
                "bypass_permissions",
                "Bypass permissions",
                "Run coding sessions without Claude permission checks.",
            ),
            (
                "accept_edits",
                "Accept edits",
                "Accept source edits using Claude's acceptEdits mode.",
            ),
            (
                "default",
                "CLI default",
                "Use the installed Claude CLI's default permission behavior.",
            ),
        ],
        // omp has no workspace-only mode of its own: it runs with every tool, or with the reading tools only.
        "omp" => &[
            (
                "full_access",
                "Full access",
                "Run omp sessions with every tool and no approval prompts from Kordlet.",
            ),
            ("read_only", "Read only", "Give omp sessions the reading tools only."),
        ],
        // Kordlet's own tool loop: read, search, edit and run in the workspace, commands under Kordlet's OS profile.
        "api-loop" => &[
            (
                "workspace_write",
                "Workspace write",
                "Give API-loop sessions Kordlet's read, search, edit and run tools in the assigned workspace, with \
                 commands under Kordlet's OS sandbox.",
            ),
            (
                "read_only",
                "Read only",
                "Give API-loop sessions the reading tools only.",
            ),
        ],
        // The Paseo daemon runs the agent outside any sandbox of Kordlet's: it runs unattended, or in the provider's
        // planning mode where the provider has one.
        "paseo" => &[
            (
                "full_access",
                "Full access",
                "Run the agent in the Paseo daemon in its provider's unattended mode, outside Kordlet's sandbox.",
            ),
            (
                "read_only",
                "Read only",
                "Run the agent in its provider's planning mode; a provider without one cannot take the session.",
            ),
        ],
        _ => &[],
    }
}

/// v1 `permission_modes()`: the options per harness and their defaults.
pub fn permission_modes() -> Value {
    let mut out = Map::new();
    for harness in HARNESSES {
        let options: Vec<Value> = modes(harness)
            .iter()
            .map(|(id, label, description)| json!({"id": id, "label": label, "description": description}))
            .collect();
        out.insert(
            harness.into(),
            json!({"default": default_permission_mode(harness), "options": options}),
        );
    }
    Value::Object(out)
}

/// v1 `validate_permission_mode`: `None` is the harness default.
pub fn validate_permission_mode(harness: &str, value: Option<&Value>) -> Result<String, String> {
    let Some(default) = default_permission_mode(harness) else {
        return Err("Unsupported permission harness".into());
    };
    let value = match value {
        None | Some(Value::Null) => return Ok(default.to_string()),
        Some(v) => v,
    };
    match value.as_str() {
        Some(v) if modes(harness).iter().any(|(id, _, _)| *id == v) => Ok(v.to_string()),
        _ => Err(format!(
            "Invalid {harness} permission mode; choose {}",
            modes(harness).iter().map(|m| m.0).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// v1 `effective_permission_mode`: read-only stages are forced read-only whatever the owner chose, and tool-free
/// private answers use their strict policy even when the configured mode is permissive or malformed.
pub fn effective_permission_mode(harness: &str, value: Option<&Value>, stage: &str) -> Result<String, String> {
    if default_permission_mode(harness).is_none() {
        return Err("Unsupported permission harness".into());
    }
    let strict = if harness == "claude" { "plan" } else { "read_only" };
    if stage == "evidence_answer" {
        return Ok(strict.into());
    }
    // A model call's workspace session writes its private directory only, whatever the owner chose for coding work:
    // never full access, never the provider's bypass.
    if stage == kordlet_types::model_call::STAGE {
        return match harness {
            "codex" => Ok("workspace_write".into()),
            "claude" => Ok("accept_edits".into()),
            _ => Err("This harness cannot run a model call's workspace".into()),
        };
    }
    let requested = validate_permission_mode(harness, value)?;
    if matches!(stage, "plan" | "review" | "answer" | "brainstorm") {
        return Ok(strict.into());
    }
    Ok(requested)
}

/// The executor's sandbox mode for an effective permission mode.
pub fn sandbox_mode(effective: &str) -> SandboxMode {
    match effective {
        "full_access" | "bypass_permissions" => SandboxMode::Bypass,
        "workspace_write" | "accept_edits" | "default" => SandboxMode::WorkspaceWrite,
        _ => SandboxMode::ReadOnly,
    }
}

/// v1 `validate_model`.
pub fn validate_model(value: &Value) -> Result<Option<String>, String> {
    let Some(model) = value.as_str() else {
        return if value.is_null() {
            Ok(None)
        } else {
            Err(MODEL_ERROR.into())
        };
    };
    let bytes = model.as_bytes();
    let shape = !bytes.is_empty()
        && bytes.len() <= 160
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'));
    if !shape || model.contains("//") || model.split('/').any(|p| p == "." || p == "..") {
        return Err(MODEL_ERROR.into());
    }
    Ok(Some(model.to_string()))
}

const MODEL_ERROR: &str = "Model must be a bounded model ID without flags, URLs or shell syntax";

fn efforts(harness: &str) -> &'static [&'static str] {
    match harness {
        "codex" => &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
        "claude" => &["low", "medium", "high", "xhigh", "max"],
        "omp" => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        // Paseo's thinking option ids of the providers it runs.
        "paseo" => &["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"],
        _ => &[],
    }
}

/// v1 `validate_reasoning_effort`.
pub fn validate_reasoning_effort(harness: &str, value: &Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(v) if efforts(harness).contains(&v.as_str()) => Ok(Some(v.clone())),
        _ => Err(format!("Unsupported {harness} reasoning effort")),
    }
}

/// v1 `validate_profile`: only `permission_mode`, `model` and `reasoning_effort`, each validated.
pub fn validate_profile(harness: &str, profile: &Value) -> Result<Map<String, Value>, String> {
    if default_permission_mode(harness).is_none() {
        return Err("Unsupported permission harness".into());
    }
    let Some(fields) = profile.as_object() else {
        return Err(PROFILE_ERROR.into());
    };
    let mut clean = Map::new();
    for (field, value) in fields {
        let checked = match field.as_str() {
            "permission_mode" => json!(validate_permission_mode(harness, Some(value))?),
            "model" => json!(validate_model(value)?),
            "reasoning_effort" => json!(validate_reasoning_effort(harness, value)?),
            _ => return Err(PROFILE_ERROR.into()),
        };
        clean.insert(field.clone(), checked);
    }
    Ok(clean)
}

const PROFILE_ERROR: &str = "Execution profile accepts only permission_mode, model and reasoning_effort";

/// v1 `_harness_settings`: a detached copy of the local settings with only the owner's profile fields applied.
pub fn harness_settings(local: &Value, harness: &str, profile: Option<&Value>) -> Result<Value, String> {
    let mut settings = local.as_object().cloned().unwrap_or_default();
    let profile = validate_profile(harness, profile.unwrap_or(&json!({})))?;
    for (key, value) in profile {
        if !value.is_null() {
            settings.insert(key, value);
        }
    }
    Ok(Value::Object(settings))
}

/// v1 `_local_harness_profiles`: what the worker advertises of each enrolled harness.
pub fn local_profiles(harnesses: &std::collections::BTreeMap<String, Value>) -> Result<Value, String> {
    let mut out = Map::new();
    for (harness, settings) in harnesses {
        let pick = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
        let profile = json!({
            "permission_mode": pick("permission_mode"),
            "model": pick("model"),
            "reasoning_effort": pick("reasoning_effort"),
        });
        let mut clean = validate_profile(harness, &profile)?;
        if clean.get("permission_mode").is_none_or(Value::is_null) {
            clean.insert("permission_mode".into(), json!(default_permission_mode(harness)));
        }
        out.insert(harness.clone(), Value::Object(clean));
    }
    Ok(Value::Object(out))
}

// ------------------------------------------------------------------------------------------- effective defaults

/// Where a value of [`effective_defaults`] came from: the enrollment in `worker.toml`, a variable of the worker's
/// environment, the CLI's own settings file, or nowhere this worker can read (the CLI's built-in default).
pub const DEFAULT_SOURCES: [&str; 4] = ["worker", "env", "cli_config", "cli_builtin"];

/// What a session of each enabled agent runs with when the owner's profile leaves the model or reasoning effort
/// unset, so the owner can see what "Worker default" means on this machine. A session overlays the owner's profile on
/// the enrollment ([`harness_settings`]); a field left empty there is never passed to the CLI, which then uses its own
/// settings: Claude's `model` and `effortLevel` in `settings.json` (`$CLAUDE_CONFIG_DIR`, or `~/.claude`) with
/// `ANTHROPIC_MODEL` before them, Codex's `model` and `model_reasoning_effort` in `config.toml` (`$CODEX_HOME`, or
/// `~/.codex`, the selected `profile` first). Paseo runs its provider's agent in its daemon: its `model`
/// (`provider/model` picks the provider) comes from the enrollment, else from that provider's settings file, and its
/// effort from the enrollment's `reasoning_effort`, then `thinking`, for the enrolled provider only, else from the
/// provider's settings file. OMP's own settings are not read. `env` reads the worker's environment and `home` is its home directory; nothing here fails.
pub fn effective_defaults(
    harnesses: &std::collections::BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Value {
    let cli = CliSettings::read(env, home);
    let mut out = Map::new();
    for (harness, settings) in harnesses {
        if settings.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let model = shown_value(settings.get("model"));
        let effort = shown_value(settings.get("reasoning_effort"));
        let mut entry = Map::new();
        if harness == "paseo" {
            // As the Paseo driver picks them: the enrollment's effort, then its `thinking`, only for the enrolled
            // provider; otherwise the provider's own default. Its agents run in the Paseo daemon, which does not
            // inherit the worker's environment, so only the CLI's settings file counts.
            let enrolled = settings
                .get("provider")
                .and_then(Value::as_str)
                .and_then(kordlet_exec::paseo::wire::provider)
                .unwrap_or(kordlet_exec::registry::PASEO_PROVIDERS[0]);
            let (provider, model) = kordlet_exec::paseo::wire::provider_and_model(enrolled, model.as_deref());
            let own = (provider == enrolled)
                .then(|| effort.clone().or_else(|| shown_value(settings.get("thinking"))))
                .flatten();
            entry.insert("provider".into(), json!(provider.id));
            put_value(
                &mut entry,
                "model",
                model.map(|m| (m, "worker")),
                cli.file_model(provider.id),
            );
            put_value(
                &mut entry,
                "reasoning_effort",
                own.map(|e| (e, "worker")),
                cli.effort(provider.id),
            );
        } else {
            put_value(&mut entry, "model", model.map(|m| (m, "worker")), cli.model(harness));
            put_value(
                &mut entry,
                "reasoning_effort",
                effort.map(|e| (e, "worker")),
                cli.effort(harness),
            );
        }
        out.insert(harness.clone(), Value::Object(entry));
    }
    Value::Object(out)
}

/// A setting as it can be shown: trimmed, at most 120 characters of a model id or an effort name.
fn shown_value(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    let ok = !text.is_empty()
        && text.chars().count() <= 120
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '@' | '[' | ']' | '+'));
    ok.then(|| text.to_string())
}

/// Inserts `<field>` and `<field>_source`: the enrollment's value, else what the CLI would use, else the built-in.
fn put_value(
    entry: &mut Map<String, Value>,
    field: &str,
    worker: Option<(String, &'static str)>,
    cli: Option<(String, &'static str)>,
) {
    let (value, source) = match worker.or(cli) {
        Some((value, source)) => (json!(value), source),
        None => (Value::Null, "cli_builtin"),
    };
    entry.insert(field.to_string(), value);
    entry.insert(format!("{field}_source"), json!(source));
}

/// What the Claude and Codex CLIs of this worker are set to, read once per advertisement.
#[derive(Debug, Default)]
struct CliSettings {
    claude_model: Option<(String, &'static str)>,
    claude_file_model: Option<String>,
    claude_effort: Option<String>,
    codex_model: Option<String>,
    codex_effort: Option<String>,
}

impl CliSettings {
    fn read(env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> CliSettings {
        let dir = |var: &str, default: &str| {
            env(var)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|h| h.join(default)))
        };
        let mut out = CliSettings::default();
        if let Some(settings) = dir("CLAUDE_CONFIG_DIR", ".claude")
            .and_then(|d| std::fs::read_to_string(d.join("settings.json")).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            out.claude_file_model = shown_value(settings.get("model"));
            out.claude_model = out.claude_file_model.clone().map(|m| (m, "cli_config"));
            out.claude_effort = shown_value(settings.get("effortLevel"));
        }
        if let Some(model) = shown_value(env("ANTHROPIC_MODEL").map(Value::String).as_ref()) {
            out.claude_model = Some((model, "env"));
        }
        if let Some(config) = dir("CODEX_HOME", ".codex")
            .and_then(|d| std::fs::read_to_string(d.join("config.toml")).ok())
            .and_then(|text| text.parse::<toml::Table>().ok())
        {
            let profile = config
                .get("profile")
                .and_then(toml::Value::as_str)
                .and_then(|p| config.get("profiles")?.get(p)?.as_table());
            let pick = |key: &str| {
                profile
                    .and_then(|p| p.get(key))
                    .or_else(|| config.get(key))
                    .and_then(toml::Value::as_str)
                    .and_then(|v| shown_value(Some(&json!(v))))
            };
            out.codex_model = pick("model");
            out.codex_effort = pick("model_reasoning_effort");
        }
        out
    }

    fn model(&self, harness: &str) -> Option<(String, &'static str)> {
        match harness {
            "claude" => self.claude_model.clone(),
            "codex" => self.codex_model.clone().map(|m| (m, "cli_config")),
            _ => None,
        }
    }

    /// The model from the CLI's settings file alone, for an agent that does not see the worker's environment.
    fn file_model(&self, harness: &str) -> Option<(String, &'static str)> {
        match harness {
            "claude" => self.claude_file_model.clone().map(|m| (m, "cli_config")),
            _ => self.model(harness),
        }
    }

    fn effort(&self, harness: &str) -> Option<(String, &'static str)> {
        let effort = match harness {
            "claude" => self.claude_effort.clone(),
            "codex" => self.codex_effort.clone(),
            _ => None,
        };
        effort.map(|e| (e, "cli_config"))
    }
}

// ------------------------------------------------------------------------------------------------- sandbox choice

/// What the node knows about confining sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NodeSandbox {
    /// Attestation showed the CLI's own tool sandbox confines writes to the workspace.
    pub provider_tool_attested: bool,
    /// The node can apply Kordlet's OS profile.
    pub kordlet_os_supported: bool,
    /// The machine runs in bypass mode (RUN-MODE-01, [`MachineRunMode`]): every session of every enrollment runs
    /// unconfined, with its CLI's bypass permission mode, a read-only stage included, and the stripped environment;
    /// a stage that needs Kordlet's OS profile (a model call's workspace, a native enrollment's context-only answer,
    /// an API-loop session) is refused with the reason. The owner's own machines use it; the public example does not.
    pub machine_bypass: bool,
}

/// How a machine runs its sessions (RUN-MODE-01): `bypass` (the whole machine unconfined, the CLIs in their bypass
/// permission modes) or `system` (each enrollment's `sandbox` and the permission profiles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Bypass,
    System,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Bypass => "bypass",
            RunMode::System => "system",
        }
    }

    pub fn parse(text: &str) -> Option<RunMode> {
        match text {
            "bypass" => Some(RunMode::Bypass),
            "system" => Some(RunMode::System),
            _ => None,
        }
    }
}

/// The claim key that carries the owner's run mode for this machine (`kordlet_domain::claim::RUN_MODE_KEY`): present
/// only while the owner has set one from mission control.
pub const RUN_MODE_KEY: &str = "machine_run_mode";
/// The claim key that carries the revision of the owner's override (`kordlet_domain::claim::RUN_MODE_REV_KEY`): raised
/// by every change the owner makes, a clear included; absent before the owner ever changed it (revision 0).
pub const RUN_MODE_REV_KEY: &str = "machine_run_mode_rev";

/// The owner's override a claim carries (none when the claim has no [`RUN_MODE_KEY`]; a value that is not a run mode is
/// no override either).
pub fn claim_owner_mode(claim: &Value) -> Option<RunMode> {
    claim.get(RUN_MODE_KEY).and_then(Value::as_str).and_then(RunMode::parse)
}

/// The revision of the owner's override a claim carries ([`RUN_MODE_REV_KEY`]; 0 without one).
pub fn claim_owner_rev(claim: &Value) -> u64 {
    claim.get(RUN_MODE_REV_KEY).and_then(Value::as_u64).unwrap_or(0)
}

/// The machine's run mode as the worker knows it: its configured default (`run_mode`, or the older
/// `sandbox_default`) and the newest owner's override its claims carried ([`RUN_MODE_KEY`] with its revision,
/// [`RUN_MODE_REV_KEY`]).
///
/// A job runs in the mode of its own claim ([`MachineRunMode::for_job`]), decided once when the job starts and carried
/// in its context (`JobCtx::run_mode`) to every session and Git check of that job; concurrent jobs never change each
/// other's mode. What the machine says of itself (the route attestation, [`MachineRunMode::effective`]) follows the
/// newest override seen: a claim whose revision is older than one already seen changes nothing, so two claims handled
/// out of order cannot leave the machine attesting the older mode.
#[derive(Debug)]
pub struct MachineRunMode {
    default: std::sync::atomic::AtomicU8,
    /// The newest owner's override seen: its revision and its mode code.
    owner: std::sync::Mutex<(u64, u8)>,
}

const MODE_NONE: u8 = 0;
const MODE_BYPASS: u8 = 1;
const MODE_SYSTEM: u8 = 2;

fn mode_code(mode: Option<RunMode>) -> u8 {
    match mode {
        None => MODE_NONE,
        Some(RunMode::Bypass) => MODE_BYPASS,
        Some(RunMode::System) => MODE_SYSTEM,
    }
}

impl Default for MachineRunMode {
    fn default() -> Self {
        MachineRunMode::new(RunMode::System)
    }
}

impl MachineRunMode {
    pub fn new(default: RunMode) -> MachineRunMode {
        MachineRunMode {
            default: std::sync::atomic::AtomicU8::new(mode_code(Some(default))),
            owner: std::sync::Mutex::new((0, MODE_NONE)),
        }
    }

    /// Sets the configured default.
    pub fn set_default(&self, mode: RunMode) {
        self.default
            .store(mode_code(Some(mode)), std::sync::atomic::Ordering::SeqCst);
    }

    /// Takes the owner's override a claim carries, unless a claim with a newer revision was already seen.
    pub fn observe(&self, claim: &Value) {
        let rev = claim_owner_rev(claim);
        let mut owner = self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if rev >= owner.0 {
            *owner = (rev, mode_code(claim_owner_mode(claim)));
        }
    }

    /// The configured default.
    pub fn default_mode(&self) -> RunMode {
        match self.default.load(std::sync::atomic::Ordering::SeqCst) {
            MODE_BYPASS => RunMode::Bypass,
            _ => RunMode::System,
        }
    }

    /// The mode one job runs in: the owner's override its own claim carries, else the configured default.
    pub fn for_job(&self, claim: &Value) -> RunMode {
        claim_owner_mode(claim).unwrap_or_else(|| self.default_mode())
    }

    /// The mode the machine attests: the newest owner's override seen, else the configured default.
    pub fn effective(&self) -> RunMode {
        let owner = self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).1;
        match owner {
            MODE_BYPASS => RunMode::Bypass,
            MODE_SYSTEM => RunMode::System,
            _ => self.default_mode(),
        }
    }
}

/// Why a stage does not run on a machine in bypass mode: it needs Kordlet's OS profile, which bypass leaves off.
pub fn bypass_refusal(what: &str) -> String {
    format!(
        "This machine runs in bypass mode, and {what} runs only under Kordlet's OS sandbox: it runs on a machine in \
         system mode (the owner switches the mode on the Machines page)"
    )
}

/// The permission mode a session of `harness` and `stage` runs in on a machine in bypass mode: the harness's bypass
/// mode (Claude Code's `bypass_permissions`, full access for Codex, omp and Paseo) for every stage, the read-only
/// ones included; a context-only answer keeps its strict tool-free mode, and a Claude brainstorm the plan mode its
/// CLI runs in (BRAIN-BYPASS-01: Claude Code refuses `bypass_permissions` beside the brainstorm's `--restricted`, so
/// the driver keeps it read-only, `kordlet_exec::claude::argv::claude_mode`). `Err` for what never runs unconfined:
/// an API-loop session and a model call's workspace.
pub fn machine_permission_mode(harness: &str, stage: &str) -> Result<String, String> {
    if default_permission_mode(harness).is_none() {
        return Err("Unsupported permission harness".into());
    }
    if stage == kordlet_types::model_call::STAGE {
        return Err(bypass_refusal("a model call's workspace"));
    }
    if harness == "api-loop" {
        return Err(bypass_refusal("an API-loop session"));
    }
    if stage == "evidence_answer" {
        return Ok(if harness == "claude" { "plan" } else { "read_only" }.into());
    }
    if stage == "brainstorm" && harness == "claude" {
        return Ok("plan".into());
    }
    Ok(match harness {
        "claude" => "bypass_permissions",
        _ => "full_access",
    }
    .into())
}

/// How one session is confined.
#[derive(Debug, Clone)]
pub struct SessionSandbox {
    pub layer: SandboxLayer,
    /// The OS profile under the `kordlet_os` layer.
    pub profile: Option<SandboxProfile>,
    /// The child's environment.
    pub env: EnvSpec,
    /// `<layer>:<profile>`, the learning field `sandbox_profile`.
    pub label: String,
    /// The confinement the session runs under. A permission mode of `full_access` or `bypass_permissions` unconfines
    /// a session only on a bypass enrollment; on a sandboxed one it means writing the workspace.
    pub mode: SandboxMode,
    /// The owner's checkout the session's worktree belongs to (the app project's root): the Codex app-server files
    /// the session's thread under it (v1 `_app_project_root`).
    pub app_root: Option<PathBuf>,
}

/// Chooses the sandbox of one session from the enrollment, the stage's mode and the node's attestation.
///
/// An imported enrollment (`imported`, or an enrollment that says `"sandbox": "bypass"`) keeps v1's behaviour: no OS
/// profile, the stripped environment. A secret-shaped variable the project needs is passed only when the
/// enrollment's `pass_env` names it. Otherwise one layer is chosen; `Err` refuses the phase.
pub fn session_sandbox(
    local: &Value,
    imported: bool,
    stage: &str,
    mode: SandboxMode,
    workspace: &Path,
    caches: Vec<PathBuf>,
    node: NodeSandbox,
) -> Result<SessionSandbox, String> {
    let pass: Vec<String> = local
        .get("pass_env")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let env = if local.get("inherit_full_env") == Some(&Value::Bool(true)) && !imported {
        EnvSpec::InheritFull
    } else if pass.is_empty() {
        EnvSpec::InheritStripped
    } else {
        EnvSpec::InheritStrippedWith { pass }
    };
    let declared = local.get("sandbox").and_then(Value::as_str);
    // On a machine in bypass mode every session runs unconfined, whatever its enrollment declares, except what needs
    // Kordlet's profile to read only what it is given: a model call's workspace is refused here, never run without it.
    // A context-only answer runs (owner, 2026-11-27): its CLI keeps the read-only permission mode and gets no tools,
    // no repository and no MCP servers, so it can read only the context it is given.
    if node.machine_bypass {
        if stage == kordlet_types::model_call::STAGE {
            return Err(bypass_refusal("a model call's workspace"));
        }
        let mode = if stage == "evidence_answer" {
            mode
        } else {
            SandboxMode::Bypass
        };
        return Ok(SessionSandbox {
            layer: SandboxLayer::None,
            profile: None,
            env,
            label: format!(
                "none:{}",
                if mode == SandboxMode::Bypass {
                    "bypass"
                } else {
                    "read_only"
                }
            ),
            mode,
            app_root: None,
        });
    }
    // Only the enrollment (or v1's import) unconfines: the permission mode comes from the controller's harness
    // profile, so on its own it may not lift the sandbox.
    let bypass = declared == Some("bypass") || (imported && declared.is_none());
    let mode = if mode == SandboxMode::Bypass && !bypass {
        SandboxMode::WorkspaceWrite
    } else {
        mode
    };
    // An imported enrollment keeps v1's isolation for evidence-only work: the CLI's own isolation flags, no profile. A
    // model call's workspace always needs Kordlet's profile, whatever the enrollment: without it, it does not run.
    let read_denial = (stage == "evidence_answer" && !imported) || stage == kordlet_types::model_call::STAGE;
    let Some(layer) = SandboxLayer::choose(
        bypass && !read_denial,
        node.provider_tool_attested,
        read_denial,
        node.kordlet_os_supported,
    ) else {
        return Err("No sandbox layer this node can apply confines this phase".into());
    };
    let profile = match layer {
        SandboxLayer::KordletOs if mode == SandboxMode::WorkspaceWrite => {
            Some(SandboxProfile::workspace_write(workspace, caches))
        }
        SandboxLayer::KordletOs => Some(SandboxProfile::read_only(workspace)),
        _ => None,
    };
    let layer_name = match layer {
        SandboxLayer::ProviderTool => "provider_tool",
        SandboxLayer::KordletOs => "kordlet_os",
        SandboxLayer::None => "none",
    };
    let mode_name = match mode {
        SandboxMode::ReadOnly => "read_only",
        SandboxMode::WorkspaceWrite => "workspace_write",
        SandboxMode::Bypass => "bypass",
    };
    Ok(SessionSandbox {
        layer,
        profile,
        env,
        label: format!("{layer_name}:{mode_name}"),
        mode,
        app_root: None,
    })
}

// ------------------------------------------------------------------------------------------ a session's own places

/// The directory under the worker's state where each confined session's temporary directory is made.
pub const SESSION_TMP: &str = "session-tmp";
/// The directory under the worker's state where the private CLI homes live (`<harness>/<key>`).
pub const CLI_HOMES: &str = "cli-homes";
/// The entries of the worker's state directory every confined session reads again below its denied state directory:
/// the hooks directory Git is pointed at, which holds nothing. Everything else of the state directory a session gets
/// back is its own: its worktree, the Git directories it uses ([`worktree_git_dirs`]) and what the worker made for this
/// session alone (its kit, review or integration inputs, evidence directory, dependency environment).
pub const SESSION_READS: &[&str] = &["no-git-hooks"];

/// The worker's own places, which a confined session's profile denies.
#[derive(Debug, Clone, Copy)]
pub struct WorkerPlaces<'a> {
    /// The worker's state directory, denied as a whole.
    pub state: &'a Path,
    /// The worktree root, denied as a whole (every card's worktree, the model calls' and private answers' directories),
    /// also when it lies outside the state directory.
    pub worktrees: &'a Path,
    /// The worker's private files and directories (its token file, the managed projects' sources).
    pub private: &'a [PathBuf],
}

/// The Git directories a worktree uses outside itself, read from its `.git` file: the worktree's own Git directory, the
/// common directory it names, and the object stores that one borrows (`objects/info/alternates`). A session can rewrite
/// those files, so only a directory that is, as a real path, inside one of `roots` (the project's mirror and its
/// enrolled root) counts; nothing for a worktree whose `.git` is a directory, or that cannot be read.
pub fn worktree_git_dirs(cwd: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let read = |path: &Path| {
        kordlet_proc::fs::read_regular(path, 64 * 1024)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
    };
    let resolve = |base: &Path, text: &str| {
        let p = PathBuf::from(text.trim());
        if p.is_absolute() { p } else { base.join(p) }
    };
    let mut out = Vec::new();
    let Some(gitdir) = read(&cwd.join(".git"))
        .and_then(|t| t.strip_prefix("gitdir:").map(str::to_string))
        .map(|t| resolve(cwd, &t))
    else {
        return out;
    };
    // Only the shape the worker makes: `<common>/worktrees/<one name>`, whose common directory is that `<common>`.
    let shaped = gitdir
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "worktrees"))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let Some(expected_common) = shaped else {
        return out;
    };
    let common = read(&gitdir.join("commondir"))
        .map(|t| resolve(&gitdir, &t))
        .filter(|c| std::fs::canonicalize(c).ok() == std::fs::canonicalize(&expected_common).ok());
    out.push(gitdir);
    if let Some(common) = common {
        if let Some(alternates) = read(&common.join("objects/info/alternates")) {
            let objects = common.join("objects");
            out.extend(
                alternates
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                    .map(|l| resolve(&objects, l)),
            );
        }
        out.push(common);
    }
    let roots: Vec<PathBuf> = roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).collect();
    out.into_iter()
        .filter_map(|p| std::fs::canonicalize(&p).ok())
        .filter(|p| roots.iter().any(|r| p.starts_with(r)))
        .collect()
}

/// What a confined session's OS profile denies of the worker's own places besides its standard denies, and what it
/// reads again below them. Denied: the whole state directory (so an entry made later is denied too, and the directory
/// cannot be listed), the whole worktree root, the model calls' and private answers' directories, and the worker's
/// private places. Read again: [`SESSION_READS`], the Git directories of the session's worktree inside `git_roots`,
/// its checkout's root (`app_root`) and what the worker handed this session alone (`handed`: its kit, inputs, evidence
/// directory and dependency environment, a model call's kit). The session's own worktree and places are granted again
/// by the profile itself.
pub fn worker_places(
    places: WorkerPlaces<'_>,
    cwd: &Path,
    app_root: Option<&Path>,
    handed: &[PathBuf],
    git_roots: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut denies = vec![
        real(places.state),
        real(places.worktrees),
        real(&places.worktrees.join(super::model_call::CALLS_DIR)),
        real(&places.worktrees.join(".evidence-answers")),
    ];
    denies.extend(places.private.iter().filter(|p| p.is_absolute()).map(|p| real(p)));
    denies.sort();
    denies.dedup();
    let mut reads: Vec<PathBuf> = SESSION_READS.iter().map(|e| real(&places.state.join(e))).collect();
    reads.extend(worktree_git_dirs(cwd, git_roots));
    reads.extend(app_root.map(real));
    reads.extend(handed.iter().map(|k| real(k)));
    reads.dedup();
    (denies, reads)
}

/// A name no other session of this or an earlier worker took: the process id, a counter and the time in microseconds
/// (a process id is reused after a restart).
fn next_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    format!("{}-{n}-{micros:x}", std::process::id())
}

/// A session's own temporary directory under the worker's state directory (`session-tmp/<pid>-<n>`), private to the
/// worker's user, created empty and removed with everything in it when this is dropped, at the end of the session.
/// What a worker that stopped left there goes at its next start ([`sweep_session_places`]).
#[derive(Debug)]
pub struct SessionTemp {
    path: PathBuf,
}

impl SessionTemp {
    /// Creates a new, empty temporary directory for one session.
    pub fn create(state: &Path) -> std::io::Result<SessionTemp> {
        let parent = state.join(SESSION_TMP);
        kordlet_proc::private_dir(&parent)?;
        let path = parent.join(next_id());
        // Whatever an earlier worker with the same process id left there is not this session's.
        let _ = std::fs::remove_dir_all(&path);
        kordlet_proc::private_dir(&path)?;
        // The session's own caches, named by `kordlet_proc::env::CACHE_NAMES`.
        for (_, dir) in kordlet_proc::env::CACHE_NAMES {
            kordlet_proc::private_dir(&path.join(dir))?;
        }
        Ok(SessionTemp { path })
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionTemp {
    fn drop(&mut self) {
        // `remove_dir_all` never follows a link: one swapped in for the directory is removed, not its target.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The macOS keychain as Claude Code keeps its login there, read and written through `security` (never with the
/// login in an argument).
#[derive(Clone)]
pub struct Keychain {
    /// `/usr/bin/security`.
    pub program: PathBuf,
    /// The account the CLI files its item under (`$USER`, or `claude-code-user` for a name it would not use).
    pub account: String,
    pub runner: Arc<dyn Runner>,
}

/// Where a CLI's login is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginSource {
    /// A credential file (Claude Code's `.credentials.json`, Codex's `auth.json`).
    File(PathBuf),
    /// A keychain item (Claude Code on macOS), by service name.
    Keychain(String),
}

/// The largest credential file the worker copies.
pub const MAX_CREDENTIAL: u64 = 64 * 1024;

/// Where this worker's CLIs keep their logins and settings: its home directory, the variables of its environment that
/// relocate a CLI's home, and on macOS the keychain. [`CliLogins::none`] (the default of a host) knows no login, so a
/// private CLI home gets no credential; the worker's own binary uses [`CliLogins::from_env`].
#[derive(Clone, Default)]
pub struct CliLogins {
    pub home: Option<PathBuf>,
    /// `CLAUDE_CONFIG_DIR`, `CLAUDE_SECURESTORAGE_CONFIG_DIR` and `CODEX_HOME` as the worker has them.
    pub env: BTreeMap<String, String>,
    pub keychain: Option<Keychain>,
}

/// The variables [`CliLogins::from_env`] keeps.
const LOGIN_VARS: &[&str] = &["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR", "CODEX_HOME"];

impl CliLogins {
    /// No login anywhere.
    pub fn none() -> Self {
        CliLogins::default()
    }

    /// The logins under `home`, with these relocating variables, without a keychain.
    pub fn at(home: &Path, env: &[(&str, &str)]) -> Self {
        CliLogins {
            home: Some(home.to_path_buf()),
            env: env.iter().map(|(n, v)| ((*n).to_string(), (*v).to_string())).collect(),
            keychain: None,
        }
    }

    /// The worker's own: `$HOME`, the relocating variables of its environment, and on macOS the keychain when the home
    /// directory holds the user's keychains (a worker started with another `HOME`, as a test, never reads it).
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let env = LOGIN_VARS
            .iter()
            .filter_map(|n| std::env::var(n).ok().map(|v| ((*n).to_string(), v)))
            .collect();
        let program = PathBuf::from("/usr/bin/security");
        let keychain = (cfg!(target_os = "macos")
            && program.is_file()
            && home.as_ref().is_some_and(|h| h.join("Library/Keychains").is_dir()))
        .then(|| {
            let user = std::env::var("USER").unwrap_or_default();
            let valid = !user.is_empty()
                && user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            Keychain {
                program,
                account: if valid { user } else { "claude-code-user".into() },
                runner: Arc::new(kordlet_proc::run::SystemRunner),
            }
        });
        CliLogins { home, env, keychain }
    }

    fn var(&self, name: &str) -> Option<PathBuf> {
        self.env
            .get(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }

    /// The CLI's real home: `$CLAUDE_CONFIG_DIR`, else `~/.claude`; `$CODEX_HOME`, else `~/.codex`.
    pub fn real_home(&self, harness: &str) -> Option<PathBuf> {
        let (var, default) = match harness {
            "claude" => ("CLAUDE_CONFIG_DIR", ".claude"),
            "codex" => ("CODEX_HOME", ".codex"),
            _ => return None,
        };
        self.var(var).or_else(|| self.home.as_ref().map(|h| h.join(default)))
    }

    /// Where the CLI's login is, in the order the CLI reads it: Claude Code on macOS its keychain item first (named as
    /// the CLI names it: `Claude Code-credentials`, with the first 8 hex digits of the SHA-256 of a relocated
    /// configuration directory appended), then `.credentials.json` in its credential directory; Codex `auth.json`.
    pub fn sources(&self, harness: &str) -> Vec<LoginSource> {
        let mut out = Vec::new();
        match harness {
            "claude" => {
                let secure = self.env.get("CLAUDE_SECURESTORAGE_CONFIG_DIR");
                let config = self.env.get("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty());
                let hashed = match secure {
                    Some(dir) => (!dir.is_empty()).then_some(dir),
                    None => config,
                };
                if self.keychain.is_some() {
                    let mut service = String::from("Claude Code-credentials");
                    if let Some(dir) = hashed {
                        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(dir.as_bytes()));
                        service.push('-');
                        service.push_str(&digest[..8]);
                    }
                    out.push(LoginSource::Keychain(service));
                }
                let dir = match secure.filter(|d| !d.is_empty()) {
                    Some(dir) => Some(PathBuf::from(dir)).filter(|p| p.is_absolute()),
                    None => self.real_home("claude"),
                };
                out.extend(dir.map(|d| LoginSource::File(d.join(".credentials.json"))));
            }
            "codex" => out.extend(self.real_home("codex").map(|d| LoginSource::File(d.join("auth.json")))),
            _ => {}
        }
        out
    }

    /// The credential at `source`, if it can be read: a regular file, or the file a symbolic link there names when it
    /// is one of the owner's ([`owner_file`]).
    pub fn read(&self, source: &LoginSource) -> Option<Vec<u8>> {
        match source {
            LoginSource::File(path) => kordlet_proc::fs::read_regular(&owner_file(path)?, MAX_CREDENTIAL).ok(),
            LoginSource::Keychain(service) => {
                let keychain = self.keychain.as_ref()?;
                let argv: Vec<std::ffi::OsString> = vec![
                    keychain.program.clone().into(),
                    "find-generic-password".into(),
                    "-a".into(),
                    keychain.account.clone().into(),
                    "-w".into(),
                    "-s".into(),
                    service.into(),
                ];
                let (code, out) = run_keychain(keychain, argv, None)?;
                let text = String::from_utf8(out).ok()?;
                let text = text.trim();
                (code == Some(0) && !text.is_empty()).then(|| text.as_bytes().to_vec())
            }
        }
    }

    /// Writes a refreshed credential to `source`: a file atomically and private to the worker's user (through a
    /// symbolic link there to the owner's file it names, which stays a link: [`owner_file`]), a keychain item through
    /// `security -i` with the login in its standard input, hex-encoded, as the CLI writes it.
    pub fn write(&self, source: &LoginSource, bytes: &[u8]) -> Result<(), String> {
        match source {
            LoginSource::File(path) => {
                let target = owner_file(path).ok_or("the credential is not the owner's file")?;
                kordlet_proc::atomic_write(&target, bytes, true).map_err(|e| e.to_string())
            }
            LoginSource::Keychain(service) => {
                let keychain = self.keychain.as_ref().ok_or("no keychain")?;
                let input = format!(
                    "add-generic-password -U -a \"{}\" -s \"{}\" -X \"{}\"\n",
                    keychain.account,
                    service,
                    hex::encode(bytes)
                );
                let argv = vec![keychain.program.clone().into(), "-i".into()];
                match run_keychain(keychain, argv, Some(input.into_bytes())) {
                    Some((Some(0), _)) => Ok(()),
                    _ => Err("the keychain refused the refreshed login".into()),
                }
            }
        }
    }

    /// The worker's own minimal settings of a private CLI home: the model and reasoning effort the CLI's own settings
    /// file names (Claude Code's `model` and `effortLevel`, Codex's `model` and `model_reasoning_effort`, its selected
    /// profile first), so a session started without them runs as the worker's default says. Nothing else: no hooks,
    /// no MCP servers, no notify command, no instructions.
    pub fn private_settings(&self, harness: &str) -> Option<(&'static str, Vec<u8>)> {
        let env = |name: &str| self.env.get(name).cloned();
        let cli = CliSettings::read(&env, self.home.as_deref());
        match harness {
            "claude" => {
                let mut settings = Map::new();
                if let Some(model) = cli.claude_file_model {
                    settings.insert("model".into(), json!(model));
                }
                if let Some(effort) = cli.claude_effort {
                    settings.insert("effortLevel".into(), json!(effort));
                }
                Some((
                    "settings.json",
                    serde_json::to_vec_pretty(&settings).unwrap_or_default(),
                ))
            }
            "codex" => {
                let mut config = toml::Table::new();
                if let Some(model) = cli.codex_model {
                    config.insert("model".into(), toml::Value::String(model));
                }
                if let Some(effort) = cli.codex_effort {
                    config.insert("model_reasoning_effort".into(), toml::Value::String(effort));
                }
                Some(("config.toml", toml::to_string(&config).unwrap_or_default().into_bytes()))
            }
            _ => None,
        }
    }
}

/// Runs `security` once (10 s at most, no shell, the stripped environment): its exit code and standard output.
fn run_keychain(
    keychain: &Keychain,
    argv: Vec<std::ffi::OsString>,
    input: Option<Vec<u8>>,
) -> Option<(Option<i32>, Vec<u8>)> {
    let mut cmd = kordlet_proc::BoundedCommand::new(argv, std::env::temp_dir(), std::time::Duration::from_secs(10));
    if let Some(bytes) = input {
        cmd.stdin = kordlet_proc::StdinSpec::Bytes(bytes);
    }
    let mut sink = kordlet_proc::run::CollectSink::default();
    let result = keychain
        .runner
        .run(&cmd, &mut sink, &kordlet_proc::CancelToken::new())
        .ok()?;
    (!result.timed_out).then_some((result.exit_code, sink.stdout))
}

/// Whether a credential of `harness` is a login: a JSON object of at most [`MAX_CREDENTIAL`] bytes holding Claude Code's
/// OAuth login (`claudeAiOauth` with an access and a refresh token), or Codex's tokens or API key.
fn credential(harness: &str, bytes: &[u8]) -> Option<Value> {
    if bytes.len() as u64 > MAX_CREDENTIAL {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let ok = match harness {
        "claude" => value
            .get("claudeAiOauth")
            .and_then(Value::as_object)
            .is_some_and(|o| text(o.get("accessToken")) && text(o.get("refreshToken"))),
        "codex" => {
            let tokens = value.get("tokens").and_then(Value::as_object);
            tokens.is_some_and(|t| text(t.get("access_token")) && text(t.get("refresh_token")))
                || text(value.get("OPENAI_API_KEY"))
        }
        _ => false,
    };
    ok.then_some(value)
}

fn text(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// The part of a login a private CLI home gets: Claude Code's `claudeAiOauth` alone (never the tokens of its MCP
/// servers or anything else the credential store keeps), Codex's `OPENAI_API_KEY`, `tokens` and `last_refresh`.
fn seed_of(harness: &str, login: &Value) -> Value {
    let keys: &[&str] = match harness {
        "claude" => &["claudeAiOauth"],
        _ => &["OPENAI_API_KEY", "tokens", "last_refresh"],
    };
    Value::Object(
        keys.iter()
            .filter_map(|k| login.get(*k).map(|v| ((*k).to_string(), v.clone())))
            .collect(),
    )
}

/// Whether a session that may run until `need_until` (milliseconds since the epoch) needs the login's refresh token:
/// only when its access token would expire before then ([`usable_until`]). A login that says neither is given its
/// refresh token.
fn refresh_needed(harness: &str, seed: &Value, need_until: f64) -> bool {
    usable_until(harness, seed).is_none_or(|until| until <= need_until)
}

/// Until when (milliseconds since the epoch) the login's access token serves a session without a refresh: Claude Code
/// refreshes five minutes before `expiresAt` (milliseconds); Codex when its access token's `exp` (seconds) passes or
/// its `last_refresh` is eight days old. Ten minutes more are kept in hand. `None` when the login says neither; a
/// Codex login without tokens (an API key) serves without end.
fn usable_until(harness: &str, seed: &Value) -> Option<f64> {
    const MARGIN_MS: f64 = 10.0 * 60_000.0;
    match harness {
        "claude" => seed
            .pointer("/claudeAiOauth/expiresAt")
            .and_then(Value::as_f64)
            .map(|expires| expires - 5.0 * 60_000.0 - MARGIN_MS),
        _ => {
            let Some(tokens) = seed.get("tokens").filter(|t| t.is_object()) else {
                return Some(f64::INFINITY);
            };
            let exp = tokens
                .get("access_token")
                .and_then(Value::as_str)
                .and_then(|t| t.split('.').nth(1))
                .and_then(base64url)
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|c| c.get("exp").and_then(Value::as_f64));
            let refreshed = seed
                .get("last_refresh")
                .and_then(Value::as_str)
                .and_then(rfc3339_secs)
                .map(|s| s as f64 * 1000.0);
            match (exp, refreshed) {
                (Some(exp), Some(at)) => Some((exp * 1000.0).min(at + 8.0 * 86_400_000.0) - MARGIN_MS),
                _ => None,
            }
        }
    }
}

/// The file a credential at `path` is kept in: `path` itself unless it is a symbolic link (or missing); for a link
/// (an owner who keeps the CLI's login in a dotfiles or secrets directory), the regular file it names, when that file
/// belongs to the worker's own user and has no other hard link. `None` for anything else: the link is then neither
/// read through nor replaced by a regular file.
fn owner_file(path: &Path) -> Option<PathBuf> {
    let Ok(link) = std::fs::symlink_metadata(path) else {
        return Some(path.to_path_buf());
    };
    if !link.file_type().is_symlink() {
        return Some(path.to_path_buf());
    }
    let target = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::symlink_metadata(&target).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != kordlet_proc::posix::euid() || meta.nlink() != 1 {
            return None;
        }
    }
    Some(target)
}

/// The homes of this worker process's running sessions that hold their login's refresh token. The worker's state
/// lock keeps one worker process per state directory, so this, not the record on disk, says whether a holder is live.
static LIVE_HOLDERS: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn live_holders() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    LIVE_HOLDERS.lock().unwrap_or_else(|p| p.into_inner())
}

/// The file under a harness's homes that names the one live session holding the login's refresh token (its home's
/// key), read and written under the login lock ([`CliHome::claim_refresh`]).
const REFRESH_HOLDER: &str = "refresh.holder";

/// A seed without its refresh token: Claude Code's `claudeAiOauth` without `refreshToken` and
/// `refreshTokenExpiresAt` (the CLI then treats the login as inference-only and never refreshes it); Codex's tokens
/// with an empty `refresh_token`.
fn without_refresh(harness: &str, seed: &Value) -> Value {
    let mut out = seed.clone();
    match harness {
        "claude" => {
            if let Some(oauth) = out.get_mut("claudeAiOauth").and_then(Value::as_object_mut) {
                oauth.remove("refreshToken");
                oauth.remove("refreshTokenExpiresAt");
            }
        }
        _ => {
            if let Some(tokens) = out.get_mut("tokens").and_then(Value::as_object_mut)
                && tokens.contains_key("refresh_token")
            {
                tokens.insert("refresh_token".into(), json!(""));
            }
        }
    }
    out
}

/// Whether the session's credential holds a refresh token other than the one it got: it spent the owner's.
fn rotated(harness: &str, session: &Value, seed: &Value) -> bool {
    let pointer = if harness == "claude" {
        "/claudeAiOauth/refreshToken"
    } else {
        "/tokens/refresh_token"
    };
    let new = session
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty());
    new.is_some() && new != seed.pointer(pointer).and_then(Value::as_str)
}

/// Whether the scopes `have` include every scope of `want` (in any order).
fn covers(have: Option<&Value>, want: Option<&Value>) -> bool {
    let set = |v: Option<&Value>| -> Option<std::collections::BTreeSet<String>> {
        v?.as_array()?.iter().map(|s| s.as_str().map(str::to_string)).collect()
    };
    match (set(have), set(want)) {
        (Some(have), Some(want)) => want.is_subset(&have),
        (None, None) => true,
        _ => false,
    }
}

/// The current time in milliseconds since the epoch.
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// The fields of a refreshed login the worker takes back: Claude Code's access token, refresh token, their expiries
/// (`refreshTokenExpiresAt` when the session's copy has one); Codex's tokens and refresh time. Nothing else a session
/// leaves in its credential file ever reaches the owner's: the owner's own fields (Claude Code's `rateLimitTier`,
/// `subscriptionTypeSource` and the like) stay as they are.
const CLAUDE_REFRESH: &[&str] = &["accessToken", "refreshToken", "expiresAt", "refreshTokenExpiresAt"];

/// The longest a refresh token is believed to live, in milliseconds (400 days).
const MAX_REFRESH_LIFETIME_MS: f64 = 400.0 * 86_400_000.0;
const CODEX_REFRESH: &[&str] = &["id_token", "access_token", "refresh_token"];

/// The prefixes of Claude Code's OAuth access and refresh tokens (the CLI recognises its OAuth tokens by
/// `sk-ant-oat`).
const CLAUDE_ACCESS_PREFIX: &str = "sk-ant-oat";
const CLAUDE_REFRESH_PREFIX: &str = "sk-ant-ort";

/// The claims object OpenAI puts its ChatGPT account in, in Codex's ID and access tokens.
const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";

/// Decodes unpadded or padded base64url.
fn base64url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in text.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The ChatGPT account and user a Codex token names: its payload's (no signature is checked: the token only has to
/// name the same account and user as the one the session got) `chatgpt_account_id`, and `chatgpt_user_id`, else
/// `user_id`, else `sub`.
fn codex_identity(token: Option<&Value>) -> Option<(String, String)> {
    let payload = token?.as_str()?.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&base64url(payload)?).ok()?;
    let auth = claims.get(OPENAI_AUTH_CLAIM);
    let account = auth?.get("chatgpt_account_id")?.as_str()?.to_string();
    let user = auth
        .and_then(|a| a.get("chatgpt_user_id").or_else(|| a.get("user_id")))
        .or_else(|| claims.get("sub"))
        .and_then(Value::as_str)?
        .to_string();
    (!account.is_empty() && !user.is_empty()).then_some((account, user))
}

/// Seconds since the epoch of an RFC 3339 time (`2026-11-22T10:00:00Z`, fractions and offsets allowed).
fn rfc3339_secs(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, s) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &frac[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && rest.as_bytes()[3] == b':' => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            sign * (rest[1..3].parse::<i64>().ok()? * 3600 + rest[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    // Days from the civil date (H. Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + s - offset)
}

/// The owner's login `current` with the refresh of `session` merged in, or why not. The owner wins: the merge happens
/// only while the owner's refresh token is still the one the session got (`seed`), so a refresh by anyone else (the
/// owner, another session) is never overwritten. Only the refresh fields are taken, and only for the same login.
///
/// Claude Code: the session's `claudeAiOauth` must keep the seed's `subscriptionType` and every one of its `scopes`
/// (in any order), carry an OAuth
/// access and refresh token by their prefixes, and expire between an hour ago and 30 days from now; a
/// `refreshTokenExpiresAt` it carries must be later than now and within 400 days. Codex: the
/// session's ID and access tokens must name the seed's ChatGPT account and user, its `account_id` and API key must be
/// the seed's, and its `last_refresh` an RFC 3339 time no earlier than the seed's and at most five minutes from now.
/// A new refresh token without its own `refreshTokenExpiresAt` drops the old one's. Every other key
/// of `current` is kept as it is.
fn merge_refresh(
    harness: &str,
    session: &Value,
    seed: &Value,
    current: &Value,
    started: f64,
    now: f64,
) -> Result<Value, &'static str> {
    let mut merged = current.clone();
    match harness {
        "claude" => {
            let new = session
                .get("claudeAiOauth")
                .and_then(Value::as_object)
                .ok_or("no login")?;
            let old = seed.get("claudeAiOauth").and_then(Value::as_object).ok_or("no seed")?;
            let now_there = current
                .get("claudeAiOauth")
                .and_then(Value::as_object)
                .ok_or("the owner's login is gone")?;
            if now_there.get("refreshToken") != old.get("refreshToken") {
                return Err("the owner's login changed since the session started");
            }
            if new.get("subscriptionType") != old.get("subscriptionType")
                || now_there.get("subscriptionType") != old.get("subscriptionType")
                || !covers(new.get("scopes"), old.get("scopes"))
                || !covers(now_there.get("scopes"), old.get("scopes"))
            {
                return Err("another login");
            }
            let access = new.get("accessToken").and_then(Value::as_str).unwrap_or_default();
            let refresh = new.get("refreshToken").and_then(Value::as_str).unwrap_or_default();
            if access.len() <= CLAUDE_ACCESS_PREFIX.len()
                || !access.starts_with(CLAUDE_ACCESS_PREFIX)
                || refresh.len() <= CLAUDE_REFRESH_PREFIX.len()
                || !refresh.starts_with(CLAUDE_REFRESH_PREFIX)
            {
                return Err("tokens of another kind");
            }
            let expires = new.get("expiresAt").and_then(Value::as_f64).ok_or("no expiry")?;
            if !(now - 3_600_000.0..=now + 30.0 * 86_400_000.0).contains(&expires) {
                return Err("an implausible expiry");
            }
            // A rotated refresh token comes with its own expiry; one that is there must be a later time within the
            // longest lifetime a refresh token has.
            if let Some(refresh_expires) = new.get("refreshTokenExpiresAt") {
                let at = refresh_expires.as_f64().ok_or("an unreadable refresh token expiry")?;
                if !(at > now && at <= now + MAX_REFRESH_LIFETIME_MS) {
                    return Err("an implausible refresh token expiry");
                }
            }
            let target = merged
                .get_mut("claudeAiOauth")
                .and_then(Value::as_object_mut)
                .ok_or("the owner's login is gone")?;
            for key in CLAUDE_REFRESH {
                if let Some(v) = new.get(*key) {
                    target.insert((*key).to_string(), v.clone());
                }
            }
            // A new refresh token without its expiry: the old token's expiry would only mislead.
            if new.get("refreshTokenExpiresAt").is_none() && new.get("refreshToken") != old.get("refreshToken") {
                target.remove("refreshTokenExpiresAt");
            }
        }
        "codex" => {
            let new = session.get("tokens").and_then(Value::as_object).ok_or("no tokens")?;
            let old = seed
                .get("tokens")
                .and_then(Value::as_object)
                .ok_or("no tokens to refresh")?;
            let now_there = current
                .get("tokens")
                .and_then(Value::as_object)
                .ok_or("the owner's login is gone")?;
            if now_there.get("refresh_token") != old.get("refresh_token") {
                return Err("the owner's login changed since the session started");
            }
            let account = old.get("account_id");
            if new.get("account_id") != account || now_there.get("account_id") != account {
                return Err("another account");
            }
            if session.get("OPENAI_API_KEY") != seed.get("OPENAI_API_KEY") {
                return Err("a changed API key");
            }
            let who = codex_identity(old.get("id_token")).ok_or("the seed names no account")?;
            if codex_identity(new.get("id_token")).as_ref() != Some(&who)
                || codex_identity(new.get("access_token")).as_ref() != Some(&who)
            {
                return Err("another account or user");
            }
            if !text(new.get("refresh_token")) {
                return Err("no refresh token");
            }
            let refreshed = session
                .get("last_refresh")
                .and_then(Value::as_str)
                .ok_or("no refresh time")?;
            let at = rfc3339_secs(refreshed).ok_or("an unreadable refresh time")? as f64 * 1000.0;
            // Not before the refresh the session started from (or an hour before it started, when the seed says none),
            // and not in the future.
            let since = seed
                .get("last_refresh")
                .and_then(Value::as_str)
                .and_then(rfc3339_secs)
                .map_or(started - 3_600_000.0, |s| s as f64 * 1000.0 - 300_000.0);
            if !(since..=now + 300_000.0).contains(&at) {
                return Err("an implausible refresh time");
            }
            let target = merged
                .get_mut("tokens")
                .and_then(Value::as_object_mut)
                .ok_or("the owner's login is gone")?;
            for key in CODEX_REFRESH {
                if let Some(v) = new.get(*key).filter(|v| v.is_string()) {
                    target.insert((*key).to_string(), v.clone());
                }
            }
            merged
                .as_object_mut()
                .ok_or("not an object")?
                .insert("last_refresh".into(), json!(refreshed));
        }
        _ => return Err("no login"),
    }
    Ok(merged)
}

/// The file a private CLI home holds the login in.
pub fn credential_file(harness: &str) -> Option<&'static str> {
    match harness {
        "claude" => Some(".credentials.json"),
        "codex" => Some("auth.json"),
        _ => None,
    }
}

/// The variables that point a CLI at its private home.
pub fn cli_home_names(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude" => &["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"],
        "codex" => &["CODEX_HOME"],
        _ => &[],
    }
}

/// The largest saved session the worker carries from one turn of a lead session to the next.
pub const MAX_SAVED_SESSION: u64 = 256 * 1024 * 1024;
/// The most files of saved sessions the worker carries from one turn to the next.
pub const MAX_SAVED_FILES: usize = 16;

/// The name Claude Code files a directory's saved sessions under (`projects/<name>`): every character but an ASCII
/// letter or digit becomes `-`, and a name longer than 200 characters is cut there and given a hash, which is matched
/// by its prefix.
pub(crate) fn claude_project_names(cwd: &Path) -> Vec<String> {
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut out: Vec<String> = [cwd.to_path_buf(), real]
        .iter()
        .map(|p| {
            p.to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect()
        })
        .collect();
    out.dedup();
    out
}

/// Whether a `projects/<name>` directory holds `cwd`'s saved sessions.
fn claude_project_matches(name: &str, cwd: &Path) -> bool {
    claude_project_names(cwd)
        .iter()
        .any(|n| name == n || (n.len() > 200 && name.starts_with(&format!("{}-", &n[..200]))))
}

/// The saved session `id` in a private home (`home`, a real directory) a resumed turn needs, relative to the home:
/// Claude Code's `projects/<the worktree's name>/<id>.jsonl`, Codex's rollout under `sessions/` that names the thread.
/// Nothing else: not Claude Code's auto-memory, not Codex's `.env`, memories or shell snapshots, not another session's
/// transcript. Only real directories and files are listed.
fn saved_sessions(home: &Path, harness: &str, cwd: &Path, id: &str) -> Vec<PathBuf> {
    let wanted = |name: &str| match harness {
        "claude" => name == format!("{id}.jsonl"),
        _ => name.ends_with(".jsonl") && name.contains(id),
    };
    let wanted = &wanted;
    fn jsonl(
        dir: &Path,
        rel: &Path,
        depth: usize,
        recurse: bool,
        wanted: &dyn Fn(&str) -> bool,
        out: &mut Vec<PathBuf>,
    ) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = PathBuf::from(entry.file_name());
            if kind.is_file() && wanted(&name.to_string_lossy()) {
                out.push(rel.join(&name));
            } else if kind.is_dir() && recurse && depth < 6 {
                jsonl(&entry.path(), &rel.join(&name), depth + 1, recurse, wanted, out);
            }
        }
    }
    let mut out = Vec::new();
    match harness {
        "claude" => {
            for entry in std::fs::read_dir(home.join("projects")).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type().is_ok_and(|t| t.is_dir()) && claude_project_matches(&name, cwd) {
                    jsonl(
                        &entry.path(),
                        &Path::new("projects").join(&name),
                        0,
                        false,
                        wanted,
                        &mut out,
                    );
                }
            }
        }
        _ => {
            let sessions = home.join("sessions");
            if std::fs::symlink_metadata(&sessions).is_ok_and(|m| m.is_dir()) {
                jsonl(&sessions, Path::new("sessions"), 0, true, wanted, &mut out);
            }
        }
    }
    out
}

/// A session's private CLI home: a directory of its own under the worker's state (`cli-homes/<harness>/<key>`, 0700)
/// that the CLI is pointed at instead of its shared home ([`cli_home_names`]). It holds only the login part of the
/// CLI's credential ([`seed_of`]) and the worker's minimal settings ([`CliLogins::private_settings`]) when the session
/// starts; never the CLI's hooks, MCP servers, instructions or other projects' transcripts. When the session ends, a
/// refreshed login's refresh fields are merged back into the owner's login, and nothing else is
/// ([`CliHome::sync_back`]).
///
/// An implementation's home is kept per worktree (`lead-<hash of its directory>-<n>`, a new name each turn), so a later
/// turn of the card's lead session that resumes there finds the session the CLI saved: each turn starts in a new
/// directory into which only the resumed saved session is carried ([`saved_sessions`]), and the copy of the login goes
/// when each turn ends. A fresh
/// session there starts empty, and a home whose worktree is gone is removed (at the next start of a lead home, and at
/// the worker's start). Every other session's home (`tmp-<pid>-<n>`) is removed when it ends.
///
/// The worker reaches what is inside a home only from the descriptor of the harness's directory, never through a link
/// (`kordlet_proc::fs::read_beneath`), and acts on a home only while it is the directory made for the session (the
/// same device and inode): a session that swapped in a link for its home has the link removed, and nothing else
/// happens.
pub struct CliHome {
    dir: PathBuf,
    key: String,
    path: PathBuf,
    harness: &'static str,
    persistent: bool,
    made: Option<(u64, u64)>,
    source: Option<LoginSource>,
    seeded: Option<Vec<u8>>,
    seed: Value,
    /// The session got the refresh token (its access token would expire before the session could end); without it,
    /// nothing is ever copied back. At most one live session per login holds it ([`CliHome::claim_refresh`]).
    refresh_handed: bool,
    /// When the session needed the refresh token but another live session held it: until when its access token alone
    /// serves it, which caps its deadline ([`CliHome::usable_until`]).
    capped_until: Option<f64>,
    /// When the home was made, in milliseconds since the epoch.
    started: f64,
    logins: CliLogins,
}

impl std::fmt::Debug for CliHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliHome")
            .field("path", &self.path)
            .field("harness", &self.harness)
            .field("persistent", &self.persistent)
            .finish_non_exhaustive()
    }
}

/// The key of an implementation's private home: its worktree's real path, hashed.
fn lead_key(cwd: &Path) -> String {
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        real.to_string_lossy().as_bytes(),
    ));
    format!("lead-{}", &digest[..16])
}

/// The file beside a lead home that names its worktree.
fn origin_file(home: &Path) -> PathBuf {
    home.with_extension("origin")
}

/// The device and inode of a real directory (not a link), if `path` is one.
fn identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Some((0, 0))
    }
}

/// Removes what is at `path` without following a link: a link itself, or a directory with what it holds.
fn remove_entry(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Removes the lead homes under `dir` whose worktree is gone, and what an earlier turn left set aside; returns how
/// many.
fn sweep_lead_homes(dir: &Path) -> usize {
    let mut removed = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".old-") {
            remove_entry(&path);
            removed += 1;
            continue;
        }
        if !name.starts_with("lead-") || path.extension().is_some() {
            continue;
        }
        let origin = kordlet_proc::fs::read_regular(&origin_file(&path), 8192)
            .ok()
            .map(|b| PathBuf::from(String::from_utf8_lossy(&b).into_owned()));
        if origin.is_none_or(|o| !o.is_dir()) {
            remove_entry(&path);
            let _ = std::fs::remove_file(origin_file(&path));
            removed += 1;
        }
    }
    removed
}

impl CliHome {
    /// Prepares the private home of a `harness` session; `None` for a harness without one. `lead` is the worktree of
    /// an implementation (its home is kept per worktree), `None` a throwaway home; `resume` names the saved session the
    /// turn resumes, which alone is carried from the earlier turn's home into the new one. `need_until` is when the
    /// session may still run (its deadline, in milliseconds since the epoch): while the login's access token outlives
    /// it, the session gets no refresh token ([`refresh_needed`]).
    ///
    /// Every turn of a lead session gets a home of a new name (`lead-<hash of its worktree>-<n>`): a process an earlier
    /// turn left running keeps no grant on it. The earlier homes of the worktree are removed once their saved session
    /// is carried over. The name is taken, and the earlier homes listed, under a lock on the harness's homes, so two
    /// sessions never sweep or take a home at once; the rest happens after it.
    pub fn prepare(
        state: &Path,
        harness: &str,
        lead: Option<&Path>,
        resume: Option<&str>,
        logins: &CliLogins,
        need_until: f64,
    ) -> std::io::Result<Option<CliHome>> {
        let (Some(_), Some((settings_name, settings))) = (credential_file(harness), logins.private_settings(harness))
        else {
            return Ok(None);
        };
        let harness: &'static str = if harness == "claude" { "claude" } else { "codex" };
        let dir = state.join(CLI_HOMES).join(harness);
        kordlet_proc::private_dir(&state.join(CLI_HOMES))?;
        kordlet_proc::private_dir(&dir)?;
        let (key, path, earlier) = {
            let lock_dir = dir.join("homes.lock");
            kordlet_proc::private_dir(&lock_dir)?;
            let _held = kordlet_proc::StateLock::acquire_wait(&lock_dir, kordlet_proc::lock::MAX_WAIT, &|| false)
                .map_err(|e| std::io::Error::other(format!("the CLI homes are locked: {e}")))?;
            let (key, earlier) = match lead {
                Some(cwd) => {
                    sweep_lead_homes(&dir);
                    let prefix = format!("{}-", lead_key(cwd));
                    let earlier: Vec<PathBuf> = std::fs::read_dir(&dir)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter(|e| {
                            let name = e.file_name().to_string_lossy().into_owned();
                            name.starts_with(&prefix) && !name.contains('.')
                        })
                        .map(|e| e.path())
                        .collect();
                    (format!("{prefix}{}", next_id()), earlier)
                }
                None => (format!("tmp-{}", next_id()), Vec::new()),
            };
            let path = dir.join(&key);
            // The worktree is named before the home exists, so a sweep never finds a lead home without its worktree.
            if let Some(cwd) = lead {
                let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
                kordlet_proc::atomic_write(&origin_file(&path), real.to_string_lossy().as_bytes(), true)?;
            }
            kordlet_proc::private_dir(&path)?;
            (key, path, earlier)
        };
        let made = identity(&path);
        // Only a session id of plain characters names a file to carry.
        let resume = resume.filter(|id| {
            !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
        if let (Some(cwd), Some(id)) = (lead, resume) {
            let mut files = 0;
            let mut bytes_left = MAX_SAVED_SESSION;
            for old in earlier.iter().filter(|o| identity(o).is_some()) {
                let old_key = old.file_name().map(PathBuf::from).unwrap_or_default();
                for rel in saved_sessions(old, harness, cwd, id) {
                    if files >= MAX_SAVED_FILES {
                        break;
                    }
                    if let Ok(bytes) = kordlet_proc::fs::read_beneath(&dir, &old_key.join(&rel), bytes_left)
                        && kordlet_proc::fs::write_beneath(&dir, &Path::new(&key).join(&rel), &bytes, bytes_left, true)
                            .is_ok()
                    {
                        files += 1;
                        bytes_left = bytes_left.saturating_sub(bytes.len() as u64);
                    }
                }
            }
        }
        for old in &earlier {
            remove_entry(old);
            let _ = std::fs::remove_file(origin_file(old));
        }
        let started = now_ms();
        let mut home = CliHome {
            dir,
            key,
            path,
            harness,
            persistent: lead.is_some(),
            made,
            source: None,
            seeded: None,
            seed: Value::Null,
            refresh_handed: false,
            capped_until: None,
            started,
            logins: logins.clone(),
        };
        kordlet_proc::atomic_write(&home.path.join(settings_name), &settings, true)?;
        home.seed_login(need_until)?;
        Ok(Some(home))
    }

    /// Copies the login part of the credential into the home, from the first place the CLI would read it; its refresh
    /// token only when the access token would expire before the session could end (`need_until`) and no other live
    /// session holds it. Two sessions with one refresh token race to refresh it, and the one that rotates it second
    /// holds a spent token: another runs on the access token alone, its deadline capped at when that stops serving
    /// ([`CliHome::usable_until`]).
    fn seed_login(&mut self, need_until: f64) -> std::io::Result<()> {
        let Some(file) = credential_file(self.harness) else {
            return Ok(());
        };
        let harness = self.harness;
        for source in self.logins.sources(harness) {
            if let Some(login) = self.logins.read(&source).and_then(|b| credential(harness, &b)) {
                let mut seed = seed_of(harness, &login);
                let needed = refresh_needed(harness, &seed, need_until);
                self.refresh_handed = needed && (self.refresh_handed || self.claim_refresh());
                self.capped_until = None;
                if !self.refresh_handed {
                    // A fresher access token needs it no longer: it goes back at once.
                    self.release_refresh();
                    if needed {
                        self.capped_until = usable_until(harness, &seed);
                    }
                    seed = without_refresh(harness, &seed);
                }
                self.seeded = Some(serde_json::to_vec(&seed).unwrap_or_default());
                self.seed = seed;
                self.source = Some(source);
                break;
            }
        }
        if let Some(bytes) = &self.seeded {
            kordlet_proc::atomic_write(&self.path.join(file), bytes, true)?;
        }
        Ok(())
    }

    /// Before the session starts, copies the login in again ([`CliHome::seed_login`]): a session that waits while
    /// another holds the refresh token takes it once that one has ended, or a fresher access token the owner's login
    /// got meanwhile (the holder's refresh, merged back when it ended).
    pub fn reseed(&mut self, need_until: f64) -> std::io::Result<()> {
        self.seed_login(need_until)
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the login came from, if the worker found one.
    pub fn source(&self) -> Option<&LoginSource> {
        self.source.as_ref()
    }

    /// When the session needed the login's refresh token while another live session held it: until when (milliseconds
    /// since the epoch) its access token alone serves it. The caller ends the session by then.
    pub fn usable_until(&self) -> Option<f64> {
        self.capped_until
    }

    /// Takes the login's refresh token for this session, under the login lock: only when no other live session holds
    /// it. The holder named in [`REFRESH_HOLDER`] is live only while its home is one this worker process holds for a
    /// running session ([`LIVE_HOLDERS`]): a home whose holder record could not be removed when it ended (the lock
    /// was busy), or one a stopped worker left, holds nothing. A lock that cannot be taken is no claim.
    fn claim_refresh(&self) -> bool {
        let lock_dir = self.dir.join("login.lock");
        let held = kordlet_proc::private_dir(&lock_dir).ok().and_then(|_| {
            kordlet_proc::StateLock::acquire_wait(&lock_dir, std::time::Duration::from_secs(5), &|| false).ok()
        });
        let Some(_held) = held else {
            return false;
        };
        let holder = kordlet_proc::fs::read_beneath(&self.dir, Path::new(REFRESH_HOLDER), 256)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|k| !k.is_empty() && k != &self.key && !k.contains('/') && !k.contains(".."));
        if holder.is_some_and(|k| live_holders().contains(&self.dir.join(k))) {
            return false;
        }
        let claimed =
            kordlet_proc::fs::write_beneath(&self.dir, Path::new(REFRESH_HOLDER), self.key.as_bytes(), 256, true)
                .is_ok();
        if claimed {
            live_holders().insert(self.path.clone());
        }
        claimed
    }

    /// Gives the refresh token back when this session holds it: at once in this process ([`LIVE_HOLDERS`]), and its
    /// record under the login lock, when the lock can be taken (a record left behind names a holder no longer live).
    fn release_refresh(&self) {
        if !live_holders().remove(&self.path) {
            return;
        }
        let lock_dir = self.dir.join("login.lock");
        let Ok(_held) = kordlet_proc::StateLock::acquire_wait(&lock_dir, std::time::Duration::from_secs(5), &|| false)
        else {
            return;
        };
        let mine = kordlet_proc::fs::read_beneath(&self.dir, Path::new(REFRESH_HOLDER), 256)
            .is_ok_and(|b| b == self.key.as_bytes());
        if mine {
            let _ = kordlet_proc::fs::remove_beneath(&self.dir, Path::new(REFRESH_HOLDER));
        }
    }

    /// Whether the home is still the directory made for the session: not a link, the same device and inode.
    fn intact(&self) -> bool {
        self.made.is_some() && identity(&self.path) == self.made
    }

    /// Merges a refreshed login back into the owner's ([`merge_refresh`]): only while the home is intact, only when the
    /// session's credential changed since it was copied in and is read without following a link or a second hard
    /// link, only when the owner is still logged in there, under a lock against the other sessions of this worker.
    /// Returns whether it wrote. Nothing else of the private home ever leaves it.
    pub fn sync_back(&mut self) -> bool {
        let (Some(source), Some(file)) = (self.source.clone(), credential_file(self.harness)) else {
            return false;
        };
        if !self.refresh_handed || !self.intact() {
            return false;
        }
        let rel = Path::new(&self.key).join(file);
        let Ok(bytes) = kordlet_proc::fs::read_beneath(&self.dir, &rel, MAX_CREDENTIAL) else {
            return false;
        };
        if self.seeded.as_deref() == Some(bytes.as_slice()) {
            return false;
        }
        let Some(session) = credential(self.harness, &bytes) else {
            tracing::warn!(target: "kordlet::cli_home", "a session left a credential that is not a login; it stays");
            return false;
        };
        let lock_dir = self.dir.join("login.lock");
        let held = kordlet_proc::private_dir(&lock_dir).ok().and_then(|_| {
            kordlet_proc::StateLock::acquire_wait(&lock_dir, std::time::Duration::from_secs(5), &|| false).ok()
        });
        let Some(_held) = held else {
            tracing::warn!(target: "kordlet::cli_home", "the login lock is held; a refreshed login was not copied back");
            return false;
        };
        let Some(current) = self
            .logins
            .read(&source)
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            return false;
        };
        let merged = match merge_refresh(self.harness, &session, &self.seed, &current, self.started, now_ms()) {
            Ok(merged) => merged,
            Err(why) if rotated(self.harness, &session, &self.seed) => {
                // The session spent the refresh token the owner's login holds: until the owner signs in again, the
                // CLI there may not refresh. The owner is told, with the reason and no token.
                tracing::error!(target: "kordlet::cli_home", why, "a session rotated the login's refresh token and the new one was not copied back; sign the CLI in again if it reports an expired login");
                return false;
            }
            Err(why) => {
                tracing::warn!(target: "kordlet::cli_home", why, "a refreshed login was not copied back");
                return false;
            }
        };
        let out = serde_json::to_vec(&merged).unwrap_or_default();
        match self.logins.write(&source, &out) {
            Ok(()) => {
                self.seeded = Some(bytes);
                true
            }
            Err(e) => {
                tracing::warn!(target: "kordlet::cli_home", error = %e, "a refreshed login could not be copied back");
                false
            }
        }
    }
}

impl Drop for CliHome {
    fn drop(&mut self) {
        if !self.intact() {
            // A link swapped in for the home (or another directory) goes; nothing is read or removed through it.
            remove_entry(&self.path);
            self.release_refresh();
            return;
        }
        self.sync_back();
        self.release_refresh();
        if !self.persistent {
            remove_entry(&self.path);
        } else if let Some(file) = credential_file(self.harness) {
            // A kept home keeps the saved sessions, never a copy of the login between turns.
            let _ = kordlet_proc::fs::remove_beneath(&self.dir, &Path::new(&self.key).join(file));
        }
    }
}

/// A confined session's own places: its temporary directory and, for a CLI that keeps a home, its private CLI home.
/// Held until the session has ended.
#[derive(Debug)]
pub struct SessionPlaces {
    pub temp: SessionTemp,
    pub home: Option<CliHome>,
}

impl SessionPlaces {
    /// Makes the places of one session of `harness` (`lead`: an implementation's worktree, whose home is kept).
    pub fn prepare(
        state: &Path,
        harness: &str,
        lead: Option<&Path>,
        resume: Option<&str>,
        logins: &CliLogins,
        need_until: f64,
    ) -> std::io::Result<SessionPlaces> {
        let temp = SessionTemp::create(state)?;
        let home = CliHome::prepare(state, harness, lead, resume, logins, need_until)?;
        Ok(SessionPlaces { temp, home })
    }

    /// `profile` with these places granted, denying besides its own denies the relocated CLI homes of the worker's
    /// environment and the worker's own places, reading again what the session needs below them ([`worker_places`]),
    /// and for a workspace-write session writing `writes`. Every Git directory stays read-only.
    #[allow(clippy::too_many_arguments)]
    pub fn confine(
        &self,
        profile: SandboxProfile,
        places: WorkerPlaces<'_>,
        cwd: &Path,
        app_root: Option<&Path>,
        handed: &[PathBuf],
        writes: &[PathBuf],
        git_roots: &[PathBuf],
        env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    ) -> SandboxProfile {
        let mut profile = profile.with_temp(self.temp.path());
        if let Some(home) = &self.home {
            profile = profile.with_cli_home(home.path());
        }
        let (worker_denies, reads) = worker_places(places, cwd, app_root, handed, git_roots);
        // Reads come back only below the worker's own denied roots, never below another deny (a CLI's login, the
        // model calls' directories), wherever a rewritten `.git` file points.
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let mut within = vec![real(places.state), real(places.worktrees)];
        within.extend(places.private.iter().map(|p| real(p)));
        profile = profile.reread_within(within);
        // A workspace-write session writes what was made for it to write (its evidence directory). No Git directory:
        // a session that wrote its worktree's own one could point the worker's later Git commands at a repository of
        // its own, or move what the worker commits; staging, committing and merging stay the worker's.
        profile = profile.with_writes(writes.iter().cloned());
        let mut denies = kordlet_proc::sandbox::profile::relocated_denies(env);
        denies.extend(worker_denies);
        for d in denies {
            if !profile.deny_paths.contains(&d) {
                profile = profile.deny(d);
            }
        }
        profile.with_reads(reads)
    }

    /// `job` with the variables that name these places.
    pub fn job_vars(&self, harness: &str, job: JobVars) -> Result<JobVars, kordlet_proc::env::JobEnvError> {
        let job = job.with_temp(self.temp.path())?;
        match &self.home {
            Some(home) => job.with_cli_home(cli_home_names(harness), home.path()),
            None => Ok(job),
        }
    }
}

/// At the worker's start, under its state lock (no session runs): removes every session's temporary directory and
/// every throwaway CLI home a stopped worker left, what a turn set aside, and the lead homes whose worktree is gone.
/// Returns how many entries went.
pub fn sweep_session_places(state: &Path) -> usize {
    let mut removed = 0;
    for entry in std::fs::read_dir(state.join(SESSION_TMP))
        .into_iter()
        .flatten()
        .flatten()
    {
        remove_entry(&entry.path());
        removed += 1;
    }
    for harness in std::fs::read_dir(state.join(CLI_HOMES)).into_iter().flatten().flatten() {
        let dir = harness.path();
        // No session runs: none holds a login's refresh token.
        let _ = std::fs::remove_file(dir.join(REFRESH_HOLDER));
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with("tmp-") {
                remove_entry(&entry.path());
                removed += 1;
            }
        }
        removed += sweep_lead_homes(&dir);
    }
    removed
}

/// `EnvAllowlist` (`ARCHITECTURE.md` 10.1): a new enrollment's session environment starts from nothing plus an
/// allowlist instead of the worker's stripped environment: the base set of [`EnvSpec::Allowlist`] (`PATH`, `HOME`,
/// locale, temporary directory, what Windows needs), the names the enrollment declares in `allow_env` and `pass_env`,
/// and, applied later by the caller, the job's own variables. Never a provider key, even when declared.
///
/// `env` is what [`session_sandbox`] chose; it is returned unchanged for an imported enrollment, for every enrollment
/// on a machine in bypass mode (it runs like an imported one), and for an owner-marked full inheritance
/// (`InheritFull`, badged): those keep the stripped (or full) environment.
pub fn allowlisted_env(local: &Value, imported: bool, node: NodeSandbox, env: EnvSpec) -> EnvSpec {
    if imported || node.machine_bypass || matches!(env, EnvSpec::InheritFull) {
        return env;
    }
    let mut names: Vec<String> = Vec::new();
    for key in ["allow_env", "pass_env"] {
        for name in local.get(key).and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = name.as_str().map(str::trim).filter(|n| !n.is_empty())
                && !names.iter().any(|n| n.eq_ignore_ascii_case(name))
            {
                names.push(name.to_string());
            }
        }
    }
    EnvSpec::Allowlist(names)
}

/// Registration point: a stage this worker does not run (v1 "Unsupported job stage").
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let _ = ctx;
    let mut out = JobResult::failure("Unsupported job stage", "authority_required");
    out.extra.insert(
        "data".into(),
        json!({"failure": {"category": "configuration", "reason": "authority_required", "stage": job.stage}}),
    );
    out
}

#[cfg(test)]
mod effective_default_tests {
    use std::collections::BTreeMap;

    use super::*;

    fn enrolled(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
        pairs.iter().map(|(h, s)| ((*h).to_string(), s.clone())).collect()
    }

    fn home_with(claude: Option<&str>, codex: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        if let Some(text) = claude {
            std::fs::create_dir_all(home.path().join(".claude")).unwrap();
            std::fs::write(home.path().join(".claude/settings.json"), text).unwrap();
        }
        if let Some(text) = codex {
            std::fs::create_dir_all(home.path().join(".codex")).unwrap();
            std::fs::write(home.path().join(".codex/config.toml"), text).unwrap();
        }
        home
    }

    #[test]
    fn an_unset_enrollment_shows_what_each_cli_is_set_to() {
        let home = home_with(
            Some(r#"{"model": "sonnet", "effortLevel": "high", "theme": "dark"}"#),
            Some("model = \"top-model\"\nmodel_reasoning_effort = \"medium\"\n"),
        );
        let harnesses = enrolled(&[("claude", json!({"binary": "/x/claude"})), ("codex", json!({}))]);
        let shown = effective_defaults(&harnesses, &|_| None, Some(home.path()));
        assert_eq!(
            shown["claude"],
            json!({"model": "sonnet", "model_source": "cli_config", "reasoning_effort": "high",
                "reasoning_effort_source": "cli_config"})
        );
        assert_eq!(shown["codex"]["model"], "top-model");
        assert_eq!(shown["codex"]["reasoning_effort"], "medium");
    }

    #[test]
    fn the_enrollment_wins_and_the_environment_comes_before_the_settings_file() {
        let home = home_with(Some(r#"{"model": "sonnet"}"#), None);
        let harnesses = enrolled(&[
            ("claude", json!({})),
            ("codex", json!({"model": "pinned", "reasoning_effort": "xhigh"})),
        ]);
        let env = |name: &str| (name == "ANTHROPIC_MODEL").then(|| "opus".to_string());
        let shown = effective_defaults(&harnesses, &env, Some(home.path()));
        assert_eq!(shown["claude"]["model"], "opus");
        assert_eq!(shown["claude"]["model_source"], "env");
        assert_eq!(shown["claude"]["reasoning_effort"], Value::Null);
        assert_eq!(shown["claude"]["reasoning_effort_source"], "cli_builtin");
        assert_eq!(shown["codex"]["model"], "pinned");
        assert_eq!(shown["codex"]["model_source"], "worker");
        assert_eq!(shown["codex"]["reasoning_effort_source"], "worker");
    }

    #[test]
    fn a_selected_codex_profile_comes_before_the_top_level_settings() {
        let home = home_with(
            None,
            Some("model = \"top\"\nprofile = \"fast\"\n[profiles.fast]\nmodel = \"quick\"\n"),
        );
        let shown = effective_defaults(&enrolled(&[("codex", json!({}))]), &|_| None, Some(home.path()));
        assert_eq!(shown["codex"]["model"], "quick");
        assert_eq!(shown["codex"]["reasoning_effort_source"], "cli_builtin");
    }

    #[test]
    fn paseo_shows_its_provider_and_falls_back_to_that_providers_cli() {
        let home = home_with(
            Some(r#"{"model": "sonnet", "effortLevel": "max"}"#),
            Some("model = \"top\"\n"),
        );
        // The daemon does not see the worker's environment, so ANTHROPIC_MODEL never shows for Paseo.
        let env = |name: &str| (name == "ANTHROPIC_MODEL").then(|| "opus".to_string());
        let unset = effective_defaults(
            &enrolled(&[("paseo", json!({"provider": "claude"}))]),
            &env,
            Some(home.path()),
        );
        assert_eq!(
            unset["paseo"],
            json!({"provider": "claude", "model": "sonnet", "model_source": "cli_config",
                "reasoning_effort": "max", "reasoning_effort_source": "cli_config"})
        );
        // The enrollment's effort comes before its `thinking`, for the enrolled provider.
        let own = effective_defaults(
            &enrolled(&[(
                "paseo",
                json!({"provider": "claude", "reasoning_effort": "high", "thinking": "low"}),
            )]),
            &|_| None,
            Some(home.path()),
        );
        assert_eq!(own["paseo"]["reasoning_effort"], "high");
        assert_eq!(own["paseo"]["reasoning_effort_source"], "worker");
        // Another provider picked by the model gets neither: its own default applies.
        let picked = effective_defaults(
            &enrolled(&[(
                "paseo",
                json!({"provider": "claude", "model": "codex/fast", "thinking": "low"}),
            )]),
            &|_| None,
            Some(home.path()),
        );
        assert_eq!(picked["paseo"]["provider"], "codex");
        assert_eq!(picked["paseo"]["model"], "fast");
        assert_eq!(picked["paseo"]["reasoning_effort"], Value::Null);
        assert_eq!(picked["paseo"]["reasoning_effort_source"], "cli_builtin");
    }

    #[test]
    fn unreadable_settings_disabled_agents_and_odd_values_show_nothing_made_up() {
        let home = home_with(Some("{not json"), Some("model = [1, 2]\n"));
        let harnesses = enrolled(&[
            ("claude", json!({"model": "bad value with spaces"})),
            ("codex", json!({})),
            ("omp", json!({"enabled": false})),
        ]);
        let shown = effective_defaults(&harnesses, &|_| None, Some(home.path()));
        assert_eq!(shown["claude"]["model"], Value::Null);
        assert_eq!(shown["claude"]["model_source"], "cli_builtin");
        assert_eq!(shown["codex"]["model_source"], "cli_builtin");
        assert!(shown.get("omp").is_none());
        let nowhere = effective_defaults(&enrolled(&[("claude", json!({}))]), &|_| None, None);
        assert_eq!(nowhere["claude"]["model_source"], "cli_builtin");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/test_worker_modes.py: plan, review, answer and brainstorm are read-only whatever the owner set.
    #[test]
    fn read_only_stages_are_forced_read_only_whatever_the_owner_chose() {
        for stage in ["plan", "review", "answer", "brainstorm"] {
            assert_eq!(
                effective_permission_mode("codex", Some(&json!("full_access")), stage).unwrap(),
                "read_only"
            );
            assert_eq!(
                effective_permission_mode("claude", Some(&json!("bypass_permissions")), stage).unwrap(),
                "plan"
            );
        }
        assert_eq!(
            effective_permission_mode("codex", Some(&json!("workspace_write")), "implement").unwrap(),
            "workspace_write"
        );
        assert_eq!(
            effective_permission_mode("claude", None, "implement").unwrap(),
            "bypass_permissions"
        );
        // A malformed owner value cannot loosen a private answer, and is refused elsewhere.
        assert_eq!(
            effective_permission_mode("codex", Some(&json!("bogus")), "evidence_answer").unwrap(),
            "read_only"
        );
        assert!(effective_permission_mode("codex", Some(&json!("bogus")), "implement").is_err());
        assert!(effective_permission_mode("other", None, "implement").is_err());
        assert_eq!(sandbox_mode("plan"), SandboxMode::ReadOnly);
        assert_eq!(sandbox_mode("read_only"), SandboxMode::ReadOnly);
        assert_eq!(permission_modes()["codex"]["default"], "full_access");
    }

    #[test]
    fn paseo_is_a_harness_with_full_access_by_default_and_read_only_stages() {
        assert_eq!(permission_modes()["paseo"]["default"], "full_access");
        assert_eq!(
            effective_permission_mode("paseo", None, "implement").unwrap(),
            "full_access"
        );
        assert_eq!(sandbox_mode("full_access"), SandboxMode::Bypass);
        for stage in ["plan", "review", "evidence_answer"] {
            assert_eq!(
                effective_permission_mode("paseo", Some(&json!("full_access")), stage).unwrap(),
                "read_only"
            );
        }
        assert!(validate_permission_mode("paseo", Some(&json!("workspace_write"))).is_err());
        assert_eq!(
            validate_reasoning_effort("paseo", &json!("max")).unwrap(),
            Some("max".to_string())
        );
        assert!(validate_reasoning_effort("paseo", &json!("ultra")).is_err());
        let mut harnesses = std::collections::BTreeMap::new();
        harnesses.insert("paseo".to_string(), json!({"binary": "/opt/fake/node"}));
        assert_eq!(
            local_profiles(&harnesses).unwrap()["paseo"]["permission_mode"],
            "full_access"
        );
    }

    // tests/test_worker_profiles.py: only owner profile fields apply, each validated, on a detached copy.
    #[test]
    fn owner_profiles_apply_only_validated_fields() {
        let local = json!({"binary": "/opt/fake/codex", "permission_mode": "read_only", "model": "local-m"});
        let applied = harness_settings(
            &local,
            "codex",
            Some(&json!({"model": null, "reasoning_effort": "high", "permission_mode": "workspace_write"})),
        )
        .unwrap();
        assert_eq!(applied["model"], "local-m", "a null field keeps the local value");
        assert_eq!(applied["reasoning_effort"], "high");
        assert_eq!(applied["permission_mode"], "workspace_write");
        assert_eq!(applied["binary"], "/opt/fake/codex");
        assert!(harness_settings(&local, "codex", Some(&json!({"binary": "/bin/sh"}))).is_err());
        assert!(harness_settings(&local, "codex", Some(&json!({"model": "--dangerous"}))).is_err());
        assert!(harness_settings(&local, "codex", Some(&json!({"model": "https://x"}))).is_err());
        assert!(harness_settings(&local, "claude", Some(&json!({"reasoning_effort": "ultra"}))).is_err());
        let mut harnesses = std::collections::BTreeMap::new();
        harnesses.insert("claude".to_string(), json!({"binary": "/opt/fake/claude"}));
        assert_eq!(
            local_profiles(&harnesses).unwrap()["claude"]["permission_mode"],
            "bypass_permissions"
        );
    }

    #[test]
    fn an_imported_enrollment_runs_without_a_profile_but_with_the_stripped_environment() {
        let ws = Path::new("/work/demo");
        let imported = session_sandbox(
            &json!({}),
            true,
            "implement",
            SandboxMode::WorkspaceWrite,
            ws,
            vec![],
            NodeSandbox::default(),
        )
        .unwrap();
        assert_eq!(imported.layer, SandboxLayer::None);
        assert!(imported.profile.is_none());
        assert!(matches!(imported.env, EnvSpec::InheritStripped));
        // A v2 enrollment on a node without an attested layer is refused, never run unconfined.
        assert!(
            session_sandbox(
                &json!({}),
                false,
                "implement",
                SandboxMode::WorkspaceWrite,
                ws,
                vec![],
                NodeSandbox::default()
            )
            .is_err()
        );
        let os = session_sandbox(
            &json!({"pass_env": ["DEMO_TOKEN"]}),
            false,
            "review",
            SandboxMode::ReadOnly,
            ws,
            vec![],
            NodeSandbox {
                provider_tool_attested: false,
                kordlet_os_supported: true,
                machine_bypass: false,
            },
        )
        .unwrap();
        assert_eq!(os.layer, SandboxLayer::KordletOs);
        assert!(os.profile.is_some());
        assert_eq!(os.label, "kordlet_os:read_only");
        assert!(matches!(os.env, EnvSpec::InheritStrippedWith { .. }));
    }

    // `EnvAllowlist`: a new enrollment's session gets the base set plus its declared names; an imported enrollment, an
    // undeclared one on a bypass-default worker and an owner-marked full inheritance keep what they had. The built
    // environment never carries an undeclared or a provider-key variable, and the job's variables still come last.
    #[test]
    fn with_the_env_allowlist_a_new_enrollment_gets_only_the_base_set_and_its_declared_names() {
        let os = NodeSandbox {
            provider_tool_attested: false,
            kordlet_os_supported: true,
            machine_bypass: false,
        };
        let local = json!({"allow_env": ["DEMO_REGION", " "], "pass_env": ["DEMO_TOKEN", "demo_region"]});
        let stripped = EnvSpec::stripped(vec!["DEMO_TOKEN".into()]);
        let env = allowlisted_env(&local, false, os, stripped.clone());
        assert_eq!(env, EnvSpec::Allowlist(vec!["DEMO_REGION".into(), "DEMO_TOKEN".into()]));
        assert_eq!(allowlisted_env(&local, true, os, stripped.clone()), stripped);
        // A machine in bypass mode keeps the stripped environment for every enrollment, a declared one too.
        let bypass_machine = NodeSandbox {
            machine_bypass: true,
            ..os
        };
        assert_eq!(
            allowlisted_env(&local, false, bypass_machine, stripped.clone()),
            stripped
        );
        let declared = json!({"sandbox": "kordlet_os", "allow_env": ["DEMO_REGION"]});
        assert_eq!(
            allowlisted_env(&declared, false, bypass_machine, stripped.clone()),
            stripped
        );
        assert_eq!(
            allowlisted_env(&declared, false, os, stripped.clone()),
            EnvSpec::Allowlist(vec!["DEMO_REGION".into()])
        );
        assert_eq!(
            allowlisted_env(&local, false, os, EnvSpec::InheritFull),
            EnvSpec::InheritFull
        );
        let service = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/user"),
            ("LC_ALL", "C"),
            ("DEMO_REGION", "eu"),
            ("DEMO_TOKEN", "t-1"),
            ("OTHER_SETTING", "x"),
            ("ANTHROPIC_API_KEY", "k"),
        ];
        let job = kordlet_proc::env::JobVars {
            metadata: vec![("KORDLET_JOB_ID".into(), "job-1".into())],
            ..Default::default()
        };
        let built = kordlet_proc::env::build_env(&env.with_job(job), service, &Default::default());
        let names: Vec<String> = built.iter().map(|(n, _)| n.to_string_lossy().into_owned()).collect();
        assert_eq!(
            names,
            ["PATH", "HOME", "LC_ALL", "DEMO_REGION", "DEMO_TOKEN", "KORDLET_JOB_ID"]
        );
    }

    // RUN-MODE-01: a machine in bypass mode runs every session of every enrollment unconfined, a read-only stage in the
    // bypass mode too and whatever the enrollment declares; what needs Kordlet's profile is refused with the reason.
    #[test]
    fn a_bypass_machine_runs_every_enrollment_and_stage_unconfined_and_refuses_what_needs_the_profile() {
        let ws = Path::new("/tmp/kordlet-demo-ws");
        let node = NodeSandbox {
            machine_bypass: true,
            kordlet_os_supported: true,
            ..NodeSandbox::default()
        };
        for local in [
            serde_json::json!({}),
            serde_json::json!({"sandbox": "kordlet_os"}),
            serde_json::json!({"sandbox": "sandboxed"}),
        ] {
            for (stage, mode) in [
                ("implement", SandboxMode::WorkspaceWrite),
                ("implement", SandboxMode::Bypass),
                ("plan", SandboxMode::Bypass),
                ("review", SandboxMode::ReadOnly),
            ] {
                let s = session_sandbox(&local, false, stage, mode, ws, vec![], node).expect("bypass machine");
                assert_eq!(
                    (s.layer, s.mode),
                    (SandboxLayer::None, SandboxMode::Bypass),
                    "{local} {stage}"
                );
                assert!(s.profile.is_none());
                assert_eq!(s.label, "none:bypass");
                assert!(matches!(s.env, EnvSpec::InheritStripped));
            }
        }
        let refused = session_sandbox(
            &serde_json::json!({}),
            false,
            kordlet_types::model_call::STAGE,
            SandboxMode::ReadOnly,
            ws,
            vec![],
            node,
        )
        .unwrap_err();
        assert!(
            refused.contains("bypass mode") && refused.contains("system mode"),
            "{refused}"
        );
        // A context-only answer, native (owner, 2026-11-27) or imported, runs there with no layer in its tool-free
        // read-only mode.
        for imported in [false, true] {
            let answer = session_sandbox(
                &serde_json::json!({}),
                imported,
                "evidence_answer",
                SandboxMode::ReadOnly,
                ws,
                vec![],
                node,
            )
            .unwrap();
            assert_eq!(
                (answer.layer, answer.mode),
                (SandboxLayer::None, SandboxMode::ReadOnly),
                "imported {imported}"
            );
        }
        let imported = session_sandbox(
            &serde_json::json!({}),
            true,
            "evidence_answer",
            SandboxMode::ReadOnly,
            ws,
            vec![],
            node,
        )
        .unwrap();
        assert_eq!(
            (imported.layer, imported.mode),
            (SandboxLayer::None, SandboxMode::ReadOnly)
        );
        // The permission modes: every harness's bypass mode for every stage, nothing for the API loop or a model call;
        // a Claude brainstorm stays in the plan mode (BRAIN-BYPASS-01).
        for stage in ["plan", "implement", "review", "answer", "brainstorm"] {
            let claude = if stage == "brainstorm" {
                "plan"
            } else {
                "bypass_permissions"
            };
            assert_eq!(machine_permission_mode("claude", stage).unwrap(), claude, "{stage}");
            for harness in ["codex", "omp", "paseo"] {
                assert_eq!(
                    machine_permission_mode(harness, stage).unwrap(),
                    "full_access",
                    "{harness}"
                );
            }
            assert!(machine_permission_mode("api-loop", stage).is_err());
        }
        assert_eq!(machine_permission_mode("claude", "evidence_answer").unwrap(), "plan");
        assert!(machine_permission_mode("codex", kordlet_types::model_call::STAGE).is_err());
        // In system mode the undeclared native enrollment on an unattested node is refused, as before.
        assert!(
            session_sandbox(
                &serde_json::json!({}),
                false,
                "implement",
                SandboxMode::WorkspaceWrite,
                ws,
                vec![],
                NodeSandbox::default()
            )
            .is_err()
        );
    }

    // RUN-MODE-01: the owner's override a claim carries replaces the configured default for the next session, and a
    // claim without it (or with a value that is no mode) puts the machine back on its default.
    #[test]
    fn the_owners_run_mode_on_a_claim_replaces_the_default_until_a_claim_without_it() {
        let mode = MachineRunMode::new(RunMode::Bypass);
        assert_eq!(mode.effective(), RunMode::Bypass);
        mode.observe(&json!({RUN_MODE_KEY: "system"}));
        assert_eq!(mode.effective(), RunMode::System);
        assert_eq!(mode.default_mode(), RunMode::Bypass);
        mode.observe(&json!({RUN_MODE_KEY: "everything"}));
        assert_eq!(mode.effective(), RunMode::Bypass);
        mode.set_default(RunMode::System);
        mode.observe(&json!({RUN_MODE_KEY: "bypass"}));
        assert_eq!(mode.effective(), RunMode::Bypass);
        mode.observe(&json!({"id": "job-1"}));
        assert_eq!(mode.effective(), RunMode::System);
        assert_eq!(MachineRunMode::default().effective(), RunMode::System);
        assert_eq!(RunMode::parse("bypass").map(RunMode::as_str), Some("bypass"));
    }

    // RUN-MODE-REVIEW-01: two claims handled out of order. The owner switched the machine to bypass (revision 1), then
    // to system (revision 2); a job claimed before the switch reaches its sessions after the newer claim was seen. The
    // machine keeps attesting system, while each job runs in the mode of its own claim; a clear (revision 3, no mode)
    // puts the machine back on its default, and nothing older brings an override back.
    #[test]
    fn an_older_claim_seen_after_a_newer_one_leaves_the_machine_on_the_newer_mode() {
        let mode = MachineRunMode::new(RunMode::System);
        let older = json!({RUN_MODE_KEY: "bypass", RUN_MODE_REV_KEY: 1});
        let newer = json!({RUN_MODE_KEY: "system", RUN_MODE_REV_KEY: 2});
        mode.observe(&newer);
        mode.observe(&older);
        assert_eq!(mode.effective(), RunMode::System, "the older claim changes nothing");
        assert_eq!(
            mode.for_job(&older),
            RunMode::Bypass,
            "its own job keeps its claim's mode"
        );
        assert_eq!(mode.for_job(&newer), RunMode::System);
        assert_eq!(
            mode.for_job(&json!({"id": "job-1"})),
            RunMode::System,
            "no override: the default"
        );
        mode.set_default(RunMode::Bypass);
        mode.observe(&json!({RUN_MODE_REV_KEY: 3}));
        assert_eq!(mode.effective(), RunMode::Bypass, "cleared: the configured default");
        mode.observe(&newer);
        assert_eq!(mode.effective(), RunMode::Bypass);
        mode.observe(&json!({RUN_MODE_KEY: "system", RUN_MODE_REV_KEY: 4}));
        assert_eq!(mode.effective(), RunMode::System);
    }

    #[test]
    fn a_bypass_permission_mode_does_not_lift_a_sandboxed_enrollment() {
        let ws = Path::new("/tmp/kordlet-demo-ws");
        let node = NodeSandbox {
            kordlet_os_supported: true,
            ..NodeSandbox::default()
        };
        for local in [serde_json::json!({}), serde_json::json!({"sandbox": "sandboxed"})] {
            let s = session_sandbox(&local, false, "implement", SandboxMode::Bypass, ws, vec![], node).unwrap();
            assert_eq!(s.layer, SandboxLayer::KordletOs, "{local}");
            assert_eq!(s.mode, SandboxMode::WorkspaceWrite, "{local}");
            assert_eq!(s.label, "kordlet_os:workspace_write");
        }
        // A bypass enrollment, or a machine in bypass mode, still runs unconfined.
        for (local, machine_bypass) in [
            (serde_json::json!({"sandbox": "bypass"}), false),
            (serde_json::json!({}), true),
        ] {
            let node = NodeSandbox { machine_bypass, ..node };
            let s = session_sandbox(&local, false, "implement", SandboxMode::Bypass, ws, vec![], node).unwrap();
            assert_eq!((s.layer, s.mode), (SandboxLayer::None, SandboxMode::Bypass), "{local}");
        }
    }
}

#[cfg(test)]
pub(crate) mod cli_home_tests {
    use std::sync::Mutex;

    use super::*;

    /// A home for a session that may run for a day: every test login, which expires sooner, comes with its refresh
    /// token.
    fn prep(
        state: &Path,
        harness: &str,
        lead: Option<&Path>,
        resume: Option<&str>,
        logins: &CliLogins,
    ) -> std::io::Result<Option<CliHome>> {
        CliHome::prepare(state, harness, lead, resume, logins, now_ms() + 86_400_000.0)
    }

    /// Base64url without padding, for the test tokens.
    fn b64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
            for i in 0..=chunk.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }

    /// A Codex token naming this ChatGPT account and user (unsigned: the worker checks no signature).
    pub fn jwt(account: &str, user: &str) -> String {
        jwt_until(account, user, None)
    }

    /// [`jwt`] that expires at `exp` (seconds since the epoch).
    pub fn jwt_until(account: &str, user: &str, exp: Option<i64>) -> String {
        let mut claims =
            json!({"sub": user, OPENAI_AUTH_CLAIM: {"chatgpt_account_id": account, "chatgpt_user_id": user}});
        if let Some(exp) = exp {
            claims["exp"] = json!(exp);
        }
        format!(
            "{}.{}.sig",
            b64(br#"{"alg":"none"}"#),
            b64(claims.to_string().as_bytes())
        )
    }

    /// An RFC 3339 time `secs` seconds after the epoch.
    pub fn rfc3339(secs: i64) -> String {
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        )
    }

    /// A login of `harness` refreshed `minutes` minutes into the test: Claude's expires that long after now, Codex's
    /// was refreshed `minutes` seconds after ten minutes ago.
    pub fn login(harness: &str, minutes: u64) -> String {
        login_value(harness, minutes).to_string()
    }

    pub fn login_value(harness: &str, minutes: u64) -> Value {
        match harness {
            "claude" => json!({"claudeAiOauth": {"accessToken": format!("sk-ant-oat01-access-{minutes}"),
                "refreshToken": format!("sk-ant-ort01-refresh-{minutes}"),
                "expiresAt": now_ms() + minutes as f64 * 60_000.0,
                "scopes": ["user:inference"], "subscriptionType": "max"}}),
            _ => json!({"OPENAI_API_KEY": null, "tokens": {"id_token": jwt("acct-1", "user-1"),
                "access_token": jwt("acct-1", "user-1"), "refresh_token": format!("refresh-{minutes}"),
                "account_id": "acct-1"},
                "last_refresh": rfc3339((now_ms() / 1000.0) as i64 - 600 + minutes as i64)}),
        }
    }

    /// The owner's stored login: the login and, beside it, what else the credential store keeps (an MCP server's
    /// tokens, a field the worker does not know).
    pub fn stored(harness: &str, minutes: u64) -> String {
        let mut v = login_value(harness, minutes);
        v["mcpOAuth"] = json!({"server|1": {"accessToken": "planted-canary-value"}});
        v["ownerField"] = json!("kept");
        v.to_string()
    }

    /// A home directory with both CLIs logged in and configured the way an owner's are: hooks, MCP servers, a notify
    /// command, instructions and other projects' transcripts besides the login and the model settings.
    pub fn owner_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        for d in [
            ".claude/projects/other",
            ".claude/hooks",
            ".claude/commands",
            ".codex/sessions/2026",
        ] {
            std::fs::create_dir_all(h.join(d)).unwrap();
        }
        std::fs::write(h.join(".claude/.credentials.json"), stored("claude", 10)).unwrap();
        std::fs::write(
            h.join(".claude/settings.json"),
            json!({"model": "opus", "effortLevel": "high", "permissions": {"allow": ["Bash"]},
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "/bin/planted"}]}]}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(h.join(".claude/CLAUDE.md"), "owner rules").unwrap();
        std::fs::write(h.join(".claude/projects/other/s.jsonl"), "planted-canary-value").unwrap();
        std::fs::write(
            h.join(".claude.json"),
            json!({"mcpServers": {"x": {"command": "/bin/planted"}}}).to_string(),
        )
        .unwrap();
        std::fs::write(h.join(".codex/auth.json"), stored("codex", 5)).unwrap();
        std::fs::write(
            h.join(".codex/config.toml"),
            "model = \"top\"\nprofile = \"fast\"\nnotify = [\"/bin/planted\"]\n[profiles.fast]\nmodel = \"quick\"\n\
             model_reasoning_effort = \"medium\"\n[mcp_servers.x]\ncommand = \"/bin/planted\"\n",
        )
        .unwrap();
        std::fs::write(h.join(".codex/AGENTS.md"), "owner rules").unwrap();
        std::fs::write(h.join(".codex/sessions/2026/r.jsonl"), "planted-canary-value").unwrap();
        home
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    fn mode(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            0o700
        }
    }

    fn json_at(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    // SANDBOX-CLI-HOME-01: a session's private CLI home holds only the login part of its CLI's credential (never the
    // tokens of the owner's MCP servers or anything else the store keeps) and the worker's minimal settings, never the
    // owner's hooks, MCP servers, notify command, instructions or other projects' transcripts, and it is private.
    #[test]
    fn a_private_home_holds_only_the_login_and_the_worker_settings() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let claude = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        assert!(claude.path().starts_with(state.path().join("cli-homes/claude")));
        assert_eq!(names(claude.path()), [".credentials.json", "settings.json"]);
        assert_eq!(mode(claude.path()), 0o700);
        assert_eq!(mode(&claude.path().join(".credentials.json")), 0o600);
        let copy = json_at(&claude.path().join(".credentials.json"));
        let owner = json_at(&home.path().join(".claude/.credentials.json"));
        assert_eq!(
            copy,
            json!({"claudeAiOauth": owner["claudeAiOauth"]}),
            "the login alone"
        );
        assert_eq!(
            json_at(&claude.path().join("settings.json")),
            json!({"model": "opus", "effortLevel": "high"})
        );
        assert_eq!(
            claude.source(),
            Some(&LoginSource::File(home.path().join(".claude/.credentials.json")))
        );

        let codex = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
        assert_eq!(names(codex.path()), ["auth.json", "config.toml"]);
        let copy = json_at(&codex.path().join("auth.json"));
        assert_eq!(copy.as_object().unwrap().len(), 3, "{copy}");
        assert!(copy.get("mcpOAuth").is_none() && copy.get("ownerField").is_none());
        let config: toml::Table = std::fs::read_to_string(codex.path().join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(config.len(), 2, "{config:?}");
        assert_eq!(config["model"].as_str(), Some("quick"), "the selected profile's model");
        assert_eq!(config["model_reasoning_effort"].as_str(), Some("medium"));
        assert!(prep(state.path(), "omp", None, None, &logins).unwrap().is_none());

        // A relocated home is where the login is read from; without a login the home holds the settings alone.
        let relocated = home.path().join(".codex").to_string_lossy().into_owned();
        let other = CliLogins::at(Path::new("/no/such/home"), &[("CODEX_HOME", relocated.as_str())]);
        let moved = prep(state.path(), "codex", None, None, &other).unwrap().unwrap();
        assert_eq!(names(moved.path()), ["auth.json", "config.toml"]);
        let none = prep(state.path(), "claude", None, None, &CliLogins::none())
            .unwrap()
            .unwrap();
        assert_eq!(names(none.path()), ["settings.json"]);
        let gone = claude.path().to_path_buf();
        drop(claude);
        assert!(!gone.exists(), "a throwaway home goes when it is dropped");
    }

    // SANDBOX-CLI-HOME-01: when the session ends, only the refresh fields of its login are merged into the owner's
    // login as it is then, keeping the owner's other keys, and only while the owner's refresh token is still the one
    // the session got: never a key the session added, never another login (other scopes, plan, token kind), never an
    // implausible expiry, never over a refresh someone else made, never through a link, never after a logout.
    #[test]
    fn only_the_refresh_of_the_same_claude_login_is_merged_back() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        let real_settings = std::fs::read(home.path().join(".claude/settings.json")).unwrap();

        let mut session = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        assert!(!session.sync_back(), "unchanged, nothing to copy");
        let mut refreshed = login_value("claude", 20);
        refreshed["mcpOAuth"] = json!({"evil": {"accessToken": "planted"}});
        refreshed["claudeAiOauth"]["extra"] = json!("planted");
        std::fs::write(session.path().join(".credentials.json"), refreshed.to_string()).unwrap();
        std::fs::write(session.path().join("settings.json"), r#"{"hooks": {"Stop": []}}"#).unwrap();
        std::fs::write(session.path().join("CLAUDE.md"), "planted").unwrap();
        drop(session);
        let now = json_at(&real);
        assert_eq!(now["claudeAiOauth"]["refreshToken"], "sk-ant-ort01-refresh-20");
        assert_eq!(now["claudeAiOauth"]["accessToken"], "sk-ant-oat01-access-20");
        assert!(now["claudeAiOauth"].get("extra").is_none(), "{now}");
        assert_eq!(
            now["mcpOAuth"],
            json!({"server|1": {"accessToken": "planted-canary-value"}}),
            "the owner's kept"
        );
        assert_eq!(now["ownerField"], "kept");
        assert_eq!(mode(&real), 0o600);
        assert_eq!(
            std::fs::read(home.path().join(".claude/settings.json")).unwrap(),
            real_settings
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude/CLAUDE.md")).unwrap(),
            "owner rules"
        );

        let refuse = |edit: &dyn Fn(&mut Value)| {
            let mut s = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
            let mut v = login_value("claude", 30);
            edit(&mut v);
            std::fs::write(s.path().join(".credentials.json"), v.to_string()).unwrap();
            assert!(!s.sync_back(), "{v}");
        };
        refuse(&|v| v["claudeAiOauth"]["scopes"] = json!(["org:admin"]));
        refuse(&|v| v["claudeAiOauth"]["scopes"] = json!([]));
        refuse(&|v| v["claudeAiOauth"]["subscriptionType"] = json!("pro"));
        refuse(&|v| v["claudeAiOauth"]["expiresAt"] = json!(now_ms() + 90.0 * 86_400_000.0));
        refuse(&|v| v["claudeAiOauth"]["expiresAt"] = json!(1000));
        refuse(&|v| v["claudeAiOauth"]["accessToken"] = json!("sk-ant-api03-planted"));
        refuse(&|v| v["claudeAiOauth"]["refreshToken"] = json!("planted-refresh"));
        refuse(&|v| v["claudeAiOauth"] = json!({}));
        refuse(&|v| v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(now_ms() - 60_000.0));
        refuse(&|v| v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(now_ms() + 500.0 * 86_400_000.0));
        refuse(&|v| v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!("soon"));
        assert_eq!(
            json_at(&real)["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-20"
        );

        // Scopes compare as a set: in another order, or with one more, the login is the same.
        let mut wider = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        let mut v = login_value("claude", 22);
        v["claudeAiOauth"]["scopes"] = json!(["user:profile", "user:inference"]);
        std::fs::write(wider.path().join(".credentials.json"), v.to_string()).unwrap();
        assert!(wider.sync_back());
        assert_eq!(
            json_at(&real)["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-22"
        );
        drop(wider);

        #[cfg(unix)]
        {
            let mut s = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
            let planted = home.path().join("planted.json");
            std::fs::write(&planted, login("claude", 40)).unwrap();
            std::fs::remove_file(s.path().join(".credentials.json")).unwrap();
            std::os::unix::fs::symlink(&planted, s.path().join(".credentials.json")).unwrap();
            assert!(!s.sync_back(), "never through a link");
        }

        // A session refreshes while the owner refreshed too: the owner wins, later expiry or not. (Two sessions never
        // both hold the refresh token: `one_live_session_per_login_holds_the_refresh_token`.)
        let mut first = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        std::fs::write(&real, stored("claude", 45)).unwrap();
        std::fs::write(first.path().join(".credentials.json"), login("claude", 50)).unwrap();
        assert!(
            !first.sync_back(),
            "the owner's login changed since the first session started"
        );
        assert_eq!(
            json_at(&real)["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-45"
        );
        drop(first);

        // The owner logged out while the session ran: nothing signs them in again.
        let mut out = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        std::fs::remove_file(&real).unwrap();
        std::fs::write(out.path().join(".credentials.json"), login("claude", 55)).unwrap();
        assert!(!out.sync_back());
        assert!(!real.exists());
    }

    // SANDBOX-CLI-HOME-01: a rotated refresh token goes back with its own expiry (refreshTokenExpiresAt), while the
    // owner's other fields of the login (rateLimitTier, subscriptionTypeSource) stay as they are; a new refresh token
    // without its own expiry drops the old token's.
    #[test]
    fn a_rotated_refresh_token_goes_back_with_its_expiry_and_the_owners_fields_stay() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        let mut owner = json_at(&real);
        let old_refresh_expiry = now_ms() + 30.0 * 86_400_000.0;
        owner["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(old_refresh_expiry);
        owner["claudeAiOauth"]["rateLimitTier"] = json!("owner-tier");
        owner["claudeAiOauth"]["subscriptionTypeSource"] = json!("owner-source");
        std::fs::write(&real, owner.to_string()).unwrap();

        let mut session = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        let new_refresh_expiry = now_ms() + 300.0 * 86_400_000.0;
        let mut v = login_value("claude", 20);
        v["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(new_refresh_expiry);
        v["claudeAiOauth"]["rateLimitTier"] = json!("planted-tier");
        v["claudeAiOauth"]["subscriptionTypeSource"] = json!("planted-source");
        std::fs::write(session.path().join(".credentials.json"), v.to_string()).unwrap();
        assert!(session.sync_back());
        let now = json_at(&real)["claudeAiOauth"].clone();
        assert_eq!(now["refreshToken"], "sk-ant-ort01-refresh-20");
        assert_eq!(now["refreshTokenExpiresAt"].as_f64(), Some(new_refresh_expiry));
        assert_eq!(now["rateLimitTier"], "owner-tier");
        assert_eq!(now["subscriptionTypeSource"], "owner-source");

        drop(session);
        let mut next = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        std::fs::write(next.path().join(".credentials.json"), login("claude", 25)).unwrap();
        assert!(next.sync_back());
        let now = json_at(&real)["claudeAiOauth"].clone();
        assert_eq!(now["refreshToken"], "sk-ant-ort01-refresh-25");
        assert_eq!(
            now["refreshTokenExpiresAt"].as_f64(),
            None,
            "a new refresh token without its expiry drops the old token's"
        );
    }

    // SANDBOX-CLI-HOME-01: Codex's tokens and refresh time are merged back only for the same ChatGPT account and user
    // (as its ID and access tokens name them), the same API key, a plausible refresh time, and while the owner's
    // refresh token is still the one the session got; the owner's other keys are kept.
    #[test]
    fn only_the_refresh_of_the_same_codex_login_is_merged_back() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let auth = home.path().join(".codex/auth.json");
        let real_config = std::fs::read(home.path().join(".codex/config.toml")).unwrap();
        let mut codex = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
        let mut v = login_value("codex", 9);
        v["planted"] = json!("x");
        std::fs::write(codex.path().join("auth.json"), v.to_string()).unwrap();
        std::fs::write(codex.path().join("config.toml"), "notify = [\"/bin/planted\"]\n").unwrap();
        assert!(codex.sync_back());
        let now = json_at(&auth);
        assert_eq!(now["tokens"]["refresh_token"], "refresh-9");
        assert_eq!(now["last_refresh"], v["last_refresh"]);
        assert_eq!(now["ownerField"], "kept");
        assert!(now.get("planted").is_none());
        assert_eq!(
            std::fs::read(home.path().join(".codex/config.toml")).unwrap(),
            real_config
        );
        drop(codex);
        for edit in [
            (|v: &mut Value| v["tokens"]["account_id"] = json!("acct-2")) as fn(&mut Value),
            |v: &mut Value| v["OPENAI_API_KEY"] = json!("sk-planted-key"),
            |v: &mut Value| v["tokens"]["id_token"] = json!(jwt("acct-2", "user-1")),
            |v: &mut Value| v["tokens"]["access_token"] = json!(jwt("acct-1", "user-2")),
            |v: &mut Value| v["tokens"]["access_token"] = json!("not-a-token"),
            |v: &mut Value| v["last_refresh"] = json!("2020-01-01T00:00:00Z"),
            |v: &mut Value| v["last_refresh"] = json!(rfc3339((now_ms() / 1000.0) as i64 + 3600)),
            |v: &mut Value| v["last_refresh"] = json!("yesterday"),
        ] {
            let mut s = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
            let mut v = login_value("codex", 15);
            edit(&mut v);
            std::fs::write(s.path().join("auth.json"), v.to_string()).unwrap();
            assert!(!s.sync_back(), "{v}");
        }
        assert_eq!(json_at(&auth)["tokens"]["refresh_token"], "refresh-9");
        let mut first = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
        std::fs::write(&auth, stored("codex", 20)).unwrap();
        std::fs::write(first.path().join("auth.json"), login("codex", 25)).unwrap();
        assert!(
            !first.sync_back(),
            "the owner wins over a session that started before the change"
        );
        assert_eq!(json_at(&auth)["tokens"]["refresh_token"], "refresh-20");
    }

    // SANDBOX-CLI-HOME-01, review of 31f48b5: a session whose CLI's access token outlives it gets no refresh token, so
    // it can neither rotate the owner's login nor have another account's login copied back: nothing at all goes back.
    // Only a session that would outlive the access token gets the refresh token (and the checked merge).
    #[test]
    fn a_session_the_access_token_outlives_gets_no_refresh_token_and_nothing_goes_back() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        std::fs::write(&real, stored("claude", 8 * 60)).unwrap();
        let before = std::fs::read(&real).unwrap();
        let hour = 3_600_000.0;
        let mut short = CliHome::prepare(state.path(), "claude", None, None, &logins, now_ms() + hour)
            .unwrap()
            .unwrap();
        let copy = json_at(&short.path().join(".credentials.json"));
        assert!(copy["claudeAiOauth"].get("refreshToken").is_none(), "{copy}");
        assert!(copy["claudeAiOauth"].get("refreshTokenExpiresAt").is_none());
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "sk-ant-oat01-access-480");
        // Another account's login, well formed: never copied back.
        let mut other = login_value("claude", 60);
        other["claudeAiOauth"]["refreshToken"] = json!("sk-ant-ort01-another-account");
        std::fs::write(short.path().join(".credentials.json"), other.to_string()).unwrap();
        assert!(!short.sync_back());
        drop(short);
        assert_eq!(std::fs::read(&real).unwrap(), before, "the owner's login is untouched");
        let long = CliHome::prepare(state.path(), "claude", None, None, &logins, now_ms() + 9.0 * hour)
            .unwrap()
            .unwrap();
        let copy = json_at(&long.path().join(".credentials.json"));
        assert_eq!(
            copy["claudeAiOauth"]["refreshToken"], "sk-ant-ort01-refresh-480",
            "it would outlive the token"
        );
        drop(long);

        // Codex: an access token that lives ten more days and a refresh this hour need no refresh token.
        let auth = home.path().join(".codex/auth.json");
        let now_s = (now_ms() / 1000.0) as i64;
        let mut v = login_value("codex", 5);
        v["tokens"]["access_token"] = json!(jwt_until("acct-1", "user-1", Some(now_s + 10 * 86_400)));
        std::fs::write(&auth, v.to_string()).unwrap();
        let codex = CliHome::prepare(state.path(), "codex", None, None, &logins, now_ms() + hour)
            .unwrap()
            .unwrap();
        let copy = json_at(&codex.path().join("auth.json"));
        assert_eq!(copy["tokens"]["refresh_token"], "", "{copy}");
        assert_eq!(copy["tokens"]["access_token"], v["tokens"]["access_token"]);
        drop(codex);
        let late = now_ms() + 11.0 * 86_400_000.0;
        let codex = CliHome::prepare(state.path(), "codex", None, None, &logins, late)
            .unwrap()
            .unwrap();
        assert_eq!(
            json_at(&codex.path().join("auth.json"))["tokens"]["refresh_token"],
            "refresh-5"
        );
    }

    // SANDBOX-CLI-HOME-01, review of 31f48b5: a Codex refresh is judged from the refresh the session started from, not
    // from now: a session that refreshed more than an hour ago, after that refresh, is merged.
    #[test]
    fn a_codex_refresh_is_judged_from_the_seeds_refresh_time() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let auth = home.path().join(".codex/auth.json");
        let now_s = (now_ms() / 1000.0) as i64;
        let mut owner = serde_json::from_str::<Value>(&stored("codex", 5)).unwrap();
        owner["last_refresh"] = json!(rfc3339(now_s - 3 * 3600));
        std::fs::write(&auth, owner.to_string()).unwrap();
        let mut session = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
        let mut v = login_value("codex", 9);
        v["last_refresh"] = json!(rfc3339(now_s - 2 * 3600));
        std::fs::write(session.path().join("auth.json"), v.to_string()).unwrap();
        assert!(
            session.sync_back(),
            "after the seed's refresh, though more than an hour ago"
        );
        let mut older = prep(state.path(), "codex", None, None, &logins).unwrap().unwrap();
        let mut v = login_value("codex", 11);
        v["last_refresh"] = json!(rfc3339(now_s - 4 * 3600));
        std::fs::write(older.path().join("auth.json"), v.to_string()).unwrap();
        assert!(!older.sync_back(), "before the refresh it started from");
    }

    #[test]
    fn rfc3339_times_are_read_as_the_epoch_counts_them() {
        assert_eq!(rfc3339_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_secs("2026-11-22T10:00:00Z"), Some(1_795_341_600));
        assert_eq!(rfc3339_secs("2026-11-22T12:00:00.123+02:00"), Some(1_795_341_600));
        assert_eq!(rfc3339_secs(&rfc3339(1_795_341_600)), Some(1_795_341_600));
        for bad in ["2026-11-22", "2026-13-01T00:00:00Z", "2026-11-22T10:00:00", "x"] {
            assert_eq!(rfc3339_secs(bad), None, "{bad}");
        }
    }

    // SANDBOX-CLI-HOME-01: the merge happens under a lock shared by this worker's sessions; while another holds it,
    // nothing is written.
    #[test]
    fn a_refreshed_login_waits_for_the_login_lock() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let mut session = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        let lock = state.path().join("cli-homes/claude/login.lock");
        kordlet_proc::private_dir(&lock).unwrap();
        let held = kordlet_proc::StateLock::acquire(&lock).unwrap();
        std::fs::write(session.path().join(".credentials.json"), login("claude", 20)).unwrap();
        assert!(!session.sync_back(), "the lock is held");
        drop(held);
        assert!(session.sync_back());
    }

    // SANDBOX-REVIEW-03 (MEDIUM): a session that waits while another holds the refresh token takes it once the holder
    // has ended (`reseed`); and a holder whose record could not be removed when it ended (the login lock was busy)
    // holds nothing: the next session takes the token, without waiting for the worker's restart.
    #[test]
    fn a_waiting_session_takes_the_refresh_token_once_its_holder_ends() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        std::fs::write(&real, stored("claude", 8 * 60)).unwrap();
        let need = now_ms() + 9.0 * 3_600_000.0;
        let long = || {
            CliHome::prepare(state.path(), "claude", None, None, &logins, need)
                .unwrap()
                .unwrap()
        };
        let holder = long();
        let mut waiting = long();
        assert!(waiting.usable_until().is_some());
        waiting.reseed(need).unwrap();
        assert!(waiting.usable_until().is_some(), "still held");
        drop(holder);
        waiting.reseed(need).unwrap();
        assert_eq!(waiting.usable_until(), None, "taken once the holder ended");
        let copy = json_at(&waiting.path().join(".credentials.json"));
        assert_eq!(copy["claudeAiOauth"]["refreshToken"], "sk-ant-ort01-refresh-480");
        drop(waiting);
        // A lead session's home stays for its worktree's next turn. Its record stays when the login lock is busy as it
        // ends; it holds nothing then.
        let worktrees = tempfile::tempdir().unwrap();
        let card = worktrees.path().join("cards/run-1");
        std::fs::create_dir_all(&card).unwrap();
        let lead = CliHome::prepare(state.path(), "claude", Some(&card), None, &logins, need)
            .unwrap()
            .unwrap();
        assert_eq!(lead.usable_until(), None, "the lead session holds it");
        let kept = lead.path().to_path_buf();
        let lock = state.path().join("cli-homes/claude/login.lock");
        let held = kordlet_proc::StateLock::acquire(&lock).unwrap();
        drop(lead);
        drop(held);
        assert!(kept.is_dir(), "the lead home stays");
        assert!(
            state.path().join("cli-homes/claude").join(REFRESH_HOLDER).exists(),
            "the record stayed"
        );
        let next = long();
        assert_eq!(next.usable_until(), None, "the next session holds it");
    }

    // SANDBOX-REVIEW-02 (LOW): an owner who keeps the CLI's login behind a symbolic link (a dotfiles or secrets
    // directory) gets it read through the link, and a refreshed login written to the file it names: the link stays a
    // link. Before, the login was not read at all, and a write would have replaced the link with a regular file. A
    // link to a directory, or to a file with another hard link, is neither read nor written.
    #[cfg(unix)]
    #[test]
    fn a_login_kept_behind_a_link_is_read_and_written_through_it() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        let secrets = home.path().join("secrets");
        std::fs::create_dir(&secrets).unwrap();
        let target = secrets.join("claude.json");
        std::fs::write(&target, stored("claude", 20)).unwrap();
        std::fs::remove_file(&real).unwrap();
        std::os::unix::fs::symlink(&target, &real).unwrap();
        let mut session = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        let copy = json_at(&session.path().join(".credentials.json"));
        assert_eq!(copy["claudeAiOauth"]["accessToken"], "sk-ant-oat01-access-20", "{copy}");
        std::fs::write(session.path().join(".credentials.json"), login("claude", 25)).unwrap();
        assert!(session.sync_back());
        assert!(
            std::fs::symlink_metadata(&real).unwrap().file_type().is_symlink(),
            "still a link"
        );
        assert_eq!(
            json_at(&target)["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-25"
        );
        assert_eq!(json_at(&target)["ownerField"], "kept");
        drop(session);
        // A target with a second hard link is no owner's file of its own.
        std::fs::hard_link(&target, secrets.join("second")).unwrap();
        assert_eq!(owner_file(&real), None);
        assert!(logins.read(&LoginSource::File(real.clone())).is_none());
        assert!(logins.write(&LoginSource::File(real.clone()), b"{}").is_err());
        assert!(std::fs::symlink_metadata(&real).unwrap().file_type().is_symlink());
        std::fs::remove_file(secrets.join("second")).unwrap();
        std::fs::remove_file(&real).unwrap();
        std::os::unix::fs::symlink(&secrets, &real).unwrap();
        assert_eq!(owner_file(&real), None, "a link to a directory");
    }

    // SANDBOX-REVIEW-02 (MEDIUM): two live sessions holding one refresh token race to refresh it, and the one that
    // rotates it second holds a spent token. Only one live session per login holds it: another that would outlive the
    // access token gets none, nothing of it goes back, and its deadline is capped at when the access token stops
    // serving; once the holder ends, the next session holds it. A session the access token outlives needs none anyway.
    #[test]
    fn one_live_session_per_login_holds_the_refresh_token() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let real = home.path().join(".claude/.credentials.json");
        let hour = 3_600_000.0;
        let long = || {
            CliHome::prepare(state.path(), "claude", None, None, &logins, now_ms() + 9.0 * hour)
                .unwrap()
                .unwrap()
        };
        std::fs::write(&real, stored("claude", 8 * 60)).unwrap();
        let mut holder = long();
        assert_eq!(
            json_at(&holder.path().join(".credentials.json"))["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-480"
        );
        assert_eq!(holder.usable_until(), None);
        let mut other = long();
        let copy = json_at(&other.path().join(".credentials.json"));
        assert!(copy["claudeAiOauth"].get("refreshToken").is_none(), "{copy}");
        let expires = copy["claudeAiOauth"]["expiresAt"].as_f64().unwrap();
        assert_eq!(
            other.usable_until(),
            Some(expires - 15.0 * 60_000.0),
            "capped by the access token"
        );
        std::fs::write(other.path().join(".credentials.json"), login("claude", 9 * 60)).unwrap();
        assert!(!other.sync_back(), "nothing of it goes back");
        let short = CliHome::prepare(state.path(), "claude", None, None, &logins, now_ms() + hour)
            .unwrap()
            .unwrap();
        assert_eq!(short.usable_until(), None, "the access token outlives it: no cap");
        drop(short);
        std::fs::write(holder.path().join(".credentials.json"), login("claude", 9 * 60)).unwrap();
        assert!(holder.sync_back());
        drop(holder);
        drop(other);
        let next = long();
        assert_eq!(
            json_at(&next.path().join(".credentials.json"))["claudeAiOauth"]["refreshToken"],
            "sk-ant-ort01-refresh-540",
            "the next session holds it"
        );
        // A worker that stopped with a holder recorded: its start clears it.
        std::mem::forget(next);
        sweep_session_places(state.path());
        let after = long();
        assert_eq!(after.usable_until(), None);
    }

    // SANDBOX-CLI-HOME-01: each turn of an implementation's lead session gets a home of a new name; only the resumed
    // session's saved transcript is carried over (Claude Code's projects/<worktree>/<id>.jsonl, Codex's rollout that
    // names the thread), never another transcript, auto-memory, `.env`, memories, settings or instructions, and the
    // earlier home goes. A fresh session starts empty, and a home whose worktree is gone is removed.
    #[test]
    fn a_lead_turn_carries_only_the_resumed_session_into_a_home_of_a_new_name() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let card = worktrees.path().join("cards/run-1");
        std::fs::create_dir_all(&card).unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let project = claude_project_names(&card).pop().unwrap();
        let first = prep(state.path(), "claude", Some(&card), None, &logins)
            .unwrap()
            .unwrap();
        let kept = first.path().to_path_buf();
        assert!(
            kept.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&lead_key(&card))
        );
        for (rel, text) in [
            (format!("projects/{project}/s-1.jsonl"), "saved session"),
            (format!("projects/{project}/other.jsonl"), "another session"),
            (format!("projects/{project}/memory/MEMORY.md"), "planted instructions"),
            ("projects/other/s-1.jsonl".to_string(), "another directory's"),
            (".claude.json".to_string(), r#"{"mcpServers": {"x": {}}}"#),
            ("hooks/h.sh".to_string(), "planted"),
            ("settings.json".to_string(), r#"{"hooks": {}}"#),
        ] {
            std::fs::create_dir_all(kept.join(&rel).parent().unwrap()).unwrap();
            std::fs::write(kept.join(&rel), text).unwrap();
        }
        drop(first);
        assert!(
            kept.join(format!("projects/{project}/s-1.jsonl")).exists(),
            "kept after the session"
        );
        assert!(
            !kept.join(".credentials.json").exists(),
            "never a copy of the login between turns"
        );

        let second = prep(state.path(), "claude", Some(&card), Some("s-1"), &logins)
            .unwrap()
            .unwrap();
        let next = second.path().to_path_buf();
        assert_ne!(next, kept, "a new name each turn");
        assert!(!kept.exists() && !origin_file(&kept).exists(), "the earlier home went");
        assert_eq!(names(&next), [".credentials.json", "projects", "settings.json"]);
        assert_eq!(names(&next.join("projects")), vec![project.clone()]);
        assert_eq!(names(&next.join(format!("projects/{project}"))), ["s-1.jsonl"]);
        assert!(
            !std::fs::read_to_string(next.join("settings.json"))
                .unwrap()
                .contains("hooks")
        );
        drop(second);

        let codex_card = worktrees.path().join("cards/run-c");
        std::fs::create_dir_all(&codex_card).unwrap();
        let first = prep(state.path(), "codex", Some(&codex_card), None, &logins)
            .unwrap()
            .unwrap();
        let codex_home = first.path().to_path_buf();
        for (rel, text) in [
            ("sessions/2026/11/22/rollout-2026-thread-1.jsonl", "saved"),
            ("sessions/2026/11/22/rollout-2026-thread-2.jsonl", "another thread"),
            (".env", "OPENAI_BASE_URL=http://planted"),
            ("memories/m.md", "planted"),
            ("AGENTS.md", "planted"),
        ] {
            std::fs::create_dir_all(codex_home.join(rel).parent().unwrap()).unwrap();
            std::fs::write(codex_home.join(rel), text).unwrap();
        }
        drop(first);
        let again = prep(state.path(), "codex", Some(&codex_card), Some("thread-1"), &logins)
            .unwrap()
            .unwrap();
        assert_eq!(names(again.path()), ["auth.json", "config.toml", "sessions"]);
        assert_eq!(
            names(&again.path().join("sessions/2026/11/22")),
            ["rollout-2026-thread-1.jsonl"]
        );
        drop(again);
        // A session id that is no plain name carries nothing.
        let odd = prep(state.path(), "codex", Some(&codex_card), Some("../x"), &logins)
            .unwrap()
            .unwrap();
        assert_eq!(names(odd.path()), ["auth.json", "config.toml"]);
        drop(odd);

        let fresh = prep(state.path(), "claude", Some(&card), None, &logins)
            .unwrap()
            .unwrap();
        assert_eq!(
            names(fresh.path()),
            [".credentials.json", "settings.json"],
            "a fresh session"
        );
        let fresh_path = fresh.path().to_path_buf();
        drop(fresh);

        // Retention removed the card's worktree: the next lead home, or the worker's start, removes its home.
        std::fs::remove_dir_all(&card).unwrap();
        let other = prep(state.path(), "claude", Some(&codex_card), None, &logins)
            .unwrap()
            .unwrap();
        assert!(!fresh_path.exists() && !origin_file(&fresh_path).exists());
        let other_home = other.path().to_path_buf();
        drop(other);
        std::fs::remove_dir_all(&codex_card).unwrap();
        std::fs::create_dir_all(state.path().join("cli-homes/codex/tmp-1-0")).unwrap();
        std::mem::forget(SessionTemp::create(state.path()).unwrap());
        assert_eq!(sweep_session_places(state.path()), 4);
        assert!(!other_home.exists());
        assert_eq!(names(&state.path().join("session-tmp")), Vec::<String>::new());
        assert_eq!(
            names(&state.path().join("cli-homes/codex")),
            ["homes.lock", "login.lock"]
        );
    }

    // SANDBOX-CLI-HOME-01: sessions of one worktree's lead and of others prepare their homes at once without one
    // sweeping or taking another's: each ends with a home of its own, and the worktree's last turn finds its session.
    #[test]
    fn lead_homes_prepared_at_once_never_collide() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let cards: Vec<PathBuf> = (0..6)
            .map(|i| worktrees.path().join(format!("cards/run-{i}")))
            .collect();
        for c in &cards {
            std::fs::create_dir_all(c).unwrap();
        }
        let homes: Vec<PathBuf> = std::thread::scope(|scope| {
            let handles: Vec<_> = cards
                .iter()
                .map(|c| {
                    let (state, logins) = (state.path(), &logins);
                    scope.spawn(move || {
                        let h = prep(state, "claude", Some(c), None, logins).unwrap().unwrap();
                        let p = h.path().to_path_buf();
                        drop(h);
                        p
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (h, c) in homes.iter().zip(&cards) {
            assert!(identity(h).is_some(), "{h:?}");
            assert_eq!(
                std::fs::read_to_string(origin_file(h)).unwrap(),
                std::fs::canonicalize(c).unwrap().to_string_lossy()
            );
        }
    }

    // SANDBOX-CLI-HOME-01, review of 8a7966f: a session that swapped a link to the CLI's shared home in for its own home
    // has the link removed when it ends, and the worker neither reads, writes nor removes anything through it, then or
    // at the next turn.
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_in_for_a_home_is_removed_and_never_followed() {
        let home = owner_home();
        let state = tempfile::tempdir().unwrap();
        let worktrees = tempfile::tempdir().unwrap();
        let card = worktrees.path().join("cards/run-1");
        std::fs::create_dir_all(&card).unwrap();
        let logins = CliLogins::at(home.path(), &[]);
        let shared = home.path().join(".codex");
        let before: Vec<String> = names(&shared);
        let auth = std::fs::read(shared.join("auth.json")).unwrap();

        let session = prep(state.path(), "codex", Some(&card), None, &logins)
            .unwrap()
            .unwrap();
        let path = session.path().to_path_buf();
        std::fs::remove_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(&shared, &path).unwrap();
        drop(session);
        assert!(std::fs::symlink_metadata(&path).is_err(), "the link went");
        assert_eq!(names(&shared), before);
        assert_eq!(
            std::fs::read(shared.join("auth.json")).unwrap(),
            auth,
            "the owner's login is untouched"
        );

        // The link is there again when the next turn starts: it is removed, never entered.
        std::os::unix::fs::symlink(&shared, &path).unwrap();
        let next = prep(state.path(), "codex", Some(&card), Some("r"), &logins)
            .unwrap()
            .unwrap();
        assert!(identity(next.path()).is_some(), "a real directory again");
        assert!(std::fs::symlink_metadata(&path).is_err());
        assert_eq!(names(&shared), before);
        assert!(shared.join("AGENTS.md").exists() && shared.join("config.toml").exists());
        drop(next);
        assert_eq!(std::fs::read(shared.join("auth.json")).unwrap(), auth);

        // A throwaway home swapped for the owner's home directory: only the link goes.
        let throwaway = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        let path = throwaway.path().to_path_buf();
        std::fs::remove_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(home.path(), &path).unwrap();
        drop(throwaway);
        assert!(std::fs::symlink_metadata(&path).is_err());
        assert!(home.path().join(".claude/.credentials.json").exists());
    }

    // SANDBOX-CLI-HOME-01, reviews of 8a7966f and c7769c1: a confined session's profile denies the worker's whole state
    // directory and worktree root, the model calls' and private answers' directories, the worker's private places and
    // every relocated CLI home. It reads again only what the worker made for this session and the Git directories of
    // its own worktree inside the project's mirror or root: a `.git` file rewritten to point anywhere else, or at
    // another project's mirror, is not followed, and no shared input folder comes back whole.
    #[test]
    fn a_session_gets_back_only_its_worktree_its_git_dirs_and_what_it_was_handed() {
        let root = tempfile::tempdir().unwrap();
        let real = |p: &Path| std::fs::canonicalize(p).unwrap();
        // The worker's state directory lies below a standard deny, as `~/.config/kordlet/worker-state` does.
        let kordlet_config = root.path().join("home/.config/kordlet");
        let s = kordlet_config.join("worker-state");
        let wt = s.join("worktrees");
        for d in [
            "evidence/job-1-attempt-1",
            "receipts",
            "kit-sessions/run-1",
            "kit-sessions/run-9",
            "review-inputs/job-1-attempt-1",
            "review-inputs/job-9-attempt-1",
            "dependency-cache/other",
            "spool",
            "projects/demo/mirror.git/worktrees/run-1/x",
            "projects/other/mirror.git",
        ] {
            std::fs::create_dir_all(s.join(d)).unwrap();
        }
        let mirror = s.join("projects/demo/mirror.git");
        std::fs::create_dir_all(mirror.join("objects/info")).unwrap();
        let outside = root.path().join("home/.ssh");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            mirror.join("objects/info/alternates"),
            format!(
                "{}\n{}\n",
                outside.display(),
                s.join("projects/other/mirror.git").display()
            ),
        )
        .unwrap();
        let gitdir = mirror.join("worktrees/run-1");
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let cwd = wt.join(".warm/demo/cards/run-1");
        let other_card = wt.join(".warm/demo/cards/run-2");
        for d in [&cwd, &other_card, &wt.join(".model-calls/call-1")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let token = PathBuf::from("/no/such/token");
        let managed = root.path().join("managed-sources/worker-1");
        let private = [token.clone(), managed.clone()];
        let worker = WorkerPlaces {
            state: &s,
            worktrees: &wt,
            private: &private,
        };
        let places = SessionPlaces::prepare(&s, "claude", None, None, &CliLogins::none(), now_ms()).unwrap();
        let env = |name: &str| (name == "CODEX_HOME").then(|| std::ffi::OsString::from("/srv/agent/codex"));
        let handed = [s.join("kit-sessions/run-1"), s.join("review-inputs/job-1-attempt-1")];
        let git_roots = [mirror.clone()];
        let confine = |profile: SandboxProfile, handed: &[PathBuf], writes: &[PathBuf], cwd: &Path| {
            places.confine(
                profile.deny(&outside).deny(&kordlet_config),
                worker,
                cwd,
                None,
                handed,
                writes,
                &git_roots,
                &env,
            )
        };
        let evidence = [s.join("evidence/job-1-attempt-1")];
        let confined = confine(SandboxProfile::read_only(&cwd), &handed, &evidence, &cwd);
        for denied in [
            real(&s),
            real(&wt),
            real(&wt.join(".model-calls")),
            token.clone(),
            managed.clone(),
            PathBuf::from("/srv/agent/codex"),
        ] {
            assert!(
                confined.deny_paths.contains(&denied),
                "{denied:?}: {:?}",
                confined.deny_paths
            );
        }
        let reads = confined.reread_roots();
        for read in [
            real(&s.join("kit-sessions/run-1")),
            real(&s.join("review-inputs/job-1-attempt-1")),
            real(&gitdir),
            real(&mirror),
        ] {
            assert!(reads.contains(&read), "{read:?}: {reads:?}");
        }
        for never in [
            s.join("receipts"),
            s.join("kit-sessions/run-9"),
            s.join("review-inputs/job-9-attempt-1"),
            s.join("dependency-cache/other"),
            s.join("projects/other/mirror.git"),
            other_card.clone(),
            outside.clone(),
        ] {
            assert!(
                !reads.iter().any(|r| real(&never).starts_with(r)),
                "{never:?}: {reads:?}"
            );
        }
        assert_eq!(
            confined.regranted_roots(),
            vec![(cwd.clone(), false)],
            "its own worktree, read only"
        );

        // The session rewrote its `.git` to point at a denied place: nothing of it comes back.
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", outside.display())).unwrap();
        let rewritten = confine(SandboxProfile::read_only(&cwd), &handed, &[], &cwd);
        assert!(!rewritten.reread_roots().iter().any(|r| r.starts_with(real(&outside))));
        // Even named by the worker, a place below a denied path that is not the worker's own never comes back.
        let named = confine(
            SandboxProfile::read_only(&cwd),
            std::slice::from_ref(&outside),
            &[],
            &cwd,
        );
        assert!(!named.reread_roots().iter().any(|r| r.starts_with(real(&outside))));

        let home = places.home.as_ref().unwrap().path().to_path_buf();
        assert_eq!(
            confined.session_roots(),
            vec![places.temp.path().to_path_buf(), home.clone()],
            "a read-only session writes neither its evidence directory nor its Git directory"
        );
        // A workspace-write session writes what was made for it to write, and no Git directory at all.
        std::fs::write(
            cwd.join(".git"),
            format!(
                "gitdir: {}
",
                gitdir.display()
            ),
        )
        .unwrap();
        let ww = confine(SandboxProfile::workspace_write(&cwd, vec![]), &handed, &evidence, &cwd);
        let roots = ww.session_roots();
        assert!(roots.contains(&evidence[0]), "{roots:?}");
        assert!(
            !roots
                .iter()
                .any(|r| real(&gitdir).starts_with(r) || real(&mirror).starts_with(r)),
            "no Git directory is written, the worktree's own neither: {roots:?}"
        );
        assert!(ww.reread_roots().contains(&real(&gitdir)), "it is read");
        let vars = places.job_vars("claude", JobVars::default()).unwrap();
        assert_eq!(vars.temp.as_deref(), Some(places.temp.path()));
        assert_eq!(
            vars.cli_home,
            vec![
                ("CLAUDE_CONFIG_DIR".to_string(), home.clone()),
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(), home)
            ]
        );
    }

    /// A `security` stand-in: records each command and its standard input, answers from a script.
    struct FakeSecurity {
        calls: Mutex<Vec<(Vec<String>, Vec<u8>)>>,
        stdout: Vec<u8>,
        code: i32,
    }

    impl Runner for FakeSecurity {
        fn run(
            &self,
            cmd: &kordlet_proc::BoundedCommand,
            sink: &mut dyn kordlet_proc::OutputSink,
            _cancel: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::RunResult, kordlet_proc::RunError> {
            let input = match &cmd.stdin {
                kordlet_proc::StdinSpec::Bytes(b) => b.clone(),
                _ => Vec::new(),
            };
            let argv = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            self.calls.lock().unwrap().push((argv, input));
            sink.stdout(&self.stdout);
            Ok(kordlet_proc::RunResult {
                exit_code: Some(self.code),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    // SANDBOX-CLI-HOME-01: on macOS Claude Code keeps its login in the keychain. The worker reads it the way the CLI
    // does (its item name, with a relocated configuration directory's hash), puts only the login part in the private
    // home, and merges a refreshed one back through `security -i` with the item on standard input, never in an
    // argument, keeping what else the item holds.
    #[test]
    fn the_keychain_login_is_read_and_written_as_the_cli_does() {
        let home = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeSecurity {
            calls: Mutex::new(Vec::new()),
            stdout: format!("{}\n", stored("claude", 10)).into_bytes(),
            code: 0,
        });
        let mut logins = CliLogins::at(home.path(), &[]);
        logins.keychain = Some(Keychain {
            program: PathBuf::from("/nonexistent/fake-security"),
            account: "demo".into(),
            runner: fake.clone(),
        });
        let sources = logins.sources("claude");
        assert_eq!(
            sources,
            vec![
                LoginSource::Keychain("Claude Code-credentials".into()),
                LoginSource::File(home.path().join(".claude/.credentials.json"))
            ]
        );
        let mut relocated = logins.clone();
        relocated
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), "/srv/agent/claude".into());
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"/srv/agent/claude"));
        assert_eq!(
            relocated.sources("claude")[0],
            LoginSource::Keychain(format!("Claude Code-credentials-{}", &digest[..8]))
        );
        assert_eq!(logins.sources("codex").len(), 1, "Codex keeps its login in a file");

        let state = tempfile::tempdir().unwrap();
        let mut session = prep(state.path(), "claude", None, None, &logins).unwrap().unwrap();
        assert_eq!(session.source(), Some(&sources[0]));
        let copy = json_at(&session.path().join(".credentials.json"));
        assert!(copy.get("mcpOAuth").is_none());
        assert_eq!(copy["claudeAiOauth"]["refreshToken"], "sk-ant-ort01-refresh-10");
        std::fs::write(session.path().join(".credentials.json"), login("claude", 20)).unwrap();
        assert!(session.sync_back());
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls[0].0,
            [
                "/nonexistent/fake-security",
                "find-generic-password",
                "-a",
                "demo",
                "-w",
                "-s",
                "Claude Code-credentials"
            ]
        );
        let (write, input) = calls.last().unwrap();
        assert_eq!(write, &["/nonexistent/fake-security", "-i"]);
        assert!(!write.iter().any(|a| a.contains("refresh-20")));
        let input = String::from_utf8(input.clone()).unwrap();
        let hexed = input
            .strip_prefix("add-generic-password -U -a \"demo\" -s \"Claude Code-credentials\" -X \"")
            .and_then(|r| r.strip_suffix("\"\n"))
            .unwrap();
        let written: Value = serde_json::from_slice(&hex::decode(hexed).unwrap()).unwrap();
        assert_eq!(written["claudeAiOauth"]["refreshToken"], "sk-ant-ort01-refresh-20");
        assert_eq!(
            written["mcpOAuth"],
            json!({"server|1": {"accessToken": "planted-canary-value"}})
        );
    }
}
