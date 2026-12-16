//! Capability probes: what an installed CLI can really do, found without spending a token.
//!
//! A probe reads `--help`, a features listing or a read-only MCP connection status, never calls a model, and fails closed: a binary that cannot be
//! found or run, a listing that does not name a required flag, an output that is cut off: each means "unsupported",
//! never "probably fine". Port of `swarmhub/adapters.py:113-248` (binary resolution, the evidence and brainstorm
//! isolation probes, the session label, transport choice). The flags themselves are data of the provider's
//! [`CliSpec`], so a new CLI is a spec and not a code change.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use kordlet_proc::run::CollectSink;
use kordlet_proc::{BoundedCommand, CancelToken, run};

use crate::registry::{CliSpec, ExecutorConfig, KnownPath, NativeProbe};

/// The most of a probe's output that is read (`adapters._help_text`).
pub const PROBE_OUTPUT_CHARS: usize = 60_000;
/// The time a probe may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most characters of a session label (`adapters.session_label`).
pub const LABEL_CHARS: usize = 80;

/// Why a probe says "unsupported".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeFailure {
    #[error("{0} executable unavailable; configure its binary path")]
    BinaryMissing(String),
    #[error("Installed harness does not support {0}")]
    Unsupported(&'static str),
    #[error("Installed harness lacks required {what}: {missing}")]
    Missing { what: &'static str, missing: String },
}

/// The system a binary is looked up in: injected so a probe is testable without the real `PATH` and home.
#[derive(Debug, Clone)]
pub struct Env {
    /// The value of `PATH`.
    pub path: std::ffi::OsString,
    pub home: Option<PathBuf>,
    /// `macos`, `linux` or `windows`.
    pub os: &'static str,
}

impl Env {
    /// The running system.
    pub fn current() -> Env {
        Env {
            path: std::env::var_os("PATH").unwrap_or_default(),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
            os: std::env::consts::OS,
        }
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `shutil.which`: a name with a separator is checked as it is, a bare name is searched on `PATH`. On Windows only
/// native executables are found (`.exe`, `.com`); a `.cmd` or `.bat` shim is never one.
pub fn which(name: &str, env: &Env) -> Option<PathBuf> {
    let candidates = |base: PathBuf| -> Vec<PathBuf> {
        if env.os == "windows" && base.extension().is_none() {
            vec![base.with_extension("exe"), base.with_extension("com")]
        } else {
            vec![base]
        }
    };
    if name.contains('/') || name.contains('\\') {
        return candidates(PathBuf::from(name)).into_iter().find(|p| is_executable(p));
    }
    std::env::split_paths(&env.path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| candidates(dir.join(name)))
        .find(|p| is_executable(p))
}

fn known(paths: &[KnownPath], env: &Env) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| p.os.is_empty() || p.os == env.os)
        .filter_map(|p| {
            if p.home_relative {
                env.home.as_ref().map(|h| h.join(&p.path))
            } else {
                Some(PathBuf::from(&p.path))
            }
        })
        .collect()
}

/// Set by test harnesses: [`resolve_binary`] accepts only a configured absolute path to an executable, with no
/// preferred install location and no `PATH` lookup.
pub const STRICT_BINARY_ENV: &str = "KORDLET_STRICT_CLI_BINARY";

/// The executable of a CLI (`adapters.resolve_binary`): a configured name or path; else a preferred install
/// location of the spec; else the CLI's own name on `PATH`. When the configured one has moved, the name on `PATH`
/// and then the known install locations are tried, so an update or a new installer does not strand an enrollment.
pub fn resolve_binary(cli: &CliSpec, configured: Option<&str>, env: &Env) -> Result<PathBuf, ProbeFailure> {
    let configured = configured.filter(|c| !c.is_empty());
    // Test harnesses set this so a missing fake fails the test instead of finding the developer's real CLI through a
    // preferred install location or `PATH`.
    if std::env::var_os(STRICT_BINARY_ENV).is_some() {
        return configured
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && is_executable(p))
            .ok_or_else(|| ProbeFailure::BinaryMissing(cli.harness.clone()));
    }
    let mut chosen: Option<String> = configured.map(str::to_string);
    if chosen.is_none()
        && let Some(preferred) = known(&cli.preferred_paths, env).into_iter().find(|p| is_executable(p))
    {
        chosen = Some(preferred.to_string_lossy().into_owned());
    }
    let wanted = chosen.clone().unwrap_or_else(|| cli.binary.clone());
    if let Some(found) = which(&wanted, env) {
        return Ok(found);
    }
    if chosen.is_some() {
        let fallback =
            which(&cli.binary, env).or_else(|| known(&cli.fallback_paths, env).into_iter().find(|p| is_executable(p)));
        if let Some(found) = fallback {
            return Ok(found);
        }
    }
    Err(ProbeFailure::BinaryMissing(cli.harness.clone()))
}

/// Runs a CLI with arguments and returns its standard output, or `None`.
pub trait ProbeRunner {
    /// The output of `<binary> <args>`, cut to [`PROBE_OUTPUT_CHARS`]; `None` when the command could not be run,
    /// timed out or exited non-zero. Never calls a model: callers pass only help, listing and status commands.
    fn output(&self, binary: &Path, args: &[&str]) -> Option<String>;
    /// A bounded token-free stdio protocol exchange. No answer is cached: a connection status must be current.
    /// The default refuses a transport that does not implement input, rather than starting a model session.
    fn output_with_input(&self, _binary: &Path, _args: &[&str], _input: &[u8]) -> Option<String> {
        None
    }
}

/// The real runner: a bounded process, answers cached by binary, its modification time and arguments
/// (`adapters._help_text` is cached the same way), so an upgraded binary is probed again.
#[derive(Default)]
pub struct ProcRunner {
    cache: Mutex<HashMap<CacheKey, Option<String>>>,
}

type CacheKey = (PathBuf, Option<SystemTime>, Vec<String>);

impl ProbeRunner for ProcRunner {
    fn output(&self, binary: &Path, args: &[&str]) -> Option<String> {
        let modified = std::fs::metadata(binary).and_then(|m| m.modified()).ok();
        let key = (
            binary.to_path_buf(),
            modified,
            args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>(),
        );
        if let Ok(cache) = self.cache.lock()
            && let Some(hit) = cache.get(&key)
        {
            return hit.clone();
        }
        let mut argv: Vec<std::ffi::OsString> = vec![binary.as_os_str().to_owned()];
        argv.extend(args.iter().map(|a| OsStr::new(a).to_owned()));
        let cwd = std::env::temp_dir();
        let cmd = BoundedCommand::new(argv, cwd, PROBE_TIMEOUT);
        let mut sink = CollectSink::default();
        let result = run(&cmd, &mut sink, &CancelToken::new());
        let answer = match result {
            Ok(r) if r.exit_code == Some(0) && !r.timed_out => {
                let text = String::from_utf8_lossy(&sink.stdout);
                Some(text.chars().take(PROBE_OUTPUT_CHARS).collect::<String>())
            }
            _ => None,
        };
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, answer.clone());
        }
        answer
    }

    fn output_with_input(&self, binary: &Path, args: &[&str], input: &[u8]) -> Option<String> {
        let mut argv: Vec<std::ffi::OsString> = vec![binary.as_os_str().to_owned()];
        argv.extend(args.iter().map(|a| OsStr::new(a).to_owned()));
        let mut cmd = BoundedCommand::new(argv, std::env::temp_dir(), PROBE_TIMEOUT);
        cmd.stdin = kordlet_proc::run::StdinSpec::Bytes(input.to_vec());
        cmd.caps.general = PROBE_OUTPUT_CHARS;
        cmd.caps.line = PROBE_OUTPUT_CHARS;
        stdio_probe_output(&cmd)
    }
}

/// Runs a bounded MCP status exchange and closes its entire process tree after the complete id=2 response. The
/// command already carries its session environment and sandbox wrapper. Server stdout is kept only long enough to
/// parse status; callers must never retain or report it because read-only tools may return private tab metadata.
pub fn stdio_probe_output(command: &BoundedCommand) -> Option<String> {
    use kordlet_proc::run::{StdinSpec, StdinWriter};
    struct StatusSink {
        stdout: Vec<u8>,
        token: CancelToken,
        writer: StdinWriter,
        after_initialize: Option<Vec<u8>>,
    }
    impl kordlet_proc::run::OutputSink for StatusSink {
        fn stdout(&mut self, bytes: &[u8]) {
            if self.stdout.len().saturating_add(bytes.len()) > PROBE_OUTPUT_CHARS {
                self.token.cancel();
                return;
            }
            self.stdout.extend_from_slice(bytes);
            for response in String::from_utf8_lossy(&self.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            {
                if response["jsonrpc"] != "2.0" {
                    continue;
                }
                if response["id"] == 1 && self.after_initialize.is_some() {
                    if response.get("error").is_some() || !response["result"]["protocolVersion"].is_string() {
                        self.writer.close();
                        self.token.terminal();
                        continue;
                    }
                    if let Some(rest) = self.after_initialize.take() {
                        let _ = self.writer.write(rest);
                        self.writer.close();
                    }
                }
                if response["id"] == 2 && (response.get("result").is_some() || response.get("error").is_some()) {
                    self.token.terminal();
                }
            }
        }
        fn stderr(&mut self, _: &[u8]) {}
    }
    let StdinSpec::Bytes(input) = &command.stdin else {
        return None;
    };
    let first_line = input.iter().position(|b| *b == b'\n')? + 1;
    let (feed, writer) = StdinSpec::feed(input[..first_line].to_vec());
    let mut command = command.clone();
    command.stdin = feed;
    let token = CancelToken::new();
    let mut sink = StatusSink {
        stdout: Vec::new(),
        token: token.clone(),
        writer,
        after_initialize: Some(input[first_line..].to_vec()),
    };
    let result = run(&command, &mut sink, &token).ok()?;
    ((!result.timed_out && !result.stdout_truncated && !result.stderr_truncated)
        && (result.exit_code == Some(0) || token.is_terminal()))
    .then(|| String::from_utf8_lossy(&sink.stdout).into_owned())
}

fn args_with_help<'a>(prefix: &'a [String], extra: &'a [&'a str]) -> Vec<&'a str> {
    prefix.iter().map(String::as_str).chain(extra.iter().copied()).collect()
}

