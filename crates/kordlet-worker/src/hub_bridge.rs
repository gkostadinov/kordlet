//! The bridge to an existing agent hub, which stays authoritative for its sessions, tasks and resource locks.
//!
//! Every hub operation runs the hub's own launcher with a fixed argv: no shell, no command template, a 25 s bound
//! and at most 4 MiB of output. A mutation whose outcome is unknown is never retried. A persistent registration
//! goes through three durable receipt phases (`prepared`, `intent`, `confirmed`), so a lost response is reconciled
//! read-only instead of registering twice. Handoffs that look like they carry a credential are refused. A lock is
//! released only when this worker holds it or recorded taking it.
//!
//! Ported from `swarmhub/hub.py:15-212` and `swarmhub/worker.py:579-626, 689-724`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, CollectSink, LongLines, RunError, Runner, StreamCaps, SystemRunner,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// The bound on one launcher call.
pub const HUB_TIMEOUT: Duration = Duration::from_secs(25);
/// The smallest and largest `hub.timeout_seconds` a worker accepts.
pub const MIN_TIMEOUT_SECONDS: u64 = 5;
pub const MAX_TIMEOUT_SECONDS: u64 = 300;
/// The largest launcher answer.
pub const MAX_OUTPUT: usize = 4 * 1024 * 1024;
/// How long an unavailable hub is left alone before the next attempt.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// A hub operation failed; a mutation can have an unknown outcome and is never retried.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HubError(pub String);

fn err(message: &str) -> HubError {
    HubError(message.to_string())
}

const UNAVAILABLE: &str = "Hub unavailable; operation outcome may be unknown. Inspect before retrying.";

/// A hub agent ID: `[A-Za-z0-9][A-Za-z0-9_.-]{0,159}`.
pub fn agent_id_ok(value: &str) -> bool {
    (1..=160).contains(&value.len())
        && value.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn identifier(value: Option<&str>) -> Result<String, HubError> {
    value
        .filter(|v| agent_id_ok(v))
        .map(str::to_string)
        .ok_or_else(|| err("Invalid hub agent ID"))
}

fn bounded(value: &str, limit: usize) -> Result<&str, HubError> {
    if value.is_empty() || value.chars().count() > limit || value.contains('\0') {
        return Err(err("Invalid hub field"));
    }
    Ok(value)
}

/// Whether handoff text looks like it carries a credential (v1's `publish` guard): a bearer token, a private key
/// block, or `api_key|password|secret|token` followed by `=` or `:` and a value.
pub fn looks_secret(text: &str) -> bool {
    let lower = text.to_lowercase();
    for (at, marker) in lower.match_indices("-----begin ") {
        let rest = &lower[at + marker.len()..];
        let segment = rest.split('-').next().unwrap_or_default();
        if segment.contains("private key") {
            return true;
        }
    }
    for (at, word) in lower.match_indices("bearer") {
        let boundary = lower[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        let rest = &lower[at + word.len()..];
        let gap = rest.chars().take_while(|c| c.is_whitespace()).count();
        if boundary && gap > 0 && rest.chars().nth(gap).is_some_and(|c| !c.is_whitespace()) {
            return true;
        }
    }
    for key in ["api_key", "api-key", "apikey", "password", "secret", "token"] {
        for (at, _) in lower.match_indices(key) {
            let rest = &lower[at + key.len()..];
            let rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix(['=', ':']) {
                let after = after.trim_start();
                if after.chars().next().is_some_and(|c| !c.is_whitespace()) {
                    return true;
                }
            }
        }
    }
    false
}

/// A session on the hub, through its launcher.
pub struct HubBridge {
    interpreter: String,
    launcher: PathBuf,
    agent_id: Option<String>,
    owned: BTreeSet<String>,
    runner: Arc<dyn Runner>,
    timeout: Duration,
}

impl std::fmt::Debug for HubBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubBridge")
            .field("agent_id", &self.agent_id)
            .field("owned", &self.owned)
            .finish_non_exhaustive()
    }
}

/// The interpreter a launcher runs with by default.
pub fn default_interpreter() -> String {
    if cfg!(windows) {
        "python".into()
    } else {
        "python3".into()
    }
}

impl HubBridge {
    /// A bridge to the launcher at `launcher`, optionally for an existing session.
    pub fn new(launcher: &Path, agent_id: Option<&str>) -> Result<Self, HubError> {
        let launcher = kordlet_targets::worktree::deps::resolve(launcher);
        let agent_id = match agent_id {
            Some(id) => Some(identifier(Some(id))?),
            None => None,
        };
        Ok(HubBridge {
            interpreter: default_interpreter(),
            launcher,
            agent_id,
            owned: BTreeSet::new(),
            runner: Arc::new(SystemRunner),
            timeout: HUB_TIMEOUT,
        })
    }

