//! Conformance scenarios: the TOML format, its validation and the runner.
//!
//! A scenario is a black-box description of one guarantee: a fixture (projects, workers, brain credentials, Git
//! repositories), scripts for the fake provider CLIs and the fake external router, steps (HTTP requests made as a
//! role, clock moves, worker kills, controller restarts, destination moves) and expectations (JSON-pointer
//! assertions on responses and on state read back through the API), plus canary strings that must appear nowhere.
//! `conformance/SCHEMA.md` is the reference for authors; this module is its implementation.
//!
//! The runner applies the clock rule of the build plan: the clock jumps freely only while no lease is live;
//! otherwise it advances in steps of at most 30 s and a heartbeat is driven between steps, and a jump of more than
//! [`MAX_STEPPED_ADVANCE`] over a live lease is refused with a message that says so.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::fake_router::{RouterScript, RouterServer};
use crate::fixture_repo::{FixtureRepo, RepoSpec};
use crate::sut::{HttpRequest, HttpResponse, Sut, parse_duration};

/// The longest step the clock takes while a lease is live.
pub const MAX_CLOCK_STEP: Duration = Duration::from_secs(30);
/// The most the clock may advance over a live lease in one `advance_clock` step.
pub const MAX_STEPPED_ADVANCE: Duration = Duration::from_secs(600);
/// How long the runner waits, in real time, for a process worker's heartbeat between clock steps.
const HEARTBEAT_WAIT: Duration = Duration::from_secs(20);

/// One scenario file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// Equal to the file stem.
    pub name: String,
    /// Equal to the directory under `conformance/scenarios/`.
    pub area: String,
    pub description: String,
    /// Critical guarantees (ranked list of the test digest, 1 to 17) this scenario protects.
    #[serde(default)]
    pub guarantees: Vec<u32>,
    /// The v1 tests (`tests/<file>.py::<test>`) whose behaviour this scenario covers.
    #[serde(default)]
    pub covers: Vec<String>,
    #[serde(default)]
    pub fixture: Fixture,
    #[serde(default)]
    pub provider_script: Vec<ProviderScript>,
    /// Per fake CLI (`claude`, `codex`): extra help lines and, for Codex, the features `codex features list` names.
    #[serde(default)]
    pub provider_help: BTreeMap<String, ProviderHelp>,
    #[serde(default)]
    pub router_script: Vec<RouterScript>,
    #[serde(default, rename = "step")]
    pub steps: Vec<Step>,
    #[serde(default, rename = "expect")]
    pub expects: Vec<Expect>,
    /// Canary strings that must appear in no response, no state read through the API and no file of the
    /// controller's state directories.
    #[serde(default)]
    pub forbidden_strings: Vec<String>,
    /// `[first, last]`, 1-based and inclusive: steps that rely on what an earlier step left in state v1's controller
    /// keeps only in memory (its authentication rate windows), which any restart of either controller clears. A drill
    /// never moves authority inside this range; a boundary that falls there moves to the one after step `last`.
    #[serde(default)]
    pub memory_steps: Option<[usize; 2]>,
    /// Where the scenario was loaded from.
    #[serde(skip)]
    pub path: PathBuf,
}

/// The world a scenario starts in.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    /// Extra controller configuration keys, merged into the generated configuration.
    #[serde(default)]
    pub controller: Map<String, Value>,
    /// Project id to its v1 project configuration.
    #[serde(default)]
    pub projects: BTreeMap<String, Value>,
    #[serde(default)]
    pub workers: Vec<WorkerFixture>,
    #[serde(default)]
    pub brains: Vec<BrainFixture>,
    #[serde(default)]
    pub repos: Vec<RepoSpec>,
    /// Filled by the runner before the system under test starts.
    #[serde(skip)]
    pub runtime: Runtime,
}

/// A worker of the fixture.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFixture {
    pub id: String,
    /// `scripted`: the runner plays the worker over HTTP. `process`: a real v1 worker process with fake CLIs.
    #[serde(default = "scripted")]
    pub kind: String,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default = "both_harnesses")]
    pub harnesses: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default = "one")]
    pub capacity: u32,
    /// Scripted workers register before the first step unless this is false.
    #[serde(default = "yes")]
    pub register: bool,
    /// Extra registration fields (scripted) or worker configuration keys (process).
    #[serde(default)]
    pub extra: Map<String, Value>,
}

fn scripted() -> String {
    "scripted".to_string()
}
fn both_harnesses() -> Vec<String> {
    vec!["codex".to_string(), "claude".to_string()]
}
fn one() -> u32 {
    1
}
fn yes() -> bool {
    true
}

/// A brain (scoped automation) credential.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrainFixture {
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
}

/// What a fake CLI's help offers beyond its fixed text (D-1 of `conformance/inventory/FOLLOW_UPS.md`).
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderHelp {
    /// Lines appended to the fake's `--help` (for Codex, `exec --help`).
    #[serde(default)]
    pub lines: Vec<String>,
    /// Codex only: the names `codex features list` prints, one per row as `name stage true`.
    #[serde(default)]
    pub features: Vec<String>,
}

/// A scripted answer to one request of a stateful provider session (D-2): a Codex app-server JSON-RPC method, or a
/// Claude stream-json control request subtype. Each entry answers once, in order, for the process that reads it.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OnRequest {
    /// The JSON-RPC method (`turn/interrupt`, `thread/start`, ...) or the control request subtype (`interrupt`).
    pub method: String,
    /// The answer's result (Claude: the control response's `response`).
    #[serde(default)]
    pub result: Option<Value>,
    /// An error answer instead (Claude: the control response's `error` text).
    #[serde(default)]
    pub error: Option<Value>,
    /// Lines written after the answer (`${session_id}` and `${cwd}` are replaced).
    #[serde(default)]
    pub notify: Vec<String>,
}

/// One recorded provider turn the fake CLI replays.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderScript {
    /// `claude` or `codex`.
    pub cli: String,
    /// The stage this turn serves; informational.
    #[serde(default)]
    pub stage: Option<String>,
    /// The turn is chosen when standard input contains every one of these strings.
    #[serde(default)]
    pub when_stdin: Vec<String>,
    /// The turn is chosen when the arguments contain every one of these strings.
    #[serde(default)]
    pub when_argv: Vec<String>,
    /// Assertions on what the CLI received; a violation makes the scenario fail.
    #[serde(default)]
    pub expect_argv: Vec<String>,
    #[serde(default)]
    pub forbid_argv: Vec<String>,
    #[serde(default)]
    pub expect_stdin: Vec<String>,
    #[serde(default)]
    pub forbid_stdin: Vec<String>,
    /// The recorded wire transcript: lines written to standard output, in order.
    #[serde(default)]
    pub lines: Vec<String>,
    /// Files written into the working directory before the transcript is replayed.
    #[serde(default)]
    pub write_files: BTreeMap<String, String>,
    /// Lines written to standard error.
    #[serde(default)]
    pub stderr: Vec<String>,
    #[serde(default)]
    pub exit_code: i32,
    /// How many times this turn may be used; 0 means without limit.
    #[serde(default)]
    pub times: u32,
    /// Milliseconds to wait before the last line.
    #[serde(default)]
    pub delay_ms: u64,
    /// Scripted answers of a stateful session (D-2), taken by a Codex app server or a Claude stream-json process
    /// whose run matches this turn's `when_argv`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_request: Vec<OnRequest>,
    /// Filler characters added inside the first `"text":"` of the last line (D-3), for a line too long to write inline.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pad_bytes: usize,
    /// Variables whose presence and value the run records in the fake's log (D-4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub report_env: Vec<String>,
    /// `${name}` in `lines` takes the scenario variable's value as it is when the CLI runs (one saved by an earlier
    /// step, such as a run id the answer must name). A name not known yet stays as written.
    #[serde(default, skip_serializing_if = "is_false")]
    pub vars: bool,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Values the runner fills in before the system under test starts.
#[derive(Debug, Clone, Default)]
pub struct Runtime {
    /// The scenario's private working directory.
    pub workdir: PathBuf,
    /// Built-in variables (`python`, `workdir`, `repo.<name>`, `head.<name>`, `router_url`, ...).
    pub vars: BTreeMap<String, Value>,
    /// Bearer tokens: `admin`, `worker:<id>`, `brain:<name>`.
    pub tokens: BTreeMap<String, String>,
    /// Harness name to the fake CLI copy process workers run.
    pub fake_clis: BTreeMap<String, PathBuf>,
    /// The fixture's projects and controller keys with variables substituted.
    pub projects: BTreeMap<String, Value>,
    pub controller: Map<String, Value>,
}

