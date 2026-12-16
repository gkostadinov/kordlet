//! The provider registry: providers are data (`ARCHITECTURE.md` 5.1).
//!
//! A [`ProviderSpec`] says what a provider is and what it can do; a driver implements the transport. The registry is
//! built from the built-in specs of `claude-code` and `codex` and the `[[provider]]` tables of a configuration file.
//! A new provider of an existing driver is a new table, not a code change. Provider literals live here and under
//! `claude/` and `codex/`, nowhere else in the crate: the flags a capability probe looks for, the way a session is
//! resumed and where a CLI may be installed are data of the spec ([`CliSpec`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::contract::SandboxMode;

/// What kind of provider this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    AgentCli,
    ApiMessages,
    ApiChat,
    ApiResponses,
}

/// How a provider takes a message while it works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerCap {
    /// Into the running turn.
    Native,
    /// As the next turn.
    NextTurn,
    None,
}

/// How a provider returns structured output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutput {
    /// The provider validates against a schema.
    Schema,
    /// Kordlet parses and validates the final text.
    PostHoc,
}

/// Who runs the tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsKind {
    Native,
    KordletLoop,
}

/// Where usage numbers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    Stream,
    Rpc,
    Headers,
    Endpoint,
    Command,
    None,
}

/// How the provider is paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    Subscription,
    Metered,
    Local,
}

/// How the provider is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Https,
    LoopbackHttp,
    /// Plain HTTP: only with `allow_plain_http` set explicitly.
    Http,
}

/// A role a provider may hold (`ARCHITECTURE.md` 5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Reader,
    Architect,
    Senior,
    Implementer,
    Reviewer,
    Concierge,
    Router,
    Consolidator,
    Judge,
    Improver,
}

impl Role {
    /// Every role.
    pub const ALL: [Role; 10] = [
        Role::Reader,
        Role::Architect,
        Role::Senior,
        Role::Implementer,
        Role::Reviewer,
        Role::Concierge,
        Role::Router,
        Role::Consolidator,
        Role::Judge,
        Role::Improver,
    ];
}

/// What a provider can do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Caps {
    pub steer: SteerCap,
    pub deltas: bool,
    pub resume: bool,
    pub subagents: bool,
    pub per_turn_permission: bool,
    pub structured_output: StructuredOutput,
    pub sandbox: Vec<SandboxMode>,
    pub tools: ToolsKind,
    pub vision: bool,
    /// Tokens, when the provider has one fixed number.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// The reasoning efforts the provider accepts; empty when it takes none.
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// How to decide that a CLI offers its native session transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeProbe {
    /// `<binary> <args> --help` names every flag.
    AllFlags { args: Vec<String>, flags: Vec<String> },
    /// `<binary> <subcommand> --help` starts a line `Usage: <name> <subcommand>`.
    UsageLine { subcommand: String },
}

/// A place a CLI may be installed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownPath {
    /// `macos`, `linux` or `windows`; empty for every system.
    #[serde(default)]
    pub os: String,
    /// Relative to the home directory when set.
    #[serde(default)]
    pub home_relative: bool,
    pub path: String,
}

/// COMPUTER-USE-01: what a session of the agent needs from the machine to use the computer at one level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostNeed {
    /// A GUI login session: not SSH-only, not a LaunchDaemon.
    GuiSession,
    /// macOS Screen Recording granted to the process that starts sessions.
    ScreenRecording,
    /// macOS Accessibility granted to the process that starts sessions.
    Accessibility,
}

/// A read-only MCP tool call that proves a browser extension's connection, without a model call or screen access.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpConnectionProbe {
    /// Arguments starting the agent's built-in MCP stdio server.
    pub args: Vec<String>,
    pub tool: String,
    #[serde(default)]
    pub params: serde_json::Value,
    /// The successful tool response must carry an array with this name; error text is never a pass.
    pub result_array: String,
}

/// COMPUTER-USE-01: one token-free check of a level. Each carries the plain `reason` that is reported when it fails,
/// so a new agent's checks and their words are data. A check never runs a model; it reads `--help`, a listing, a
/// file or a daemon's report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    /// `<binary> --help` names the flag (Claude's `--chrome`).
    HelpFlag { flag: String, reason: String },
    /// The CLI's `features_args` listing names the feature in its first column. It may be disabled in the default
    /// configuration: `on_args` enables it only for the owner-requested check session.
    Feature { name: String, reason: String },
    /// `<binary> <args>` prints a line that starts with `name` and contains `marker` (Codex's plugin listing).
    ListedLine {
        args: Vec<String>,
        name: String,
        marker: String,
        reason: String,
    },
    /// A browser extension is installed and connected. Installed: one of the native-messaging-host manifests exists
    /// and its `allowed_origins` names `origin`. A live `<pid>.sock` in `bridge_dir` (`{user}` is the login name)
    /// locates a candidate bridge; a verified connection response is still required.
    BrowserExtension {
        manifests: Vec<KnownPath>,
        origin: String,
        bridge_dir: String,
        reason_missing: String,
        reason_not_connected: String,
        #[serde(default)]
        reason_unverified: String,
        #[serde(default)]
        connection_probe: Option<McpConnectionProbe>,
    },
    /// A daemon reports the level: `<binary> <args>` prints a JSON array; the item whose `provider_key` field is the
    /// enrolled provider carries the level (`desktop`, `browser` or `none`) in `level_key`. `{provider}` and
    /// `{level}` in `reason` are filled.
    DaemonReport {
        binary: String,
        args: Vec<String>,
        provider_key: String,
        level_key: String,
        reason: String,
    },
}

/// COMPUTER-USE-01: how one level (desktop or browser) of computer use is turned on, turned off, checked and proven.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LevelSpec {
    /// Arguments that turn the level on for a session (`--enable computer_use`). A live check session gets them;
    /// card sessions do not (the screen guard, SCREEN-GUARD-01, decides which sessions keep screen control on).
    #[serde(default)]
    pub on_args: Vec<String>,
    /// Arguments that turn it off again; the card sessions' off lists (`evidence_flags`, the evidence features)
    /// still hold these.
    #[serde(default)]
    pub off_args: Vec<String>,
    /// What the machine must have.
    #[serde(default)]
    pub host_needs: Vec<HostNeed>,
    /// The token-free checks; all must pass.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// What the live check session is told; `{path}` is the absolute path where it must save one screenshot.
    #[serde(default)]
    pub live_prompt: String,
    /// Substrings of the tool name the live session's transcript must show was used, so a shell `screencapture`
    /// does not count.
    #[serde(default)]
    pub live_tools: Vec<String>,
    /// COMPUTER-USE-REQUEST-01: how a session at this level is told, ahead of time and in its own private CLI home,
    /// which macOS apps it may use (desktop only). `None`: the agent has no documented way to, so a request that lists
    /// an app never runs on it. Built-in Codex, Claude Code, omp and Paseo have none.
    #[serde(default)]
    pub settle_apps: Option<SettleWay>,
    /// COMPUTER-USE-REQUEST-01: the same for the sites a request lists.
    #[serde(default)]
    pub settle_sites: Option<SettleWay>,
}

/// COMPUTER-USE-REQUEST-01: where an agent reads, in a session's private CLI home, the apps or sites it may use without
/// asking: a string array at `key` (a path of table or object keys) in `file` (relative to the home), replacing
/// previous names while retaining unrelated settings. Data of a provider's spec; the worker writes it only into the session's own home, never into
/// the CLI's shared one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleWay {
    pub file: String,
    pub format: SettleFormat,
    pub key: Vec<String>,
}

/// The format of a [`SettleWay`]'s file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleFormat {
    Json,
    Toml,
}

/// The most key segments of a [`SettleWay`].
pub const SETTLE_KEY_DEPTH: usize = 8;

