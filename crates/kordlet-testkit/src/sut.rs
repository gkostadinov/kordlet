//! The system-under-test seam of the conformance runner.
//!
//! A [`Sut`] is a controller (and, for some scenarios, worker processes) that the runner drives over the v1 HTTP API.
//! The Python oracle ([`crate::python_sut::PythonSut`]) is the first implementation; the Rust controller and worker
//! implement the same trait later. Every system under test reads one clock: the [`ControlClock`] file named by
//! `KORDLET_TEST_CLOCK_FILE`, which holds the offset from the real wall clock in microseconds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::scenario::Fixture;

/// The environment variable that names the clock control file, for Python and Rust alike.
pub const CLOCK_ENV: &str = "KORDLET_TEST_CLOCK_FILE";

/// A command for a process of the system under test, with every `KORDLET_*` variable this process inherited taken
/// out ([`strip_kordlet_env`]). The runner may itself run inside a Kordlet job (an agent checking its card with
/// `cargo xtask conformance`), whose metadata (`KORDLET_JOB_ID`, `KORDLET_EVIDENCE_DIR`, ...) would otherwise reach the
/// controller, the workers and every job they start, where a scenario checks exactly which of them a job gets. The
/// variables a SUT does need are set on the command after this.
pub fn sut_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    strip_kordlet_env(&mut cmd, std::env::vars_os().map(|(key, _)| key));
    cmd
}

/// Removes from `cmd` each of `inherited` that names a `KORDLET_*` variable.
pub fn strip_kordlet_env(cmd: &mut std::process::Command, inherited: impl IntoIterator<Item = std::ffi::OsString>) {
    for key in inherited {
        if key.to_string_lossy().starts_with("KORDLET_") {
            cmd.env_remove(&key);
        }
    }
}

/// One HTTP request, made on behalf of a role.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub method: String,
    /// Path and query, starting with `/`.
    pub path: String,
    pub headers: Vec<(String, String)>,
    /// A JSON body, sent with `Content-Type: application/json`.
    pub body: Option<serde_json::Value>,
    /// A raw body sent as is (with whatever content type the headers name), for malformed-input scenarios.
    pub raw_body: Option<String>,
    pub timeout: Duration,
}

impl HttpRequest {
    /// A request without body or headers.
    pub fn new(method: &str, path: &str) -> HttpRequest {
        HttpRequest {
            method: method.to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: None,
            raw_body: None,
            timeout: Duration::from_secs(60),
        }
    }

    /// Adds `Authorization: Bearer <token>`.
    pub fn bearer(mut self, token: &str) -> HttpRequest {
        self.headers
            .push(("Authorization".to_string(), format!("Bearer {token}")));
        self
    }

    /// Sets a JSON body.
    pub fn json(mut self, body: serde_json::Value) -> HttpRequest {
        self.body = Some(body);
        self
    }
}

/// The answer to an [`HttpRequest`].
#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body_text: String,
    pub content_type: String,
}

impl HttpResponse {
    /// The body as JSON, or `None` when it is not JSON.
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_str(&self.body_text).ok()
    }
}

/// What a started system under test offers the runner.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Endpoints {
    /// The controller's base URL (`http://127.0.0.1:<port>`); informational, requests go through [`Sut::http`].
    pub base_url: String,
    pub admin_token: String,
    /// Worker id to its bearer token.
    pub worker_tokens: BTreeMap<String, String>,
    /// Brain credential name to its bearer token.
    pub brain_tokens: BTreeMap<String, String>,
}

/// A failure of the system under test itself (not a failed expectation).
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum SutError {
    #[error("the system under test did not start: {0}")]
    Start(String),
    #[error("protocol error with the system under test: {0}")]
    Protocol(String),
    #[error("{0}")]
    Io(String),
    #[error("not supported by this system under test: {0}")]
    Unsupported(String),
}

impl From<std::io::Error> for SutError {
    fn from(e: std::io::Error) -> SutError {
        SutError::Io(e.to_string())
    }
}