/// What an isolation probe is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// A context-only answer: no tools, nothing saved.
    Evidence,
    /// Read-only brainstorming.
    Brainstorm,
}

/// Checks that the installed CLI can isolate `purpose`: its `--help` names every flag the spec requires and its
/// features listing, when the spec has one, names every feature (`adapters._evidence_capabilities`,
/// `_brainstorm_capabilities`). Any run that fails is "unsupported".
pub fn isolation(
    cli: &CliSpec,
    purpose: Isolation,
    binary: &Path,
    runner: &dyn ProbeRunner,
) -> Result<(), ProbeFailure> {
    let (flags, features, no_flags) = match purpose {
        Isolation::Evidence => (
            &cli.evidence_flags,
            &cli.evidence_features,
            ProbeFailure::Unsupported("context-only evidence isolation"),
        ),
        Isolation::Brainstorm => (
            &cli.brainstorm_flags,
            &cli.brainstorm_features,
            ProbeFailure::Unsupported("read-only brainstorming isolation"),
        ),
    };
    let help = runner
        .output(binary, &args_with_help(&cli.isolation_help_args, &["--help"]))
        .ok_or(no_flags.clone())?;
    if flags.iter().any(|f| !help.contains(f.as_str())) {
        return Err(no_flags);
    }
    if !cli.features_args.is_empty() {
        let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
        let listing = runner.output(binary, &args).ok_or(ProbeFailure::Missing {
            what: "isolation features",
            missing: "the features listing".into(),
        })?;
        let names = feature_names(&listing);
        if let Some(missing) = features.iter().find(|f| !names.contains(f.as_str())) {
            return Err(ProbeFailure::Missing {
                what: "isolation features",
                missing: missing.clone(),
            });
        }
    }
    Ok(())
}

/// The feature names of a features listing: the first word of each line.
fn feature_names(listing: &str) -> std::collections::HashSet<&str> {
    listing.lines().filter_map(|l| l.split_whitespace().next()).collect()
}

/// The screen features ([`CliSpec::screen_features`]) a session not granted computer use switches off: those the
/// installed CLI's features listing names, since the CLI refuses to start on a feature it does not know. It fails
/// closed: without a listing command, or when the listing cannot be read or names no screen feature, every screen
/// feature of the spec is returned, so a CLI that lacks one refuses to start instead of running with screen control
/// on. An isolation probe still requires its own features ([`isolation`]).
pub fn screen_features(cli: &CliSpec, binary: &Path, runner: &dyn ProbeRunner) -> Vec<String> {
    if cli.screen_features.is_empty() || cli.features_args.is_empty() {
        return cli.screen_features.clone();
    }
    let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
    let Some(listing) = runner.output(binary, &args) else {
        return cli.screen_features.clone();
    };
    let names = feature_names(&listing);
    let listed: Vec<String> = cli
        .screen_features
        .iter()
        .filter(|f| names.contains(f.as_str()))
        .cloned()
        .collect();
    // An empty or changed listing must not quietly remove every disable flag. On an older CLI with no screen
    // features this can refuse startup; doing so is safer than accepting a listing we cannot recognize.
    if listed.is_empty() {
        cli.screen_features.clone()
    } else {
        listed
    }
}

/// Which of `wanted` the installed CLI's features listing names, in `wanted`'s order (IDEAS-01: Codex's multi-agent
/// features). `None` when the spec has no listing command or the listing cannot be read: then nothing is known, and a
/// caller passes no flag for these features, since the CLI refuses to start on a feature it does not know.
pub fn listed_features(cli: &CliSpec, binary: &Path, runner: &dyn ProbeRunner, wanted: &[&str]) -> Option<Vec<String>> {
    if cli.features_args.is_empty() {
        return None;
    }
    let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
    let listing = runner.output(binary, &args)?;
    let names = feature_names(&listing);
    Some(
        wanted
            .iter()
            .filter(|f| names.contains(**f))
            .map(|f| (*f).to_string())
            .collect(),
    )
}

/// Whether a context-only answer is supported (`adapters.evidence_supported`): not switched off, not disabled, no
/// extra enrollment argv (it could weaken the isolation), and the isolation probe passes. Any error is `false`.
/// Whether a CLI can run a model call's workspace session (`kordlet_types::model_call`): a context-only answer's
/// flags (no user configuration, no execution rules, no saved session) and a brainstorm's feature switches. Fails
/// closed like [`isolation`].
pub fn model_call_isolation(cli: &CliSpec, binary: &Path, runner: &dyn ProbeRunner) -> Result<(), ProbeFailure> {
    isolation(cli, Isolation::Evidence, binary, runner)?;
    isolation(cli, Isolation::Brainstorm, binary, runner)
}

pub fn evidence_supported(cli: &CliSpec, cfg: &ExecutorConfig, env: &Env, runner: &dyn ProbeRunner) -> bool {
    // The private opt-out precedes any binary or help probing.
    if !cfg.context_only_enabled || !cfg.enabled || !cfg.args.is_empty() {
        return false;
    }
    match resolve_binary(cli, cfg.binary.as_deref(), env) {
        Ok(binary) => isolation(cli, Isolation::Evidence, &binary, runner).is_ok(),
        Err(_) => false,
    }
}

/// The transport a session of `stage` uses (`adapters.harness_transport`): `exec` (one process per turn), or the
/// CLI's native session transport for a steerable stage of an enrollment without extra argv. `auto` probes the
/// binary; an explicit choice of the native transport is taken as it is, anything else is `exec`.
pub fn transport_for(cli: &CliSpec, cfg: &ExecutorConfig, stage: &str, env: &Env, runner: &dyn ProbeRunner) -> String {
    let exec = "exec".to_string();
    let Some(native) = cli.native_transport.clone() else {
        return exec;
    };
    if !crate::steer::STEERABLE_STAGES.contains(&stage) || !cfg.args.is_empty() || !cfg.enabled {
        return exec;
    }
    if cfg.transport == native {
        return native;
    }
    if cfg.transport != "auto" {
        return exec;
    }
    let Ok(binary) = resolve_binary(cli, cfg.binary.as_deref(), env) else {
        return exec;
    };
    let supported = match &cli.native_probe {
        Some(NativeProbe::UsageLine { subcommand }) => runner
            .output(&binary, &[subcommand.as_str(), "--help"])
            .is_some_and(|text| has_usage_line(&text, subcommand)),
        Some(NativeProbe::AllFlags { args, flags }) => {
            let extra = args_with_help(args, &["--help"]);
            runner
                .output(&binary, &extra)
                .is_some_and(|text| flags.iter().all(|f| text.contains(f.as_str())))
        }
        None => false,
    };
    if supported { native } else { exec }
}

/// A line that starts `Usage: <word> <subcommand>` (the `(?m)^Usage: \S+ app-server\b` of v1).
fn has_usage_line(text: &str, subcommand: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.strip_prefix("Usage: ") else {
            return false;
        };
        let mut parts = rest.splitn(2, ' ');
        let program = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        !program.is_empty()
            && tail
                .strip_prefix(subcommand)
                .is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

/// Whether `--help` lists the `-n, --name` option, which names a session in the provider's resume picker
/// (`adapters._claude_names_sessions`).
pub fn names_sessions(help: &str) -> bool {
    help.lines().any(|l| {
        l.trim_start().strip_prefix("-n, --name").is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'))
        })
    })
}

/// A printable, bounded display name for a provider's resume picker (`adapters.session_label`):
/// `Kordlet <title> · <stage>` within 80 characters, the stage at most 24.
pub fn session_label(title: &str, stage: &str) -> String {
    let clean = |value: &str| -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| !c.is_control())
            .collect()
    };
    let stage_part: String = clean(stage).chars().take(24).collect();
    let suffix = format!(" · {stage_part}");
    let room = LABEL_CHARS.saturating_sub(suffix.chars().count());
    let head: String = format!("Kordlet {}", clean(title)).chars().take(room).collect();
    format!("{}{suffix}", head.trim_end())
}

// ---- COMPUTER-USE-01: does computer use really work here? ----------------------------------------------------------
//
// Everything below is driven by the data of a provider's `ComputerUseSpec` plus injected doubles: a [`ProbeRunner`], a
// [`HostFacts`] and a [`ProbeFs`]. No agent is named in this code: a new agent's computer use is a spec entry.

use kordlet_types::link::{COMPUTER_USE_REASON_CHARS, COMPUTER_USE_STALE_S, ComputerUseLevel};
use serde::{Deserialize, Serialize};

use crate::registry::{Check, HostNeed, LevelSpec, ProviderSpec};

/// The reason said when the live check has not run for a level that passed its token-free checks.
pub const LIVE_NOT_RUN: &str = "The live check has not run yet; ask for Check again";
/// The reason said when a live check passed for a CLI or settings that are no longer the ones in use.
pub const LIVE_FINGERPRINT_CHANGED: &str =
    "The CLI or its settings changed since the last live check; ask for Check again";
/// The reason said before any check has run.
pub const NOT_CHECKED_YET: &str = "Not checked yet";

/// What the host gives the process that starts sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    /// Whether a GUI login session exists; the `Err` is the plain reason.
    pub gui: Result<(), String>,
    /// Screen Recording granted to this process; `None` where the permission does not exist.
    pub screen_recording: Option<bool>,
    /// Accessibility granted to this process; `None` where the permission does not exist.
    pub accessibility: Option<bool>,
    /// The executable that starts sessions, named in a permission reason.
    pub process: String,
}

