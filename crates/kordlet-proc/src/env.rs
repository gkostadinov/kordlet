//! Environment construction for child processes.
//!
//! v1 did not filter: it gave an implement agent the worker's whole environment plus the job metadata, so any provider
//! key in a worker's environment reached the agent. Kordlet builds the environment instead:
//!
//! * [`EnvSpec::Allowlist`] starts from nothing: a small base set (`PATH`, `HOME`, locale, temporary directory, the
//!   variables Windows needs to start a program, and where the CLIs keep their login) plus the named variables.
//! * [`EnvSpec::InheritStripped`] and [`EnvSpec::InheritStrippedWith`] take the worker's environment minus the loader
//!   and package-manager variables v1's preflight drops, minus every variable whose name matches v1's secret-name
//!   pattern (`KEY|TOKEN|PASSWORD|SECRET`), and minus every variable whose value has a token shape. Provider-key names
//!   and provider-key values are always removed; another secret-shaped variable stays only when the project profile
//!   names it in `pass`. This is a deliberate difference from v1, which passed everything.
//! * [`EnvSpec::InheritFull`] is v1's behaviour. It exists only for an enrollment the owner marked so, and the caller
//!   shows it with [`EnvSpec::badge`].
//!
//! Every variant still removes provider keys except `InheritFull`. The job's own variables (the `KORDLET_*` metadata and
//! the runtime path, validated by [`JobVars::validate`] with v1's limits, the egress proxy's variables, the session's
//! temporary directory and its private CLI home) are applied last.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// How a child's environment is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvSpec {
    /// The caller's environment with loader variables and secrets stripped; nothing secret-shaped is passed.
    /// Equal to `InheritStrippedWith { pass: vec![] }`.
    InheritStripped,
    /// The caller's environment stripped as above, except the secret-shaped names listed in `pass` (by the project's
    /// private profile). Provider keys are removed even when listed.
    InheritStrippedWith { pass: Vec<String> },
    /// Only the base set and the named variables (still never a provider key).
    Allowlist(Vec<String>),
    /// The caller's whole environment, as v1 did. Only for an enrollment the owner marked so; it is badged.
    InheritFull,
    /// `base`, with the job's own variables applied last ([`JobVars`]): what an implementation session's child gets
    /// (v1 `_job_environment`), carried through the drivers with the spec.
    WithJob { base: Box<EnvSpec>, job: JobVars },
}

impl EnvSpec {
    /// A stripped environment that passes these secret-shaped names.
    pub fn stripped(pass: Vec<String>) -> Self {
        if pass.is_empty() {
            EnvSpec::InheritStripped
        } else {
            EnvSpec::InheritStrippedWith { pass }
        }
    }

    /// The badge an operator surface shows for this spec, if any.
    pub fn badge(&self) -> Option<&'static str> {
        match self {
            EnvSpec::InheritFull => Some("full environment"),
            EnvSpec::WithJob { base, .. } => base.badge(),
            _ => None,
        }
    }

    /// This spec with the CLI settings `settings` ([`JobVars::with_cli_setting`]) added to its job variables, which
    /// it keeps; a refused setting is an error.
    pub fn with_cli_settings(self, settings: &[(&str, &str)]) -> Result<Self, JobEnvError> {
        let (base, mut job) = match self {
            EnvSpec::WithJob { base, job } => (*base, job),
            base => (base, JobVars::default()),
        };
        for (name, value) in settings {
            job = job.with_cli_setting(name, value)?;
        }
        Ok(base.with_job(job))
    }

    /// This spec with `job`'s variables applied last; the spec itself when `job` sets nothing.
    pub fn with_job(self, job: JobVars) -> Self {
        if job == JobVars::default() {
            return self;
        }
        match self {
            EnvSpec::WithJob { base, job: _ } => EnvSpec::WithJob { base, job },
            base => EnvSpec::WithJob {
                base: Box::new(base),
                job,
            },
        }
    }
}

/// Variables an allowlisted environment always keeps, when the worker has them.
const BASE_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "TERM",
    "LANG",
    "LANGUAGE",
    "TZ",
    // Windows needs these to start most programs.
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    // Where the CLIs keep their own login and settings. Not secrets but paths: without them an agent started on a
    // worker that relocated a CLI's home would look for its subscription login in the default place and fail to
    // authenticate, while the worker itself reads the relocated one (its effective defaults and quota readers).
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
];

/// Names of model-provider credentials that never reach an agent, whatever the profile says.
const PROVIDER_NAMES: &[&str] = &[
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_ADMIN_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AZURE_OPENAI_AD_TOKEN",
    "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
];

