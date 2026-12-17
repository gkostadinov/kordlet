//! Frame types of the v2 worker link (the behaviour lives in the worker link package, behind the flag `LinkV2`).
//!
//! Down the link (controller to worker, over SSE or long-poll): [`Offer`], [`Steer`], [`Cancel`], [`PermitFrame`],
//! [`KeyLease`], [`Probe`] and `UseV1`. Up the link (worker to controller, over POST): [`Accept`], [`Beat`], [`Frame`]
//! (journaled, spooled on the worker's disk until acknowledged), [`Delta`] (ephemeral, never written to SQLite)
//! and [`Report`]. Every frame is tagged on the wire by `"type"` in lower snake case.
//!
//! Lease values in parity: 90 s leases, a beat every 5 s, freshness 45 s. Every deadline on the worker is measured
//! on a clock that keeps counting while the machine sleeps.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The lease length of parity mode, in seconds.
pub const LEASE_S: u64 = 90;
/// How often a worker beats, in seconds.
pub const BEAT_S: u64 = 5;
/// How long a worker's last contact stays fresh, in seconds.
pub const FRESHNESS_S: u64 = 45;

/// One attempt of one step: what most frames are about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttemptRef {
    pub step_id: String,
    pub attempt: i64,
}

/// Work offered to a worker. Withdrawn if not accepted before `expires_at_us`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub offer_id: String,
    pub attempt: AttemptRef,
    /// The job as the worker runs it.
    pub job: Value,
    pub lease_s: u64,
    /// Seconds a workspace-confined phase may keep working without a beat (`partition_grace`); `None` without
    /// the flag.
    #[serde(default)]
    pub partition_grace_s: Option<u64>,
    pub expires_at_us: i64,
}

/// The worker takes an offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Accept {
    pub offer_id: String,
    pub attempt: AttemptRef,
    pub boot_id: String,
}

/// The worker's heartbeat: renews every lease it holds. A regressed `sequence` or `boot_id` is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    pub worker_id: String,
    pub boot_id: String,
    pub sequence: u64,
    /// The attempts the worker holds and renews with this beat.
    pub attempts: Vec<AttemptRef>,
    /// Continuous (sleep-counting) microseconds on the worker when the beat was sent.
    pub continuous_us: u64,
    /// Awake-only microseconds on the worker when the beat was sent; the gap to `continuous_us` grows by time
    /// asleep.
    pub awake_us: u64,
    /// Free-form telemetry snapshot (load, disk, slots).
    #[serde(default)]
    pub telemetry: Map<String, Value>,
}

/// A steer message for a running session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Steer {
    pub attempt: AttemptRef,
    pub steer_id: String,
    /// `queue` (after the current turn) or `interrupt`.
    pub mode: String,
    pub text: String,
}

/// Stop an attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cancel {
    pub attempt: AttemptRef,
    pub reason: String,
    /// The fence the attempt is cancelled under; a worker that learns of a higher fence kills the older tree.
    pub fence: i64,
}

/// A signed, single-use permit for one effect. The permit body is opaque here; the custody process checks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermitFrame {
    pub attempt: AttemptRef,
    pub effect_id: String,
    /// SHA-256 of the canonical effect payload, lower-case hex; the permit is bound to it.
    pub payload_sha256: String,
    pub permit: Value,
}

/// A short lease on a sealed key for one attempt. The key never travels in clear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyLease {
    pub attempt: AttemptRef,
    pub slot: String,
    pub sealed: String,
    pub expires_at_us: i64,
}

/// A journaled frame from the worker (attempt started, checkpoint, tool summary, receipts). Idempotent on
/// (worker, boot, sequence, payload hash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub boot_id: String,
    pub sequence: u64,
    pub attempt: AttemptRef,
    pub kind: String,
    pub payload: Value,
    /// SHA-256 of the canonical payload, lower-case hex.
    pub payload_sha256: String,
}

/// An ephemeral frame (token delta, progress tick, gauge). Dropped under backpressure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delta {
    pub attempt: AttemptRef,
    pub stream: String,
    pub payload: Value,
}

/// The result of an attempt, sent after its receipts were acknowledged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub attempt: AttemptRef,
    pub boot_id: String,
    pub result: Value,
    /// SHA-256 of the canonical result, lower-case hex.
    pub result_sha256: String,
}

/// A read-only observation the controller asks a worker to make for it (a ref, a PR, a health URL).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub probe_id: String,
    /// What to observe; its typed form lives with the effect family.
    pub expect: Value,
}

/// A frame from the controller to a worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Down {
    Offer(Offer),
    Steer(Steer),
    Cancel(Cancel),
    Permit(PermitFrame),
    KeyLease(KeyLease),
    Probe(Probe),
    /// The controller asks the worker to fall back to the v1 protocol with capacity 1.
    UseV1 {
        #[serde(default)]
        reason: Option<String>,
    },
}

/// A frame from a worker to the controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Up {
    Accept(Accept),
    Beat(Beat),
    Frame(Frame),
    Delta(Delta),
    Report(Report),
}

