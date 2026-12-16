//! Worker configuration: the worker's own TOML and a reader for v1's `worker.json`, with v1's admission checks
//! (`swarmhub/worker.py:387-502`).
//!
//! Both formats use v1's key names. Keys this crate does not interpret yet (project details, harness settings, the
//! hub, private history) are kept as JSON values for the packages that do.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::governor::Thresholds;

/// A configuration that cannot be used. The message names the key, never its value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

fn err<T>(msg: &str) -> Result<T, ConfigError> {
    Err(ConfigError(msg.to_string()))
}

fn default_capacity() -> Value {
    Value::from(1)
}
fn default_poll() -> f64 {
    3.0
}
fn default_free_gb() -> Value {
    Value::from(40)
}
fn default_true() -> Value {
    Value::Bool(true)
}

/// The worker configuration (v1 `worker.json` keys).
#[derive(Debug, Clone, Deserialize)]
pub struct WorkerConfig {
    pub id: String,
    pub machine: String,
    pub controller: String,
    pub token_file: PathBuf,
    pub state_dir: PathBuf,
    #[serde(default = "default_capacity")]
    pub capacity: Value,
    #[serde(default = "default_poll")]
    pub poll_s: f64,
    #[serde(default)]
    pub allow_insecure_http: bool,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "false_value")]
    pub evidence_answers: Value,
    /// The owner's local opt-in to model calls (`kordlet_types::model_call`): Kordlet's own model work run on this
    /// worker's harness login, in a fresh private directory with no repository. The controller sends one only to a
    /// worker its own allowlist names too. v1 ignores the key.
    #[serde(default = "false_value")]
    pub model_calls: Value,
    #[serde(default = "default_true")]
    pub interactive_lane: Value,
    #[serde(default)]
    pub worktree_dir: Option<Value>,
    #[serde(default = "default_free_gb")]
    pub min_free_disk_gb: Value,
    #[serde(default)]
    pub projects: BTreeMap<String, Value>,
    #[serde(default)]
    pub managed_projects: Value,
    #[serde(default)]
    pub harnesses: BTreeMap<String, Value>,
    #[serde(default)]
    pub hub: Value,
    #[serde(default)]
    pub private_history: Value,
    #[serde(default)]
    pub usage: Value,
    /// Hours a finished agent checkout is kept (`job_worktree_retention_hours`, 72 by default).
    #[serde(default = "default_retention")]
    pub job_worktree_retention_hours: Value,
    /// Hours a finished worktree of an owner checkout is kept (`app_worktree_retention_hours`, 72 by default).
    #[serde(default = "default_retention")]
    pub app_worktree_retention_hours: Value,
    /// The worker's own runtime preflight settings: a bool or an object (`enabled`, search paths, pins).
    #[serde(default)]
    pub runtime_preflight: Value,
    /// How the machine runs its sessions (RUN-MODE-01): `"bypass"` (every stage of every project unconfined, each
    /// CLI in its bypass permission mode, secrets still stripped) or `"system"` (each enrollment's `sandbox` and the
    /// permission profiles; the default). The owner can switch a machine from mission control; that override wins
    /// until it is cleared. Absent, `sandbox_default` decides.
    #[serde(default)]
    pub run_mode: Option<String>,
    /// The older name of `run_mode`, kept for existing configurations: `"bypass"` is `run_mode = "bypass"` (the whole
    /// machine), `"sandboxed"` is `run_mode = "system"`.
    #[serde(default)]
    pub sandbox_default: Option<String>,
    /// Self-update from the controller's release channel (`kordlet_worker::update`); off when absent.
    #[serde(default)]
    pub release: Option<ReleaseSettings>,
    /// Link v2 (`LinkV2`): when present the worker asks the controller for `/api/v2/workers/<id>/link` and, where it
    /// is served, takes offers and runs up to `slots` jobs at once; otherwise (and after a handback) the v1
    /// protocol with capacity 1. v1 ignores the key.
    #[serde(default)]
    pub link: Option<LinkSettings>,
    /// Candidate replays (P7-03): where their workspaces and the verifier lane live, and the owner's account of the
    /// enrollments on this host. Without it the worker runs no replay. v1 ignores the key.
    #[serde(default)]
    pub replay: Option<ReplaySettings>,
    /// When this machine's governor (flag `Slots`) stops starting new agent and command sessions: its load, memory
    /// pressure and free disk points ([`GovernorSettings`]). Absent, the defaults of [`Thresholds`]. v1 ignores the key.
    #[serde(default)]
    pub governor: Option<GovernorSettings>,
    /// WORKTREE-CLEANUP-01: removing what the runs this worker served left behind, once the controller says they can no
    /// longer continue, and keeping the cards' shared build directory under a budget ([`CleanupSettings`]). Absent, on
    /// with its defaults. v1 ignores the key.
    #[serde(default)]
    pub cleanup: Option<CleanupSettings>,
}

/// The worker's cleanup (`[cleanup]`, WORKTREE-CLEANUP-01). Each pass asks the controller about the runs the worker
/// keeps anything for; a run that ended loses its worktrees (their uncommitted work saved as a patch first), build
/// output, lock files and the attempt branches in the project's mirror the enrolled repository has. A run the
/// controller does not know goes after `orphan_ceiling_hours`. `[cleanup.card_target]` names the build directory the
/// cards' Test commands share, kept under `budget_gb`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupSettings {
    /// Off: no pass runs.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Each pass logs what it would remove and removes nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// Minutes between passes; the first runs a minute after the worker starts.
    #[serde(default = "default_sweep_minutes")]
    pub sweep_minutes: u64,
    /// Hours after its last use that what is left of a run the controller does not know goes.
    #[serde(default = "default_orphan_ceiling_hours")]
    pub orphan_ceiling_hours: u64,
    /// Days the saved uncommitted work of removed worktrees is kept; 0 keeps it until the owner removes it.
    #[serde(default = "default_saved_work_days")]
    pub saved_work_days: u64,
    #[serde(default)]
    pub card_target: Option<CardTargetSettings>,
}