impl SettleWay {
    /// Why the way is unusable, if it is: an empty or absolute file, one with `.`, `..` or an empty part, a NUL; an
    /// empty key or key segment, or more than [`SETTLE_KEY_DEPTH`] segments.
    pub fn problem(&self) -> Option<&'static str> {
        let file_ok = !self.file.is_empty()
            && self.file.len() <= 255
            && !self.file.contains('\0')
            && !self.file.contains('\\')
            && !self.file.starts_with('/')
            && self.file.split('/').all(|part| !matches!(part, "" | "." | ".."));
        if !file_ok {
            return Some("a settle file is a plain path relative to the session's CLI home");
        }
        if self.key.is_empty()
            || self.key.len() > SETTLE_KEY_DEPTH
            || self.key.iter().any(|k| k.is_empty() || k.contains('\0'))
        {
            return Some("a settle key is one to eight non-empty names");
        }
        None
    }

    /// `existing` (the file as it is, `None` when absent) with exactly `names` at the key. An empty list revokes
    /// earlier names in a resumed session's private home. A file that is not an object of the format, a key through something that is
    /// not a table or an array of something other than strings is refused, never overwritten.
    pub fn merge(&self, existing: Option<&[u8]>, names: &[String]) -> Result<Vec<u8>, String> {
        if let Some(why) = self.problem() {
            return Err(why.into());
        }
        match self.format {
            SettleFormat::Json => {
                let mut root: serde_json::Value = match existing {
                    Some(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => {
                        serde_json::from_slice(bytes).map_err(|_| "the settle file is not JSON".to_string())?
                    }
                    _ => serde_json::json!({}),
                };
                let mut at = &mut root;
                for part in &self.key[..self.key.len() - 1] {
                    let map = at
                        .as_object_mut()
                        .ok_or("the settle key goes through something not an object")?;
                    at = map.entry(part.clone()).or_insert_with(|| serde_json::json!({}));
                }
                let map = at
                    .as_object_mut()
                    .ok_or("the settle key goes through something not an object")?;
                let last = &self.key[self.key.len() - 1];
                let _: Vec<String> = match map.get(last) {
                    None | Some(serde_json::Value::Null) => Vec::new(),
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or("the settle key holds something other than names")?,
                    Some(_) => return Err("the settle key holds something other than a list".into()),
                };
                map.insert(last.clone(), serde_json::json!(names));
                let mut out = serde_json::to_vec_pretty(&root).map_err(|e| e.to_string())?;
                out.push(b'\n');
                Ok(out)
            }
            SettleFormat::Toml => {
                let text = match existing {
                    Some(bytes) => std::str::from_utf8(bytes).map_err(|_| "the settle file is not TOML".to_string())?,
                    None => "",
                };
                let mut root: toml::Table =
                    toml::from_str(text).map_err(|_| "the settle file is not TOML".to_string())?;
                let mut at = &mut root;
                for part in &self.key[..self.key.len() - 1] {
                    let next = at
                        .entry(part.clone())
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    at = next
                        .as_table_mut()
                        .ok_or("the settle key goes through something not a table")?;
                }
                let last = &self.key[self.key.len() - 1];
                let _: Vec<String> = match at.get(last) {
                    None => Vec::new(),
                    Some(toml::Value::Array(items)) => items
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or("the settle key holds something other than names")?,
                    Some(_) => return Err("the settle key holds something other than a list".into()),
                };
                let list = names.iter().cloned().map(toml::Value::String).collect();
                at.insert(last.clone(), toml::Value::Array(list));
                toml::to_string(&root)
                    .map(String::into_bytes)
                    .map_err(|e| e.to_string())
            }
        }
    }
}

/// A relevant configuration file whose modification time and length invalidate an earlier live result. The file's
/// contents are never read. An absolute directory in `directory_env` overrides `directory`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputerUseConfigFile {
    pub directory: KnownPath,
    #[serde(default)]
    pub directory_env: String,
    pub file: String,
}

/// COMPUTER-USE-01: computer use of an agent, per level, as data. An agent without an entry never reports a level.
/// It sits on [`ProviderSpec`], not [`CliSpec`], so a provider that is not a CLI can carry it later.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComputerUseSpec {
    #[serde(default)]
    pub config_files: Vec<ComputerUseConfigFile>,
    #[serde(default)]
    pub desktop: Option<LevelSpec>,
    #[serde(default)]
    pub browser: Option<LevelSpec>,
}

impl ComputerUseSpec {
    /// The levels the spec describes, highest first.
    pub fn levels(&self) -> Vec<(kordlet_types::link::ComputerUseLevel, &LevelSpec)> {
        use kordlet_types::link::ComputerUseLevel;
        let mut out = Vec::new();
        if let Some(l) = &self.desktop {
            out.push((ComputerUseLevel::Desktop, l));
        }
        if let Some(l) = &self.browser {
            out.push((ComputerUseLevel::Browser, l));
        }
        out
    }

    /// Whether the agent has any computer use data.
    pub fn is_empty(&self) -> bool {
        self.desktop.is_none() && self.browser.is_none()
    }

    /// The data of one level; `None` for a level the agent does not have (and for none).
    pub fn level(&self, level: kordlet_types::link::ComputerUseLevel) -> Option<&LevelSpec> {
        use kordlet_types::link::ComputerUseLevel;
        match level {
            ComputerUseLevel::Desktop => self.desktop.as_ref(),
            ComputerUseLevel::Browser => self.browser.as_ref(),
            ComputerUseLevel::None => None,
        }
    }

    /// COMPUTER-USE-REQUEST-01: the flags of a session granted `level` (it holds the screen lease for a request of that
    /// level): the level's own `on_args`, then the `off_args` of every other level, so a browser request keeps the
    /// desktop off and a desktop request keeps the browser off. A level the agent does not have turns nothing on.
    pub fn session_args(&self, level: kordlet_types::link::ComputerUseLevel) -> Vec<String> {
        let mut out: Vec<String> = self.level(level).map(|l| l.on_args.clone()).unwrap_or_default();
        for (other, data) in self.levels() {
            if other != level {
                out.extend(data.off_args.iter().cloned());
            }
        }
        out
    }

    /// COMPUTER-USE-REQUEST-01: whether some level can approve apps, and whether some level can approve sites, ahead of
    /// time ([`LevelSpec::settle_apps`], [`LevelSpec::settle_sites`]): what the worker advertises as
    /// `computer_use_settle`.
    pub fn settle_caps(&self) -> (bool, bool) {
        let levels = self.levels();
        (
            levels.iter().any(|(_, l)| l.settle_apps.is_some()),
            levels.iter().any(|(_, l)| l.settle_sites.is_some()),
        )
    }

    /// COMPUTER-USE-REQUEST-01: the apps and sites of `request` this agent cannot approve ahead of time at the
    /// request's level, apps first; empty when it can settle the whole request (a request that lists nothing always
    /// can). A level the agent does not have settles nothing.
    pub fn unsettled(&self, request: &kordlet_types::link::ComputerUseRequest) -> Vec<String> {
        let data = self.level(request.level);
        let mut out = Vec::new();
        if data.and_then(|l| l.settle_apps.as_ref()).is_none() {
            out.extend(request.apps.iter().cloned());
        }
        if data.and_then(|l| l.settle_sites.as_ref()).is_none() {
            out.extend(request.sites.iter().cloned());
        }
        out
    }

    /// Whether this agent can settle `request` ([`ComputerUseSpec::unsettled`] is empty).
    pub fn can_settle(&self, request: &kordlet_types::link::ComputerUseRequest) -> bool {
        self.unsettled(request).is_empty()
    }
}

/// Everything specific to an agent CLI that a capability probe, a resume link or a transport choice needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CliSpec {
    /// v1's name of the CLI, as enrollments and recorded sessions carry it.
    pub harness: String,
    /// The binary name searched on `PATH`.
    pub binary: String,
    /// Tried before `PATH` when the enrollment names no binary.
    #[serde(default)]
    pub preferred_paths: Vec<KnownPath>,
    /// Tried after `PATH` when a configured binary has moved.
    #[serde(default)]
    pub fallback_paths: Vec<KnownPath>,
    /// The flag whose argument says "do not keep this session" (`--ephemeral`).
    pub persistence_off_flag: String,
    /// The resume command; `{id}` is the session id.
    pub resume_argv: Vec<String>,
    /// Said to the owner next to the resume command; `{machine}` is the worker's machine.
    pub resume_hint: String,
    #[serde(default)]
    pub documentation_url: Option<String>,
    /// Subcommand arguments before `--help` for the isolation probes (`["exec"]`).
    #[serde(default)]
    pub isolation_help_args: Vec<String>,
    /// Flags a context-only answer needs.
    pub evidence_flags: Vec<String>,
    /// Flags read-only brainstorming needs.
    pub brainstorm_flags: Vec<String>,
    /// The command whose output lists the features the CLI can disable, if it has one.
    #[serde(default)]
    pub features_args: Vec<String>,
    /// Features that must be present for a context-only answer.
    #[serde(default)]
    pub evidence_features: Vec<String>,
    /// Features that must be present for brainstorming.
    #[serde(default)]
    pub brainstorm_features: Vec<String>,
    /// The name of the native session transport (`stream-json`, `app-server`).
    #[serde(default)]
    pub native_transport: Option<String>,
    #[serde(default)]
    pub native_probe: Option<NativeProbe>,
    /// What lets the agent see and drive the machine's screen or a browser, switched off per session unless the
    /// session was granted computer use and holds the screen lease (`crate::contract::SessionSpec::computer_use`).
    /// Codex: features passed to `--disable`, each only when the CLI's features listing names it
    /// (`crate::probe::screen_features`); omp: settings sections whose `enabled` a per-session settings overlay sets
    /// to false.
    #[serde(default)]
    pub screen_features: Vec<String>,
    /// Codex: plugins switched off per session with `-c plugins.<id>.enabled=false` (the bare dotted key; the CLI
    /// ignores the quoted TOML key form). An override for a plugin that is not installed changes nothing.
    #[serde(default)]
    pub screen_plugins: Vec<String>,
    /// Flags that switch screen and browser control off for one session (Claude Code: `--no-chrome`).
    #[serde(default)]
    pub screen_off_flags: Vec<String>,
}

