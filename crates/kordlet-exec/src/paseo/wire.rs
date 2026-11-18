//! The pure part of the Paseo driver: the enrollment's settings, the provider, model and mode a session runs with,
//! and the JSON lines Kordlet writes to the bridge and reads from it.
//!
//! # The bridge's lines
//!
//! Kordlet writes one `start` line first, then any of `steer{id, text, interrupt}`, `note{id, text}`, `interrupt`
//! and `stop`; closing the bridge's standard input while the agent is idle ends the session. The bridge writes
//! `started{agent_id, provider, model, mode}`, `session{session_id}`, `turn_start`, `assistant_delta{text}`,
//! `assistant{text}`, `reasoning_delta{text}`, `reasoning{text}`, `tool{call_id, name, kind, status, input, output}`,
//! `notice{level, message}`, `permission_request{request_id, name, kind, title, description, answered}`,
//! `permission_denied{request_id}`, `usage{input_tokens, cached_input_tokens, output_tokens, total_cost_usd}`,
//! `turn_end{status, error, code, reason, from_daemon}`, `steer_result{id, accepted, error}`,
//! `idle{status, error, last_message}`, `error{code, message}` and last `done{status, agent_id, final_text}` (status
//! `idle`, `stopped`, `cancelled` for a stop before the prompt was sent, or `failed`). A `usage` line is what to add to
//! the session's totals, whatever way the provider reports it.
//!
//! Nothing here does I/O.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::contract::SandboxMode;
use crate::events::usage_fields;
use crate::registry::{ExecutorConfig, PASEO_PROVIDERS, PaseoProvider};

/// The keys of `[harnesses.paseo]` the driver reads besides the common ones (`binary`, `model`, ...).
pub const SETTINGS_KEYS: [&str; 6] = [
    "package_dir",
    "home",
    "provider",
    "mode",
    "thinking",
    "archive_on_close",
];

/// What an enrollment configures for the Paseo driver.
#[derive(Debug, Clone, PartialEq)]
pub struct PaseoSettings {
    /// The directory holding `node_modules/@getpaseo`.
    pub package_dir: PathBuf,
    /// The Paseo daemon's home; `None` is Paseo's default (`PASEO_HOME`, else `~/.paseo`).
    pub home: Option<String>,
    /// The provider of a session whose model names none.
    pub provider: PaseoProvider,
    /// The mode of a writing stage; `None` is the provider's unattended mode.
    pub mode: Option<String>,
    /// The thinking option of a session whose job sets no reasoning effort.
    pub thinking: Option<String>,
    /// Archive the agent in Paseo when the session closes; by default it stays in the list.
    pub archive_on_close: bool,
}