    /// Builds a bridge from the worker's `hub` setting:
    /// `{"launcher", "agent_id"?, "interpreter"?, "timeout_seconds"?}`. `timeout_seconds` bounds one launcher call
    /// (default [`HUB_TIMEOUT`]); a hub whose heartbeat walks many tasks on a slow share needs more than the default.
    pub fn from_config(hub: &Value) -> Result<Self, HubError> {
        let launcher = hub
            .get("launcher")
            .and_then(Value::as_str)
            .ok_or_else(|| err("Hub launcher is not configured"))?;
        let mut bridge = HubBridge::new(Path::new(launcher), hub.get("agent_id").and_then(Value::as_str))?;
        if let Some(interpreter) = hub.get("interpreter").and_then(Value::as_str) {
            bridge.interpreter = bounded(interpreter, 4096)?.to_string();
        }
        if let Some(value) = hub.get("timeout_seconds") {
            match value.as_u64() {
                Some(seconds) if (MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&seconds) => {
                    bridge.timeout = Duration::from_secs(seconds);
                }
                _ => {
                    return Err(err(&format!(
                        "hub.timeout_seconds must be a whole number from {MIN_TIMEOUT_SECONDS} to {MAX_TIMEOUT_SECONDS}"
                    )));
                }
            }
        }
        Ok(bridge)
    }

    pub fn with_runner(mut self, runner: Arc<dyn Runner>) -> Self {
        self.runner = runner;
        self
    }

    pub fn with_interpreter(mut self, interpreter: &str) -> Self {
        self.interpreter = interpreter.to_string();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn agent_id(&self) -> Option<&str> {
        self.agent_id.as_deref()
    }

    /// Whether this bridge took `resource` and has not released it.
    pub fn owns(&self, resource: &str) -> bool {
        self.owned.contains(resource)
    }

    /// Runs the launcher once. No shell, no retry, no transcript access.
    fn run(&self, args: &[&str]) -> Result<Value, HubError> {
        let mut argv: Vec<OsString> = vec![self.interpreter.clone().into(), self.launcher.clone().into()];
        argv.extend(args.iter().map(OsString::from));
        let cwd = self
            .launcher
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let mut cmd = BoundedCommand::new(argv, cwd, self.timeout);
        cmd.env = EnvSpec::InheritStripped;
        cmd.caps = StreamCaps {
            line: MAX_OUTPUT + 1,
            general: MAX_OUTPUT + 64 * 1024,
            session: MAX_OUTPUT + 64 * 1024,
            long_lines: LongLines::Kill,
        };
        let mut sink = CollectSink::default();
        let result = match self.runner.run(&cmd, &mut sink, &CancelToken::new()) {
            Ok(result) => result,
            Err(
                RunError::CleanupFailed { .. } | RunError::Spawn(_) | RunError::Refused(_) | RunError::Cancelled { .. },
            ) => {
                return Err(err(UNAVAILABLE));
            }
        };
        if result.timed_out {
            return Err(err(UNAVAILABLE));
        }
        if result.stdout_truncated || sink.stdout.len() > MAX_OUTPUT {
            return Err(err("Hub response exceeded the bridge limit"));
        }
        if result.exit_code != Some(0) {
            let text = String::from_utf8_lossy(&sink.stderr).to_lowercase();
            let category = if text.contains("operation not permitted")
                || text.contains("permission denied")
                || text.contains("permissionerror")
            {
                "access denied"
            } else if text.contains("timed out") || text.contains("connection") {
                "transport unavailable"
            } else {
                "command rejected"
            };
            return Err(HubError(format!(
                "Hub {category}; no automatic mutation retry. Inspect hub state before retrying."
            )));
        }
        let Ok(stdout) = String::from_utf8(sink.stdout) else {
            return Err(err(UNAVAILABLE));
        };
        let value: Value = serde_json::from_str(&stdout)
            .map_err(|_| err("Hub returned invalid JSON; inspect state before retrying mutations."))?;
        let valid = match &value {
            Value::Object(map) => !map.contains_key("error"),
            Value::Array(_) => true,
            _ => false,
        };
        if !valid {
            return Err(err("Hub returned an invalid response"));
        }
        Ok(value)
    }

    fn agent(&self) -> Result<String, HubError> {
        self.agent_id
            .clone()
            .ok_or_else(|| err("Register a unique hub session before modifying shared state"))
    }

    /// Recent agents and open tasks, compact and capped; never transcripts.
    pub fn snapshot(&self) -> Result<Value, HubError> {
        let agents = self.run(&["agents"])?;
        let tasks = self.run(&["tasks"])?;
        let (Some(agents), Some(tasks)) = (agents.as_array(), tasks.as_array()) else {
            return Err(err("Invalid hub discovery response"));
        };
        fn compact<'a>(rows: impl Iterator<Item = &'a Value>, keys: &[&str], limit: usize) -> Vec<Value> {
            let mut out = Vec::new();
            for row in rows {
                let Some(row) = row.as_object() else { continue };
                let mut item = Map::new();
                for key in keys {
                    match row.get(*key) {
                        Some(Value::String(s)) => {
                            item.insert(key.to_string(), json!(s.chars().take(320).collect::<String>()));
                        }
                        Some(v @ (Value::Number(_) | Value::Bool(_) | Value::Null)) => {
                            item.insert(key.to_string(), v.clone());
                        }
                        _ => {}
                    }
                }
                out.push(Value::Object(item));
                if out.len() >= limit {
                    break;
                }
            }
            out
        }
        let active = agents.iter().filter(|r| r.get("recent") == Some(&Value::Bool(true)));
        let open = tasks.iter().filter(|r| {
            r.is_object() && !matches!(r.get("status").and_then(Value::as_str), Some("done" | "cancelled"))
        });
        Ok(json!({
            "agents": compact(active, &["id", "machine", "tool", "status", "recent", "heartbeat_at", "heartbeat_age_seconds", "project"], 100),
            "tasks": compact(open, &["id", "title", "project", "status", "owner", "assigned_to", "updated_at"], 100),
        }))
    }