/// The description of a provider and its capabilities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSpec {
    pub id: String,
    pub kind: ProviderKind,
    /// `claude-cli`, `codex-appserver`, `codex-exec` or `api-loop`.
    pub driver: String,
    pub caps: Caps,
    pub usage_source: UsageSource,
    pub cost_basis: CostBasis,
    pub transport: Transport,
    #[serde(default)]
    pub allow_plain_http: bool,
    pub roles_allowed: Vec<Role>,
    /// Present for an agent CLI.
    #[serde(default)]
    pub cli: Option<CliSpec>,
    /// Who runs the agent's process.
    #[serde(default)]
    pub agent_host: AgentHost,
    /// COMPUTER-USE-01: what computer use the agent can have, per level, and how it is checked.
    #[serde(default)]
    pub computer_use: ComputerUseSpec,
}

/// Who runs an agent's process, and so whether Kordlet's isolation reaches it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHost {
    /// A process tree Kordlet starts for the session, under the sandbox layer and environment the worker chose, and
    /// stops when the session ends.
    #[default]
    Session,
    /// A long-lived daemon outside Kordlet starts and runs the agent (Paseo); Kordlet's session process only talks to
    /// that daemon. No sandbox layer of Kordlet's confines the agent, its environment and credentials are the
    /// daemon's, stopping the session only asks the daemon to stop it, and the agent stays in the daemon's list after
    /// the session. Its driver runs only under no sandbox layer, and its session's sandbox profile is recorded as
    /// `external_daemon:<mode>`, so nothing reads such a session as confined.
    ExternalDaemon,
}

impl ProviderSpec {
    /// Whether the provider may hold `role`.
    pub fn allows(&self, role: Role) -> bool {
        self.roles_allowed.contains(&role)
    }

    /// Whether the provider can run `mode`.
    pub fn supports_sandbox(&self, mode: SandboxMode) -> bool {
        self.caps.sandbox.contains(&mode)
    }

    /// Whether a session of this provider runs under the isolation Kordlet applies: false for an agent an external
    /// daemon runs ([`AgentHost::ExternalDaemon`]), whatever sandbox layer its session process was given.
    pub fn confined_by_kordlet(&self) -> bool {
        self.agent_host == AgentHost::Session
    }
}

/// The configuration of one executor (an enrollment's harness settings).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutorConfig {
    pub provider: String,
    #[serde(default)]
    pub binary: Option<String>,
    /// Extra argv of the enrollment; empty keeps the exact isolation of every phase.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// `auto`, `exec`, or the CLI's native transport name.
    #[serde(default = "auto")]
    pub transport: String,
    /// The private opt-out of context-only answers; only an explicit `true` allows them.
    #[serde(default = "yes")]
    pub context_only_enabled: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The owner chose the CLI's own permission default: a writing stage then carries no permission flag (v1's
    /// `default` mode). Read-only stages keep theirs whatever is set.
    #[serde(default)]
    pub inherit_permission: bool,
    /// With `RoutedPermissionPrompts` on, the permission policy of the session's project (command classes allowed
    /// or needing a decision, egress hosts, extra roots such as caches): each session adds its own working
    /// directory as the first root. `None` declines every permission request, as v1 does. Set from the job, never
    /// from the enrollment file.
    #[serde(skip)]
    pub permission_envelope: Option<kordlet_kit::hooks::Envelope>,
    /// Where the agent's approvals happen. `external`: the agent asks through its own channel, which the owner runs
    /// outside Kordlet (Swifty); Kordlet then never answers an approval on the owner's behalf and records none.
    #[serde(default)]
    pub approvals: Approvals,
    /// Keys of the enrollment that only one driver reads, kept as the enrollment gave them and checked by that
    /// driver's `validate` (the Paseo driver's `package_dir`, `home`, `provider`, `mode`, `thinking` and
    /// `archive_on_close`). Empty for the other drivers.
    #[serde(default)]
    pub driver_settings: serde_json::Map<String, serde_json::Value>,
    /// The job the session runs for, set by the worker, never from the enrollment file; a driver that labels the
    /// provider's own session list with it (Paseo) reads it.
    #[serde(skip)]
    pub job_id: Option<String>,
    /// The arguments the session's kit surface adds (`kordlet_kit::InstallReceipt::flags`, for example Claude's
    /// `--settings <session kit>`), appended after the enrollment's own. Set by the worker from the installed kit,
    /// never from the enrollment file, and not held to the enrollment's argument rules: they are the worker's.
    #[serde(skip)]
    pub kit_args: Vec<String>,
    /// `TokenDeltas`: the session's message and reasoning text is streamed as it is written (Claude's
    /// `--include-partial-messages`, the Codex app-server's deltas every few tens of milliseconds) for the live view.
    /// Set from the job, never from the enrollment file; off, the session's argv and events are v1's.
    #[serde(skip)]
    pub token_deltas: bool,
    /// `WarmWorktrees`: told the leader of each process tree the session starts, as it starts, so the worker can
    /// record the attempt's tree in its worktree lock. Set by the worker, never from the enrollment file; empty,
    /// nothing is told.
    #[serde(skip)]
    pub on_spawn: SpawnObserver,
    /// The attempt a brokered API-loop session's turns are relayed for (`crate::apiloop::transport::BrokeredModel`):
    /// the step, its attempt and its lease token, which bind each turn to the worker's live lease at the controller.
    /// Set by the worker from the claimed job, never from the enrollment file; `None` outside a job (an attestation).
    #[serde(skip)]
    pub broker: Option<BrokerBinding>,
}

/// The attempt a brokered session's turns are relayed for ([`ExecutorConfig::broker`]). The lease token is never
/// printed.
#[derive(Clone, PartialEq, Eq)]
pub struct BrokerBinding {
    pub step_id: String,
    pub attempt: i64,
    pub lease_token: String,
}

impl std::fmt::Debug for BrokerBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerBinding")
            .field("step_id", &self.step_id)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// What is told the leader of each process tree a session starts ([`ExecutorConfig::on_spawn`]); empty by default.
#[derive(Clone, Default)]
pub struct SpawnObserver(Option<std::sync::Arc<dyn Fn(kordlet_proc::tree::ProcIdentity) + Send + Sync>>);

impl SpawnObserver {
    /// An observer that calls `f` with each leader.
    pub fn new(f: impl Fn(kordlet_proc::tree::ProcIdentity) + Send + Sync + 'static) -> SpawnObserver {
        SpawnObserver(Some(std::sync::Arc::new(f)))
    }

    /// Tells the observer, if there is one, that `leader` started.
    pub fn observe(&self, leader: kordlet_proc::tree::ProcIdentity) {
        if let Some(f) = &self.0 {
            f(leader);
        }
    }

    /// Whether anything is told.
    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }
}

impl std::fmt::Debug for SpawnObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "SpawnObserver(set)"
        } else {
            "SpawnObserver(none)"
        })
    }
}

impl PartialEq for SpawnObserver {
    fn eq(&self, other: &SpawnObserver) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Where an executor's approvals happen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approvals {
    /// Kordlet's own approvals (web, mobile, CLI).
    #[default]
    Kordlet,
    /// The agent's own channel, outside Kordlet.
    External,
}

/// The envelope of one session: the policy with the session's working directory as its first root.
pub fn session_envelope(
    policy: Option<&kordlet_kit::hooks::Envelope>,
    cwd: &str,
) -> Option<kordlet_kit::hooks::Envelope> {
    policy.map(|p| {
        let mut e = p.clone();
        e.roots.retain(|r| r != cwd);
        e.roots.insert(0, cwd.to_string());
        e
    })
}

fn yes() -> bool {
    true
}

fn auto() -> String {
    "auto".to_string()
}

impl ExecutorConfig {
    /// A configuration for `provider` with the defaults.
    pub fn new(provider: &str) -> Self {
        ExecutorConfig {
            provider: provider.to_string(),
            binary: None,
            args: Vec::new(),
            enabled: true,
            transport: auto(),
            context_only_enabled: true,
            model: None,
            effort: None,
            inherit_permission: false,
            permission_envelope: None,
            approvals: Approvals::Kordlet,
            driver_settings: serde_json::Map::new(),
            job_id: None,
            kit_args: Vec::new(),
            token_deltas: false,
            on_spawn: SpawnObserver::default(),
            broker: None,
        }
    }
}

/// Why a registry or a configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("provider id `{0}` is not valid")]
    BadId(String),
    #[error("provider `{0}` is defined twice")]
    Duplicate(String),
    #[error("provider `{id}`: {why}")]
    Invalid { id: String, why: String },
    #[error("cannot read the provider table: {0}")]
    Parse(String),
}

const DRIVERS: [&str; 6] = [
    "claude-cli",
    "codex-appserver",
    "codex-exec",
    "api-loop",
    "omp-rpc",
    "paseo-bridge",
];