impl HostFacts {
    /// The running host, asked without any system prompt.
    pub fn current() -> HostFacts {
        HostFacts {
            gui: kordlet_proc::sysfacts::gui_session(),
            screen_recording: kordlet_proc::sysfacts::screen_recording_granted(),
            accessibility: kordlet_proc::sysfacts::accessibility_granted(),
            process: kordlet_proc::sysfacts::process_name(),
        }
    }

    /// Whether every need of a level is met; the `Err` names the permission and the process. A permission that does
    /// not exist on this system (`None`) is met: it cannot be missing.
    pub fn meets(&self, needs: &[HostNeed]) -> Result<(), String> {
        for need in needs {
            match need {
                HostNeed::GuiSession => self.gui.clone()?,
                HostNeed::ScreenRecording if self.screen_recording == Some(false) => {
                    return Err(format!("Screen Recording is not granted to {}", self.process));
                }
                HostNeed::Accessibility if self.accessibility == Some(false) => {
                    return Err(format!("Accessibility is not granted to {}", self.process));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The files and processes a browser check reads: injected so a test needs no real Chrome.
pub trait ProbeFs {
    /// A relevant configuration file's modification time and length, never its contents.
    fn file_stamp(&self, _path: &Path) -> Option<String> {
        None
    }
    /// A configuration directory override, separate from file data so tests do not read the user's environment.
    fn directory_env(&self, _name: &str) -> Option<PathBuf> {
        None
    }
    /// The text of a file, `None` when it cannot be read.
    fn read_text(&self, path: &Path) -> Option<String>;
    /// The entries of a directory as (name, is a socket); empty when it cannot be listed.
    fn list(&self, dir: &Path) -> Vec<(String, bool)>;
    /// Whether a process with this id is alive.
    fn pid_alive(&self, pid: u32) -> bool;
    /// The login name of the user the worker runs as.
    fn login_name(&self) -> String;
}

/// The real files and processes. It opens no socket: a socket is only recognised by its file type.
pub struct RealFs;

impl ProbeFs for RealFs {
    fn file_stamp(&self, path: &Path) -> Option<String> {
        let meta = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
        let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{}:{}", modified.as_nanos(), meta.len()))
    }

    fn directory_env(&self, name: &str) -> Option<PathBuf> {
        std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    fn read_text(&self, path: &Path) -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > 1_000_000 {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }

    fn list(&self, dir: &Path) -> Vec<(String, bool)> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .take(256)
            .map(|e| {
                let socket = e.file_type().is_ok_and(|t| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::FileTypeExt;
                        t.is_socket()
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = t;
                        false
                    }
                });
                (e.file_name().to_string_lossy().into_owned(), socket)
            })
            .collect()
    }

    fn pid_alive(&self, pid: u32) -> bool {
        kordlet_proc::tree::process(pid).is_some()
    }

    fn login_name(&self) -> String {
        ["USER", "LOGNAME", "USERNAME"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
    }
}

/// Everything a computer-use probe reads besides the spec.
pub struct ProbeCtx<'a> {
    pub env: &'a Env,
    pub runner: &'a dyn ProbeRunner,
    pub fs: &'a dyn ProbeFs,
    pub host: &'a HostFacts,
}

/// The provider an enrollment names in its driver settings (`provider`); a bridge driver's default is the first of
/// its provider list.
pub fn enrolled_provider(spec: &ProviderSpec, cfg: &ExecutorConfig) -> Option<String> {
    cfg.driver_settings
        .get("provider")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| (spec.driver == "paseo-bridge").then(|| crate::registry::PASEO_PROVIDERS[0].id.to_string()))
}

fn listing_names_feature(listing: &str, name: &str) -> bool {
    listing.lines().any(|line| line.split_whitespace().next() == Some(name))
}

fn listing_has_line(listing: &str, name: &str, marker: &str) -> bool {
    listing.lines().any(|line| {
        let line = line.trim_start();
        line.strip_prefix(name)
            .is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace) && line.contains(marker))
    })
}

fn fill(text: &str, provider: &str, level: ComputerUseLevel) -> String {
    text.replace("{provider}", provider).replace("{level}", level.as_str())
}

/// Standard MCP initialization and one read-only status call. The spec supplies the provider-specific tool and
/// positive result shape. The response is reduced to a boolean here: private tab titles and URLs are never stored,
/// reported or included in failure reasons.
fn mcp_connection_verified(
    binary: &Path,
    probe: &crate::registry::McpConnectionProbe,
    runner: &dyn ProbeRunner,
) -> bool {
    use serde_json::json;
    let input = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"kordlet-computer-use-probe","version":env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":probe.tool,"arguments":probe.params}}),
    ]
    .iter()
    .map(|v| format!("{v}\n"))
    .collect::<String>();
    let args: Vec<&str> = probe.args.iter().map(String::as_str).collect();
    let Some(output) = runner.output_with_input(binary, &args, input.as_bytes()) else {
        return false;
    };
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|response| {
            if response["jsonrpc"] != "2.0"
                || response["id"] != 2
                || response.get("error").is_some()
                || response["result"]
                    .get("isError")
                    .is_some_and(|v| v.as_bool() != Some(false))
            {
                return false;
            }
            let result = &response["result"];
            let positive = |value: &serde_json::Value| value[probe.result_array.as_str()].is_array();
            positive(&result["structuredContent"])
                || result["content"].as_array().is_some_and(|content| {
                    content.iter().any(|item| {
                        item["type"] == "text"
                            && item["text"]
                                .as_str()
                                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                                .is_some_and(|value| positive(&value))
                    })
                })
        })
}

/// One check of a level. `Err` is the plain reason, from the check's own data. Fails closed.
fn run_check(
    check: &Check,
    level: ComputerUseLevel,
    cli: &CliSpec,
    binary: &Path,
    provider: Option<&str>,
    ctx: &ProbeCtx,
) -> Result<(), String> {
    match check {
        Check::HelpFlag { flag, reason } => ctx
            .runner
            .output(binary, &["--help"])
            .is_some_and(|help| help.split_whitespace().any(|token| token.trim_matches(',') == flag))
            .then_some(())
            .ok_or_else(|| reason.clone()),
        Check::Feature { name, reason } => {
            let args: Vec<&str> = cli.features_args.iter().map(String::as_str).collect();
            if args.is_empty() {
                return Err(reason.clone());
            }
            ctx.runner
                .output(binary, &args)
                .is_some_and(|listing| listing_names_feature(&listing, name))
                .then_some(())
                .ok_or_else(|| reason.clone())
        }
        Check::ListedLine {
            args,
            name,
            marker,
            reason,
        } => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            ctx.runner
                .output(binary, &args)
                .is_some_and(|listing| listing_has_line(&listing, name, marker))
                .then_some(())
                .ok_or_else(|| reason.clone())
        }
        Check::BrowserExtension {
            manifests,
            origin,
            bridge_dir,
            reason_missing,
            reason_not_connected,
            reason_unverified,
            connection_probe,
        } => {
            let installed = known(manifests, ctx.env)
                .into_iter()
                .filter_map(|path| ctx.fs.read_text(&path))
                .filter_map(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .any(|manifest| {
                    manifest["allowed_origins"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|o| o.as_str() == Some(origin.as_str())))
                });
            if !installed {
                return Err(reason_missing.clone());
            }
            if let Some(probe) = connection_probe {
                return mcp_connection_verified(binary, probe, ctx.runner)
                    .then_some(())
                    .ok_or_else(|| reason_not_connected.clone());
            }
            let dir = bridge_dir.replace("{user}", &ctx.fs.login_name());
            let mut candidate = false;
            for (name, socket) in ctx.fs.list(Path::new(&dir)) {
                let Some(pid) = name.strip_suffix(".sock").and_then(|pid| pid.parse::<u32>().ok()) else {
                    continue;
                };
                if socket && ctx.fs.pid_alive(pid) {
                    candidate = true;
                }
            }
            Err(if candidate && !reason_unverified.is_empty() {
                reason_unverified.clone()
            } else {
                reason_not_connected.clone()
            })
        }
        Check::DaemonReport {
            binary: daemon,
            args,
            provider_key,
            level_key,
            reason,
        } => {
            let said = fill(reason, provider.unwrap_or("its provider"), level);
            let path = which(daemon, ctx.env).ok_or_else(|| said.clone())?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let items: Vec<serde_json::Value> = ctx
                .runner
                .output(&path, &args)
                .and_then(|out| serde_json::from_str(&out).ok())
                .ok_or_else(|| said.clone())?;
            let provider = provider.ok_or_else(|| said.clone())?;
            let reported = items
                .iter()
                .find(|item| item[provider_key.as_str()].as_str() == Some(provider))
                .and_then(|item| item[level_key.as_str()].as_str())
                .and_then(ComputerUseLevel::parse)
                .unwrap_or(ComputerUseLevel::None);
            (reported >= level).then_some(()).ok_or(said)
        }
    }
}

/// The token-free part for one level: the host needs, then every check. The first failure is the answer.
pub fn level_token_free(
    level: ComputerUseLevel,
    data: &LevelSpec,
    cli: &CliSpec,
    binary: &Path,
    provider: Option<&str>,
    ctx: &ProbeCtx,
) -> Result<(), String> {
    ctx.host.meets(&data.host_needs)?;
    for check in &data.checks {
        run_check(check, level, cli, binary, provider, ctx)?;
    }
    Ok(())
}

/// One run of the token-free part for one agent: when, for which CLI and settings, and what each level found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenFreeRun {
    pub at: i64,
    pub fingerprint: String,
    /// Per level the spec has, highest first.
    pub levels: Vec<(ComputerUseLevel, Result<(), String>)>,
}