/// The most files a replay's oracle carries.
pub const ORACLE_MAX_FILES: usize = 256;
/// The most bytes of file content a replay's oracle carries, all files together.
pub const ORACLE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The most checks a replay's oracle runs.
pub const ORACLE_MAX_CHECKS: usize = 64;
/// The most arguments of one check.
pub const ORACLE_MAX_ARGS: usize = 64;
/// The longest path, check name or argument of an oracle, in bytes.
pub const ORACLE_MAX_TEXT: usize = 4096;

/// The hidden oracle of a candidate replay as it travels (P7-03, P7-04): the eval role hands it to the controller
/// with the replay (`queue-replay`), the controller holds it apart from the step a worker claims, and gives it to the
/// worker that holds the attempt once that worker reported that the replicate's session ended and its workspace was
/// destroyed. The verifier lane then writes `files` into a fresh checkout and runs `checks` there.
///
/// On the wire: `{"files": [{"path", "hex"}], "checks": [{"name", "argv"}]}`, the file content as lower-case hex so
/// any byte survives. A path is relative, of normal components only; at least one check; names unique; every bound
/// above holds. Anything else is refused, never trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOracle {
    pub files: Vec<(String, Vec<u8>)>,
    /// Each check's name and argv.
    pub checks: Vec<(String, Vec<String>)>,
}

fn oracle_text(v: Option<&Value>, what: &str) -> Result<String, String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= ORACLE_MAX_TEXT && !s.contains('\0'))
        .map(str::to_string)
        .ok_or_else(|| format!("the oracle's {what} is missing or not text"))
}

/// Whether `path` is relative, of normal components only (no `..`, no `.`, no root, no empty part, no backslash).
pub fn oracle_path_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && path.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

impl ReplayOracle {
    /// Reads an oracle off the wire, refusing anything out of shape or bounds.
    pub fn from_json(v: &Value) -> Result<ReplayOracle, String> {
        let o = v.as_object().ok_or("the oracle is not an object")?;
        if o.keys().any(|k| k != "files" && k != "checks") {
            return Err("the oracle takes files and checks only".into());
        }
        let files = o
            .get("files")
            .and_then(Value::as_array)
            .ok_or("the oracle's files are not a list")?;
        if files.len() > ORACLE_MAX_FILES {
            return Err(format!("the oracle carries more than {ORACLE_MAX_FILES} files"));
        }
        let mut total = 0usize;
        let mut out_files = Vec::with_capacity(files.len());
        let mut paths = std::collections::BTreeSet::new();
        for f in files {
            let path = oracle_text(f.get("path"), "file path")?;
            if !oracle_path_ok(&path) || !paths.insert(path.clone()) {
                return Err("an oracle file path leaves the checkout or is named twice".into());
            }
            let hex_text = f
                .get("hex")
                .and_then(Value::as_str)
                .ok_or("an oracle file has no hex content")?;
            if hex_text.len() / 2 > ORACLE_MAX_BYTES {
                return Err(format!("the oracle's files are larger than {ORACLE_MAX_BYTES} bytes"));
            }
            let bytes = hex::decode(hex_text).map_err(|_| "an oracle file's content is not hex".to_string())?;
            total += bytes.len();
            if total > ORACLE_MAX_BYTES {
                return Err(format!("the oracle's files are larger than {ORACLE_MAX_BYTES} bytes"));
            }
            out_files.push((path, bytes));
        }
        let checks = o
            .get("checks")
            .and_then(Value::as_array)
            .ok_or("the oracle's checks are not a list")?;
        if checks.is_empty() || checks.len() > ORACLE_MAX_CHECKS {
            return Err(format!("the oracle runs 1 to {ORACLE_MAX_CHECKS} checks"));
        }
        let mut names = std::collections::BTreeSet::new();
        let mut out_checks = Vec::with_capacity(checks.len());
        for c in checks {
            let name = oracle_text(c.get("name"), "check name")?;
            if name.chars().any(char::is_control) || !names.insert(name.clone()) {
                return Err("two oracle checks share a name, or a name is not plain text".into());
            }
            let argv = c
                .get("argv")
                .and_then(Value::as_array)
                .ok_or("an oracle check has no argv")?;
            if argv.is_empty() || argv.len() > ORACLE_MAX_ARGS {
                return Err(format!("an oracle check has 1 to {ORACLE_MAX_ARGS} arguments"));
            }
            let argv = argv
                .iter()
                .map(|a| oracle_text(Some(a), "check argument"))
                .collect::<Result<Vec<_>, _>>()?;
            out_checks.push((name, argv));
        }
        Ok(ReplayOracle {
            files: out_files,
            checks: out_checks,
        })
    }

    /// The oracle on the wire.
    pub fn to_json(&self) -> Value {
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|(path, bytes)| serde_json::json!({"path": path, "hex": hex::encode(bytes)}))
            .collect();
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|(name, argv)| serde_json::json!({"name": name, "argv": argv}))
            .collect();
        serde_json::json!({"files": files, "checks": checks})
    }

    /// The bytes the oracle holds: file content, paths, names and arguments.
    pub fn size(&self) -> usize {
        self.files.iter().map(|(p, b)| p.len() + b.len()).sum::<usize>()
            + self
                .checks
                .iter()
                .map(|(n, a)| n.len() + a.iter().map(String::len).sum::<usize>())
                .sum::<usize>()
    }
}