/// A controller (and its worker processes) the conformance runner drives.
///
/// Workers of kind `scripted` are played by the runner itself over [`Sut::http`]; workers of kind `process` are real
/// worker processes that the system under test starts in [`Sut::start`] and stops in [`Sut::kill_worker`].
pub trait Sut {
    /// A short name for reports: `python`, `rust-controller`, ...
    fn name(&self) -> &str;
    /// Starts the controller and the process workers of the fixture.
    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError>;
    /// Sends one HTTP request to the controller.
    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError>;
    /// Moves the shared clock forward. The runner applies the clock rule; this only jumps.
    fn advance_clock(&mut self, by: Duration) -> Result<(), SutError>;
    /// The clock every component reads now, in unix microseconds.
    fn now_us(&self) -> i64;
    /// Runs one controller tick now (v1 ticks every two seconds of real time on its own as well).
    fn tick(&mut self) -> Result<(), SutError>;
    /// Stops the controller and starts it again on the same data and the same address.
    fn restart_controller(&mut self) -> Result<(), SutError>;
    /// Kills a process worker (`SIGKILL`); scripted workers are stopped by the runner.
    fn kill_worker(&mut self, id: &str) -> Result<(), SutError>;
    /// Directories holding the controller's persistent state, scanned for forbidden strings.
    fn state_dirs(&self) -> Vec<PathBuf>;
    /// Stops everything. Safe to call twice.
    fn stop(&mut self);
    /// Called by the runner at every step boundary: before step `index` (0-based) of `steps`, and with `index ==
    /// steps` once more before the final expectations. A drill moves authority from one controller to the other here
    /// (`crate::rust_controller_sut::Drill`); every other system under test does nothing.
    fn at_boundary(&mut self, index: usize, steps: usize) -> Result<(), SutError> {
        let _ = (index, steps);
        Ok(())
    }
}

/// The clock control file: one decimal integer, the offset from the real wall clock in microseconds.
#[derive(Debug)]
pub struct ControlClock {
    path: PathBuf,
    offset_us: i64,
}

impl ControlClock {
    /// Creates the file with offset zero.
    pub fn create(path: &Path) -> std::io::Result<ControlClock> {
        let clock = ControlClock {
            path: path.to_path_buf(),
            offset_us: 0,
        };
        clock.write()?;
        Ok(clock)
    }

    /// The file's path, for `KORDLET_TEST_CLOCK_FILE`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current offset in microseconds.
    pub fn offset_us(&self) -> i64 {
        self.offset_us
    }

    /// Moves the clock forward.
    pub fn advance(&mut self, by: Duration) -> std::io::Result<()> {
        let by = i64::try_from(by.as_micros()).unwrap_or(i64::MAX);
        self.offset_us = self.offset_us.saturating_add(by);
        self.write()
    }

    /// The shared clock now: the real wall clock plus the offset, in unix microseconds.
    pub fn now_us(&self) -> i64 {
        real_now_us().saturating_add(self.offset_us)
    }

    /// Reads the offset a control file holds (what every system under test does).
    pub fn read_offset(path: &Path) -> std::io::Result<i64> {
        let text = std::fs::read_to_string(path)?;
        text.trim()
            .parse::<i64>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    fn write(&self) -> std::io::Result<()> {
        // Write a sibling and rename it, so a reader never sees a partial number.
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, format!("{}\n", self.offset_us))?;
        std::fs::rename(&tmp, &self.path)
    }
}

/// The real wall clock in unix microseconds.
pub fn real_now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Parses a duration such as `90s`, `5m`, `72h`, `1h30m`, `250ms` or a plain number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty duration".to_string());
    }
    if let Ok(seconds) = text.parse::<u64>() {
        return Ok(Duration::from_secs(seconds));
    }
    let mut total = Duration::ZERO;
    let mut number = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if c == 'm' && chars.peek() == Some(&'s') {
            chars.next();
            unit = "ms".to_string();
        }
        let n: u64 = number
            .parse()
            .map_err(|_| format!("invalid duration `{text}`: a unit needs a number before it"))?;
        number.clear();
        total += match unit.as_str() {
            "ms" => Duration::from_millis(n),
            "s" => Duration::from_secs(n),
            "m" => Duration::from_secs(n * 60),
            "h" => Duration::from_secs(n * 3600),
            "d" => Duration::from_secs(n * 86_400),
            other => return Err(format!("invalid duration `{text}`: unknown unit `{other}`")),
        };
    }
    if !number.is_empty() {
        return Err(format!("invalid duration `{text}`: the last number has no unit"));
    }
    Ok(total)
}