/// The build directory the cards' Test commands share (`CARGO_TARGET_DIR`), and the lock file those commands hold
/// while they build (`lockf -k <lock> ...`). The worker trims it under that lock, never while a build holds it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CardTargetSettings {
    pub dir: PathBuf,
    /// Absent, `<dir>.lock`.
    #[serde(default)]
    pub lock: Option<PathBuf>,
    /// Past this many GB (10^9 bytes), incremental state and then the least recently written stale artifacts go.
    #[serde(default = "default_card_target_budget_gb")]
    pub budget_gb: u64,
    /// Nothing written in the last this many hours is removed; artifacts of crates whose checkout is gone, or of the
    /// workspace's own crates, go once older, whatever the budget.
    #[serde(default = "default_card_target_stale_hours")]
    pub stale_hours: u64,
}

fn default_sweep_minutes() -> u64 {
    20
}

fn default_orphan_ceiling_hours() -> u64 {
    336
}

fn default_saved_work_days() -> u64 {
    30
}

fn default_card_target_budget_gb() -> u64 {
    40
}

fn default_card_target_stale_hours() -> u64 {
    3
}

impl Default for CleanupSettings {
    fn default() -> Self {
        CleanupSettings {
            enabled: true,
            dry_run: false,
            sweep_minutes: default_sweep_minutes(),
            orphan_ceiling_hours: default_orphan_ceiling_hours(),
            saved_work_days: default_saved_work_days(),
            card_target: None,
        }
    }
}

impl CleanupSettings {
    /// Whether these settings can be used, or the first key that cannot. A message names the key, never its value.
    pub fn check(&self) -> Result<(), ConfigError> {
        if !(5..=1440).contains(&self.sweep_minutes) {
            return err("cleanup.sweep_minutes must be between 5 and 1440");
        }
        if !(24..=8760).contains(&self.orphan_ceiling_hours) {
            return err("cleanup.orphan_ceiling_hours must be between 24 and 8760");
        }
        if self.saved_work_days > 3650 {
            return err("cleanup.saved_work_days must be at most 3650");
        }
        if let Some(target) = &self.card_target {
            if !target.dir.is_absolute() || target.lock.as_ref().is_some_and(|l| !l.is_absolute()) {
                return err("cleanup.card_target.dir and cleanup.card_target.lock must be absolute");
            }
            if target.lock.as_ref().is_some_and(|l| within(l, &target.dir)) {
                return err("cleanup.card_target.lock must be outside cleanup.card_target.dir");
            }
            if !(1..=100_000).contains(&target.budget_gb) {
                return err("cleanup.card_target.budget_gb must be between 1 and 100000");
            }
            if !(1..=8760).contains(&target.stale_hours) {
                return err("cleanup.card_target.stale_hours must be between 1 and 8760");
            }
        }
        Ok(())
    }
}

impl CardTargetSettings {
    /// The lock file: as set, or `<dir>.lock` beside the directory.
    pub fn lock_path(&self) -> PathBuf {
        self.lock.clone().unwrap_or_else(|| {
            let mut name = self.dir.as_os_str().to_os_string();
            name.push(".lock");
            PathBuf::from(name)
        })
    }
}

/// A machine's governor points, each optional: a key left out keeps its default ([`Thresholds::default`]: load per
/// core closes at 2.0 and reopens below 1.5, memory pressure at 85 and 75, free disk at 2048 and 4096 MiB). A close
/// point set without its reopening point brings it along as the defaults are spaced: load reopens at three quarters of
/// its close point, memory 10 points below it and free disk at twice it, so `load_close = 4.0` alone reopens at 3.0.
///
/// `load_*` is the one-minute load average divided by the machine's cores. The memory gauge is the OS pressure level
/// read as 30 (normal), 80 (warning) or 95 (critical), so the memory points choose which level closes; the reopening
/// point must lie above 30, or a closed governor would never reopen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorSettings {
    #[serde(default)]
    pub load_close: Option<f64>,
    #[serde(default)]
    pub load_open: Option<f64>,
    #[serde(default)]
    pub memory_close_pct: Option<f64>,
    #[serde(default)]
    pub memory_open_pct: Option<f64>,
    #[serde(default)]
    pub disk_close_mib: Option<u64>,
    #[serde(default)]
    pub disk_open_mib: Option<u64>,
}

/// The highest load per core a close point may name.
pub const MAX_LOAD_PER_CORE: f64 = 100.0;