/// A mode or thinking option id: `[A-Za-z0-9._:-]{1,64}`.
pub fn option_id_ok(value: &str) -> bool {
    (1..=64).contains(&value.chars().count())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// The provider called `id`.
pub fn provider(id: &str) -> Option<PaseoProvider> {
    PASEO_PROVIDERS.iter().copied().find(|p| p.id == id)
}

impl PaseoSettings {
    /// Reads and checks the enrollment's settings. The bridge takes no argv, so `args` must be empty.
    pub fn from_config(cfg: &ExecutorConfig) -> Result<PaseoSettings, String> {
        if !cfg.args.is_empty() {
            return Err(
                "The paseo harness takes no args; use its package_dir, provider, mode and thinking keys".into(),
            );
        }
        let s = &cfg.driver_settings;
        if let Some(key) = s.keys().find(|k| !SETTINGS_KEYS.contains(&k.as_str())) {
            return Err(format!("`{key}` is not a key of the paseo harness"));
        }
        let text = |key: &str| -> Result<Option<String>, String> {
            match s.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(v)) if !v.trim().is_empty() && !v.contains('\0') => Ok(Some(v.trim().to_string())),
                Some(_) => Err(format!("`{key}` of the paseo harness must be a non-empty string")),
            }
        };
        let package_dir = text("package_dir")?
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or("The paseo harness needs `package_dir`: the absolute directory that holds node_modules/@getpaseo")?;
        let home = text("home")?;
        if let Some(h) = &home
            && !(Path::new(h).is_absolute() || h == "~" || h.starts_with("~/"))
        {
            return Err("`home` of the paseo harness must be absolute or start with `~/`".into());
        }
        let provider = match text("provider")? {
            None => PASEO_PROVIDERS[0],
            Some(id) => provider(&id).ok_or_else(|| {
                let known: Vec<&str> = PASEO_PROVIDERS.iter().map(|p| p.id).collect();
                format!("`provider` of the paseo harness must be one of {}", known.join(", "))
            })?,
        };
        let mode = text("mode")?;
        let thinking = text("thinking")?;
        for (key, value) in [("mode", &mode), ("thinking", &thinking)] {
            if value.as_deref().is_some_and(|v| !option_id_ok(v)) {
                return Err(format!("`{key}` of the paseo harness must be a Paseo option id"));
            }
        }
        let archive_on_close = match s.get("archive_on_close") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`archive_on_close` of the paseo harness must be true or false".into()),
        };
        Ok(PaseoSettings {
            package_dir,
            home,
            provider,
            mode,
            thinking,
            archive_on_close,
        })
    }

    /// The configured mode and thinking option for a session on `provider`. Both are the enrolled provider's option
    /// ids, so a job whose model picks another provider runs that provider's defaults instead.
    pub fn options_for(&self, provider: PaseoProvider) -> (Option<&str>, Option<&str>) {
        if provider == self.provider {
            (self.mode.as_deref(), self.thinking.as_deref())
        } else {
            (None, None)
        }
    }

    /// Whether the package directory holds the client and the daemon control the bridge loads.
    pub fn packages_present(&self) -> bool {
        let base = self.package_dir.join("node_modules").join("@getpaseo");
        ["client", "server"]
            .iter()
            .all(|p| base.join(p).join("package.json").is_file())
    }
}

/// The provider and model of a session: a model `provider/model` whose first part is a Paseo provider picks that
/// provider (`omp/agent-api/qwen` is the omp provider with the model `agent-api/qwen`); any other model runs on the
/// enrollment's provider as it is.
pub fn provider_and_model(default: PaseoProvider, model: Option<&str>) -> (PaseoProvider, Option<String>) {
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    if let Some(m) = model
        && let Some((head, rest)) = m.split_once('/')
        && let Some(p) = provider(head)
    {
        let rest = rest.trim();
        return (p, (!rest.is_empty()).then(|| rest.to_string()));
    }
    (default, model.map(str::to_string))
}

/// The Paseo mode a stage runs in: a read-only stage in the provider's planning mode (refused where it has none), an
/// unconfined stage in the enrollment's mode or the provider's unattended one. A workspace-write stage is refused:
/// nothing Kordlet applies reaches an agent the daemon runs.
pub fn mode_for(provider: PaseoProvider, sandbox: SandboxMode, configured: Option<&str>) -> Result<String, String> {
    match sandbox {
        SandboxMode::ReadOnly => provider.read_only_mode.map(str::to_string).ok_or_else(|| {
            format!(
                "Paseo's `{}` agent has no read-only mode, so a read-only stage cannot run on it",
                provider.id
            )
        }),
        SandboxMode::Bypass => Ok(configured.unwrap_or(provider.unattended_mode).to_string()),
        SandboxMode::WorkspaceWrite => Err(
            "Paseo runs the agent in its own daemon, outside any sandbox Kordlet applies; a writing stage runs on it \
             only where sessions are declared unconfined (sandbox = \"bypass\")"
                .into(),
        ),
    }
}