/// The identity of the CLI and the settings a computer-use result belongs to: the version output of the agent's
/// binary and of each daemon binary its checks read, and the enrollment's binary, args and provider. A change
/// invalidates a live pass and asks for a new token-free run.
pub fn fingerprint(spec: &ProviderSpec, cfg: &ExecutorConfig, binary: Option<&Path>, ctx: &ProbeCtx) -> String {
    use sha2::{Digest, Sha256};
    let mut text = format!(
        "binary={};args={:?};provider={:?}",
        cfg.binary.as_deref().unwrap_or(""),
        cfg.args,
        enrolled_provider(spec, cfg)
    );
    // Include all enrollment settings and spec data: mode, sandbox or spec changes invalidate a live pass too.
    text.push_str(&format!(";settings={cfg:?};spec={:?}", spec.computer_use));
    for file in &spec.computer_use.config_files {
        let directory = (!file.directory_env.is_empty())
            .then(|| ctx.fs.directory_env(&file.directory_env))
            .flatten()
            .filter(|p| p.is_absolute())
            .or_else(|| known(std::slice::from_ref(&file.directory), ctx.env).into_iter().next());
        if let Some(directory) = directory {
            let path = directory.join(&file.file);
            text.push_str(&format!(
                ";config={}:{}",
                path.display(),
                ctx.fs.file_stamp(&path).unwrap_or_default()
            ));
        }
    }
    let version = |path: &Path| ctx.runner.output(path, &["--version"]).unwrap_or_default();
    match binary {
        Some(path) => text.push_str(&format!(";version={}", version(path).trim())),
        None => text.push_str(";version=missing"),
    }
    let mut daemons: Vec<&str> = spec
        .computer_use
        .levels()
        .into_iter()
        .flat_map(|(_, l)| l.checks.iter())
        .filter_map(|c| match c {
            Check::DaemonReport { binary, .. } => Some(binary.as_str()),
            _ => None,
        })
        .collect();
    daemons.sort_unstable();
    daemons.dedup();
    for daemon in daemons {
        let found = which(daemon, ctx.env).map(|p| version(&p)).unwrap_or_default();
        text.push_str(&format!(";{daemon}={}", found.trim()));
    }
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// Runs the token-free part for every level of an agent's spec. Runs only `--help`, listings, `--version` and a
/// daemon's report command; never a model. A CLI that cannot be found fails every level.
pub fn token_free_run(spec: &ProviderSpec, cfg: &ExecutorConfig, ctx: &ProbeCtx, now: i64) -> TokenFreeRun {
    let provider = enrolled_provider(spec, cfg);
    let binary = spec
        .cli
        .as_ref()
        .and_then(|cli| resolve_binary(cli, cfg.binary.as_deref(), ctx.env).ok());
    let fingerprint = fingerprint(spec, cfg, binary.as_deref(), ctx);
    let levels = spec
        .computer_use
        .levels()
        .into_iter()
        .map(|(level, data)| {
            let outcome = match (&spec.cli, &binary) {
                (Some(cli), Some(binary)) => level_token_free(level, data, cli, binary, provider.as_deref(), ctx),
                _ => Err(format!(
                    "The {} CLI was not found",
                    spec.cli.as_ref().map_or(spec.id.as_str(), |c| c.harness.as_str())
                )),
            };
            (level, outcome)
        })
        .collect();
    TokenFreeRun {
        at: now,
        fingerprint,
        levels,
    }
}

/// What the last live check of one level found, kept across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRecord {
    pub at: i64,
    /// The fingerprint the check ran under.
    pub fingerprint: String,
    /// `None` when it passed; else the plain reason.
    pub failure: Option<String>,
}

/// One harness's entry of the report: `{"level", "verified_at", "checked_at", "reason"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub level: ComputerUseLevel,
    pub verified_at: Option<i64>,
    pub checked_at: Option<i64>,
    pub reason: Option<String>,
}

/// A reason cut to the report's limit.
pub fn limit_reason(reason: &str) -> String {
    reason.chars().take(COMPUTER_USE_REASON_CHARS).collect()
}

impl Entry {
    /// No level, with the reason.
    pub fn none(reason: &str, checked_at: Option<i64>) -> Entry {
        Entry {
            level: ComputerUseLevel::None,
            verified_at: None,
            checked_at,
            reason: Some(limit_reason(reason)),
        }
    }
}