/// Checks one spec: a well-formed id, a known driver that fits the kind, plain HTTP only when allowed, an agent CLI
/// with its [`CliSpec`], at least one role, no repeated effort.
pub fn validate_spec(spec: &ProviderSpec) -> Result<(), RegistryError> {
    let bad = |why: &str| RegistryError::Invalid {
        id: spec.id.clone(),
        why: why.to_string(),
    };
    let id_ok = {
        let mut chars = spec.id.chars();
        spec.id.len() <= 64
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    };
    if !id_ok {
        return Err(RegistryError::BadId(spec.id.clone()));
    }
    if !DRIVERS.contains(&spec.driver.as_str()) {
        return Err(bad("unknown driver"));
    }
    let api = spec.driver == "api-loop";
    if api == (spec.kind == ProviderKind::AgentCli) {
        return Err(bad("the driver does not fit the kind"));
    }
    if (spec.kind == ProviderKind::AgentCli) != spec.cli.is_some() {
        return Err(bad("an agent CLI needs its `cli` table and an API provider has none"));
    }
    if spec.transport == Transport::Http && !spec.allow_plain_http {
        return Err(bad("plain HTTP needs `allow_plain_http = true`"));
    }
    if spec.roles_allowed.is_empty() {
        return Err(bad("no role is allowed"));
    }
    let mut efforts = spec.caps.efforts.clone();
    efforts.sort();
    efforts.dedup();
    if efforts.len() != spec.caps.efforts.len() {
        return Err(bad("an effort is listed twice"));
    }
    if let Some(cli) = &spec.cli {
        if cli.harness.is_empty() || cli.binary.is_empty() || cli.resume_argv.is_empty() {
            return Err(bad("the `cli` table needs a harness, a binary and a resume command"));
        }
        if !cli.resume_argv.iter().any(|a| a.contains("{id}")) {
            return Err(bad("the resume command has no `{id}`"));
        }
    }
    for (level, data) in spec.computer_use.levels() {
        let name = level.as_str();
        if data.checks.is_empty() {
            return Err(bad(&format!("the {name} computer use level has no check")));
        }
        if !data.live_prompt.contains("{path}") {
            return Err(bad(&format!("the {name} live prompt has no `{{path}}`")));
        }
        if data.live_tools.iter().all(|t| t.is_empty()) {
            return Err(bad(&format!("the {name} level names no live tool")));
        }
        if data
            .on_args
            .iter()
            .chain(&data.off_args)
            .any(|a| a.is_empty() || a.contains('\0'))
        {
            return Err(bad(&format!("the {name} level has an empty argument")));
        }
        // COMPUTER-USE-REQUEST-01: a way to settle apps or sites ahead of time is a plain path in the session's own CLI
        // home and a key; apps are only ever asked for at the desktop level.
        for way in data.settle_apps.iter().chain(&data.settle_sites) {
            if let Some(why) = way.problem() {
                return Err(bad(&format!("the {name} level: {why}")));
            }
        }
        if data.settle_apps.is_some() && level != kordlet_types::link::ComputerUseLevel::Desktop {
            return Err(bad("apps are settled only at the desktop level"));
        }
        for check in &data.checks {
            if let Check::BrowserExtension {
                manifests,
                bridge_dir,
                connection_probe,
                ..
            } = check
            {
                if manifests.is_empty() || !bridge_dir.contains("{user}") {
                    return Err(bad(
                        "a browser extension check needs manifest paths and a `{user}` bridge directory",
                    ));
                }
                if let Some(probe) = connection_probe
                    && (probe.args.is_empty()
                        || probe.args.iter().any(|arg| arg.is_empty() || arg.contains('\0'))
                        || probe.tool.is_empty()
                        || probe.result_array.is_empty()
                        || !probe.params.is_object())
                {
                    return Err(bad(
                        "a browser connection probe needs explicit server arguments, a tool, object parameters and a positive result field",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The built-in spec of the Claude Code CLI.
pub fn claude_code() -> ProviderSpec {
    ProviderSpec {
        id: "claude-code".into(),
        kind: ProviderKind::AgentCli,
        driver: "claude-cli".into(),
        caps: Caps {
            steer: SteerCap::Native,
            deltas: true,
            resume: true,
            subagents: true,
            per_turn_permission: true,
            structured_output: StructuredOutput::Schema,
            sandbox: vec![SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite, SandboxMode::Bypass],
            tools: ToolsKind::Native,
            vision: true,
            context_window: None,
            efforts: strings(&["low", "medium", "high", "xhigh", "max"]),
        },
        usage_source: UsageSource::Stream,
        cost_basis: CostBasis::Subscription,
        transport: Transport::Https,
        allow_plain_http: false,
        roles_allowed: Role::ALL.into_iter().filter(|r| !matches!(r, Role::Router)).collect(),
        cli: Some(CliSpec {
            harness: "claude".into(),
            binary: "claude".into(),
            preferred_paths: Vec::new(),
            fallback_paths: vec![
                home_path("", ".local/bin/claude"),
                home_path("", ".local/bin/claude.exe"),
                home_path("", ".claude/local/claude"),
            ],
            persistence_off_flag: "--no-session-persistence".into(),
            resume_argv: strings(&["claude", "--resume", "{id}"]),
            resume_hint: "Resume on {machine} as the same local user. Claude CLI and Desktop keep separate lists; a supported local Desktop can import the saved CLI session with /resume.".into(),
            documentation_url: Some("https://code.claude.com/docs/en/desktop#coming-from-the-cli".into()),
            isolation_help_args: Vec::new(),
            evidence_flags: strings(&[
                "--tools",
                "--strict-mcp-config",
                "--mcp-config",
                "--safe-mode",
                "--restricted",
                "--no-chrome",
                "--disable-slash-commands",
                "--no-session-persistence",
            ]),
            brainstorm_flags: strings(&[
                "--tools",
                "--allowedTools",
                "--strict-mcp-config",
                "--mcp-config",
                "--safe-mode",
                "--restricted",
                "--no-chrome",
                "--disable-slash-commands",
                "--json-schema",
            ]),
            features_args: Vec::new(),
            evidence_features: Vec::new(),
            brainstorm_features: Vec::new(),
            native_transport: Some("stream-json".into()),
            native_probe: Some(NativeProbe::AllFlags {
                args: Vec::new(),
                flags: strings(&["--input-format", "--replay-user-messages", "--session-id"]),
            }),
            screen_features: Vec::new(),
            screen_plugins: Vec::new(),
            // Claude in Chrome is the CLI's way to drive a browser; nothing else of it reaches the screen.
            screen_off_flags: strings(&["--no-chrome"]),
        }),
        agent_host: AgentHost::Session,
        computer_use: claude_computer_use(),
    }
}

/// The built-in spec of oh-my-pi (`omp`), driven over its RPC mode (`omp-rpc`).
pub fn omp() -> ProviderSpec {
    ProviderSpec {
        id: "omp".into(),
        kind: ProviderKind::AgentCli,
        driver: "omp-rpc".into(),
        caps: Caps {
            steer: SteerCap::Native,
            deltas: true,
            resume: true,
            subagents: true,
            per_turn_permission: true,
            structured_output: StructuredOutput::PostHoc,
            sandbox: vec![SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite, SandboxMode::Bypass],
            tools: ToolsKind::Native,
            vision: true,
            context_window: None,
            efforts: strings(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        },
        usage_source: UsageSource::Rpc,
        cost_basis: CostBasis::Metered,
        transport: Transport::Https,
        allow_plain_http: false,
        roles_allowed: Role::ALL.into_iter().filter(|r| !matches!(r, Role::Router)).collect(),
        cli: Some(CliSpec {
            harness: "omp".into(),
            binary: "omp".into(),
            preferred_paths: Vec::new(),
            fallback_paths: vec![home_path("", ".local/bin/omp"), home_path("", ".bun/bin/omp")],
            persistence_off_flag: "--no-session".into(),
            resume_argv: strings(&["omp", "--resume", "{id}"]),
            resume_hint: "Resume on {machine} as the same local user, with the same omp profile.".into(),
            documentation_url: Some("https://omp.sh/docs/rpc".into()),
            isolation_help_args: Vec::new(),
            evidence_flags: strings(&["--no-tools", "--no-extensions", "--no-session"]),
            brainstorm_flags: strings(&["--tools", "--no-extensions"]),
            features_args: Vec::new(),
            evidence_features: Vec::new(),
            brainstorm_features: Vec::new(),
            native_transport: Some("rpc".into()),
            native_probe: None,
            // omp drives a browser and the desktop from its `eval` tool, each behind its own setting
            // (`browser.enabled`, `computer.enabled`).
            screen_features: strings(&["browser", "computer"]),
            screen_plugins: Vec::new(),
            screen_off_flags: Vec::new(),
        }),
        agent_host: AgentHost::Session,
        computer_use: ComputerUseSpec::default(),
    }
}

/// An agent provider a Paseo daemon runs for Kordlet: the mode it runs in without a permission prompt (the bridge
/// grants none on the owner's behalf) and, where it has one, the mode that keeps it to reading and planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaseoProvider {
    /// Paseo's provider id.
    pub id: &'static str,
    pub unattended_mode: &'static str,
    pub read_only_mode: Option<&'static str>,
}

/// The providers the Paseo driver accepts; the first is the default when the enrollment names none.
pub const PASEO_PROVIDERS: [PaseoProvider; 3] = [
    PaseoProvider {
        id: "claude",
        unattended_mode: "bypassPermissions",
        read_only_mode: Some("plan"),
    },
    PaseoProvider {
        id: "codex",
        unattended_mode: "full-access",
        read_only_mode: None,
    },
    PaseoProvider {
        id: "omp",
        unattended_mode: "full",
        read_only_mode: None,
    },
];

/// The built-in spec of a Paseo daemon (`paseo-bridge`): Kordlet's bridge asks the local daemon to run one agent
/// (Claude Code, Codex or oh-my-pi) and streams its timeline. The daemon, not Kordlet, runs the agent
/// ([`AgentHost::ExternalDaemon`]), so the only sandbox modes are the daemon's own: unconfined, or a provider's
/// planning mode for a read-only stage.
pub fn paseo() -> ProviderSpec {
    ProviderSpec {
        id: "paseo".into(),
        kind: ProviderKind::AgentCli,
        driver: "paseo-bridge".into(),
        caps: Caps {
            steer: SteerCap::Native,
            deltas: true,
            resume: false,
            subagents: true,
            per_turn_permission: true,
            structured_output: StructuredOutput::PostHoc,
            sandbox: vec![SandboxMode::ReadOnly, SandboxMode::Bypass],
            tools: ToolsKind::Native,
            vision: true,
            context_window: None,
            efforts: strings(&["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"]),
        },
        usage_source: UsageSource::Stream,
        cost_basis: CostBasis::Subscription,
        transport: Transport::LoopbackHttp,
        allow_plain_http: false,
        roles_allowed: Role::ALL.into_iter().filter(|r| !matches!(r, Role::Router)).collect(),
        cli: Some(CliSpec {
            harness: "paseo".into(),
            binary: "node".into(),
            preferred_paths: Vec::new(),
            fallback_paths: Vec::new(),
            persistence_off_flag: String::new(),
            resume_argv: strings(&["paseo", "attach", "{id}"]),
            resume_hint: "The agent stays in the Paseo app on {machine}; open it there, or attach to it from a \
                          terminal on that machine."
                .into(),
            documentation_url: None,
            isolation_help_args: Vec::new(),
            evidence_flags: Vec::new(),
            brainstorm_flags: Vec::new(),
            features_args: Vec::new(),
            evidence_features: Vec::new(),
            brainstorm_features: Vec::new(),
            native_transport: Some("paseo-bridge".into()),
            native_probe: None,
            // The daemon starts the agent with its own configuration: nothing per session reaches it
            // (`crate::paseo::driver`, which refuses a step granted computer use until the daemon supports screen controls).
            screen_features: Vec::new(),
            screen_plugins: Vec::new(),
            screen_off_flags: Vec::new(),
        }),
        agent_host: AgentHost::ExternalDaemon,
        computer_use: paseo_computer_use(),
    }
}

/// Features of the Codex CLI that a context-only answer switches off (`adapters.EVIDENCE_CODEX_FEATURES`).
const CODEX_EVIDENCE_FEATURES: [&str; 18] = [
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "hooks",
    "multi_agent",
    "browser_use",
    "computer_use",
    "in_app_browser",
    "image_generation",
    "memories",
    "workspace_dependencies",
    "code_mode_host",
    "code_mode",
    "goals",
    "request_permissions_tool",
    "tool_suggest",
    "enable_mcp_apps",
];

/// Features of the Codex CLI that see or drive the screen or a browser, switched off in every session not granted
/// computer use. A context-only answer and a brainstorm switch them off already (they are in
/// [`CODEX_EVIDENCE_FEATURES`]).
const CODEX_SCREEN_FEATURES: [&str; 3] = ["computer_use", "browser_use", "in_app_browser"];

/// Bundled Codex plugins that see or drive the screen or a browser, switched off in every session not granted
/// computer use: `computer-use` (the desktop), `unified-computer-use` (the desktop and browsers through one tool),
/// `chrome` (the owner's Chrome) and `browser` (a browser it starts). Codex 0.176.0 installs and enables all four
/// from its `openai-bundled` marketplace.
const CODEX_SCREEN_PLUGINS: [&str; 4] = [
    "computer-use@openai-bundled",
    "unified-computer-use@openai-bundled",
    "chrome@openai-bundled",
    "browser@openai-bundled",
];

/// The built-in spec of the Codex CLI. Both of its drivers (`codex-appserver`, with `codex-exec` as the fallback
/// before the first turn) serve this one provider.
pub fn codex() -> ProviderSpec {
    // Source inspection keeps the read-only shell and the mandatory code-mode host (`BRAINSTORM_CODEX_FEATURES`).
    let brainstorm: Vec<String> = CODEX_EVIDENCE_FEATURES
        .iter()
        .filter(|f| !matches!(**f, "shell_tool" | "unified_exec" | "code_mode_host" | "code_mode"))
        .map(|f| (*f).to_string())
        .collect();
    ProviderSpec {
        id: "codex".into(),
        kind: ProviderKind::AgentCli,
        driver: "codex-appserver".into(),
        caps: Caps {
            steer: SteerCap::Native,
            deltas: true,
            resume: true,
            subagents: false,
            per_turn_permission: false,
            structured_output: StructuredOutput::PostHoc,
            sandbox: vec![SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite, SandboxMode::Bypass],
            tools: ToolsKind::Native,
            vision: true,
            context_window: None,
            efforts: strings(&["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"]),
        },
        usage_source: UsageSource::Rpc,
        cost_basis: CostBasis::Subscription,
        transport: Transport::Https,
        allow_plain_http: false,
        roles_allowed: Role::ALL.into_iter().filter(|r| !matches!(r, Role::Router)).collect(),
        cli: Some(CliSpec {
            harness: "codex".into(),
            binary: "codex".into(),
            preferred_paths: vec![home_path_abs("macos", "/Applications/Codex.app/Contents/Resources/codex")],
            fallback_paths: vec![home_path_abs("macos", "/Applications/Codex.app/Contents/Resources/codex")],
            persistence_off_flag: "--ephemeral".into(),
            resume_argv: strings(&["codex", "resume", "{id}"]),
            resume_hint: "Resume this saved session on {machine} using the same local user and Codex history. Its worktree belongs to that machine; it is not automatically a chat on another device.".into(),
            documentation_url: Some("https://learn.chatgpt.com/docs/developer-commands?surface=cli".into()),
            isolation_help_args: strings(&["exec"]),
            evidence_flags: strings(&["--ignore-user-config", "--ignore-rules", "--ephemeral", "--strict-config", "--disable"]),
            brainstorm_flags: strings(&["--ignore-user-config", "--strict-config", "--disable"]),
            features_args: strings(&["features", "list"]),
            evidence_features: strings(&CODEX_EVIDENCE_FEATURES),
            brainstorm_features: brainstorm,
            native_transport: Some("app-server".into()),
            native_probe: Some(NativeProbe::UsageLine { subcommand: "app-server".into() }),
            screen_features: strings(&CODEX_SCREEN_FEATURES),
            screen_plugins: strings(&CODEX_SCREEN_PLUGINS),
            screen_off_flags: Vec::new(),
        }),
        agent_host: AgentHost::Session,
        computer_use: codex_computer_use(),
    }
}

/// The screenshot prompt of a desktop live check (`{path}` is filled by the worker).
const DESKTOP_LIVE_PROMPT: &str = "This is a computer-use check. Use your computer-use tool to take exactly one \
screenshot of the screen and save that image as a PNG file at {path}. Do not click, type, open or change anything, \
and do not run other commands. Reply with the single word done.";

/// The screenshot prompt of a browser live check.
const BROWSER_LIVE_PROMPT: &str = "This is a computer-use check. Use your browser tool to open https://example.com/ \
in a browser tab, take exactly one screenshot of that page and save that image as a PNG file at {path}. Do not \
click, type or change anything, and do not run other commands. Reply with the single word done.";

fn plain_check_failures() -> LevelSpec {
    LevelSpec {
        on_args: Vec::new(),
        off_args: Vec::new(),
        host_needs: Vec::new(),
        checks: Vec::new(),
        live_prompt: String::new(),
        live_tools: Vec::new(),
        settle_apps: None,
        settle_sites: None,
    }
}

/// Codex: desktop is the `computer_use` feature with the `computer-use@openai-bundled` plugin; browser is the
/// `browser_use` feature. `--disable` is how a context-only answer and a brainstorm switch them off
/// ([`CODEX_EVIDENCE_FEATURES`]).
fn codex_computer_use() -> ComputerUseSpec {
    ComputerUseSpec {
        config_files: vec![ComputerUseConfigFile {
            directory: home_path("", ".codex"),
            directory_env: "CODEX_HOME".into(),
            file: "config.toml".into(),
        }],
        desktop: Some(LevelSpec {
            on_args: strings(&["--enable", "computer_use"]),
            off_args: strings(&["--disable", "computer_use"]),
            host_needs: vec![HostNeed::GuiSession, HostNeed::ScreenRecording, HostNeed::Accessibility],
            checks: vec![
                Check::Feature {
                    name: "computer_use".into(),
                    reason: "Codex does not report the computer_use feature".into(),
                },
                Check::ListedLine {
                    args: strings(&["plugin", "list"]),
                    name: "computer-use@openai-bundled".into(),
                    marker: "installed, enabled".into(),
                    reason: "The Codex computer-use plugin (computer-use@openai-bundled) is not installed and enabled"
                        .into(),
                },
            ],
            live_prompt: DESKTOP_LIVE_PROMPT.into(),
            live_tools: strings(&["computer_use", "computer-use", "cua_repl"]),
            // No documented way to approve an app or a site ahead of time in a private CLI home.
            settle_apps: None,
            settle_sites: None,
        }),
        browser: Some(LevelSpec {
            on_args: strings(&["--enable", "browser_use"]),
            off_args: strings(&["--disable", "browser_use"]),
            host_needs: vec![HostNeed::GuiSession, HostNeed::ScreenRecording, HostNeed::Accessibility],
            checks: vec![Check::Feature {
                name: "browser_use".into(),
                reason: "Codex does not report the browser_use feature".into(),
            }],
            live_prompt: BROWSER_LIVE_PROMPT.into(),
            live_tools: strings(&["browser_use", "browser-use", "browser", "cua_repl"]),
            // No documented way to approve an app or a site ahead of time in a private CLI home.
            settle_apps: None,
            settle_sites: None,
        }),
    }
}

/// Claude Code: browser only, through `--chrome` (Claude in Chrome), off with `--no-chrome`. Claude never reports
/// desktop (the owner's decision), so there is no desktop entry.
fn claude_computer_use() -> ComputerUseSpec {
    ComputerUseSpec {
        config_files: vec![ComputerUseConfigFile {
            directory: home_path("", ".claude"),
            directory_env: "CLAUDE_CONFIG_DIR".into(),
            file: "settings.json".into(),
        }],
        desktop: None,
        browser: Some(LevelSpec {
            on_args: strings(&["--chrome"]),
            off_args: strings(&["--no-chrome"]),
            host_needs: vec![HostNeed::GuiSession, HostNeed::ScreenRecording, HostNeed::Accessibility],
            checks: vec![
                Check::HelpFlag {
                    flag: "--chrome".into(),
                    reason: "This Claude CLI does not offer --chrome".into(),
                },
                Check::BrowserExtension {
                    manifests: vec![
                        home_path(
                            "macos",
                            "Library/Application Support/Google/Chrome/NativeMessagingHosts/com.anthropic.claude_code_browser_extension.json",
                        ),
                        home_path(
                            "linux",
                            ".config/google-chrome/NativeMessagingHosts/com.anthropic.claude_code_browser_extension.json",
                        ),
                    ],
                    origin: "chrome-extension://fcoeoabgfenejglbffodgkkbkcdhcgfn/".into(),
                    bridge_dir: "/tmp/claude-mcp-browser-bridge-{user}".into(),
                    reason_missing: "Chrome extension not installed".into(),
                    reason_not_connected: "Chrome extension not connected".into(),
                    reason_unverified: "Chrome extension connection could not be verified".into(),
                    connection_probe: Some(McpConnectionProbe {
                        args: strings(&["--claude-in-chrome-mcp"]),
                        tool: "tabs_context_mcp".into(),
                        params: serde_json::json!({"createIfEmpty": false}),
                        result_array: "availableTabs".into(),
                    }),
                },
            ],
            live_prompt: BROWSER_LIVE_PROMPT.into(),
            live_tools: strings(&["claude-in-chrome", "chrome"]),
            // No documented way to approve an app or a site ahead of time in a private CLI home.
            settle_apps: None,
            settle_sites: None,
        }),
    }
}

/// Paseo: both levels, at whatever level the Paseo daemon reports for the enrolled provider. The daemon today
/// reports no such field, so Paseo reads as none, honestly.
fn paseo_computer_use() -> ComputerUseSpec {
    let daemon = || Check::DaemonReport {
        binary: "paseo".into(),
        args: strings(&["provider", "ls", "--json"]),
        provider_key: "provider".into(),
        level_key: "computerUse".into(),
        reason: "The Paseo daemon reports no {level} computer use for {provider}".into(),
    };
    ComputerUseSpec {
        config_files: Vec::new(),
        desktop: Some(LevelSpec {
            host_needs: vec![HostNeed::GuiSession, HostNeed::ScreenRecording, HostNeed::Accessibility],
            checks: vec![daemon()],
            live_prompt: DESKTOP_LIVE_PROMPT.into(),
            live_tools: strings(&["computer_use", "computer-use"]),
            ..plain_check_failures()
        }),
        browser: Some(LevelSpec {
            host_needs: vec![HostNeed::GuiSession, HostNeed::ScreenRecording, HostNeed::Accessibility],
            checks: vec![daemon()],
            live_prompt: BROWSER_LIVE_PROMPT.into(),
            live_tools: strings(&["browser_use", "browser-use", "browser", "chrome"]),
            ..plain_check_failures()
        }),
    }
}

/// An API provider served by Kordlet's own tool loop.
fn api(
    id: &str,
    kind: ProviderKind,
    cost_basis: CostBasis,
    usage_source: UsageSource,
    transport: Transport,
) -> ProviderSpec {
    ProviderSpec {
        id: id.into(),
        kind,
        driver: "api-loop".into(),
        caps: Caps {
            steer: SteerCap::NextTurn,
            deltas: true,
            resume: false,
            subagents: false,
            per_turn_permission: true,
            structured_output: StructuredOutput::PostHoc,
            sandbox: vec![SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite],
            tools: ToolsKind::KordletLoop,
            vision: false,
            context_window: None,
            efforts: Vec::new(),
        },
        usage_source,
        cost_basis,
        transport,
        allow_plain_http: false,
        // Agent work on an API loop runs only after it passes conformance and the gate; until then these roles.
        roles_allowed: vec![
            Role::Reader,
            Role::Concierge,
            Role::Router,
            Role::Consolidator,
            Role::Judge,
            Role::Improver,
        ],
        cli: None,
        agent_host: AgentHost::Session,
        computer_use: ComputerUseSpec::default(),
    }
}

/// The presets a `[[provider]]` table may start from (`preset = "..."`): the Anthropic Messages API, OpenRouter's
/// chat API and any OpenAI-compatible endpoint (a local model server among them, reached on loopback or with an
/// explicit `allow_plain_http`).
pub fn presets() -> Vec<ProviderSpec> {
    vec![
        api(
            "anthropic-api",
            ProviderKind::ApiMessages,
            CostBasis::Metered,
            UsageSource::Headers,
            Transport::Https,
        ),
        api(
            "openrouter",
            ProviderKind::ApiChat,
            CostBasis::Metered,
            UsageSource::Endpoint,
            Transport::Https,
        ),
        api(
            "openai-compatible",
            ProviderKind::ApiChat,
            CostBasis::Local,
            UsageSource::None,
            Transport::LoopbackHttp,
        ),
    ]
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn home_path(os: &str, path: &str) -> KnownPath {
    KnownPath {
        os: os.into(),
        home_relative: true,
        path: path.into(),
    }
}

fn home_path_abs(os: &str, path: &str) -> KnownPath {
    KnownPath {
        os: os.into(),
        home_relative: false,
        path: path.into(),
    }
}

/// The providers of a deployment, by id.
#[derive(Debug, Clone)]
pub struct Registry {
    specs: BTreeMap<String, ProviderSpec>,
}

#[derive(Deserialize)]
struct Table {
    #[serde(default)]
    provider: Vec<toml::Table>,
}

/// A `[[provider]]` table as a spec: the table itself, or a preset (`preset = "openrouter"`) with the table's keys
/// laid over it (`id` must be given; nested tables such as `caps` are replaced key by key).
fn spec_of(mut table: toml::Table) -> Result<ProviderSpec, RegistryError> {
    let preset = match table.remove("preset") {
        None => None,
        Some(toml::Value::String(name)) => Some(
            presets()
                .into_iter()
                .find(|p| p.id == name)
                .ok_or_else(|| RegistryError::Parse(format!("unknown preset `{name}`")))?,
        ),
        Some(_) => return Err(RegistryError::Parse("`preset` must be a name".into())),
    };
    let merged = match preset {
        None => table,
        Some(p) => {
            let mut base = toml::Table::try_from(&p).map_err(|e| RegistryError::Parse(e.to_string()))?;
            for (key, value) in table {
                match (base.get_mut(&key), value) {
                    (Some(toml::Value::Table(b)), toml::Value::Table(over)) => {
                        for (k, v) in over {
                            b.insert(k, v);
                        }
                    }
                    (_, value) => {
                        base.insert(key, value);
                    }
                }
            }
            base
        }
    };
    toml::Value::Table(merged)
        .try_into::<ProviderSpec>()
        .map_err(|e| RegistryError::Parse(e.message().to_string()))
}

impl Registry {
    /// The built-in providers.
    pub fn builtin() -> Registry {
        let mut specs = BTreeMap::new();
        for spec in [claude_code(), codex(), omp(), paseo()] {
            specs.insert(spec.id.clone(), spec);
        }
        Registry { specs }
    }

    /// The built-in providers and the `[[provider]]` tables of `text`. Each added spec is validated; an id that is
    /// built in or defined twice is refused, so a configuration cannot quietly redefine what a driver is.
    pub fn from_toml(text: &str) -> Result<Registry, RegistryError> {
        let table: Table = toml::from_str(text).map_err(|e| RegistryError::Parse(e.message().to_string()))?;
        let mut registry = Registry::builtin();
        for raw in table.provider {
            let spec = spec_of(raw)?;
            validate_spec(&spec)?;
            if registry.specs.contains_key(&spec.id) {
                return Err(RegistryError::Duplicate(spec.id));
            }
            registry.specs.insert(spec.id.clone(), spec);
        }
        Ok(registry)
    }

    /// The spec of `id`.
    pub fn get(&self, id: &str) -> Option<&ProviderSpec> {
        self.specs.get(id)
    }

    /// The spec whose CLI is called `harness` in v1.
    pub fn by_harness(&self, harness: &str) -> Option<&ProviderSpec> {
        self.specs
            .values()
            .find(|s| s.cli.as_ref().is_some_and(|c| c.harness == harness))
    }

    /// Every spec, by id.
    pub fn all(&self) -> impl Iterator<Item = &ProviderSpec> {
        self.specs.values()
    }

    /// Checks an enrollment's configuration against the provider it names: the provider exists, the effort is one
    /// it accepts, and the argv has no empty or NUL-carrying argument.
    pub fn check_config(&self, cfg: &ExecutorConfig) -> Result<&ProviderSpec, crate::contract::Refusal> {
        let refuse = |reason: String| crate::contract::Refusal { reason };
        let spec = self
            .get(&cfg.provider)
            .ok_or_else(|| refuse(format!("unknown provider `{}`", cfg.provider)))?;
        if let Some(effort) = &cfg.effort
            && !spec.caps.efforts.contains(effort)
        {
            return Err(refuse(format!("`{effort}` is not a reasoning effort of {}", spec.id)));
        }
        if cfg.args.iter().any(|a| a.is_empty() || a.contains('\0')) {
            return Err(refuse("Harness args must be an argv list".into()));
        }
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_specs_are_valid_and_found_by_harness() {
        let r = Registry::builtin();
        for spec in r.all() {
            validate_spec(spec).unwrap();
        }
        assert_eq!(r.by_harness("claude").map(|s| s.id.as_str()), Some("claude-code"));
        assert_eq!(r.by_harness("codex").map(|s| s.id.as_str()), Some("codex"));
        assert!(r.by_harness("other").is_none());
    }

    #[test]
    fn only_an_agent_an_external_daemon_runs_is_unconfined_by_kordlet() {
        let r = Registry::builtin();
        let paseo = r.by_harness("paseo").expect("the paseo spec");
        assert_eq!(paseo.agent_host, AgentHost::ExternalDaemon);
        assert!(!paseo.confined_by_kordlet());
        assert!(!paseo.supports_sandbox(SandboxMode::WorkspaceWrite));
        for spec in r.all().filter(|s| s.id != "paseo") {
            assert!(spec.confined_by_kordlet(), "{}", spec.id);
        }
        // A table that does not say who runs the agent runs it as a session process.
        let mut other = codex();
        other.id = "other".into();
        let text = toml::to_string(&Table2 { provider: vec![other] }).unwrap();
        let text: String = text
            .lines()
            .filter(|l| !l.starts_with("agent_host"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("agent_host"));
        let r = Registry::from_toml(&text).unwrap();
        assert_eq!(r.get("other").map(|s| s.agent_host), Some(AgentHost::Session));
        assert!(PASEO_PROVIDERS.iter().all(|p| !p.unattended_mode.is_empty()));
    }

    #[test]
    fn a_provider_is_a_table() {
        let text = r#"
            [[provider]]
            id = "local-model"
            kind = "api_chat"
            driver = "api-loop"
            usage_source = "none"
            cost_basis = "local"
            transport = "loopback_http"
            roles_allowed = ["concierge", "judge"]
            [provider.caps]
            steer = "none"
            deltas = true
            resume = false
            subagents = false
            per_turn_permission = false
            structured_output = "post_hoc"
            sandbox = []
            tools = "kordlet_loop"
            vision = false
        "#;
        let r = Registry::from_toml(text).unwrap();
        assert!(
            r.get("local-model")
                .is_some_and(|s| s.allows(Role::Judge) && !s.allows(Role::Implementer))
        );
        assert!(r.get("codex").is_some());
    }

    #[test]
    fn a_configuration_cannot_redefine_a_driver_or_allow_plain_http_quietly() {
        let mut spec = codex();
        spec.id = "x".into();
        spec.driver = "api-loop".into();
        assert!(validate_spec(&spec).is_err());
        let mut api = codex();
        api.id = "y".into();
        api.kind = ProviderKind::ApiChat;
        api.driver = "api-loop".into();
        api.cli = None;
        api.transport = Transport::Http;
        assert!(validate_spec(&api).is_err());
        api.allow_plain_http = true;
        assert!(validate_spec(&api).is_ok());
        let text = toml::to_string(&Table2 {
            provider: vec![codex()],
        })
        .unwrap();
        assert_eq!(
            Registry::from_toml(&text).unwrap_err(),
            RegistryError::Duplicate("codex".into())
        );
    }

    #[derive(Serialize)]
    struct Table2 {
        provider: Vec<ProviderSpec>,
    }

    #[test]
    fn a_third_provider_is_a_preset_and_a_few_lines_of_configuration() {
        let text = r#"
            [[provider]]
            preset = "openai-compatible"
            id = "lan-model"
            transport = "http"
            allow_plain_http = true
            [provider.caps]
            context_window = 131072

            [[provider]]
            preset = "openrouter"
            id = "openrouter"
        "#;
        let r = Registry::from_toml(text).unwrap();
        let lan = r.get("lan-model").expect("the preset-based provider");
        assert_eq!((lan.driver.as_str(), lan.transport), ("api-loop", Transport::Http));
        assert_eq!(lan.caps.context_window, Some(131072));
        assert_eq!(
            lan.caps.tools,
            ToolsKind::KordletLoop,
            "the rest of `caps` comes from the preset"
        );
        assert!(lan.allows(Role::Judge) && !lan.allows(Role::Implementer));
        assert_eq!(r.get("openrouter").map(|p| p.cost_basis), Some(CostBasis::Metered));
        // Plain HTTP still needs the explicit allowance, preset or not.
        let refused =
            Registry::from_toml("[[provider]]\npreset = \"openai-compatible\"\nid = \"x\"\ntransport = \"http\"\n");
        assert!(matches!(refused, Err(RegistryError::Invalid { .. })));
        assert!(Registry::from_toml("[[provider]]\npreset = \"nope\"\nid = \"x\"\n").is_err());
        for p in presets() {
            assert_eq!(validate_spec(&p), Ok(()), "{}", p.id);
        }
    }

    #[test]
    fn the_example_providers_file_is_a_valid_registry() {
        let r = Registry::from_toml(include_str!("../../../examples/providers.example.toml")).expect("parses");
        for id in ["local-model", "anthropic", "router-model", "claude-code", "codex"] {
            assert!(r.get(id).is_some(), "{id}");
        }
    }

    // SCREEN-GUARD-01: what switches screen control off is data of each CLI's spec. Codex's screen features are in the
    // context-only answer's and the brainstorm's own sets (so those stages never disable one twice), and a table that
    // names none of the lists reads as empty ones.
    #[test]
    fn the_screen_lists_are_data_of_each_cli() {
        let r = Registry::builtin();
        let cli = |id: &str| r.get(id).and_then(|s| s.cli.clone()).unwrap();
        let codex_cli = cli("codex");
        assert_eq!(
            codex_cli.screen_features,
            ["computer_use", "browser_use", "in_app_browser"]
        );
        assert!(
            codex_cli
                .screen_plugins
                .contains(&"computer-use@openai-bundled".to_string())
        );
        assert_eq!(codex_cli.screen_plugins.len(), 4);
        assert!(codex_cli.screen_off_flags.is_empty());
        for feature in &codex_cli.screen_features {
            assert!(codex_cli.evidence_features.contains(feature) && codex_cli.brainstorm_features.contains(feature));
        }
        assert_eq!(cli("claude-code").screen_off_flags, ["--no-chrome"]);
        assert!(cli("claude-code").evidence_flags.contains(&"--no-chrome".to_string()));
        assert_eq!(cli("omp").screen_features, ["browser", "computer"]);
        let paseo = cli("paseo");
        assert!(
            paseo.screen_features.is_empty() && paseo.screen_plugins.is_empty() && paseo.screen_off_flags.is_empty()
        );
        let mut other = codex();
        other.id = "other".into();
        let text = toml::to_string(&Table2 { provider: vec![other] }).unwrap();
        let text: String = text
            .lines()
            .filter(|l| !l.starts_with("screen_"))
            .collect::<Vec<_>>()
            .join("\n");
        let r = Registry::from_toml(&text).unwrap();
        let read = r.get("other").and_then(|s| s.cli.clone()).unwrap();
        assert!(read.screen_features.is_empty() && read.screen_plugins.is_empty() && read.screen_off_flags.is_empty());
        assert!(!crate::contract::SessionSpec::new("implement", "/w", "p").computer_use);
    }

    #[test]
    fn config_checks_name_the_reason() {
        let r = Registry::builtin();
        let mut cfg = ExecutorConfig::new("claude-code");
        assert!(r.check_config(&cfg).is_ok());
        cfg.effort = Some("turbo".into());
        assert!(r.check_config(&cfg).unwrap_err().reason.contains("turbo"));
        cfg.effort = None;
        cfg.args = vec!["".into()];
        assert!(r.check_config(&cfg).is_err());
        assert!(r.check_config(&ExecutorConfig::new("nope")).is_err());
    }

    /// COMPUTER-USE-REQUEST-01: a provider defined as data, whose desktop level approves apps and sites ahead of time
    /// in a JSON file of the session's private CLI home and whose browser level approves neither.
    fn settling_agent(desktop_settle: &str) -> String {
        format!(
            r#"
[[provider]]
id = "newagent"
kind = "agent_cli"
driver = "claude-cli"
usage_source = "stream"
cost_basis = "subscription"
transport = "https"
roles_allowed = ["implementer"]
[provider.caps]
steer = "native"
deltas = true
resume = true
subagents = false
per_turn_permission = false
structured_output = "post_hoc"
sandbox = ["bypass"]
tools = "native"
vision = true
efforts = []
[provider.cli]
harness = "newagent"
binary = "newagent"
persistence_off_flag = "--no-save"
resume_argv = ["newagent", "resume", "{{id}}"]
resume_hint = "Resume."
evidence_flags = []
brainstorm_flags = []
[provider.computer_use.desktop]
on_args = ["--desktop"]
off_args = ["--no-desktop"]
live_prompt = "save {{path}}"
live_tools = ["desk"]
{desktop_settle}
[[provider.computer_use.desktop.checks]]
kind = "help_flag"
flag = "--desktop"
reason = "no desktop"
[provider.computer_use.browser]
on_args = ["--web"]
off_args = ["--no-web"]
live_prompt = "save {{path}}"
live_tools = ["web"]
[[provider.computer_use.browser.checks]]
kind = "help_flag"
flag = "--web"
reason = "no web"
"#
        )
    }

    const SETTLES: &str = "settle_apps = { file = \"settings.json\", format = \"json\", key = [\"computer\", \"apps\"] }\n\
        settle_sites = { file = \"settings.json\", format = \"json\", key = [\"computer\", \"sites\"] }";

    fn request(level: &str, apps: &[&str], sites: &[&str]) -> kordlet_types::link::ComputerUseRequest {
        kordlet_types::link::ComputerUseRequest::parse(
            &serde_json::json!({"level": level, "apps": apps, "sites": sites}),
        )
        .unwrap()
    }

    // COMPUTER-USE-REQUEST-01: no built-in agent can approve an app or a site ahead of time (none documents a way to in a
    // private CLI home), so each names every listed app and site it cannot settle; a request that lists nothing it can.
    #[test]
    fn the_built_in_agents_settle_no_app_and_no_site() {
        let r = Registry::builtin();
        for id in ["claude-code", "codex", "omp", "paseo"] {
            let cu = &r.get(id).unwrap().computer_use;
            assert_eq!(cu.settle_caps(), (false, false), "{id}");
            for (_, level) in cu.levels() {
                assert!(level.settle_apps.is_none() && level.settle_sites.is_none(), "{id}");
            }
            let asked = request("desktop", &["Safari"], &["example.com"]);
            assert_eq!(cu.unsettled(&asked), ["Safari", "example.com"], "{id}");
            assert!(!cu.can_settle(&asked));
            assert!(cu.can_settle(&request("desktop", &[], &[])), "{id}");
            assert!(cu.can_settle(&request("browser", &[], &[])), "{id}");
        }
    }

    // A provider configured as data with a way to settle gets it, per level: its desktop level settles both lists, its
    // browser level neither.
    #[test]
    fn a_data_configured_agent_settles_what_its_levels_say() {
        let r = Registry::from_toml(&settling_agent(SETTLES)).unwrap();
        let cu = &r.by_harness("newagent").unwrap().computer_use;
        assert_eq!(cu.settle_caps(), (true, true));
        let way = cu.desktop.as_ref().unwrap().settle_apps.clone().unwrap();
        assert_eq!(way.format, SettleFormat::Json);
        assert_eq!(way.key, ["computer", "apps"]);
        assert!(cu.can_settle(&request("desktop", &["Safari"], &["example.com"])));
        assert_eq!(
            cu.unsettled(&request("browser", &[], &["example.com"])),
            ["example.com"]
        );
        let without = Registry::from_toml(&settling_agent("")).unwrap();
        assert_eq!(
            without.by_harness("newagent").unwrap().computer_use.settle_caps(),
            (false, false)
        );
    }

    #[test]
    fn a_settle_way_outside_the_home_or_with_apps_below_desktop_is_refused() {
        for bad in [
            "settle_apps = { file = \"../settings.json\", format = \"json\", key = [\"a\"] }",
            "settle_apps = { file = \"/etc/settings.json\", format = \"json\", key = [\"a\"] }",
            "settle_apps = { file = \"a/./b.json\", format = \"json\", key = [\"a\"] }",
            "settle_sites = { file = \"s.toml\", format = \"toml\", key = [] }",
            "settle_sites = { file = \"s.toml\", format = \"toml\", key = [\"\"] }",
        ] {
            assert!(Registry::from_toml(&settling_agent(bad)).is_err(), "{bad}");
        }
        let browser_apps = settling_agent("").replace(
            "live_tools = [\"web\"]",
            "live_tools = [\"web\"]\nsettle_apps = { file = \"s.json\", format = \"json\", key = [\"apps\"] }",
        );
        assert!(Registry::from_toml(&browser_apps).is_err());
        assert!(
            Registry::from_toml(&settling_agent(
                "settle_sites = { file = \"cfg/s.toml\", format = \"toml\", key = [\"x\", \"sites\"] }"
            ))
            .is_ok()
        );
    }

    // COMPUTER-USE-REQUEST-01: a session turns on only the requested level and passes every other level's off flags.
    #[test]
    fn a_session_turns_on_only_its_requested_level() {
        use kordlet_types::link::ComputerUseLevel;
        let codex = codex().computer_use;
        assert_eq!(
            codex.session_args(ComputerUseLevel::Browser),
            ["--enable", "browser_use", "--disable", "computer_use"]
        );
        assert_eq!(
            codex.session_args(ComputerUseLevel::Desktop),
            ["--enable", "computer_use", "--disable", "browser_use"]
        );
        let claude = claude_code().computer_use;
        assert_eq!(claude.session_args(ComputerUseLevel::Browser), ["--chrome"]);
        assert_eq!(
            claude.session_args(ComputerUseLevel::Desktop),
            ["--no-chrome"],
            "Claude has no desktop level: its browser stays off"
        );
        assert!(omp().computer_use.session_args(ComputerUseLevel::Desktop).is_empty());
    }

    #[test]
    fn a_settle_way_replaces_earlier_grants_and_keeps_unrelated_settings() {
        let json_way = SettleWay {
            file: "settings.json".into(),
            format: SettleFormat::Json,
            key: vec!["computer".into(), "apps".into()],
        };
        let names = vec!["Safari".to_string(), "Notes".to_string()];
        let held = br#"{"model": "m", "computer": {"apps": ["Notes", "Mail"]}}"#;
        let merged: serde_json::Value = serde_json::from_slice(&json_way.merge(Some(held), &names).unwrap()).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({"model": "m", "computer": {"apps": ["Safari", "Notes"]}})
        );
        let fresh: serde_json::Value = serde_json::from_slice(&json_way.merge(None, &names).unwrap()).unwrap();
        assert_eq!(fresh, serde_json::json!({"computer": {"apps": ["Safari", "Notes"]}}));
        assert!(
            json_way
                .merge(Some(br#"{"computer": {"apps": "Safari"}}"#), &names)
                .is_err()
        );
        assert!(json_way.merge(Some(br#"{"computer": 3}"#), &names).is_err());
        assert!(json_way.merge(Some(b"[1]"), &names).is_err());
        let toml_way = SettleWay {
            file: "config.toml".into(),
            format: SettleFormat::Toml,
            key: vec!["sites".into(), "allowed".into()],
        };
        let out = toml_way
            .merge(
                Some(b"model = \"m\"\n[sites]\nallowed = [\"a.example\"]\n"),
                &["b.example".to_string()],
            )
            .unwrap();
        let read: toml::Table = toml::from_str(std::str::from_utf8(&out).unwrap()).unwrap();
        assert_eq!(read["model"].as_str(), Some("m"));
        assert_eq!(
            read["sites"]["allowed"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>(),
            ["b.example"]
        );
        assert!(toml_way.merge(Some(b"sites = 1\n"), &names).is_err());
        let revoked: toml::Table =
            toml::from_str(std::str::from_utf8(&toml_way.merge(Some(&out), &[]).unwrap()).unwrap()).unwrap();
        assert!(revoked["sites"]["allowed"].as_array().unwrap().is_empty());
        let revoked: serde_json::Value = serde_json::from_slice(&json_way.merge(Some(held), &[]).unwrap()).unwrap();
        assert_eq!(revoked, serde_json::json!({"model": "m", "computer": {"apps": []}}));
    }
}
