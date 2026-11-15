//! `kordlet service`: install, revert, inspect and switch services (`ARCHITECTURE.md` 10.3).
//!
//! - `install --role <r>` previews by default and writes only with `--apply`. It writes the definition and a receipt
//!   of exactly what it wrote, and never overwrites a definition it does not own (no receipt, or a receipt whose hash
//!   is not the file's). `--adopt-from <v1 name>` copies the inherited environment of a v1 service (its definition
//!   and its `run.py`), installs under another name, enabled for logon but not started, and never edits the old one.
//! - `switch --from <old> --to <new>` first detaches from the calling service, then starts the new one, waits until
//!   its launcher's child committed, and only then disables and stops the old one. If the new one does not commit in
//!   time, it is stopped and disabled and the old one is left as it was. A worker that cannot start while the old one
//!   runs (its configuration's state directory is locked by another process, as when a v1 worker hands over to a Rust
//!   worker on the same state) is started only after the old one was stopped; if it does not commit, the old one is
//!   started again.
//! - `revert` is the last switch in the other direction. `status` lists the receipts.
//!
//! Every call to a service manager goes through [`Manager`], so the order of calls is tested on every OS.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{launchd, systemd, windows};

/// How long a new service has to commit during a switch.
pub const COMMIT_DEADLINE: Duration = Duration::from_secs(300);
/// The keys a v1 service's environment may pass on: the path and build concurrency limits, never secrets.
const INHERITED: [&str; 4] = [
    "PATH",
    "CARGO_BUILD_JOBS",
    "RAYON_NUM_THREADS",
    "CMAKE_BUILD_PARALLEL_LEVEL",
];

/// Why a service command failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Manager(String),
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for ServiceError {
    fn from(e: std::io::Error) -> Self {
        ServiceError::Io(e.to_string())
    }
}

/// A field without control characters.
pub fn checked(value: &str) -> Result<&str, ServiceError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        Err(ServiceError::Invalid(
            "a service field is empty or holds a control character".into(),
        ))
    } else {
        Ok(value)
    }
}

/// The OS whose service manager is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl Platform {
    pub fn this() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Linux
        }
    }
}

/// What a service runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    pub role: String,
    /// The install directory; the launcher is `<install>/kordlet[.exe]`.
    pub install: PathBuf,
    /// Arguments after `--`, passed to the role.
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub log: PathBuf,
}

impl Spec {
    /// The launcher's path.
    pub fn launcher(&self) -> PathBuf {
        self.install.join(if cfg!(windows) { "kordlet.exe" } else { "kordlet" })
    }

    /// The service's argv: the launcher supervising the role.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = vec![
            self.launcher().to_string_lossy().to_string(),
            "run-current".to_string(),
            self.role.clone(),
            "--install".to_string(),
            self.install.to_string_lossy().to_string(),
        ];
        if !self.args.is_empty() {
            argv.push("--".to_string());
            argv.extend(self.args.iter().cloned());
        }
        argv
    }

    #[cfg(test)]
    pub fn example() -> Spec {
        Spec {
            name: "kordlet-worker".into(),
            role: "worker".into(),
            install: PathBuf::from("/opt/kordlet"),
            args: vec!["--config".into(), "/etc/kordlet/worker.toml".into()],
            env: BTreeMap::from([("PATH".to_string(), "/usr/local/bin:/usr/bin".to_string())]),
            log: PathBuf::from("/home/user/.local/state/kordlet/services/kordlet-worker/service.log"),
        }
    }
}

/// The service-manager calls of one definition, by purpose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commands {
    /// Makes the manager read the definition.
    pub load: Vec<Vec<String>>,
    pub enable: Vec<Vec<String>>,
    pub start: Vec<Vec<String>>,
    pub stop: Vec<Vec<String>>,
    pub disable: Vec<Vec<String>>,
    pub unload: Vec<Vec<String>>,
}

/// The service manager and the clock, injectable.
pub trait Manager {
    /// Runs one manager command; a non-zero exit is an error.
    fn run(&mut self, argv: &[String]) -> Result<(), ServiceError>;
    /// Starts a command that outlives the caller and its service.
    fn detach(&mut self, argv: &[String]) -> Result<(), ServiceError>;
    /// Whether the role's child under the launcher at `install` committed.
    fn committed(&mut self, install: &Path, role: &str) -> bool;
    fn sleep(&mut self, d: Duration);
    /// Whether the new service cannot start while another process runs: a worker whose state directory
    /// ([`worker_state_dir`]) another process holds locked.
    fn state_held(&mut self, new: &Receipt) -> bool;
}

/// The state directory of a worker service: from the configuration its arguments name (`--config <file>`), or, for a
/// receipt written before receipts kept the arguments, the one its definition names. `None` for another role.
pub fn worker_state_dir(receipt: &Receipt) -> Option<PathBuf> {
    if receipt.role != "worker" {
        return None;
    }
    let after_config = |tokens: &[String]| {
        tokens
            .iter()
            .position(|t| t == "--config")
            .and_then(|i| tokens.get(i + 1))
            .map(PathBuf::from)
    };
    let config = after_config(&receipt.args).or_else(|| {
        let text = std::fs::read_to_string(&receipt.definition_path).ok()?;
        let tokens: Vec<String> = text
            .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        after_config(&tokens)
    })?;
    kordlet_worker::config::WorkerConfig::load(&config)
        .ok()
        .map(|c| c.state_dir)
}

/// Where a host keeps its definitions and receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub platform: Platform,
    pub home: PathBuf,
    /// The macOS GUI domain's uid.
    pub uid: u32,
    /// The Windows account's SID.
    pub sid: Option<String>,
}

impl Host {
    /// The root of service state: one directory per service with its receipt and log.
    pub fn state_root(&self) -> PathBuf {
        match self.platform {
            Platform::Macos => self.home.join("Library/Application Support/Kordlet/services"),
            Platform::Windows => self.home.join("AppData/Local/Kordlet/services"),
            Platform::Linux => self.home.join(".local/state/kordlet/services"),
        }
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.state_root().join(name)
    }