/// One step: exactly one action.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// A name later expectations can refer to.
    #[serde(default)]
    pub id: Option<String>,
    /// The role of an HTTP request: `admin`, `worker:<id>`, `brain:<name>`, `none` or `bearer:<token>`.
    #[serde(default, rename = "as")]
    pub role: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default)]
    pub raw_body: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The expected status; 200 when absent.
    #[serde(default)]
    pub status: Option<u16>,
    /// Variable name to a JSON pointer into the response.
    #[serde(default)]
    pub save: BTreeMap<String, String>,
    #[serde(default)]
    pub expect: Vec<Assertion>,
    /// A duration such as `95s` or `72h`.
    #[serde(default)]
    pub advance_clock: Option<String>,
    /// Scripted workers that keep polling while the clock advances: the clock moves in steps of at most 30 s and
    /// each of these workers heartbeats after every step, as a real worker's poll loop would.
    #[serde(default)]
    pub keep_fresh: Vec<String>,
    #[serde(default)]
    pub tick: Option<bool>,
    #[serde(default)]
    pub kill_worker: Option<String>,
    #[serde(default)]
    pub restart_controller: Option<bool>,
    #[serde(default)]
    pub move_destination: Option<MoveDestination>,
    /// Polls a GET until its assertions hold (for process workers, which run in real time).
    #[serde(default)]
    pub wait: Option<Wait>,
}

/// A commit made on the destination branch of a fixture repository while the scenario runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveDestination {
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub message: Option<String>,
    /// A variable that receives the new head.
    #[serde(default)]
    pub save_head: Option<String>,
}

/// A poll of one GET until every assertion holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    pub get: String,
    #[serde(default, rename = "as")]
    pub role: Option<String>,
    #[serde(default)]
    pub timeout: Option<String>,
    pub until: Vec<Assertion>,
}

/// A JSON-pointer assertion.
///
/// The pointer is RFC 6901 with two extensions: a segment `*` maps over every element of an array or every value of
/// an object, and a segment `[key=value]` keeps the elements of an array whose `key` field equals `value` (as text).
/// After either extension the result is an array.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    #[serde(default)]
    pub pointer: String,
    #[serde(default)]
    pub equals: Option<Value>,
    #[serde(default)]
    pub not_equals: Option<Value>,
    #[serde(default)]
    pub exists: Option<bool>,
    /// A substring of a string, an element of an array, or a subset of an object.
    #[serde(default)]
    pub contains: Option<Value>,
    #[serde(default)]
    pub not_contains: Option<Value>,
    #[serde(default)]
    pub len: Option<usize>,
    #[serde(default)]
    pub one_of: Option<Vec<Value>>,
    #[serde(default)]
    pub gte: Option<f64>,
    #[serde(default)]
    pub lte: Option<f64>,
    /// A string the value starts with.
    #[serde(default)]
    pub starts_with: Option<String>,
}

/// A final expectation: an assertion on a saved step's response or on a GET made after the last step.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    #[serde(default)]
    pub step: Option<String>,
    #[serde(default)]
    pub get: Option<String>,
    #[serde(default, rename = "as")]
    pub role: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub pointer: String,
    #[serde(default)]
    pub equals: Option<Value>,
    #[serde(default)]
    pub not_equals: Option<Value>,
    #[serde(default)]
    pub exists: Option<bool>,
    #[serde(default)]
    pub contains: Option<Value>,
    #[serde(default)]
    pub not_contains: Option<Value>,
    #[serde(default)]
    pub len: Option<usize>,
    #[serde(default)]
    pub one_of: Option<Vec<Value>>,
    #[serde(default)]
    pub gte: Option<f64>,
    #[serde(default)]
    pub lte: Option<f64>,
    #[serde(default)]
    pub starts_with: Option<String>,
}

impl Expect {
    fn assertion(&self) -> Assertion {
        Assertion {
            pointer: self.pointer.clone(),
            equals: self.equals.clone(),
            not_equals: self.not_equals.clone(),
            exists: self.exists,
            contains: self.contains.clone(),
            not_contains: self.not_contains.clone(),
            len: self.len,
            one_of: self.one_of.clone(),
            gte: self.gte,
            lte: self.lte,
            starts_with: self.starts_with.clone(),
        }
    }
}

// ------------------------------------------------------------------------------------------------- loading

/// Parses one scenario file.
pub fn parse(text: &str, path: &Path) -> Result<Scenario, String> {
    let mut scenario: Scenario =
        toml::from_str(text).map_err(|e| format!("{}: not a valid scenario: {e}", path.display()))?;
    scenario.path = path.to_path_buf();
    Ok(scenario)
}

/// Loads every scenario of an area, sorted by name.
pub fn load_area(conformance_dir: &Path, area: &str) -> Result<Vec<Scenario>, String> {
    let dir = conformance_dir.join("scenarios").join(area);
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            parse(&text, p)
        })
        .collect()
}