/// Writes `memory.db` in `dir` (a controller's data directory) with one verified fact per
/// `(project, subject, statement)`, for tests of what memory reaches a session (P6-02).
pub fn seed_memory(dir: &std::path::Path, facts: &[(&str, &str, &str)]) {
    use kordlet_memory::acl::Scope;
    use kordlet_memory::evidence::EvidenceLink;
    use kordlet_memory::facts::{FactCandidate, Memory, Trust};
    let memory = Memory::new(kordlet_memory::schema::open(&dir.join("memory.db")).expect("memory.db opens"));
    for (project, subject, statement) in facts {
        memory
            .assert(
                &FactCandidate {
                    scope: Scope::Project((*project).to_string()),
                    subject: (*subject).to_string(),
                    statement: (*statement).to_string(),
                    trust: Trust::Verified,
                    sensitivity: "normal".into(),
                    world_from: Some(0),
                },
                &[EvidenceLink {
                    locator: "seed".into(),
                    sha256: kordlet_types::hash::sha256_hex(b"seed"),
                }],
                &|_: &str| Some(b"seed".to_vec()),
                1,
            )
            .expect("a seeded fact");
    }
}

/// A network grant for tests, so tests of other crates can exercise code that takes a [`kordlet_net::LiveGrant`].
/// Only the test kit and the CLI role entry points may issue grants (rule R7).
pub fn test_grant() -> kordlet_net::LiveGrant {
    kordlet_net::LiveGrant::issue("test")
}

/// Starts a controller on `journal` for tests of another crate that need a [`kordlet_controller::Handle`] (for
/// example the API's route tests): parity mode, the built-in kit, the production decider and no services. Call it
/// inside a tokio runtime; the controller's tasks run on it.
pub fn start_controller(
    journal: kordlet_journal::Journal,
    clock: std::sync::Arc<dyn kordlet_types::Clock>,
) -> kordlet_controller::Handle {
    start_controller_with(kordlet_controller::Config::default(), journal, clock)
}

/// [`start_controller`] with a configuration of the test's own (projects, flags).
pub fn start_controller_with(
    config: kordlet_controller::Config,
    journal: kordlet_journal::Journal,
    clock: std::sync::Arc<dyn kordlet_types::Clock>,
) -> kordlet_controller::Handle {
    kordlet_controller::start(
        config,
        journal,
        kordlet_kit::Kit::load_embedded(),
        clock,
        test_grant(),
        kordlet_controller::Extensions::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_with_units() {
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("72h"), Ok(Duration::from_secs(72 * 3600)));
        assert_eq!(parse_duration("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
        assert!(parse_duration("5x").is_err());
        assert!(parse_duration("5m3").is_err());
    }

    // A SUT started from inside a Kordlet job does not inherit the job's metadata; other variables pass, and a
    // variable set on the command afterwards is set.
    #[test]
    fn a_sut_command_drops_inherited_kordlet_variables() {
        let mut cmd = std::process::Command::new("true");
        strip_kordlet_env(
            &mut cmd,
            ["KORDLET_JOB_ID", "KORDLET_EVIDENCE_DIR", "PATH", "HOME"].map(std::ffi::OsString::from),
        );
        cmd.env(CLOCK_ENV, "/clock");
        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("KORDLET_JOB_ID"), Some(&None), "removed");
        assert_eq!(envs.get("KORDLET_EVIDENCE_DIR"), Some(&None), "removed");
        assert!(
            !envs.contains_key("PATH") && !envs.contains_key("HOME"),
            "others pass untouched"
        );
        assert_eq!(envs.get(CLOCK_ENV), Some(&Some("/clock".to_string())));
    }

    #[test]
    fn control_clock_writes_an_offset_that_readers_parse() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("clock");
        let mut clock = ControlClock::create(&path).expect("create");
        assert_eq!(ControlClock::read_offset(&path).expect("read"), 0);
        clock.advance(Duration::from_secs(30)).expect("advance");
        assert_eq!(ControlClock::read_offset(&path).expect("read"), 30_000_000);
        assert!(clock.now_us() >= real_now_us() + 29_000_000);
    }
}