/// COMPUTER-USE-01: how far an agent on a machine can use the computer, as a passed check found it. Ordered: `None` <
/// `Browser` < `Desktop`. On the wire in lower snake case (`"desktop"`, `"browser"`, `"none"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUseLevel {
    /// No check passed, or the report is missing, malformed or stale.
    None,
    /// The agent can drive a browser page (Claude in Chrome, Codex's `browser_use`).
    Browser,
    /// The agent can see and drive the desktop (Codex's `computer_use` with its plugin).
    Desktop,
}

impl ComputerUseLevel {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ComputerUseLevel::None => "none",
            ComputerUseLevel::Browser => "browser",
            ComputerUseLevel::Desktop => "desktop",
        }
    }

    /// The level of a wire name; anything else is `None` (an unknown level reads as none).
    pub fn parse(name: &str) -> Option<ComputerUseLevel> {
        match name {
            "none" => Some(ComputerUseLevel::None),
            "browser" => Some(ComputerUseLevel::Browser),
            "desktop" => Some(ComputerUseLevel::Desktop),
            _ => None,
        }
    }
}

/// COMPUTER-USE-01: the key of the per-harness computer-use report in a worker's registration body and in its link
/// beats' telemetry: `{"<harness>": {"level", "verified_at", "checked_at", "reason"}}`, times in Unix seconds.
pub const COMPUTER_USE_KEY: &str = "computer_use";
/// COMPUTER-USE-01: the key of the owner's last "Check again" request the worker has handled (its revision), in beat
/// telemetry; and the key of a pending request's revision in the beat answer.
pub const COMPUTER_USE_CHECK_KEY: &str = "computer_use_check";
/// COMPUTER-USE-01: the staleness limit of a computer-use report, in seconds, shared by the worker and the controller.
/// The worker re-runs its token-free checks at most once a day (and on start, on a CLI or configuration change and on
/// the owner's request). Those checks cannot renew screenshot verification: the controller reads a live result
/// older than a day and a half as none until another owner-requested live check passes.
pub const COMPUTER_USE_STALE_S: i64 = 36 * 3600;
/// COMPUTER-USE-01: how often the worker re-runs its token-free checks when nothing asked for them sooner.
pub const COMPUTER_USE_RECHECK_S: i64 = 24 * 3600;
/// COMPUTER-USE-01: the most characters of one reason a report carries.
pub const COMPUTER_USE_REASON_CHARS: usize = 160;
/// COMPUTER-USE-01: the most harnesses one report names; the rest are dropped.
pub const COMPUTER_USE_MAX_HARNESSES: usize = 8;
/// COMPUTER-USE-01: the most bytes the report takes in a beat's telemetry.
pub const COMPUTER_USE_BUDGET: usize = 1024;
/// COMPUTER-USE-01: how long the owner's "Check again" stays pending at the controller, in seconds: a worker that was
/// away longer does not run an old request's live check when it comes back.
pub const COMPUTER_USE_REQUEST_FRESH_S: i64 = 15 * 60;

// --- RESTART-STEP-01: the owner restarts a running agent step on the current settings -------------------------------

/// RESTART-STEP-01: the capability a worker registers when it can stop a running agent step for the owner's restart
/// and keep its work: it stops the session, commits an implementation's unfinished work as a checkpoint and answers
/// [`RESTART_ERROR`] with it. The controller restarts a step only on a worker that registered it; an older worker would
/// read the request as nothing, or a cancel that loses the work.
pub const RESTART_CAPABILITY: &str = "restart-keep-work-v1";
/// RESTART-STEP-01: the field that asks a worker to stop an attempt for a restart: `true` in a heartbeat or transcript
/// answer for a running step the owner restarted, and in a `cancel` frame down the link.
pub const RESTART_KEY: &str = "restart";
/// RESTART-STEP-01: the error of an attempt its worker stopped for the owner's restart with its work kept (an
/// implementation's unfinished work committed and uploaded as the result's `data.git` checkpoint).
pub const RESTART_ERROR: &str = "restart_requested";
/// RESTART-STEP-01: the stages the owner may restart: the agent steps, which publish nothing.
pub const RESTARTABLE_STAGES: [&str; 3] = ["plan", "implement", "review"];

// --- COMPUTER-USE-REQUEST-01: what a card asks for -------------------------------------------------------------------