    /// Registers a new session once.
    pub fn register(&mut self, project: &str, thread: &str) -> Result<String, HubError> {
        if self.agent_id.is_some() {
            return Err(err("Bridge already has a session; do not register it twice"));
        }
        let result = self.run(&[
            "register",
            "--tool",
            "swarmhub",
            "--project",
            bounded(project, 4096)?,
            "--thread",
            bounded(thread, 200)?,
        ])?;
        if !result.is_object() {
            return Err(err("Invalid hub registration response"));
        }
        let id = identifier(result.get("id").and_then(Value::as_str))?;
        self.agent_id = Some(id.clone());
        Ok(id)
    }

    /// Prepares one intent, reconciles it read-only and publishes at most once. A lost response is never permission
    /// to register again: the intended agent ID and thread are durable before publication.
    pub fn register_persistent(
        &mut self,
        project: &str,
        thread: &str,
        receipt_path: &Path,
    ) -> Result<String, HubError> {
        let project = bounded(project, 4096)?.to_string();
        let mut thread = bounded(thread, 200)?.to_string();
        let path = if receipt_path.is_absolute() {
            receipt_path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(receipt_path)
        };
        let _guard = receipt_lock(&path)?;
        let mut record: Map<String, Value>;
        if std::fs::symlink_metadata(&path).is_ok() {
            if !private_regular(&path) {
                return Err(err("Hub registration receipt must be a private regular file"));
            }
            let inspect = || err("Hub registration receipt requires inspection");
            record = std::fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v.as_object().cloned())
                .ok_or_else(inspect)?;
            if record.get("version") != Some(&json!(1))
                || record.get("project").and_then(Value::as_str) != Some(project.as_str())
                || !matches!(
                    record.get("phase").and_then(Value::as_str),
                    Some("prepared" | "intent" | "confirmed")
                )
            {
                return Err(inspect());
            }
            thread = bounded(record.get("thread").and_then(Value::as_str).unwrap_or_default(), 200)?.to_string();
        } else {
            let intended = match &self.agent_id {
                Some(id) => id.clone(),
                None => format!(
                    "kordlet-{}",
                    &hex::encode(Sha256::digest(format!("{project}\0{thread}").as_bytes()))[..32]
                ),
            };
            record = Map::new();
            record.insert("version".into(), json!(1));
            record.insert("project".into(), json!(project));
            record.insert("thread".into(), json!(thread));
            record.insert("agent_id".into(), json!(intended));
            record.insert(
                "phase".into(),
                json!(if self.agent_id.is_some() {
                    "confirmed"
                } else {
                    "prepared"
                }),
            );
            save_receipt(&path, &record)?;
        }
        let intended = identifier(record.get("agent_id").and_then(Value::as_str))?;
        self.run(&["protocol"])?;
        // A confirmed registration needs no discovery, and a heartbeat validates it directly: the hub's whole roster
        // can outgrow what one answer carries (2,048 agents, 1.1 MB, on 2026-12-15), and a failed listing then kept
        // this worker off the hub, withholding every project that needs a hub lock.
        if record.get("phase").and_then(Value::as_str) == Some("confirmed") {
            self.agent_id = Some(intended.clone());
            return Ok(intended);
        }
        let agents = self.run(&["agents"])?;
        let Some(agents) = agents.as_array() else {
            return Err(err("Hub registration discovery returned an invalid response"));
        };
        let matching: Vec<&Value> = agents
            .iter()
            .filter(|row| {
                row.get("id").and_then(Value::as_str) == Some(intended.as_str())
                    || (row.get("thread").and_then(Value::as_str) == Some(thread.as_str())
                        && row.get("project").and_then(Value::as_str) == Some(project.as_str())
                        && row.get("tool").and_then(Value::as_str) == Some("swarmhub"))
            })
            .collect();
        if matching.len() > 1 {
            return Err(err(
                "Multiple hub registrations match this intent; inspect without retrying",
            ));
        }
        if let Some(found) = matching.first() {
            if found.get("id").and_then(Value::as_str) != Some(intended.as_str()) {
                return Err(err("Hub registration identity does not match its durable intent"));
            }
            record.insert("phase".into(), json!("confirmed"));
            save_receipt(&path, &record)?;
            self.agent_id = Some(intended.clone());
            return Ok(intended);
        }
        if record.get("phase").and_then(Value::as_str) == Some("intent") {
            return Err(err(
                "Hub registration outcome is unconfirmed; read-only reconciliation required before any retry",
            ));
        }
        record.insert("phase".into(), json!("intent"));
        save_receipt(&path, &record)?;
        let result = self.run(&[
            "register",
            "--agent",
            &intended,
            "--tool",
            "swarmhub",
            "--project",
            &project,
            "--thread",
            &thread,
        ])?;
        if result.get("id").and_then(Value::as_str) != Some(intended.as_str())
            || result.get("thread").and_then(Value::as_str) != Some(thread.as_str())
            || result.get("project").and_then(Value::as_str) != Some(project.as_str())
        {
            return Err(err(
                "Hub registration was not confirmed; reconcile the stored intent without retrying",
            ));
        }
        record.insert("phase".into(), json!("confirmed"));
        save_receipt(&path, &record)?;
        self.agent_id = Some(intended.clone());
        Ok(intended)
    }

    /// Refreshes the session's heartbeat with `active`, `idle` or `offline`.
    pub fn heartbeat(&self, status: &str) -> Result<Value, HubError> {
        if !matches!(status, "active" | "idle" | "offline") {
            return Err(err("Invalid hub status"));
        }
        let agent = self.agent()?;
        let result = self.run(&["heartbeat", "--agent", &agent, "--status", status])?;
        if result.get("agent").and_then(Value::as_str) != Some(agent.as_str()) {
            return Err(err("Hub heartbeat response did not match the session"));
        }
        Ok(result)
    }

    /// Takes a resource lock; ownership must be confirmed.
    pub fn acquire(&mut self, resource: &str, task: Option<&str>) -> Result<Value, HubError> {
        let resource = bounded(resource, 512)?.to_string();
        let agent = self.agent()?;
        let mut args = vec!["resource-acquire", "--agent", &agent, "--resource", &resource];
        let task = match task {
            Some(t) => Some(identifier(Some(t))?),
            None => None,
        };
        if let Some(task) = &task {
            args.extend(["--task", task]);
        }
        let result = self.run(&args)?;
        if result.get("resource").and_then(Value::as_str) != Some(resource.as_str())
            || result.get("agent").and_then(Value::as_str) != Some(agent.as_str())
        {
            return Err(err("Hub lock response did not confirm ownership"));
        }
        self.owned.insert(resource);
        Ok(result)
    }

    /// Releases a resource lock; the release must be confirmed.
    pub fn release(&mut self, resource: &str) -> Result<Value, HubError> {
        let resource = bounded(resource, 512)?.to_string();
        let agent = self.agent()?;
        let result = self.run(&["resource-release", "--agent", &agent, "--resource", &resource])?;
        if result.get("released").and_then(Value::as_str) != Some(resource.as_str()) {
            return Err(err("Hub response did not confirm lock release"));
        }
        self.owned.remove(&resource);
        Ok(result)
    }

    /// Publishes a summary handoff to everyone; never transcript bodies or secrets.
    pub fn publish(&self, topic: &str, text: &str) -> Result<Value, HubError> {
        let topic = bounded(topic, 120)?;
        let text = bounded(text, 4000)?;
        if looks_secret(text) {
            return Err(err("Hub handoff appears to contain a credential"));
        }
        let agent = self.agent()?;
        let result = self.run(&[
            "send", "--agent", &agent, "--to", "all", "--topic", topic, "--text", text,
        ])?;
        if result.get("sender").and_then(Value::as_str) != Some(agent.as_str()) || !result.get("id").is_some_and(truthy)
        {
            return Err(err("Hub did not confirm handoff publication; inspect before retrying"));
        }
        let kept: Map<String, Value> = ["id", "at", "topic"]
            .iter()
            .filter_map(|k| result.get(*k).map(|v| (k.to_string(), v.clone())))
            .collect();
        Ok(Value::Object(kept))
    }
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false)) && v != &json!("") && v != &json!(0)
}

