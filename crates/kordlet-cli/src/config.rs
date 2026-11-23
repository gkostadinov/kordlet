//! `kordlet.toml`: the strict configuration of the controller, and what every command that needs it shares.
//!
//! The file is trusted private configuration, like v1's `controller.json` (`swarmhub/config.py:43-96`), and refers to
//! its secrets by path: [`Kordlet::load`] reads no secret, [`Kordlet::read_tokens`] and [`Kordlet::head_key`] read
//! the files named in it, and only with a grant. The schema is strict. Every table and key is known, and an unknown
//! one is an error that names its place (`projects.demo.merge_polcy`), so a typo never turns a safety setting off.
//! What the schema has no place for is kept in the `[passthrough]` table, which nothing reads; the translator of
//! `kordlet-compat-v1::config_v1` fills it from a v1 file.
//!
//! No message of this module names a value from the file: a person who pastes a token where a path belongs would
//! otherwise see it in a log. TOML syntax errors are cut down to their message and position, and every quoted piece
//! of a message is replaced.
//!
//! Layout (relative paths are resolved against the directory of the file; `~/` is the home directory):
//!
//! ```text
//! schema = 1
//! [server]          host, port, data_dir, run_dir, listen_beyond_loopback, trusted_proxies
//! [server.worker_listener]   host, port, cert_file, key_file       (TLS, optional)
//! [secrets]         admin_token_file, head_key_file
//! [workers.<id>]    token_file, projects                           (v1 worker_tokens and worker_projects)
//! [brains.<name>]   token_file, scopes, projects                   (v1 brain_tokens)
//! [auth]            enabled, rp_id, origin, rp_name, session_days
//! [limits]          disk_floor_mib, ingress_queue, tail_check, idem_ttl_days
//! [retention]       transcripts                                    ("keep", the default, or "compact_after_days:<n>")
//! [policy]          the v1 controller keys the deciders read, verbatim (router, jev, session_history, ...)
//! [projects.<id>]   v1's project policy keys
//! [passthrough]     kept, never read
//! ```

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use kordlet_api::auth::identity::{AuthConfig, AuthSettings, BrainToken, Tokens};
use kordlet_net::LiveGrant;
use kordlet_secrets::{Secret, SecretError};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The schema version this build reads.
pub const SCHEMA: i64 = 1;

/// The largest configuration file read.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// v1's `identifier` (`swarmhub/config.py:29-32`): worker ids, brain names and project ids.
pub fn identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else { return false };
    value.len() <= 96
        && first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Why a configuration could not be used. No variant carries a value from the file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("cannot read {file}: {reason}")]
    Read { file: String, reason: String },
    /// The file is not valid TOML, or has the wrong shape.
    #[error("{file}:{line}:{column}: {message}")]
    Syntax {
        file: String,
        line: usize,
        column: usize,
        message: String,
    },
    /// A value breaks a rule of the schema.
    #[error("{key}: {message}")]
    Invalid { key: String, message: String },
    /// A secret file named in the configuration is not usable.
    #[error("{key}: {error}")]
    Secret { key: String, error: SecretError },
}

fn bad(key: impl Into<String>, message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key: key.into(),
        message: message.into(),
    }
}

/// A provider's production terms (`[custody.providers.<id>.production]`), checked: an account name, caps that are
/// dollars from 0 to 10,000, and 1 to 60 turns.
fn production_terms(
    key: &str,
    raw: &RawCustodyProduction,
) -> Result<kordlet_controller::fx_sessions::ProductionTerms, ConfigError> {
    use kordlet_controller::fx_sessions::{DEFAULT_CARD_CAP_USD, DEFAULT_MAX_TURNS, DEFAULT_STEP_CAP_USD};
    let account = raw.account.trim();
    if account.is_empty() || account.len() > 128 || account.chars().any(char::is_whitespace) {
        return Err(bad(
            format!("{key}.account"),
            "names the controller account the spend is recorded against",
        ));
    }
    let money = |name: &str, value: Option<f64>| -> Result<Option<f64>, ConfigError> {
        match value {
            Some(v) if !(v.is_finite() && (0.0..=10_000.0).contains(&v)) => {
                Err(bad(format!("{key}.{name}"), "must be between 0 and 10000 dollars"))
            }
            v => Ok(v),
        }
    };
    let max_turns = raw.max_turns.unwrap_or(DEFAULT_MAX_TURNS);
    if !(1..=DEFAULT_MAX_TURNS).contains(&max_turns) {
        return Err(bad(format!("{key}.max_turns"), "must be between 1 and 60"));
    }
    Ok(kordlet_controller::fx_sessions::ProductionTerms {
        account: account.to_string(),
        step_cap_usd: money("step_cap_usd", raw.step_cap_usd)?.unwrap_or(DEFAULT_STEP_CAP_USD),
        card_cap_usd: money("card_cap_usd", raw.card_cap_usd)?.unwrap_or(DEFAULT_CARD_CAP_USD),
        day_cap_usd: money("day_cap_usd", raw.day_cap_usd)?,
        month_cap_usd: money("month_cap_usd", raw.month_cap_usd)?,
        max_turns,
    })
}

/// What a command reports when it fails: one line that names no secret.
#[derive(Debug)]
pub struct Failure(pub String);

impl<E: std::error::Error> From<E> for Failure {
    fn from(error: E) -> Self {
        Failure(error.to_string())
    }
}

/// Prints a failure as `kordlet <command>: <message>` and answers the exit code of a command that failed.
pub fn finish(command: &str, result: Result<(), Failure>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure(message)) => {
            eprintln!("kordlet {command}: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Replaces every double-quoted piece of a message, because serde quotes the value it did not expect.
fn scrub(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut quoted = false;
    for c in message.chars() {
        match (c, quoted) {
            ('"', false) => {
                quoted = true;
                out.push_str("\"…\"");
            }
            ('"', true) => quoted = false,
            (_, true) => {}
            (c, false) => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------- the schema

/// `kordlet.toml`. Relative paths are resolved against the file's directory; `~/` is the home directory.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Raw {
    /// The schema version of the file. Optional; this build reads `1`.
    schema: Option<i64>,
    /// Where the controller listens and keeps its data.
    #[serde(default)]
    server: RawServer,
    /// The controller's own secrets, by path.
    secrets: RawSecrets,
    /// Worker machines that authenticate with a static token (v1 `worker_tokens` and `worker_projects`), by worker id.
    /// Enrolled nodes need no entry here.
    #[serde(default)]
    workers: BTreeMap<String, RawWorker>,
    /// Scoped automation clients (v1 `brain_tokens`), by name.
    #[serde(default)]
    brains: BTreeMap<String, RawBrain>,
    /// Passkey sign-in for the web and mobile clients.
    #[serde(default)]
    auth: RawAuth,
    /// Resource limits of the controller.
    #[serde(default)]
    limits: RawLimits,
    /// What the controller keeps, and for how long.
    #[serde(default)]
    retention: RawRetention,
    /// The custody process (`kordlet fx`) on this host, which holds metered provider keys.
    #[serde(default)]
    custody: RawCustody,
    /// The v1 controller keys the scheduler and the services read, verbatim. Only the keys listed in this reference
    /// are accepted.
    #[serde(default)]
    #[schemars(with = "serde_json::Map<String, serde_json::Value>")]
    policy: toml::Table,
    /// Each project's policy (v1 project keys), by project id. Only the keys listed in this reference are accepted.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Map<String, serde_json::Value>>")]
    projects: BTreeMap<String, toml::Table>,
    /// Anything this schema has no place for, kept and never read (the v1 translator fills it).
    #[serde(default)]
    #[schemars(with = "serde_json::Map<String, serde_json::Value>")]
    passthrough: toml::Table,
    /// The parity-difference flags that are on (`kordlet_types::Flag` names). Off by default: the controller behaves
    /// as v1 until the owner turns one on.
    #[serde(default)]
    flags: Vec<String>,
}

/// `[server]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct RawServer {
    /// The address to listen on.
    host: String,
    /// The port. `0` picks a free one.
    port: u16,
    /// The data directory: the journal, `memory.db`, `transcript.db`. Local private storage only, never a network
    /// share.
    data_dir: PathBuf,
    /// Where the admin socket and the lock live. Default: inside the data directory.
    run_dir: Option<PathBuf>,
    /// Allow an address other than loopback. Off: put a TLS proxy or an SSH tunnel in front instead.
    listen_beyond_loopback: bool,
    /// Proxies whose `X-Forwarded-For` the sign-in throttle believes.
    trusted_proxies: Vec<String>,
    /// A second listener, with TLS, for worker machines.
    worker_listener: Option<RawListener>,
}

impl Default for RawServer {
    fn default() -> Self {
        RawServer {
            host: "127.0.0.1".to_string(),
            port: 8787,
            data_dir: PathBuf::from("data"),
            run_dir: None,
            listen_beyond_loopback: false,
            trusted_proxies: Vec::new(),
            worker_listener: None,
        }
    }
}

/// `[server.worker_listener]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawListener {
    /// The address workers connect to.
    host: String,
    /// Its port.
    port: u16,
    /// The certificate chain, PEM.
    cert_file: PathBuf,
    /// The private key, PEM; a private file.
    key_file: PathBuf,
}

/// `[secrets]`. Every secret file is a private regular file (mode 600), not a symlink, holding one line of 20 to
/// 8,192 characters.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawSecrets {
    /// The owner's bearer token.
    admin_token_file: PathBuf,
    /// The key that signs the journal's head, so a replaced journal is noticed. Optional.
    head_key_file: Option<PathBuf>,
}

/// `[workers.<id>]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawWorker {
    /// The worker's static bearer token.
    token_file: Option<PathBuf>,
    /// The projects it may serve.
    projects: Option<Vec<String>>,
}

/// `[brains.<name>]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawBrain {
    /// The brain's bearer token.
    token_file: PathBuf,
    /// What it may do, such as `runs:read` or `participants:register`.
    #[serde(default)]
    scopes: Vec<String>,
    /// The projects it may touch.
    #[serde(default)]
    projects: Vec<String>,
}

/// `[auth]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct RawAuth {
    /// Passkey sign-in on. With it off, only bearer tokens authenticate.
    enabled: bool,
    /// The WebAuthn relying party id: the host name the clients use.
    rp_id: String,
    /// The exact origin of the web client; every mutation must carry it.
    origin: String,
    /// The name a passkey prompt shows.
    rp_name: String,
    /// How long a signed-in session lasts, in days.
    session_days: i64,
}

impl Default for RawAuth {
    fn default() -> Self {
        let d = AuthConfig::default();
        RawAuth {
            enabled: d.enabled,
            rp_id: d.rp_id,
            origin: d.origin,
            rp_name: d.rp_name,
            session_days: d.session_days,
        }
    }
}

/// `[custody]`. The custody process (`kordlet fx`) runs on the controller's host as the controller's own OS user, which
/// no agent runs as. A worker's brokered model turns (candidate replays, and production steps on the `api-loop` harness
/// through a provider with production terms) are relayed to it over its control socket, and only while the
/// controller's custody isolation fact is `isolated`; without `fx_socket` they are not relayed. The
/// custody process also holds the fleet release key and the permit key (`kordlet admin custody`), and signs fleet
/// releases and permits over the same socket.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct RawCustody {
    /// The custody process's control socket. Optional: without it no brokered turn is relayed, and no fleet release or
    /// permit is signed.
    fx_socket: Option<PathBuf>,
    /// The longest one relayed model turn may take, the provider's time included, in seconds (10 to 3,600).
    turn_timeout_s: u64,
    /// The custody process's configuration. Optional: with it the controller starts `kordlet fx --config <file>` as
    /// its child, and starts it again when it ends.
    fx_config: Option<PathBuf>,
    /// The custody process's public key (64 hex characters, printed by `kordlet fx` at start): the controller seals
    /// replay leases to it. Optional: without it no replay session is opened.
    fx_seal_key: Option<String>,
    /// The custody store the controller reads metered provider keys from (a directory of private files). Required with
    /// `fx_seal_key`.
    store_dir: Option<PathBuf>,
    /// Each metered provider a replay (or, with its production terms, a production step) may use, by id: the custody
    /// slot its key is in and its models' price.
    providers: BTreeMap<String, RawCustodyProvider>,
    /// The OS user ids agent enrollments run as on this host. Optional: unset, the controller's own user counts as
    /// one (a worker may run beside it as the same user), so its custody store is never isolated. Set it only when
    /// every worker on this host runs under its own user; the custody check then needs the custody and eval
    /// directories owned by a user not listed.
    host_agent_uids: Option<Vec<u32>>,
}