/// COMPUTER-USE-REQUEST-01: the key of a computer-use request (`{"level", "apps", "sites"}`): on a card the one in
/// force (the owner's own, or one the owner approved), on a run its copy, and on every step a run queues but a merge
/// or a deploy. A step that carries none but the older `computer_use: true` reads as a desktop request with no apps
/// and no sites ([`ComputerUseRequest::of_step`]).
pub const COMPUTER_USE_REQUEST_KEY: &str = "computer_use_request";
/// COMPUTER-USE-REQUEST-01: the key of a card's request that waits for the owner's approval (set by a brain, an MCP
/// participant or a hub principal): `{"level", "apps", "sites", "requested_by", "requested_at", "approval_id"}`.
pub const COMPUTER_USE_PENDING_KEY: &str = "computer_use_pending";
/// COMPUTER-USE-REQUEST-01: the key, in a worker's registration body, its beats' telemetry and its document, of the
/// agents whose computer-use requests it settles before a session starts: `{"<harness>": {"apps": bool, "sites":
/// bool}}`, `apps`/`sites` saying whether it can approve a listed app or site ahead of time in the session's private
/// CLI home. A worker without the key (an older one) never receives a step that asks for computer use.
pub const COMPUTER_USE_SETTLE_KEY: &str = "computer_use_settle";
/// The most apps one request lists.
pub const MAX_REQUEST_APPS: usize = 12;
/// The most sites one request lists.
pub const MAX_REQUEST_SITES: usize = 12;
/// The most characters of one app entry (a macOS app name or bundle id).
pub const MAX_APP_CHARS: usize = 128;
/// The most characters of one site entry.
pub const MAX_SITE_CHARS: usize = 253;
/// The most apps one machine's allow-list holds.
pub const MAX_ALLOWED_APPS: usize = 64;

/// COMPUTER-USE-REQUEST-01: what a card asks for: a level, the macOS apps (desktop only) and the sites (origins or host
/// patterns, browser and desktop) its sessions may use. Built only by [`ComputerUseRequest::parse`], which validates
/// and normalizes it, or as [`ComputerUseRequest::legacy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerUseRequest {
    pub level: ComputerUseLevel,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub sites: Vec<String>,
}

impl Default for ComputerUseRequest {
    fn default() -> Self {
        ComputerUseRequest::none()
    }
}

impl ComputerUseRequest {
    /// No computer use.
    pub fn none() -> ComputerUseRequest {
        ComputerUseRequest {
            level: ComputerUseLevel::None,
            apps: Vec::new(),
            sites: Vec::new(),
        }
    }

    /// What an older step's `computer_use: true` asks for: desktop, no apps, no sites.
    pub fn legacy() -> ComputerUseRequest {
        ComputerUseRequest {
            level: ComputerUseLevel::Desktop,
            apps: Vec::new(),
            sites: Vec::new(),
        }
    }

    /// Whether it asks for nothing.
    pub fn is_none(&self) -> bool {
        self.level == ComputerUseLevel::None
    }

    /// Validates and normalizes a request object `{"level", "apps"?, "sites"?}`; the error is the sentence the owner
    /// reads. `level` is `none`, `browser` or `desktop`; at most [`MAX_REQUEST_APPS`] apps of 1 to [`MAX_APP_CHARS`]
    /// characters, only with `desktop`; at most [`MAX_REQUEST_SITES`] sites ([`normalize_site`]), not with `none`.
    /// Entries are trimmed and duplicates dropped (apps compared without case, sites after normalizing).
    pub fn parse(value: &Value) -> Result<ComputerUseRequest, String> {
        let Some(map) = value.as_object() else {
            return Err("A computer-use request is an object with level, apps and sites".into());
        };
        if let Some(key) = map.keys().find(|k| !matches!(k.as_str(), "level" | "apps" | "sites")) {
            return Err(format!("A computer-use request has no field {key}"));
        }
        let level = match map.get("level") {
            None | Some(Value::Null) => ComputerUseLevel::None,
            Some(Value::String(name)) => ComputerUseLevel::parse(name)
                .ok_or_else(|| "The computer-use level is none, browser or desktop".to_string())?,
            Some(_) => return Err("The computer-use level is none, browser or desktop".into()),
        };
        let list = |key: &str| -> Result<Vec<String>, String> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(|s| s.trim().to_string())
                            .ok_or_else(|| format!("Each of {key} is text"))
                    })
                    .collect(),
                Some(_) => Err(format!("{key} is a list")),
            }
        };
        let raw_apps = list("apps")?;
        let raw_sites = list("sites")?;
        if raw_apps.len() > MAX_REQUEST_APPS {
            return Err(format!("A request lists at most {MAX_REQUEST_APPS} apps"));
        }
        if raw_sites.len() > MAX_REQUEST_SITES {
            return Err(format!("A request lists at most {MAX_REQUEST_SITES} sites"));
        }
        let mut apps: Vec<String> = Vec::new();
        for app in raw_apps {
            if !valid_app(&app) {
                return Err(format!(
                    "An app is a macOS app name or bundle id of 1 to {MAX_APP_CHARS} characters, without * or control characters"
                ));
            }
            if !apps.iter().any(|a| app_matches(a, &app)) {
                apps.push(app);
            }
        }
        let mut sites: Vec<String> = Vec::new();
        for site in raw_sites {
            let site = normalize_site(&site)?;
            if !sites.contains(&site) {
                sites.push(site);
            }
        }
        if !apps.is_empty() && level != ComputerUseLevel::Desktop {
            return Err("Apps are only for a desktop request".into());
        }
        if !sites.is_empty() && level == ComputerUseLevel::None {
            return Err("A request with level none lists no sites".into());
        }
        Ok(ComputerUseRequest { level, apps, sites })
    }

    /// `{"level", "apps", "sites"}`.
    pub fn to_json(&self) -> Value {
        serde_json::json!({"level": self.level.as_str(), "apps": self.apps, "sites": self.sites})
    }

    /// The request a step carries: its [`COMPUTER_USE_REQUEST_KEY`] when that is a valid request of a level above none,
    /// else desktop with no apps and no sites ([`ComputerUseRequest::legacy`]) only when the structured key is absent
    /// and the step has the older `computer_use: true`, else `None`. A malformed structured request or an explicit
    /// `none` grants nothing, even when a stale boolean grant remains beside it.
    pub fn of_step(job: &Value) -> Option<ComputerUseRequest> {
        match job.get(COMPUTER_USE_REQUEST_KEY) {
            Some(value) => ComputerUseRequest::parse(value).ok().filter(|r| !r.is_none()),
            None if job.get(COMPUTER_USE_KEY) == Some(&Value::Bool(true)) => Some(ComputerUseRequest::legacy()),
            None => None,
        }
    }

    /// Whether a checked `level` covers this request.
    pub fn covered_by(&self, level: ComputerUseLevel) -> bool {
        level >= self.level
    }

    /// Whether `app` (a name or bundle id) is one this request lists.
    pub fn allows_app(&self, app: &str) -> bool {
        self.level == ComputerUseLevel::Desktop && self.apps.iter().any(|a| app_matches(a, app))
    }

    /// Whether `target` (a URL, an origin or a host) is on a site this request lists.
    pub fn allows_site(&self, target: &str) -> bool {
        self.level != ComputerUseLevel::None && self.sites.iter().any(|s| site_matches(s, target))
    }
}