fn private_regular(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 16384 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return false;
        }
    }
    true
}

fn receipt_lock(path: &Path) -> Result<std::fs::File, HubError> {
    let busy = || err("Hub registration receipt is busy or unavailable; no mutation retried");
    if let Some(parent) = path.parent() {
        kordlet_proc::private_dir(parent).map_err(|_| busy())?;
    }
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(PathBuf::from(lock_path)).map_err(|_| busy())?;
    // A child this process forked keeps a copy of a just-released lock until it execs: waited out, not read as busy.
    if !kordlet_proc::lock::try_lock_settled(&file).map_err(|_| busy())? {
        return Err(busy());
    }
    Ok(file)
}

fn save_receipt(path: &Path, record: &Map<String, Value>) -> Result<(), HubError> {
    kordlet_proc::atomic_write(path, Value::Object(record.clone()).to_string().as_bytes(), true)
        .map_err(|_| err(UNAVAILABLE))
}

// ------------------------------------------------------------------------------------------- worker-side hub state

/// The lock operations a job needs; the bridge implements them, tests fake them.
pub trait LockHub {
    fn owns(&self, resource: &str) -> bool;
    fn acquire(&mut self, resource: &str) -> Result<(), HubError>;
    fn release(&mut self, resource: &str) -> Result<(), HubError>;
}