/// `[custody.providers.<id>]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawCustodyProvider {
    /// The custody slot that holds the provider's key, such as `metered/openrouter`.
    slot: String,
    /// Dollars per million input tokens.
    usd_per_mtok_in: f64,
    /// Dollars per million output tokens.
    usd_per_mtok_out: f64,
    /// The largest spend cap one replay attempt may have, in dollars, across all its leases: a replay's own cap is
    /// clamped to it.
    max_spend_cap_usd: f64,
    /// The models a replay's lease may name; the others a replay asks for are dropped, and a replay left with none
    /// is not leased a key. A production step's lease names all of them.
    models: Vec<String>,
    /// Production steps on the `api-loop` harness may send their turns through this provider. Optional: without it
    /// the provider carries replays only.
    #[serde(default)]
    production: Option<RawCustodyProduction>,
}

/// `[custody.providers.<id>.production]`: what production steps on the `api-loop` harness of a worker that names this
/// provider (`custody_provider`) may spend through it. Each lease gets the lowest of what is left of these caps (and
/// of the account's own `card`, `day` and `month` caps, when the journal defines the account with lower ones).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawCustodyProduction {
    /// The controller account their spend is recorded against (`accounts` of the controller configuration).
    account: String,
    /// The most one step spends across all its attempts, in dollars (default 5).
    #[serde(default)]
    step_cap_usd: Option<f64>,
    /// The most one card run spends on brokered turns across all its steps, in dollars (default 25).
    #[serde(default)]
    card_cap_usd: Option<f64>,
    /// The most the account spends on brokered turns per UTC day, in dollars. Optional.
    #[serde(default)]
    day_cap_usd: Option<f64>,
    /// The most the account spends on brokered turns per UTC month, in dollars. Optional.
    #[serde(default)]
    month_cap_usd: Option<f64>,
    /// The most turns one attempt relays (1 to 60, default 60).
    #[serde(default)]
    max_turns: Option<u32>,
}

impl Default for RawCustody {
    fn default() -> Self {
        RawCustody {
            fx_socket: None,
            turn_timeout_s: 300,
            fx_config: None,
            fx_seal_key: None,
            store_dir: None,
            providers: BTreeMap::new(),
            host_agent_uids: None,
        }
    }
}

/// `[limits]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct RawLimits {
    /// Free disk the journal keeps; below it, writes are refused.
    disk_floor_mib: u64,
    /// Commands that may wait for the single writer.
    ingress_queue: usize,
    /// Journal rows checked against the hash chain at start.
    tail_check: usize,
    /// How long an idempotency key is remembered, in days.
    idem_ttl_days: u64,
}

impl Default for RawLimits {
    fn default() -> Self {
        RawLimits {
            disk_floor_mib: 1024,
            ingress_queue: 4096,
            tail_check: 1024,
            idem_ttl_days: 7,
        }
    }
}

/// `[retention]`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct RawRetention {
    /// What happens to transcript entries: `"keep"` keeps them in full (the default); `"compact_after_days:<n>"`
    /// compacts the entries of a run that finished at least `n` days ago (1 to 3650) into gzip blobs of the content
    /// store, once the compat window is closed, never those of a run an eval case references. Every reader still shows
    /// a compacted entry; nothing is deleted.
    transcripts: String,
}

impl Default for RawRetention {
    fn default() -> Self {
        RawRetention {
            transcripts: kordlet_journal::retention::TranscriptRetention::Keep.as_text(),
        }
    }
}

/// What kind of value a `[policy]` key holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    TableOrArray,
    StringArray,
    Str,
    Number,
    /// A whole number from 1 to `kordlet_domain::config::MAX_STEER_LIMIT`: the steering cap.
    SteerCap,
    Any,
}

impl Kind {
    fn expected(self) -> &'static str {
        match self {
            Kind::Table => "a table",
            Kind::TableOrArray => "a table or an array",
            Kind::StringArray => "an array of strings",
            Kind::Str => "a string",
            Kind::Number => "a number",
            Kind::SteerCap => "a whole number from 1 to 100",
            Kind::Any => "a value",
        }
    }

    fn accepts(self, value: &toml::Value) -> bool {
        match self {
            Kind::Table => value.is_table(),
            Kind::TableOrArray => value.is_table() || value.is_array(),
            Kind::StringArray => value
                .as_array()
                .is_some_and(|items| items.iter().all(toml::Value::is_str)),
            Kind::Str => value.is_str(),
            Kind::Number => value.is_integer() || value.is_float(),
            Kind::SteerCap => value
                .as_integer()
                .is_some_and(|n| (1..=kordlet_domain::config::MAX_STEER_LIMIT as i64).contains(&n)),
            Kind::Any => true,
        }
    }
}

/// The v1 controller keys that `[policy]` carries verbatim, with the kind of value each holds.
const POLICY: &[(&str, Kind)] = &[
    ("app_projects", Kind::TableOrArray),
    ("app_projects_home", Kind::Str),
    ("default_project", Kind::Str),
    ("evidence_answer_workers", Kind::StringArray),
    ("execution_settings", Kind::Table),
    ("github_connections", Kind::Table),
    ("history_worker_projects", Kind::Table),
    ("hub_intake", Kind::Table),
    ("jev", Kind::Table),
    ("min_free_disk_gb", Kind::Number),
    ("model_calls", Kind::Table),
    ("model_providers", Kind::Table),
    ("private_history", Kind::Table),
    ("project_management", Kind::Table),
    ("release", Kind::Any),
    ("router", Kind::Table),
    ("runtime_preflight", Kind::Table),
    ("session_history", Kind::Table),
    // `SteerLimit`: the steering cap per job (`kordlet_domain::config::steer_limit`), 1 to 100; v1 had none. A value
    // outside that is refused at load rather than clamped or dropped in silence by the deciders.
    ("steer_limit", Kind::SteerCap),
    ("usage", Kind::Table),
];

/// The configuration reference `cargo xtask gen` turns into `docs/v2/configuration-reference.md`: the JSON schema
/// of the file (from the structs that parse it, so the two cannot drift), the `[policy]` keys with what each holds,
/// and the project keys.
pub fn reference() -> Value {
    let schema = serde_json::to_value(schemars::schema_for!(Raw)).unwrap_or(Value::Null);
    let policy: Vec<Value> = POLICY
        .iter()
        .map(|(key, kind)| serde_json::json!({"key": key, "holds": kind.expected()}))
        .collect();
    serde_json::json!({"schema": schema, "policy": policy, "projects": PROJECT_KEYS})
}

/// The keys of a v1 project policy.
const PROJECT_KEYS: &[&str] = &[
    "allowed_harnesses",
    "auto_deploy",
    "auto_install_dependencies",
    "auto_merge",
    "authorization",
    "base_ref",
    "capture",
    "ci_autofix",
    "completion_action",
    "default_branch",
    "default_target_branch",
    "deploy_commands",
    "deploy_worker",
    "direct_push",
    "environments",
    "evidence_globs",
    "failover_harnesses",
    "github_cli",
    "github_cli_fallback",
    "github_repo",
    "github_token_file",
    "health_commit_field",
    "health_url",
    "history_directories",
    "history_only",
    "hub_resource",
    "implement_timeout_s",
    "managed",
    "max_attempts",
    "max_parallel",
    "max_repairs",
    "merge_branches",
    "merge_commands",
    "merge_enabled",
    "merge_policy",
    "merge_worker",
    "model",
    "name",
    "observe_commands",
    "observe_ttl_s",
    "parallel_steps",
    "permission_mode",
    "planner_harness",
    "reasoning_effort",
    "recovery",
    "repair_harness",
    "repo_url",
    "review_harness",
    "selected_workers",
    "source_sync",
    "stage_workers",
    "test_commands",
    "timeout_s",
    "workflow_effects",
];

/// v1's stage names a project may route to a worker (`swarmhub/config.py:78`).
const STAGES: &[&str] = &["plan", "implement", "test", "review", "merge", "deploy", "answer"];

/// v1's harnesses (`swarmhub/config.py:93`): what a project allows when it names none.
const HARNESSES: &[&str] = &["codex", "claude"];

/// Every harness a project may name: v1's, oh-my-pi (`omp`), Paseo (`paseo`) and Kordlet's API tool loop
/// (`api-loop`), which only an explicit list enables.
const KNOWN_HARNESSES: &[&str] = &["codex", "claude", "omp", "paseo", "api-loop"];

// ------------------------------------------------------------------------------------------------ the validated

/// The public listener and the optional TLS listener for workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerListener {
    pub addr: SocketAddr,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

/// Where the controller listens and keeps its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub addr: SocketAddr,
    pub data_dir: PathBuf,
    pub run_dir: PathBuf,
    pub listen_beyond_loopback: bool,
    pub trusted_proxies: Vec<IpAddr>,
    pub worker_listener: Option<WorkerListener>,
}

/// The files of the secrets the controller itself keeps (workers, brains and projects have theirs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Secrets {
    pub admin_token_file: PathBuf,
    pub head_key_file: Option<PathBuf>,
}

/// A worker's credential and project allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    pub token_file: Option<PathBuf>,
    pub projects: Option<Vec<String>>,
}

/// A brain credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brain {
    pub token_file: PathBuf,
    pub scopes: Vec<String>,
    pub projects: Vec<String>,
}

/// The limits of the controller shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitSettings {
    pub disk_floor_mib: u64,
    pub ingress_queue: usize,
    pub tail_check: usize,
    pub idem_ttl_days: u64,
}

/// The custody process the controller relays brokered model turns to.
#[derive(Debug, Clone, PartialEq)]
pub struct Custody {
    pub fx_socket: Option<PathBuf>,
    pub turn_timeout: std::time::Duration,
    /// The custody process the controller starts as its child.
    pub fx_config: Option<PathBuf>,
    /// What the controller opens replay sessions in the custody process with.
    pub sessions: Option<kordlet_controller::fx_sessions::CustodyConfig>,
    /// The OS users agents run as on this host, as declared (`custody.host_agent_uids`).
    pub host_agent_uids: Option<Vec<u32>>,
}

/// What kind of file a secret reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// A bearer token or key: one private line of 20 to 8,192 characters.
    Token,
    /// A PEM certificate chain.
    Certificate,
    /// A PEM private key.
    PrivateKey,
}

/// One file the configuration refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    /// The key that names it, for example `workers.worker-1.token_file`.
    pub key: String,
    pub path: PathBuf,
    pub kind: SecretKind,
}

/// A validated configuration. Paths are absolute (or as the file gave them when they were absolute).
#[derive(Debug, Clone)]
pub struct Kordlet {
    /// The file it was read from.
    pub file: PathBuf,
    pub server: Server,
    pub secrets: Secrets,
    pub workers: BTreeMap<String, Worker>,
    pub brains: BTreeMap<String, Brain>,
    pub auth: AuthConfig,
    pub limits: LimitSettings,
    /// What the controller keeps (`[retention]`).
    pub retention: kordlet_journal::retention::RetentionPolicy,
    pub custody: Custody,
    /// Dotted keys of the `[passthrough]` table, for `kordlet doctor`.
    pub passthrough: Vec<String>,
    /// The flags that are on.
    pub flags: kordlet_types::Flags,
    /// Flag names this release does not know (a newer release's), for `kordlet doctor`; they are ignored.
    pub unknown_flags: Vec<String>,
    /// The v1 controller keys the deciders read (`kordlet_domain::config::Config::from_v1`): the projects, the
    /// worker ids that have a token, the worker allowlists and `[policy]`; no administrator, worker or brain token
    /// path. The credential paths a controller service reads itself (`key_file` of the router and of the endpoints,
    /// `github_token_file` of a project) stay, as absolute paths.
    v1: Map<String, Value>,
}

/// A path as the file gave it, made absolute against `base`, with `~/` expanded and `.` and `..` folded lexically.
fn resolve(base: &Path, path: &Path) -> PathBuf {
    let mut expanded = path.to_path_buf();
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        expanded = Path::new(&home).join(rest);
    }
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(part);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn host_addr(key: &str, host: &str, port: u16) -> Result<SocketAddr, ConfigError> {
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>()
            .map_err(|_| bad(format!("{key}.host"), "must be an IP address or localhost"))?
    };
    Ok(SocketAddr::new(ip, port))
}