impl GovernorSettings {
    /// The points these settings give, or the first one that cannot be used. A message names the key, never its value.
    pub fn thresholds(&self) -> Result<Thresholds, ConfigError> {
        let d = Thresholds::default();
        let load_close = self.load_close.unwrap_or(d.load_close);
        let load_open = self.load_open.unwrap_or(if self.load_close.is_some() {
            load_close * 0.75
        } else {
            d.load_open
        });
        if !(load_close.is_finite() && 0.0 < load_close && load_close <= MAX_LOAD_PER_CORE) {
            return err("governor.load_close must be above 0 and at most 100");
        }
        if !(load_open.is_finite() && 0.0 < load_open && load_open < load_close) {
            return err("governor.load_open must be above 0 and below governor.load_close");
        }
        let memory_close = self.memory_close_pct.unwrap_or(d.memory_close_pct);
        let memory_open = self.memory_open_pct.unwrap_or(if self.memory_close_pct.is_some() {
            memory_close - 10.0
        } else {
            d.memory_open_pct
        });
        if !(memory_close.is_finite() && 0.0 < memory_close && memory_close <= 100.0) {
            return err("governor.memory_close_pct must be above 0 and at most 100");
        }
        // The gauge reads 30 at normal pressure: a reopening point at or below it would never reopen.
        if !(memory_open.is_finite() && 30.0 < memory_open && memory_open < memory_close) {
            return err(
                "governor.memory_open_pct must be above 30 (normal pressure) and below governor.memory_close_pct",
            );
        }
        let disk_close = self.disk_close_mib.unwrap_or(d.disk_close_mib);
        let disk_open = self.disk_open_mib.unwrap_or(if self.disk_close_mib.is_some() {
            disk_close.saturating_mul(2).max(1)
        } else {
            d.disk_open_mib
        });
        if disk_close > MAX_DISK_MIB {
            return err("governor.disk_close_mib must be at most 100000000");
        }
        if disk_open <= disk_close || disk_open > MAX_DISK_MIB.saturating_mul(2) {
            return err("governor.disk_open_mib must be above governor.disk_close_mib and at most 200000000");
        }
        Ok(Thresholds {
            memory_close_pct: memory_close,
            memory_open_pct: memory_open,
            load_close,
            load_open,
            disk_close_mib: disk_close,
            disk_open_mib: disk_open,
        })
    }
}

/// The largest free-disk close point, in MiB (about 95 TiB).
pub const MAX_DISK_MIB: u64 = 100_000_000;

/// Where a worker runs candidate replays, and what the owner states about this host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReplaySettings {
    /// Where each replay job's fresh directories are made: absolute, and outside the state directory, the worktree
    /// directory and every project root, since the session's profile denies those.
    pub work_root: PathBuf,
    /// The verifier lane's directory: absolute, outside the same places and apart from `work_root`.
    pub lane_dir: PathBuf,
    /// Every Kordlet enrollment on this host with the OS user (uid) it runs as, as the owner set the host up. The
    /// worker attests a dedicated user only when this names its own uid for itself and for nothing else.
    #[serde(default)]
    pub host_enrollments: Vec<HostEnrollment>,
}

/// One enrollment on a host and the uid it runs as.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HostEnrollment {
    pub worker: String,
    pub uid: u32,
}

impl ReplaySettings {
    /// Whether worker `id`, running as `uid`, runs as a dedicated OS user: never as root, never with an SSH agent
    /// (`ssh_agent`), and only when the owner's list of this host's enrollments names `uid` exactly once, for `id`.
    /// Anything unproven is `false`.
    pub fn dedicated_user(&self, id: &str, uid: u32, ssh_agent: bool) -> bool {
        if uid == 0 || ssh_agent {
            return false;
        }
        let mine: Vec<&HostEnrollment> = self.host_enrollments.iter().filter(|e| e.uid == uid).collect();
        mine.len() == 1 && mine[0].worker == id
    }
}

/// Whether `inner` is `outer` or below it, compared lexically on absolute paths.
fn within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}

/// How the worker uses link v2.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LinkSettings {
    /// The jobs run at once while the controller speaks link v2, 1 to 8 (1 by default); the capacity the worker
    /// registers with. `capacity` stays 1: it is the v1 protocol's, which a fallback returns to.
    #[serde(default = "one")]
    pub slots: u32,
    /// Read the down link as an event stream (the default); `false` long-polls only, for a proxy that buffers SSE.
    #[serde(default = "yes")]
    pub stream: bool,
}

fn one() -> u32 {
    1
}

fn yes() -> bool {
    true
}

/// Where and how the worker updates itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReleaseSettings {
    /// The release key pinned at enrollment (64 hex characters).
    pub public_key: String,
    /// `fleet` (the default) or `staging`.
    #[serde(default)]
    pub channel: Option<String>,
    /// The launcher's install directory (absolute).
    pub install: PathBuf,
    /// Minutes between checks while idle (30 by default).
    #[serde(default)]
    pub check_minutes: Option<u64>,
}

fn default_retention() -> Value {
    Value::from(72)
}

fn false_value() -> Value {
    Value::Bool(false)
}

