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

#[cfg(test)]
mod tests {
    use super::*;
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
