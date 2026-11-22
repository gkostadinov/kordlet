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

use std::path::{Path, PathBuf};

use kordlet_exec::contract::SandboxMode;
use kordlet_proc::EnvSpec;
use kordlet_proc::sandbox::profile::{SandboxLayer, SandboxProfile};
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

/// The harnesses a v1 controller names.
pub const HARNESSES: [&str; 4] = ["codex", "claude", "omp", "paseo"];

/// The default permission mode of each harness (v1 `DEFAULT_PERMISSION_MODES`).
pub fn default_permission_mode(harness: &str) -> Option<&'static str> {
    match harness {
        "codex" => Some("full_access"),
        "claude" => Some("bypass_permissions"),
        "omp" => Some("full_access"),
        "paseo" => Some("full_access"),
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
    /// The worker's `sandbox_default = "bypass"`: an enrollment that names no `sandbox` runs like an imported one
    /// (no OS profile, the stripped environment). The owner's own machines use it; the public example does not.
    pub default_bypass: bool,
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
    // Only the enrollment (or the worker's default for undeclared ones) unconfines: the permission mode comes from the
    // controller's harness profile, so on its own it may not lift the sandbox.
    let bypass = declared == Some("bypass") || ((imported || node.default_bypass) && declared.is_none());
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

/// The state a harness's own CLI writes wherever it runs, so a session under Kordlet's OS profile can start: Claude
/// Code's configuration directory (`$CLAUDE_CONFIG_DIR`, else `~/.claude`), its settings file `~/.claude.json` (inside
/// that directory when `$CLAUDE_CONFIG_DIR` is set) and its caches (`claude` and `claude-cli-nodejs` under
/// `$XDG_CACHE_HOME`, else `~/.cache`, and under `~/Library/Caches` on macOS); Codex's home (`$CODEX_HOME`, else
/// `~/.codex`). Never another harness's state, never the home directory itself; nothing for any other harness.
pub fn cli_state(harness: &str, env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Vec<PathBuf> {
    let var = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let mut out = Vec::new();
    match harness {
        "claude" => {
            match var("CLAUDE_CONFIG_DIR") {
                Some(dir) => out.push(dir),
                None => out.extend(
                    home.into_iter()
                        .flat_map(|h| [h.join(".claude"), h.join(".claude.json")]),
                ),
            }
            if let Some(cache) = var("XDG_CACHE_HOME").or_else(|| home.map(|h| h.join(".cache"))) {
                out.push(cache.join("claude"));
                out.push(cache.join("claude-cli-nodejs"));
            }
            if cfg!(target_os = "macos") {
                out.extend(home.map(|h| h.join("Library/Caches/claude-cli-nodejs")));
            }
        }
        "codex" => match var("CODEX_HOME") {
            Some(dir) => out.push(dir),
            None => out.extend(home.map(|h| h.join(".codex"))),
        },
        _ => {}
    }
    out.retain(|p| home.is_none_or(|h| !h.starts_with(p)));
    out
}

/// Gives a session under Kordlet's OS profile its own temporary directory and its CLI's state ([`cli_state`], read
/// from the worker's environment), under either file policy: a read-only session still writes neither its workspace
/// nor anything else. A session without a profile (bypass, the CLI's own tool sandbox) is left as it is.
pub fn session_files(sandbox: &mut SessionSandbox, harness: &str, temp: &Path) {
    let Some(profile) = sandbox.profile.take() else {
        return;
    };
    let env = |name: &str| std::env::var(name).ok();
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let state = cli_state(harness, &env, home.as_deref());
    sandbox.profile = Some(profile.with_temp(temp).with_state(state));
}

/// A session's own temporary directory under the worker's state directory (`session-tmp/<pid>-<n>`), private to the
/// worker's user, created empty and removed with everything in it when this is dropped, at the end of the session.
#[derive(Debug)]
pub struct SessionTemp {
    path: PathBuf,
}

impl SessionTemp {
    /// Creates a new, empty temporary directory for one session.
    pub fn create(state: &Path) -> std::io::Result<SessionTemp> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let parent = state.join("session-tmp");
        kordlet_proc::private_dir(&parent)?;
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = parent.join(format!("{}-{n}", std::process::id()));
        // Whatever an earlier worker with the same process id left there is not this session's.
        let _ = std::fs::remove_dir_all(&path);
        kordlet_proc::private_dir(&path)?;
        Ok(SessionTemp { path })
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionTemp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `EnvAllowlist` (`ARCHITECTURE.md` 10.1): a new enrollment's session environment starts from nothing plus an
/// allowlist instead of the worker's stripped environment: the base set of [`EnvSpec::Allowlist`] (`PATH`, `HOME`,
/// locale, temporary directory, what Windows needs), the names the enrollment declares in `allow_env` and `pass_env`,
/// and, applied later by the caller, the job's own variables. Never a provider key, even when declared.
///
/// `env` is what [`session_sandbox`] chose; it is returned unchanged for an imported enrollment, for an undeclared
/// enrollment on a worker whose default is `bypass` (it runs like an imported one), and for an owner-marked full
/// inheritance (`InheritFull`, badged): those keep the stripped (or full) environment.
pub fn allowlisted_env(local: &Value, imported: bool, node: NodeSandbox, env: EnvSpec) -> EnvSpec {
    let undeclared = local.get("sandbox").and_then(Value::as_str).is_none();
    if imported || (node.default_bypass && undeclared) || matches!(env, EnvSpec::InheritFull) {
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
                default_bypass: false,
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
            default_bypass: false,
        };
        let local = json!({"allow_env": ["DEMO_REGION", " "], "pass_env": ["DEMO_TOKEN", "demo_region"]});
        let stripped = EnvSpec::stripped(vec!["DEMO_TOKEN".into()]);
        let env = allowlisted_env(&local, false, os, stripped.clone());
        assert_eq!(env, EnvSpec::Allowlist(vec!["DEMO_REGION".into(), "DEMO_TOKEN".into()]));
        assert_eq!(allowlisted_env(&local, true, os, stripped.clone()), stripped);
        let bypass_default = NodeSandbox {
            default_bypass: true,
            ..os
        };
        assert_eq!(
            allowlisted_env(&local, false, bypass_default, stripped.clone()),
            stripped
        );
        let declared = json!({"sandbox": "kordlet_os", "allow_env": ["DEMO_REGION"]});
        assert_eq!(
            allowlisted_env(&declared, false, bypass_default, stripped.clone()),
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

    #[test]
    fn a_bypass_default_lets_an_undeclared_native_enrollment_run_unconfined() {
        let ws = Path::new("/tmp/kordlet-demo-ws");
        let node = NodeSandbox {
            default_bypass: true,
            ..NodeSandbox::default()
        };
        let s = session_sandbox(
            &serde_json::json!({}),
            false,
            "implement",
            SandboxMode::WorkspaceWrite,
            ws,
            vec![],
            node,
        )
        .expect("bypass by default");
        assert_eq!(s.layer, SandboxLayer::None);
        assert!(matches!(s.env, EnvSpec::InheritStripped));
        // An enrollment that names a sandbox keeps it, and an unconfinable one is still refused.
        let declared = serde_json::json!({"sandbox": "kordlet_os"});
        assert!(
            session_sandbox(
                &declared,
                false,
                "implement",
                SandboxMode::WorkspaceWrite,
                ws,
                vec![],
                node
            )
            .is_err()
        );
        // Without the default, the undeclared native enrollment on an unattested node is refused, as before.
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

    // SANDBOX-CLI-STATE-01: each harness's CLI writes its own state and nothing of another's.
    #[test]
    fn each_cli_writes_its_own_state_only() {
        let home = Path::new("/home/demo");
        let none = |_: &str| None;
        let claude = cli_state("claude", &none, Some(home));
        assert!(claude.contains(&home.join(".claude")) && claude.contains(&home.join(".claude.json")));
        assert!(claude.contains(&home.join(".cache/claude")));
        assert!(!claude.iter().any(|p| p.ends_with(".codex") || p == home));
        assert_eq!(cli_state("codex", &none, Some(home)), vec![home.join(".codex")]);
        assert!(cli_state("paseo", &none, Some(home)).is_empty());
        assert!(cli_state("omp", &none, Some(home)).is_empty());
        let env = |name: &str| match name {
            "CLAUDE_CONFIG_DIR" => Some("/srv/claude-config".to_string()),
            "CODEX_HOME" => Some("/srv/codex-home".to_string()),
            "XDG_CACHE_HOME" => Some("relative-cache".to_string()),
            _ => None,
        };
        let configured = cli_state("claude", &env, Some(home));
        assert_eq!(configured[0], PathBuf::from("/srv/claude-config"));
        assert!(
            !configured.contains(&home.join(".claude")) && !configured.contains(&home.join(".claude.json")),
            "the configured directory holds the settings file"
        );
        assert!(!configured.iter().any(|p| p.starts_with("relative-cache")));
        assert_eq!(
            cli_state("codex", &env, Some(home)),
            vec![PathBuf::from("/srv/codex-home")]
        );
        let pointed_home = |name: &str| (name == "CODEX_HOME").then(|| "/home".to_string());
        assert!(
            cli_state("codex", &pointed_home, Some(home)).is_empty(),
            "never the home or above it"
        );
    }

    #[test]
    fn a_kordlet_os_session_gets_its_temp_and_cli_state_and_a_bypass_one_nothing() {
        let ws = Path::new("/no/such/ws");
        let node = NodeSandbox {
            kordlet_os_supported: true,
            ..NodeSandbox::default()
        };
        let temp = Path::new("/no/such/state/session-tmp/1-0");
        for (mode, label) in [
            (SandboxMode::ReadOnly, "kordlet_os:read_only"),
            (SandboxMode::WorkspaceWrite, "kordlet_os:workspace_write"),
        ] {
            let mut s = session_sandbox(&json!({}), false, "implement", mode, ws, vec![], node).unwrap();
            assert_eq!(s.label, label);
            let before = s.profile.clone().unwrap();
            session_files(&mut s, "codex", temp);
            let profile = s.profile.unwrap();
            assert_eq!(profile.temp_root().as_deref(), Some(temp), "{label}");
            assert_eq!(
                profile.writable(),
                before.writable(),
                "{label}: the policy's own writes are unchanged"
            );
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
                && std::env::var_os("CODEX_HOME").is_none()
            {
                assert_eq!(profile.state_roots(), vec![home.join(".codex")], "{label}");
                assert!(!profile.deny_paths.contains(&home.join(".codex")));
                for other in [".claude", ".claude.json", ".gemini", ".ssh", ".config/kordlet"] {
                    assert!(profile.deny_paths.contains(&home.join(other)), "{label}: {other}");
                }
            }
        }
        let mut open = session_sandbox(
            &json!({"sandbox": "bypass"}),
            false,
            "implement",
            SandboxMode::Bypass,
            ws,
            vec![],
            node,
        )
        .unwrap();
        session_files(&mut open, "claude", temp);
        assert!(open.profile.is_none());
        let created = tempfile::tempdir().unwrap();
        let first = SessionTemp::create(created.path()).unwrap();
        let second = SessionTemp::create(created.path()).unwrap();
        assert_ne!(first.path(), second.path());
        assert!(first.path().starts_with(created.path().join("session-tmp")) && first.path().is_dir());
        std::fs::write(first.path().join("f"), "x").unwrap();
        let gone = first.path().to_path_buf();
        drop(first);
        assert!(
            !gone.exists() && second.path().is_dir(),
            "removed with what it holds, at the end"
        );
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
        // A bypass enrollment, or the worker's bypass default, still runs unconfined.
        for (local, default_bypass) in [
            (serde_json::json!({"sandbox": "bypass"}), false),
            (serde_json::json!({}), true),
        ] {
            let node = NodeSandbox { default_bypass, ..node };
            let s = session_sandbox(&local, false, "implement", SandboxMode::Bypass, ws, vec![], node).unwrap();
            assert_eq!((s.layer, s.mode), (SandboxLayer::None, SandboxMode::Bypass), "{local}");
        }
    }
}