/// v1 `config.identifier`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
pub fn identifier_ok(value: &str) -> bool {
    let b = value.as_bytes();
    !b.is_empty()
        && b.len() <= 96
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// The note of a worker whose state directory lies below a credential directory ([`WorkerConfig::warnings`]).
pub const STATE_BELOW_CREDENTIALS: &str = "the worker's state directory lies below a credential directory (such as \
     ~/.config/kordlet): a Claude Code session is kept from the worker's keys, tokens and other cards' worktrees there \
     by deny rules written per entry and by name, and by Kordlet's OS profile where it applies; move state_dir out of \
     the credential directory to have it denied whole";

impl WorkerConfig {
    /// Parses the worker's own TOML.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let cfg: WorkerConfig = toml::from_str(text).map_err(|_| ConfigError("Invalid worker configuration".into()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parses a v1 `worker.json`.
    pub fn from_v1_json(text: &str) -> Result<Self, ConfigError> {
        let cfg: WorkerConfig =
            serde_json::from_str(text).map_err(|_| ConfigError("Invalid worker configuration".into()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Reads a configuration file: `.json` is v1's format, anything else the worker's TOML.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text =
            std::fs::read_to_string(path).map_err(|_| ConfigError("Worker configuration is unreadable".into()))?;
        if path.extension().is_some_and(|e| e == "json") {
            Self::from_v1_json(&text)
        } else {
            Self::from_toml(&text)
        }
    }

    /// The governor's points for this machine: its `[governor]` table over the defaults. A loaded configuration has
    /// passed [`WorkerConfig::validate`]; a table that would not, held by one built by hand, gives the defaults.
    pub fn governor_thresholds(&self) -> Thresholds {
        self.governor.and_then(|g| g.thresholds().ok()).unwrap_or_default()
    }

    /// The cleanup's settings: the `[cleanup]` table, or the defaults (on, no shared build directory). A table that
    /// would not pass [`WorkerConfig::validate`], held by one built by hand, turns the cleanup off.
    pub fn cleanup_settings(&self) -> CleanupSettings {
        match &self.cleanup {
            None => CleanupSettings::default(),
            Some(c) if c.check().is_ok() => c.clone(),
            Some(c) => CleanupSettings {
                enabled: false,
                ..c.clone()
            },
        }
    }

    /// v1's admission checks.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !identifier_ok(&self.id) {
            return err("Invalid worker id");
        }
        if !identifier_ok(&self.machine) {
            return err("Invalid machine");
        }
        // Capacity must be 1 in v1-protocol mode; link v2 has its own slots.
        if self.capacity.as_f64() != Some(1.0) || self.capacity.is_boolean() {
            return err("This worker supports capacity 1; run separate worker processes for more capacity");
        }
        if let Some(link) = &self.link
            && !(1..=8).contains(&link.slots)
        {
            return err("link.slots must be between 1 and 8");
        }
        self.controller_url()?;
        if !self.evidence_answers.is_boolean() {
            return err("evidence_answers must be an explicit boolean");
        }
        if !self.model_calls.is_boolean() {
            return err("model_calls must be an explicit boolean");
        }
        if let Some(mode) = &self.sandbox_default
            && mode != "bypass"
            && mode != "sandboxed"
        {
            return err("sandbox_default must be \"bypass\" or \"sandboxed\"");
        }
        if let Some(mode) = &self.run_mode
            && mode != "bypass"
            && mode != "system"
        {
            return err("run_mode must be \"bypass\" or \"system\"");
        }
        if let (Some(mode), Some(old)) = (&self.run_mode, &self.sandbox_default)
            && (mode == "bypass") != (old == "bypass")
        {
            return err("run_mode and sandbox_default disagree; keep run_mode only");
        }
        if let Some(release) = &self.release {
            if kordlet_secrets::sign::PublicKey::from_hex(&release.public_key).is_none() {
                return err("release.public_key must be 64 hex characters");
            }
            if !matches!(release.channel.as_deref(), None | Some("fleet") | Some("staging")) {
                return err("release.channel must be \"fleet\" or \"staging\"");
            }
            if !release.install.is_absolute() {
                return err("release.install must be absolute");
            }
        }
        if let Some(dir) = &self.worktree_dir {
            match dir.as_str() {
                Some(s) if !s.is_empty() && !s.contains('\0') => {
                    if !Path::new(s).is_absolute() {
                        return err("Enrolled worktree directory must be absolute");
                    }
                }
                _ => return err("Invalid enrolled worktree directory"),
            }
        }
        match self.min_free_disk_gb.as_f64() {
            Some(gb) if !self.min_free_disk_gb.is_boolean() && (0.0..=100_000.0).contains(&gb) => {}
            _ => return err("min_free_disk_gb must be between 0 and 100000"),
        }
        if let Some(governor) = &self.governor {
            governor.thresholds()?;
        }
        if let Some(cleanup) = &self.cleanup {
            cleanup.check()?;
        }
        self.retention_hours("job_worktree_retention_hours")?;
        self.retention_hours("app_worktree_retention_hours")?;
        if let Some(replay) = &self.replay {
            let (work, lane) = (&replay.work_root, &replay.lane_dir);
            if !work.is_absolute() || !lane.is_absolute() {
                return err("replay.work_root and replay.lane_dir must be absolute");
            }
            if within(work, lane) || within(lane, work) {
                return err("replay.work_root and replay.lane_dir must be apart");
            }
            let mut denied: Vec<PathBuf> = vec![self.state_dir.clone()];
            if let Some(dir) = self.worktree_dir.as_ref().and_then(Value::as_str) {
                denied.push(PathBuf::from(dir));
            }
            denied.extend(
                self.projects
                    .values()
                    .filter_map(|p| p.get("root").and_then(Value::as_str))
                    .map(PathBuf::from),
            );
            if denied
                .iter()
                .any(|d| within(work, d) || within(lane, d) || within(d, work) || within(d, lane))
            {
                return err(
                    "replay.work_root and replay.lane_dir must be outside the state, worktree and project directories",
                );
            }
        }
        let managed = self.managed_projects == Value::Bool(true)
            || self.managed_projects.get("enabled") == Some(&Value::Bool(true));
        if self.projects.is_empty() && !self.evidence_answers() && !self.model_calls() && !managed {
            return err("Worker requires an enrolled project or explicit managed-project/evidence-answer opt-in");
        }
        for (name, project) in &self.projects {
            if !identifier_ok(name) {
                return err("Invalid project");
            }
            if !project.get("root").is_some_and(Value::is_string) {
                return err("Enrolled project requires root");
            }
            validate_project(project)?;
        }
        if !self
            .harnesses
            .keys()
            .all(|h| crate::execute::modes::HARNESSES.contains(&h.as_str()))
        {
            return err("Unsupported worker harness");
        }
        for warning in self.warnings() {
            tracing::warn!(target: "kordlet::config", "{warning}");
        }
        Ok(())
    }

    /// What the configuration does that the owner should know about but that is not refused (DENY-SCOPE-02), each as
    /// a note the route attestation carries too (`kordlet_exec::attest::RouteProbe::notes`). A note never names a path.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if kordlet_kit::hooks::is_credential_path(&self.state_dir.to_string_lossy()) {
            out.push(STATE_BELOW_CREDENTIALS.to_string());
        }
        out
    }

    /// A retention window in hours, between 0 and 8760 (v1 `_retention_seconds`).
    pub fn retention_hours(&self, key: &str) -> Result<f64, ConfigError> {
        let value = if key == "job_worktree_retention_hours" {
            &self.job_worktree_retention_hours
        } else {
            &self.app_worktree_retention_hours
        };
        match value.as_f64() {
            Some(h) if !value.is_boolean() && (0.0..=24.0 * 365.0).contains(&h) => Ok(h),
            _ => Err(ConfigError(format!("{key} must be between 0 and 8760"))),
        }
    }

    /// The controller base URL without a trailing slash: http or https, a host, no credentials, query, fragment or
    /// path; plain HTTP only to loopback unless `allow_insecure_http`.
    pub fn controller_url(&self) -> Result<String, ConfigError> {
        let base = self.controller.trim_end_matches('/');
        let (scheme, rest) = match base.split_once("://") {
            Some((s, r)) if s == "http" || s == "https" => (s, r),
            _ => return err("Invalid controller URL"),
        };
        if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
            return err("Invalid controller URL");
        }
        let host = if let Some(v6) = rest.strip_prefix('[') {
            match v6.split_once(']') {
                Some((h, _)) => h,
                None => return err("Invalid controller URL"),
            }
        } else {
            rest.rsplit_once(':').map_or(rest, |(h, _)| h)
        };
        if host.is_empty() {
            return err("Invalid controller URL");
        }
        if scheme == "http" && !matches!(host, "localhost" | "127.0.0.1" | "::1") && !self.allow_insecure_http {
            return err("Remote controller requires HTTPS or an SSH loopback tunnel");
        }
        Ok(base.to_string())
    }

    /// The idle poll interval, clamped to 1..60 s.
    pub fn poll(&self) -> std::time::Duration {
        let s = if self.poll_s.is_finite() { self.poll_s } else { 3.0 };
        std::time::Duration::from_secs_f64(s.clamp(1.0, 60.0))
    }

    pub fn evidence_answers(&self) -> bool {
        self.evidence_answers == Value::Bool(true)
    }

    /// The owner opted this worker in to model calls.
    pub fn model_calls(&self) -> bool {
        self.model_calls == Value::Bool(true)
    }

    /// The machine's configured run mode (RUN-MODE-01): `run_mode`, else the older `sandbox_default` (`"bypass"` is the
    /// whole machine in bypass mode), else `system`.
    pub fn run_mode(&self) -> &'static str {
        let bypass = match (&self.run_mode, &self.sandbox_default) {
            (Some(mode), _) => mode == "bypass",
            (None, Some(old)) => old == "bypass",
            (None, None) => false,
        };
        if bypass { "bypass" } else { "system" }
    }

    /// The interactive lane serves only context-only answers, so it needs evidence answers.
    pub fn interactive_lane(&self) -> bool {
        self.evidence_answers() && self.interactive_lane != Value::Bool(false)
    }

    /// Free bytes below which no job is claimed.
    pub fn min_free_bytes(&self) -> u64 {
        (self.min_free_disk_gb.as_f64().unwrap_or(40.0) * 1024f64.powi(3)) as u64
    }

    /// Whether a hub is configured.
    pub fn hub_configured(&self) -> bool {
        !self.hub.is_null() && self.hub != Value::Bool(false)
    }

    /// Prepares the private state directory: an existing directory open to others is refused, as v1 does; a new one
    /// is created private. Returns the resolved path.
    pub fn prepare_state_dir(&self) -> Result<PathBuf, ConfigError> {
        let dir = &self.state_dir;
        #[cfg(unix)]
        if let Ok(meta) = std::fs::metadata(dir) {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return err("Worker state directory must be private (chmod 700)");
            }
        }
        kordlet_proc::private_dir(dir).map_err(|_| ConfigError("Worker state directory is unavailable".into()))?;
        std::fs::canonicalize(dir).map_err(|_| ConfigError("Worker state directory is unavailable".into()))
    }
}