/// Everything the `start` line carries.
#[derive(Debug, Clone)]
pub struct StartSpec<'a> {
    pub settings: &'a PaseoSettings,
    pub provider: PaseoProvider,
    pub model: Option<&'a str>,
    pub mode: &'a str,
    pub thinking: Option<&'a str>,
    pub cwd: &'a str,
    pub title: &'a str,
    pub labels: BTreeMap<String, String>,
    pub prompt: &'a str,
    /// The owner answers permission requests in the Paseo app (`approvals = "external"`); else the bridge denies
    /// them.
    pub owner_permissions: bool,
    /// The bridge ends the session itself this long after it starts, before the runner's deadline would kill it and
    /// leave the agent running in the daemon.
    pub deadline_ms: u64,
    /// Where the session's workspace belongs (see [`Placement`]); without it Paseo files the job's directory as a
    /// project of its own.
    pub placement: Option<Placement>,
}

/// The project a session's workspace joins: the owner's Paseo project whose `projectKey` is the repository's,
/// rooted at the job's source checkout (`project_root`) or at another main checkout of it (never at a linked
/// worktree such as an old per-job project), else one added once for the source checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub project_key: String,
    pub project_root: String,
}

impl Placement {
    /// The placement of a session whose source checkout is `app_root`: none when the checkout has no remote.
    pub fn of(app_root: &std::path::Path) -> Option<Placement> {
        Some(Placement {
            project_key: crate::repo::repo_key(app_root)?,
            project_root: app_root.to_string_lossy().into_owned(),
        })
    }
}

/// The first line the bridge reads.
pub fn start_line(spec: &StartSpec<'_>) -> String {
    let mut line = Map::new();
    line.insert("type".into(), json!("start"));
    line.insert("package_dir".into(), json!(spec.settings.package_dir.to_string_lossy()));
    if let Some(home) = &spec.settings.home {
        line.insert("home".into(), json!(home));
    }
    line.insert("provider".into(), json!(spec.provider.id));
    if let Some(model) = spec.model {
        line.insert("model".into(), json!(model));
    }
    line.insert("mode".into(), json!(spec.mode));
    if let Some(thinking) = spec.thinking {
        line.insert("thinking".into(), json!(thinking));
    }
    line.insert("cwd".into(), json!(spec.cwd));
    line.insert("title".into(), json!(spec.title));
    line.insert("labels".into(), json!(spec.labels));
    line.insert("prompt".into(), json!(spec.prompt));
    line.insert("archive_on_close".into(), json!(spec.settings.archive_on_close));
    line.insert(
        "permissions".into(),
        json!(if spec.owner_permissions { "owner" } else { "deny" }),
    );
    line.insert("deadline_ms".into(), json!(spec.deadline_ms));
    if let Some(placement) = &spec.placement {
        line.insert(
            "project".into(),
            json!({"key": placement.project_key, "root": placement.project_root}),
        );
    }
    Value::Object(line).to_string()
}

/// Guidance into the running turn, or with `interrupt` in place of it.
pub fn steer(id: &str, text: &str, interrupt: bool) -> String {
    json!({"type": "steer", "id": id, "text": text, "interrupt": interrupt}).to_string()
}

/// A note from Kordlet (the stall watchdog's "continue"): it interrupts the running turn.
pub fn note(id: &str, text: &str) -> String {
    json!({"type": "note", "id": id, "text": text}).to_string()
}

pub fn interrupt() -> String {
    json!({"type": "interrupt"}).to_string()
}

/// Stops the agent's turn and ends the bridge; the agent stays in Paseo (archived with `archive_on_close`).
pub fn stop() -> String {
    json!({"type": "stop"}).to_string()
}

/// A `usage` line as Kordlet's counters.
pub fn usage_of(line: &Value) -> BTreeMap<String, f64> {
    let pick = |k: &str| line.get(k).cloned().unwrap_or(Value::Null);
    let counters = json!({
        "input_tokens": pick("input_tokens"),
        "output_tokens": pick("output_tokens"),
        "cache_read_input_tokens": pick("cached_input_tokens"),
    });
    usage_fields(&counters, line.get("total_cost_usd").and_then(Value::as_f64))
}