    pub fn definition_path(&self, name: &str) -> PathBuf {
        match self.platform {
            Platform::Linux => systemd::definition_path(&self.home, name),
            Platform::Macos => launchd::definition_path(&self.home, name),
            Platform::Windows => windows::definition_path(&self.state(name)),
        }
    }

    pub fn commands(&self, name: &str) -> Commands {
        match self.platform {
            Platform::Linux => systemd::commands(name),
            Platform::Macos => launchd::commands(name, self.uid, &self.definition_path(name)),
            Platform::Windows => windows::commands(name, &self.definition_path(name)),
        }
    }

    /// The definition's bytes.
    pub fn render(&self, spec: &Spec) -> Result<Vec<u8>, ServiceError> {
        Ok(match self.platform {
            Platform::Linux => systemd::unit(spec)?.into_bytes(),
            Platform::Macos => launchd::plist(spec)?.into_bytes(),
            Platform::Windows => {
                let sid = self
                    .sid
                    .as_deref()
                    .ok_or_else(|| ServiceError::Invalid("pass the account's SID with --sid".into()))?;
                windows::utf16(&windows::task_xml(spec, sid)?)
            }
        })
    }
}

/// What `install` wrote; the proof of ownership. v1's `install_service.py` writes the same file with `kind` for the
/// role and without the platform, the install directory and `enabled`; such a receipt reads too, so a switch from a
/// v1 service works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub name: String,
    #[serde(alias = "kind")]
    pub role: String,
    #[serde(default = "Platform::this")]
    pub platform: Platform,
    pub definition_path: PathBuf,
    pub sha256: String,
    #[serde(default)]
    pub install: PathBuf,
    /// The manager accepted the definition.
    pub activated: bool,
    /// Enabled to start at logon. A v1 receipt has none; its service is enabled once activated.
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default)]
    pub adopted_from: Option<String>,
    /// The arguments the role runs with (after `--`); empty in a receipt written before they were kept.
    #[serde(default)]
    pub args: Vec<String>,
}

fn enabled_default() -> bool {
    true
}

/// A service name: letters, digits, `-`, `_` and `.`, not starting with a dot.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The last switch, for `revert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSwitch {
    pub from: String,
    pub to: String,
}

/// A switch in progress, written before the first service is touched and removed once the switch has ended either
/// way. Left behind only when the switch process itself died part way; `kordlet service revert` then restores `from`
/// (it may have been stopped first, see [`switch`]) and stops and disables `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switching {
    pub from: String,
    pub to: String,
    /// Whether `from` was stopped before `to` started (they share a state directory).
    pub stop_first: bool,
}

fn switching_path(host: &Host) -> PathBuf {
    host.state_root().join("switching.json")
}