impl LockHub for HubBridge {
    fn owns(&self, resource: &str) -> bool {
        HubBridge::owns(self, resource)
    }
    fn acquire(&mut self, resource: &str) -> Result<(), HubError> {
        HubBridge::acquire(self, resource, None).map(|_| ())
    }
    fn release(&mut self, resource: &str) -> Result<(), HubError> {
        HubBridge::release(self, resource).map(|_| ())
    }
}

/// The locks this worker recorded taking (`<state>/hub-locks.json`), kept across restarts so an interrupted job
/// cannot strand its project.
#[derive(Debug, Clone)]
pub struct HubLocks {
    path: PathBuf,
}

impl HubLocks {
    pub fn new(state: &Path) -> Self {
        HubLocks {
            path: state.join("hub-locks.json"),
        }
    }

    /// The recorded resources, oldest first; an unreadable file reads as none.
    pub fn recorded(&self) -> Vec<String> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }

    /// Records that a resource is held, or no longer held.
    pub fn record(&self, resource: &str, held: bool) -> std::io::Result<()> {
        let mut locks: Vec<String> = self.recorded().into_iter().filter(|r| r != resource).collect();
        if held {
            locks.push(resource.to_string());
        }
        kordlet_proc::atomic_write(&self.path, json!(locks).to_string().as_bytes(), true)
    }

    /// Releases every recorded lock that no job of this process holds (left by an interrupted job or a failed
    /// release) and forgets it; runs at startup and before each lock is taken. A lock never recorded here is never
    /// touched. Returns the resources released.
    pub fn release_stale(&self, hub: &mut dyn LockHub) -> Vec<String> {
        if std::fs::symlink_metadata(&self.path).is_err() {
            return Vec::new();
        }
        let mut released = Vec::new();
        for resource in self.recorded() {
            if hub.owns(&resource) {
                continue;
            }
            match hub.release(&resource) {
                Ok(()) => {
                    tracing::warn!(resource = %resource, "released a hub lock left by an interrupted job");
                    released.push(resource.clone());
                }
                Err(_) => tracing::warn!(resource = %resource, "a recorded hub lock was not held; nothing to release"),
            }
            let _ = self.record(&resource, false);
        }
        released
    }
}

/// The worker's hub session: registration on first use, a 30 s pause after a failure, and the availability the
/// worker advertises (v1 `_hub_bridge`, `_heartbeat_hub`).
#[derive(Debug)]
pub struct HubLink {
    hub: Value,
    state: PathBuf,
    worker_id: String,
    bridge: Option<HubBridge>,
    ready: bool,
    retry_after_us: u64,
    status: Value,
}

impl HubLink {
    /// `hub` is the worker's `hub` setting; nothing happens while it is empty.
    pub fn new(hub: Value, state: &Path, worker_id: &str) -> Self {
        HubLink {
            hub,
            state: state.to_path_buf(),
            worker_id: worker_id.to_string(),
            bridge: None,
            ready: false,
            retry_after_us: 0,
            status: json!({"availability": "unavailable", "reason": "not_registered"}),
        }
    }

    /// Replaces the bridge before first use (tests, a custom runner).
    pub fn with_bridge(mut self, bridge: HubBridge) -> Self {
        self.bridge = Some(bridge);
        self
    }