/// The tool name a transcript entry shows for a Paseo tool call of `kind`, so its title is read as the other
/// drivers' are (a shell command, a file path).
pub fn tool_name(kind: &str, name: &str) -> String {
    match kind {
        "shell" => "Bash",
        "read" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "search" => "Grep",
        "fetch" => "WebFetch",
        "sub_agent" => "Task",
        "todo" => "TodoWrite",
        _ => name,
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(settings: Value) -> ExecutorConfig {
        let mut cfg = ExecutorConfig::new("paseo");
        cfg.driver_settings = settings.as_object().cloned().unwrap_or_default();
        cfg
    }

    #[test]
    fn settings_need_an_absolute_package_dir_and_known_values() {
        let ok =
            PaseoSettings::from_config(&cfg(json!({"package_dir": "/opt/paseo", "archive_on_close": true}))).unwrap();
        assert_eq!(ok.provider, PASEO_PROVIDERS[0]);
        assert!(ok.archive_on_close && ok.home.is_none() && ok.mode.is_none());
        let other = PASEO_PROVIDERS[2].id;
        let chosen = PaseoSettings::from_config(&cfg(
            json!({"package_dir": "/opt/paseo", "provider": other, "home": "~/.p"}),
        ))
        .unwrap();
        assert_eq!(chosen.provider.id, other);
        for bad in [
            json!({}),
            json!({"package_dir": "relative/dir"}),
            json!({"package_dir": "/opt/paseo", "provider": "gemini"}),
            json!({"package_dir": "/opt/paseo", "mode": "full; rm -rf"}),
            json!({"package_dir": "/opt/paseo", "home": "relative"}),
            json!({"package_dir": "/opt/paseo", "archive_on_close": "yes"}),
            json!({"package_dir": "/opt/paseo", "surprise": 1}),
        ] {
            assert!(PaseoSettings::from_config(&cfg(bad.clone())).is_err(), "{bad}");
        }
        let mut with_args = cfg(json!({"package_dir": "/opt/paseo"}));
        with_args.args = vec!["--x".into()];
        assert!(PaseoSettings::from_config(&with_args).is_err());
    }

    #[test]
    fn a_model_may_name_its_provider() {
        let default = PASEO_PROVIDERS[0];
        let omp = PASEO_PROVIDERS[2];
        assert_eq!(
            provider_and_model(default, Some("omp/agent-api-metrics/qwen-iq3_s")),
            (omp, Some("agent-api-metrics/qwen-iq3_s".to_string()))
        );
        assert_eq!(provider_and_model(default, Some("omp/")), (omp, None));
        assert_eq!(
            provider_and_model(default, Some("vendor/model")),
            (default, Some("vendor/model".to_string()))
        );
        assert_eq!(provider_and_model(default, Some("  ")), (default, None));
        assert_eq!(provider_and_model(default, None), (default, None));
    }

    #[test]
    fn modes_follow_the_stage_and_never_confine_a_write() {
        let planner = PASEO_PROVIDERS[0];
        let other = PASEO_PROVIDERS[1];
        assert_eq!(
            mode_for(planner, SandboxMode::ReadOnly, Some("x")).unwrap(),
            planner.read_only_mode.unwrap()
        );
        assert!(mode_for(other, SandboxMode::ReadOnly, None).is_err());
        assert_eq!(
            mode_for(other, SandboxMode::Bypass, None).unwrap(),
            other.unattended_mode
        );
        assert_eq!(mode_for(other, SandboxMode::Bypass, Some("custom")).unwrap(), "custom");
        assert!(mode_for(planner, SandboxMode::WorkspaceWrite, None).is_err());
    }

    #[test]
    fn configured_options_belong_to_the_enrolled_provider_only() {
        let settings = PaseoSettings::from_config(&cfg(
            json!({"package_dir": "/opt/paseo", "mode": "acceptEdits", "thinking": "deep"}),
        ))
        .unwrap();
        assert_eq!(
            settings.options_for(settings.provider),
            (Some("acceptEdits"), Some("deep"))
        );
        let (other, _) = provider_and_model(settings.provider, Some("omp/local-model"));
        assert_ne!(other, settings.provider);
        assert_eq!(settings.options_for(other), (None, None));
        // The other provider then runs in its own unattended mode, not in the enrolled provider's.
        let (mode, _) = settings.options_for(other);
        assert_eq!(
            mode_for(other, SandboxMode::Bypass, mode).unwrap(),
            other.unattended_mode
        );
    }

    #[test]
    fn the_start_line_carries_the_prompt_and_never_the_argv() {
        let settings = PaseoSettings::from_config(&cfg(json!({"package_dir": "/opt/paseo"}))).unwrap();
        let line: Value = serde_json::from_str(&start_line(&StartSpec {
            settings: &settings,
            provider: settings.provider,
            model: Some("m"),
            mode: "full",
            thinking: None,
            cwd: "/w",
            title: "Card",
            labels: BTreeMap::from([("kordlet_job".to_string(), "job-1".to_string())]),
            prompt: "Add the feature",
            owner_permissions: false,
            deadline_ms: 1000,
            placement: None,
        }))
        .unwrap();
        assert_eq!(line["type"], "start");
        assert!(line.get("project").is_none(), "no placement, no project");
        assert_eq!(line["prompt"], "Add the feature");
        assert_eq!(line["labels"]["kordlet_job"], "job-1");
        assert_eq!(line["permissions"], "deny");
        assert!(line.get("home").is_none() && line.get("thinking").is_none());
        let s: Value = serde_json::from_str(&steer("s1", "go", true)).unwrap();
        assert_eq!(s, json!({"type": "steer", "id": "s1", "text": "go", "interrupt": true}));
    }

    // A job's session is placed by its source checkout's repository; a checkout without a remote is not placed.
    #[test]
    fn a_job_session_is_placed_by_its_source_checkouts_repository() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("sources/demo");
        std::fs::create_dir_all(source.join(".git")).unwrap();
        std::fs::write(
            source.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/acme/demo\n",
        )
        .unwrap();
        let placement = Placement::of(&source).expect("a placement");
        assert_eq!(placement.project_key, "remote:github.com/acme/demo");
        assert_eq!(placement.project_root, source.to_string_lossy());
        assert_eq!(Placement::of(dir.path()), None);
        let settings = PaseoSettings::from_config(&cfg(json!({"package_dir": "/opt/paseo"}))).unwrap();
        let line: Value = serde_json::from_str(&start_line(&StartSpec {
            settings: &settings,
            provider: settings.provider,
            model: None,
            mode: "full",
            thinking: None,
            cwd: "/w",
            title: "Card",
            labels: BTreeMap::new(),
            prompt: "p",
            owner_permissions: false,
            deadline_ms: 1000,
            placement: Some(placement.clone()),
        }))
        .unwrap();
        assert_eq!(
            line["project"],
            json!({"key": placement.project_key, "root": placement.project_root})
        );
    }

    #[test]
    fn usage_and_tool_names_map_to_kordlets() {
        let u = usage_of(
            &json!({"type": "usage", "input_tokens": 10, "cached_input_tokens": 2, "output_tokens": 4,
            "total_cost_usd": 0.5}),
        );
        assert_eq!(u["input_tokens"], 10.0);
        assert_eq!(u["cache_read_input_tokens"], 2.0);
        assert_eq!(u["total_cost_usd"], 0.5);
        assert!(usage_of(&json!({"type": "usage"})).is_empty());
        assert_eq!(tool_name("shell", "exec"), "Bash");
        assert_eq!(tool_name("other", "mcp__x"), "mcp__x");
    }
}