/// Value prefixes of model-provider keys, with the shortest body that counts.
const PROVIDER_SHAPES: &[(&str, usize)] = &[
    ("sk-ant-", 8),
    ("sk-proj-", 16),
    ("sk-svcacct-", 16),
    ("sk-", 20),
    ("AIza", 30),
    ("gsk_", 20),
    ("xai-", 20),
    ("hf_", 20),
    ("r8_", 20),
    ("pplx-", 20),
];

/// Value prefixes of other tokens: stripped unless the profile passes the name.
const TOKEN_SHAPES: &[(&str, usize)] = &[
    ("ghp_", 20),
    ("gho_", 20),
    ("ghs_", 20),
    ("ghu_", 20),
    ("github_pat_", 20),
    ("glpat-", 16),
    ("xoxb-", 16),
    ("xoxp-", 16),
    ("pypi-", 40),
    ("npm_", 30),
    ("AKIA", 16),
    ("ASIA", 16),
];

/// Uppercased name, as Windows compares names without case.
fn upper(name: &OsStr) -> String {
    name.to_string_lossy().to_ascii_uppercase()
}

/// A loader or package-manager variable v1's preflight drops (`runtime_preflight.py:380-383`).
pub fn is_loader_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("NODE_")
        || name.starts_with("NPM_CONFIG_")
        || name.starts_with("DYLD_")
        || matches!(name.as_str(), "LD_PRELOAD" | "LD_AUDIT" | "LD_LIBRARY_PATH")
}

/// v1's secret-name pattern (`adapters.py:108-110`): `KEY|TOKEN|PASSWORD|SECRET`, case-insensitive.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "PASSWORD", "SECRET"].iter().any(|p| name.contains(p))
}

/// A model-provider credential name: every `*_API_KEY` and the known provider token names.
pub fn is_provider_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_API_KEY") || PROVIDER_NAMES.contains(&name.as_str())
}