/// The checks of v1 on one enrolled project: bounded command lists, a bounded adapter registry of argv arrays that
/// never recurse, and reservation and release commands that come together.
fn validate_project(project: &Value) -> Result<(), ConfigError> {
    use crate::execute::command_stage::{StageError, commands};
    let bad = |e: StageError| ConfigError(e.message);
    for key in [
        "test_commands",
        "deploy_commands",
        "merge_commands",
        "evidence_commands",
        "observe_commands",
    ] {
        commands(project.get(key).unwrap_or(&Value::Array(Vec::new()))).map_err(bad)?;
    }
    // A workflow's capture profile: a command, an output directory inside the checkout and a known label.
    if project.get("capture").is_some_and(|c| !c.is_null()) {
        crate::execute::capture::CaptureSpec::from_job(&serde_json::json!({"head": "enrollment"}), project)
            .map_err(|e| ConfigError(format!("Invalid capture profile: {e}")))?;
        commands(&Value::Array(vec![project["capture"]["command"].clone()])).map_err(bad)?;
    }
    let empty = Value::Object(Default::default());
    let registry = match project.get("command_adapters").unwrap_or(&empty) {
        Value::Object(m) if m.len() <= 64 => m,
        _ => return err("Command adapters must be a bounded local registry"),
    };
    for (adapter, argv) in registry {
        if !identifier_ok(adapter) {
            return err("Invalid command adapter");
        }
        let list = commands(&Value::Array(vec![argv.clone()])).map_err(bad)?;
        if list[0][0].starts_with('@') && list[0][0] != "@python" {
            return err("Command adapters may not recurse or use unknown markers");
        }
    }
    let truthy = |key: &str| crate::execute::agent::truthy(project.get(key));
    for key in ["reservation_command", "release_command"] {
        if truthy(key) {
            commands(&Value::Array(vec![project[key].clone()])).map_err(bad)?;
        }
    }
    if truthy("reservation_command") != truthy("release_command") {
        return err("Reservation and release commands must be configured together");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> serde_json::Map<String, Value> {
        serde_json::json!({
            "id": "worker-1", "machine": "host-a", "controller": "https://ctl.example.com/",
            "token_file": "/tmp/token", "state_dir": "/tmp/state", "projects": {"demo": {"root": "/src/demo"}},
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn parse(m: serde_json::Map<String, Value>) -> Result<WorkerConfig, ConfigError> {
        WorkerConfig::from_v1_json(&Value::Object(m).to_string())
    }

    // WORKTREE-CLEANUP-01: the cleanup is on with its defaults when `[cleanup]` is absent; a table sets its keys, the
    // shared build directory's lock defaulting to `<dir>.lock`; a key out of range or unknown refuses the configuration.
    #[test]
    fn the_cleanup_table_is_on_by_default_and_checked() {
        let toml = |table: &str| {
            format!(
                "id = \"worker-1\"\nmachine = \"host-a\"\ncontroller = \"https://ctl.example.com/\"\n\
                 token_file = \"/tmp/token\"\nstate_dir = \"/tmp/state\"\nmanaged_projects = true\n{table}"
            )
        };
        let none = WorkerConfig::from_toml(&toml("")).unwrap();
        let settings = none.cleanup_settings();
        assert!(settings.enabled && !settings.dry_run);
        assert_eq!(
            (
                settings.sweep_minutes,
                settings.orphan_ceiling_hours,
                settings.saved_work_days
            ),
            (20, 336, 30)
        );
        assert!(settings.card_target.is_none());
        let set = WorkerConfig::from_toml(&toml(
            "[cleanup]\ndry_run = true\nsweep_minutes = 30\n[cleanup.card_target]\ndir = \"/cache/card-target\"\n",
        ))
        .unwrap();
        let settings = set.cleanup_settings();
        assert!(settings.enabled && settings.dry_run);
        assert_eq!(settings.sweep_minutes, 30);
        let target = settings.card_target.unwrap();
        assert_eq!((target.budget_gb, target.stale_hours), (40, 3));
        assert_eq!(target.lock_path(), PathBuf::from("/cache/card-target.lock"));
        let locked = WorkerConfig::from_toml(&toml(
            "[cleanup.card_target]\ndir = \"/cache/t\"\nlock = \"/locks/t.lock\"\nbudget_gb = 60\n",
        ))
        .unwrap();
        let target = locked.cleanup_settings().card_target.unwrap();
        assert_eq!(
            (target.lock_path(), target.budget_gb),
            (PathBuf::from("/locks/t.lock"), 60)
        );
        let off = WorkerConfig::from_toml(&toml("[cleanup]\nenabled = false\n")).unwrap();
        assert!(!off.cleanup_settings().enabled);
        for bad in [
            "[cleanup]\nsweep_minutes = 1\n",
            "[cleanup]\norphan_ceiling_hours = 1\n",
            "[cleanup]\nsaved_work_days = 99999\n",
            "[cleanup]\nunknown = 1\n",
            "[cleanup.card_target]\ndir = \"relative\"\n",
            "[cleanup.card_target]\ndir = \"/t\"\nlock = \"/t/inside.lock\"\n",
            "[cleanup.card_target]\ndir = \"/t\"\nbudget_gb = 0\n",
            "[cleanup.card_target]\ndir = \"/t\"\nstale_hours = 0\n",
        ] {
            assert!(WorkerConfig::from_toml(&toml(bad)).is_err(), "{bad}");
        }
    }

    // A `[governor]` table sets this machine's points; a close point alone brings its reopening point along as the
    // defaults are spaced, and a key left out keeps its default. No table keeps every default.
    #[test]
    fn the_governor_table_sets_the_machines_points() {
        let toml = |table: &str| {
            format!(
                "id = \"worker-1\"\nmachine = \"host-a\"\ncontroller = \"https://ctl.example.com/\"\n\
                 token_file = \"/tmp/token\"\nstate_dir = \"/tmp/state\"\nmanaged_projects = true\n{table}"
            )
        };
        let none = WorkerConfig::from_toml(&toml("")).unwrap();
        assert_eq!(none.governor_thresholds(), Thresholds::default());
        let raised = WorkerConfig::from_toml(&toml("[governor]\nload_close = 4.0\n")).unwrap();
        let t = raised.governor_thresholds();
        assert_eq!((t.load_close, t.load_open), (4.0, 3.0));
        assert_eq!((t.memory_close_pct, t.memory_open_pct), (85.0, 75.0));
        assert_eq!((t.disk_close_mib, t.disk_open_mib), (2_048, 4_096));
        let all = WorkerConfig::from_toml(&toml(
            "[governor]\nload_close = 6\nload_open = 5\nmemory_close_pct = 96\ndisk_close_mib = 1024\n",
        ))
        .unwrap()
        .governor_thresholds();
        assert_eq!((all.load_close, all.load_open), (6.0, 5.0));
        assert_eq!((all.memory_close_pct, all.memory_open_pct), (96.0, 86.0));
        assert_eq!((all.disk_close_mib, all.disk_open_mib), (1_024, 2_048));
        let mut m = base();
        m.insert(
            "governor".into(),
            serde_json::json!({"load_close": 3.0, "load_open": 2.5}),
        );
        assert_eq!(parse(m).unwrap().governor_thresholds().load_open, 2.5);
    }

    // Points that cannot work are refused when the worker loads, by key: a reopening point at or past its close point,
    // a close point out of range, a value that is not a number, a key the table does not know.
    #[test]
    fn governor_points_that_cannot_work_are_refused_by_key() {
        let refused = |governor: Value| {
            let mut m = base();
            m.insert("governor".into(), governor);
            parse(m).err().map(|e| e.0)
        };
        let says = |governor: Value, key: &str| {
            let message = refused(governor).expect("refused");
            assert!(message.contains(key), "{message} names {key}");
        };
        says(serde_json::json!({"load_open": 2.5}), "governor.load_open");
        says(
            serde_json::json!({"load_close": 3.0, "load_open": 3.0}),
            "governor.load_open",
        );
        says(serde_json::json!({"load_close": 0.0}), "governor.load_close");
        says(serde_json::json!({"load_close": 101.0}), "governor.load_close");
        says(
            serde_json::json!({"memory_close_pct": 120.0}),
            "governor.memory_close_pct",
        );
        says(
            serde_json::json!({"memory_close_pct": 70.0, "memory_open_pct": 75.0}),
            "governor.memory_open_pct",
        );
        says(serde_json::json!({"memory_close_pct": 8.0}), "governor.memory_open_pct");
        says(
            serde_json::json!({"memory_close_pct": 95.0, "memory_open_pct": 30.0}),
            "governor.memory_open_pct",
        );
        assert!(
            refused(serde_json::json!({"disk_close_mib": 0})).is_none(),
            "a zero disk point alone is allowed"
        );
        says(
            serde_json::json!({"disk_close_mib": 8192, "disk_open_mib": 4096}),
            "governor.disk_open_mib",
        );
        says(
            serde_json::json!({"disk_close_mib": 200_000_000u64}),
            "governor.disk_close_mib",
        );
        assert_eq!(
            refused(serde_json::json!({"load_close": "4"})),
            Some("Invalid worker configuration".into())
        );
        assert_eq!(
            refused(serde_json::json!({"load_cloze": 4.0})),
            Some("Invalid worker configuration".into())
        );
        let nan = "id = \"w\"\nmachine = \"m\"\ncontroller = \"https://c.example.com/\"\ntoken_file = \"/t\"\n\
                   state_dir = \"/s\"\nmanaged_projects = true\n[governor]\nload_close = nan\n";
        let message = WorkerConfig::from_toml(nan).expect_err("NaN is refused").0;
        assert!(message.contains("governor.load_close"), "{message}");
    }

    #[test]
    fn a_v1_json_and_the_toml_form_both_load() {
        let cfg = parse(base()).unwrap();
        assert_eq!(cfg.controller_url().unwrap(), "https://ctl.example.com");
        assert_eq!(cfg.poll().as_secs(), 3);
        let toml = "id = \"worker-1\"\nmachine = \"host-a\"\ncontroller = \"http://127.0.0.1:8080\"\n\
                    token_file = \"/t\"\nstate_dir = \"/s\"\nevidence_answers = true\npoll_s = 0.2\n";
        let cfg = WorkerConfig::from_toml(toml).unwrap();
        assert!(cfg.interactive_lane());
        assert_eq!(cfg.poll().as_secs(), 1);
    }

    #[test]
    fn retention_windows_and_enrolled_commands_are_bounded_as_in_v1() {
        for bad in [
            serde_json::json!(-1),
            serde_json::json!(9000),
            serde_json::json!(true),
            serde_json::json!("72"),
        ] {
            let mut m = base();
            m.insert("job_worktree_retention_hours".into(), bad);
            assert!(parse(m).unwrap_err().0.contains("must be between 0 and 8760"));
        }
        let mut m = base();
        m.insert("job_worktree_retention_hours".into(), serde_json::json!(0));
        assert_eq!(
            parse(m).unwrap().retention_hours("job_worktree_retention_hours"),
            Ok(0.0)
        );
        let project = |extra: Value| {
            let mut m = base();
            m.insert(
                "projects".into(),
                serde_json::json!({"demo": {"root": "/src/demo", "command_adapters": extra}}),
            );
            parse(m)
        };
        assert!(
            project(serde_json::json!({"check": ["@adapter:check"]}))
                .unwrap_err()
                .0
                .contains("may not recurse")
        );
        assert!(project(serde_json::json!({"check": "python3 check.py && echo done"})).is_err());
        assert!(project(serde_json::json!({"check": ["python3", "check.py"]})).is_ok());
        let mut m = base();
        m.insert(
            "projects".into(),
            serde_json::json!({"demo": {"root": "/src/demo", "reservation_command": ["reserve"]}}),
        );
        assert!(parse(m).unwrap_err().0.contains("together"));
    }

    #[test]
    fn a_worker_may_enroll_every_known_harness_paseo_included() {
        for harness in crate::execute::modes::HARNESSES {
            let mut m = base();
            m.insert("harnesses".into(), serde_json::json!({harness: {}}));
            assert!(parse(m).is_ok(), "{harness}");
        }
        assert!(crate::execute::modes::HARNESSES.contains(&"paseo"));
    }

    #[test]
    fn admission_refuses_what_v1_refuses() {
        let cases: [(&str, Value, &str); 7] = [
            ("capacity", Value::from(2), "capacity 1"),
            ("link", serde_json::json!({"slots": 9}), "link.slots"),
            ("controller", Value::from("http://ctl.example.com"), "requires HTTPS"),
            (
                "controller",
                Value::from("https://u:p@ctl.example.com"),
                "Invalid controller URL",
            ),
            ("id", Value::from("-x"), "Invalid worker id"),
            ("evidence_answers", Value::from("yes"), "explicit boolean"),
            (
                "harnesses",
                serde_json::json!({"other": {}}),
                "Unsupported worker harness",
            ),
        ];
        for (key, value, expect) in cases {
            let mut m = base();
            m.insert(key.into(), value);
            let e = parse(m).unwrap_err();
            assert!(e.0.contains(expect), "{key}: {e}");
        }
        let mut m = base();
        m.remove("projects");
        assert!(parse(m).unwrap_err().0.contains("requires an enrolled project"));
        let mut m = base();
        m.insert("controller".into(), Value::from("http://ctl.example.com"));
        m.insert("allow_insecure_http".into(), Value::Bool(true));
        assert!(parse(m).is_ok());
        // Link v2 slots sit beside the v1 capacity, which stays 1.
        let mut m = base();
        m.insert("link".into(), serde_json::json!({"slots": 3}));
        let link = parse(m).unwrap().link.unwrap();
        assert_eq!((link.slots, link.stream), (3, true));
    }

    #[test]
    fn release_settings_need_a_key_a_known_channel_and_an_absolute_install() {
        let with = |release: Value| {
            let mut m = base();
            m.insert("release".into(), release);
            parse(m)
        };
        let key = kordlet_secrets::sign::Signer::from_seed(&[1; 32]).public_key().to_hex();
        assert!(with(serde_json::json!({"public_key": key, "install": "/opt/kordlet"})).is_ok());
        assert!(with(serde_json::json!({"public_key": "short", "install": "/opt/kordlet"})).is_err());
        assert!(with(serde_json::json!({"public_key": key, "install": "relative"})).is_err());
        assert!(with(serde_json::json!({"public_key": key, "install": "/opt/kordlet", "channel": "nightly"})).is_err());
        assert_eq!(parse(base()).unwrap().release, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_state_directory_open_to_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let mut m = base();
        m.insert("state_dir".into(), Value::from(state.to_str().unwrap()));
        let cfg = parse(m).unwrap();
        cfg.prepare_state_dir().unwrap();
        assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(cfg.prepare_state_dir().unwrap_err().0.contains("must be private"));
    }

    #[test]
    fn sandbox_default_is_bypass_or_sandboxed() {
        assert_eq!(parse(base()).unwrap().sandbox_default, None);
        for (value, ok) in [("bypass", true), ("sandboxed", true), ("off", false)] {
            let mut m = base();
            m.insert("sandbox_default".into(), Value::from(value));
            assert_eq!(parse(m).is_ok(), ok, "{value}");
        }
    }

    // RUN-MODE-01: `run_mode` names the machine's mode; the live configurations' `sandbox_default = "bypass"` still
    // means the whole machine in bypass mode, and the two may not disagree.
    #[test]
    fn the_run_mode_is_bypass_or_system_and_sandbox_default_keeps_its_meaning() {
        assert_eq!(parse(base()).unwrap().run_mode(), "system");
        let with = |pairs: &[(&str, &str)]| {
            let mut m = base();
            for (k, v) in pairs {
                m.insert((*k).into(), Value::from(*v));
            }
            parse(m)
        };
        assert_eq!(with(&[("sandbox_default", "bypass")]).unwrap().run_mode(), "bypass");
        assert_eq!(with(&[("sandbox_default", "sandboxed")]).unwrap().run_mode(), "system");
        assert_eq!(with(&[("run_mode", "bypass")]).unwrap().run_mode(), "bypass");
        assert_eq!(with(&[("run_mode", "system")]).unwrap().run_mode(), "system");
        assert_eq!(
            with(&[("run_mode", "bypass"), ("sandbox_default", "bypass")])
                .unwrap()
                .run_mode(),
            "bypass"
        );
        assert!(with(&[("run_mode", "sandboxed")]).is_err());
        let disagree = with(&[("run_mode", "system"), ("sandbox_default", "bypass")]).unwrap_err();
        assert!(disagree.0.contains("disagree"), "{}", disagree.0);
    }

    // DENY-SCOPE-02: a state directory below a credential directory is not refused, but noted (logged when the
    // configuration is checked, and carried by the route attestation), without naming the path.
    #[test]
    fn a_state_directory_below_a_credential_directory_is_noted() {
        assert!(parse(base()).unwrap().warnings().is_empty());
        let mut m = base();
        m.insert("state_dir".into(), Value::from("~/.config/kordlet/worker-state"));
        assert_eq!(parse(m).unwrap().warnings(), vec![STATE_BELOW_CREDENTIALS.to_string()]);
        assert!(
            !STATE_BELOW_CREDENTIALS.contains("worker-state"),
            "a note names no path"
        );
    }

    // Replays run in directories outside everything their sessions' profile denies; a dedicated user is attested only
    // when the owner's account of the host names this worker's uid once, for this worker, and never for root or with
    // an SSH agent.
    #[test]
    fn replay_settings_are_checked_and_a_dedicated_user_is_proven_or_false() {
        let with = |replay: Value| {
            let mut m = base();
            m.insert("replay".into(), replay);
            parse(m)
        };
        let good = with(
            serde_json::json!({"work_root": "/var/replay/work", "lane_dir": "/var/replay/lane",
            "host_enrollments": [{"worker": "worker-1", "uid": 501}, {"worker": "worker-2", "uid": 502}]}),
        )
        .unwrap();
        for (work, lane) in [
            ("relative", "/var/replay/lane"),
            ("/var/replay", "/var/replay/lane"),
            ("/tmp/state/replay", "/var/replay/lane"),
            ("/src/demo/replay", "/var/replay/lane"),
            ("/var/replay/work", "/src"),
        ] {
            assert!(
                with(serde_json::json!({"work_root": work, "lane_dir": lane})).is_err(),
                "{work} {lane}"
            );
        }
        let replay = good.replay.unwrap();
        assert!(replay.dedicated_user("worker-1", 501, false));
        assert!(!replay.dedicated_user("worker-1", 501, true), "an SSH agent");
        assert!(!replay.dedicated_user("worker-1", 0, false), "root");
        assert!(
            !replay.dedicated_user("worker-1", 502, false),
            "another enrollment's user"
        );
        assert!(
            !replay.dedicated_user("worker-1", 503, false),
            "not in the owner's account"
        );
        let shared = ReplaySettings {
            host_enrollments: vec![
                HostEnrollment {
                    worker: "worker-1".into(),
                    uid: 501,
                },
                HostEnrollment {
                    worker: "worker-3".into(),
                    uid: 501,
                },
            ],
            ..replay
        };
        assert!(
            !shared.dedicated_user("worker-1", 501, false),
            "shared with another enrollment"
        );
    }
}