/// The areas that have a scenario directory.
pub fn areas(conformance_dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(conformance_dir.join("scenarios"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Static checks of one scenario; an empty list means it is valid.
pub fn validate(s: &Scenario) -> Vec<String> {
    let mut problems = Vec::new();
    let mut problem = |m: String| problems.push(format!("{}: {m}", s.name));
    if let Some(stem) = s.path.file_stem() {
        if stem.to_string_lossy() != s.name {
            problem(format!("name must equal the file stem `{}`", stem.to_string_lossy()));
        }
        if let Some(dir) = s.path.parent().and_then(|p| p.file_name())
            && dir.to_string_lossy() != s.area
        {
            problem(format!("area must equal the directory `{}`", dir.to_string_lossy()));
        }
    }
    if s.description.trim().is_empty() {
        problem("description is empty".to_string());
    }
    if s.covers.is_empty() {
        problem("covers lists no v1 test".to_string());
    }
    for c in &s.covers {
        let shaped = (c.starts_with("tests/") || c.starts_with("swarmhub/")) && c.contains(".py::");
        if !shaped {
            problem(format!(
                "covers entry `{c}` must be `tests/<file>.py::<test>` or `swarmhub/<file>.py::<function>`"
            ));
        }
    }
    if s.guarantees.iter().any(|g| !(1..=17).contains(g)) {
        problem("guarantees are numbered 1 to 17".to_string());
    }
    let workers: BTreeMap<&str, &WorkerFixture> = s.fixture.workers.iter().map(|w| (w.id.as_str(), w)).collect();
    if workers.len() != s.fixture.workers.len() {
        problem("worker ids repeat".to_string());
    }
    for w in &s.fixture.workers {
        if w.kind != "scripted" && w.kind != "process" {
            problem(format!("worker `{}`: kind must be `scripted` or `process`", w.id));
        }
        if w.kind == "process" && w.projects.iter().any(|p| !s.fixture.repos.iter().any(|r| &r.name == p)) {
            problem(format!(
                "process worker `{}` needs a fixture repository named after each project",
                w.id
            ));
        }
        for p in &w.projects {
            if !s.fixture.projects.contains_key(p) {
                problem(format!("worker `{}` names unknown project `{p}`", w.id));
            }
        }
    }
    let brains: BTreeSet<&str> = s.fixture.brains.iter().map(|b| b.name.as_str()).collect();
    let mut ids = BTreeSet::new();
    let role_ok = |role: &str| -> bool {
        match role.split_once(':') {
            None => role == "admin" || role == "none",
            Some(("worker", id)) => workers.contains_key(id),
            Some(("brain", name)) => brains.contains(name),
            Some(("bearer", token)) => !token.is_empty(),
            _ => false,
        }
    };
    for (i, step) in s.steps.iter().enumerate() {
        let n = i + 1;
        let actions = [
            step.path.is_some(),
            step.advance_clock.is_some(),
            step.tick.is_some(),
            step.kill_worker.is_some(),
            step.restart_controller.is_some(),
            step.move_destination.is_some(),
            step.wait.is_some(),
        ]
        .iter()
        .filter(|a| **a)
        .count();
        if actions != 1 {
            problem(format!("step {n} must have exactly one action, it has {actions}"));
        }
        if let Some(id) = &step.id
            && !ids.insert(id.clone())
        {
            problem(format!("step id `{id}` repeats"));
        }
        let is_request = step.path.is_some();
        if !is_request
            && (step.role.is_some()
                || step.method.is_some()
                || step.body.is_some()
                || step.raw_body.is_some()
                || !step.headers.is_empty()
                || step.status.is_some()
                || !step.save.is_empty()
                || !step.expect.is_empty())
        {
            problem(format!("step {n}: request fields on a step that makes no request"));
        }
        if is_request {
            let role = step.role.as_deref().unwrap_or("admin");
            if !role_ok(role) {
                problem(format!("step {n}: unknown role `{role}`"));
            }
            if step.body.is_some() && step.raw_body.is_some() {
                problem(format!("step {n}: body and raw_body are exclusive"));
            }
            if let Some(m) = &step.method
                && !["GET", "POST", "DELETE", "PUT", "PATCH"].contains(&m.as_str())
            {
                problem(format!("step {n}: unknown method `{m}`"));
            }
        }
        if let Some(d) = &step.advance_clock
            && let Err(e) = parse_duration(d)
        {
            problem(format!("step {n}: {e}"));
        }
        if !step.keep_fresh.is_empty() && step.advance_clock.is_none() {
            problem(format!("step {n}: keep_fresh belongs to an advance_clock step"));
        }
        for w in &step.keep_fresh {
            if workers.get(w.as_str()).is_none_or(|x| x.kind != "scripted") {
                problem(format!(
                    "step {n}: keep_fresh names `{w}`, which is not a scripted worker"
                ));
            }
        }
        if let Some(w) = &step.kill_worker
            && !workers.contains_key(w.as_str())
        {
            problem(format!("step {n}: kill_worker names unknown worker `{w}`"));
        }
        if let Some(m) = &step.move_destination
            && !s.fixture.repos.iter().any(|r| r.name == m.repo)
        {
            problem(format!(
                "step {n}: move_destination names unknown repository `{}`",
                m.repo
            ));
        }
        if let Some(w) = &step.wait {
            if let Some(t) = &w.timeout
                && let Err(e) = parse_duration(t)
            {
                problem(format!("step {n}: {e}"));
            }
            if w.until.is_empty() {
                problem(format!("step {n}: wait needs at least one assertion in `until`"));
            }
        }
        for a in step.expect.iter().chain(step.wait.iter().flat_map(|w| w.until.iter())) {
            if let Err(e) = check_assertion_shape(a) {
                problem(format!("step {n}: {e}"));
            }
        }
    }
    for (i, e) in s.expects.iter().enumerate() {
        let n = i + 1;
        match (&e.step, &e.get) {
            (Some(step), None) => {
                if !ids.contains(step) {
                    problem(format!("expect {n} names unknown step `{step}`"));
                }
                if e.role.is_some() || e.status.is_some() {
                    problem(format!("expect {n}: `as` and `status` belong to a `get` expectation"));
                }
            }
            (None, Some(_)) => {
                let role = e.role.as_deref().unwrap_or("admin");
                if !role_ok(role) {
                    problem(format!("expect {n}: unknown role `{role}`"));
                }
            }
            _ => problem(format!("expect {n} needs exactly one of `step` and `get`")),
        }
        if let Err(err) = check_assertion_shape(&e.assertion()) {
            problem(format!("expect {n}: {err}"));
        }
    }
    let cli_ok = |c: &str| c == "claude" || c == "codex";
    for (i, p) in s.provider_script.iter().enumerate() {
        if !cli_ok(&p.cli) {
            problem(format!("provider_script {}: cli must be `claude` or `codex`", i + 1));
        }
    }
    for (cli, help) in &s.provider_help {
        if !cli_ok(cli) {
            problem(format!("provider_help.{cli}: the CLI must be `claude` or `codex`"));
        }
        if cli == "claude" && !help.features.is_empty() {
            problem("provider_help.claude: only Codex lists features".to_string());
        }
    }
    if !s.provider_script.is_empty() && !s.fixture.workers.iter().any(|w| w.kind == "process") {
        problem("provider_script needs a process worker to run the fake CLIs".to_string());
    }
    if s.forbidden_strings.iter().any(|f| f.len() < 8) {
        problem("forbidden strings must be at least 8 characters, so they cannot match by chance".to_string());
    }
    if let Some([first, last]) = s.memory_steps
        && (first == 0 || first >= last || last > s.steps.len())
    {
        problem(format!(
            "memory_steps [{first}, {last}] must name at least two steps, from 1 to {}",
            s.steps.len()
        ));
    }
    problems
}

fn check_assertion_shape(a: &Assertion) -> Result<(), String> {
    let checks = [
        a.equals.is_some(),
        a.not_equals.is_some(),
        a.exists.is_some(),
        a.contains.is_some(),
        a.not_contains.is_some(),
        a.len.is_some(),
        a.one_of.is_some(),
        a.gte.is_some(),
        a.lte.is_some(),
        a.starts_with.is_some(),
    ]
    .iter()
    .filter(|c| **c)
    .count();
    if checks == 0 {
        return Err(format!("assertion on `{}` checks nothing", a.pointer));
    }
    if !a.pointer.is_empty() && !a.pointer.starts_with('/') {
        return Err(format!("pointer `{}` must start with `/`", a.pointer));
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------- pointers and checks

/// Resolves an extended JSON pointer (see [`Assertion`]).
pub fn resolve(value: &Value, pointer: &str) -> Option<Value> {
    if pointer.is_empty() {
        return Some(value.clone());
    }
    let segments: Vec<String> = pointer[1..]
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect();
    walk(value, &segments)
}

/// After `*` or a filter: a numeric segment picks one element, any other segment maps over every element.
fn walk_selection(items: Vec<Value>, rest: &[String]) -> Option<Value> {
    match rest.first() {
        None => Some(Value::Array(items)),
        Some(seg) if seg == "*" => Some(Value::Array(items.iter().filter_map(|v| walk(v, &rest[1..])).collect())),
        Some(seg) if seg == "-1" || seg.parse::<usize>().is_ok() => {
            let index = if seg == "-1" {
                items.len().checked_sub(1)?
            } else {
                seg.parse::<usize>().ok()?
            };
            walk(items.get(index)?, &rest[1..])
        }
        Some(_) => Some(Value::Array(items.iter().filter_map(|v| walk(v, rest)).collect())),
    }
}

fn walk(value: &Value, segments: &[String]) -> Option<Value> {
    let Some((head, rest)) = segments.split_first() else {
        return Some(value.clone());
    };
    if head == "*" {
        let items: Vec<Value> = match value {
            Value::Array(a) => a.clone(),
            Value::Object(o) => o.values().cloned().collect(),
            _ => return None,
        };
        return walk_selection(items, rest);
    }
    if head.starts_with('[') && head.ends_with(']') && head.contains('=') {
        let inner = &head[1..head.len() - 1];
        let (key, want) = inner.split_once('=')?;
        let Value::Array(items) = value else { return None };
        let kept = items
            .iter()
            .filter(|item| {
                item.get(key).is_some_and(|v| match v {
                    Value::String(s) => s == want,
                    other => other.to_string().as_str() == want,
                })
            })
            .cloned()
            .collect();
        return walk_selection(kept, rest);
    }
    let next = match value {
        Value::Object(o) => o.get(head.as_str())?,
        Value::Array(a) => {
            let index = if head == "-1" {
                a.len().checked_sub(1)?
            } else {
                head.parse::<usize>().ok()?
            };
            a.get(index)?
        }
        _ => return None,
    };
    walk(next, rest)
}

/// Checks one assertion against a document; the error says what differed.
pub fn check(doc: &Value, a: &Assertion) -> Result<(), String> {
    let found = resolve(doc, &a.pointer);
    let at = if a.pointer.is_empty() {
        "the response"
    } else {
        a.pointer.as_str()
    };
    if let Some(exists) = a.exists {
        let present = found.as_ref().is_some_and(|v| !v.is_null());
        if present != exists {
            return Err(format!(
                "{at}: expected it to {}exist, found {}",
                if exists { "" } else { "not " },
                short(found.as_ref())
            ));
        }
    }
    if let Some(want) = &a.equals
        && found.as_ref() != Some(want)
        && !numbers_equal(found.as_ref(), want)
    {
        return Err(format!(
            "{at}: expected {}, found {}",
            clip(want),
            short(found.as_ref())
        ));
    }
    if let Some(unwanted) = &a.not_equals
        && (found.as_ref() == Some(unwanted) || numbers_equal(found.as_ref(), unwanted))
    {
        return Err(format!("{at}: expected anything but {}", clip(unwanted)));
    }
    if let Some(want) = &a.contains
        && !contains(found.as_ref(), want)
    {
        return Err(format!(
            "{at}: expected it to contain {}, found {}",
            clip(want),
            short(found.as_ref())
        ));
    }
    if let Some(unwanted) = &a.not_contains
        && contains(found.as_ref(), unwanted)
    {
        return Err(format!("{at}: expected it not to contain {}", clip(unwanted)));
    }
    if let Some(len) = a.len {
        let actual = match found.as_ref() {
            Some(Value::Array(x)) => Some(x.len()),
            Some(Value::Object(x)) => Some(x.len()),
            Some(Value::String(x)) => Some(x.chars().count()),
            _ => None,
        };
        if actual != Some(len) {
            return Err(format!("{at}: expected length {len}, found {}", short(found.as_ref())));
        }
    }
    if let Some(options) = &a.one_of
        && !options.iter().any(|o| found.as_ref() == Some(o))
    {
        return Err(format!(
            "{at}: expected one of {}, found {}",
            clip(&Value::Array(options.clone())),
            short(found.as_ref())
        ));
    }
    let number = found.as_ref().and_then(Value::as_f64);
    if let Some(min) = a.gte
        && number.is_none_or(|n| n < min)
    {
        return Err(format!(
            "{at}: expected a number >= {min}, found {}",
            short(found.as_ref())
        ));
    }
    if let Some(max) = a.lte
        && number.is_none_or(|n| n > max)
    {
        return Err(format!(
            "{at}: expected a number <= {max}, found {}",
            short(found.as_ref())
        ));
    }
    if let Some(prefix) = &a.starts_with
        && !found
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with(prefix.as_str()))
    {
        return Err(format!(
            "{at}: expected a string starting with {prefix:?}, found {}",
            short(found.as_ref())
        ));
    }
    Ok(())
}

fn numbers_equal(found: Option<&Value>, want: &Value) -> bool {
    match (found.and_then(Value::as_f64), want.as_f64()) {
        (Some(a), Some(b)) => found.is_some_and(Value::is_number) && want.is_number() && a == b,
        _ => false,
    }
}

fn contains(found: Option<&Value>, want: &Value) -> bool {
    match (found, want) {
        (Some(Value::String(s)), Value::String(w)) => s.contains(w.as_str()),
        (Some(Value::Array(items)), w) => items.iter().any(|i| i == w || subset(i, w)),
        (Some(Value::Object(_)), Value::Object(_)) => subset(found.unwrap_or(&Value::Null), want),
        _ => false,
    }
}

fn subset(doc: &Value, want: &Value) -> bool {
    match (doc, want) {
        (Value::Object(d), Value::Object(w)) => w.iter().all(|(k, v)| d.get(k).is_some_and(|dv| subset(dv, v))),
        _ => doc == want,
    }
}

fn clip(v: &Value) -> String {
    let text = v.to_string();
    if text.chars().count() > 300 {
        format!("{}...", text.chars().take(300).collect::<String>())
    } else {
        text
    }
}

fn short(v: Option<&Value>) -> String {
    v.map(clip).unwrap_or_else(|| "nothing".to_string())
}

// ------------------------------------------------------------------------------------------------- variables

/// Replaces `${name}` in every string of a value. A string that is exactly one variable takes the variable's JSON
/// value; otherwise the variable is inserted as text.
pub fn substitute(value: &Value, vars: &BTreeMap<String, Value>) -> Result<Value, String> {
    Ok(match value {
        Value::String(s) => substitute_str_value(s, vars)?,
        Value::Array(a) => Value::Array(a.iter().map(|v| substitute(v, vars)).collect::<Result<_, _>>()?),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| Ok((substitute_text(k, vars)?, substitute(v, vars)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

fn substitute_str_value(s: &str, vars: &BTreeMap<String, Value>) -> Result<Value, String> {
    if let Some(name) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}'))
        && !name.contains("${")
        && !name.contains('}')
    {
        return vars
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown variable `{name}`"));
    }
    Ok(Value::String(substitute_text(s, vars)?))
}

/// Replaces `${name}` in a text; `$${` stays a literal `${`.
pub fn substitute_text(s: &str, vars: &BTreeMap<String, Value>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        if start > 0 && rest.as_bytes()[start - 1] == b'$' {
            out.push_str(&rest[..start - 1]);
            out.push_str("${");
            rest = &rest[start + 2..];
            continue;
        }
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or_else(|| format!("unclosed variable in `{s}`"))?;
        let name = &after[..end];
        let value = vars.get(name).ok_or_else(|| format!("unknown variable `{name}`"))?;
        match value {
            Value::String(text) => out.push_str(text),
            other => out.push_str(&other.to_string()),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Replaces `${name}` in a text for every variable that is known, and leaves any other `${...}` (a fake CLI's own
/// `${session_id}`, a variable not saved yet) as written.
pub fn fill_known(s: &str, vars: &BTreeMap<String, Value>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let found = after
            .find('}')
            .and_then(|end| vars.get(&after[..end]).map(|v| (end, v)));
        match found {
            Some((end, value)) => {
                match value {
                    Value::String(text) => out.push_str(text),
                    other => out.push_str(&other.to_string()),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str("${");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------------------------------------------- running

/// Where the runner finds what it needs.
#[derive(Debug, Clone)]
pub struct RunEnv {
    /// The repository root (holds `conformance/` and the v1 package).
    pub repo_root: PathBuf,
    /// The fake CLI executables (`fake-claude`, `fake-codex`), copied per scenario for process workers.
    pub fake_claude: Option<PathBuf>,
    pub fake_codex: Option<PathBuf>,
    /// Keep each scenario's working directory for inspection.
    pub keep: bool,
    /// The parent of the working directories; a temporary directory when absent.
    pub work_root: Option<PathBuf>,
}

/// The outcome of one scenario.
#[derive(Debug, Clone)]
pub struct ScenarioReport {
    pub name: String,
    pub failures: Vec<String>,
    pub elapsed: Duration,
    /// The working directory, when it was kept.
    pub workdir: Option<PathBuf>,
}

impl ScenarioReport {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

/// A lease a scripted worker holds, learnt from its claim.
#[derive(Debug, Clone)]
struct HeldLease {
    worker: String,
    job_id: String,
    run_id: String,
    token: String,
}

/// A lease that is live now: its job runs and its worker was not killed.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveLease {
    pub job_id: String,
    pub run_id: String,
    pub worker: String,
    pub lease_until_us: i64,
}

struct Runner<'a> {
    sut: &'a mut dyn Sut,
    scenario: &'a Scenario,
    /// The fake CLI copies, for `fake:<cli>` reads.
    fake_clis: BTreeMap<String, PathBuf>,
    vars: BTreeMap<String, Value>,
    tokens: BTreeMap<String, String>,
    responses: BTreeMap<String, Value>,
    seen: Vec<(String, String)>,
    held: Vec<HeldLease>,
    killed: BTreeSet<String>,
    repos: BTreeMap<String, FixtureRepo>,
}

/// Runs one scenario against a system under test.
///
/// With `KORDLET_CONFORMANCE_DRILL` set (`cargo xtask conformance --drill`), a `rust-controller` scenario runs as a
/// drill instead: [`crate::rust_controller_sut::Drill`] starts it on one controller and moves authority to the other
/// at a step boundary chosen from the seed.
pub fn run_scenario(sut: &mut dyn Sut, scenario: &Scenario, env: &RunEnv) -> ScenarioReport {
    match crate::rust_controller_sut::Drill::from_env(sut.name(), &env.repo_root, scenario) {
        Ok(None) => run_scenario_on(sut, scenario, env),
        Ok(Some(mut drill)) => {
            let mut report = run_scenario_on(&mut drill, scenario, env);
            eprintln!("{}", drill.summary());
            if !report.passed() {
                report.failures.push(drill.summary());
            }
            report
        }
        Err(e) => ScenarioReport {
            name: scenario.name.clone(),
            failures: vec![e],
            elapsed: Duration::ZERO,
            workdir: None,
        },
    }
}

fn run_scenario_on(sut: &mut dyn Sut, scenario: &Scenario, env: &RunEnv) -> ScenarioReport {
    let started = Instant::now();
    let mut failures = validate(scenario);
    let mut kept = None;
    if failures.is_empty() {
        let holder = match &env.work_root {
            Some(root) => {
                let _ = std::fs::create_dir_all(root);
                tempfile::Builder::new()
                    .prefix(&format!("{}-", scenario.name))
                    .tempdir_in(root)
            }
            None => tempfile::Builder::new()
                .prefix(&format!("kordlet-conf-{}-", scenario.name))
                .tempdir(),
        };
        match holder {
            Err(e) => failures.push(format!("cannot create a working directory: {e}")),
            Ok(dir) => {
                if let Err(f) = run_in(sut, scenario, env, dir.path()) {
                    failures.extend(f);
                }
                sut.stop();
                if env.keep {
                    kept = Some(dir.keep());
                }
            }
        }
    }
    ScenarioReport {
        name: scenario.name.clone(),
        failures,
        elapsed: started.elapsed(),
        workdir: kept,
    }
}

fn run_in(sut: &mut dyn Sut, scenario: &Scenario, env: &RunEnv, workdir: &Path) -> Result<(), Vec<String>> {
    let one = |m: String| vec![m];
    let mut fixture = scenario.fixture.clone();
    let mut vars: BTreeMap<String, Value> = BTreeMap::new();
    vars.insert("python".into(), json!(python_executable()));
    vars.insert("workdir".into(), json!(workdir.to_string_lossy()));
    // Repositories.
    let mut repos = BTreeMap::new();
    for spec in &scenario.fixture.repos {
        let repo =
            FixtureRepo::create(&workdir.join("repos"), spec).map_err(|e| one(format!("fixture repository: {e}")))?;
        vars.insert(format!("repo.{}", spec.name), json!(repo.path().to_string_lossy()));
        vars.insert(format!("origin.{}", spec.name), json!(repo.origin().to_string_lossy()));
        vars.insert(format!("head.{}", spec.name), json!(repo.head()));
        repos.insert(spec.name.clone(), repo);
    }
    if !scenario.fixture.repos.is_empty() {
        share_fixture_dir(&workdir.join("repos")).map_err(|e| one(format!("fixture repositories: {e}")))?;
    }
    // The external router.
    let mut router = None;
    if !scenario.router_script.is_empty() {
        let server = RouterServer::start(&workdir.join("router"), &scenario.router_script)
            .map_err(|e| one(format!("fake router: {e}")))?;
        vars.insert("router_url".into(), json!(server.url()));
        router = Some(server);
    }
    // Fake CLIs for process workers.
    let mut fake_clis = BTreeMap::new();
    if fixture.workers.iter().any(|w| w.kind == "process") {
        for (cli, source) in [("claude", &env.fake_claude), ("codex", &env.fake_codex)] {
            let turns: Vec<&ProviderScript> = scenario.provider_script.iter().filter(|p| p.cli == cli).collect();
            let Some(source) = source else { continue };
            let help = scenario.provider_help.get(cli).cloned().unwrap_or_default();
            let path = crate::fake_cli::claude::install_with(source, &workdir.join("bin"), cli, &turns, &help)
                .map_err(|e| one(format!("fake {cli}: {e}")))?;
            fake_clis.insert(cli.to_string(), path);
        }
    }
    // Credentials, derived from the scenario name so reruns are comparable.
    let mut tokens = BTreeMap::new();
    tokens.insert("admin".to_string(), token("admin", &scenario.name));
    for w in &fixture.workers {
        tokens.insert(
            format!("worker:{}", w.id),
            token(&format!("worker-{}", w.id), &scenario.name),
        );
    }
    for b in &fixture.brains {
        tokens.insert(
            format!("brain:{}", b.name),
            token(&format!("brain-{}", b.name), &scenario.name),
        );
    }
    let projects = fixture
        .projects
        .iter()
        .map(|(k, v)| Ok((k.clone(), substitute(v, &vars)?)))
        .collect::<Result<BTreeMap<_, _>, String>>()
        .map_err(|e| one(format!("fixture projects: {e}")))?;
    let controller = match substitute(&Value::Object(fixture.controller.clone()), &vars) {
        Ok(Value::Object(m)) => m,
        Ok(_) => Map::new(),
        Err(e) => return Err(one(format!("fixture controller: {e}"))),
    };
    fixture.runtime = Runtime {
        workdir: workdir.to_path_buf(),
        vars: vars.clone(),
        tokens: tokens.clone(),
        fake_clis,
        projects,
        controller,
    };
    let endpoints = sut.start(&fixture).map_err(|e| one(e.to_string()))?;
    vars.insert("base_url".into(), json!(endpoints.base_url));
    let mut runner = Runner {
        sut,
        scenario,
        fake_clis: fixture.runtime.fake_clis.clone(),
        vars,
        tokens,
        responses: BTreeMap::new(),
        seen: Vec::new(),
        held: Vec::new(),
        killed: BTreeSet::new(),
        repos,
    };
    let mut result = runner.run();
    drop(router);
    // A fake CLI records every run; a violated assertion or an unscripted run fails the scenario.
    let mut cli_failures = Vec::new();
    for (cli, exe) in &fixture.runtime.fake_clis {
        for (i, inv) in crate::fake_cli::claude::invocations(exe).iter().enumerate() {
            for v in &inv.violations {
                cli_failures.push(format!("fake {cli}, run {}: {v}", i + 1));
            }
        }
    }
    if !cli_failures.is_empty() {
        match &mut result {
            Ok(()) => result = Err(cli_failures),
            Err(f) => f.extend(cli_failures),
        }
    }
    result
}

/// The Python interpreter conformance uses.
pub fn python_executable() -> String {
    std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string())
}

fn token(kind: &str, scenario: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("kordlet-conformance/{kind}/{scenario}").as_bytes());
    format!("{kind}-{}", &hex::encode(digest)[..40])
}

impl Runner<'_> {
    fn run(&mut self) -> Result<(), Vec<String>> {
        // Scripted workers register first.
        let registrations: Vec<_> = self
            .scenario
            .fixture
            .workers
            .iter()
            .filter(|w| w.kind == "scripted" && w.register)
            .cloned()
            .collect();
        for w in registrations {
            let mut body = Map::new();
            body.insert("id".into(), json!(w.id));
            body.insert(
                "machine".into(),
                json!(w.machine.clone().unwrap_or_else(|| w.id.clone())),
            );
            body.insert("harnesses".into(), json!(w.harnesses));
            body.insert("projects".into(), json!(w.projects));
            body.insert("capacity".into(), json!(w.capacity));
            for (k, v) in &w.extra {
                body.insert(k.clone(), v.clone());
            }
            let req = self.request(
                &format!("worker:{}", w.id),
                "POST",
                "/api/v1/workers/register",
                Some(Value::Object(body)),
            )?;
            let resp = self.send(&req).map_err(|e| vec![e])?;
            if resp.status != 200 {
                return Err(vec![format!(
                    "registering scripted worker `{}` answered {}: {}",
                    w.id, resp.status, resp.body_text
                )]);
            }
        }
        let steps = self.scenario.steps.len();
        for (i, step) in self.scenario.steps.iter().enumerate() {
            self.sut
                .at_boundary(i, steps)
                .map_err(|e| vec![format!("before step {}: {e}", i + 1)])?;
            if let Err(e) = self.step(step).and_then(|()| self.fill_scripts()) {
                let label = step
                    .id
                    .clone()
                    .map(|id| format!("step {} ({id})", i + 1))
                    .unwrap_or(format!("step {}", i + 1));
                return Err(vec![format!("{label}: {e}")]);
            }
        }
        self.sut
            .at_boundary(steps, steps)
            .map_err(|e| vec![format!("after the last step: {e}")])?;
        let mut failures = Vec::new();
        for (i, e) in self.scenario.expects.iter().enumerate() {
            if let Err(err) = self.expect(e) {
                failures.push(format!("expect {}: {err}", i + 1));
            }
        }
        if !self.scenario.forbidden_strings.is_empty() {
            failures.extend(self.sweep());
        }
        if failures.is_empty() { Ok(()) } else { Err(failures) }
    }

    fn request(&self, role: &str, method: &str, path: &str, body: Option<Value>) -> Result<HttpRequest, Vec<String>> {
        let mut req = HttpRequest::new(method, path);
        req.body = body;
        self.authorize(&mut req, role).map_err(|e| vec![e])?;
        Ok(req)
    }

    fn authorize(&self, req: &mut HttpRequest, role: &str) -> Result<(), String> {
        let token = match role {
            "none" => return Ok(()),
            r if r.starts_with("bearer:") => r["bearer:".len()..].to_string(),
            r => self
                .tokens
                .get(r)
                .cloned()
                .ok_or_else(|| format!("no credential for role `{r}`"))?,
        };
        req.headers.push(("Authorization".into(), format!("Bearer {token}")));
        Ok(())
    }

    /// Sends a request and remembers the answer for the forbidden-string sweep and lease tracking.
    fn send(&mut self, req: &HttpRequest) -> Result<HttpResponse, String> {
        let resp = self.sut.http(req).map_err(|e| e.to_string())?;
        self.seen
            .push((format!("{} {}", req.method, req.path), resp.body_text.clone()));
        self.track(req, &resp);
        Ok(resp)
    }

    fn track(&mut self, req: &HttpRequest, resp: &HttpResponse) {
        if resp.status != 200 || req.method != "POST" {
            return;
        }
        let parts: Vec<&str> = req.path.trim_matches('/').split('/').collect();
        if parts.len() != 5 || parts[..3] != ["api", "v1", "workers"] {
            return;
        }
        let worker = parts[3].to_string();
        let Some(doc) = resp.json() else { return };
        match parts[4] {
            "claim" => {
                let job = &doc["job"];
                if let (Some(id), Some(run), Some(token)) =
                    (job["id"].as_str(), job["run_id"].as_str(), job["lease_token"].as_str())
                {
                    self.held.retain(|l| l.job_id != id);
                    self.held.push(HeldLease {
                        worker,
                        job_id: id.to_string(),
                        run_id: run.to_string(),
                        token: token.to_string(),
                    });
                }
            }
            "complete" => {
                if let Some(id) = req.body.as_ref().and_then(|b| b["job_id"].as_str()) {
                    self.held.retain(|l| l.job_id != id);
                }
            }
            _ => {}
        }
    }

    /// Writes the provider turns that take variables (`vars = true`) again with the variables known now, so the next
    /// run of a fake CLI answers with them.
    fn fill_scripts(&self) -> Result<(), String> {
        if !self.scenario.provider_script.iter().any(|p| p.vars) {
            return Ok(());
        }
        for (cli, exe) in &self.fake_clis {
            let turns: Vec<ProviderScript> = self
                .scenario
                .provider_script
                .iter()
                .filter(|p| &p.cli == cli)
                .map(|p| {
                    let mut turn = p.clone();
                    if turn.vars {
                        turn.lines = turn.lines.iter().map(|l| fill_known(l, &self.vars)).collect();
                    }
                    turn
                })
                .collect();
            crate::fake_cli::claude::rewrite_turns(exe, turns).map_err(|e| format!("fake {cli}: {e}"))?;
        }
        Ok(())
    }

    fn step(&mut self, step: &Step) -> Result<(), String> {
        if let Some(path) = &step.path {
            return self.http_step(step, path);
        }
        if let Some(d) = &step.advance_clock {
            let by = parse_duration(d)?;
            return self.advance(d, by, &step.keep_fresh);
        }
        if step.tick.is_some() {
            return self.sut.tick().map_err(|e| e.to_string());
        }
        if let Some(w) = &step.kill_worker {
            self.killed.insert(w.clone());
            let kind = self
                .scenario
                .fixture
                .workers
                .iter()
                .find(|x| &x.id == w)
                .map(|x| x.kind.as_str());
            if kind == Some("process") {
                self.sut.kill_worker(w).map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        if step.restart_controller.is_some() {
            return self.sut.restart_controller().map_err(|e| e.to_string());
        }
        if let Some(m) = &step.move_destination {
            let repo = self
                .repos
                .get_mut(&m.repo)
                .ok_or_else(|| format!("unknown repository `{}`", m.repo))?;
            let files = m
                .files
                .iter()
                .map(|(k, v)| Ok((k.clone(), substitute_text(v, &self.vars)?)))
                .collect::<Result<BTreeMap<_, _>, String>>()?;
            let head = repo
                .advance_destination(
                    m.branch.as_deref(),
                    &files,
                    m.message.as_deref().unwrap_or("Move the destination"),
                )
                .map_err(|e| e.to_string())?;
            if let Some(var) = &m.save_head {
                self.vars.insert(var.clone(), json!(head));
            }
            return Ok(());
        }
        if let Some(w) = &step.wait {
            return self.wait(w);
        }
        Err("the step has no action".to_string())
    }

    fn http_step(&mut self, step: &Step, path: &str) -> Result<(), String> {
        let method = step
            .method
            .clone()
            .unwrap_or_else(|| if step.body.is_some() { "POST" } else { "GET" }.to_string());
        let mut req = HttpRequest::new(&method, &substitute_text(path, &self.vars)?);
        if let Some(body) = &step.body {
            req.body = Some(substitute(body, &self.vars)?);
        }
        if let Some(raw) = &step.raw_body {
            req.raw_body = Some(substitute_text(raw, &self.vars)?);
        }
        for (k, v) in &step.headers {
            req.headers.push((k.clone(), substitute_text(v, &self.vars)?));
        }
        self.authorize(&mut req, step.role.as_deref().unwrap_or("admin"))?;
        let resp = self.send(&req)?;
        let want = step.status.unwrap_or(200);
        if resp.status != want {
            return Err(format!(
                "{} {} answered {} (expected {want}): {}",
                req.method,
                req.path,
                resp.status,
                resp.body_text.chars().take(400).collect::<String>()
            ));
        }
        let doc = resp.json().unwrap_or(Value::String(resp.body_text.clone()));
        for a in &step.expect {
            let a = self.substituted(a)?;
            check(&doc, &a)?;
        }
        for (var, pointer) in &step.save {
            let v = resolve(&doc, pointer).ok_or_else(|| format!("cannot save `{var}`: nothing at {pointer}"))?;
            self.vars.insert(var.clone(), v);
        }
        if let Some(id) = &step.id {
            self.responses
                .insert(id.clone(), json!({"status": resp.status, "body": doc}));
        }
        Ok(())
    }

    fn substituted(&self, a: &Assertion) -> Result<Assertion, String> {
        let sub = |v: &Option<Value>| -> Result<Option<Value>, String> {
            v.as_ref().map(|v| substitute(v, &self.vars)).transpose()
        };
        Ok(Assertion {
            pointer: substitute_text(&a.pointer, &self.vars)?,
            equals: sub(&a.equals)?,
            not_equals: sub(&a.not_equals)?,
            exists: a.exists,
            contains: sub(&a.contains)?,
            not_contains: sub(&a.not_contains)?,
            len: a.len,
            one_of: a
                .one_of
                .as_ref()
                .map(|o| {
                    o.iter()
                        .map(|v| substitute(v, &self.vars))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?,
            gte: a.gte,
            lte: a.lte,
            starts_with: a
                .starts_with
                .as_ref()
                .map(|s| substitute_text(s, &self.vars))
                .transpose()?,
        })
    }

    fn get_doc(&mut self, role: &str, path: &str) -> Result<(u16, Value), String> {
        // `fake:<cli>`: the runs a fake CLI logged so far (D-4), as an array, read from disk rather than the API.
        if let Some(cli) = path.strip_prefix("fake:") {
            let exe = self
                .fake_clis
                .get(cli)
                .ok_or_else(|| format!("`{path}`: no fake `{cli}` runs in this scenario"))?;
            let runs = crate::fake_cli::claude::invocations(exe);
            return Ok((200, serde_json::to_value(runs).unwrap_or(Value::Null)));
        }
        let mut req = HttpRequest::new("GET", &substitute_text(path, &self.vars)?);
        self.authorize(&mut req, role)?;
        let resp = self.send(&req)?;
        let doc = resp.json().unwrap_or(Value::String(resp.body_text.clone()));
        Ok((resp.status, doc))
    }

    fn wait(&mut self, w: &Wait) -> Result<(), String> {
        let timeout = match &w.timeout {
            Some(t) => parse_duration(t)?,
            None => Duration::from_secs(60),
        };
        let deadline = Instant::now() + timeout;
        let role = w.role.clone().unwrap_or_else(|| "admin".to_string());
        loop {
            let (status, doc) = self.get_doc(&role, &w.get)?;
            let mut last = None;
            if status != 200 {
                last = Some(format!("GET {} answered {status}", w.get));
            } else {
                for a in &w.until {
                    let a = self.substituted(a)?;
                    if let Err(e) = check(&doc, &a) {
                        last = Some(e);
                        break;
                    }
                }
            }
            match last {
                None => return Ok(()),
                Some(e) if Instant::now() >= deadline => {
                    return Err(format!(
                        "waited {} for {}: {e}",
                        w.timeout.as_deref().unwrap_or("60s"),
                        w.get
                    ));
                }
                Some(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    fn expect(&mut self, e: &Expect) -> Result<(), String> {
        let a = self.substituted(&e.assertion())?;
        let doc = if let Some(step) = &e.step {
            self.responses
                .get(step)
                .map(|r| r["body"].clone())
                .ok_or_else(|| format!("step `{step}` has no recorded response"))?
        } else {
            let path = e.get.clone().unwrap_or_default();
            let (status, doc) = self.get_doc(e.role.as_deref().unwrap_or("admin"), &path)?;
            let want = e.status.unwrap_or(200);
            if status != want {
                return Err(format!("GET {path} answered {status} (expected {want})"));
            }
            doc
        };
        check(&doc, &a)
    }

    /// The leases that are live now, read through the API.
    fn live_leases(&mut self) -> Result<Vec<LiveLease>, String> {
        let (status, snapshot) = self.get_doc("admin", "/api/v1/snapshot")?;
        if status != 200 {
            return Err(format!("cannot read the snapshot to check for live leases ({status})"));
        }
        if snapshot["queue"]["running"].as_i64() == Some(0) {
            return Ok(Vec::new());
        }
        let mut run_ids: BTreeSet<String> = snapshot["runs"]
            .as_array()
            .map(|runs| runs.iter().filter_map(|r| r["id"].as_str().map(String::from)).collect())
            .unwrap_or_default();
        run_ids.extend(self.held.iter().map(|l| l.run_id.clone()));
        let now = self.sut.now_us();
        let mut live = Vec::new();
        for run in run_ids {
            let (status, doc) = self.get_doc("admin", &format!("/api/v1/runs/{run}"))?;
            if status != 200 {
                continue;
            }
            for job in doc["jobs"].as_array().into_iter().flatten() {
                let worker = job["worker_id"].as_str().unwrap_or_default().to_string();
                let until = job["lease_until"].as_f64().map(|s| (s * 1e6) as i64).unwrap_or(0);
                if job["status"] == "running" && until > now && !self.killed.contains(&worker) {
                    live.push(LiveLease {
                        job_id: job["id"].as_str().unwrap_or_default().to_string(),
                        run_id: run.clone(),
                        worker,
                        lease_until_us: until,
                    });
                }
            }
        }
        Ok(live)
    }

    /// Renews every live lease: scripted workers heartbeat through the runner; for a process worker the runner
    /// waits until the worker's own heartbeat renewed it.
    fn heartbeat(&mut self, live: &[LiveLease]) -> Result<(), String> {
        for lease in live {
            let kind = self
                .scenario
                .fixture
                .workers
                .iter()
                .find(|w| w.id == lease.worker)
                .map(|w| w.kind.clone())
                .unwrap_or_default();
            if kind == "process" {
                self.await_process_heartbeat(lease)?;
                continue;
            }
            let held = self
                .held
                .iter()
                .find(|h| h.job_id == lease.job_id)
                .cloned()
                .ok_or_else(|| format!("live lease of job {} has no token the runner saw", lease.job_id))?;
            let body = json!({"job_id": held.job_id, "lease_token": held.token});
            let req = self
                .request(
                    &format!("worker:{}", held.worker),
                    "POST",
                    &format!("/api/v1/workers/{}/heartbeat", held.worker),
                    Some(body),
                )
                .map_err(|e| e.join("; "))?;
            let resp = self.send(&req)?;
            if resp.status != 200 {
                return Err(format!(
                    "heartbeat for job {} answered {}: {}",
                    held.job_id, resp.status, resp.body_text
                ));
            }
        }
        Ok(())
    }

    fn await_process_heartbeat(&mut self, lease: &LiveLease) -> Result<(), String> {
        let deadline = Instant::now() + HEARTBEAT_WAIT;
        loop {
            let (_, doc) = self.get_doc("admin", &format!("/api/v1/runs/{}", lease.run_id))?;
            let job = doc["jobs"]
                .as_array()
                .and_then(|jobs| jobs.iter().find(|j| j["id"] == lease.job_id.as_str()).cloned())
                .unwrap_or(Value::Null);
            let until = job["lease_until"].as_f64().map(|s| (s * 1e6) as i64).unwrap_or(0);
            let renewed = until - self.sut.now_us() > 75_000_000;
            if job["status"] != "running" || renewed {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "worker {} did not heartbeat job {} between clock steps",
                    lease.worker, lease.job_id
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// A heartbeat without a job: the worker is polling and stays fresh.
    fn poll(&mut self, worker: &str) -> Result<(), String> {
        let path = format!("/api/v1/workers/{worker}/heartbeat");
        let req = self
            .request(&format!("worker:{worker}"), "POST", &path, Some(json!({})))
            .map_err(|e| e.join("; "))?;
        let resp = self.send(&req)?;
        if resp.status != 200 {
            return Err(format!(
                "heartbeat of worker {worker} answered {}: {}",
                resp.status, resp.body_text
            ));
        }
        Ok(())
    }

    fn advance(&mut self, text: &str, by: Duration, keep_fresh: &[String]) -> Result<(), String> {
        let live = self.live_leases()?;
        if live.is_empty() && keep_fresh.is_empty() {
            return self.sut.advance_clock(by).map_err(|e| e.to_string());
        }
        if !live.is_empty() && by > MAX_STEPPED_ADVANCE {
            let l = &live[0];
            return Err(format!(
                "advance_clock {text} jumps over the live lease of job {} held by worker {}: while a lease is live the \
                 clock advances in steps of at most {}s with a heartbeat between steps, for at most {}s in one step; \
                 complete the job or kill_worker first",
                l.job_id,
                l.worker,
                MAX_CLOCK_STEP.as_secs(),
                MAX_STEPPED_ADVANCE.as_secs()
            ));
        }
        let mut left = by;
        let mut live = live;
        while !left.is_zero() {
            self.heartbeat(&live)?;
            let chunk = left.min(MAX_CLOCK_STEP);
            self.sut.advance_clock(chunk).map_err(|e| e.to_string())?;
            left -= chunk;
            for w in keep_fresh {
                self.poll(w)?;
            }
            live = if live.is_empty() { live } else { self.live_leases()? };
        }
        self.heartbeat(&live)
    }

    /// Looks for every forbidden string in the responses, in state read through the API and in the state files.
    fn sweep(&mut self) -> Vec<String> {
        let mut extra = Vec::new();
        if let Ok((_, snap)) = self.get_doc("admin", "/api/v1/snapshot") {
            let runs: Vec<String> = snap["runs"]
                .as_array()
                .map(|r| r.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect())
                .unwrap_or_default();
            for run in runs {
                let _ = self.get_doc("admin", &format!("/api/v1/runs/{run}"));
            }
            let _ = self.get_doc("admin", "/api/v1/events?after=0");
            let _ = self.get_doc("admin", "/api/v1/board");
            let _ = self.get_doc("admin", "/api/v1/live");
        }
        let mut failures = Vec::new();
        for (i, canary) in self.scenario.forbidden_strings.iter().enumerate() {
            let n = i + 1;
            for (label, body) in &self.seen {
                if body.contains(canary.as_str()) || json_escaped_contains(body, canary) {
                    failures.push(format!("forbidden string {n} appears in the response to {label}"));
                    break;
                }
            }
            for dir in self.sut.state_dirs() {
                if let Some(file) = find_in_state(&dir, canary.as_bytes()) {
                    failures.push(format!("forbidden string {n} appears in state file {}", file.display()));
                }
            }
        }
        extra.append(&mut failures);
        extra
    }
}

fn json_escaped_contains(body: &str, needle: &str) -> bool {
    let escaped = serde_json::to_string(needle).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    escaped != needle && body.contains(escaped)
}

/// The first file under `dir` whose bytes contain `needle`.
pub fn find_in_files(dir: &Path, needle: &[u8]) -> Option<PathBuf> {
    find_skipping(dir, needle, &[])
}

/// [`find_in_files`] over a controller's state directory, leaving out the v1 program tree a flip pins there for a
/// handback (`kordlet_compat_v1::flip::PINNED_SOURCE` and the copy it is built in): that is v1's source code, not
/// state the controller wrote, and its own text (a docstring, a fixture name) is no import of a forbidden value.
pub fn find_in_state(dir: &Path, needle: &[u8]) -> Option<PathBuf> {
    let pinned = dir.join(kordlet_compat_v1::flip::PINNED_SOURCE);
    let building = dir.join(format!("{}.building", kordlet_compat_v1::flip::PINNED_SOURCE));
    find_skipping(dir, needle, &[pinned, building])
}

fn find_skipping(dir: &Path, needle: &[u8], skip: &[PathBuf]) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if skip.contains(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            if let Some(found) = find_skipping(&path, needle, skip) {
                return Some(found);
            }
        } else if meta.is_file()
            && meta.len() < 256 * 1024 * 1024
            && let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(needle.len().max(1)).any(|w| w == needle)
        {
            return Some(path);
        }
    }
    None
}

// ------------------------------------------------------------------------------------------------- inventory

/// One v1 test and what became of it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryEntry {
    /// `tests/<file>.py::<test name>`.
    pub test: String,
    /// The scenarios that cover it.
    #[serde(default)]
    pub scenarios: Vec<String>,
    /// Why it has no scenario in this area.
    #[serde(default)]
    pub dropped: Option<String>,
}

/// `conformance/inventory/<area>.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub area: String,
    #[serde(rename = "test")]
    pub tests: Vec<InventoryEntry>,
}

/// Checks an inventory against the area's scenarios: every entry names existing scenarios or a reason, and every
/// test a scenario says it covers is listed with that scenario.
pub fn check_inventory(inventory: &Inventory, scenarios: &[Scenario]) -> Vec<String> {
    let mut problems = Vec::new();
    let names: BTreeSet<&str> = scenarios.iter().map(|s| s.name.as_str()).collect();
    let mut listed = BTreeMap::new();
    for e in &inventory.tests {
        if e.scenarios.is_empty() == e.dropped.is_none() {
            problems.push(format!(
                "inventory `{}`: name scenarios or a reason it was dropped, not both",
                e.test
            ));
        }
        for s in &e.scenarios {
            if !names.contains(s.as_str()) {
                problems.push(format!("inventory `{}`: unknown scenario `{s}`", e.test));
            }
        }
        if listed.insert(e.test.clone(), e).is_some() {
            problems.push(format!("inventory lists `{}` twice", e.test));
        }
    }
    for s in scenarios {
        // Entries under `swarmhub/` name v1 code that no v1 test exercises directly; only tests are inventoried.
        for t in s.covers.iter().filter(|t| t.starts_with("tests/")) {
            match listed.get(t) {
                Some(e) if e.scenarios.contains(&s.name) => {}
                _ => problems.push(format!(
                    "{}: covers `{t}`, which the inventory does not map to it",
                    s.name
                )),
            }
        }
    }
    problems
}

/// Opens the fixture repositories directory to other users (mode 0755), whatever the runner's umask: it is shared
/// fixture data, and a scenario relies on exactly that (`unsafe-worker-enrollment-is-refused-at-startup` keeps a
/// worker's state there to see it refused as readable by others). Under a Kordlet job's umask 077 it would be private.
fn share_fixture_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
#[cfg(test)]
mod tests {

    // The fixture repositories directory is readable by others even when the runner's umask made it private.
    #[cfg(unix)]
    #[test]
    fn the_fixture_repositories_directory_is_shared_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let repos = dir.path().join("repos");
        std::fs::create_dir(&repos).expect("repos");
        std::fs::set_permissions(&repos, std::fs::Permissions::from_mode(0o700)).expect("private");
        share_fixture_dir(&repos).expect("shared");
        let mode = std::fs::metadata(&repos).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
    use super::*;

    // The state scan leaves out the v1 program tree a flip pins into the data directory (and the copy it is built
    // in), and still finds a forbidden value anywhere else, a sibling of the pinned tree included.
    #[test]
    fn the_state_scan_skips_the_pinned_v1_program_tree_only() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let pinned = data.join(kordlet_compat_v1::flip::PINNED_SOURCE).join("scripts");
        let building = data.join(format!("{}.building", kordlet_compat_v1::flip::PINNED_SOURCE));
        std::fs::create_dir_all(&pinned).unwrap();
        std::fs::create_dir_all(&building).unwrap();
        std::fs::write(pinned.join("merge.py"), "\"\"\"Never execute from model text.\"\"\"").unwrap();
        std::fs::write(building.join("x.py"), "Never execute").unwrap();
        assert!(
            find_in_files(data, b"Never execute").is_some(),
            "the plain scan sees everything"
        );
        assert_eq!(find_in_state(data, b"Never execute"), None);
        let beside = data.join("v1-handback").join("state.json");
        std::fs::write(&beside, "Never execute").unwrap();
        assert_eq!(find_in_state(data, b"Never execute"), Some(beside));
    }

    #[test]
    fn extended_pointers_map_and_filter() {
        let doc = json!({"jobs": [{"stage": "plan", "attempt": 1}, {"stage": "implement", "attempt": 2}, {"stage": "implement", "attempt": 3}]});
        assert_eq!(
            resolve(&doc, "/jobs/*/stage"),
            Some(json!(["plan", "implement", "implement"]))
        );
        assert_eq!(resolve(&doc, "/jobs/[stage=implement]/attempt"), Some(json!([2, 3])));
        assert_eq!(resolve(&doc, "/jobs/-1/attempt"), Some(json!(3)));
        assert_eq!(resolve(&doc, "/jobs/[attempt=2]/stage"), Some(json!(["implement"])));
        assert_eq!(resolve(&doc, "/jobs/[stage=implement]/1/attempt"), Some(json!(3)));
        assert_eq!(resolve(&doc, "/jobs/[stage=implement]/-1/attempt"), Some(json!(3)));
        assert_eq!(resolve(&doc, "/jobs/[stage=implement]/*/attempt"), Some(json!([2, 3])));
        assert_eq!(resolve(&doc, "/missing"), None);
    }

    #[test]
    fn assertions_report_what_differed() {
        let doc = json!({"status": "blocked", "summary": "Worker lease expired", "n": 2, "list": [{"a": 1, "b": 2}]});
        let ok = |a: Assertion| check(&doc, &a);
        assert!(
            ok(Assertion {
                pointer: "/status".into(),
                equals: Some(json!("blocked")),
                ..Default::default()
            })
            .is_ok()
        );
        let err = ok(Assertion {
            pointer: "/status".into(),
            equals: Some(json!("failed")),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            err.contains("expected \"failed\"") && err.contains("\"blocked\""),
            "{err}"
        );
        assert!(
            ok(Assertion {
                pointer: "/summary".into(),
                contains: Some(json!("lease")),
                ..Default::default()
            })
            .is_ok()
        );
        assert!(
            ok(Assertion {
                pointer: "/list".into(),
                contains: Some(json!({"a": 1})),
                ..Default::default()
            })
            .is_ok()
        );
        assert!(
            ok(Assertion {
                pointer: "/n".into(),
                gte: Some(2.0),
                lte: Some(2.0),
                ..Default::default()
            })
            .is_ok()
        );
        assert!(
            ok(Assertion {
                pointer: "/n".into(),
                equals: Some(json!(2.0)),
                ..Default::default()
            })
            .is_ok()
        );
        assert!(
            ok(Assertion {
                pointer: "/gone".into(),
                exists: Some(false),
                ..Default::default()
            })
            .is_ok()
        );
        assert!(
            ok(Assertion {
                pointer: "/list".into(),
                len: Some(2),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn variables_substitute_as_values_and_as_text() {
        let mut vars = BTreeMap::new();
        vars.insert("run".to_string(), json!("run-1"));
        vars.insert("n".to_string(), json!(3));
        let v = substitute(
            &json!({"id": "${run}", "path": "/runs/${run}/x", "n": "${n}", "lit": "$${run}"}),
            &vars,
        )
        .expect("ok");
        assert_eq!(
            v,
            json!({"id": "run-1", "path": "/runs/run-1/x", "n": 3, "lit": "${run}"})
        );
        assert!(substitute(&json!("${missing}"), &vars).is_err());
    }

    // A provider turn that takes variables fills the known ones and leaves the fake's own and unknown ones alone.
    #[test]
    fn provider_lines_fill_only_known_variables() {
        let mut vars = BTreeMap::new();
        vars.insert("run".to_string(), json!("run-1"));
        vars.insert("n".to_string(), json!(3));
        assert_eq!(
            fill_known(
                r#"{"ref":"codex/kordlet/${run}","n":${n},"s":"${session_id}","x":"${later}"}"#,
                &vars
            ),
            r#"{"ref":"codex/kordlet/run-1","n":3,"s":"${session_id}","x":"${later}"}"#
        );
        assert_eq!(fill_known("${run", &vars), "${run", "an unclosed name stays");
    }

    #[test]
    fn validation_catches_authoring_mistakes() {
        let text = r#"
name = "x"
area = "core"
description = "d"
covers = ["tests/test_a.py::test_b"]
memory_steps = [2, 5]
[[fixture.workers]]
id = "worker-1"
[[step]]
path = "/api/v1/snapshot"
tick = true
[[step]]
as = "worker:nobody"
path = "/api/v1/snapshot"
[[expect]]
step = "missing"
equals = 1
"#;
        let s = parse(text, Path::new("conformance/scenarios/core/x.toml")).expect("parses");
        let problems = validate(&s).join("\n");
        assert!(problems.contains("exactly one action"), "{problems}");
        assert!(problems.contains("unknown role"), "{problems}");
        assert!(problems.contains("unknown step"), "{problems}");
        assert!(problems.contains("memory_steps [2, 5]"), "{problems}");
    }
}