/// The switch an earlier, interrupted run left in progress, if any.
pub fn interrupted_switch(host: &Host) -> Option<Switching> {
    std::fs::read(switching_path(host))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Undoes a switch that was interrupted part way: `to` is stopped and disabled, `from` is enabled and started again.
pub fn recover(host: &Host, interrupted: &Switching, manager: &mut dyn Manager) -> Result<(), ServiceError> {
    let new_cmds = host.commands(&interrupted.to);
    let old_cmds = host.commands(&interrupted.from);
    for argv in new_cmds.stop.iter().chain(&new_cmds.disable) {
        let _ = manager.run(argv);
    }
    run_all(manager, &old_cmds.load)
        .and_then(|()| run_all(manager, &old_cmds.enable))
        .and_then(|()| run_all(manager, &old_cmds.start))
        .map_err(|e| ServiceError::Manager(format!("{} could not be started again: {e}", interrupted.from)))?;
    if let Some(mut new) = read_receipt(host, &interrupted.to)? {
        new.enabled = false;
        write_receipt(host, &new)?;
    }
    if let Some(mut old) = read_receipt(host, &interrupted.from)? {
        old.enabled = true;
        write_receipt(host, &old)?;
    }
    let _ = std::fs::remove_file(switching_path(host));
    Ok(())
}

fn read_receipt(host: &Host, name: &str) -> Result<Option<Receipt>, ServiceError> {
    let path = host.state(name).join("receipt.json");
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| ServiceError::Invalid(format!("{} is not a receipt: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), ServiceError> {
    if let Some(dir) = path.parent() {
        kordlet_proc::private_dir(dir)?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(ServiceError::Refused(format!("{} is a symbolic link", path.display())));
    }
    kordlet_proc::atomic_write(path, bytes, true).map_err(Into::into)
}

fn write_receipt(host: &Host, receipt: &Receipt) -> Result<(), ServiceError> {
    let bytes = serde_json::to_vec_pretty(receipt).map_err(|e| ServiceError::Io(e.to_string()))?;
    write_private(&host.state(&receipt.name).join("receipt.json"), &bytes)
}

/// Refuses a definition this tool does not own: one that exists without a receipt, or whose bytes changed.
fn owned(host: &Host, name: &str) -> Result<Option<Receipt>, ServiceError> {
    let receipt = read_receipt(host, name)?;
    let path = host.definition_path(name);
    if let Ok(bytes) = std::fs::read(&path) {
        let mine = receipt
            .as_ref()
            .is_some_and(|r| r.definition_path == path && r.sha256 == kordlet_types::hash::sha256_hex(&bytes));
        if !mine {
            return Err(ServiceError::Refused(format!(
                "{} exists and was not written by kordlet (or was changed since); inspect it first",
                path.display()
            )));
        }
    }
    Ok(receipt)
}

/// The inherited environment of a v1 service: its definition's environment and its `run.py`'s `os.environ.update`.
pub fn v1_environment(host: &Host, name: &str) -> Result<BTreeMap<String, String>, ServiceError> {
    let definition = match host.platform {
        Platform::Windows => host.state(name).join("task.xml"),
        _ => host.definition_path(name),
    };
    let runner = host.state(name).join("run.py");
    if !definition.is_file() && !runner.is_file() {
        return Err(ServiceError::Invalid(format!(
            "no v1 service named {name} on this host"
        )));
    }
    let text = std::fs::read(&definition)
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    let mut env = match host.platform {
        Platform::Linux => systemd::environment(&text),
        Platform::Macos => launchd::environment(&text),
        Platform::Windows => windows::environment(&text),
    };
    if let Ok(source) = std::fs::read_to_string(&runner) {
        env.extend(runner_environment(&source));
    }
    Ok(env
        .into_iter()
        .filter(|(k, v)| (INHERITED.contains(&k.as_str()) || k.ends_with("_MAX_WORKERS")) && checked(v).is_ok())
        .collect())
}

/// The dict of `os.environ.update({...})` in a v1 `run.py` (Python's repr of a `str -> str` dict).
pub fn runner_environment(source: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(line) = source.lines().find(|l| l.starts_with("os.environ.update(")) else {
        return out;
    };
    let body = line.trim_start_matches("os.environ.update(").trim_end_matches(')');
    let mut strings = Vec::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\'' && c != '"' {
            continue;
        }
        let quote = c;
        let mut s = String::new();
        while let Some(n) = chars.next() {
            match n {
                '\\' => match chars.next() {
                    Some('n') => s.push('\n'),
                    Some('t') => s.push('\t'),
                    Some(other) => s.push(other),
                    None => break,
                },
                n if n == quote => break,
                n => s.push(n),
            }
        }
        strings.push(s);
    }
    for pair in strings.chunks(2) {
        if let [k, v] = pair {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// What `install` would do or did.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub definition_path: PathBuf,
    pub definition: String,
    pub commands: Vec<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub applied: bool,
}

/// Plans and, with `apply`, performs an install.
pub fn install(
    host: &Host,
    mut spec: Spec,
    adopt_from: Option<&str>,
    apply: bool,
    manager: &mut dyn Manager,
) -> Result<Plan, ServiceError> {
    checked(&spec.name)?;
    if !name_ok(&spec.name) || adopt_from.is_some_and(|n| !name_ok(n)) {
        return Err(ServiceError::Invalid(
            "a service name is letters, digits, '-', '_' and '.'".into(),
        ));
    }
    if !spec.install.is_absolute() {
        return Err(ServiceError::Invalid("the install directory must be absolute".into()));
    }
    if let Some(old) = adopt_from {
        if old == spec.name {
            return Err(ServiceError::Invalid(
                "the adopting service needs a name of its own".into(),
            ));
        }
        let inherited = v1_environment(host, old)?;
        for (k, v) in inherited {
            spec.env.entry(k).or_insert(v);
        }
    }
    spec.log = host.state(&spec.name).join("service.log");
    let content = host.render(&spec)?;
    let path = host.definition_path(&spec.name);
    let cmds = host.commands(&spec.name);
    // An adopted service is only made known to the manager: disabled and not started, so the old one stays the
    // only one that runs, even after a logon, until the switch enables and starts it.
    let mut planned: Vec<Vec<String>> = cmds.load.clone();
    if adopt_from.is_none() {
        planned.extend(cmds.enable.iter().cloned());
        planned.extend(cmds.start.iter().cloned());
    } else {
        planned.extend(cmds.disable.iter().cloned());
    }
    let mut plan = Plan {
        definition_path: path.clone(),
        definition: String::from_utf8_lossy(&content).to_string(),
        commands: planned.clone(),
        env: spec.env.clone(),
        applied: false,
    };
    if !apply {
        return Ok(plan);
    }
    let old = owned(host, &spec.name)?;
    if old.as_ref().is_some_and(|r| r.activated) {
        for argv in &cmds.stop {
            let _ = manager.run(argv);
        }
    }
    write_private(&path, &content)?;
    let mut receipt = Receipt {
        name: spec.name.clone(),
        role: spec.role.clone(),
        platform: host.platform,
        definition_path: path,
        sha256: kordlet_types::hash::sha256_hex(&content),
        install: spec.install.clone(),
        activated: false,
        enabled: false,
        adopted_from: adopt_from.map(str::to_string),
        args: spec.args.clone(),
    };
    write_receipt(host, &receipt)?;
    for argv in &planned {
        manager.run(argv)?;
    }
    receipt.activated = true;
    receipt.enabled = adopt_from.is_none();
    write_receipt(host, &receipt)?;
    plan.applied = true;
    Ok(plan)
}

fn run_all(manager: &mut dyn Manager, cmds: &[Vec<String>]) -> Result<(), ServiceError> {
    for argv in cmds {
        manager.run(argv)?;
    }
    Ok(())
}

/// How a switch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Switched {
    /// The switch continues in a detached process.
    Detached,
    Done,
}

/// Moves work from service `from` to service `to`. Unless `detached`, it re-runs itself detached and returns.
pub fn switch(
    host: &Host,
    from: &str,
    to: &str,
    detached: bool,
    self_argv: &[String],
    deadline: Duration,
    manager: &mut dyn Manager,
) -> Result<Switched, ServiceError> {
    if !name_ok(from) || !name_ok(to) {
        return Err(ServiceError::Invalid(
            "a service name is letters, digits, '-', '_' and '.'".into(),
        ));
    }
    let old = read_receipt(host, from)?.ok_or_else(|| ServiceError::Invalid(format!("no receipt for {from}")))?;
    let new = read_receipt(host, to)?.ok_or_else(|| ServiceError::Invalid(format!("no receipt for {to}")))?;
    if let Some(left) = interrupted_switch(host) {
        return Err(ServiceError::Invalid(format!(
            "a switch from {} to {} was interrupted; run `kordlet service revert` to restore {} first",
            left.from, left.to, left.from
        )));
    }
    if !detached {
        let mut argv = self_argv.to_vec();
        argv.push("--detached".to_string());
        manager.detach(&argv)?;
        return Ok(Switched::Detached);
    }
    let new_cmds = host.commands(to);
    let old_cmds = host.commands(from);
    // A commit left by an earlier run must not count as this start's.
    let _ = std::fs::remove_file(new.install.join("run").join(format!("{}.commit", new.role)));
    // A new service that cannot start beside the old one gets the old one stopped first (not disabled).
    // A new service that cannot start beside the old one gets the old one stopped first (not disabled). That stops
    // the old one's running work as its service manager stops it: switch an idle worker.
    let stop_first = manager.state_held(&new);
    let marker = Switching {
        from: from.to_string(),
        to: to.to_string(),
        stop_first,
    };
    write_private(
        &switching_path(host),
        &serde_json::to_vec_pretty(&marker).unwrap_or_default(),
    )?;
    let ended = |result| {
        let _ = std::fs::remove_file(switching_path(host));
        result
    };
    if stop_first && let Err(e) = run_all(manager, &old_cmds.stop) {
        // Part of it may have stopped: it is started again, as it was.
        let restarted = run_all(manager, &old_cmds.start);
        return ended(Err(ServiceError::Manager(match restarted {
            Ok(()) => format!("{from} could not be stopped to hand its state to {to} ({e}); it was started again"),
            Err(r) => format!("{from} could not be stopped to hand its state to {to} ({e}), nor started again: {r}"),
        })));
    }
    // Start the new service; otherwise the old one keeps running until the new one committed.
    let started = run_all(manager, &new_cmds.load)
        .and_then(|()| run_all(manager, &new_cmds.enable))
        .and_then(|()| run_all(manager, &new_cmds.start));
    let mut waited = Duration::ZERO;
    let mut healthy = false;
    if started.is_ok() {
        while waited < deadline {
            if manager.committed(&new.install, &new.role) {
                healthy = true;
                break;
            }
            manager.sleep(Duration::from_secs(1));
            waited += Duration::from_secs(1);
        }
    }
    if !healthy {
        for argv in new_cmds.stop.iter().chain(&new_cmds.disable) {
            let _ = manager.run(argv);
        }
        let mut new = new;
        new.enabled = false;
        write_receipt(host, &new)?;
        let _ = std::fs::remove_file(switching_path(host));
        if stop_first {
            // The old one is enabled still; it is started again as it was.
            let restarted = run_all(manager, &old_cmds.start);
            return Err(ServiceError::Refused(match restarted {
                Ok(()) => format!(
                    "{to} did not commit within {}s; it was stopped and {from} was started again",
                    deadline.as_secs()
                ),
                Err(e) => format!(
                    "{to} did not commit within {}s; it was stopped, and {from} could not be started again: {e}",
                    deadline.as_secs()
                ),
            }));
        }
        return Err(ServiceError::Refused(format!(
            "{to} did not commit within {}s; it was stopped and {from} was left running",
            deadline.as_secs()
        )));
    }
    // The new service committed. Disabling and stopping the old one may fail part way; the receipts still say what
    // was done, and the failure is reported after.
    let disabled = run_all(manager, &old_cmds.disable);
    let stopped = if stop_first {
        Ok(())
    } else {
        run_all(manager, &old_cmds.stop)
    };
    let mut old = old;
    old.enabled = disabled.is_err();
    write_receipt(host, &old)?;
    let _ = std::fs::remove_file(switching_path(host));
    let mut new = new;
    new.enabled = true;
    write_receipt(host, &new)?;
    let last = LastSwitch {
        from: from.to_string(),
        to: to.to_string(),
    };
    write_private(
        &host.state_root().join("last-switch.json"),
        &serde_json::to_vec_pretty(&last).unwrap_or_default(),
    )?;
    disabled
        .and(stopped)
        .map_err(|e| ServiceError::Manager(format!("{to} runs, but {from} could not be disabled and stopped: {e}")))?;
    Ok(Switched::Done)
}

/// The last switch, to run backwards.
pub fn last_switch(host: &Host) -> Result<LastSwitch, ServiceError> {
    let path = host.state_root().join("last-switch.json");
    let bytes = std::fs::read(&path).map_err(|_| ServiceError::Invalid("no switch to revert".into()))?;
    serde_json::from_slice(&bytes).map_err(|e| ServiceError::Invalid(e.to_string()))
}

/// The receipts on this host.
pub fn status(host: &Host) -> Vec<Receipt> {
    let Ok(entries) = std::fs::read_dir(host.state_root()) else {
        return Vec::new();
    };
    let mut out: Vec<Receipt> = entries
        .flatten()
        .filter_map(|e| read_receipt(host, &e.file_name().to_string_lossy()).ok().flatten())
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The real manager: runs commands with a deadline, detaches per OS and reads the launcher's commit file.
struct System {
    platform: Platform,
}

impl Manager for System {
    fn run(&mut self, argv: &[String]) -> Result<(), ServiceError> {
        let cmd = kordlet_proc::BoundedCommand::new(argv, ".", Duration::from_secs(60));
        let mut sink = kordlet_proc::run::NullSink;
        match kordlet_proc::run(&cmd, &mut sink, &kordlet_proc::CancelToken::new()) {
            Ok(r) if r.success() => Ok(()),
            Ok(r) => Err(ServiceError::Manager(format!(
                "{} failed ({:?}); inspect the service manager",
                argv.first().map_or("", String::as_str),
                r.exit_code
            ))),
            Err(e) => Err(ServiceError::Manager(e.to_string())),
        }
    }

    fn detach(&mut self, argv: &[String]) -> Result<(), ServiceError> {
        let tag = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            .to_string();
        match self.platform {
            Platform::Linux => self.run(&systemd::detach(argv, &tag)),
            Platform::Windows => {
                for cmd in windows::detach(argv, &tag) {
                    self.run(&cmd)?;
                }
                Ok(())
            }
            Platform::Macos => {
                let cmd = kordlet_proc::BoundedCommand::new(argv, ".", COMMIT_DEADLINE * 2);
                kordlet_proc::tree::spawn_detached(&cmd)
                    .map(|_| ())
                    .map_err(|e| ServiceError::Manager(e.to_string()))
            }
        }
    }

    fn committed(&mut self, install: &Path, role: &str) -> bool {
        let current = std::fs::read(install.join("current.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("current").and_then(Value::as_str).map(str::to_string));
        let commit = std::fs::read_to_string(install.join("run").join(format!("{role}.commit"))).ok();
        matches!((current, commit), (Some(c), Some(m)) if c == m.trim())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn state_held(&mut self, new: &Receipt) -> bool {
        worker_state_dir(new).is_some_and(|dir| {
            matches!(
                kordlet_proc::StateLock::acquire_wait(&dir, Duration::ZERO, &|| false),
                Err(kordlet_proc::LockBusy::Held)
            )
        })
    }
}

fn this_host(matches: Option<&ArgMatches>) -> Result<Host, ServiceError> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| ServiceError::Invalid("cannot find the home directory".into()))?;
    #[cfg(unix)]
    let uid = kordlet_proc::posix::euid();
    #[cfg(not(unix))]
    let uid = 0;
    Ok(Host {
        platform: Platform::this(),
        home,
        uid,
        sid: matches.and_then(|m| m.get_one::<String>("sid").cloned()),
    })
}

/// The `service` command.
pub fn command() -> Command {
    Command::new("service")
        .about("Install, revert, inspect and switch services")
        .subcommand(
            Command::new("install")
                .about("Install a service definition (a preview unless --apply)")
                .arg(
                    Arg::new("role")
                        .long("role")
                        .value_name("ROLE")
                        .help("The role to install")
                        .value_parser(["controller", "worker", "fx", "eval"])
                        .required(true),
                )
                .arg(
                    Arg::new("name")
                        .long("name")
                        .value_name("NAME")
                        .help("The service name"),
                )
                .arg(
                    Arg::new("install")
                        .long("install")
                        .value_name("DIR")
                        .help("The install directory (default: this binary's directory)"),
                )
                .arg(
                    Arg::new("system")
                        .long("system")
                        .action(ArgAction::SetTrue)
                        .help("Install system-wide with dedicated users"),
                )
                .arg(
                    Arg::new("adopt-from")
                        .long("adopt-from")
                        .value_name("NAME")
                        .help("Copy the environment of a v1 service definition"),
                )
                .arg(
                    Arg::new("sid")
                        .long("sid")
                        .value_name("SID")
                        .help("The Windows account's SID"),
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .action(ArgAction::SetTrue)
                        .help("Write and activate; without it only a preview is shown"),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .action(ArgAction::SetTrue)
                        .help("Show what would be written (the default)"),
                )
                .arg(
                    Arg::new("args")
                        .num_args(0..)
                        .last(true)
                        .help("Arguments for the role, after --"),
                ),
        )
        .subcommand(Command::new("revert").about("Revert the last switch"))
        .subcommand(Command::new("status").about("Show the installed services"))
        .subcommand(
            Command::new("switch")
                .about("Move work from one service to another")
                .arg(
                    Arg::new("from")
                        .long("from")
                        .value_name("NAME")
                        .help("The service to stop")
                        .required(true),
                )
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("NAME")
                        .help("The service to start")
                        .required(true),
                )
                .arg(
                    Arg::new("detached")
                        .long("detached")
                        .action(ArgAction::SetTrue)
                        .hide(true),
                ),
        )
}

fn run_service(matches: &ArgMatches) -> Result<Value, ServiceError> {
    let exe = std::env::current_exe()?;
    match matches.subcommand() {
        Some(("install", m)) => {
            if m.get_flag("system") {
                return Err(ServiceError::Refused(
                    "a system install creates OS users and needs the owner's administrator rights; \
                     install per user, or have the owner run it"
                        .into(),
                ));
            }
            let host = this_host(Some(m))?;
            let role = m.get_one::<String>("role").cloned().unwrap_or_default();
            let install_dir = match m.get_one::<String>("install") {
                Some(dir) => PathBuf::from(dir),
                None => exe.parent().map(Path::to_path_buf).unwrap_or_default(),
            };
            let spec = Spec {
                name: m
                    .get_one::<String>("name")
                    .cloned()
                    .unwrap_or_else(|| format!("kordlet-{role}")),
                role,
                install: install_dir,
                args: m
                    .get_many::<String>("args")
                    .map(|a| a.cloned().collect())
                    .unwrap_or_default(),
                env: BTreeMap::new(),
                log: PathBuf::new(),
            };
            let apply = m.get_flag("apply") && !m.get_flag("dry-run");
            let plan = install(
                &host,
                spec,
                m.get_one::<String>("adopt-from").map(String::as_str),
                apply,
                &mut System {
                    platform: host.platform,
                },
            )?;
            Ok(serde_json::to_value(plan).unwrap_or_default())
        }
        Some(("switch", m)) => {
            let host = this_host(None)?;
            let from = m.get_one::<String>("from").cloned().unwrap_or_default();
            let to = m.get_one::<String>("to").cloned().unwrap_or_default();
            let argv = vec![
                exe.to_string_lossy().to_string(),
                "service".into(),
                "switch".into(),
                "--from".into(),
                from.clone(),
                "--to".into(),
                to.clone(),
            ];
            let done = switch(
                &host,
                &from,
                &to,
                m.get_flag("detached"),
                &argv,
                COMMIT_DEADLINE,
                &mut System {
                    platform: host.platform,
                },
            )?;
            Ok(json!({"switched": done == Switched::Done, "detached": done == Switched::Detached}))
        }
        Some(("revert", _)) => {
            let host = this_host(None)?;
            if let Some(left) = interrupted_switch(&host) {
                recover(
                    &host,
                    &left,
                    &mut System {
                        platform: host.platform,
                    },
                )?;
                return Ok(json!({"recovered": {"started": left.from, "stopped": left.to}}));
            }
            let last = last_switch(&host)?;
            let argv = vec![
                exe.to_string_lossy().to_string(),
                "service".into(),
                "switch".into(),
                "--from".into(),
                last.to.clone(),
                "--to".into(),
                last.from.clone(),
            ];
            switch(
                &host,
                &last.to,
                &last.from,
                false,
                &argv,
                COMMIT_DEADLINE,
                &mut System {
                    platform: host.platform,
                },
            )?;
            Ok(json!({"reverting": {"from": last.to, "to": last.from}, "detached": true}))
        }
        Some(("status", _)) => {
            let host = this_host(None)?;
            Ok(serde_json::to_value(status(&host)).unwrap_or_default())
        }
        _ => Err(ServiceError::Invalid("use install, switch, revert or status".into())),
    }
}

/// Runs the `service` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    match run_service(matches) {
        Ok(value) => {
            println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kordlet service: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted manager that records every call and whose new service commits after `commit_after` looks.
    struct Script {
        calls: Vec<String>,
        fail_on: Option<String>,
        commit_after: Option<u32>,
        looks: u32,
        held: bool,
    }

    impl Script {
        fn new(commit_after: Option<u32>) -> Script {
            Script {
                calls: Vec::new(),
                fail_on: None,
                commit_after,
                looks: 0,
                held: false,
            }
        }
    }

    impl Manager for Script {
        fn run(&mut self, argv: &[String]) -> Result<(), ServiceError> {
            let line = argv.join(" ");
            self.calls.push(line.clone());
            match &self.fail_on {
                Some(f) if line.contains(f.as_str()) => Err(ServiceError::Manager(line)),
                _ => Ok(()),
            }
        }
        fn detach(&mut self, argv: &[String]) -> Result<(), ServiceError> {
            self.calls.push(format!("detach {}", argv.join(" ")));
            Ok(())
        }
        fn committed(&mut self, _install: &Path, _role: &str) -> bool {
            self.looks += 1;
            self.commit_after.is_some_and(|n| self.looks > n)
        }
        fn sleep(&mut self, _d: Duration) {}
        fn state_held(&mut self, _new: &Receipt) -> bool {
            self.held
        }
    }

    fn host(platform: Platform, home: &Path) -> Host {
        Host {
            platform,
            home: home.to_path_buf(),
            uid: 501,
            sid: Some("S-1-5-21-1-2-3-1001".into()),
        }
    }

    fn spec(name: &str) -> Spec {
        Spec {
            name: name.into(),
            ..Spec::example()
        }
    }

    const ALL: [Platform; 3] = [Platform::Linux, Platform::Macos, Platform::Windows];

    #[test]
    fn a_preview_writes_nothing_and_calls_no_manager() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = host(p, dir.path());
            let mut m = Script::new(None);
            let plan = install(&h, spec("kordlet-worker"), None, false, &mut m).unwrap();
            assert!(!plan.applied && !plan.commands.is_empty());
            assert!(m.calls.is_empty());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{p:?}");
        }
    }

    #[test]
    fn an_install_writes_a_receipt_and_refuses_a_definition_it_does_not_own() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = host(p, dir.path());
            let mut m = Script::new(None);
            install(&h, spec("kordlet-worker"), None, true, &mut m).unwrap();
            let receipt = read_receipt(&h, "kordlet-worker").unwrap().unwrap();
            assert!(receipt.activated && receipt.enabled);
            let bytes = std::fs::read(&receipt.definition_path).unwrap();
            assert_eq!(receipt.sha256, kordlet_types::hash::sha256_hex(&bytes));
            // Reinstalling our own definition works; one edited by hand is refused.
            install(&h, spec("kordlet-worker"), None, true, &mut m).unwrap();
            std::fs::write(&receipt.definition_path, b"edited").unwrap();
            assert!(matches!(
                install(&h, spec("kordlet-worker"), None, true, &mut m),
                Err(ServiceError::Refused(_))
            ));
            // A definition that is there without a receipt is refused too.
            let other = h.definition_path("someone-else");
            std::fs::create_dir_all(other.parent().unwrap()).unwrap();
            std::fs::write(&other, b"not ours").unwrap();
            assert!(install(&h, spec("someone-else"), None, true, &mut m).is_err());
            assert_eq!(std::fs::read(&other).unwrap(), b"not ours");
        }
    }

    #[test]
    fn adopting_copies_the_v1_environment_starts_nothing_and_leaves_the_old_definition_alone() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = host(p, dir.path());
            let v1_state = h.state("kordlet-worker-v1");
            std::fs::create_dir_all(&v1_state).unwrap();
            std::fs::write(
                v1_state.join("run.py"),
                "import os\nos.environ.update({'PYTHONUNBUFFERED': '1', 'PATH': '/opt/tools/bin:/usr/bin', \
                 'CARGO_BUILD_JOBS': '4', 'SECRET_TOKEN': 'x'})\n",
            )
            .unwrap();
            let v1_definition = match p {
                Platform::Windows => v1_state.join("task.xml"),
                _ => h.definition_path("kordlet-worker-v1"),
            };
            std::fs::create_dir_all(v1_definition.parent().unwrap()).unwrap();
            std::fs::write(&v1_definition, b"v1 definition").unwrap();
            let mut m = Script::new(None);
            let mut s = spec("kordlet-worker-v2");
            s.env.clear();
            let plan = install(&h, s, Some("kordlet-worker-v1"), true, &mut m).unwrap();
            assert_eq!(plan.env["PATH"], "/opt/tools/bin:/usr/bin");
            assert_eq!(plan.env["CARGO_BUILD_JOBS"], "4");
            assert!(!plan.env.contains_key("SECRET_TOKEN") && !plan.env.contains_key("PYTHONUNBUFFERED"));
            let cmds = h.commands("kordlet-worker-v2");
            for line in cmds.start.iter().chain(&cmds.enable) {
                assert!(!m.calls.contains(&line.join(" ")), "{p:?}: {:?}", m.calls);
            }
            assert!(!read_receipt(&h, "kordlet-worker-v2").unwrap().unwrap().enabled);
            assert_eq!(std::fs::read(&v1_definition).unwrap(), b"v1 definition");
            assert!(install(&h, spec("same"), Some("same"), true, &mut m).is_err());
        }
    }

    fn installed_pair(p: Platform, dir: &Path) -> Host {
        let h = host(p, dir);
        let mut m = Script::new(None);
        install(&h, spec("old"), None, true, &mut m).unwrap();
        install(&h, spec("new"), None, true, &mut m).unwrap();
        h
    }

    #[test]
    fn a_switch_detaches_first_then_starts_waits_and_only_then_stops_the_old_one() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = installed_pair(p, dir.path());
            let mut m = Script::new(Some(3));
            let argv = vec!["kordlet".to_string(), "service".into(), "switch".into()];
            assert_eq!(
                switch(&h, "old", "new", false, &argv, COMMIT_DEADLINE, &mut m).unwrap(),
                Switched::Detached
            );
            assert_eq!(m.calls.len(), 1);
            assert!(m.calls[0].starts_with("detach kordlet service switch") && m.calls[0].ends_with("--detached"));

            let mut m = Script::new(Some(3));
            assert_eq!(
                switch(&h, "old", "new", true, &argv, COMMIT_DEADLINE, &mut m).unwrap(),
                Switched::Done
            );
            let new_start = h.commands("new").start[0].join(" ");
            let old_stop = h.commands("old").stop[0].join(" ");
            let old_disable = h.commands("old").disable[0].join(" ");
            let at = |line: &str| m.calls.iter().position(|c| c == line).unwrap();
            assert!(at(&new_start) < at(&old_disable), "{p:?}: {:?}", m.calls);
            assert!(at(&old_disable) < at(&old_stop) || p == Platform::Linux, "{p:?}");
            assert!(m.looks >= 4, "the old one was stopped only after the new one committed");
            assert!(!read_receipt(&h, "old").unwrap().unwrap().enabled);
            assert_eq!(
                last_switch(&h).unwrap(),
                LastSwitch {
                    from: "old".into(),
                    to: "new".into()
                }
            );
        }
    }

    #[test]
    fn a_new_service_that_never_commits_is_stopped_and_the_old_one_keeps_running() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = installed_pair(p, dir.path());
            let mut m = Script::new(None);
            let argv = vec!["kordlet".to_string()];
            assert!(switch(&h, "old", "new", true, &argv, Duration::from_secs(5), &mut m).is_err());
            let old_cmds = h.commands("old");
            for line in old_cmds.stop.iter().chain(&old_cmds.disable) {
                assert!(!m.calls.contains(&line.join(" ")), "{p:?}: the old service was touched");
            }
            assert!(m.calls.contains(&h.commands("new").stop[0].join(" ")));
            assert!(read_receipt(&h, "old").unwrap().unwrap().enabled);
            assert!(!read_receipt(&h, "new").unwrap().unwrap().enabled);
            assert!(last_switch(&h).is_err(), "a failed switch leaves nothing to revert");
        }
    }

    // A worker whose state the old one holds is started only after the old one was stopped (not disabled); when it
    // commits the old one is disabled, and when it does not, it is stopped and the old one started again.
    #[test]
    fn a_worker_on_the_old_ones_state_starts_after_it_stopped_and_a_failure_restarts_it() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = installed_pair(p, dir.path());
            let argv = vec!["kordlet".to_string()];
            let (old, new) = (h.commands("old"), h.commands("new"));
            let mut m = Script::new(Some(2));
            m.held = true;
            assert_eq!(
                switch(&h, "old", "new", true, &argv, COMMIT_DEADLINE, &mut m).unwrap(),
                Switched::Done
            );
            let at = |m: &Script, line: &Vec<String>| m.calls.iter().position(|c| *c == line.join(" "));
            assert!(
                at(&m, &old.stop[0]).unwrap() < at(&m, &new.start[0]).unwrap(),
                "{p:?}: {:?}",
                m.calls
            );
            assert!(at(&m, &old.disable[0]).is_some());
            assert!(!read_receipt(&h, "old").unwrap().unwrap().enabled);

            let dir = tempfile::tempdir().unwrap();
            let h = installed_pair(p, dir.path());
            let (old, new) = (h.commands("old"), h.commands("new"));
            let mut m = Script::new(None);
            m.held = true;
            let e = switch(&h, "old", "new", true, &argv, Duration::from_secs(3), &mut m).unwrap_err();
            assert!(e.to_string().contains("started again"), "{e}");
            let restarted = m.calls.iter().rposition(|c| *c == old.start[0].join(" ")).unwrap();
            assert!(at(&m, &new.stop[0]).unwrap() < restarted, "{p:?}: {:?}", m.calls);
            assert!(at(&m, &old.disable[0]).is_none(), "the old one stays enabled");
            assert!(read_receipt(&h, "old").unwrap().unwrap().enabled);
            assert!(!read_receipt(&h, "new").unwrap().unwrap().enabled);
        }
    }

    // A failed stop of the old one starts it again; a switch whose process died part way leaves a marker that blocks
    // the next switch, and `revert` restores the old one from it.
    #[test]
    fn a_failed_or_interrupted_stop_first_switch_restores_the_old_one() {
        for p in ALL {
            let dir = tempfile::tempdir().unwrap();
            let h = installed_pair(p, dir.path());
            let argv = vec!["kordlet".to_string()];
            let old = h.commands("old");
            let mut m = Script::new(Some(2));
            m.held = true;
            m.fail_on = Some(old.stop[0].join(" "));
            let e = switch(&h, "old", "new", true, &argv, COMMIT_DEADLINE, &mut m).unwrap_err();
            assert!(e.to_string().contains("started again"), "{p:?}: {e}");
            assert!(
                m.calls.iter().any(|c| *c == old.start[0].join(" ")),
                "{p:?}: {:?}",
                m.calls
            );
            assert!(
                interrupted_switch(&h).is_none(),
                "{p:?}: an ended switch leaves no marker"
            );

            // The switch process died after it stopped the old one: the marker it wrote stays.
            let marker = Switching {
                from: "old".into(),
                to: "new".into(),
                stop_first: true,
            };
            write_private(&switching_path(&h), &serde_json::to_vec(&marker).unwrap()).unwrap();
            let mut m = Script::new(Some(0));
            let e = switch(&h, "old", "new", true, &argv, COMMIT_DEADLINE, &mut m).unwrap_err();
            assert!(e.to_string().contains("interrupted"), "{p:?}: {e}");
            assert!(m.calls.is_empty(), "{p:?}: nothing touched");
            recover(&h, &interrupted_switch(&h).unwrap(), &mut m).unwrap();
            let new = h.commands("new");
            assert!(m.calls.iter().any(|c| *c == new.stop[0].join(" ")));
            assert!(m.calls.iter().any(|c| *c == old.start[0].join(" ")));
            assert!(interrupted_switch(&h).is_none());
            assert!(read_receipt(&h, "old").unwrap().unwrap().enabled);
            assert!(!read_receipt(&h, "new").unwrap().unwrap().enabled);
        }
    }

    // A worker service's state directory is read from the configuration its receipt's arguments name, or from its
    // definition for an older receipt; another role has none.
    #[test]
    fn a_worker_services_state_directory_is_read_from_its_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("worker.toml");
        std::fs::write(
            &config,
            format!(
                "id = \"worker-1\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:1\"\ntoken_file = \"{t}\"\n\
                 state_dir = \"{s}\"\nevidence_answers = true\n",
                t = dir.path().join("w.key").display(),
                s = dir.path().join("state").display()
            ),
        )
        .unwrap();
        let h = host(Platform::Linux, dir.path());
        let mut m = Script::new(None);
        let mut s = spec("w");
        s.args = vec!["--config".into(), config.display().to_string()];
        install(&h, s, None, true, &mut m).unwrap();
        let mut receipt = read_receipt(&h, "w").unwrap().unwrap();
        assert_eq!(worker_state_dir(&receipt), Some(dir.path().join("state")));
        receipt.args.clear();
        assert_eq!(
            worker_state_dir(&receipt),
            Some(dir.path().join("state")),
            "from the definition"
        );
        receipt.role = "controller".into();
        assert_eq!(worker_state_dir(&receipt), None);
    }

    // The real manager finds a worker's state held while another holder has its lock, and free once it let go; a
    // service of another role holds no worker state.
    #[test]
    fn the_real_manager_finds_a_held_worker_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let config = dir.path().join("worker.toml");
        std::fs::write(
            &config,
            format!(
                "id = \"worker-1\"\nmachine = \"m\"\ncontroller = \"http://127.0.0.1:1\"\ntoken_file = \"{t}\"\n\
                 state_dir = \"{s}\"\nevidence_answers = true\n",
                t = dir.path().join("w.key").display(),
                s = state.display()
            ),
        )
        .unwrap();
        let h = host(Platform::Linux, dir.path());
        let mut s = spec("w");
        s.args = vec!["--config".into(), config.display().to_string()];
        install(&h, s, None, true, &mut Script::new(None)).unwrap();
        let mut receipt = read_receipt(&h, "w").unwrap().unwrap();
        let mut system = System {
            platform: Platform::this(),
        };
        let held = kordlet_proc::StateLock::acquire(&state).unwrap();
        assert!(system.state_held(&receipt), "another holder has the lock");
        drop(held);
        assert!(!system.state_held(&receipt), "free once let go");
        receipt.role = "controller".into();
        assert!(!system.state_held(&receipt));
    }

    /// `packaging/` holds what the generators write for a placeholder service; set `KORDLET_WRITE_TEMPLATES=1` to
    /// rewrite the files after a deliberate change.
    #[test]
    fn the_packaging_templates_are_what_the_generators_write() {
        let spec = Spec {
            name: "@NAME@".into(),
            role: "@ROLE@".into(),
            install: PathBuf::from("/@INSTALL@"),
            args: vec!["--config".into(), "@CONFIG@".into()],
            env: BTreeMap::from([("PATH".to_string(), "@PATH@".to_string())]),
            log: PathBuf::from("/@LOG@"),
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging");
        let files = [
            ("systemd/kordlet.service.in", systemd::unit(&spec).unwrap()),
            ("launchd/kordlet.plist.in", launchd::plist(&spec).unwrap()),
            (
                "windows/task.xml.in",
                windows::task_xml(&spec, "S-1-5-21-0-0-0-1000").unwrap(),
            ),
        ];
        for (path, text) in files {
            // The launcher is `kordlet.exe` when this runs on Windows; the templates name it `kordlet`.
            let text = text.replace("kordlet.exe", "kordlet").replace("\\kordlet", "/kordlet");
            let file = root.join(path);
            if std::env::var_os("KORDLET_WRITE_TEMPLATES").is_some() {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, &text).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(&file).unwrap_or_default(),
                text,
                "{path} drifted"
            );
        }
    }

    #[test]
    fn a_switch_from_a_v1_service_reads_its_receipt_and_names_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let h = host(Platform::Linux, dir.path());
        let mut m = Script::new(None);
        install(&h, spec("new"), None, true, &mut m).unwrap();
        // v1's receipt: `kind`, no platform, no install, no `enabled`.
        let v1 = h.state("old");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::write(
            v1.join("receipt.json"),
            r#"{"name": "old", "kind": "worker", "definition_path": "/x/old.service", "sha256": "00", "activated": true}"#,
        )
        .unwrap();
        let receipt = read_receipt(&h, "old").unwrap().unwrap();
        assert_eq!(receipt.role, "worker");
        assert!(receipt.enabled);
        let mut m = Script::new(Some(1));
        assert_eq!(
            switch(&h, "old", "new", true, &["kordlet".into()], COMMIT_DEADLINE, &mut m).unwrap(),
            Switched::Done
        );
        assert!(switch(&h, "../x", "new", true, &[], COMMIT_DEADLINE, &mut m).is_err());
        assert!(install(&h, spec("v2"), Some("../etc"), false, &mut m).is_err());
    }

    #[test]
    fn a_stale_commit_from_an_earlier_run_is_removed_before_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let h = installed_pair(Platform::Linux, dir.path());
        let install_dir = dir.path().join("install");
        std::fs::create_dir_all(install_dir.join("run")).unwrap();
        let mut moved = read_receipt(&h, "new").unwrap().unwrap();
        moved.install = install_dir.clone();
        write_receipt(&h, &moved).unwrap();
        std::fs::write(install_dir.join("run/worker.commit"), "1").unwrap();
        let mut m = Script::new(None);
        assert!(
            switch(
                &h,
                "old",
                "new",
                true,
                &["kordlet".into()],
                Duration::from_secs(2),
                &mut m
            )
            .is_err()
        );
        assert!(!install_dir.join("run/worker.commit").exists());
    }

    #[test]
    fn a_v1_runner_dict_is_read() {
        let env = runner_environment("x=1\nos.environ.update({'PATH': '/a:/b', \"K\": 'it\\'s'})\n");
        assert_eq!(env["PATH"], "/a:/b");
        assert_eq!(env["K"], "it's");
    }
}