    /// The availability the worker advertises.
    pub fn status(&self) -> &Value {
        &self.status
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    fn configured(&self) -> bool {
        !matches!(&self.hub, Value::Null | Value::Bool(false)) && self.hub != json!({})
    }

    /// The registered bridge, registering at most once per 30 s after a failure. `now_us` is the continuous clock;
    /// `nonce` makes the registration thread unique (fresh random hex from the caller).
    pub fn bridge(&mut self, now_us: u64, nonce: &str) -> Option<&mut HubBridge> {
        if !self.configured() {
            return None;
        }
        if self.ready && self.bridge.is_some() {
            return self.bridge.as_mut();
        }
        if now_us < self.retry_after_us {
            return None;
        }
        let attempt = (|| -> Result<(), HubError> {
            if self.bridge.is_none() {
                self.bridge = Some(HubBridge::from_config(&self.hub)?);
            }
            let thread = format!("worker-{}-{nonce}", self.worker_id);
            let receipt = self.state.join("hub-registration.json");
            let bridge = self.bridge.as_mut().ok_or_else(|| err(UNAVAILABLE))?;
            bridge.register_persistent("SwarmHub", &thread, &receipt)?;
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                self.ready = true;
                let id = self.bridge.as_ref().and_then(|b| b.agent_id().map(str::to_string));
                self.status = json!({"availability": "available", "agent_id": id});
                self.bridge.as_mut()
            }
            Err(error) => {
                self.retry_after_us = now_us + RETRY_AFTER.as_micros() as u64;
                self.ready = false;
                let reason = if error.0.contains("access denied") {
                    "filesystem_access_denied"
                } else {
                    "registration_or_transport_requires_reconciliation"
                };
                self.status = json!({"availability": "unavailable", "reason": reason});
                tracing::warn!(
                    reason,
                    "hub unavailable; controller visibility retained and shared-resource projects withheld"
                );
                None
            }
        }
    }

    /// Releases the stale locks `locks` recorded ([`HubLocks::release_stale`]) at worker startup, as v1 does after it
    /// registers (`W:2395-2396`): a worker that restarted while the hub was down otherwise keeps its own stale lock
    /// until its next job of that project asks for it. Nothing is recorded, nothing is done (the hub is not even
    /// registered with); a hub that cannot be reached now leaves the record for the next acquire. Returns the
    /// resources released.
    pub fn release_stale(&mut self, locks: &HubLocks, now_us: u64, nonce: &str) -> Vec<String> {
        if locks.recorded().is_empty() {
            return Vec::new();
        }
        match self.bridge(now_us, nonce) {
            Some(bridge) => locks.release_stale(bridge),
            None => Vec::new(),
        }
    }

    /// Sends a hub heartbeat. Returns whether the hub took it, and whether availability changed (then the worker
    /// advertises again; an `offline` heartbeat never does).
    pub fn heartbeat(&mut self, status: &str, now_us: u64, nonce: &str) -> (bool, bool) {
        if status == "offline" && !self.ready {
            return (false, false);
        }
        let previous = self.ready;
        let ok = match self.bridge(now_us, nonce) {
            None => false,
            Some(bridge) => match bridge.heartbeat(status) {
                Ok(_) => true,
                Err(_) => {
                    self.ready = false;
                    self.retry_after_us = now_us + RETRY_AFTER.as_micros() as u64;
                    self.status = json!({"availability": "unavailable", "reason": "heartbeat_unavailable"});
                    tracing::warn!("hub heartbeat unavailable; independent controller work remains observable");
                    false
                }
            },
        };
        (ok, previous != self.ready && status != "offline")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const LAUNCHER: &str = r#"
DIR=$(dirname "$0")
for a in "$@"; do printf '[%s]' "$a" >> "$DIR/calls.log"; done; echo >> "$DIR/calls.log"
MODE=$(cat "$DIR/mode" 2>/dev/null)
cmd=$1; shift
agent=; thread=; project=; resource=
while [ $# -gt 0 ]; do
  case "$1" in
    --agent) agent=$2; shift 2;; --thread) thread=$2; shift 2;; --project) project=$2; shift 2;;
    --resource) resource=$2; shift 2;; *) shift;;
  esac
done
case "$cmd" in
  protocol) echo '{"ok":true}';;
  agents) if [ "$MODE" = big ]; then head -c 5000000 /dev/zero | tr '\0' a; elif [ -f "$DIR/agents.json" ]; then cat "$DIR/agents.json"; else echo '[]'; fi;;
  tasks) echo '[{"id":"t1","status":"done"},{"id":"t2","status":"open","title":"x"}]';;
  register) if [ "$MODE" = slow ]; then sleep 10; fi; printf '{"id":"%s","thread":"%s","project":"%s"}\n' "$agent" "$thread" "$project";;
  heartbeat) printf '{"agent":"%s"}\n' "$agent";;
  resource-acquire) if [ "$MODE" = deny ]; then echo "PermissionError: Permission denied" >&2; exit 1; fi
    printf '{"resource":"%s","agent":"%s"}\n' "$resource" "$agent";;
  resource-release) printf '{"released":"%s"}\n' "$resource";;
  send) printf '{"sender":"%s","id":"m1","at":1,"topic":"t"}\n' "$agent";;