/// The report entry of one agent: the highest level whose token-free part passed in `run` AND whose live check passed
/// under the same fingerprint. Nothing else gives a level. The reason is the first failure; when only the live part
/// is missing it says so. A run older than the staleness limit, or none, reads as none.
pub fn decide(run: Option<&TokenFreeRun>, live: &[(ComputerUseLevel, LiveRecord)], now: i64) -> Entry {
    let Some(run) = run else {
        return Entry::none(NOT_CHECKED_YET, None);
    };
    if run.at < 0 || run.at > now || now.saturating_sub(run.at) > COMPUTER_USE_STALE_S {
        return Entry::none(
            "The last check is too old; the worker has not checked since",
            Some(run.at),
        );
    }
    if run.levels.is_empty() {
        return Entry::none("This agent has no computer use", Some(run.at));
    }
    let checked_at = live
        .iter()
        .filter(|(level, r)| run.levels.iter().any(|(l, _)| l == level) && r.at >= 0 && r.at <= now)
        .map(|(_, r)| r.at)
        .fold(run.at, i64::max);
    let mut first_reason: Option<String> = None;
    let mut granted: Option<(ComputerUseLevel, i64)> = None;
    for (level, outcome) in &run.levels {
        let why = match outcome {
            Err(reason) => Some(reason.clone()),
            Ok(()) => match live.iter().find(|(l, _)| l == level).map(|(_, r)| r) {
                None => Some(LIVE_NOT_RUN.to_string()),
                Some(r) if r.fingerprint != run.fingerprint => Some(LIVE_FINGERPRINT_CHANGED.to_string()),
                Some(r) if r.at < 0 || r.at > now || now.saturating_sub(r.at) > COMPUTER_USE_STALE_S => {
                    Some("The last live check is too old or invalid; ask for Check again".to_string())
                }
                Some(r) => r.failure.clone(),
            },
        };
        match why {
            None => {
                let verified_at = live
                    .iter()
                    .find(|(l, _)| l == level)
                    .map(|(_, r)| r.at)
                    .unwrap_or(run.at);
                granted = Some((*level, verified_at));
                break;
            }
            Some(why) => {
                first_reason.get_or_insert(why);
            }
        }
    }
    match granted {
        Some((level, verified_at)) => Entry {
            level,
            verified_at: Some(verified_at),
            checked_at: Some(checked_at),
            // A browser level may say why not desktop.
            reason: first_reason.map(|r| limit_reason(&r)),
        },
        None => Entry::none(
            first_reason.as_deref().unwrap_or("Computer use is not available"),
            Some(checked_at),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{claude_code, codex};
    use std::cell::RefCell;

    struct Fake {
        answers: Vec<(Vec<&'static str>, Option<String>)>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl ProbeRunner for Fake {
        fn output_with_input(&self, binary: &Path, args: &[&str], input: &[u8]) -> Option<String> {
            let messages: Vec<serde_json::Value> = std::str::from_utf8(input)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(messages[0]["method"], "initialize");
            assert_eq!(messages[1]["method"], "notifications/initialized");
            assert_eq!(messages[2]["method"], "tools/call");
            assert_eq!(
                messages[2]["params"]["arguments"]["createIfEmpty"], false,
                "status never creates or navigates a tab"
            );
            self.output(binary, args)
        }
        fn output(&self, _: &Path, args: &[&str]) -> Option<String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_string()).collect());
            self.answers
                .iter()
                .find(|(a, _)| a.as_slice() == args)
                .and_then(|(_, out)| out.clone())
        }
    }

    fn fake(answers: Vec<(Vec<&'static str>, Option<String>)>) -> Fake {
        Fake {
            answers,
            calls: RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn isolation_fails_closed_on_a_missing_flag_or_a_failed_run() {
        let cli = claude_code().cli.unwrap();
        let all = cli.evidence_flags.join("\n");
        let ok = fake(vec![(vec!["--help"], Some(all.clone()))]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &ok).is_ok());
        let short = fake(vec![(vec!["--help"], Some(all.replace("--safe-mode", "")))]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &short).is_err());
        let broken = fake(vec![(vec!["--help"], None)]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("claude"), &broken).is_err());
    }

    #[test]
    fn the_features_listing_is_required_when_the_spec_has_one() {
        let cli = codex().cli.unwrap();
        let help = cli.evidence_flags.join(" ");
        let features = cli
            .evidence_features
            .iter()
            .map(|f| format!("{f}  stable  true"))
            .collect::<Vec<_>>()
            .join("\n");
        let ok = fake(vec![
            (vec!["exec", "--help"], Some(help.clone())),
            (vec!["features", "list"], Some(features.clone())),
        ]);
        assert!(isolation(&cli, Isolation::Evidence, Path::new("codex"), &ok).is_ok());
        let lacking = features.replace("memories", "other");
        let bad = fake(vec![
            (vec!["exec", "--help"], Some(help)),
            (vec!["features", "list"], Some(lacking)),
        ]);
        let err = isolation(&cli, Isolation::Evidence, Path::new("codex"), &bad).unwrap_err();
        assert_eq!(
            err,
            ProbeFailure::Missing {
                what: "isolation features",
                missing: "memories".into()
            }
        );
    }

    // A model call's session needs the flags that keep it from being saved or ruled (`--ephemeral`,
    // `--ignore-rules`): a CLI without them runs none.
    #[test]
    fn a_model_call_needs_the_ephemeral_and_rule_free_flags() {
        let cli = codex().cli.unwrap();
        let features = cli
            .evidence_features
            .iter()
            .map(|f| format!("{f}  stable  true"))
            .collect::<Vec<_>>()
            .join("\n");
        let probe = |help: String| {
            fake(vec![
                (vec!["exec", "--help"], Some(help)),
                (vec!["features", "list"], Some(features.clone())),
            ])
        };
        let full = cli.evidence_flags.join(" ");
        assert!(model_call_isolation(&cli, Path::new("codex"), &probe(full.clone())).is_ok());
        for flag in ["--ephemeral", "--ignore-rules"] {
            let without = full.replace(flag, "");
            assert!(
                model_call_isolation(&cli, Path::new("codex"), &probe(without.clone())).is_err(),
                "{flag}"
            );
            assert!(isolation(&cli, Isolation::Brainstorm, Path::new("codex"), &probe(without)).is_ok());
        }
    }

    #[test]
    fn a_probe_never_runs_anything_but_help_and_listings() {
        let cli = codex().cli.unwrap();
        let r = fake(vec![]);
        let _ = isolation(&cli, Isolation::Brainstorm, Path::new("codex"), &r);
        let cfg = ExecutorConfig::new("codex");
        let _ = transport_for(
            &cli,
            &cfg,
            "implement",
            &Env {
                path: "/nowhere".into(),
                home: None,
                os: "linux",
            },
            &r,
        );
        for call in r.calls.borrow().iter() {
            assert!(call.last().is_some_and(|a| a == "--help" || a == "list"), "{call:?}");
        }
    }

    // IDEAS-01: the multi-agent features a session turns on or off are those the listing names, in the order asked;
    // without a listing nothing is known.
    #[test]
    fn listed_features_follow_the_listing() {
        let cli = codex().cli.unwrap();
        let listing = "multi_agent  deprecated  true\nmulti_agent_v2  stable  true\nother  stable  true\n".to_string();
        let r = fake(vec![(vec!["features", "list"], Some(listing))]);
        let wanted = ["multi_agent_v2", "multi_agent", "missing"];
        assert_eq!(
            listed_features(&cli, Path::new("codex"), &r, &wanted),
            Some(vec!["multi_agent_v2".to_string(), "multi_agent".to_string()])
        );
        let broken = fake(vec![(vec!["features", "list"], None)]);
        assert_eq!(listed_features(&cli, Path::new("codex"), &broken, &wanted), None);
        let old = fake(vec![(vec!["features", "list"], Some("other  stable  true\n".into()))]);
        assert_eq!(
            listed_features(&cli, Path::new("codex"), &old, &wanted),
            Some(Vec::new())
        );
        let mut unlisted = cli.clone();
        unlisted.features_args.clear();
        assert_eq!(
            listed_features(&unlisted, Path::new("codex"), &fake(vec![]), &wanted),
            None
        );
    }

    // SCREEN-GUARD-01: the screen features a session switches off are those the features listing names; a listing that
    // cannot be read, or a spec without a listing command, gives every screen feature (the CLI then refuses to start
    // rather than run with screen control on), and a spec without screen features runs no probe.
    #[test]
    fn screen_features_follow_the_listing_and_fail_closed() {
        let cli = codex().cli.unwrap();
        let listing = "computer_use  stable  true\nbrowser_use  stable  true\nother  stable  true\n".to_string();
        let r = fake(vec![(vec!["features", "list"], Some(listing))]);
        assert_eq!(
            screen_features(&cli, Path::new("codex"), &r),
            ["computer_use", "browser_use"]
        );
        let broken = fake(vec![(vec!["features", "list"], None)]);
        assert_eq!(screen_features(&cli, Path::new("codex"), &broken), cli.screen_features);
        for listing in [
            "",
            "feature listing is unavailable",
            "{\"features\":[\"computer_use\"]}",
        ] {
            let unreadable = fake(vec![(vec!["features", "list"], Some(listing.into()))]);
            assert_eq!(
                screen_features(&cli, Path::new("codex"), &unreadable),
                cli.screen_features
            );
        }
        assert_eq!(cli.screen_features.len(), 3);
        let mut unlisted = cli.clone();
        unlisted.features_args.clear();
        let none = fake(vec![]);
        assert_eq!(
            screen_features(&unlisted, Path::new("codex"), &none),
            cli.screen_features
        );
        assert!(none.calls.borrow().is_empty());
        let claude = claude_code().cli.unwrap();
        assert!(screen_features(&claude, Path::new("claude"), &none).is_empty());
        assert!(none.calls.borrow().is_empty());
        // The isolation probe still requires its own features, screen features among them.
        let help = cli.evidence_flags.join(" ");
        let without = fake(vec![
            (vec!["exec", "--help"], Some(help)),
            (
                vec!["features", "list"],
                Some(
                    cli.evidence_features
                        .iter()
                        .filter(|f| *f != "in_app_browser")
                        .map(|f| format!("{f} stable true\n"))
                        .collect(),
                ),
            ),
        ]);
        assert_eq!(
            isolation(&cli, Isolation::Evidence, Path::new("codex"), &without),
            Err(ProbeFailure::Missing {
                what: "isolation features",
                missing: "in_app_browser".into()
            })
        );
    }

    #[test]
    fn evidence_support_is_off_with_extra_argv_or_the_private_opt_out() {
        let cli = claude_code().cli.unwrap();
        let env = Env {
            path: "/nowhere".into(),
            home: None,
            os: "linux",
        };
        let r = fake(vec![]);
        let mut cfg = ExecutorConfig::new("claude-code");
        assert!(!evidence_supported(&cli, &cfg, &env, &r), "no binary: fails closed");
        cfg.args = vec!["--x".into()];
        assert!(!evidence_supported(&cli, &cfg, &env, &r));
        cfg.args.clear();
        cfg.context_only_enabled = false;
        assert!(!evidence_supported(&cli, &cfg, &env, &r));
        assert!(r.calls.borrow().is_empty(), "the opt-out precedes any probing");
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_is_found_on_path_and_a_moved_one_falls_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            path: dir.path().into(),
            home: None,
            os: "linux",
        };
        let cli = claude_code().cli.unwrap();
        assert_eq!(resolve_binary(&cli, None, &env).unwrap(), bin);
        assert_eq!(resolve_binary(&cli, Some("/old/place/claude"), &env).unwrap(), bin);
        let empty = Env {
            path: "".into(),
            home: None,
            os: "linux",
        };
        assert_eq!(
            resolve_binary(&cli, None, &empty),
            Err(ProbeFailure::BinaryMissing("claude".into()))
        );
        // A file without the execute bit is not an executable.
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve_binary(&cli, None, &env).is_err());
    }

    #[test]
    fn the_native_transport_needs_a_steerable_stage_and_no_extra_argv() {
        let cli = claude_code().cli.unwrap();
        let env = Env {
            path: "/nowhere".into(),
            home: None,
            os: "linux",
        };
        let r = fake(vec![]);
        let mut cfg = ExecutorConfig::new("claude-code");
        assert_eq!(transport_for(&cli, &cfg, "evidence_answer", &env, &r), "exec");
        cfg.transport = "stream-json".into();
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "stream-json");
        cfg.args = vec!["--x".into()];
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "exec");
        cfg.args.clear();
        cfg.transport = "websocket".into();
        assert_eq!(transport_for(&cli, &cfg, "implement", &env, &r), "exec");
    }

    #[test]
    fn usage_lines_and_the_name_option_are_matched_like_v1() {
        assert!(has_usage_line("Usage: codex app-server [OPTIONS]", "app-server"));
        assert!(has_usage_line("x\nUsage: codex app-server", "app-server"));
        assert!(!has_usage_line("Usage: codex app-servers", "app-server"));
        assert!(!has_usage_line("  Usage: codex app-server", "app-server"));
        assert!(names_sessions("Options:\n  -n, --name <name>  Set a name\n"));
        assert!(!names_sessions("  -n, --names\n"));
    }

    #[test]
    fn labels_are_printable_and_bounded() {
        let label = session_label(&"t".repeat(200), "implement");
        assert!(label.chars().count() <= LABEL_CHARS);
        assert!(label.ends_with(" · implement"));
        assert_eq!(session_label("Fix\n the  bug", "plan"), "Kordlet Fix the bug · plan");
        assert_eq!(session_label("a\u{7}b", "x"), "Kordlet ab · x");
    }

    // ---- COMPUTER-USE-01 ----

    use crate::registry::{ComputerUseSpec, Registry, paseo, validate_spec};
    use kordlet_types::link::{COMPUTER_USE_STALE_S, ComputerUseLevel};
    use std::collections::{BTreeMap, BTreeSet};

    const PLUGIN_LINE: &str = "computer-use@openai-bundled  installed, enabled  v1.0";
    const FEATURES_ON: &str = "shell_tool  stable  true\ncomputer_use    stable    true\nbrowser_use    stable    true\nmemories  stable  false\n";
    const CHROME_ORIGIN: &str = "chrome-extension://fcoeoabgfenejglbffodgkkbkcdhcgfn/";

    struct FakeFs {
        files: BTreeMap<PathBuf, String>,
        sockets: Vec<String>,
        alive: BTreeSet<u32>,
    }

    impl ProbeFs for FakeFs {
        fn read_text(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn list(&self, dir: &Path) -> Vec<(String, bool)> {
            if dir == Path::new("/tmp/claude-mcp-browser-bridge-tester") {
                self.sockets.iter().map(|s| (s.clone(), true)).collect()
            } else {
                Vec::new()
            }
        }
        fn pid_alive(&self, pid: u32) -> bool {
            self.alive.contains(&pid)
        }
        fn login_name(&self) -> String {
            "tester".into()
        }
    }

    fn chrome_fs(installed: bool, connected: bool) -> FakeFs {
        let mut files = BTreeMap::new();
        if installed {
            let manifest = format!("{{\"allowed_origins\": [\"{CHROME_ORIGIN}\"]}}");
            files.insert(
                PathBuf::from(
                    "/fixture-home/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.anthropic.claude_code_browser_extension.json",
                ),
                manifest,
            );
        }
        FakeFs {
            files,
            sockets: if connected {
                vec!["4242.sock".into(), "9.txt".into()]
            } else {
                Vec::new()
            },
            alive: if connected {
                BTreeSet::from([4242])
            } else {
                BTreeSet::new()
            },
        }
    }

    fn host_ok() -> HostFacts {
        HostFacts {
            gui: Ok(()),
            screen_recording: Some(true),
            accessibility: Some(true),
            process: "kordlet-worker".into(),
        }
    }

    /// A directory on `PATH` holding executable stand-ins for the named binaries.
    fn bin_dir(names: &[&str]) -> (tempfile::TempDir, Env) {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            let path = dir.path().join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let env = Env {
            path: dir.path().as_os_str().to_owned(),
            home: Some(PathBuf::from("/fixture-home")),
            os: "macos",
        };
        (dir, env)
    }

    fn run_for(
        spec: &ProviderSpec,
        cfg: &ExecutorConfig,
        env: &Env,
        runner: &dyn ProbeRunner,
        fs: &dyn ProbeFs,
        host: &HostFacts,
    ) -> TokenFreeRun {
        token_free_run(spec, cfg, &ProbeCtx { env, runner, fs, host }, 1_000)
    }

    fn live_pass(run: &TokenFreeRun, levels: &[ComputerUseLevel]) -> Vec<(ComputerUseLevel, LiveRecord)> {
        levels
            .iter()
            .map(|l| {
                (
                    *l,
                    LiveRecord {
                        at: 1_001,
                        fingerprint: run.fingerprint.clone(),
                        failure: None,
                    },
                )
            })
            .collect()
    }

    fn codex_answers(features: &str, plugins: &str) -> Fake {
        fake(vec![
            (vec!["features", "list"], Some(features.to_string())),
            (vec!["plugin", "list"], Some(plugins.to_string())),
            (vec!["--version"], Some("codex 1.2.3".into())),
        ])
    }

    fn codex_run(features: &str, plugins: &str, host: &HostFacts) -> TokenFreeRun {
        let (_d, env) = bin_dir(&["codex"]);
        run_for(
            &codex(),
            &ExecutorConfig::new("codex"),
            &env,
            &codex_answers(features, plugins),
            &chrome_fs(false, false),
            host,
        )
    }

    fn outcome(run: &TokenFreeRun, level: ComputerUseLevel) -> Result<(), String> {
        run.levels.iter().find(|(l, _)| *l == level).unwrap().1.clone()
    }

    #[test]
    fn codex_reports_desktop_when_every_check_and_the_live_check_passed() {
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        assert_eq!(outcome(&run, ComputerUseLevel::Desktop), Ok(()));
        let entry = decide(
            Some(&run),
            &live_pass(&run, &[ComputerUseLevel::Desktop, ComputerUseLevel::Browser]),
            1_100,
        );
        assert_eq!(entry.level, ComputerUseLevel::Desktop);
        assert_eq!(
            (entry.verified_at, entry.checked_at, entry.reason),
            (Some(1_001), Some(1_001), None)
        );
    }

    #[test]
    fn a_browser_level_passes_alone_and_names_why_not_desktop() {
        let run = codex_run(FEATURES_ON, "", &host_ok());
        let entry = decide(Some(&run), &live_pass(&run, &[ComputerUseLevel::Browser]), 1_100);
        assert_eq!(entry.level, ComputerUseLevel::Browser);
        assert!(entry.reason.unwrap().contains("computer-use plugin"));
    }

    #[test]
    fn codex_desktop_needs_both_the_feature_and_the_plugin() {
        let no_plugin = codex_run(FEATURES_ON, "other@thing installed, enabled", &host_ok());
        assert!(
            outcome(&no_plugin, ComputerUseLevel::Desktop)
                .unwrap_err()
                .contains("computer-use@openai-bundled")
        );
        let disabled = codex_run(
            FEATURES_ON,
            "computer-use@openai-bundled  installed, disabled",
            &host_ok(),
        );
        assert!(outcome(&disabled, ComputerUseLevel::Desktop).is_err());
        let no_feature = codex_run("browser_use  stable  true\n", PLUGIN_LINE, &host_ok());
        assert_eq!(
            outcome(&no_feature, ComputerUseLevel::Desktop).unwrap_err(),
            "Codex does not report the computer_use feature"
        );
        let off = codex_run(
            "computer_use  stable  false\nbrowser_use  stable  true\n",
            PLUGIN_LINE,
            &host_ok(),
        );
        assert_eq!(
            outcome(&off, ComputerUseLevel::Desktop),
            Ok(()),
            "the live session enables the feature"
        );
        assert_eq!(outcome(&off, ComputerUseLevel::Browser), Ok(()));
    }

    #[test]
    fn a_feature_the_cli_does_not_report_fails_the_browser_level() {
        let run = codex_run("computer_use  stable  true\n", PLUGIN_LINE, &host_ok());
        assert_eq!(
            outcome(&run, ComputerUseLevel::Browser).unwrap_err(),
            "Codex does not report the browser_use feature"
        );
        let entry = decide(Some(&run), &live_pass(&run, &[ComputerUseLevel::Desktop]), 1_100);
        assert_eq!(entry.level, ComputerUseLevel::Desktop);
    }

    #[test]
    fn a_missing_gui_session_or_permission_names_the_permission_and_the_process() {
        let mut host = host_ok();
        host.gui = Err("No GUI login session: the worker runs over SSH or as a LaunchDaemon".into());
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host);
        assert!(
            outcome(&run, ComputerUseLevel::Desktop)
                .unwrap_err()
                .starts_with("No GUI login session")
        );
        assert!(
            outcome(&run, ComputerUseLevel::Browser)
                .unwrap_err()
                .starts_with("No GUI login session")
        );
        let entry = decide(Some(&run), &live_pass(&run, &[ComputerUseLevel::Desktop]), 1_100);
        assert_eq!(entry.level, ComputerUseLevel::None);
        assert!(entry.reason.unwrap().starts_with("No GUI login session"));

        let mut host = host_ok();
        host.screen_recording = Some(false);
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host);
        assert_eq!(
            outcome(&run, ComputerUseLevel::Desktop).unwrap_err(),
            "Screen Recording is not granted to kordlet-worker"
        );
        assert_eq!(
            outcome(&run, ComputerUseLevel::Browser).unwrap_err(),
            "Screen Recording is not granted to kordlet-worker"
        );

        let mut host = host_ok();
        host.accessibility = Some(false);
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host);
        assert_eq!(
            outcome(&run, ComputerUseLevel::Desktop).unwrap_err(),
            "Accessibility is not granted to kordlet-worker"
        );
    }

    #[test]
    fn a_permission_that_does_not_exist_on_the_system_is_not_missing() {
        let mut host = host_ok();
        host.screen_recording = None;
        host.accessibility = None;
        assert_eq!(codex_run(FEATURES_ON, PLUGIN_LINE, &host).levels[0].1, Ok(()));
    }

    fn claude_run(help: &str, fs: &FakeFs) -> TokenFreeRun {
        let (_d, env) = bin_dir(&["claude"]);
        let runner = fake(vec![
            (vec!["--help"], Some(help.to_string())),
            (vec!["--version"], Some("2.0.0".into())),
            (
                vec!["--claude-in-chrome-mcp"],
                Some(if fs.alive.is_empty() {
                    r#"{"jsonrpc":"2.0","id":2,"result":{"isError":true,"content":[{"type":"text","text":"Browser extension is not connected"}]}}"#.into()
                } else {
                    r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"availableTabs\":[]}"}]}}"#
                        .into()
                }),
            ),
        ]);
        run_for(
            &claude_code(),
            &ExecutorConfig::new("claude-code"),
            &env,
            &runner,
            fs,
            &host_ok(),
        )
    }

    #[test]
    fn claude_reports_browser_with_the_extension_installed_and_connected_and_never_desktop() {
        let run = claude_run(
            "Options:\n  --chrome  Enable Claude in Chrome\n",
            &chrome_fs(true, true),
        );
        assert_eq!(run.levels.len(), 1);
        assert_eq!(run.levels[0].0, ComputerUseLevel::Browser);
        assert_eq!(run.levels[0].1, Ok(()));
        // Even with every desktop signal and a live pass offered for desktop, Claude's level is at most browser.
        let entry = decide(
            Some(&run),
            &live_pass(&run, &[ComputerUseLevel::Desktop, ComputerUseLevel::Browser]),
            1_100,
        );
        assert_eq!(entry.level, ComputerUseLevel::Browser);
        assert!(claude_code().computer_use.desktop.is_none());
    }

    #[test]
    fn the_chrome_extension_missing_or_not_connected_is_told_apart() {
        let help = "--chrome";
        let missing = claude_run(help, &chrome_fs(false, true));
        assert_eq!(
            outcome(&missing, ComputerUseLevel::Browser).unwrap_err(),
            "Chrome extension not installed"
        );
        let idle = claude_run(help, &chrome_fs(true, false));
        assert_eq!(
            outcome(&idle, ComputerUseLevel::Browser).unwrap_err(),
            "Chrome extension not connected"
        );
        // A socket whose process is gone is not a connection.
        let mut stale = chrome_fs(true, true);
        stale.alive.clear();
        assert_eq!(
            outcome(&claude_run(help, &stale), ComputerUseLevel::Browser).unwrap_err(),
            "Chrome extension not connected"
        );
        let no_flag = claude_run("Options:\n  --no-chrome\n", &chrome_fs(true, true));
        assert_eq!(
            outcome(&no_flag, ComputerUseLevel::Browser).unwrap_err(),
            "This Claude CLI does not offer --chrome"
        );
    }

    #[test]
    fn a_binary_that_cannot_be_found_or_a_run_that_fails_reads_as_none() {
        let env = Env {
            path: "/nowhere".into(),
            home: None,
            os: "linux",
        };
        let run = run_for(
            &codex(),
            &ExecutorConfig::new("codex"),
            &env,
            &fake(vec![]),
            &chrome_fs(false, false),
            &host_ok(),
        );
        assert!(
            run.levels
                .iter()
                .all(|(_, o)| o.as_ref().unwrap_err().contains("not found"))
        );
        let (_d, env) = bin_dir(&["codex"]);
        let run = run_for(
            &codex(),
            &ExecutorConfig::new("codex"),
            &env,
            &fake(vec![]),
            &chrome_fs(false, false),
            &host_ok(),
        );
        assert!(run.levels.iter().all(|(_, o)| o.is_err()));
    }

    fn paseo_run(listing: Option<&str>, provider: Option<&str>) -> TokenFreeRun {
        let (_d, env) = bin_dir(&["node", "paseo"]);
        let runner = fake(vec![(vec!["provider", "ls", "--json"], listing.map(str::to_string))]);
        let mut cfg = ExecutorConfig::new("paseo");
        if let Some(p) = provider {
            cfg.driver_settings.insert("provider".into(), p.into());
        }
        run_for(&paseo(), &cfg, &env, &runner, &chrome_fs(false, false), &host_ok())
    }

    #[test]
    fn paseo_reads_the_level_the_daemon_reports_for_the_enrolled_provider() {
        let none = r#"[{"provider":"claude","label":"Claude"},{"provider":"codex","label":"Codex"}]"#;
        let run = paseo_run(Some(none), Some("codex"));
        assert_eq!(
            outcome(&run, ComputerUseLevel::Desktop).unwrap_err(),
            "The Paseo daemon reports no desktop computer use for codex"
        );
        assert_eq!(
            outcome(&run, ComputerUseLevel::Browser).unwrap_err(),
            "The Paseo daemon reports no browser computer use for codex"
        );
        // The default provider is the first of PASEO_PROVIDERS.
        assert!(
            outcome(&paseo_run(Some(none), None), ComputerUseLevel::Browser)
                .unwrap_err()
                .ends_with("for claude")
        );
        let reports = r#"[{"provider":"claude","computerUse":"none"},{"provider":"codex","computerUse":"browser"}]"#;
        let run = paseo_run(Some(reports), Some("codex"));
        assert_eq!(outcome(&run, ComputerUseLevel::Browser), Ok(()));
        assert!(outcome(&run, ComputerUseLevel::Desktop).is_err());
        assert!(outcome(&paseo_run(Some(reports), Some("claude")), ComputerUseLevel::Browser).is_err());
        let desktop = r#"[{"provider":"codex","computerUse":"desktop"}]"#;
        assert_eq!(
            outcome(&paseo_run(Some(desktop), Some("codex")), ComputerUseLevel::Desktop),
            Ok(())
        );
        // A daemon that fails or answers garbage reads as none.
        assert!(outcome(&paseo_run(None, Some("codex")), ComputerUseLevel::Browser).is_err());
        assert!(outcome(&paseo_run(Some("not json"), Some("codex")), ComputerUseLevel::Browser).is_err());
        assert!(
            outcome(
                &paseo_run(
                    Some(r#"[{"provider":"codex","computerUse":"sideways"}]"#),
                    Some("codex")
                ),
                ComputerUseLevel::Browser
            )
            .is_err()
        );
    }

    #[test]
    fn a_level_without_a_live_pass_is_none_until_the_owner_asks_for_a_check() {
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        let entry = decide(Some(&run), &[], 1_100);
        assert_eq!(entry.level, ComputerUseLevel::None);
        assert_eq!(entry.verified_at, None);
        assert_eq!(entry.checked_at, Some(1_000));
        assert_eq!(
            entry.reason.as_deref(),
            Some("The live check has not run yet; ask for Check again")
        );
    }

    #[test]
    fn a_failed_live_check_gives_its_reason_and_a_changed_cli_invalidates_a_pass() {
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        let failed = vec![
            (
                ComputerUseLevel::Desktop,
                LiveRecord {
                    at: 1_001,
                    fingerprint: run.fingerprint.clone(),
                    failure: Some("The live check's screenshot is blank".into()),
                },
            ),
            (
                ComputerUseLevel::Browser,
                LiveRecord {
                    at: 1_001,
                    fingerprint: run.fingerprint.clone(),
                    failure: Some("The live check returned no screenshot".into()),
                },
            ),
        ];
        let entry = decide(Some(&run), &failed, 1_100);
        assert_eq!(entry.level, ComputerUseLevel::None);
        assert_eq!(entry.reason.as_deref(), Some("The live check's screenshot is blank"));
        let mut old = live_pass(&run, &[ComputerUseLevel::Desktop, ComputerUseLevel::Browser]);
        old[0].1.fingerprint = "an older cli".into();
        old[1].1.fingerprint = "an older cli".into();
        let entry = decide(Some(&run), &old, 1_100);
        assert_eq!(entry.level, ComputerUseLevel::None);
        assert_eq!(
            entry.reason.as_deref(),
            Some("The CLI or its settings changed since the last live check; ask for Check again")
        );
    }

    #[test]
    fn the_fingerprint_follows_the_cli_version_and_the_enrollment_settings() {
        let (_d, env) = bin_dir(&["codex"]);
        let host = host_ok();
        let fs = chrome_fs(false, false);
        let print = |version: &str, args: &[&str]| {
            let runner = fake(vec![(vec!["--version"], Some(version.to_string()))]);
            let mut cfg = ExecutorConfig::new("codex");
            cfg.args = args.iter().map(|a| (*a).to_string()).collect();
            let ctx = ProbeCtx {
                env: &env,
                runner: &runner,
                fs: &fs,
                host: &host,
            };
            fingerprint(&codex(), &cfg, Some(Path::new("codex")), &ctx)
        };
        assert_eq!(print("codex 1", &[]), print("codex 1", &[]));
        assert_ne!(print("codex 1", &[]), print("codex 2", &[]));
        assert_ne!(print("codex 1", &[]), print("codex 1", &["-c", "x=1"]));
    }

    #[test]
    fn a_report_that_is_missing_or_older_than_the_staleness_limit_reads_as_none() {
        assert_eq!(decide(None, &[], 5).level, ComputerUseLevel::None);
        assert_eq!(decide(None, &[], 5).reason.as_deref(), Some("Not checked yet"));
        let run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        let live = live_pass(&run, &[ComputerUseLevel::Desktop]);
        assert_eq!(
            decide(Some(&run), &live, 1_000 + COMPUTER_USE_STALE_S).level,
            ComputerUseLevel::Desktop
        );
        let late = decide(Some(&run), &live, 1_001 + COMPUTER_USE_STALE_S);
        assert_eq!(late.level, ComputerUseLevel::None);
        assert_eq!(late.verified_at, None);
        let long = "x".repeat(500);
        assert_eq!(Entry::none(&long, None).reason.unwrap().chars().count(), 160);
    }

    #[test]
    fn a_fresh_token_free_run_never_renews_a_stale_live_screenshot() {
        let mut run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        let live = live_pass(&run, &[ComputerUseLevel::Desktop, ComputerUseLevel::Browser]);
        run.at = 1_002 + COMPUTER_USE_STALE_S;
        let report = decide(Some(&run), &live, run.at);
        assert_eq!(report.level, ComputerUseLevel::None);
        assert!(report.reason.unwrap().contains("last live check is too old"));
    }

    #[test]
    fn future_or_negative_check_times_cannot_advertise_a_level() {
        let mut run = codex_run(FEATURES_ON, PLUGIN_LINE, &host_ok());
        let live = live_pass(&run, &[ComputerUseLevel::Desktop, ComputerUseLevel::Browser]);
        assert_eq!(decide(Some(&run), &live, 999).level, ComputerUseLevel::None);
        for at in [-1, 1_101] {
            let mut invalid = live.clone();
            for (_, r) in &mut invalid {
                r.at = at;
            }
            assert_eq!(decide(Some(&run), &invalid, 1_100).level, ComputerUseLevel::None);
        }
        run.at = -1;
        assert_eq!(decide(Some(&run), &live, 1_100).level, ComputerUseLevel::None);
    }

    #[test]
    fn a_live_bridge_socket_without_a_verified_extension_response_does_not_pass() {
        struct UnverifiedFs(FakeFs);
        impl ProbeFs for UnverifiedFs {
            fn read_text(&self, path: &Path) -> Option<String> {
                self.0.read_text(path)
            }
            fn list(&self, path: &Path) -> Vec<(String, bool)> {
                self.0.list(path)
            }
            fn pid_alive(&self, pid: u32) -> bool {
                self.0.pid_alive(pid)
            }
            fn login_name(&self) -> String {
                self.0.login_name()
            }
        }
        let (_d, env) = bin_dir(&["claude"]);
        let fs = UnverifiedFs(chrome_fs(true, true));
        let runner = fake(vec![(vec!["--help"], Some("--chrome".into()))]);
        let mut spec = claude_code();
        for check in &mut spec.computer_use.browser.as_mut().unwrap().checks {
            if let Check::BrowserExtension { connection_probe, .. } = check {
                *connection_probe = None;
            }
        }
        let run = run_for(
            &spec,
            &ExecutorConfig::new("claude-code"),
            &env,
            &runner,
            &fs,
            &host_ok(),
        );
        assert_eq!(
            outcome(&run, ComputerUseLevel::Browser).unwrap_err(),
            "Chrome extension connection could not be verified"
        );
    }

    #[test]
    fn the_extension_status_requires_a_positive_mcp_result_and_discards_private_tab_data() {
        let (_d, env) = bin_dir(&["claude"]);
        let fs = chrome_fs(true, true);
        let check = |response: Option<&str>| {
            let runner = fake(vec![
                (vec!["--help"], Some("--chrome".into())),
                (vec!["--claude-in-chrome-mcp"], response.map(str::to_string)),
            ]);
            run_for(
                &claude_code(),
                &ExecutorConfig::new("claude-code"),
                &env,
                &runner,
                &fs,
                &host_ok(),
            )
        };
        let passed = check(Some(
            r#"{"jsonrpc":"2.0","id":2,"result":{"structuredContent":{"availableTabs":[{"title":"PRIVATE TAB TITLE","url":"https://private.invalid"}]}}}"#,
        ));
        assert_eq!(outcome(&passed, ComputerUseLevel::Browser), Ok(()));
        assert!(!format!("{passed:?}").contains("PRIVATE TAB"));
        for response in [
            None,
            Some("not json"),
            Some(r#"{"jsonrpc":"2.0","id":2,"error":{"message":"PRIVATE TAB TITLE"}}"#),
            Some(r#"{"jsonrpc":"2.0","id":2,"result":{"isError":true,"structuredContent":{"availableTabs":[]}}}"#),
            Some(r#"{"jsonrpc":"2.0","id":2,"result":{"isError":"false","structuredContent":{"availableTabs":[]}}}"#),
            Some(r#"{"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"availableTabs":[]}}}"#),
            Some(r#"{"jsonrpc":"2.0","id":2,"result":{"structuredContent":{"availableTabs":"none"}}}"#),
        ] {
            let failed = check(response);
            assert_eq!(
                outcome(&failed, ComputerUseLevel::Browser).unwrap_err(),
                "Chrome extension not connected"
            );
            assert!(!format!("{failed:?}").contains("PRIVATE TAB"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stdio_status_probe_initializes_before_calling_and_finishes_its_fake_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"read -r first
case "$first" in *initialize*) ;; *) exit 2 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05"}}'
read -r second
case "$second" in *notifications/initialized*) ;; *) exit 3 ;; esac
read -r third
case "$third" in *tools/call*) ;; *) exit 4 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"structuredContent":{"availableTabs":[]}}}'
"#;
        let mut command = BoundedCommand::new(["/bin/sh", "-c", script], dir.path(), PROBE_TIMEOUT);
        command.stdin = kordlet_proc::run::StdinSpec::Bytes(
            b"{\"method\":\"initialize\"}\n{\"method\":\"notifications/initialized\"}\n{\"method\":\"tools/call\"}\n"
                .to_vec(),
        );
        let output = stdio_probe_output(&command).expect("the fake status process is initialized and reaped");
        assert!(output.contains("availableTabs"));
    }

    #[test]
    fn configuration_file_stamps_invalidate_a_live_result_without_reading_file_contents() {
        struct ConfigFs<'a> {
            stamp: &'a str,
            override_dir: Option<PathBuf>,
        }
        impl ProbeFs for ConfigFs<'_> {
            fn file_stamp(&self, path: &Path) -> Option<String> {
                assert_eq!(
                    path,
                    self.override_dir
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("/fixture-home/.codex"))
                        .join("config.toml")
                );
                Some(self.stamp.into())
            }
            fn directory_env(&self, name: &str) -> Option<PathBuf> {
                assert_eq!(name, "CODEX_HOME");
                self.override_dir.clone()
            }
            fn read_text(&self, _: &Path) -> Option<String> {
                panic!("a configuration fingerprint must never read contents");
            }
            fn list(&self, _: &Path) -> Vec<(String, bool)> {
                Vec::new()
            }
            fn pid_alive(&self, _: u32) -> bool {
                false
            }
            fn login_name(&self) -> String {
                "tester".into()
            }
        }
        let (_d, env) = bin_dir(&["codex"]);
        let host = host_ok();
        let runner = codex_answers(FEATURES_ON, PLUGIN_LINE);
        let cfg = ExecutorConfig::new("codex");
        let print = |stamp, override_dir| {
            let fs = ConfigFs { stamp, override_dir };
            fingerprint(
                &codex(),
                &cfg,
                Some(Path::new("codex")),
                &ProbeCtx {
                    env: &env,
                    runner: &runner,
                    fs: &fs,
                    host: &host,
                },
            )
        };
        assert_eq!(print("1:20", None), print("1:20", None));
        assert_ne!(print("1:20", None), print("2:20", None));
        assert_ne!(print("1:20", None), print("1:20", Some("/override".into())));
    }

    #[test]
    fn a_new_agent_with_only_a_spec_entry_is_checked_and_reported_without_new_code() {
        let toml = r#"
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
resume_argv = ["newagent", "resume", "{id}"]
resume_hint = "Resume."
evidence_flags = []
brainstorm_flags = []
features_args = ["flags"]
[provider.computer_use.browser]
on_args = ["--web"]
off_args = ["--no-web"]
host_needs = ["gui_session"]
live_prompt = "Open a page and save a screenshot at {path}"
live_tools = ["web_tool"]
[[provider.computer_use.browser.checks]]
kind = "feature"
name = "web"
reason = "newagent does not report web"
[[provider.computer_use.browser.checks]]
kind = "listed_line"
args = ["addons"]
name = "web-addon"
marker = "ready"
reason = "The web addon is not ready"
"#;
        let registry = Registry::from_toml(toml).unwrap();
        let spec = registry.by_harness("newagent").unwrap().clone();
        let level = spec.computer_use.browser.clone().unwrap();
        assert_eq!(level.on_args, ["--web"]);
        let (_d, env) = bin_dir(&["newagent"]);
        let ok = fake(vec![
            (vec!["flags"], Some("web  beta  true\n".into())),
            (vec!["addons"], Some("web-addon  ready\n".into())),
        ]);
        let run = run_for(
            &spec,
            &ExecutorConfig::new("newagent"),
            &env,
            &ok,
            &chrome_fs(false, false),
            &host_ok(),
        );
        assert_eq!(run.levels, vec![(ComputerUseLevel::Browser, Ok(()))]);
        let entry = decide(Some(&run), &live_pass(&run, &[ComputerUseLevel::Browser]), 1_100);
        assert_eq!(entry.level, ComputerUseLevel::Browser);
        let bad = fake(vec![
            (vec!["flags"], Some("web  beta  true\n".into())),
            (vec!["addons"], Some("web-addon  broken\n".into())),
        ]);
        let run = run_for(
            &spec,
            &ExecutorConfig::new("newagent"),
            &env,
            &bad,
            &chrome_fs(false, false),
            &host_ok(),
        );
        assert_eq!(decide(Some(&run), &[], 1_100).level, ComputerUseLevel::None);
        assert_eq!(run.levels[0].1, Err("The web addon is not ready".into()));
    }

    #[test]
    fn computer_use_data_that_cannot_be_checked_or_proven_is_refused() {
        let mut spec = claude_code();
        spec.computer_use.browser.as_mut().unwrap().checks.clear();
        assert!(validate_spec(&spec).is_err());
        let mut spec = claude_code();
        spec.computer_use.browser.as_mut().unwrap().live_prompt = "no placeholder".into();
        assert!(validate_spec(&spec).is_err());
        let mut spec = claude_code();
        spec.computer_use.browser.as_mut().unwrap().live_tools.clear();
        assert!(validate_spec(&spec).is_err());
        for spec in Registry::builtin().all() {
            validate_spec(spec).unwrap();
        }
        assert!(crate::registry::omp().computer_use.is_empty());
        assert!(ComputerUseSpec::default().levels().is_empty());
    }

    #[test]
    fn the_computer_use_data_survives_a_round_trip_through_toml() {
        for spec in [codex(), claude_code(), paseo()] {
            let text = toml::to_string(&spec).unwrap();
            let back: ProviderSpec = toml::from_str(&text).unwrap();
            assert_eq!(back, spec);
        }
    }

    #[test]
    fn the_card_sessions_off_lists_still_hold_and_match_the_off_arguments() {
        let claude = claude_code();
        let cli = claude.cli.as_ref().unwrap();
        let off = &claude.computer_use.browser.as_ref().unwrap().off_args;
        assert_eq!(off, &["--no-chrome"]);
        assert!(cli.evidence_flags.contains(&"--no-chrome".to_string()));
        assert!(cli.brainstorm_flags.contains(&"--no-chrome".to_string()));
        let codex = codex();
        let cli = codex.cli.as_ref().unwrap();
        for (level, feature) in [
            (&codex.computer_use.desktop, "computer_use"),
            (&codex.computer_use.browser, "browser_use"),
        ] {
            let level = level.as_ref().unwrap();
            assert_eq!(level.off_args, ["--disable", feature]);
            assert_eq!(level.on_args, ["--enable", feature]);
            assert!(cli.evidence_features.contains(&feature.to_string()));
            assert!(cli.brainstorm_features.contains(&feature.to_string()));
        }
        assert!(cli.evidence_features.contains(&"in_app_browser".to_string()));
        assert_eq!(cli.evidence_features.len(), 18);
        assert_eq!(
            cli.evidence_flags,
            [
                "--ignore-user-config",
                "--ignore-rules",
                "--ephemeral",
                "--strict-config",
                "--disable"
            ]
        );
    }

    #[test]
    fn the_computer_use_probes_run_only_help_listing_version_and_status_commands() {
        let (_d, env) = bin_dir(&["codex", "claude", "node", "paseo"]);
        let r = fake(vec![]);
        for spec in [codex(), claude_code(), paseo()] {
            let _ = run_for(
                &spec,
                &ExecutorConfig::new(&spec.id),
                &env,
                &r,
                &chrome_fs(true, true),
                &host_ok(),
            );
        }
        let allowed = [
            vec!["--help"],
            vec!["--version"],
            vec!["features", "list"],
            vec!["plugin", "list"],
            vec!["provider", "ls", "--json"],
            vec!["--claude-in-chrome-mcp"],
        ];
        assert!(!r.calls.borrow().is_empty());
        for call in r.calls.borrow().iter() {
            assert!(allowed.iter().any(|a| a.iter().eq(call.iter())), "{call:?}");
        }
    }
}