/// Whether `name` may be an app entry: 1 to [`MAX_APP_CHARS`] characters after trimming, no control character, no
/// `*`, no `/` (a name or a bundle id, never a path).
pub fn valid_app(name: &str) -> bool {
    let name = name.trim();
    let count = name.chars().count();
    (1..=MAX_APP_CHARS).contains(&count) && !name.chars().any(|c| c.is_control() || matches!(c, '*' | '/' | '\\'))
}

/// The form two app entries are compared in: trimmed, without a trailing `.app`, lower case.
fn app_key(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".app").unwrap_or(&name).to_string()
}

/// Whether two app entries name the same app (case-insensitive; `Safari.app` is `Safari`).
pub fn app_matches(listed: &str, app: &str) -> bool {
    !app.trim().is_empty() && app_key(listed) == app_key(app)
}

/// The parts of a site entry or target: scheme (when given), host, port (when given).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SiteParts {
    scheme: Option<String>,
    host: String,
    port: Option<u16>,
}

fn host_label_ok(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Splits `text` into scheme, host and port; `path_ok` lets a target carry a path, query or fragment (a URL).
fn site_parts(text: &str, path_ok: bool) -> Option<SiteParts> {
    let text = text.trim();
    let (scheme, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, text),
    };
    if scheme.as_deref().is_some_and(|s| s != "http" && s != "https") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if !path_ok && !(tail.is_empty() || tail == "/") {
        return None;
    }
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse::<u16>().ok().filter(|p| *p > 0)?)),
        None => (authority, None),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.len() > MAX_SITE_CHARS {
        return None;
    }
    Some(SiteParts { scheme, host, port })
}

/// Validates a site entry and gives its normal form: an origin (`https://example.com`, `http://localhost:3000`) or a
/// host pattern (`example.com`, `*.example.com`), lower case, without a trailing `/`. A path, a query, user info or a
/// scheme other than `http`/`https` is refused. A wildcard is only a whole first label `*` and covers exactly one
/// label, with at least two labels after it (`*.example.com`, never `*.com`, `*` or `foo*.example.com`).
pub fn normalize_site(entry: &str) -> Result<String, String> {
    let trimmed = entry.trim();
    let refuse = || format!("{} is not an origin or host pattern", clip_chars(trimmed, 80));
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SITE_CHARS + 12 {
        return Err(refuse());
    }
    let parts = site_parts(trimmed, false).ok_or_else(refuse)?;
    let labels: Vec<&str> = parts.host.split('.').collect();
    let wildcard = labels.first() == Some(&"*");
    if parts.host.contains('*') && !wildcard {
        return Err(format!(
            "A wildcard covers at most one host label, as its whole first label: {}",
            clip_chars(trimmed, 80)
        ));
    }
    let named = if wildcard { &labels[1..] } else { &labels[..] };
    if wildcard && named.len() < 2 {
        return Err(format!(
            "A wildcard covers at most one host label, with at least two labels after it: {}",
            clip_chars(trimmed, 80)
        ));
    }
    if named.is_empty() || !named.iter().all(|l| host_label_ok(l)) {
        return Err(refuse());
    }
    let mut out = String::new();
    if let Some(scheme) = &parts.scheme {
        out.push_str(scheme);
        out.push_str("://");
    }
    out.push_str(&parts.host);
    if let Some(port) = parts.port {
        out.push(':');
        out.push_str(&port.to_string());
    }
    Ok(out)
}

fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Whether `target` (a URL, an origin or a bare host) is on the site `pattern` names ([`normalize_site`]'s form, or
/// anything it accepts). The hosts must be equal, or the pattern's `*` stands for exactly one label of the target's.
/// A pattern with a scheme needs the same scheme; one with a port needs the same port (a target without one has its
/// scheme's default). A malformed pattern or target matches nothing.
pub fn site_matches(pattern: &str, target: &str) -> bool {
    let (Ok(pattern), Some(target)) = (normalize_site(pattern), site_parts(target, true)) else {
        return false;
    };
    let Some(pattern) = site_parts(&pattern, false) else {
        return false;
    };
    if pattern.scheme.is_some() && pattern.scheme != target.scheme {
        return false;
    }
    let default_port = |scheme: &Option<String>| match scheme.as_deref() {
        Some("http") => Some(80),
        Some("https") => Some(443),
        _ => None,
    };
    if let Some(port) = pattern.port.or_else(|| default_port(&pattern.scheme)) {
        let theirs = target.port.or_else(|| default_port(&target.scheme));
        if theirs != Some(port) {
            return false;
        }
    }
    match pattern.host.strip_prefix("*.") {
        Some(rest) => target
            .host
            .strip_suffix(rest)
            .and_then(|head| head.strip_suffix('.'))
            .is_some_and(host_label_ok),
        None => pattern.host == target.host,
    }
}

// --- NEW-TARGET-BRANCH-01: a merge branch the owner named before it exists -------------------------------------------

/// The key of a merge step whose target branch the owner named for the project before it existed: the branch it is
/// created from (the project's default branch). The publishing worker creates the target at that branch's head, only
/// when it is still missing, before it publishes.
pub const CREATE_TARGET_FROM_KEY: &str = "create_target_from";
/// The key of a merge result's receipt of the created target branch: `{target_branch, from_branch, commit,
/// observed_at, verified_via}`, read back through the GitHub API.
pub const BRANCH_CREATED_KEY: &str = "branch_created";

// --- IDEAS-01: publishing an idea ------------------------------------------------------------------------------------

/// The `publish_mode` of a merge step of a card of an idea: its tested work goes straight into the idea branch.
pub const PUBLISH_IDEA_BRANCH: &str = "idea_branch";
/// The `publish_mode` of the finish card's merge step: the idea branch is pushed and its pull request opened.
pub const PUBLISH_IDEA_PULL_REQUEST: &str = "idea_pull_request";
/// The `method` of a receipt whose tested head was merged into a moved idea branch.
pub const IDEA_MERGE_METHOD: &str = "idea_merge";
/// The longest idea branch prefix.
pub const IDEA_PREFIX_MAX: usize = 32;
/// The longest idea branch slug, with room for a `-<n>` suffix.
pub const IDEA_SLUG_MAX: usize = 56;

/// An idea branch prefix: lowercase letters, digits and `._-/`, 1 to [`IDEA_PREFIX_MAX`] characters, ending with
/// `/`, no empty segment, no `..`, no segment starting with `.` or `-` or ending with `.lock`, never `refs/` and never
/// the runs' own `codex/kordlet/` branches. The one rule for the project setting, the controller and the worker.
pub fn idea_prefix_ok(prefix: &str) -> bool {
    let Some(body) = prefix.strip_suffix('/') else {
        return false;
    };
    (1..=IDEA_PREFIX_MAX).contains(&prefix.len())
        && !prefix.starts_with("refs/")
        && !prefix.starts_with("codex/kordlet/")
        && !prefix.contains("..")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && body
            .split('/')
            .all(|seg| !seg.is_empty() && !seg.starts_with('.') && !seg.starts_with('-') && !seg.ends_with(".lock"))
}

/// An idea branch: a valid prefix and a slug of lowercase ASCII letters, digits and single `-` (at most
/// [`IDEA_SLUG_MAX`] characters).
pub fn idea_branch_ok(name: &str) -> bool {
    let Some(at) = name.rfind('/') else {
        return false;
    };
    let (prefix, slug) = name.split_at(at + 1);
    idea_prefix_ok(prefix)
        && (1..=IDEA_SLUG_MAX).contains(&slug.len())
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idea_branches_keep_to_the_prefix_and_slug_rules() {
        for good in ["kordlet/", "ideas/team.a/", "a_b-c/"] {
            assert!(idea_prefix_ok(good), "{good}");
        }
        for bad in [
            "",
            "/",
            "kordlet",
            "Kordlet/",
            "refs/heads/",
            "codex/kordlet/",
            "a//",
            "a/../",
            ".a/",
            "-a/",
            "a/-b/",
            "a.lock/",
            "a b/",
        ] {
            assert!(!idea_prefix_ok(bad), "{bad}");
        }
        assert!(!idea_prefix_ok(&format!("{}/", "a".repeat(32))));
        assert!(idea_branch_ok("kordlet/add-login-page"));
        assert!(idea_branch_ok("ideas/team/add-login-2"));
        for bad in [
            "kordlet/",
            "main",
            "kordlet/Add",
            "kordlet/-a",
            "kordlet/a--b",
            "refs/x/a",
            "kordlet/a_b",
        ] {
            assert!(!idea_branch_ok(bad), "{bad}");
        }
        assert!(!idea_branch_ok(&format!("kordlet/{}", "a".repeat(57))));
    }

    #[test]
    fn a_computer_use_request_is_validated_and_normalized() {
        use serde_json::json;
        let ok = ComputerUseRequest::parse(&json!({"level": "desktop", "apps": [" Safari ", "safari.app",
            "com.apple.Notes"], "sites": ["HTTPS://Example.com/", "*.github.com", "localhost:3000"]}))
        .unwrap();
        assert_eq!(ok.level, ComputerUseLevel::Desktop);
        assert_eq!(ok.apps, ["Safari", "com.apple.Notes"]);
        assert_eq!(ok.sites, ["https://example.com", "*.github.com", "localhost:3000"]);
        assert_eq!(
            ComputerUseRequest::parse(&json!({})).unwrap(),
            ComputerUseRequest::none()
        );
        assert_eq!(
            ComputerUseRequest::parse(&json!({"level": "browser", "sites": ["a.example"]}))
                .unwrap()
                .sites,
            ["a.example"]
        );
        let refused = [
            json!({"level": "screen"}),
            json!({"level": 2}),
            json!({"level": "browser", "apps": ["Safari"]}),
            json!({"level": "none", "sites": ["example.com"]}),
            json!({"level": "desktop", "apps": ["*"]}),
            json!({"level": "desktop", "apps": ["/Applications/Safari.app"]}),
            json!({"level": "desktop", "apps": ["x".repeat(MAX_APP_CHARS + 1)]}),
            json!({"level": "desktop", "apps": (0..=MAX_REQUEST_APPS).map(|i| format!("App{i}")).collect::<Vec<_>>()}),
            json!({"level": "browser", "sites": (0..=MAX_REQUEST_SITES).map(|i| format!("s{i}.example.com")).collect::<Vec<_>>()}),
            json!({"level": "browser", "sites": ["*.com"]}),
            json!({"level": "browser", "sites": ["*"]}),
            json!({"level": "browser", "sites": ["**.example.com"]}),
            json!({"level": "browser", "sites": ["a.*.example.com"]}),
            json!({"level": "browser", "sites": ["foo*.example.com"]}),
            json!({"level": "browser", "sites": ["https://example.com/path"]}),
            json!({"level": "browser", "sites": ["ftp://example.com"]}),
            json!({"level": "browser", "sites": ["https://user@example.com"]}),
            json!({"level": "browser", "sites": [format!("{}.com", "a".repeat(64))]}),
            json!({"level": "browser", "extra": true}),
            json!("desktop"),
        ];
        for body in refused {
            assert!(ComputerUseRequest::parse(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn a_step_reads_its_request_and_an_older_grant_reads_as_desktop() {
        use serde_json::json;
        let request = json!({"level": "browser", "apps": [], "sites": ["example.com"]});
        let step = json!({"computer_use": true, "computer_use_request": request});
        assert_eq!(
            ComputerUseRequest::of_step(&step).unwrap().level,
            ComputerUseLevel::Browser
        );
        assert_eq!(
            ComputerUseRequest::of_step(&json!({"computer_use": true})),
            Some(ComputerUseRequest::legacy())
        );
        assert_eq!(
            ComputerUseRequest::of_step(&json!({"computer_use": true, "computer_use_request": {"level": "warp"}})),
            None
        );
        for request in [
            json!({"level": "none"}),
            Value::Null,
            json!({"level": "desktop", "apps": ["*"]}),
        ] {
            assert_eq!(
                ComputerUseRequest::of_step(&json!({"computer_use": true, "computer_use_request": request})),
                None
            );
        }
        assert_eq!(
            ComputerUseRequest::of_step(&json!({"computer_use_request": {"level": "none"}})),
            None
        );
        assert_eq!(ComputerUseRequest::of_step(&json!({"computer_use": false})), None);
        assert_eq!(ComputerUseRequest::of_step(&json!({})), None);
        assert!(ComputerUseRequest::legacy().covered_by(ComputerUseLevel::Desktop));
        assert!(!ComputerUseRequest::legacy().covered_by(ComputerUseLevel::Browser));
    }

    #[test]
    fn sites_and_apps_match_only_what_the_request_lists() {
        assert!(site_matches("example.com", "https://example.com/a?b"));
        assert!(site_matches("example.com", "example.com"));
        assert!(!site_matches("example.com", "https://www.example.com/"));
        assert!(site_matches("*.example.com", "https://www.example.com/x"));
        assert!(!site_matches("*.example.com", "https://a.b.example.com/"));
        assert!(!site_matches("*.example.com", "https://example.com/"));
        assert!(site_matches("https://example.com", "https://example.com:443/"));
        assert!(!site_matches("https://example.com", "http://example.com/"));
        assert!(!site_matches("https://example.com", "https://example.com:8443/"));
        assert!(!site_matches("https://example.com", "example.com"));
        assert!(site_matches("http://example.com", "http://example.com:80/"));
        assert!(site_matches("example.com", "https://example.com:8443/"));
        assert!(site_matches("localhost:3000", "http://localhost:3000/app"));
        assert!(!site_matches("localhost:3000", "http://localhost:3001/"));
        assert!(!site_matches("example.com", "https://example.com.evil.test/"));
        assert!(!site_matches("example.com", "https://user@evil.test/"));
        assert!(!site_matches("*.example", "https://a.example/"));
        assert!(app_matches("Safari", "safari.app"));
        assert!(app_matches("Safari", "safari.App"));
        assert!(app_matches("com.apple.Safari", "COM.APPLE.SAFARI"));
        assert!(!app_matches("Safari", "Safari Technology Preview"));
        let r = ComputerUseRequest::parse(
            &serde_json::json!({"level": "desktop", "apps": ["Notes"], "sites": ["*.example.com"]}),
        )
        .unwrap();
        assert!(r.allows_app("notes") && !r.allows_app("Mail"));
        assert!(r.allows_site("https://docs.example.com/") && !r.allows_site("https://example.org/"));
    }
    use serde_json::json;

    // An oracle survives the wire byte for byte; one out of shape or bounds is refused, never trimmed.
    #[test]
    fn a_replay_oracle_round_trips_and_a_malformed_one_is_refused() {
        let oracle = ReplayOracle {
            files: vec![("tests/parse_test.rs".into(), vec![0, 159, 146, 150, b'\n'])],
            checks: vec![("parse".into(), vec!["cargo".into(), "test".into()])],
        };
        let wire = oracle.to_json();
        assert_eq!(ReplayOracle::from_json(&wire).unwrap(), oracle);
        assert_eq!(oracle.size(), "tests/parse_test.rs".len() + 5 + "parse".len() + 9);
        let check = json!({"name": "c", "argv": ["true"]});
        for bad in [
            json!([]),
            json!({"files": [], "checks": []}),
            json!({"files": [], "checks": [check], "extra": 1}),
            json!({"files": [{"path": "../x", "hex": ""}], "checks": [check]}),
            json!({"files": [{"path": "/etc/x", "hex": ""}], "checks": [check]}),
            json!({"files": [{"path": "a/./b", "hex": ""}], "checks": [check]}),
            json!({"files": [{"path": "a", "hex": "zz"}], "checks": [check]}),
            json!({"files": [{"path": "a", "hex": ""}, {"path": "a", "hex": ""}], "checks": [check]}),
            json!({"files": [{"path": "a", "hex": "00".repeat(ORACLE_MAX_BYTES + 1)}], "checks": [check]}),
            json!({"files": [], "checks": [check, check]}),
            json!({"files": [], "checks": [{"name": "c", "argv": []}]}),
            json!({"files": [], "checks": [{"name": "c", "argv": ["a\u{0}b"]}]}),
        ] {
            assert!(ReplayOracle::from_json(&bad).is_err(), "{bad}");
        }
    }

    fn attempt() -> AttemptRef {
        AttemptRef {
            step_id: "job-1".into(),
            attempt: 1,
        }
    }

    #[test]
    fn down_frames_round_trip() {
        let frames = vec![
            Down::Offer(Offer {
                offer_id: "offer-1".into(),
                attempt: attempt(),
                job: json!({"stage": "implement"}),
                lease_s: LEASE_S,
                partition_grace_s: None,
                expires_at_us: 1,
            }),
            Down::Steer(Steer {
                attempt: attempt(),
                steer_id: "s1".into(),
                mode: "queue".into(),
                text: "hi".into(),
            }),
            Down::Cancel(Cancel {
                attempt: attempt(),
                reason: "owner".into(),
                fence: 3,
            }),
            Down::Permit(PermitFrame {
                attempt: attempt(),
                effect_id: "effect-1".into(),
                payload_sha256: "00".repeat(32),
                permit: json!({"sig": "x"}),
            }),
            Down::KeyLease(KeyLease {
                attempt: attempt(),
                slot: "provider/a".into(),
                sealed: "x".into(),
                expires_at_us: 9,
            }),
            Down::Probe(Probe {
                probe_id: "p1".into(),
                expect: json!({"ref": "main"}),
            }),
            Down::UseV1 { reason: None },
        ];
        for f in frames {
            let v = serde_json::to_value(&f).unwrap();
            assert!(v["type"].is_string());
            assert_eq!(serde_json::from_value::<Down>(v).unwrap(), f);
        }
        assert_eq!(
            serde_json::to_value(Down::UseV1 { reason: None }).unwrap()["type"],
            "use_v1"
        );
    }

    #[test]
    fn up_frames_round_trip() {
        let frames = vec![
            Up::Accept(Accept {
                offer_id: "offer-1".into(),
                attempt: attempt(),
                boot_id: "b".into(),
            }),
            Up::Beat(Beat {
                worker_id: "worker-1".into(),
                boot_id: "b".into(),
                sequence: 7,
                attempts: vec![attempt()],
                continuous_us: 10,
                awake_us: 8,
                telemetry: Map::new(),
            }),
            Up::Frame(Frame {
                boot_id: "b".into(),
                sequence: 8,
                attempt: attempt(),
                kind: "checkpoint".into(),
                payload: json!({}),
                payload_sha256: "11".repeat(32),
            }),
            Up::Delta(Delta {
                attempt: attempt(),
                stream: "tokens".into(),
                payload: json!("abc"),
            }),
            Up::Report(Report {
                attempt: attempt(),
                boot_id: "b".into(),
                result: json!({"ok": true}),
                result_sha256: "22".repeat(32),
            }),
        ];
        for f in frames {
            let v = serde_json::to_value(&f).unwrap();
            assert_eq!(serde_json::from_value::<Up>(v).unwrap(), f);
        }
        assert!(serde_json::from_value::<Up>(json!({"type": "offer"})).is_err());
    }
}