esac
"#;

    fn launcher() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launcher.sh");
        std::fs::write(&path, LAUNCHER).unwrap();
        (dir, path)
    }

    fn bridge(path: &Path, agent: Option<&str>) -> HubBridge {
        HubBridge::new(path, agent).unwrap().with_interpreter("sh")
    }

    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn fixed_argv_never_uses_a_shell_and_locks_must_confirm_ownership() {
        let (dir, path) = launcher();
        let mut hub = bridge(&path, Some("agent-1"));
        let resource = "kordlet:demo; touch pwned $(id)";
        hub.acquire(resource, None).unwrap();
        assert!(hub.owns(resource));
        assert!(!dir.path().join("pwned").exists());
        assert_eq!(
            calls(dir.path())[0],
            format!("[resource-acquire][--agent][agent-1][--resource][{resource}]")
        );
        hub.release(resource).unwrap();
        assert!(!hub.owns(resource));
        let snapshot = hub.snapshot().unwrap();
        assert_eq!(snapshot["tasks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn errors_are_classified_and_never_retried() {
        let (dir, path) = launcher();
        std::fs::write(dir.path().join("mode"), "deny").unwrap();
        let mut hub = bridge(&path, Some("agent-1"));
        let error = hub.acquire("kordlet:demo", None).unwrap_err();
        assert!(error.0.starts_with("Hub access denied; no automatic mutation retry"));
        assert!(!error.0.contains("PermissionError"));
        assert_eq!(calls(dir.path()).len(), 1);
        assert!(!hub.owns("kordlet:demo"));
        std::fs::write(dir.path().join("mode"), "big").unwrap();
        assert_eq!(hub.snapshot().unwrap_err().0, "Hub response exceeded the bridge limit");
    }

    #[test]
    fn the_configured_timeout_bounds_a_launcher_call_and_a_bad_value_is_refused() {
        let (dir, path) = launcher();
        let launcher = path.to_str().unwrap();
        assert_eq!(
            HubBridge::from_config(&json!({"launcher": launcher})).unwrap().timeout,
            HUB_TIMEOUT
        );
        let slow = HubBridge::from_config(&json!({"launcher": launcher, "timeout_seconds": 90})).unwrap();
        assert_eq!(slow.timeout, Duration::from_secs(90));
        for bad in [json!(4), json!(301), json!(-1), json!(2.5), json!("90")] {
            let error = HubBridge::from_config(&json!({"launcher": launcher, "timeout_seconds": bad})).unwrap_err();
            assert!(error.0.contains("timeout_seconds"), "{bad}");
        }
        drop(dir);
    }

    /// The system runner, keeping the bridge's deadline for the one command named and giving every other command at
    /// least a minute: those are real processes too, and on a machine running many suites a `sh` reading its
    /// launcher took longer than the 1 s the timed command is given.
    struct OnlyTimed(&'static str);

    impl Runner for OnlyTimed {
        fn run(
            &self,
            cmd: &BoundedCommand,
            sink: &mut dyn kordlet_proc::run::OutputSink,
            cancel: &CancelToken,
        ) -> Result<kordlet_proc::run::RunResult, RunError> {
            let mut cmd = cmd.clone();
            if cmd.argv.get(2).is_none_or(|a| a != self.0) {
                cmd.deadline = cmd.deadline.max(Duration::from_secs(60));
            }
            SystemRunner.run(&cmd, sink, cancel)
        }
    }

    /// [`HubBridge::register_persistent`] once the receipt's lock has settled: asked again, for at most 30 s, only
    /// while the answer is that the receipt is busy, which it answers before it runs the launcher or touches the
    /// receipt. A child that another test of this process forked keeps a copy of the lock this test just released
    /// until it execs; the lock waits that out for `FORK_SETTLE` (250 ms), which a loaded machine outlasts.
    fn registered(hub: &mut HubBridge, project: &str, thread: &str, receipt: &Path) -> Result<String, HubError> {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let answer = hub.register_persistent(project, thread, receipt);
            match &answer {
                Err(e) if e.0.starts_with("Hub registration receipt is busy") => {
                    if std::time::Instant::now() >= deadline {
                        return answer;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return answer,
            }
        }
    }

    #[test]
    fn a_timeout_leaves_an_intent_receipt_and_is_never_retried() {
        let (dir, path) = launcher();
        std::fs::write(dir.path().join("mode"), "slow").unwrap();
        let receipt = dir.path().join("state/hub-registration.json");
        // The registration is what runs out of time (it sleeps 10 s, given 1 s); the discovery before it finishes.
        let mut hub = bridge(&path, None)
            .with_timeout(Duration::from_secs(1))
            .with_runner(Arc::new(OnlyTimed("register")));
        let error = registered(&mut hub, "SwarmHub", "worker-w-1", &receipt).unwrap_err();
        assert_eq!(error.0, UNAVAILABLE);
        let record: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(record["phase"], "intent");
        std::fs::remove_file(dir.path().join("mode")).unwrap();
        let mut again = bridge(&path, None);
        let error = registered(&mut again, "SwarmHub", "worker-w-2", &receipt).unwrap_err();
        assert!(error.0.contains("unconfirmed"));
        let registers = calls(dir.path()).iter().filter(|c| c.starts_with("[register]")).count();
        assert_eq!(registers, 1);
        assert!(again.agent_id().is_none());
    }

    #[test]
    fn a_restart_reuses_the_confirmed_registration_and_a_lost_response_is_reconciled() {
        let (dir, path) = launcher();
        let receipt = dir.path().join("hub-registration.json");
        let mut first = bridge(&path, None);
        let id = registered(&mut first, "SwarmHub", "worker-w-1", &receipt).unwrap();
        let mut second = bridge(&path, None);
        assert_eq!(registered(&mut second, "SwarmHub", "worker-w-9", &receipt).unwrap(), id);
        let registers = calls(dir.path()).iter().filter(|c| c.starts_with("[register]")).count();
        assert_eq!(registers, 1);
        // An intent whose registration did land is confirmed from the shared listing, without a second write.
        let mut record: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        record["phase"] = json!("intent");
        kordlet_proc::atomic_write(&receipt, record.to_string().as_bytes(), true).unwrap();
        std::fs::write(
            dir.path().join("agents.json"),
            json!([{"id": id, "thread": "worker-w-1", "project": "SwarmHub", "tool": "swarmhub"}]).to_string(),
        )
        .unwrap();
        let mut third = bridge(&path, None);
        assert_eq!(registered(&mut third, "SwarmHub", "x", &receipt).unwrap(), id);
        let registers = calls(dir.path()).iter().filter(|c| c.starts_with("[register]")).count();
        assert_eq!(registers, 1);
    }

    #[test]
    fn a_confirmed_registration_is_reused_without_reading_the_whole_roster() {
        let (dir, path) = launcher();
        let receipt = dir.path().join("hub-registration.json");
        let mut first = bridge(&path, None);
        let id = registered(&mut first, "SwarmHub", "worker-w-1", &receipt).unwrap();
        // The roster is now more than one answer may carry: listing it fails.
        std::fs::write(dir.path().join("mode"), "big").unwrap();
        let before = calls(dir.path()).len();
        let mut again = bridge(&path, None);
        assert_eq!(registered(&mut again, "SwarmHub", "worker-w-2", &receipt).unwrap(), id);
        let made: Vec<String> = calls(dir.path()).split_off(before);
        assert_eq!(made, ["[protocol]"], "no listing and no second registration");
        // An unconfirmed intent still has to be reconciled from the listing, which fails closed.
        let mut record: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        record["phase"] = json!("intent");
        kordlet_proc::atomic_write(&receipt, record.to_string().as_bytes(), true).unwrap();
        assert!(registered(&mut bridge(&path, None), "SwarmHub", "x", &receipt).is_err());
    }

    #[test]
    fn handoffs_that_look_like_credentials_are_refused_before_the_launcher_runs() {
        let (dir, path) = launcher();
        let hub = bridge(&path, Some("agent-1"));
        for text in [
            "deploy password = hunter2",
            "Authorization: Bearer abc.def",
            "-----BEGIN RSA PRIVATE KEY-----",
            "api_key:xyz",
        ] {
            assert!(hub.publish("handoff", text).is_err(), "{text}");
        }
        assert!(calls(dir.path()).is_empty());
        assert_eq!(hub.publish("handoff", "Tests pass on main.").unwrap()["id"], "m1");
        assert!(hub.publish("handoff", &"x".repeat(4001)).is_err());
    }

    #[test]
    fn an_unavailable_hub_is_withheld_for_thirty_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-launcher.sh");
        let hub = json!({"launcher": missing.to_string_lossy(), "interpreter": "sh"});
        let mut link = HubLink::new(hub, dir.path(), "w");
        assert!(link.bridge(1_000_000, "a").is_none());
        assert_eq!(
            link.status()["reason"],
            "registration_or_transport_requires_reconciliation"
        );
        assert!(link.bridge(20_000_000, "b").is_none());
        assert!(HubLink::new(Value::Null, dir.path(), "w").bridge(0, "c").is_none());
        let (ok, changed) = link.heartbeat("offline", 40_000_000, "d");
        assert!(!ok && !changed);
    }

    // G5 (W:2395-2396): at startup the worker releases the hub locks it recorded and no job holds, before any job asks
    // for one; without a record it does not even register with the hub. A lock it never recorded is never touched.
    #[test]
    fn stale_locks_are_released_at_startup_and_nothing_else_is() {
        let (dir, path) = launcher();
        let state = tempfile::tempdir().unwrap();
        let hub = json!({"launcher": path.to_string_lossy(), "interpreter": "sh"});
        let locks = HubLocks::new(state.path());
        let mut link = HubLink::new(hub.clone(), state.path(), "w");
        assert!(link.release_stale(&locks, 1, "a").is_empty());
        assert!(calls(dir.path()).is_empty(), "no record: the hub is not asked");
        locks.record("project:demo", true).unwrap();
        let released = link.release_stale(&locks, 2, "b");
        assert_eq!(released, ["project:demo"]);
        let log = calls(dir.path());
        assert!(log.iter().any(|c| c.starts_with("[register]")), "{log:?}");
        assert!(
            log.iter()
                .any(|c| c.starts_with("[resource-release]") && c.contains("[project:demo]")),
            "{log:?}"
        );
        assert!(!log.iter().any(|c| c.contains("project:other")), "{log:?}");
        assert!(locks.recorded().is_empty(), "the record is forgotten");
    }
}