fn shaped(value: &str, shapes: &[(&str, usize)]) -> bool {
    let value = value.trim();
    shapes.iter().any(|(prefix, min)| {
        value.strip_prefix(prefix).is_some_and(|body| {
            body.len() >= *min
                && body
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    })
}

/// A value shaped like a model-provider key.
pub fn is_provider_value(value: &OsStr) -> bool {
    value.to_str().is_some_and(|v| shaped(v, PROVIDER_SHAPES))
}

/// A value shaped like another kind of access token.
pub fn is_token_value(value: &OsStr) -> bool {
    value.to_str().is_some_and(|v| shaped(v, TOKEN_SHAPES))
}

/// Why a variable is dropped from a stripped environment, if it is.
fn strip_reason(name: &OsStr, value: &OsStr, pass: &[String]) -> Option<&'static str> {
    let n = upper(name);
    if is_provider_name(&n) || is_provider_value(value) {
        return Some("provider key");
    }
    if is_loader_name(&n) {
        return Some("loader");
    }
    if (is_secret_name(&n) || is_token_value(value)) && !pass.iter().any(|p| p.eq_ignore_ascii_case(&n)) {
        return Some("secret");
    }
    None
}

/// Builds a child's environment from the spec, the worker's (service) environment and the job's variables.
///
/// The result is in the order of `service_env`, with job variables last; a job variable replaces a service variable
/// of the same name.
pub fn build_env<I, K, V>(spec: &EnvSpec, service_env: I, job: &JobVars) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<OsString>,
    V: Into<OsString>,
{
    let service: Vec<(OsString, OsString)> = service_env.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
    if let EnvSpec::WithJob { base, job: own } = spec {
        let mut out = build_env(base, service, own);
        apply_job(&mut out, job);
        return out;
    }
    let mut out: Vec<(OsString, OsString)> = match spec {
        EnvSpec::WithJob { .. } => unreachable!("handled above"),
        EnvSpec::InheritFull => service,
        EnvSpec::InheritStripped => keep(service, |n, v| strip_reason(n, v, &[]).is_none()),
        EnvSpec::InheritStrippedWith { pass } => keep(service, |n, v| strip_reason(n, v, pass).is_none()),
        EnvSpec::Allowlist(names) => keep(service, |n, v| {
            let u = upper(n);
            let listed = BASE_NAMES.contains(&u.as_str())
                || u.starts_with("LC_")
                || names.iter().any(|name| name.eq_ignore_ascii_case(&u));
            listed && !is_provider_name(&u) && !is_provider_value(v) && !is_loader_name(&u)
        }),
    };
    apply_job(&mut out, job);
    out
}

/// Sets the job's variables in a built environment: its metadata, the egress proxy's variables, and its runtime
/// directories in front of `PATH`.
fn apply_job(out: &mut Vec<(OsString, OsString)>, job: &JobVars) {
    for (name, value) in job.metadata.iter().chain(&job.proxy) {
        set(out, OsString::from(name), OsString::from(value));
    }
    if let Some(temp) = &job.temp {
        // A confined session (the only kind with a temporary directory of its own) is never told where the user's
        // Unix sockets are: its sandbox refuses them, and a tool should not be pointed at them either.
        out.retain(|(n, _)| !SOCKET_NAMES.iter().any(|s| same(n, s)));
        for name in TEMP_NAMES {
            set(out, OsString::from(name), temp.as_os_str().to_os_string());
        }
        for (name, dir) in CACHE_NAMES {
            set(out, OsString::from(name), temp.join(dir).into_os_string());
        }
    }
    for (name, dir) in &job.cli_home {
        set(out, OsString::from(name), dir.as_os_str().to_os_string());
    }
    for (name, value) in &job.cli_settings {
        set(out, OsString::from(name), OsString::from(value));
    }
    if !job.runtime_path.is_empty() {
        let current = get(out, "PATH").unwrap_or_default();
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in &job.runtime_path {
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        // v1 joins the runtime directories and the old PATH, also when the old PATH is empty.
        let mut joined = std::env::join_paths(&dirs).unwrap_or_default();
        joined.push(if cfg!(windows) { ";" } else { ":" });
        joined.push(current);
        set(out, OsString::from("PATH"), joined);
    }
}

fn keep(env: Vec<(OsString, OsString)>, f: impl Fn(&OsStr, &OsStr) -> bool) -> Vec<(OsString, OsString)> {
    env.into_iter().filter(|(n, v)| f(n, v)).collect()
}

fn same(a: &OsStr, b: &str) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn get(env: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    env.iter().find(|(n, _)| same(n, name)).map(|(_, v)| v.clone())
}

fn set(env: &mut Vec<(OsString, OsString)>, name: OsString, value: OsString) {
    let key = name.to_string_lossy().into_owned();
    env.retain(|(n, _)| !same(n, &key));
    env.push((name, value));
}

/// The names `InheritStripped` removes from this environment, sorted, for `kordlet worker import-v1 --check`. Names
/// only, never values.
pub fn stripped_names<I, K, V>(service_env: I) -> Vec<String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<OsString>,
    V: Into<OsString>,
{
    let mut names: Vec<String> = service_env
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(n, v)| strip_reason(n, v, &[]).is_some())
        .map(|(n, _)| n.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Applies a spec to a command: clears its environment and sets the built one, with no job variables. The process's
/// own environment is the service environment.
pub fn apply(spec: &EnvSpec, command: &mut std::process::Command) {
    let env = build_env(spec, std::env::vars_os(), &JobVars::default());
    command.env_clear();
    command.envs(env);
}

/// The job's own variables: worker-owned `KORDLET_*` metadata and the runtime path, both implement-stage only, and of a
/// confined session the egress proxy's variables ([`JobVars::with_proxy`]), its temporary directory
/// ([`JobVars::with_temp`]) and its private CLI home ([`JobVars::with_cli_home`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobVars {
    pub metadata: Vec<(String, String)>,
    /// Directories put in front of `PATH`, deduplicated in order.
    pub runtime_path: Vec<PathBuf>,
    /// The proxy variables of the session's egress proxy (`HTTPS_PROXY` and the like), set by the worker itself.
    pub proxy: Vec<(String, String)>,
    /// The session's own temporary directory, set as every [`TEMP_NAMES`] variable.
    pub temp: Option<PathBuf>,
    /// The session's private CLI home, as the variables of [`CLI_HOME_NAMES`] that name it for its CLI.
    pub cli_home: Vec<(String, PathBuf)>,
    /// Fixed settings a CLI's adapter gives its own session process ([`CLI_SETTING_NAMES`] only), set last.
    pub cli_settings: Vec<(String, String)>,
}

/// The settings an adapter may give its CLI's session process ([`JobVars::with_cli_setting`]): Claude Code's switch
/// that turns off background commands, and its longest foreground command. A headless session that backgrounds a
/// build ends its turn waiting for a notification no one delivers, so the session ends with no result.
pub const CLI_SETTING_NAMES: &[&str] = &["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "BASH_MAX_TIMEOUT_MS"];

/// AGENT-KORDLET-01: the variable that carries a session's credential for its own loopback relay of Kordlet's tools
/// ([`JobVars::with_mcp_token`]). The CLI sends it to that relay alone (Claude Code expands it in its MCP server's
/// header, Codex reads it as the server's `bearer_token_env_var`); it is worth nothing anywhere else and dies with the
/// session's relay.
pub const MCP_TOKEN_NAME: &str = "KORDLET_MCP_TOKEN";

/// The variables that name a session's temporary directory: the POSIX and Windows ones, and Claude Code's own
/// temporary root (it reads `CLAUDE_CODE_TMPDIR`, else `/tmp`, never `TMPDIR`).
pub const TEMP_NAMES: &[&str] = &["TMPDIR", "TMP", "TEMP", "CLAUDE_CODE_TMPDIR"];

/// The variables that name the user's Unix sockets and their runtime directory, which a confined session (one with its
/// own temporary directory) never gets: the D-Bus session and system buses (through which `systemd-run --user` starts
/// a unit outside the sandbox), the runtime directory that holds them and the systemd user manager's, the SSH and GPG
/// agents, and a tmux or screen server the worker happens to run under.
pub const SOCKET_NAMES: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "TMUX",
    "TMUX_PANE",
    "STY",
];

/// The cache variables a session with its own temporary directory gets, each naming a directory inside it: the XDG
/// cache (where Claude Code's and most tools' caches go on Linux) and npm's cache, never the owner's.
pub const CACHE_NAMES: &[(&str, &str)] = &[("XDG_CACHE_HOME", "cache"), ("npm_config_cache", "npm-cache")];

/// The variables that name a CLI's home, which [`JobVars::with_cli_home`] takes: Claude Code's configuration directory
/// (which holds its settings file `.claude.json` too) and the directory of its credential store, and Codex's home.
pub const CLI_HOME_NAMES: &[&str] = &["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR", "CODEX_HOME"];

/// The names [`JobVars::with_proxy`] takes: the proxy variables in both cases.
pub const PROXY_NAMES: &[&str] = &[
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

/// The metadata names and their length limits (v1 `JOB_ENV_LIMITS`, `adapters.py:42-43`).
pub const JOB_ENV_LIMITS: &[(&str, usize)] = &[
    ("KORDLET_EVIDENCE_DIR", 4096),
    ("KORDLET_BASE_COMMIT", 128),
    ("KORDLET_JOB_ID", 96),
    ("KORDLET_RUN_ID", 96),
];

/// Why job variables were refused. Each refusal fails the start of the child (v1's `process_start_failed`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobEnvError {
    #[error("job environment metadata is only available during implementation")]
    WrongStage,
    #[error("invalid implementation job environment metadata")]
    InvalidMetadata,
    #[error("invalid internal implementation runtime path")]
    InvalidRuntimePath,
    #[error("invalid session directory")]
    InvalidSessionDir,
}

/// A directory the worker made for the session: absolute, at most 4096 characters, free of control characters.
fn session_dir(dir: &Path) -> Result<PathBuf, JobEnvError> {
    let text = dir.to_string_lossy();
    if !dir.is_absolute() || text.chars().count() > 4096 || has_control(&text) {
        return Err(JobEnvError::InvalidSessionDir);
    }
    Ok(dir.to_path_buf())
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
}

impl JobVars {
    /// These variables with the egress proxy's: only [`PROXY_NAMES`] are taken, each value free of control
    /// characters; anything else is refused.
    pub fn with_proxy(mut self, vars: Vec<(String, String)>) -> Result<Self, JobEnvError> {
        if vars
            .iter()
            .any(|(n, v)| !PROXY_NAMES.contains(&n.as_str()) || v.is_empty() || v.len() > 4096 || has_control(v))
        {
            return Err(JobEnvError::InvalidMetadata);
        }
        self.proxy = vars;
        Ok(self)
    }

    /// These variables with `name` set to `value` for the CLI's session process: only [`CLI_SETTING_NAMES`], with a
    /// value that is not blank, at most 64 characters and free of control characters; anything else is refused.
    pub fn with_cli_setting(mut self, name: &str, value: &str) -> Result<Self, JobEnvError> {
        if !CLI_SETTING_NAMES.contains(&name) || value.trim().is_empty() || value.len() > 64 || has_control(value) {
            return Err(JobEnvError::InvalidMetadata);
        }
        self.cli_settings.retain(|(n, _)| n != name);
        self.cli_settings.push((name.to_string(), value.to_string()));
        Ok(self)
    }

    /// These variables with [`MCP_TOKEN_NAME`] set to the session's relay credential, set last like a CLI setting: 32 to
    /// 128 ASCII letters and digits; anything else is refused.
    pub fn with_mcp_token(mut self, token: &str) -> Result<Self, JobEnvError> {
        if !(32..=128).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(JobEnvError::InvalidMetadata);
        }
        self.cli_settings.retain(|(n, _)| n != MCP_TOKEN_NAME);
        self.cli_settings.push((MCP_TOKEN_NAME.to_string(), token.to_string()));
        Ok(self)
    }

    /// These variables with the session's own temporary directory ([`TEMP_NAMES`]); a directory that is not absolute
    /// or carries a control character is refused.
    pub fn with_temp(mut self, temp: &Path) -> Result<Self, JobEnvError> {
        self.temp = Some(session_dir(temp)?);
        Ok(self)
    }

    /// These variables with the session's private CLI home, named by each of `names` (only [`CLI_HOME_NAMES`]); a name
    /// outside them, or a directory that is not absolute or carries a control character, is refused.
    pub fn with_cli_home(mut self, names: &[&str], home: &Path) -> Result<Self, JobEnvError> {
        let home = session_dir(home)?;
        if names.iter().any(|n| !CLI_HOME_NAMES.contains(n)) {
            return Err(JobEnvError::InvalidSessionDir);
        }
        for name in names {
            self.cli_home.retain(|(n, _)| n != name);
            self.cli_home.push(((*name).to_string(), home.clone()));
        }
        Ok(self)
    }

    /// Checks the job's variables as v1's `_job_environment` does (`adapters.py:660-682`): only the implement stage
    /// takes any; metadata names come from [`JOB_ENV_LIMITS`], values are non-blank, within their limit and free of
    /// control characters; the runtime path has at most 8 absolute, existing directories of at most 4096 characters.
    pub fn validate(
        stage: &str,
        metadata: Vec<(String, String)>,
        runtime_path: Vec<PathBuf>,
    ) -> Result<Self, JobEnvError> {
        if metadata.is_empty() && runtime_path.is_empty() {
            return Ok(JobVars::default());
        }
        if stage != "implement" {
            return Err(if runtime_path.is_empty() {
                JobEnvError::WrongStage
            } else {
                JobEnvError::InvalidRuntimePath
            });
        }
        let bad_dir = |p: &Path| {
            let text = p.to_string_lossy();
            !p.is_absolute() || !p.is_dir() || text.chars().count() > 4096 || has_control(&text)
        };
        if runtime_path.len() > 8 || runtime_path.iter().any(|p| bad_dir(p)) {
            return Err(JobEnvError::InvalidRuntimePath);
        }
        for (name, value) in &metadata {
            let Some((_, limit)) = JOB_ENV_LIMITS.iter().find(|(n, _)| n == name) else {
                return Err(JobEnvError::InvalidMetadata);
            };
            if value.trim().is_empty() || value.chars().count() > *limit || has_control(value) {
                return Err(JobEnvError::InvalidMetadata);
            }
        }
        Ok(JobVars {
            metadata,
            runtime_path,
            ..JobVars::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Vec<(String, String)> {
        vec![
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/home/user".into()),
            ("LC_ALL".into(), "C".into()),
            ("KORDLET_TEST_INHERITED".into(), "preserved".into()),
            ("ANTHROPIC_API_KEY".into(), "planted-provider-value".into()),
            ("DEPLOY_TOKEN".into(), "planted-generic-value".into()),
            ("INNOCENT".into(), format!("sk-ant-{}", "a".repeat(24))),
            ("NODE_OPTIONS".into(), "--require x".into()),
            ("LD_PRELOAD".into(), "/x.so".into()),
            ("DB_PASSWORD".into(), "hunter22".into()),
        ]
    }

    fn names(env: &[(OsString, OsString)]) -> Vec<String> {
        env.iter().map(|(n, _)| n.to_string_lossy().into_owned()).collect()
    }

    fn value(env: &[(OsString, OsString)], name: &str) -> Option<String> {
        get(env, name).map(|v| v.to_string_lossy().into_owned())
    }

    fn metadata() -> Vec<(String, String)> {
        vec![
            ("KORDLET_EVIDENCE_DIR".into(), "/tmp/private evidence".into()),
            ("KORDLET_BASE_COMMIT".into(), "a".repeat(40)),
            ("KORDLET_JOB_ID".into(), "job-fixture".into()),
            ("KORDLET_RUN_ID".into(), "run-fixture".into()),
        ]
    }

    #[test]
    fn stripped_removes_provider_keys_secrets_and_loader_variables() {
        let env = build_env(&EnvSpec::InheritStripped, service(), &JobVars::default());
        assert_eq!(names(&env), ["PATH", "HOME", "LC_ALL", "KORDLET_TEST_INHERITED"]);
    }

    #[test]
    fn a_passed_token_stays_but_a_provider_key_never_does() {
        let spec = EnvSpec::stripped(vec![
            "deploy_token".into(),
            "ANTHROPIC_API_KEY".into(),
            "INNOCENT".into(),
        ]);
        let env = build_env(&spec, service(), &JobVars::default());
        assert_eq!(value(&env, "DEPLOY_TOKEN").as_deref(), Some("planted-generic-value"));
        assert!(value(&env, "ANTHROPIC_API_KEY").is_none());
        assert!(value(&env, "INNOCENT").is_none());
        assert!(value(&env, "DB_PASSWORD").is_none());
    }

    #[test]
    fn allowlist_keeps_the_base_set_and_named_variables_only() {
        let spec = EnvSpec::Allowlist(vec!["KORDLET_TEST_INHERITED".into(), "ANTHROPIC_API_KEY".into()]);
        let env = build_env(&spec, service(), &JobVars::default());
        assert_eq!(names(&env), ["PATH", "HOME", "LC_ALL", "KORDLET_TEST_INHERITED"]);
    }

    // An allowlisted session must still find its CLI's subscription login when the worker relocated the CLI's home
    // (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, the XDG directories): those are paths, not secrets, and the worker reads the
    // same variables itself. A token-shaped value is still removed, whatever the name.
    #[test]
    fn allowlist_keeps_where_the_clis_keep_their_login() {
        let mut service = service();
        service.extend([
            ("CODEX_HOME".to_string(), "/srv/agent/codex".to_string()),
            ("CLAUDE_CONFIG_DIR".to_string(), "/srv/agent/claude".to_string()),
            ("XDG_CONFIG_HOME".to_string(), "/srv/agent/config".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), format!("sk-ant-{}", "b".repeat(24))),
        ]);
        let env = build_env(&EnvSpec::Allowlist(Vec::new()), service, &JobVars::default());
        assert_eq!(value(&env, "CODEX_HOME").as_deref(), Some("/srv/agent/codex"));
        assert_eq!(value(&env, "CLAUDE_CONFIG_DIR").as_deref(), Some("/srv/agent/claude"));
        assert_eq!(value(&env, "XDG_CONFIG_HOME").as_deref(), Some("/srv/agent/config"));
        assert!(
            value(&env, "XDG_RUNTIME_DIR").is_none(),
            "a provider-key value never passes"
        );
        assert!(value(&env, "DEPLOY_TOKEN").is_none());
    }

    #[test]
    fn inherit_full_changes_nothing_and_is_badged() {
        let env = build_env(&EnvSpec::InheritFull, service(), &JobVars::default());
        assert_eq!(env.len(), service().len());
        assert_eq!(EnvSpec::InheritFull.badge(), Some("full environment"));
        assert_eq!(EnvSpec::InheritStripped.badge(), None);
    }

    #[test]
    fn stripped_names_lists_names_only() {
        let names = stripped_names(service());
        assert_eq!(
            names,
            [
                "ANTHROPIC_API_KEY",
                "DB_PASSWORD",
                "DEPLOY_TOKEN",
                "INNOCENT",
                "LD_PRELOAD",
                "NODE_OPTIONS"
            ]
        );
    }

    #[test]
    fn metadata_reaches_the_child_without_replacing_inherited_variables() {
        let job = JobVars::validate("implement", metadata(), vec![]).unwrap();
        let env = build_env(&EnvSpec::InheritStripped, service(), &job);
        for (name, v) in metadata() {
            assert_eq!(value(&env, &name), Some(v));
        }
        assert_eq!(value(&env, "KORDLET_TEST_INHERITED").as_deref(), Some("preserved"));
        assert!(value(&env, "KORDLET_TEST_UNENROLLED").is_none());
        // Absent metadata leaves the normal environment.
        let plain = build_env(&EnvSpec::InheritStripped, service(), &JobVars::default());
        assert_eq!(value(&plain, "KORDLET_TEST_INHERITED").as_deref(), Some("preserved"));
        assert!(value(&plain, "KORDLET_JOB_ID").is_none());
    }

    // AGENT-KORDLET-01: a session's relay credential reaches its child under its one name, over anything the worker's
    // own environment held; a value that is not a plain token is refused.
    #[test]
    fn a_relay_credential_reaches_the_child_and_nothing_else_is_taken() {
        let token = "ab".repeat(24);
        let job = JobVars::default().with_mcp_token(&token).unwrap();
        let mut worker = service();
        worker.push((MCP_TOKEN_NAME.into(), "stale".into()));
        let env = build_env(
            &EnvSpec::InheritStripped.with_job(job.clone()),
            worker,
            &JobVars::default(),
        );
        assert_eq!(value(&env, MCP_TOKEN_NAME), Some(token.clone()));
        // Set again, the newer value replaces the older.
        let again = job.with_mcp_token(&"cd".repeat(24)).unwrap();
        assert_eq!(again.cli_settings, vec![(MCP_TOKEN_NAME.to_string(), "cd".repeat(24))]);
        for bad in [
            "short",
            "x y".repeat(20).as_str(),
            "a\n".repeat(20).as_str(),
            &"a".repeat(129),
        ] {
            assert_eq!(
                JobVars::default().with_mcp_token(bad),
                Err(JobEnvError::InvalidMetadata),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_cli_setting_reaches_the_child_over_the_service_value_and_keeps_the_jobs_own_variables() {
        let job = JobVars::validate("implement", metadata(), vec![]).unwrap();
        let spec = EnvSpec::InheritStripped
            .with_job(job)
            .with_cli_settings(&[
                ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
                ("BASH_MAX_TIMEOUT_MS", "3600000"),
            ])
            .unwrap();
        let mut worker = service();
        worker.push(("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".into(), "0".into()));
        let env = build_env(&spec, worker, &JobVars::default());
        assert_eq!(
            value(&env, "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS").as_deref(),
            Some("1")
        );
        assert_eq!(value(&env, "BASH_MAX_TIMEOUT_MS").as_deref(), Some("3600000"));
        for (name, v) in metadata() {
            assert_eq!(value(&env, &name), Some(v), "{name}");
        }
        // A plain spec gains the settings too.
        let plain = EnvSpec::InheritFull
            .with_cli_settings(&[("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1")])
            .unwrap();
        let env = build_env(&plain, service(), &JobVars::default());
        assert_eq!(
            value(&env, "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS").as_deref(),
            Some("1")
        );
        assert_eq!(value(&env, "KORDLET_TEST_INHERITED").as_deref(), Some("preserved"));
        // Only the listed settings, with a sane value.
        for (name, v) in [
            ("PATH", "/tmp"),
            ("LD_PRELOAD", "x.so"),
            ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", " "),
            ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1\n"),
        ] {
            assert_eq!(
                EnvSpec::InheritStripped.with_cli_settings(&[(name, v)]),
                Err(JobEnvError::InvalidMetadata),
                "{name}={v:?}"
            );
        }
    }

    #[test]
    fn illegal_metadata_and_other_stages_are_refused() {
        let cases: Vec<Vec<(String, String)>> = vec![
            vec![("PATH".into(), "untrusted".into())],
            vec![("KORDLET_JOB_ID".into(), "bad\0value".into())],
            vec![("KORDLET_JOB_ID".into(), "bad\nvalue".into())],
            vec![("KORDLET_RUN_ID".into(), "x".repeat(97))],
            vec![("KORDLET_EVIDENCE_DIR".into(), "x".repeat(4097))],
            vec![("KORDLET_BASE_COMMIT".into(), String::new())],
        ];
        for case in cases {
            assert_eq!(
                JobVars::validate("implement", case, vec![]),
                Err(JobEnvError::InvalidMetadata)
            );
        }
        for stage in ["plan", "review", "answer", "evidence_answer", "test", "deploy", "merge"] {
            assert_eq!(
                JobVars::validate(stage, metadata(), vec![]),
                Err(JobEnvError::WrongStage)
            );
        }
    }

    #[test]
    fn the_runtime_path_goes_in_front_of_path_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let job = JobVars::validate("implement", vec![], vec![d.clone(), d.clone()]).unwrap();
        let env = build_env(&EnvSpec::InheritStripped, service(), &job);
        let path = get(&env, "PATH").unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(parts, [d.clone(), PathBuf::from("/usr/bin")]);
        assert_eq!(
            JobVars::validate("implement", vec![], vec![PathBuf::from("relative")]),
            Err(JobEnvError::InvalidRuntimePath)
        );
        assert_eq!(
            JobVars::validate("implement", vec![], vec![d.clone(); 9]),
            Err(JobEnvError::InvalidRuntimePath)
        );
        assert_eq!(
            JobVars::validate("review", vec![], vec![d]),
            Err(JobEnvError::InvalidRuntimePath)
        );
    }

    #[test]
    fn a_real_child_sees_the_constructed_environment() {
        let mut command = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "set"]);
            c
        } else {
            std::process::Command::new("/usr/bin/env")
        };
        let mut env = service();
        env.push(("SYSTEMROOT".into(), std::env::var("SYSTEMROOT").unwrap_or_default()));
        let built = build_env(&EnvSpec::InheritStripped, env, &JobVars::default());
        command.env_clear().envs(built);
        let out = String::from_utf8(command.output().unwrap().stdout).unwrap();
        assert!(out.contains("KORDLET_TEST_INHERITED=preserved"));
        assert!(!out.contains("planted-provider-value"));
        assert!(!out.contains("planted-generic-value"));
    }

    // A spec carrying the job's variables (what a driver passes on with the child's environment) builds the base
    // spec, then sets the metadata, the egress proxy's variables and the runtime directories in front of PATH; the
    // base's stripping still holds and its badge is kept. Only the proxy names are taken as proxy variables.
    #[test]
    fn a_spec_with_the_jobs_variables_applies_them_after_its_base() {
        let d = std::env::temp_dir();
        let job = JobVars::validate(
            "implement",
            vec![("KORDLET_JOB_ID".into(), "job-1".into())],
            vec![d.clone()],
        )
        .unwrap()
        .with_proxy(vec![("HTTPS_PROXY".into(), "http://127.0.0.1:9".into())])
        .unwrap();
        let spec = EnvSpec::InheritStripped.with_job(job.clone());
        assert!(matches!(spec, EnvSpec::WithJob { .. }));
        assert_eq!(
            EnvSpec::InheritStripped.with_job(JobVars::default()),
            EnvSpec::InheritStripped
        );
        let built = build_env(&spec, service(), &JobVars::default());
        let get = |k: &str| {
            built
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("KORDLET_JOB_ID").as_deref(), Some("job-1"));
        assert_eq!(get("HTTPS_PROXY").as_deref(), Some("http://127.0.0.1:9"));
        assert!(get("PATH").unwrap().starts_with(&d.display().to_string()));
        assert!(
            !built
                .iter()
                .any(|(_, v)| v.to_string_lossy().contains("planted-provider-value"))
        );
        assert_eq!(EnvSpec::InheritFull.with_job(job).badge(), Some("full environment"));
        assert!(
            JobVars::default()
                .with_proxy(vec![("LD_PRELOAD".into(), "/x".into())])
                .is_err()
        );
    }

    // SANDBOX-CLI-HOME-01: a confined session's temporary directory replaces the worker's in every variable a CLI reads
    // for it, Claude Code's own CLAUDE_CODE_TMPDIR included, and its private CLI home replaces a relocated one, on
    // every base spec; anything else is refused.
    #[test]
    fn the_sessions_temp_and_cli_home_replace_the_workers_in_its_variables() {
        let temp = PathBuf::from("/no/such/state/session-tmp/1-0");
        let home = PathBuf::from("/no/such/state/cli-homes/claude/tmp-1-0");
        let job = JobVars::default()
            .with_temp(&temp)
            .unwrap()
            .with_cli_home(&["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"], &home)
            .unwrap();
        let mut service = service();
        service.push(("TMPDIR".into(), "/var/worker-tmp".into()));
        service.push(("CLAUDE_CONFIG_DIR".into(), "/srv/agent/claude".into()));
        for base in [
            EnvSpec::InheritStripped,
            EnvSpec::Allowlist(Vec::new()),
            EnvSpec::InheritFull,
        ] {
            let built = build_env(
                &base.clone().with_job(job.clone()),
                service.clone(),
                &JobVars::default(),
            );
            let all = |name: &str| -> Vec<OsString> {
                built
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|(_, v)| v.clone())
                    .collect()
            };
            for name in TEMP_NAMES {
                assert_eq!(all(name), vec![temp.clone().into_os_string()], "{name} in {base:?}");
            }
            for (name, dir) in CACHE_NAMES {
                assert_eq!(all(name), vec![temp.join(dir).into_os_string()], "{name} in {base:?}");
            }
            for name in ["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"] {
                assert_eq!(all(name), vec![home.clone().into_os_string()], "{name} in {base:?}");
            }
        }
        assert_eq!(
            JobVars::default().with_temp(Path::new("relative")),
            Err(JobEnvError::InvalidSessionDir)
        );
        assert_eq!(
            JobVars::default().with_temp(&temp.join(
                "a
b"
            )),
            Err(JobEnvError::InvalidSessionDir)
        );
        assert_eq!(
            JobVars::default().with_cli_home(&["LD_PRELOAD"], &home),
            Err(JobEnvError::InvalidSessionDir)
        );
        let plain = build_env(&EnvSpec::InheritFull, service, &JobVars::default());
        let worker_tmp = plain.iter().find(|(n, _)| n == "TMPDIR").map(|(_, v)| v.clone());
        assert_eq!(
            worker_tmp,
            Some(OsString::from("/var/worker-tmp")),
            "no session places, no change"
        );
    }

    // SANDBOX-SOCKETS-01: a confined session (one with its own temporary directory) is never told where the user's
    // Unix sockets are, on every base spec, its declared names included; a session without one keeps them as before.
    #[test]
    fn a_confined_session_gets_no_unix_socket_variable() {
        let job = JobVars::default()
            .with_temp(Path::new("/no/such/state/session-tmp/1-0"))
            .unwrap();
        let mut service = service();
        for name in SOCKET_NAMES {
            service.push(((*name).into(), "/run/user/1000/bus".into()));
        }
        let declared: Vec<String> = SOCKET_NAMES.iter().map(|n| n.to_string()).collect();
        for base in [
            EnvSpec::InheritStripped,
            EnvSpec::Allowlist(declared.clone()),
            EnvSpec::InheritFull,
        ] {
            let built = build_env(
                &base.clone().with_job(job.clone()),
                service.clone(),
                &JobVars::default(),
            );
            for name in SOCKET_NAMES {
                assert!(value(&built, name).is_none(), "{name} in {base:?}");
            }
            assert!(value(&built, "PATH").is_some(), "{base:?}");
            let open = build_env(&base, service.clone(), &JobVars::default());
            assert!(
                value(&open, "XDG_RUNTIME_DIR").is_some(),
                "no session places, no change: {base:?}"
            );
        }
    }
}