fn non_empty_path(key: &str, path: &Path) -> Result<(), ConfigError> {
    if path.as_os_str().is_empty() {
        Err(bad(key, "must not be empty"))
    } else {
        Ok(())
    }
}

fn check_ids<'a>(section: &str, ids: impl Iterator<Item = &'a String>) -> Result<(), ConfigError> {
    for id in ids {
        if !identifier(id) {
            return Err(bad(format!("{section}.{id}"), "is not a valid identifier"));
        }
    }
    Ok(())
}

/// A TOML value as JSON. A date or time has no meaning in a policy and is refused.
fn json_of(value: &toml::Value, key: &str) -> Result<Value, ConfigError> {
    Ok(match value {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => Value::from(*i),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .ok_or_else(|| bad(key, "must be a finite number"))?,
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(_) => return Err(bad(key, "dates and times are not supported here")),
        toml::Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| json_of(v, &format!("{key}[{i}]")))
                .collect::<Result<_, _>>()?,
        ),
        toml::Value::Table(table) => Value::Object(json_table(table, key)?),
    })
}

fn json_table(table: &toml::Table, key: &str) -> Result<Map<String, Value>, ConfigError> {
    table
        .iter()
        .map(|(k, v)| Ok((k.clone(), json_of(v, &format!("{key}.{k}"))?)))
        .collect()
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// v1's `commands` (`swarmhub/config.py:33-40`).
fn check_commands(key: &str, value: &Value) -> Result<(), ConfigError> {
    let invalid = || bad(key, "must be an array of argument arrays");
    let list = value.as_array().filter(|l| l.len() <= 30).ok_or_else(invalid)?;
    for command in list {
        let args = command
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 100)
            .ok_or_else(invalid)?;
        for arg in args {
            let ok = arg
                .as_str()
                .is_some_and(|s| !s.is_empty() && !s.contains('\0') && s.len() <= 8192);
            if !ok {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

/// A project policy under v1's rules (`swarmhub/config.py:70-96`).
fn project(base: &Path, id: &str, table: &toml::Table) -> Result<Map<String, Value>, ConfigError> {
    let at = |key: &str| format!("projects.{id}.{key}");
    for key in table.keys() {
        if !PROJECT_KEYS.contains(&key.as_str()) {
            return Err(bad(
                at(key),
                "unknown key (a v1 key the Rust controller does not read belongs under [passthrough])",
            ));
        }
    }
    let mut policy = json_table(table, &format!("projects.{id}"))?;
    let authorization = policy.get("authorization").and_then(Value::as_str).unwrap_or("");
    if authorization.trim().is_empty() {
        return Err(bad(
            at("authorization"),
            "is required: it states the human-authorized scope of the project",
        ));
    }
    if let Some(path) = policy.get("github_token_file") {
        let path = path
            .as_str()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| bad(at("github_token_file"), "must be a path"))?;
        let resolved = resolve(base, Path::new(path));
        policy.insert(
            "github_token_file".into(),
            Value::String(resolved.to_string_lossy().into_owned()),
        );
    }
    let action = policy.get("completion_action").cloned().unwrap_or(Value::from("merge"));
    if !action
        .as_str()
        .is_some_and(|a| ["verify", "merge", "deploy"].contains(&a))
    {
        return Err(bad(at("completion_action"), "must be verify, merge or deploy"));
    }
    if let Some(workers) = policy.get("stage_workers") {
        let invalid = || bad(at("stage_workers"), "must map stage names to worker ids");
        let map = workers.as_object().ok_or_else(invalid)?;
        for (stage, worker) in map {
            if !STAGES.contains(&stage.as_str()) || !worker.as_str().is_some_and(identifier) {
                return Err(invalid());
            }
        }
    }
    for key in ["test_commands", "deploy_commands", "merge_commands", "observe_commands"] {
        if let Some(commands) = policy.get(key) {
            check_commands(&at(key), commands)?;
        }
    }
    // `WorkflowTemplates`: the qa-visual capture profile, the same as the worker enrolls it.
    if let Some(capture) = policy.get("capture") {
        let command = capture.get("command").cloned().unwrap_or(Value::Null);
        check_commands(&at("capture"), &Value::Array(vec![command]))?;
        let dir = capture.get("output_dir").and_then(Value::as_str).unwrap_or_default();
        let inside = !dir.is_empty()
            && Path::new(dir)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        let label = capture.get("label").and_then(Value::as_str).unwrap_or_default();
        if !inside || !["fixture", "native_render", "live_capture"].contains(&label) {
            return Err(bad(
                at("capture"),
                "needs a command, an output_dir inside the checkout and a label: fixture, native_render or \
                 live_capture",
            ));
        }
    }
    if let Some(ttl) = policy.get("observe_ttl_s")
        && !ttl.as_i64().is_some_and(|t| t > 0)
    {
        return Err(bad(at("observe_ttl_s"), "must be a positive number of seconds"));
    }
    let non_empty = |key: &str| policy.get(key).and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    if truthy(policy.get("auto_deploy"))
        && (!non_empty("test_commands") || !non_empty("deploy_commands") || !truthy(policy.get("health_url")))
    {
        return Err(bad(
            at("auto_deploy"),
            "needs test_commands, deploy_commands and health_url",
        ));
    }
    if let Some(harnesses) = policy.get("allowed_harnesses") {
        let ok = harnesses.as_array().is_some_and(|l| {
            l.iter()
                .all(|h| h.as_str().is_some_and(|h| KNOWN_HARNESSES.contains(&h)))
        });
        if !ok {
            return Err(bad(
                at("allowed_harnesses"),
                "may name only codex, claude, omp and paseo",
            ));
        }
    }
    Ok(policy)
}

/// Makes the `key_file` paths of a router or `jev` object (also those of `endpoint_options`) absolute.
fn resolve_key_files(base: &Path, value: &mut Value) {
    let Value::Object(map) = value else { return };
    let fix = |entry: &mut Map<String, Value>| {
        if let Some(Value::String(path)) = entry.get("key_file") {
            let resolved = resolve(base, Path::new(path));
            entry.insert(
                "key_file".into(),
                Value::String(resolved.to_string_lossy().into_owned()),
            );
        }
    };
    fix(map);
    if let Some(Value::Object(options)) = map.get_mut("endpoint_options") {
        for option in options.values_mut() {
            if let Value::Object(entry) = option {
                fix(entry);
            }
        }
    }
}

/// Every `key_file` in a router or `jev` object, with the key that names it.
fn key_files(name: &str, value: &Value) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Value::Object(map) = value else { return out };
    if let Some(Value::String(path)) = map.get("key_file") {
        out.push((format!("policy.{name}.key_file"), PathBuf::from(path)));
    }
    if let Some(Value::Object(options)) = map.get("endpoint_options") {
        for (url, option) in options {
            if let Some(Value::String(path)) = option.get("key_file") {
                out.push((
                    format!("policy.{name}.endpoint_options.{url}.key_file"),
                    PathBuf::from(path),
                ));
            }
        }
    }
    out
}

fn dotted(prefix: &str, table: &toml::Table, out: &mut Vec<String>) {
    for (key, value) in table {
        let here = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(inner) if !inner.is_empty() => dotted(&here, inner, out),
            _ => out.push(here),
        }
    }
}

impl Kordlet {
    /// Reads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Kordlet, ConfigError> {
        let name = path
            .file_name()
            .unwrap_or(OsStr::new("kordlet.toml"))
            .to_string_lossy()
            .into_owned();
        let unreadable = |e: std::io::Error| ConfigError::Read {
            file: name.clone(),
            reason: match e.kind() {
                std::io::ErrorKind::NotFound => "no such file".to_string(),
                std::io::ErrorKind::PermissionDenied => "permission denied".to_string(),
                _ => "it could not be read".to_string(),
            },
        };
        let file = std::path::absolute(path).map_err(unreadable)?;
        let meta = std::fs::metadata(&file).map_err(unreadable)?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return Err(ConfigError::Read {
                file: name,
                reason: "it must be a regular file of at most 1 MiB".to_string(),
            });
        }
        let text = std::fs::read_to_string(&file).map_err(|e| ConfigError::Read {
            file: name.clone(),
            reason: if e.kind() == std::io::ErrorKind::InvalidData {
                "it is not UTF-8 text".to_string()
            } else {
                "it could not be read".to_string()
            },
        })?;
        let base = file.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut config = Kordlet::parse(&text, &base, &name)?;
        config.file = file;
        Ok(config)
    }

    /// Validates configuration text. `base` is the directory relative paths are resolved against; `name` is the
    /// file name used in messages.
    pub fn parse(text: &str, base: &Path, name: &str) -> Result<Kordlet, ConfigError> {
        let raw: Raw = toml::from_str(text).map_err(|e| {
            let at = e.span().map_or(0, |s| s.start).min(text.len());
            let before = &text.as_bytes()[..at];
            ConfigError::Syntax {
                file: name.to_string(),
                line: before.iter().filter(|b| **b == b'\n').count() + 1,
                column: before.iter().rev().take_while(|b| **b != b'\n').count() + 1,
                message: scrub(e.message()),
            }
        })?;
        Kordlet::validate(raw, base)
    }

    fn validate(raw: Raw, base: &Path) -> Result<Kordlet, ConfigError> {
        if let Some(schema) = raw.schema
            && schema != SCHEMA
        {
            return Err(bad("schema", format!("this build reads schema {SCHEMA}")));
        }
        let path = |key: &str, p: &Path| -> Result<PathBuf, ConfigError> {
            non_empty_path(key, p)?;
            Ok(resolve(base, p))
        };
        let server = &raw.server;
        let addr = host_addr("server", &server.host, server.port)?;
        non_empty_path("server.data_dir", &server.data_dir)?;
        let data_dir = path("server.data_dir", &server.data_dir)?;
        let run_dir = match &server.run_dir {
            Some(dir) => path("server.run_dir", dir)?,
            None => data_dir.join("run"),
        };
        let trusted_proxies = server
            .trusted_proxies
            .iter()
            .map(|p| {
                p.parse::<IpAddr>()
                    .map_err(|_| bad("server.trusted_proxies", "must list IP addresses"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let worker_listener = match &server.worker_listener {
            None => None,
            Some(l) => {
                let listener_addr = host_addr("server.worker_listener", &l.host, l.port)?;
                if listener_addr == addr && addr.port() != 0 {
                    return Err(bad(
                        "server.worker_listener",
                        "must not use the address of the public listener",
                    ));
                }
                Some(WorkerListener {
                    addr: listener_addr,
                    cert_file: path("server.worker_listener.cert_file", &l.cert_file)?,
                    key_file: path("server.worker_listener.key_file", &l.key_file)?,
                })
            }
        };
        let secrets = Secrets {
            admin_token_file: path("secrets.admin_token_file", &raw.secrets.admin_token_file)?,
            head_key_file: raw
                .secrets
                .head_key_file
                .as_deref()
                .map(|p| path("secrets.head_key_file", p))
                .transpose()?,
        };
        check_ids("workers", raw.workers.keys())?;
        check_ids("brains", raw.brains.keys())?;
        check_ids("projects", raw.projects.keys())?;
        let mut workers = BTreeMap::new();
        for (id, w) in &raw.workers {
            if let Some(projects) = &w.projects
                && projects.iter().any(|p| !identifier(p))
            {
                return Err(bad(format!("workers.{id}.projects"), "must list project identifiers"));
            }
            workers.insert(
                id.clone(),
                Worker {
                    token_file: w
                        .token_file
                        .as_deref()
                        .map(|p| path(&format!("workers.{id}.token_file"), p))
                        .transpose()?,
                    projects: w.projects.clone(),
                },
            );
        }
        let mut brains = BTreeMap::new();
        for (name, b) in &raw.brains {
            if b.scopes.iter().any(|s| s.is_empty() || s.len() > 64) {
                return Err(bad(format!("brains.{name}.scopes"), "must list scope names"));
            }
            brains.insert(
                name.clone(),
                Brain {
                    token_file: path(&format!("brains.{name}.token_file"), &b.token_file)?,
                    scopes: b.scopes.clone(),
                    projects: b.projects.clone(),
                },
            );
        }
        let auth = AuthConfig {
            enabled: raw.auth.enabled,
            rp_id: raw.auth.rp_id.clone(),
            origin: raw.auth.origin.clone(),
            rp_name: raw.auth.rp_name.clone(),
            session_days: raw.auth.session_days,
        };
        AuthSettings::new(&auth).map_err(|e| bad("auth", e.to_string()))?;
        let l = &raw.limits;
        let ranges = [
            ("limits.disk_floor_mib", l.disk_floor_mib, 1_048_576),
            ("limits.ingress_queue", l.ingress_queue as u64, 1_000_000),
            ("limits.tail_check", l.tail_check as u64, 1_000_000),
            ("limits.idem_ttl_days", l.idem_ttl_days, 3650),
        ];
        for (key, value, max) in ranges {
            let min = u64::from(key != "limits.disk_floor_mib");
            if !(min..=max).contains(&value) {
                return Err(bad(key, format!("must be between {min} and {max}")));
            }
        }
        let limits = LimitSettings {
            disk_floor_mib: l.disk_floor_mib,
            ingress_queue: l.ingress_queue,
            tail_check: l.tail_check,
            idem_ttl_days: l.idem_ttl_days,
        };
        if raw.custody.host_agent_uids.as_ref().is_some_and(Vec::is_empty) {
            return Err(bad(
                "custody.host_agent_uids",
                "lists the users agents run as here and cannot be empty; leave it unset to count the controller's own user",
            ));
        }
        if !(10..=3_600).contains(&raw.custody.turn_timeout_s) {
            return Err(bad("custody.turn_timeout_s", "must be between 10 and 3600"));
        }
        let c = &raw.custody;
        let fx_socket = match &c.fx_socket {
            Some(p) => Some(path("custody.fx_socket", p)?),
            None => None,
        };
        let fx_config = match &c.fx_config {
            Some(p) => Some(path("custody.fx_config", p)?),
            None => None,
        };
        let mut providers = BTreeMap::new();
        for (id, p) in &c.providers {
            let key = format!("custody.providers.{id}");
            p.slot
                .parse::<kordlet_secrets::Slot>()
                .map_err(|_| bad(format!("{key}.slot"), "is not a slot name"))?;
            let price = kordlet_exec::broker::Price {
                usd_per_mtok_in: p.usd_per_mtok_in,
                usd_per_mtok_out: p.usd_per_mtok_out,
            };
            if ![price.usd_per_mtok_in, price.usd_per_mtok_out]
                .iter()
                .all(|r| r.is_finite() && *r > 0.0)
            {
                return Err(bad(key, "a price is a positive number of dollars per million tokens"));
            }
            if !(p.max_spend_cap_usd.is_finite() && (0.0..=1_000.0).contains(&p.max_spend_cap_usd)) {
                return Err(bad(
                    format!("{key}.max_spend_cap_usd"),
                    "must be between 0 and 1000 dollars",
                ));
            }
            if p.models.is_empty() || p.models.iter().any(|m| m.is_empty() || m.len() > 200) {
                return Err(bad(format!("{key}.models"), "lists the model names a replay may use"));
            }
            let production = match &p.production {
                None => None,
                Some(t) => Some(production_terms(&format!("{key}.production"), t)?),
            };
            providers.insert(
                id.clone(),
                kordlet_controller::fx_sessions::ProviderTerms {
                    slot: p.slot.clone(),
                    price,
                    max_spend_cap_usd: p.max_spend_cap_usd,
                    models: p.models.clone(),
                    production,
                },
            );
        }
        let sessions = match (&c.fx_seal_key, &c.store_dir, &fx_socket) {
            (None, _, _) => None,
            (Some(hex), Some(store), Some(socket)) => Some(kordlet_controller::fx_sessions::CustodyConfig {
                fx_socket: socket.clone(),
                fx_seal_key: kordlet_secrets::seal::SealKey::from_hex(hex)
                    .ok_or_else(|| bad("custody.fx_seal_key", "is not 64 hex characters"))?,
                store_dir: path("custody.store_dir", store)?,
                providers,
            }),
            (Some(_), _, _) => {
                return Err(bad(
                    "custody.fx_seal_key",
                    "needs custody.fx_socket and custody.store_dir",
                ));
            }
        };
        let custody = Custody {
            fx_socket,
            turn_timeout: std::time::Duration::from_secs(c.turn_timeout_s),
            fx_config,
            sessions,
            host_agent_uids: c.host_agent_uids.clone(),
        };

        // The keys the deciders read, in v1's shape.
        let mut v1 = Map::new();
        let mut policies = Map::new();
        for (id, table) in &raw.projects {
            policies.insert(id.clone(), Value::Object(project(base, id, table)?));
        }
        v1.insert("projects".into(), Value::Object(policies));
        let with_token: Vec<Value> = workers
            .iter()
            .filter(|(_, w)| w.token_file.is_some())
            .map(|(id, _)| Value::String(id.clone()))
            .collect();
        v1.insert("worker_tokens".into(), Value::Array(with_token));
        let allowlists: Map<String, Value> = workers
            .iter()
            .filter_map(|(id, w)| {
                let list = w.projects.as_ref()?;
                Some((
                    id.clone(),
                    Value::Array(list.iter().cloned().map(Value::String).collect()),
                ))
            })
            .collect();
        if !allowlists.is_empty() {
            v1.insert("worker_projects".into(), Value::Object(allowlists));
        }
        for (key, value) in &raw.policy {
            let Some((_, kind)) = POLICY.iter().find(|(name, _)| name == key) else {
                return Err(bad(format!("policy.{key}"), "unknown key"));
            };
            if !kind.accepts(value) {
                return Err(bad(format!("policy.{key}"), format!("must be {}", kind.expected())));
            }
            let mut json = json_of(value, &format!("policy.{key}"))?;
            if matches!(key.as_str(), "router" | "jev") {
                resolve_key_files(base, &mut json);
            }
            if key == "model_providers" {
                if let Value::Object(providers) = &mut json {
                    for provider in providers.values_mut() {
                        resolve_key_files(base, provider);
                    }
                }
                // Checked here, so a typo stops the controller at start rather than leaving it without its model.
                kordlet_exec::apiloop::transport::ApiProviders::from_section(Some(&json))
                    .map_err(|why| bad("policy.model_providers", why))?;
            }
            if key == "model_calls" {
                // Checked here too: an allowlist or a cap the deciders cannot read would leave model calls off.
                kordlet_domain::model_call::Settings::from_section(Some(&json))
                    .map_err(|why| bad("policy.model_calls", why))?;
            }
            v1.insert(key.clone(), json);
        }
        let mut passthrough = Vec::new();
        dotted("", &raw.passthrough, &mut passthrough);
        let transcripts = kordlet_journal::retention::TranscriptRetention::parse(&raw.retention.transcripts)
            .filter(|t| !matches!(t, kordlet_journal::retention::TranscriptRetention::CompactAfterDays(n) if *n > 3650))
            .ok_or_else(|| {
                bad(
                    "retention.transcripts",
                    "must be \"keep\" or \"compact_after_days:<n>\" with n from 1 to 3650",
                )
            })?;
        let retention = kordlet_journal::retention::RetentionPolicy {
            transcripts,
            ..Default::default()
        };
        let (flags, unknown_flags) = kordlet_types::Flags::from_names(raw.flags.iter().map(String::as_str));
        Ok(Kordlet {
            flags,
            unknown_flags,
            file: PathBuf::new(),
            server: Server {
                addr,
                data_dir,
                run_dir,
                listen_beyond_loopback: server.listen_beyond_loopback,
                trusted_proxies,
                worker_listener,
            },
            secrets,
            workers,
            brains,
            auth,
            limits,
            retention,
            custody,
            passthrough,
            v1,
        })
    }

    /// The ids of the enrolled projects, sorted.
    pub fn project_ids(&self) -> Vec<String> {
        match self.v1.get("projects") {
            Some(Value::Object(map)) => map.keys().cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// The harnesses any project allows, sorted.
    pub fn harnesses(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(Value::Object(projects)) = self.v1.get("projects") {
            for policy in projects.values() {
                let listed = policy.get("allowed_harnesses").and_then(Value::as_array);
                let names: Vec<&str> = match listed {
                    Some(list) => list.iter().filter_map(Value::as_str).collect(),
                    None => HARNESSES.to_vec(),
                };
                out.extend(names.into_iter().map(String::from));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The configuration the deciders read.
    pub fn domain_config(&self) -> kordlet_domain::config::Config {
        kordlet_domain::config::Config::from_v1(&Value::Object(self.v1.clone()))
    }

    /// The configuration of the controller shell: the deciders' configuration, the run directory and the limits.
    pub fn controller_config(&self) -> kordlet_controller::Config {
        let mut config = kordlet_controller::Config::new(self.domain_config());
        config.flags = self.flags.clone();
        config.run_dir = Some(self.server.run_dir.clone());
        config.limits.disk_floor_bytes = self.limits.disk_floor_mib * 1024 * 1024;
        config.limits.ingress_queue = self.limits.ingress_queue;
        config.limits.tail_check = self.limits.tail_check;
        config.custody = self.custody.sessions.clone();
        config.fx_socket = self.custody.fx_socket.clone();
        config.retention = self.retention.clone();
        config.limits.idem_ttl_us =
            Some(i64::try_from(self.limits.idem_ttl_days * 86_400 * 1_000_000).unwrap_or(i64::MAX));
        config
    }

    /// The validated passkey settings.
    pub fn auth_settings(&self) -> Result<AuthSettings, ConfigError> {
        AuthSettings::new(&self.auth).map_err(|e| bad("auth", e.to_string()))
    }

    /// Every file the configuration refers to, in a stable order.
    pub fn secret_refs(&self) -> Vec<SecretRef> {
        let token = |key: String, path: &Path| SecretRef {
            key,
            path: path.to_path_buf(),
            kind: SecretKind::Token,
        };
        let mut out = vec![token("secrets.admin_token_file".into(), &self.secrets.admin_token_file)];
        if let Some(path) = &self.secrets.head_key_file {
            out.push(token("secrets.head_key_file".into(), path));
        }
        for (id, worker) in &self.workers {
            if let Some(path) = &worker.token_file {
                out.push(token(format!("workers.{id}.token_file"), path));
            }
        }
        for (name, brain) in &self.brains {
            out.push(token(format!("brains.{name}.token_file"), &brain.token_file));
        }
        if let Some(Value::Object(projects)) = self.v1.get("projects") {
            for (id, policy) in projects {
                if let Some(Value::String(path)) = policy.get("github_token_file") {
                    out.push(token(format!("projects.{id}.github_token_file"), Path::new(path)));
                }
            }
        }
        for name in ["router", "jev"] {
            if let Some(value) = self.v1.get(name) {
                for (key, path) in key_files(name, value) {
                    out.push(SecretRef {
                        key,
                        path,
                        kind: SecretKind::Token,
                    });
                }
            }
        }
        if let Some(Value::Object(providers)) = self.v1.get("model_providers") {
            for (id, provider) in providers {
                if let Some(Value::String(path)) = provider.get("key_file") {
                    out.push(SecretRef {
                        key: format!("policy.model_providers.{id}.key_file"),
                        path: PathBuf::from(path),
                        kind: SecretKind::Token,
                    });
                }
            }
        }
        if let Some(l) = &self.server.worker_listener {
            out.push(SecretRef {
                key: "server.worker_listener.cert_file".into(),
                path: l.cert_file.clone(),
                kind: SecretKind::Certificate,
            });
            out.push(SecretRef {
                key: "server.worker_listener.key_file".into(),
                path: l.key_file.clone(),
                kind: SecretKind::PrivateKey,
            });
        }
        out
    }

    /// Reads the bearer credentials the API needs: the administrator token, every worker token and every brain
    /// token. A file that is missing, a symlink, readable by others or malformed is an error that names its key.
    pub fn read_tokens(&self, grant: &LiveGrant) -> Result<Tokens, ConfigError> {
        let read = |key: String, path: &Path| -> Result<Secret, ConfigError> {
            kordlet_secrets::file::read_file(grant, path).map_err(|error| ConfigError::Secret { key, error })
        };
        let admin = read("secrets.admin_token_file".into(), &self.secrets.admin_token_file)?;
        let mut workers = Vec::new();
        for (id, worker) in &self.workers {
            if let Some(path) = &worker.token_file {
                workers.push((id.clone(), read(format!("workers.{id}.token_file"), path)?));
            }
        }
        let mut brains = Vec::new();
        for (name, brain) in &self.brains {
            brains.push(BrainToken {
                name: name.clone(),
                token: read(format!("brains.{name}.token_file"), &brain.token_file)?,
                scopes: brain.scopes.clone(),
                projects: brain.projects.clone(),
            });
        }
        Ok(Tokens {
            admin: Some(admin),
            workers,
            brains,
        })
    }

    /// Reads every project's GitHub token file once, as v1 does when it loads its configuration
    /// (`swarmhub/config.py:73-75`): a file that is missing, a symlink, readable by others or malformed stops the
    /// start, and the error names the project. The values are dropped at once; the controller service that uses a
    /// token reads it again when it needs it.
    pub fn check_project_tokens(&self, grant: &LiveGrant) -> Result<(), ConfigError> {
        let Some(Value::Object(projects)) = self.v1.get("projects") else {
            return Ok(());
        };
        for (id, policy) in projects {
            if let Some(Value::String(path)) = policy.get("github_token_file") {
                kordlet_secrets::file::read_file(grant, Path::new(path)).map_err(|error| ConfigError::Secret {
                    key: format!("projects.{id}.github_token_file"),
                    error,
                })?;
            }
        }
        Ok(())
    }

    /// The key that signs the journal's chain head, when the configuration names one: a private file holding at
    /// least 64 hex characters.
    pub fn head_key(&self, grant: &LiveGrant) -> Result<Option<Vec<u8>>, ConfigError> {
        let Some(path) = &self.secrets.head_key_file else {
            return Ok(None);
        };
        let key = "secrets.head_key_file".to_string();
        let secret = kordlet_secrets::file::read_file(grant, path).map_err(|error| ConfigError::Secret {
            key: key.clone(),
            error,
        })?;
        kordlet_secrets::mac::MacKey::from_secret(&secret).map_err(|error| ConfigError::Secret {
            key: key.clone(),
            error,
        })?;
        let text = secret.expose_str().ok_or(ConfigError::Secret {
            key: key.clone(),
            error: SecretError::InvalidValue,
        })?;
        let bytes = hex::decode(text.trim()).map_err(|_| ConfigError::Secret {
            key,
            error: SecretError::InvalidValue,
        })?;
        Ok(Some(bytes))
    }
}

// ------------------------------------------------------------------------- what the admin commands share

/// The directories an admin command works on.
#[derive(Debug, Clone)]
pub struct Target {
    pub config: Option<Kordlet>,
    pub data_dir: PathBuf,
    pub run_dir: PathBuf,
}

/// Adds `--config`, `--data-dir` and `--run-dir` to an admin command.
pub fn target_args(command: Command) -> Command {
    command
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml; its data and run directories are used"),
        )
        .arg(
            Arg::new("data-dir")
                .long("data-dir")
                .value_name("DIR")
                .help("The controller's data directory (overrides the configuration)"),
        )
        .arg(
            Arg::new("run-dir")
                .long("run-dir")
                .value_name("DIR")
                .help("The directory of the admin socket (overrides the configuration)"),
        )
}

/// The target a command line names: the configuration, with `--data-dir` and `--run-dir` taking precedence.
pub fn target(matches: &ArgMatches) -> Result<Target, ConfigError> {
    let config = match matches.get_one::<String>("config") {
        Some(path) => Some(Kordlet::load(Path::new(path))?),
        None => None,
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let flag = |name: &str| matches.get_one::<String>(name).map(|p| resolve(&cwd, Path::new(p)));
    let data_dir = flag("data-dir")
        .or_else(|| config.as_ref().map(|c| c.server.data_dir.clone()))
        .ok_or_else(|| bad("--data-dir", "give --config or --data-dir"))?;
    let run_dir = flag("run-dir")
        .or_else(|| config.as_ref().map(|c| c.server.run_dir.clone()))
        .unwrap_or_else(|| data_dir.join("run"));
    Ok(Target {
        config,
        data_dir,
        run_dir,
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use serde_json::json;

    use super::*;

    /// An absolute path on this platform.
    fn abs(rest: &str) -> PathBuf {
        Path::new(if cfg!(windows) { "C:\\" } else { "/" }).join(rest)
    }

    /// A path as a TOML basic string.
    fn q(path: &Path) -> String {
        format!("{:?}", path.to_str().expect("UTF-8 path"))
    }

    fn base() -> PathBuf {
        abs("etc/kordlet")
    }

    fn parse(text: &str) -> Result<Kordlet, ConfigError> {
        Kordlet::parse(text, &base(), "kordlet.toml")
    }

    fn minimal() -> String {
        "[secrets]\nadmin_token_file = \"keys/admin.key\"\n".to_string()
    }

    fn rejected(text: &str) -> ConfigError {
        parse(text).expect_err("the configuration is refused")
    }

    fn key_of(error: &ConfigError) -> String {
        match error {
            ConfigError::Invalid { key, .. } => key.clone(),
            other => panic!("not a rule violation: {other}"),
        }
    }

    #[test]
    fn flags_are_off_by_default_and_a_newer_releases_flag_is_ignored() {
        let c = parse(&minimal()).expect("parses");
        assert_eq!(c.controller_config().flags, kordlet_types::Flags::none());
        let text = format!(
            "flags = [\"waits_stops\", \"time_ledger\", \"a_future_flag\"]\n{}",
            minimal()
        );
        let c = parse(&text).expect("parses");
        let flags = c.controller_config().flags;
        assert!(flags.on(kordlet_types::Flag::WaitsStops) && flags.on(kordlet_types::Flag::TimeLedger));
        assert!(!flags.on(kordlet_types::Flag::LinkV2));
        assert_eq!(c.unknown_flags, ["a_future_flag"]);
    }

    #[test]
    fn the_smallest_configuration_gets_v1_defaults() {
        let c = parse(&minimal()).expect("parses");
        assert_eq!(c.server.addr, "127.0.0.1:8787".parse().unwrap());
        assert_eq!(c.server.data_dir, base().join("data"));
        assert_eq!(c.server.run_dir, base().join("data").join("run"));
        assert!(c.server.worker_listener.is_none() && !c.server.listen_beyond_loopback);
        assert!(c.server.trusted_proxies.is_empty());
        assert_eq!(c.secrets.admin_token_file, base().join("keys/admin.key"));
        assert_eq!(c.limits.disk_floor_mib, 1024);
        assert!(c.auth.enabled && c.auth.rp_id.is_empty());
        assert_eq!(c.domain_config().projects.len(), 0);
    }

    // Without `[custody]` no brokered turn is relayed; with it the custody process's socket is resolved like every
    // path, and a turn timeout out of range is refused.
    #[test]
    fn the_custody_section_names_the_fx_socket_and_bounds_a_turn() {
        let none = parse(&minimal()).expect("parses");
        assert_eq!(none.custody.fx_socket, None);
        assert_eq!(none.custody.turn_timeout, std::time::Duration::from_secs(300));
        let c = parse(&format!(
            "{}[custody]\nfx_socket = \"run/fx.sock\"\nturn_timeout_s = 120\n",
            minimal()
        ))
        .expect("parses");
        assert_eq!(c.custody.fx_socket, Some(base().join("run/fx.sock")));
        assert_eq!(c.custody.turn_timeout, std::time::Duration::from_secs(120));
        for bad in ["turn_timeout_s = 5\n", "turn_timeout_s = 7200\n", "key_file = \"k\"\n"] {
            assert!(parse(&format!("{}[custody]\n{bad}", minimal())).is_err(), "{bad}");
        }
        assert_eq!(c.custody.sessions, None, "no replay sessions without fx's key");
        let key = kordlet_secrets::seal::OpenKey::from_bytes([5; 32]).seal_key().to_hex();
        let full = format!(
            "{}[custody]\nfx_socket = \"run/fx.sock\"\nfx_config = \"fx.toml\"\nfx_seal_key = \"{key}\"\n\
             store_dir = \"custody\"\n[custody.providers.p]\nslot = \"metered/p\"\nusd_per_mtok_in = 0.5\n\
             usd_per_mtok_out = 2.0\nmax_spend_cap_usd = 5.0\nmodels = [\"small\"]\n",
            minimal()
        );
        let c = parse(&full).expect("parses");
        assert_eq!(c.custody.fx_config, Some(base().join("fx.toml")));
        let sessions = c.custody.sessions.clone().unwrap();
        assert_eq!(sessions.fx_socket, base().join("run/fx.sock"));
        assert_eq!(sessions.store_dir, base().join("custody"));
        assert_eq!(sessions.providers["p"].slot, "metered/p");
        assert_eq!(sessions.providers["p"].max_spend_cap_usd, 5.0);
        assert_eq!(sessions.providers["p"].models, vec!["small".to_string()]);
        assert_eq!(c.controller_config().custody, Some(sessions));
        for bad in [
            full.replace(&key, "nothex"),
            full.replace("usd_per_mtok_in = 0.5", "usd_per_mtok_in = 0.0"),
            full.replace("max_spend_cap_usd = 5.0", "max_spend_cap_usd = -1.0"),
            full.replace("max_spend_cap_usd = 5.0\n", ""),
            full.replace("models = [\"small\"]", "models = []"),
            full.replace("slot = \"metered/p\"", "slot = \"../p\""),
            full.replace("store_dir = \"custody\"\n", ""),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    // P5-04: a custody provider carries production turns only with its production table, which names the account
    // its spend is recorded against; the caps default to $5 a step and $25 a card run, 60 turns an attempt, and no
    // day or month cap of its own. Bad values are refused at load.
    #[test]
    fn a_custody_providers_production_terms_are_off_by_default_and_checked() {
        let key = kordlet_secrets::seal::OpenKey::from_bytes([5; 32]).seal_key().to_hex();
        let full = format!(
            "{}[custody]\nfx_socket = \"run/fx.sock\"\nfx_seal_key = \"{key}\"\nstore_dir = \"custody\"\n\
             [custody.providers.p]\nslot = \"metered/p\"\nusd_per_mtok_in = 0.5\nusd_per_mtok_out = 2.0\n\
             max_spend_cap_usd = 5.0\nmodels = [\"small\"]\n",
            minimal()
        );
        let off = parse(&full).expect("parses");
        assert_eq!(off.custody.sessions.unwrap().providers["p"].production, None);
        let on = format!("{full}[custody.providers.p.production]\naccount = \"metered-p\"\n");
        let c = parse(&on).expect("parses");
        let terms = c.custody.sessions.unwrap().providers["p"].production.clone().unwrap();
        assert_eq!(
            terms,
            kordlet_controller::fx_sessions::ProductionTerms {
                account: "metered-p".into(),
                step_cap_usd: 5.0,
                card_cap_usd: 25.0,
                day_cap_usd: None,
                month_cap_usd: None,
                max_turns: 60,
            }
        );
        let set = format!(
            "{on}step_cap_usd = 1.5\ncard_cap_usd = 10.0\nday_cap_usd = 20.0\nmonth_cap_usd = 200.0\nmax_turns = 30\n"
        );
        let terms = parse(&set).unwrap().custody.sessions.unwrap().providers["p"]
            .production
            .clone()
            .unwrap();
        assert_eq!(
            (
                terms.step_cap_usd,
                terms.card_cap_usd,
                terms.day_cap_usd,
                terms.month_cap_usd,
                terms.max_turns
            ),
            (1.5, 10.0, Some(20.0), Some(200.0), 30)
        );
        for bad in [
            format!("{full}[custody.providers.p.production]\nstep_cap_usd = 1.0\n"),
            on.replace("account = \"metered-p\"", "account = \"\""),
            format!("{on}step_cap_usd = -1.0\n"),
            format!("{on}max_turns = 0\n"),
            format!("{on}max_turns = 61\n"),
            format!("{on}surprise = 1\n"),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_secret_section_is_required() {
        assert!(matches!(rejected("[server]\nport = 1\n"), ConfigError::Syntax { .. }));
    }

    #[test]
    fn an_unknown_key_is_refused_at_its_place() {
        for (text, expected) in [
            ("surprise = 1\n[secrets]\nadmin_token_file = \"a\"\n", "unknown field"),
            ("[secrets]\nadmin_token_file = \"a\"\nextra = 1\n", "unknown field"),
            (
                "[server]\nprot = 1\n[secrets]\nadmin_token_file = \"a\"\n",
                "unknown field",
            ),
            (
                "[server.worker_listener]\nhost = \"::1\"\nport = 1\ncert_file = \"c\"\nkey_file = \"k\"\nx = 1\n[secrets]\nadmin_token_file = \"a\"\n",
                "unknown field",
            ),
            ("[auth]\nrp = 1\n[secrets]\nadmin_token_file = \"a\"\n", "unknown field"),
            (
                "[limits]\nspeed = 1\n[secrets]\nadmin_token_file = \"a\"\n",
                "unknown field",
            ),
            (
                "[workers.w]\nroot = \"x\"\n[secrets]\nadmin_token_file = \"a\"\n",
                "unknown field",
            ),
            (
                "[brains.b]\ntoken_file = \"x\"\nscope = []\n[secrets]\nadmin_token_file = \"a\"\n",
                "unknown field",
            ),
        ] {
            let error = rejected(text);
            let ConfigError::Syntax { message, line, .. } = &error else {
                panic!("expected a syntax error for {text:?}: {error}");
            };
            assert!(message.contains(expected), "{message}");
            assert!(*line >= 1);
        }
    }

    #[test]
    fn unknown_policy_and_project_keys_name_their_place() {
        let error = rejected(&format!("{}[policy]\nrouterr = {{}}\n", minimal()));
        assert_eq!(key_of(&error), "policy.routerr");
        let error = rejected(&format!(
            "{}[projects.demo]\nauthorization = \"x\"\nmerge_polcy = \"never\"\n",
            minimal()
        ));
        assert_eq!(key_of(&error), "projects.demo.merge_polcy");
        assert!(error.to_string().contains("[passthrough]"));
    }

    #[test]
    fn the_passthrough_table_is_kept_and_never_read() {
        let c = parse(&format!(
            "{}[passthrough]\nfuture = 1\n[passthrough.projects.demo]\nodd = true\n",
            minimal()
        ))
        .expect("parses");
        assert_eq!(c.passthrough, ["future", "projects.demo.odd"]);
        assert!(c.domain_config().get("future").is_none());
    }

    #[test]
    fn a_wrong_schema_version_is_refused() {
        let error = rejected(&format!("schema = 2\n{}", minimal()));
        assert_eq!(key_of(&error), "schema");
        parse(&format!("schema = 1\n{}", minimal())).expect("schema 1 is read");
    }

    #[test]
    fn addresses_and_listeners_are_checked() {
        for host in ["not an address", "example.com"] {
            let error = rejected(&format!("[server]\nhost = \"{host}\"\n{}", minimal()));
            assert_eq!(key_of(&error), "server.host");
        }
        let c = parse(&format!("[server]\nhost = \"localhost\"\nport = 0\n{}", minimal())).expect("parses");
        assert_eq!(c.server.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        let same = "[server]\nport = 9000\n[server.worker_listener]\nhost = \"127.0.0.1\"\nport = 9000\ncert_file = \"c\"\nkey_file = \"k\"\n";
        assert_eq!(
            key_of(&rejected(&format!("{same}{}", minimal()))),
            "server.worker_listener"
        );
        let proxies = rejected(&format!("[server]\ntrusted_proxies = [\"nope\"]\n{}", minimal()));
        assert_eq!(key_of(&proxies), "server.trusted_proxies");
        let ok = parse(&format!(
            "[server]\ntrusted_proxies = [\"127.0.0.1\", \"::1\"]\nrun_dir = \"../run\"\n{}",
            minimal()
        ))
        .expect("parses");
        assert_eq!(ok.server.trusted_proxies.len(), 2);
        assert_eq!(ok.server.run_dir, abs("etc/run"), "dot-dot folds lexically");
    }

    #[test]
    fn paths_follow_the_directory_of_the_file() {
        let c = parse(&format!(
            "[server]\ndata_dir = {}\n[secrets]\nadmin_token_file = \"./keys/../keys/a.key\"\nhead_key_file = {}\n",
            q(&abs("var/lib/k")),
            q(&abs("abs/h.key"))
        ))
        .expect("parses");
        assert_eq!(c.server.data_dir, abs("var/lib/k"));
        assert_eq!(c.secrets.admin_token_file, base().join("keys/a.key"));
        assert_eq!(c.secrets.head_key_file.as_deref(), Some(abs("abs/h.key").as_path()));
        assert_eq!(
            key_of(&rejected("[secrets]\nadmin_token_file = \"\"\n")),
            "secrets.admin_token_file"
        );
    }

    #[test]
    fn identifiers_follow_v1() {
        for id in ["a", "worker-1", "x.y_z", &"a".repeat(96)] {
            assert!(identifier(id), "{id}");
        }
        for id in ["", "-a", ".a", "a b", "a/b", &"a".repeat(97)] {
            assert!(!identifier(id), "{id}");
        }
        let error = rejected(&format!("{}[workers.\"bad id\"]\n", minimal()));
        assert_eq!(key_of(&error), "workers.bad id");
        let error = rejected(&format!("{}[workers.w1]\nprojects = [\"no good\"]\n", minimal()));
        assert_eq!(key_of(&error), "workers.w1.projects");
    }

    #[test]
    fn workers_and_brains_become_the_v1_shapes_without_token_paths() {
        let c = parse(&format!(
            "{}[workers.w1]\ntoken_file = \"keys/w1.key\"\nprojects = [\"demo\"]\n[workers.w2]\nprojects = []\n\
             [brains.planner]\ntoken_file = \"keys/p.key\"\nscopes = [\"runs:read\"]\nprojects = [\"demo\"]\n",
            minimal()
        ))
        .expect("parses");
        let domain = c.domain_config();
        assert_eq!(domain.get("worker_tokens"), Some(&json!(["w1"])));
        assert_eq!(domain.get("worker_projects"), Some(&json!({"w1": ["demo"], "w2": []})));
        let text = format!("{:?}", domain.v1);
        assert!(!text.contains("keys/"), "no token path reaches the deciders: {text}");
        assert_eq!(c.brains["planner"].scopes, ["runs:read"]);
        let refs: Vec<String> = c.secret_refs().into_iter().map(|r| r.key).collect();
        assert_eq!(
            refs,
            [
                "secrets.admin_token_file",
                "workers.w1.token_file",
                "brains.planner.token_file"
            ]
        );
    }

    #[test]
    fn auth_settings_are_validated_as_v1_validates_them() {
        let ok = parse(&format!(
            "{}[auth]\nrp_id = \"example.com\"\norigin = \"https://hub.example.com\"\nsession_days = 7\n",
            minimal()
        ))
        .expect("parses");
        assert!(ok.auth_settings().expect("valid").enabled);
        let error = rejected(&format!(
            "{}[auth]\nrp_id = \"example.com\"\norigin = \"http://hub.example.com\"\n",
            minimal()
        ));
        assert_eq!(key_of(&error), "auth");
        assert_eq!(
            key_of(&rejected(&format!("{}[auth]\nsession_days = 91\n", minimal()))),
            "auth"
        );
    }

    #[test]
    fn limits_map_onto_the_controller_shell() {
        let c = parse(&format!(
            "{}[limits]\ndisk_floor_mib = 2048\ningress_queue = 10\ntail_check = 5\nidem_ttl_days = 2\n",
            minimal()
        ))
        .expect("parses");
        let shell = c.controller_config();
        assert_eq!(shell.limits.disk_floor_bytes, 2048 * 1024 * 1024);
        assert_eq!(shell.limits.ingress_queue, 10);
        assert_eq!(shell.limits.tail_check, 5);
        assert_eq!(shell.limits.idem_ttl_us, Some(2 * 86_400 * 1_000_000));
        assert_eq!(shell.run_dir.as_deref(), Some(c.server.run_dir.as_path()));
        assert_eq!(
            parse(&minimal()).unwrap().controller_config().limits.disk_floor_bytes,
            1 << 30
        );
        for text in [
            "disk_floor_mib = 2000000",
            "ingress_queue = 0",
            "tail_check = 0",
            "idem_ttl_days = 4000",
        ] {
            assert!(
                key_of(&rejected(&format!("{}[limits]\n{text}\n", minimal()))).starts_with("limits."),
                "{text}"
            );
        }
    }

    // Transcripts are kept in full unless the owner sets a compaction window, which reaches the controller as it is;
    // anything else is refused by name, without the value.
    #[test]
    fn the_transcript_retention_is_the_owners_choice_and_keep_by_default() {
        use kordlet_journal::retention::TranscriptRetention;
        let keep = parse(&minimal()).unwrap();
        assert_eq!(keep.retention.transcripts, TranscriptRetention::Keep);
        assert_eq!(
            keep.controller_config().retention.transcripts,
            TranscriptRetention::Keep
        );
        let explicit = parse(&format!("{}[retention]\ntranscripts = \"keep\"\n", minimal())).unwrap();
        assert_eq!(explicit.retention.transcripts, TranscriptRetention::Keep);
        let compact = parse(&format!(
            "{}[retention]\ntranscripts = \"compact_after_days:45\"\n",
            minimal()
        ))
        .unwrap();
        assert_eq!(
            compact.controller_config().retention.transcripts,
            TranscriptRetention::CompactAfterDays(45)
        );
        for text in [
            "transcripts = \"compact_after_days:0\"",
            "transcripts = \"compact_after_days:4000\"",
            "transcripts = \"delete\"",
        ] {
            let key = key_of(&rejected(&format!("{}[retention]\n{text}\n", minimal())));
            assert_eq!(key, "retention.transcripts", "{text}");
        }
        for text in ["transcripts = 30", "keep_days = 3"] {
            rejected(&format!("{}[retention]\n{text}\n", minimal()));
        }
    }

    #[test]
    fn a_project_may_allow_the_omp_and_paseo_harnesses_by_name() {
        let project = |list: &str| {
            format!(
                "{}[projects.demo]\nauthorization = \"x\"\nallowed_harnesses = {list}\n",
                minimal()
            )
        };
        let ok = parse(&project("[\"claude\", \"paseo\"]")).expect("paseo is a known harness");
        let policy = ok.domain_config().project("demo").cloned().expect("enrolled");
        assert_eq!(policy["allowed_harnesses"], serde_json::json!(["claude", "paseo"]));
        assert!(parse(&project("[\"omp\"]")).is_ok());
        let refused = rejected(&project("[\"paseo-x\"]"));
        assert_eq!(key_of(&refused), "projects.demo.allowed_harnesses");
        assert!(refused.to_string().contains("paseo"), "{refused}");
    }

    #[test]
    fn project_rules_are_v1s() {
        let project = |body: &str| format!("{}[projects.demo]\n{body}\n", minimal());
        let key = |body: &str| key_of(&rejected(&project(body)));
        assert_eq!(key("max_attempts = 2"), "projects.demo.authorization");
        assert_eq!(key("authorization = \"  \""), "projects.demo.authorization");
        assert_eq!(
            key("authorization = \"x\"\ncompletion_action = \"publish\""),
            "projects.demo.completion_action"
        );
        assert_eq!(
            key("authorization = \"x\"\nstage_workers = { review = \"w\", shipit = \"w\" }"),
            "projects.demo.stage_workers"
        );
        assert_eq!(
            key("authorization = \"x\"\nstage_workers = { review = \"not valid\" }"),
            "projects.demo.stage_workers"
        );
        assert_eq!(
            key("authorization = \"x\"\ntest_commands = [[\"ok\"], []]"),
            "projects.demo.test_commands"
        );
        assert_eq!(
            key("authorization = \"x\"\ndeploy_commands = \"make\""),
            "projects.demo.deploy_commands"
        );
        assert_eq!(
            key("authorization = \"x\"\nmerge_commands = [[\"a\\u0000b\"]]"),
            "projects.demo.merge_commands"
        );
        assert_eq!(
            key("authorization = \"x\"\nallowed_harnesses = [\"gemini\"]"),
            "projects.demo.allowed_harnesses"
        );
        assert_eq!(
            key("authorization = \"x\"\nauto_deploy = true\ntest_commands = [[\"t\"]]"),
            "projects.demo.auto_deploy"
        );
        let ok = parse(&project(
            "authorization = \"Fixture scope\"\nauto_deploy = true\ntest_commands = [[\"t\"]]\ndeploy_commands = [[\"d\"]]\n\
             health_url = \"http://127.0.0.1/h\"\ncompletion_action = \"deploy\"\nstage_workers = { review = \"w\" }\n\
             allowed_harnesses = [\"codex\"]\nmax_attempts = 2",
        ))
        .expect("a valid project");
        assert_eq!(ok.project_ids(), ["demo"]);
        assert_eq!(ok.harnesses(), ["codex"]);
        let policy = ok.domain_config().project("demo").cloned().expect("enrolled");
        assert_eq!(policy["max_attempts"], json!(2));
        assert_eq!(policy["test_commands"], json!([["t"]]));
    }

    #[test]
    fn credential_paths_a_service_reads_stay_absolute_and_are_listed() {
        let c = parse(&format!(
            "{}[policy.router]\nprovider = \"deterministic\"\nkey_file = \"keys/r.key\"\n\
             [policy.router.endpoint_options.\"https://example.com/x\"]\nkey_file = \"keys/e.key\"\n\
             [projects.demo]\nauthorization = \"x\"\ngithub_token_file = \"keys/gh.key\"\n",
            minimal()
        ))
        .expect("parses");
        let domain = c.domain_config();
        let router = domain.get("router").expect("router");
        assert_eq!(router["key_file"], json!(base().join("keys/r.key").to_string_lossy()));
        assert_eq!(
            domain.project("demo").unwrap()["github_token_file"],
            json!(base().join("keys/gh.key").to_string_lossy())
        );
        let keys: Vec<String> = c.secret_refs().into_iter().map(|r| r.key).collect();
        assert!(
            keys.contains(&"projects.demo.github_token_file".to_string()),
            "{keys:?}"
        );
        assert!(keys.contains(&"policy.router.key_file".to_string()), "{keys:?}");
        assert!(
            keys.contains(&"policy.router.endpoint_options.https://example.com/x.key_file".to_string()),
            "{keys:?}"
        );
    }

    // `[policy.model_providers.<id>]` names the API-loop providers the controller's background roles use: each
    // `key_file` is made absolute and listed for `doctor`, and an entry that does not parse stops the load with its
    // place, never its value.
    #[test]
    fn model_providers_are_checked_their_key_files_absolute_and_listed() {
        let c = parse(&format!(
            "{}[policy.model_providers.hosted]\npreset = \"anthropic-api\"\nendpoint = \"https://api.example.com\"\n\
             model = \"m\"\nkey_file = \"keys/hosted.key\"\nroles_allowed = [\"consolidator\"]\n",
            minimal()
        ))
        .expect("parses");
        let providers = c.domain_config().get("model_providers").cloned().expect("kept");
        assert_eq!(
            providers["hosted"]["key_file"],
            json!(base().join("keys/hosted.key").to_string_lossy())
        );
        let keys: Vec<String> = c.secret_refs().into_iter().map(|r| r.key).collect();
        assert!(
            keys.contains(&"policy.model_providers.hosted.key_file".to_string()),
            "{keys:?}"
        );
        let error = rejected(&format!(
            "{}[policy.model_providers.hosted]\npreset = \"anthropic-api\"\nendpoint = \"http://api.example.com\"\n\
             model = \"m\"\nkey_file = \"keys/hosted.key\"\nroles_allowed = [\"consolidator\"]\n",
            minimal()
        ));
        assert_eq!(key_of(&error), "policy.model_providers");
        assert!(!error.to_string().contains("api.example.com"), "{error}");
    }

    // `[policy.model_calls]` (model calls on a worker's harness login) is kept for the deciders, and a section they
    // could not read (no allowlist, a cap out of range) stops the load with its place.
    #[test]
    fn model_calls_are_kept_and_checked_at_load() {
        let c = parse(&format!(
            "{}[policy.model_calls]\nworkers = [\"w1\"]\ncontroller_machine = \"ctl\"\nmax_per_hour = 5\n",
            minimal()
        ))
        .expect("parses");
        let settings = kordlet_domain::model_call::Settings::of(&c.domain_config()).expect("kept");
        assert_eq!((settings.workers, settings.max_per_hour), (vec!["w1".to_string()], 5));
        for bad in [
            "[policy.model_calls]\ncontroller_machine = \"ctl\"\n",
            "[policy.model_calls]\nworkers = [\"w1\"]\ncontroller_machine = \"ctl\"\nmax_concurrent = 99\n",
        ] {
            let error = rejected(&format!("{}{bad}", minimal()));
            assert_eq!(key_of(&error), "policy.model_calls", "{bad}");
        }
    }

    // `SteerLimit` reads its cap from `[policy] steer_limit`: before, the key was unknown, so the controller refused to
    // start on the one configuration the flag exists for. A whole number reaches the deciders; anything else is refused.
    #[test]
    fn the_steer_limit_is_a_policy_key_the_deciders_read() {
        let c = parse(&format!("{}[policy]\nsteer_limit = 25\n", minimal())).expect("parses");
        let d = c.domain_config();
        let on = kordlet_types::Flags::from_iter([kordlet_types::Flag::SteerLimit]);
        assert_eq!(kordlet_domain::config::steer_limit(&on, &d), 25);
        assert_eq!(
            kordlet_domain::config::steer_limit(&kordlet_types::Flags::default(), &d),
            kordlet_domain::config::V1_STEER_LIMIT
        );
        // REVIEW-FIXES-02: zero and negative caps were accepted, then clamped to 1 or dropped for v1's 10 in silence by
        // the deciders, and a cap past 100 was cut to 100; each is now refused at load with its place.
        let top = format!("{}[policy]\nsteer_limit = 100\n", minimal());
        assert_eq!(
            kordlet_domain::config::steer_limit(&on, &parse(&top).expect("parses").domain_config()),
            100
        );
        let one = format!("{}[policy]\nsteer_limit = 1\n", minimal());
        assert!(parse(&one).is_ok());
        for bad in [
            "steer_limit = 2.5",
            "steer_limit = \"25\"",
            "steer_limit = 0",
            "steer_limit = -3",
            "steer_limit = 101",
        ] {
            assert_eq!(
                key_of(&rejected(&format!("{}[policy]\n{bad}\n", minimal()))),
                "policy.steer_limit",
                "{bad}"
            );
        }
    }

    #[test]
    fn policy_values_are_checked_for_their_kind_and_kept_verbatim() {
        let c = parse(&format!(
            "{}[policy]\nevidence_answer_workers = [\"w1\"]\ndefault_project = \"demo\"\nmin_free_disk_gb = 40\n\
             release = \"abc\"\n[policy.session_history]\nanswer_workers = [\"w1\"]\n[policy.hub_intake]\ninterval_s = 30\n",
            minimal()
        ))
        .expect("parses");
        let d = c.domain_config();
        assert_eq!(d.get("evidence_answer_workers"), Some(&json!(["w1"])));
        assert_eq!(d.get("default_project"), Some(&json!("demo")));
        assert_eq!(d.get("min_free_disk_gb"), Some(&json!(40)));
        assert_eq!(d.get("session_history"), Some(&json!({"answer_workers": ["w1"]})));
        assert_eq!(d.get("hub_intake"), Some(&json!({"interval_s": 30})));
        for text in [
            "router = \"https://example.com\"",
            "evidence_answer_workers = [1]",
            "default_project = 3",
            "session_history = []",
        ] {
            assert!(
                key_of(&rejected(&format!("{}[policy]\n{text}\n", minimal()))).starts_with("policy."),
                "{text}"
            );
        }
        let when = rejected(&format!("{}[policy.usage]\nwhen = 1979-05-27T07:32:00Z\n", minimal()));
        assert_eq!(key_of(&when), "policy.usage.when");
    }

    #[test]
    fn no_error_repeats_a_value_from_the_file() {
        const CANARY: &str = "CANARY-pasted-token-0123456789";
        for text in [
            format!("[server]\nport = \"{CANARY}\"\n{}", minimal()),
            format!("[secrets]\nadmin_token_file = \"{CANARY}\"\nextra = \"{CANARY}\"\n"),
            format!("{}[auth]\nenabled = \"{CANARY}\"\n", minimal()),
            format!("{}[limits]\ndisk_floor_mib = \"{CANARY}\"\n", minimal()),
            format!(
                "{}[projects.demo]\nauthorization = \"x\"\ncompletion_action = \"{CANARY}\"\n",
                minimal()
            ),
            format!("{}[server]\nhost = \"{CANARY}\"\n", minimal()),
            format!("{}[policy]\nrouter = \"{CANARY}\"\n", minimal()),
            format!(
                "{}[projects.demo]\nauthorization = \"{CANARY}\"\ntest_commands = \"{CANARY}\"\n",
                minimal()
            ),
            format!("{}[workers.w]\nprojects = [\"{CANARY} \"]\n", minimal()),
            format!("not toml = \"{CANARY}\"\n"),
        ] {
            let error = rejected(&text).to_string();
            assert!(!error.contains(CANARY), "{error}");
        }
    }

    #[test]
    fn a_syntax_error_reports_its_position() {
        let error = rejected("[secrets]\nadmin_token_file = \"a\"\n[server\n");
        let ConfigError::Syntax { line, column, file, .. } = error else {
            panic!("a syntax error");
        };
        assert_eq!((file.as_str(), line), ("kordlet.toml", 3));
        assert!(column >= 1);
    }

    #[test]
    fn the_scrubber_replaces_quoted_text_only() {
        assert_eq!(
            scrub("invalid type: string \"abc\", expected a boolean"),
            "invalid type: string \"…\", expected a boolean"
        );
        assert_eq!(
            scrub("unknown field `x`, expected `y`"),
            "unknown field `x`, expected `y`"
        );
        assert_eq!(scrub("a \"b\" c \"d\""), "a \"…\" c \"…\"");
    }

    fn write_secret(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        path
    }

    #[test]
    fn loading_a_file_resolves_against_its_directory_and_reads_no_secret() {
        let dir = tempfile::tempdir().expect("temp dir");
        let text = "[secrets]\nadmin_token_file = \"keys/admin.key\"\n[workers.w1]\ntoken_file = \"keys/w1.key\"\n";
        let file = dir.path().join("kordlet.toml");
        std::fs::write(&file, text).expect("write");
        let c = Kordlet::load(&file).expect("loads although no secret file exists");
        let root = dir.path().to_path_buf();
        assert_eq!(c.secrets.admin_token_file, root.join("keys/admin.key"));
        assert_eq!(c.file, root.join("kordlet.toml"));
        let missing = Kordlet::load(&dir.path().join("none.toml")).unwrap_err();
        assert_eq!(missing.to_string(), "cannot read none.toml: no such file");
        assert!(Kordlet::load(dir.path()).is_err(), "a directory is not a configuration");
    }

    #[test]
    fn tokens_are_read_with_a_grant_and_refused_when_unsafe() {
        let dir = tempfile::tempdir().expect("temp dir");
        let keys = dir.path().join("keys");
        std::fs::create_dir(&keys).expect("keys dir");
        write_secret(&keys, "admin.key", "admin-token-of-the-config-test-0123456789\n");
        write_secret(&keys, "w1.key", "worker-token-of-the-config-test-0123456789\n");
        write_secret(&keys, "p.key", "brain-token-of-the-config-test-0123456789\n");
        let text = "[secrets]\nadmin_token_file = \"keys/admin.key\"\n[workers.w1]\ntoken_file = \"keys/w1.key\"\n\
                    [workers.w2]\nprojects = [\"demo\"]\n[brains.p]\ntoken_file = \"keys/p.key\"\nscopes = [\"runs:read\"]\n";
        let c = Kordlet::parse(text, dir.path(), "kordlet.toml").expect("parses");
        let grant = kordlet_testkit::sut::test_grant();
        let tokens = c.read_tokens(&grant).expect("tokens");
        assert_eq!(
            tokens.admin.as_ref().and_then(|s| s.expose_str()),
            Some("admin-token-of-the-config-test-0123456789")
        );
        assert_eq!(
            tokens.workers.len(),
            1,
            "a worker without a token file has no credential"
        );
        assert_eq!(tokens.brains[0].name, "p");
        assert!(
            !format!("{tokens:?}").contains("config-test-0123456789"),
            "tokens never print"
        );
        write_secret(&keys, "w1.key", "short\n");
        let error = c.read_tokens(&grant).unwrap_err();
        assert_eq!(error.to_string(), "workers.w1.token_file: Invalid secret file");
        std::fs::remove_file(keys.join("w1.key")).expect("remove");
        let error = c.read_tokens(&grant).unwrap_err();
        assert_eq!(error.to_string(), "workers.w1.token_file: Secret not found");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_secret(&keys, "w1.key", "worker-token-of-the-config-test-0123456789\n");
            std::fs::set_permissions(keys.join("w1.key"), std::fs::Permissions::from_mode(0o644)).expect("chmod");
            let error = c.read_tokens(&grant).unwrap_err();
            assert_eq!(
                error.to_string(),
                "workers.w1.token_file: Secret file must be private (chmod 600)"
            );
            std::fs::remove_file(keys.join("w1.key")).expect("remove");
            std::os::unix::fs::symlink(keys.join("p.key"), keys.join("w1.key")).expect("symlink");
            let error = c.read_tokens(&grant).unwrap_err();
            assert_eq!(
                error.to_string(),
                "workers.w1.token_file: Secret must be a regular file"
            );
        }
    }

    #[test]
    fn a_project_github_token_is_checked_at_start_as_v1_checks_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let text = "[secrets]\nadmin_token_file = \"a\"\n[projects.demo]\nauthorization = \"x\"\ngithub_token_file = \"gh.key\"\n";
        let c = Kordlet::parse(text, dir.path(), "kordlet.toml").expect("parses");
        let grant = kordlet_testkit::sut::test_grant();
        let error = c.check_project_tokens(&grant).unwrap_err();
        assert_eq!(error.to_string(), "projects.demo.github_token_file: Secret not found");
        write_secret(dir.path(), "gh.key", "a-github-token-of-the-test-0123456789\n");
        c.check_project_tokens(&grant).expect("a private token file passes");
        write_secret(dir.path(), "gh.key", "short\n");
        assert!(c.check_project_tokens(&grant).is_err());
        let none = Kordlet::parse(&minimal(), dir.path(), "kordlet.toml").expect("parses");
        none.check_project_tokens(&grant).expect("no project, no token");
    }

    #[test]
    fn the_head_key_must_be_hex_of_at_least_32_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let text = "[secrets]\nadmin_token_file = \"a\"\nhead_key_file = \"head.key\"\n";
        let c = Kordlet::parse(text, dir.path(), "kordlet.toml").expect("parses");
        let grant = kordlet_testkit::sut::test_grant();
        assert!(c.head_key(&grant).is_err(), "the file is missing");
        write_secret(dir.path(), "head.key", &format!("{}\n", "ab".repeat(32)));
        assert_eq!(c.head_key(&grant).expect("key"), Some(vec![0xab; 32]));
        write_secret(dir.path(), "head.key", &format!("{}\n", "ab".repeat(8)));
        assert!(c.head_key(&grant).is_err(), "too short");
        write_secret(dir.path(), "head.key", &format!("{}\n", "xy".repeat(32)));
        assert!(c.head_key(&grant).is_err(), "not hex");
        let none = Kordlet::parse(&minimal(), dir.path(), "kordlet.toml").expect("parses");
        assert_eq!(none.head_key(&grant).expect("none"), None);
    }

    #[test]
    fn the_target_of_an_admin_command_comes_from_the_flags_or_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("kordlet.toml");
        std::fs::write(
            &file,
            "[server]\ndata_dir = \"state\"\n[secrets]\nadmin_token_file = \"a\"\n",
        )
        .expect("write");
        let root = dir.path().to_path_buf();
        let command = || target_args(Command::new("x"));
        let t = target(&command().get_matches_from(["x", "--config", file.to_str().unwrap()])).expect("target");
        assert_eq!(t.data_dir, root.join("state"));
        assert_eq!(t.run_dir, root.join("state").join("run"));
        let run = abs("tmp/r");
        let t = target(&command().get_matches_from([
            "x",
            "--config",
            file.to_str().unwrap(),
            "--run-dir",
            run.to_str().unwrap(),
        ]))
        .expect("target");
        assert_eq!(t.run_dir, run);
        let data = abs("srv/k");
        let t = target(&command().get_matches_from(["x", "--data-dir", data.to_str().unwrap()])).expect("target");
        assert_eq!(
            (t.data_dir.as_path(), t.run_dir.as_path()),
            (data.as_path(), data.join("run").as_path())
        );
        assert!(t.config.is_none());
        let error = target(&command().get_matches_from(["x"])).unwrap_err();
        assert_eq!(error.to_string(), "--data-dir: give --config or --data-dir");
    }

    #[test]
    fn a_failure_prints_one_line_and_fails() {
        let mut out = String::new();
        write!(out, "{}", Failure::from(std::io::Error::other("boom")).0).unwrap();
        assert_eq!(out, "boom");
        assert_eq!(finish("x", Ok(())), ExitCode::SUCCESS);
        assert_eq!(finish("x", Err(Failure("no".into()))), ExitCode::FAILURE);
    }

    /// The `[policy]` keys v1's `controller.json` never had, so its translator (`kordlet_compat_v1::config_v1`)
    /// carries none of them: `model_providers` (the API-loop providers, `kordlet_exec::apiloop::transport`),
    /// `model_calls` (model calls on a worker's harness login, `kordlet_domain::model_call`), and
    /// `steer_limit` (the steering cap `SteerLimit` makes configurable, `kordlet_domain::config::steer_limit`).
    const V2_POLICY: &[&str] = &["model_calls", "model_providers", "steer_limit"];

    #[test]
    fn the_key_lists_agree_with_the_translator() {
        let policy: Vec<&str> = POLICY
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| !V2_POLICY.contains(k))
            .collect();
        assert_eq!(policy, kordlet_compat_v1::config_v1::POLICY_KEYS);
        assert_eq!(PROJECT_KEYS, kordlet_compat_v1::config_v1::PROJECT_KEYS);
        assert_eq!(SCHEMA, kordlet_compat_v1::config_v1::SCHEMA);
    }

    #[test]
    fn a_translated_controller_file_parses_under_the_strict_schema() {
        let source: Value = serde_json::from_str(
r#"{
            "host": "0.0.0.0", "port": 9090, "data_dir": "data", "token_file": "keys/c.key",
            "state_dir": "state", "worktree_dir": "wt", "ca_file": "ca.pem", "allow_insecure_http": true, "allow_http": false,
            "worker_tokens": {"w1": "keys/w1.key", "w2": "keys/w2.key"},
            "worker_projects": {"w1": ["demo"], "w3": ["demo"]},
            "brain_tokens": {"planner": {"token_file": "keys/p.key", "scopes": ["runs:read", "runs:create"], "projects": ["demo"]}},
            "worker_listener": {"host": "192.0.2.2", "port": 9091, "cert_file": "tls/c.pem", "key_file": "tls/k.pem"},
            "auth": {"enabled": true, "rp_id": "example.com", "origin": "https://hub.example.com", "rp_name": "Hub", "session_days": 14},
            "evidence_answer_workers": ["w1"],
            "session_history": {"worker_nodes": {"w1": "n1"}, "answer_workers": ["w1"]},
            "history_worker_projects": {"w1": ["demo"]},
            "hub_intake": {"command": ["x"], "interval_s": 30},
            "execution_settings": {"a": 1}, "runtime_preflight": {"b": 2}, "usage": {"c": 3},
            "private_history": {"d": 4}, "min_free_disk_gb": 40, "github_connections": {"e": 5},
            "app_projects_home": "apps", "app_projects": {"f": 6}, "default_project": "demo",
            "project_management": {"g": 7}, "release": "abc",
            "router": {"provider": "systemone", "enabled": true, "endpoint": "https://example.com/v1", "key_file": "keys/r.key",
                "model": "m", "endpoint_options": {"https://example.com/alt": {"key_file": "keys/alt.key", "model": "n"}}},
            "jev": {"enabled": false, "key_file": "keys/j.key"},
            "projects": {"demo": {
                "name": "Demo", "github_repo": "acme/demo", "repo_url": "https://example.com/acme/demo.git",
                "base_ref": "main", "default_branch": "main", "allowed_harnesses": ["codex", "claude"],
                "failover_harnesses": ["claude"], "planner_harness": "codex", "review_harness": "claude",
                "repair_harness": "codex", "test_commands": [["@python", "-m", "unittest"]],
                "deploy_commands": [["deploy"]], "health_url": "http://127.0.0.1/h", "health_commit_field": "commit",
                "auto_deploy": true, "environments": {"staging": {"url": "x"}}, "completion_action": "deploy",
                "merge_policy": "pull_request", "merge_enabled": true, "auto_merge": false, "merge_commands": [["m"]],
                "merge_branches": ["main"], "merge_worker": "w1", "default_target_branch": "main", "direct_push": false,
                "authorization": "Fixture scope", "max_parallel": 2, "max_attempts": 2, "timeout_s": 1800,
                "implement_timeout_s": 3600, "max_repairs": 2, "recovery": {"enabled": true, "max_wait_s": 60},
                "stage_workers": {"review": "w1"}, "deploy_worker": "w1", "parallel_steps": true, "ci_autofix": true,
                "history_only": false, "managed": false, "selected_workers": ["w1"], "source_sync": {"branches": ["main"]},
                "github_token_file": "keys/gh.key", "auto_install_dependencies": true, "evidence_globs": ["*.png"],
                "history_directories": ["h"], "hub_resource": "r", "model": "m", "reasoning_effort": "high",
                "permission_mode": "default", "github_cli": true, "github_cli_fallback": false,
                "future_project_key": 1
            }},
            "future_top_key": {"x": 1}
        }"#,
        )
        .expect("valid JSON");
        let translated = kordlet_compat_v1::config_v1::translate(&source).expect("translates");
        assert_eq!(
            translated
                .passthrough
                .iter()
                .filter(|p| !p.starts_with("projects."))
                .count(),
            6,
            "{:?}",
            translated.passthrough
        );
        let text = translated.to_toml_string("controller.json").expect("renders");
        let c = Kordlet::parse(&text, &base(), "kordlet.toml").unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert!(c.server.listen_beyond_loopback);
        assert_eq!(c.server.addr, "0.0.0.0:9090".parse().unwrap());
        assert_eq!(c.server.worker_listener.as_ref().map(|l| l.addr.port()), Some(9091));
        assert_eq!(c.workers.len(), 3);
        assert_eq!(c.brains["planner"].scopes, ["runs:read", "runs:create"]);
        assert_eq!(c.auth.session_days, 14);
        assert!(c.passthrough.contains(&"future_top_key.x".to_string()));
        let domain = c.domain_config();
        assert_eq!(domain.get("worker_tokens"), Some(&json!(["w1", "w2"])));
        assert_eq!(
            domain.get("worker_projects"),
            Some(&json!({"w1": ["demo"], "w3": ["demo"]}))
        );
        for key in kordlet_compat_v1::config_v1::POLICY_KEYS {
            assert!(domain.get(key).is_some(), "{key} reaches the deciders");
        }
        let demo = domain.project("demo").expect("enrolled");
        assert_eq!(demo["max_parallel"], json!(2));
        assert_eq!(demo["recovery"], json!({"enabled": true, "max_wait_s": 60}));
        assert!(demo.get("future_project_key").is_none());
        for secret in c.secret_refs() {
            assert!(secret.path.is_absolute(), "{}", secret.key);
        }
    }

    #[test]
    fn the_example_configuration_parses() {
        let text = include_str!("../../../examples/kordlet.example.toml");
        assert!(
            text.lines()
                .next()
                .is_some_and(|l| l.to_lowercase().contains("example"))
        );
        let c = Kordlet::parse(text, &base(), "kordlet.example.toml").expect("the example parses");
        assert_eq!(c.project_ids(), ["demo"]);
        assert!(c.auth_settings().is_ok());
        assert!(c.workers.contains_key("worker-1"));
        assert!(!c.brains.is_empty());
    }

    #[test]
    fn the_example_worker_file_is_valid_toml_with_an_example_banner() {
        let text = include_str!("../../../examples/worker.example.toml");
        assert!(
            text.lines()
                .next()
                .is_some_and(|l| l.to_lowercase().contains("example"))
        );
        let table: toml::Table = toml::from_str(text).expect("valid TOML");
        for key in ["id", "controller", "token_file", "harnesses", "projects"] {
            assert!(table.contains_key(key), "{key}");
        }
    }

    #[test]
    fn a_fresh_install_turns_on_nothing_optional() {
        let text = include_str!("../../../examples/defaults.example.toml");
        assert!(
            text.lines()
                .next()
                .is_some_and(|l| l.to_lowercase().contains("example"))
        );
        let c = Kordlet::parse(text, &base(), "defaults.example.toml").expect("the defaults example parses");
        assert_eq!(c.flags, kordlet_types::Flags::none(), "every optional behaviour is off");
        assert!(!c.server.listen_beyond_loopback, "loopback only");
        assert!(c.auth_settings().is_ok(), "sign-in is on");
        assert!(
            c.workers.is_empty() && c.brains.is_empty(),
            "no enrollment exists before the owner makes one"
        );
        assert_eq!(
            kordlet_journal::retention::RetentionPolicy::default().transcripts,
            kordlet_journal::retention::TranscriptRetention::Keep,
            "transcripts are kept in full"
        );
    }
}
