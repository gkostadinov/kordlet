//! The trusted command stage: checks that run outside the model loop.
//!
//! Only argv from the worker's local project enrollment ever runs, and only when the controller's copy matches it
//! exactly; model text supplies no argv. `@adapter:<name>` expands through the local adapter registry and accepts no
//! dynamic arguments; `@python` resolves to the dependency or runtime Python. Each command is a live `command` entry;
//! the result carries an exact receipt (`argv`, `returncode`, `duration_s`, `error`) and a bounded redacted tail. A
//! non-zero exit fails the stage, so a test runner that collected nothing (pytest exit 5) is a failure; so is a known
//! runner that exits 0 while its own summary says it collected zero tests ([`Collected`], `env.zero_tests_collected`);
//! and a test run that changed tracked source is not a verified snapshot.
//!
//! The merge and deploy stages share [`enrolled`], [`run_commands`] and [`destination_moved`]; their own proofs
//! (merge receipts, health checks) belong to their stage modules.
//!
//! Ported from `swarmhub/worker.py:1294-1323` (expansion and resolution), `1358-1393` (runner and dependencies),
//! `1395-1615` (`_command_stage`) and `1617-1650` (`_destination_moved`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kordlet_secrets::redact::redact_with;
use kordlet_targets::worktree::checkout::Git;
use kordlet_targets::worktree::deps::{self, CommandExec, CommandOutcome, CommandRequest, DependencyError, ExecError};
use kordlet_types::Clock;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::identifier_ok;
use crate::preflight::PreflightResult;
use crate::run_loop::{Job, JobCtx, JobResult};
use crate::transcript_buf::{CommandFeed, Emit};

/// The longest a stage's commands may run together (v1: `min(14400, max(1, timeout_s))`).
pub const MAX_STAGE_TIMEOUT_S: f64 = 14_400.0;
/// Result tail lines kept per failed command.
const TAIL_LINES: usize = 12;

/// Registration point. The test stage needs the job's prepared checkout, local enrollment and runtime, which the job
/// executor supplies through [`run_test_stage`]; called without them it refuses.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let _ = ctx;
    StageError::config(&format!(
        "The {} stage runs only through the job executor with a prepared checkout",
        if job.stage.is_empty() { "command" } else { &job.stage }
    ))
    .to_result(None, &[])
}

/// v1's `WorkerError`: a message, a reason code and a category.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct StageError {
    pub message: String,
    pub reason: String,
    pub category: String,
}

impl StageError {
    pub fn new(message: &str, reason: &str, category: &str) -> Self {
        StageError {
            message: message.to_string(),
            reason: reason.to_string(),
            category: category.to_string(),
        }
    }

    /// v1's default: `authority_required` in `configuration`.
    pub fn config(message: &str) -> Self {
        StageError::new(message, "authority_required", "configuration")
    }

    pub fn integrity(message: &str, reason: &str) -> Self {
        StageError::new(message, reason, "integrity")
    }

    /// The failed result (v1 `_failure_result`): redacted summary, the reason as the error, no code repair.
    pub fn to_result(&self, runtime: Option<&PreflightResult>, secrets: &[&str]) -> JobResult {
        let mut data = Map::new();
        data.insert(
            "failure".into(),
            json!({"category": self.category, "reason": self.reason, "repair_code": false}),
        );
        if let Some(runtime) = runtime {
            data.insert("runtime".into(), runtime.public());
        }
        let mut result = JobResult::failure(&clip(&redact_with(&self.message, secrets), 2000), &self.reason);
        result.extra.insert("data".into(), Value::Object(data));
        result
    }
}

fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Validates a list of argv arrays (v1 `config.commands`): at most 30, each non-empty with at most 100 non-empty
/// arguments of at most 8192 characters and no NUL.
pub fn commands(value: &Value) -> Result<Vec<Vec<String>>, StageError> {
    let Some(list) = value.as_array().filter(|l| l.len() <= 30) else {
        return Err(StageError::config("Commands must be an array of argument arrays"));
    };
    let mut out = Vec::new();
    for cmd in list {
        let argv: Option<Vec<String>> = cmd
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 100)
            .and_then(|a| {
                a.iter()
                    .map(|arg| {
                        arg.as_str()
                            .filter(|s| !s.is_empty() && !s.contains('\0') && s.chars().count() <= 8192)
                            .map(str::to_string)
                    })
                    .collect()
            });
        out.push(argv.ok_or_else(|| StageError::config("Each command must be a nonempty argv array"))?);
    }
    Ok(out)
}

/// Resolves only an exact enrolled command: `@adapter:<name>` expands through the local registry (v1
/// `_expand_command`).
pub fn expand_command(logical: &[String], local: &Value) -> Result<Vec<String>, StageError> {
    commands(&json!([logical]))?;
    let Some(adapter) = logical[0].strip_prefix("@adapter:") else {
        return Ok(logical.to_vec());
    };
    if logical.len() != 1 {
        return Err(StageError::config(
            "Trusted command adapter accepts no dynamic arguments",
        ));
    }
    if !identifier_ok(adapter) {
        return Err(StageError::config("Invalid command adapter"));
    }
    let entry = local
        .get("command_adapters")
        .and_then(Value::as_object)
        .and_then(|registry| registry.get(adapter));
    let Some(entry) = entry else {
        return Err(StageError::config(
            "Trusted command adapter is not enrolled on this worker",
        ));
    };
    let argv = commands(&json!([entry]))?.remove(0);
    if argv[0].starts_with('@') && argv[0] != "@python" {
        return Err(StageError::config("Trusted command adapters may not recurse"));
    }
    Ok(argv)
}

/// The executable argv of an enrolled command (v1 `_resolve_command`).
pub fn resolve_command(
    logical: &[String],
    local: &Value,
    runtime: Option<&PreflightResult>,
    dependency_python: Option<&str>,
) -> Result<Vec<String>, StageError> {
    let argv = expand_command(logical, local)?;
    let ready = runtime.filter(|r| r.ready);
    if argv[0] == "@python" {
        let selected = ready
            .and_then(|r| r.tools.get("python"))
            .and_then(|p| p.first())
            .map(String::as_str);
        let python = deps::console_python(dependency_python.or(selected));
        return Ok(std::iter::once(python).chain(argv[1..].iter().cloned()).collect());
    }
    if argv[0].starts_with('@') {
        return Err(StageError::config("Unknown trusted command marker"));
    }
    let path = Path::new(&argv[0]);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(python) = dependency_python
        && !path.is_absolute()
        && matches!(name.as_str(), "python" | "python3" | "pytest")
    {
        let mut out = vec![python.to_string()];
        if name == "pytest" {
            out.extend(["-m".to_string(), "pytest".to_string()]);
        }
        out.extend(argv[1..].iter().cloned());
        return Ok(out);
    }
    if let Some(runtime) = ready {
        return runtime
            .command(&argv)
            .map_err(|e| StageError::new(&e.reason, &e.reason, &e.category));
    }
    deps::resolve_command(&argv, cfg!(windows), std::env::var_os("PATH").as_deref())
        .map_err(|e| StageError::new(&e.message, &e.reason, "dependency"))
}

/// The enrolled commands of a stage, when the controller's copy matches the local enrollment exactly.
pub fn enrolled(stage: &str, local: &Value, remote: &Value) -> Result<Vec<Vec<String>>, StageError> {
    let key = match stage {
        "test" => "test_commands",
        "deploy" => "deploy_commands",
        "merge" => "merge_commands",
        _ => return Err(StageError::config("Unknown trusted command stage")),
    };
    let expected = commands(local.get(key).unwrap_or(&json!([])))?;
    if expected.is_empty() || remote.get(key) != Some(&json!(expected)) {
        return Err(StageError::config(
            "Controller commands do not exactly match the local project enrollment",
        ));
    }
    Ok(expected)
}

/// Everything a command stage runs with; the job executor builds it.
pub struct StageInput<'a> {
    /// The job as the controller sent it.
    pub job: &'a Value,
    /// The local project enrollment (`root`, commands, adapters, flags).
    pub local: &'a Value,
    /// The job's checkout.
    pub cwd: &'a Path,
    pub git: &'a Git,
    pub exec: &'a dyn CommandExec,
    /// Worker-owned command variables (`evidence::command_environment`) plus a ready runtime's `PATH`.
    pub env: Vec<(String, String)>,
    pub runtime: Option<&'a PreflightResult>,
    pub emit: Emit,
    pub clock: Arc<dyn Clock>,
    pub secrets: Vec<String>,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

impl StageInput<'_> {
    fn refs(&self) -> Vec<&str> {
        self.secrets.iter().map(String::as_str).collect()
    }

    fn stage(&self) -> &str {
        self.job.get("stage").and_then(Value::as_str).unwrap_or_default()
    }
}

/// Where dependency setup may run and keep its cache.
pub struct DependencyScope<'a> {
    /// The worker's worktree directory.
    pub worktrees: &'a Path,
    /// The worker's dependency cache (`<state>/dependency-cache`).
    pub cache: &'a Path,
    /// The checkout is a worktree of the owner's checkout that this worker created.
    pub owner_worktree: bool,
    /// The project's own package-manager caches, when the job's trusted commands run under Kordlet's OS profile
    /// (`deps::Prepare::tools`); `None` keeps v1's, inside `cache`.
    pub tools: Option<&'a Path>,
}

/// Installs declared dependencies when both the controller and the local enrollment allow it (v1
/// `_prepare_dependencies`). `Ok(None)` when setup is not requested; the receipt's `python` is returned separately.
pub fn prepare_dependencies(
    input: &StageInput<'_>,
    scope: &DependencyScope<'_>,
) -> Result<Option<(Value, Option<String>)>, DependencyError> {
    let stage = input.stage();
    if stage != "implement" && stage != "test" {
        return Ok(None);
    }
    let remote = input.job.pointer("/project_config/auto_install_dependencies") == Some(&Value::Bool(true));
    let managed = input.local.get("managed") == Some(&Value::Bool(true));
    let allowed = input
        .local
        .get("auto_install_dependencies")
        .map_or(managed, |v| v == &Value::Bool(true));
    if !remote {
        return Ok(None);
    }
    if !allowed {
        return Err(DependencyError::new(
            "dependency_not_authorized",
            "Automatic dependency setup is not enrolled on this worker",
        ));
    }
    let cwd = deps::resolve(input.cwd);
    let root = deps::resolve(Path::new(
        input.local.get("root").and_then(Value::as_str).unwrap_or_default(),
    ));
    if !(cwd.starts_with(deps::resolve(scope.worktrees)) || scope.owner_worktree) || cwd == root {
        return Err(DependencyError::new(
            "dependency_scope",
            "Dependency setup may only use this worker's isolated job directory",
        ));
    }
    let mut trusted = Vec::new();
    for argv in commands(input.local.get("test_commands").unwrap_or(&json!([]))).map_err(dep_config)? {
        trusted.push(expand_command(&argv, input.local).map_err(dep_config)?);
    }
    let ready = input.runtime.filter(|r| r.ready);
    let resolver = ready.map(crate::preflight::resolver);
    let emit = input.emit.clone();
    let opts = deps::Prepare {
        warm_npm: warm_npm(input.job, ready),
        exec: input.exec,
        cancelled: input.cancelled,
        emit: &move |kind, data| emit(kind, data),
        env: input.env.clone(),
        secrets: input.secrets.clone(),
        command_resolver: resolver.as_ref().map(|r| r as &deps::Resolver<'_>),
        python_executable: ready
            .and_then(|r| r.tools.get("python"))
            .and_then(|p| p.first())
            .cloned(),
        tools: scope.tools.map(Path::to_path_buf),
    };
    let mut receipt = deps::prepare(input.cwd, &trusted, scope.cache, &opts)?;
    let python = receipt
        .as_object_mut()
        .and_then(|m| m.remove("python"))
        .and_then(|p| p.as_str().map(str::to_string));
    Ok(Some((receipt, python)))
}

/// `WarmWorktrees` (the claim reply's `warm_worktrees`): the toolchain that keys the dependency cache's npm trees,
/// from the ready runtime's Node and npm versions, npm CLI and architecture. `None`, so setup is v1's, when the claim
/// did not turn warm worktrees on or the runtime does not name all of them.
pub fn warm_npm(
    job: &Value,
    runtime: Option<&PreflightResult>,
) -> Option<kordlet_targets::worktree::cache::NpmToolchain> {
    if job.get("warm_worktrees") != Some(&Value::Bool(true)) {
        return None;
    }
    let runtime = runtime.filter(|r| r.ready)?;
    let version = |name: &str| {
        runtime
            .versions
            .get(name)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Some(kordlet_targets::worktree::cache::NpmToolchain {
        node: version("node")?,
        npm: version("npm")?,
        npm_path: runtime.tools.get("npm").and_then(|argv| argv.last()).cloned()?,
        platform: kordlet_targets::worktree::cache::platform(&version("arch")?),
    })
}

fn dep_config(e: StageError) -> DependencyError {
    DependencyError::new(&e.reason, &e.message)
}

/// The result of a dependency failure (v1 `execute`'s `DependencyError` branch).
pub fn dependency_failure(error: &DependencyError, runtime: Option<&PreflightResult>, secrets: &[&str]) -> JobResult {
    let mut result = JobResult::failure(&clip(&redact_with(&error.message, secrets), 4000), &error.reason);
    let mut data = Map::new();
    data.insert(
        "failure".into(),
        json!({"category": "dependency", "reason": error.reason, "message": "Declared dependency setup did not complete"}),
    );
    if let Some(runtime) = runtime {
        data.insert("runtime".into(), runtime.public());
    }
    result.extra.insert("data".into(), Value::Object(data));
    result
}

/// A new successful result with an empty command receipt.
pub fn new_result() -> JobResult {
    let mut extra = Map::new();
    extra.insert("data".into(), json!({"commands": []}));
    JobResult {
        ok: true,
        summary: String::new(),
        extra,
    }
}

fn data(result: &mut JobResult) -> &mut Map<String, Value> {
    let entry = result.extra.entry("data").or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().expect("data is an object")
}

fn push_command(result: &mut JobResult, record: Value) {
    let d = data(result);
    match d.get_mut("commands").and_then(Value::as_array_mut) {
        Some(list) => list.push(record),
        None => {
            d.insert("commands".into(), json!([record]));
        }
    }
}

fn feed_id(job: &str, stage: &str, index: usize, now_us: i64) -> String {
    let digest = Sha256::digest(format!("{job}\0{stage}\0{index}\0{now_us}").as_bytes());
    hex::encode(digest)[..20].to_string()
}

fn capitalized(stage: &str) -> String {
    let mut chars = stage.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}

/// The reason a run that collected no tests reports, and its failure code (`env.zero_tests_collected`).
pub const ZERO_TESTS_REASON: &str = "zero_tests_collected";
pub const ZERO_TESTS_CODE: &str = "env.zero_tests_collected";

/// How many tests a command's output says its test runner collected, read line by line from the runners whose
/// summary lines are known: libtest (`cargo test`: `running N tests`), nextest (`Starting N tests across`), pytest
/// (`collected N items`, `/ N selected`, `no tests ran`), unittest (`Ran N tests in`), `node --test` (`# tests N`,
/// `ℹ tests N`), Jest (`Tests: ... N total`, `No tests found, exiting with code 0`), Vitest (`Tests  N passed (N)`,
/// `No test files found, exiting with code 0`), `go test` (`ok  \t<pkg>`, `[no tests to run]`, `[no test files]`)
/// and XCTest, xcodebuild and Swift Testing (`Executed N tests`, `Test run with N tests`). A command whose output
/// names none of them is not read at all ([`Collected::zero`] is `false`), so a project whose checks are not one of
/// these runners is judged exactly as before. Counts add up over the whole output: a workspace whose doc tests
/// collect nothing beside unit tests that ran is not zero. Nor is output in which some runner, known or not, reports
/// tests that passed in a summary of the form `N passed`, `N passing`, `N tests passed` or `N ok` with N above zero
/// (`4 passed in 0.10s` from `pytest -q`, `5 passing` from mocha), as a command that runs two runners prints. Lines are
/// read without terminal colours.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Collected {
    /// Some runner's summary line was seen.
    pub recognised: bool,
    /// The tests those lines say were collected.
    pub total: u64,
    /// Some line, of any runner, is a summary of tests that passed (`N passed`, `N passing`, `N tests passed`, `N ok`).
    pub passed: bool,
}

impl Collected {
    /// Reads one line of output.
    pub fn line(&mut self, raw: &str) {
        let plain = strip_colours(raw);
        self.passed |= passed_summary(&plain);
        // `go test` writes its package lines with tabs: `ok  \t<pkg>\t0.1s` and `?   \t<pkg>\t[no test files]`.
        if plain.starts_with("ok  \t") || plain.starts_with("ok \t") {
            self.recognised = true;
            if !plain.contains("[no tests to run]") {
                self.total += 1;
            }
            return;
        }
        if plain.starts_with("?   \t") && plain.contains("[no test files]") {
            self.recognised = true;
            return;
        }
        let text = plain
            .trim()
            .trim_start_matches(['✔', '✓', '✗', '✘', '◇', '▶', '⏵', '•'])
            .trim_matches('=')
            .trim();
        let lower = text.to_lowercase();
        let words: Vec<&str> = lower.split_whitespace().collect();
        let number = |i: usize| words.get(i).and_then(|w| w.trim_end_matches(',').parse::<u64>().ok());
        let tests_word = |i: usize| words.get(i).is_some_and(|w| matches!(*w, "test" | "tests"));
        let mut count = |n: u64| {
            self.recognised = true;
            self.total = self.total.saturating_add(n);
        };
        match words.as_slice() {
            // libtest: `running 3 tests`, `running 1 test`.
            ["running", _, _] if tests_word(2) => {
                if let Some(n) = number(1) {
                    count(n);
                }
            }
            // nextest: `Starting 3 tests across 2 binaries (1 test skipped)`.
            ["starting", _, _, "across", ..] if tests_word(2) => {
                if let Some(n) = number(1) {
                    count(n);
                }
            }
            // unittest: `Ran 3 tests in 0.001s`.
            ["ran", _, _, "in", ..] if tests_word(2) => {
                if let Some(n) = number(1) {
                    count(n);
                }
            }
            // XCTest and xcodebuild: `Executed 3 tests, with 0 failures (0 unexpected) in 0.01 (0.02) seconds`.
            ["executed", _, _, ..] if words.get(2).is_some_and(|w| matches!(*w, "test," | "tests,")) => {
                if let Some(n) = number(1) {
                    count(n);
                }
            }
            // Swift Testing: `Test run with 3 tests passed after 0.01 seconds.`
            ["test", "run", "with", _, _, ..] if tests_word(4) => {
                if let Some(n) = number(3) {
                    count(n);
                }
            }
            // pytest: `collected 3 items`, `collected 3 items / 3 deselected / 0 selected`.
            ["collected", _, "item" | "items", ..] => {
                let selected = words
                    .windows(2)
                    .find(|w| w[1] == "selected")
                    .and_then(|w| w[0].parse::<u64>().ok());
                if let Some(n) = selected.or_else(|| number(1)) {
                    count(n);
                }
            }
            // `node --test`: TAP `# tests 3` and the spec reporter's `ℹ tests 3`.
            ["#" | "ℹ", "tests", _] => {
                if let Some(n) = number(2) {
                    count(n);
                }
            }
            // Jest: `Tests:       1 failed, 2 passed, 3 total`.
            ["tests:", .., _, "total"] => {
                if let Some(n) = number(words.len() - 2) {
                    count(n);
                }
            }
            // Vitest: `Tests  2 passed (2)`, `Tests  1 failed | 2 passed (3)`.
            ["tests", .., last] if last.starts_with('(') && last.ends_with(')') => {
                if let Ok(n) = last.trim_matches(['(', ')']).parse::<u64>() {
                    count(n);
                }
            }
            _ => {
                // pytest `no tests ran in 0.01s`; Jest `No tests found, exiting with code 0`; Vitest `No test files
                // found, exiting with code 0`. Each is the runner's own statement that it collected nothing.
                if lower.starts_with("no tests ran")
                    || lower.starts_with("no tests found, exiting with code")
                    || lower.starts_with("no test files found, exiting with code")
                {
                    count(0);
                }
            }
        }
    }

    /// The output is a known runner's, no runner it names collected a test, and no line reports tests that passed.
    pub fn zero(&self) -> bool {
        self.recognised && self.total == 0 && !self.passed
    }
}

/// The most failed tests a failed test command names in its result.
pub const FAILED_TESTS_MAX: usize = 20;

/// The tests a failed test command's own output says failed, in the order its lines name them. The result names them
/// beside its tail, which a runner's closing summary fills, so the repair that reads it starts from the failed tests
/// instead of running the whole suite again to find them. The lines read are each runner's failure line: libtest
/// (`test <name> ... FAILED`), nextest (`FAIL [ 0.1s] <binary> <name>`), `go test` (`--- FAIL: <name> (0.00s)`), pytest
/// (`FAILED <id> - <reason>`), TAP and `node --test` (`not ok <n> - <name>`), Jest and Vitest (`✕ <name> (5 ms)`,
/// `× <name>`, `FAIL  <file> > <name>`) and XCTest (`Test Case '<name>' failed`), read without terminal colours. At most
/// [`FAILED_TESTS_MAX`] distinct names are kept; `more` counts the others.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FailedTests {
    /// The names, as the runner printed them.
    pub names: Vec<String>,
    /// Distinct names past the first [`FAILED_TESTS_MAX`].
    pub more: usize,
    /// Hashes of the names counted in `more`, so a runner that prints a failure twice counts it once.
    counted: std::collections::BTreeSet<u64>,
}

impl FailedTests {
    /// Reads one line of output.
    pub fn line(&mut self, raw: &str) {
        let plain = strip_colours(raw);
        let Some(name) = failed_test_name(plain.trim()).map(|n| clip(n, 300)) else {
            return;
        };
        if self.names.contains(&name) {
            return;
        }
        if self.names.len() < FAILED_TESTS_MAX {
            self.names.push(name);
            return;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&name, &mut hasher);
        if self.counted.insert(std::hash::Hasher::finish(&hasher)) {
            self.more += 1;
        }
    }

    /// The summary line, `Failed tests (3): a, b, c` (and `, and 4 more`); `None` when no line named a failed test.
    pub fn summary(&self) -> Option<String> {
        if self.names.is_empty() {
            return None;
        }
        let more = if self.more > 0 {
            format!(", and {} more", self.more)
        } else {
            String::new()
        };
        Some(format!(
            "Failed tests ({}): {}{more}",
            self.names.len() + self.more,
            self.names.join(", ")
        ))
    }
}

/// The failed test a runner's failure line names ([`FailedTests`]), from a line without colours or outer spaces.
fn failed_test_name(line: &str) -> Option<&str> {
    fn named(name: &str) -> Option<&str> {
        Some(name.trim()).filter(|n| !n.is_empty())
    }
    // libtest: `test tests::x ... FAILED`, `test tests::x - should panic ... FAILED`, a doc test's
    // `test src/lib.rs - item (line 3) ... FAILED`. Its `test result: FAILED. ...` line names no test.
    if let Some(rest) = line.strip_prefix("test ").and_then(|r| r.strip_suffix(" ... FAILED")) {
        return named(rest.strip_suffix(" - should panic").unwrap_or(rest));
    }
    // go test: `--- FAIL: TestX (0.00s)`.
    if let Some(rest) = line.strip_prefix("--- FAIL: ") {
        return named(rest.rsplit_once(" (").map_or(rest, |(name, _)| name));
    }
    // XCTest: `Test Case '-[Module.Tests testX]' failed (0.010 seconds).`
    if let Some((name, after)) = line.strip_prefix("Test Case '").and_then(|r| r.split_once('\''))
        && after.trim_start().starts_with("failed")
    {
        return named(name);
    }
    // TAP and `node --test`: `not ok 3 - name`, `not ok 3 name # SKIP`.
    if let Some(rest) = line.strip_prefix("not ok ") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start();
        let rest = rest.strip_prefix("- ").unwrap_or(rest);
        return named(rest.split(" # ").next().unwrap_or(rest));
    }
    // pytest: `FAILED tests/test_x.py::test_y - AssertionError: ...`.
    if let Some(rest) = line.strip_prefix("FAILED ") {
        return named(rest.split(" - ").next().unwrap_or(rest));
    }
    // nextest: `FAIL [   0.004s] kordlet-domain tests::x`; Vitest and Jest: `FAIL  src/x.test.ts > suite > name`.
    if let Some(rest) = line.strip_prefix("FAIL ") {
        let rest = rest.trim_start();
        return match rest.strip_prefix('[') {
            Some(timed) => timed.split_once("] ").and_then(|(_, name)| named(name)),
            None => named(rest),
        };
    }
    // Jest and Vitest: `✕ adds numbers (5 ms)`, `× adds numbers 12ms`.
    if let Some(rest) = line.strip_prefix('✕').or_else(|| line.strip_prefix('×')) {
        let rest = rest.trim();
        // `5 ms`, `12ms`, `0.5ms`.
        let duration = |text: &str| {
            text.strip_suffix("ms")
                .map(str::trim_end)
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
        };
        // The trailing duration: ` (5 ms)` (Jest) or ` 12ms` (Vitest).
        let rest = match rest.rsplit_once(" (") {
            Some((name, last)) if last.strip_suffix(')').is_some_and(duration) => name,
            _ => match rest.rsplit_once(' ') {
                Some((name, last)) if duration(last) => name,
                _ => rest,
            },
        };
        return named(rest);
    }
    None
}

/// Whether a line holds a summary of tests that passed, of any runner: a count above zero followed by `passed`,
/// `passing`, `ok`, or `test`/`tests` and `passed` (`4 passed in 0.10s`, `5 passing (12ms)`, `3 tests passed`).
fn passed_summary(line: &str) -> bool {
    let lower = line.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '|' | '(' | ')' | '='))
        .filter(|w| !w.is_empty())
        .map(|w| w.trim_end_matches(['.', ':']))
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        w.parse::<u64>().is_ok_and(|n| n > 0)
            && match words.get(i + 1).copied() {
                Some("passed" | "passing" | "ok") => true,
                Some("test" | "tests") => words.get(i + 2) == Some(&"passed"),
                _ => false,
            }
    })
}

/// `text` without terminal escape sequences (`ESC [` parameters, intermediates, a final byte).
fn strip_colours(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            while chars.next_if(|c| ('\u{30}'..='\u{3f}').contains(c)).is_some() {}
            while chars.next_if(|c| ('\u{20}'..='\u{2f}').contains(c)).is_some() {}
            chars.next_if(|c| ('\u{40}'..='\u{7e}').contains(c));
            continue;
        }
        out.push(c);
    }
    out
}

/// Fails `result` because command `index` (1-based) of `stage` exited 0 while its runner collected no tests: nothing
/// was verified. The reason is plain, the code is `env.zero_tests_collected`, and v1's category is `code`, so a v1
/// controller routes it as the failed check it is.
pub fn zero_tests_failure(result: &mut JobResult, stage: &str, index: usize, tail: &[String]) {
    result.ok = false;
    result.extra.insert("error".into(), json!(ZERO_TESTS_REASON));
    result.summary = format!(
        "{} command {index} collected no tests: its test runner reported zero tests, so nothing was verified. Check \
         the command's test filter and discovery path.\n{}",
        capitalized(stage),
        tail.join("\n")
    );
    let d = data(result);
    d.insert(
        "failure".into(),
        json!({"category": "code", "reason": ZERO_TESTS_REASON,
               "message": "The test runner collected no tests"}),
    );
    d.insert("failure_code".into(), json!(ZERO_TESTS_CODE));
}

/// Runs the enrolled commands in order under one stage deadline. Returns `false` (with `result` filled) when one
/// failed or could not start; `extra_env` is added for every command (merge adapter variables). In the test stage a
/// command that exits 0 while its runner collected no tests ([`Collected`]) fails the stage too.
pub fn run_commands(
    input: &StageInput<'_>,
    expected: &[Vec<String>],
    dependency_python: Option<&str>,
    extra_env: &[(String, String)],
    result: &mut JobResult,
) -> Result<bool, StageError> {
    let stage = input.stage().to_string();
    let refs = input.refs();
    let timeout = input
        .job
        .pointer("/limits/timeout_s")
        .and_then(Value::as_f64)
        .unwrap_or(1800.0)
        .clamp(1.0, MAX_STAGE_TIMEOUT_S);
    let started = kordlet_proc::continuous_us();
    let job_id = input
        .job
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    for (index, argv) in expected.iter().enumerate() {
        let executable = resolve_command(argv, input.local, input.runtime, dependency_python)?;
        (input.emit)(
            "command.started",
            json!({"stage": stage, "index": index + 1, "count": expected.len()}),
        );
        let mut env = input.env.clone();
        if env.iter().any(|(k, v)| k == "KORDLET_EXPECTED_COMMIT" && v.is_empty())
            || !env.iter().any(|(k, _)| k == "KORDLET_EXPECTED_COMMIT")
        {
            let head = input
                .git
                .git(input.cwd, &["rev-parse", "HEAD"])
                .map(|o| o.text().to_string())
                .unwrap_or_default();
            env.retain(|(k, _)| k != "KORDLET_EXPECTED_COMMIT");
            env.push(("KORDLET_EXPECTED_COMMIT".into(), head));
        }
        for (k, v) in extra_env {
            env.retain(|(n, _)| n != k);
            env.push((k.clone(), v.clone()));
        }
        let elapsed = (kordlet_proc::continuous_us().saturating_sub(started)) as f64 / 1e6;
        let mut req = CommandRequest::new(
            executable.clone(),
            input.cwd,
            Duration::from_secs_f64((timeout - elapsed).max(0.1)),
        );
        req.set = env;
        let mut feed = CommandFeed::new(
            input.emit.clone(),
            input.clock.clone(),
            &executable,
            &stage,
            input.secrets.clone(),
            &feed_id(&job_id, &stage, index, input.clock.now().0),
        );
        let mut tail: Vec<String> = Vec::new();
        let mut collected = Collected::default();
        let mut failed_tests = FailedTests::default();
        let outcome = input.exec.run(
            &req,
            &mut |_, line| {
                // Bounded receipt tail for the result; the live entry carries the rest.
                // Colours go before redaction: a secret split by escape sequences is whole again once they are gone.
                if stage == "test" {
                    failed_tests.line(&redact_with(&strip_colours(line), &refs));
                }
                tail.push(clip(&redact_with(line, &refs), 1000));
                if tail.len() > TAIL_LINES {
                    tail.remove(0);
                }
                collected.line(line);
                feed.line(line);
            },
            input.cancelled,
        );
        let outcome: CommandOutcome = match outcome {
            Ok(outcome) => outcome,
            Err(ExecError::Missing) => {
                feed.finish(Some(127), Some("executable_missing"));
                let tool = Path::new(&executable[0])
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                result.ok = false;
                result.summary = format!("The enrolled test executable {tool} is not installed on this worker.");
                result.extra.insert("error".into(), json!("dependency_tool_missing"));
                data(result).insert(
                    "failure".into(),
                    json!({"category": "dependency", "reason": "dependency_tool_missing", "message": "Required worker executable is unavailable"}),
                );
                push_command(
                    result,
                    json!({"argv": argv, "returncode": 127, "duration_s": 0, "error": "executable_missing"}),
                );
                (input.emit)(
                    "command.completed",
                    json!({"stage": stage, "index": index + 1, "returncode": 127, "error": "executable_missing"}),
                );
                return Ok(false);
            }
            Err(other) => {
                feed.finish(None, Some("command_unavailable"));
                return Err(StageError::config(&other.to_string()));
            }
        };
        feed.finish(outcome.returncode, outcome.error.as_deref());
        push_command(
            result,
            json!({"argv": argv, "returncode": outcome.returncode, "duration_s": outcome.duration_s, "error": outcome.error}),
        );
        (input.emit)(
            "command.completed",
            json!({"stage": stage, "index": index + 1, "returncode": outcome.returncode}),
        );
        if outcome.failed() {
            result.ok = false;
            result.extra.insert(
                "error".into(),
                json!(outcome.error.as_deref().unwrap_or("command_failed")),
            );
            // The failed tests the runner named come before the tail, which its closing summary may fill.
            let named = failed_tests.summary().map(|s| s + "\n").unwrap_or_default();
            result.summary = format!(
                "{} command {} failed.\n{named}{}",
                capitalized(&stage),
                index + 1,
                tail.join("\n")
            );
            if !failed_tests.names.is_empty() {
                data(result).insert(
                    "failed_tests".into(),
                    json!({"names": failed_tests.names, "more": failed_tests.more}),
                );
            }
            return Ok(false);
        }
        // A run that collects zero tests is a failure, also when the runner exits 0 (a filter that matches nothing).
        if stage == "test" && collected.zero() {
            zero_tests_failure(result, &stage, index + 1, &tail);
            return Ok(false);
        }
    }
    Ok(true)
}

/// The test stage (v1 `_command_stage` for `test`): exact enrollment, optional dependency setup, every command in
/// order, then the snapshot must be unchanged.
pub fn run_test_stage(input: &StageInput<'_>, scope: &DependencyScope<'_>) -> JobResult {
    let refs = input.refs();
    let remote = input.job.get("project_config").cloned().unwrap_or(json!({}));
    let expected = match enrolled("test", input.local, &remote) {
        Ok(e) => e,
        Err(e) => return e.to_result(input.runtime, &refs),
    };
    let dependencies = match prepare_dependencies(input, scope) {
        Ok(d) => d,
        Err(e) => return dependency_failure(&e, input.runtime, &refs),
    };
    let mut result = new_result();
    let mut python = None;
    if let Some((receipt, py)) = dependencies {
        data(&mut result).insert("dependencies".into(), receipt);
        python = py;
    }
    // The repo atlas (`MemoryBriefs`): the checkout's HEAD before the tests can move it.
    let head_before = (input.job.get(ATLAS_KEY) == Some(&Value::Bool(true)))
        .then(|| hardened_head(input.cwd))
        .flatten();
    match run_commands(input, &expected, python.as_deref(), &[], &mut result) {
        Ok(true) => {}
        Ok(false) => return result,
        Err(e) => return e.to_result(input.runtime, &refs),
    }
    let dirty = match input.git.git(input.cwd, &["diff", "--name-only", "HEAD"]) {
        Ok(out) => out.text().to_string(),
        Err(e) => return StageError::new(&e.code, &e.code, "workspace").to_result(input.runtime, &refs),
    };
    if !dirty.is_empty() {
        result.ok = false;
        result.extra.insert("error".into(), json!("tests_modified_source"));
        result.summary = format!(
            "Tests changed tracked source; snapshot is not verified: {}",
            clip(&dirty, 1000)
        );
    } else {
        result.summary = format!("All {} enrolled test commands passed.", expected.len());
        if let Some(seen) = atlas_of(input, head_before.as_deref()) {
            data(&mut result).insert(ATLAS_KEY.into(), seen);
        }
    }
    result
}

/// The claim key that asks a test step for the repository structure at its tested head (`MemoryBriefs`, the repo
/// atlas; `kordlet_domain::claim::ATLAS_KEY` holds the same literal), and the result key that carries it.
pub const ATLAS_KEY: &str = "atlas";
/// The most characters the structure may take in a result, counted as the controller counts a result (Python's
/// `json.dumps`: `", "` and `": "` separators, non-ASCII escaped). The controller refuses a result above 100,000
/// (`kordlet_domain::complete::MAX_RESULT_CHARS`), so the structure keeps well within it and the listings are cut
/// to fit, each cut one marked `truncated`.
pub const MAX_ATLAS_CHARS: usize = 32_000;
/// The most subtrees, and names per subtree, a listing starts from (`kordlet_memory::atlas::MAX_SUBTREES` and
/// `MAX_ENTRIES`).
const ATLAS_SUBTREES: usize = 200;
const ATLAS_ENTRIES: usize = 50;
/// The longest any one Git read of the structure may take. A test build waits longer: its Git is a real process
/// that, with many suites on the machine, waited behind their disk flushes for more than 30 s, and the atlas was
/// missing (`crate::execute::agent::tests::PatientRunner`).
const ATLAS_GIT_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 600 } else { 30 });

/// The length of `value` as Python's `json.dumps(value)` writes it (ASCII only: every non-ASCII character escaped,
/// one astral character as two escapes).
pub fn py_dumps_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => {
            2 + s
                .chars()
                .map(|c| match c {
                    '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
                    c if (c as u32) < 0x20 => 6,
                    c if c.is_ascii() => 1,
                    c if (c as u32) > 0xFFFF => 12,
                    _ => 6,
                })
                .sum::<usize>()
        }
        Value::Array(items) => 2 + items.iter().map(py_dumps_len).sum::<usize>() + 2 * items.len().saturating_sub(1),
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| py_dumps_len(&Value::String(k.clone())) + 2 + py_dumps_len(v))
                .sum::<usize>()
                + 2 * map.len().saturating_sub(1)
        }
    }
}

/// One read of the structure through Git, hardened as the replay patch's Git is (`crate::replay_session::git_argv`):
/// a constructed environment (`env -i` with only `PATH` and `HOME`), no system or global configuration, no hooks,
/// no file-system monitor, no global attributes, and replace objects off (`--no-replace-objects` and
/// `GIT_NO_REPLACE_OBJECTS=1`), so `git replace` in the checkout cannot change what is read.
fn atlas_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let mut argv = crate::replay_session::git_argv(cwd, &path, &[]);
    // After `env -i`: the variable that turns replace objects off whatever the configuration says.
    argv.insert(2, "GIT_NO_REPLACE_OBJECTS=1".into());
    argv.push("--no-replace-objects".into());
    argv.extend(args.iter().map(|a| (*a).to_string()));
    let command = kordlet_proc::run::BoundedCommand::new(argv, cwd, ATLAS_GIT_DEADLINE);
    let mut sink = kordlet_proc::run::CollectSink::default();
    let run = kordlet_proc::run::Runner::run(
        &kordlet_proc::run::SystemRunner,
        &command,
        &mut sink,
        &kordlet_proc::CancelToken::new(),
    );
    match run {
        Ok(r) if r.exit_code == Some(0) && !r.timed_out => String::from_utf8(sink.stdout).ok(),
        _ => None,
    }
}

/// The commit this test step was claimed for: the head of the last bundle its workspace applies, else its base.
fn claimed_head(job: &Value) -> Option<String> {
    let ws = job.get("workspace")?;
    let from_bundle = ws
        .get("bundles")
        .and_then(Value::as_array)
        .and_then(|b| b.last())
        .and_then(|b| b.get("head"))
        .and_then(Value::as_str);
    let head = from_bundle.or_else(|| ws.get("base_commit").and_then(Value::as_str))?;
    sha40(head).then(|| head.to_string())
}

/// The checkout's HEAD, read through the hardened Git.
fn hardened_head(cwd: &Path) -> Option<String> {
    let out = atlas_git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head = out.trim().to_string();
    sha40(&head).then_some(head)
}

/// The structure at `commit`: the root and each top-level directory with its tree hash and the names in it (a
/// directory's with a trailing `/`), up to [`ATLAS_SUBTREES`] subtrees and [`ATLAS_ENTRIES`] names each; then cut
/// until it fits [`MAX_ATLAS_CHARS`]: fewer names per listing first, then fewer subtrees, each cut marked
/// `truncated`. `None` when Git cannot read it.
pub fn atlas_at(cwd: &Path, commit: &str) -> Option<Value> {
    if !sha40(commit) {
        return None;
    }
    let tree = atlas_git(cwd, &["rev-parse", "--verify", &format!("{commit}^{{tree}}")])?
        .trim()
        .to_string();
    if !sha40(&tree) {
        return None;
    }
    let listing = |treeish: &str| -> Option<Vec<(bool, String, String)>> {
        let out = atlas_git(cwd, &["ls-tree", "-z", treeish])?;
        Some(
            out.split('\0')
                .filter_map(|line| {
                    let (meta, name) = line.split_once('\t')?;
                    let mut parts = meta.split_whitespace();
                    let (_, kind, sha) = (parts.next()?, parts.next()?, parts.next()?);
                    Some((kind == "tree", sha.to_string(), name.to_string()))
                })
                .collect(),
        )
    };
    let top = listing(&tree)?;
    let mut listed: Vec<(String, String, Vec<String>)> = vec![(".".into(), tree.clone(), names(&top))];
    let dirs: Vec<&(bool, String, String)> = top.iter().filter(|(dir, ..)| *dir).collect();
    for (_, sha, name) in dirs.iter().take(ATLAS_SUBTREES - 1) {
        listed.push((name.clone(), sha.clone(), names(&listing(sha)?)));
    }
    let more_dirs = dirs.len() > ATLAS_SUBTREES - 1;
    let build = |limit: usize, keep: usize| {
        let subtrees: Vec<Value> = listed
            .iter()
            .take(keep)
            .map(|(path, sha, entries)| {
                let mut s =
                    json!({"path": path, "tree": sha, "entries": entries.iter().take(limit).collect::<Vec<_>>()});
                if entries.len() > limit {
                    s["truncated"] = Value::Bool(true);
                }
                s
            })
            .collect();
        let mut seen = json!({"head": commit, "subtrees": subtrees});
        if more_dirs || keep < listed.len() {
            seen["truncated"] = Value::Bool(true);
        }
        seen
    };
    for limit in [ATLAS_ENTRIES, 25, 12, 6, 3, 1, 0] {
        let seen = build(limit, listed.len());
        if py_dumps_len(&seen) <= MAX_ATLAS_CHARS {
            return Some(seen);
        }
    }
    let mut keep = listed.len();
    while keep > 0 {
        keep = keep.saturating_sub((keep / 4).max(1));
        let seen = build(0, keep);
        if py_dumps_len(&seen) <= MAX_ATLAS_CHARS {
            return Some(seen);
        }
    }
    None
}

/// The names of one listing (a directory's with a trailing `/`), up to [`ATLAS_ENTRIES`]; one more is kept when there
/// are more, so the cut can mark the listing `truncated`.
fn names(entries: &[(bool, String, String)]) -> Vec<String> {
    entries
        .iter()
        .take(ATLAS_ENTRIES + 1)
        .map(|(dir, _, name)| if *dir { format!("{name}/") } else { name.clone() })
        .collect()
}

/// The repository structure for the repo atlas (P6-04), read at the commit this step was claimed for: only when the
/// claim asked for it ([`ATLAS_KEY`], sent only with `MemoryBriefs`), only when the checkout's HEAD was that commit
/// before the tests ran (`head_before`) and still is after them, read by this trusted stage through the hardened Git
/// ([`atlas_at`]), never by an agent. It never fails the stage: anything off leaves it out.
fn atlas_of(input: &StageInput<'_>, head_before: Option<&str>) -> Option<Value> {
    if input.job.get(ATLAS_KEY) != Some(&Value::Bool(true)) {
        return None;
    }
    let claimed = claimed_head(input.job)?;
    if head_before != Some(claimed.as_str()) || hardened_head(input.cwd).as_deref() != Some(claimed.as_str()) {
        return None;
    }
    atlas_at(input.cwd, &claimed)
}

/// Reads the forge with the worker's own read credential (filled by the forge adapter).
pub trait ForgeRead {
    /// `GET <repo api>/<path>`; `Err` for any failure.
    fn read(&self, path: &str) -> Result<Value, String>;
}

fn quote(text: &str, safe: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) || safe.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn sha40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reports a destination that moved before anything was published, once the forge confirms it (v1
/// `_destination_moved`). Then nothing needs reconciling: the controller integrates the newer destination.
pub fn destination_moved(
    job: &Value,
    local: &Value,
    evidence_dir: &Path,
    forge: &dyn ForgeRead,
    now_s: f64,
    result: &mut JobResult,
) {
    let receipt = evidence_dir.join("merge-destination-moved.json");
    let symlink = std::fs::symlink_metadata(&receipt)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let size_ok = std::fs::metadata(&receipt).map(|m| m.len() <= 4096).unwrap_or(false);
    if symlink || !receipt.is_file() || !size_ok || job.get("publication_pending").is_some_and(|p| !p.is_null()) {
        return;
    }
    let empty = json!({});
    let workspace = job.get("workspace").filter(|w| !w.is_null()).unwrap_or(&empty);
    let run_id = job
        .get("run_id")
        .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
        .unwrap_or_else(|| "None".into());
    // PR-BRANCH-NAME-01: the run's readable source branch, when the controller named a valid one.
    let source = match job.get("publication_branch").and_then(Value::as_str) {
        Some(name) if kordlet_targets::forge::merge::source_branch_ok(name, &run_id) => name.to_string(),
        _ => format!("codex/kordlet/{run_id}"),
    };
    let target = job.get("target_branch");
    let Ok(recorded) = std::fs::read(&receipt)
        .map_err(|_| ())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
    else {
        return;
    };
    let (Some(target), Some(repo)) = (
        target.and_then(Value::as_str),
        local.get("github_repo").and_then(Value::as_str),
    ) else {
        return;
    };
    if !recorded.is_object()
        || recorded.get("target_branch").and_then(Value::as_str) != Some(target)
        || recorded.get("source_branch").and_then(Value::as_str) != Some(source.as_str())
        || recorded.get("head") != workspace.get("expected_commit").or(Some(&Value::Null))
        || recorded.get("tested_base") != workspace.get("base_commit").or(Some(&Value::Null))
    {
        return;
    }
    let owner = repo.split('/').next().unwrap_or_default();
    let query = format!(
        "state=all&head={}&base={}",
        quote(&format!("{owner}:{source}"), "").replace("%20", "+"),
        quote(target, "").replace("%20", "+")
    );
    let (Ok(branch), Ok(pulls)) = (
        forge.read(&format!("/branches/{}", quote(target, ""))),
        forge.read(&format!("/pulls?{query}")),
    ) else {
        return;
    };
    let current = branch.pointer("/commit/sha").and_then(Value::as_str);
    let Some(current) = current.filter(|c| sha40(c)) else {
        return;
    };
    if branch.get("name").and_then(Value::as_str) != Some(target)
        || Some(current) == workspace.get("base_commit").and_then(Value::as_str)
        || pulls != json!([])
    {
        return;
    }
    result.extra.insert("error".into(), json!("destination_changed"));
    result.summary = format!("{target} moved on after this change was tested, so nothing was published.");
    let d = data(result);
    d.insert(
        "destination".into(),
        json!({"target_branch": target, "target_head": current, "observed_at": now_s, "verified_via": "github_api"}),
    );
    d.insert(
        "failure".into(),
        json!({"category": "publication", "reason": "destination_changed"}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_targets::worktree::deps::Channel;
    use kordlet_types::TsUs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct FixedClock;
    impl Clock for FixedClock {
        fn now(&self) -> TsUs {
            TsUs(1_700_000_000_000_000)
        }
        fn monotonic_us(&self) -> u64 {
            0
        }
        fn continuous_us(&self) -> u64 {
            0
        }
    }

    type Act =
        Box<dyn Fn(&CommandRequest, &mut dyn FnMut(Channel, &str)) -> Result<CommandOutcome, ExecError> + Send + Sync>;

    struct FakeExec {
        calls: Mutex<Vec<CommandRequest>>,
        act: Act,
    }

    impl CommandExec for FakeExec {
        fn run(
            &self,
            req: &CommandRequest,
            on_line: &mut dyn FnMut(Channel, &str),
            _: &(dyn Fn() -> bool + Sync),
        ) -> Result<CommandOutcome, ExecError> {
            self.calls.lock().unwrap().push(req.clone());
            (self.act)(req, on_line)
        }
    }

    fn exit(code: i64) -> Result<CommandOutcome, ExecError> {
        Ok(CommandOutcome {
            returncode: Some(code),
            error: None,
            duration_s: 0.5,
        })
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.txt"), "one\n").unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["add", "app.txt"],
            vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(&args)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }
        (dir, root)
    }

    fn local(commands: Value) -> Value {
        json!({"root": "/nonexistent-owner-root", "test_commands": commands,
               "command_adapters": {"lint": ["@python", "-m", "lint"], "loop": ["@adapter:lint"]}})
    }

    fn check(
        dir: &Path,
        root: &Path,
        local: &Value,
        job: &Value,
        exec: &FakeExec,
    ) -> (JobResult, Vec<(String, Value)>) {
        let git = Git::with_runner(
            &dir.join("state"),
            Arc::new(crate::execute::agent::tests::PatientRunner),
        );
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let sink = events.clone();
        let input = StageInput {
            job,
            local,
            cwd: root,
            git: &git,
            exec,
            env: vec![("KORDLET_JOB_ID".into(), "job-1".into())],
            runtime: None,
            emit: Arc::new(move |k: &str, v: Value| sink.lock().unwrap().push((k.to_string(), v))),
            clock: Arc::new(FixedClock),
            secrets: vec!["hunter2-secret-value".into()],
            cancelled: &|| false,
        };
        let scope = DependencyScope {
            worktrees: dir,
            cache: &dir.join("cache"),
            owner_worktree: false,
            tools: None,
        };
        let result = run_test_stage(&input, &scope);
        let events = events.lock().unwrap().clone();
        (result, events)
    }

    fn job(commands: Value) -> Value {
        json!({"id": "job-1", "run_id": "run-1", "stage": "test", "attempt": 1, "project_config": {"test_commands": commands}})
    }

    fn sh(args: &[&str]) -> Value {
        json!(args)
    }

    // P6-04: a passing test stage whose claim asked for it (`MemoryBriefs`) reports the repository structure at the
    // tested head as `data.atlas`, read from Git; without the ask, or when the stage fails, the result is v1's.
    #[test]
    fn a_passing_test_stage_reports_the_atlas_only_when_its_claim_asks() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|_, _| exit(0)),
        };
        let commands = json!([["cargo", "test"]]);
        let head = git_out(&root, &["rev-parse", "HEAD"]);
        let mut asked = job(commands.clone());
        asked[ATLAS_KEY] = json!(true);
        asked["workspace"] = json!({"base_commit": head, "bundles": []});
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &asked, &exec);
        assert!(result.ok, "{result:?}");
        let seen = &result.extra["data"][ATLAS_KEY];
        assert_eq!(seen["head"], head.as_str(), "read at the claimed head");
        assert_eq!(seen["subtrees"][0]["path"], ".");
        assert_eq!(seen["subtrees"][0]["entries"], json!(["app.txt"]));
        // A claim for another commit than the checkout's HEAD gets no structure.
        let mut other = asked.clone();
        other["workspace"]["base_commit"] = json!("a".repeat(40));
        let (moved, _) = check(dir.path(), &root, &local(commands.clone()), &other, &exec);
        assert!(moved.ok && moved.extra["data"].get(ATLAS_KEY).is_none());
        let (plain, _) = check(
            dir.path(),
            &root,
            &local(commands.clone()),
            &job(commands.clone()),
            &exec,
        );
        assert!(plain.extra["data"].get(ATLAS_KEY).is_none(), "no ask, v1's result");
        let failing = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|_, _| exit(1)),
        };
        let (failed, _) = check(dir.path(), &root, &local(commands), &asked, &failing);
        assert!(!failed.ok);
        assert!(failed.extra["data"].get(ATLAS_KEY).is_none());
    }

    fn git_out(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit_all(root: &Path) {
        git_out(root, &["add", "-A"]);
        git_out(
            root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "more",
            ],
        );
    }

    #[test]
    fn the_atlas_fits_the_result_cap_cutting_listings_first_and_ignores_replace_objects() {
        let (_dir, root) = repo();
        let long = "n".repeat(190);
        for d in 0..4 {
            let sub = root.join(format!("d{d}"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..60 {
                std::fs::write(sub.join(format!("{long}{f:03}")), "x").unwrap();
            }
        }
        commit_all(&root);
        let head = git_out(&root, &["rev-parse", "HEAD"]);
        let seen = atlas_at(&root, &head).unwrap();
        assert!(py_dumps_len(&seen) <= MAX_ATLAS_CHARS, "{}", py_dumps_len(&seen));
        let subtrees = seen["subtrees"].as_array().unwrap();
        assert_eq!(subtrees.len(), 5, "listings are cut before subtrees are dropped");
        assert_eq!(subtrees[1]["truncated"], true);
        assert!(subtrees[1]["entries"].as_array().unwrap().len() < 50);
        assert!(seen.get("truncated").is_none());
        // `git replace` cannot change what is read: the root's real listing, not the replacement's.
        let real = git_out(&root, &["rev-parse", "HEAD^{tree}"]);
        std::fs::write(root.join("planted.txt"), "x").unwrap();
        commit_all(&root);
        let planted = git_out(&root, &["rev-parse", "HEAD^{tree}"]);
        git_out(&root, &["replace", "-f", &real, &planted]);
        let seen = atlas_at(&root, &head).unwrap();
        let root_names = seen["subtrees"][0]["entries"].as_array().unwrap();
        assert!(root_names.iter().all(|n| n != "planted.txt"), "{root_names:?}");
        // Python writes it with the accent escaped as six characters: twenty in all.
        assert_eq!(py_dumps_len(&json!({"a": [1, "\u{e9}"]})), 20);
    }

    #[test]
    fn controller_commands_must_match_the_local_enrollment_exactly() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|_, _| exit(0)),
        };
        let enrolled = json!([["cargo", "test"]]);
        let (result, _) = check(
            dir.path(),
            &root,
            &local(enrolled.clone()),
            &job(json!([["cargo", "test", "--", "--ignored"]])),
            &exec,
        );
        assert!(!result.ok);
        assert_eq!(result.extra["error"], "authority_required");
        assert!(result.summary.contains("do not exactly match"));
        assert!(exec.calls.lock().unwrap().is_empty());
        let (result, _) = check(dir.path(), &root, &local(json!([])), &job(json!([])), &exec);
        assert!(!result.ok);
    }

    #[test]
    fn every_command_runs_in_order_with_exact_receipts() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|_, line| {
                line(Channel::Stdout, "ok");
                exit(0)
            }),
        };
        let commands = json!([["cargo", "test"], ["@adapter:lint"]]);
        let (result, events) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(result.ok, "{result:?}");
        assert_eq!(result.summary, "All 2 enrolled test commands passed.");
        let receipts = &result.extra["data"]["commands"];
        assert_eq!(receipts[1]["argv"], json!(["@adapter:lint"]));
        assert_eq!(receipts[0]["returncode"], 0);
        let calls = exec.calls.lock().unwrap();
        assert_eq!(calls[0].argv, vec!["cargo".to_string(), "test".into()]);
        assert_eq!(calls[1].argv[1..], ["-m".to_string(), "lint".into()]);
        let head = calls[0]
            .set
            .iter()
            .find(|(k, _)| k == "KORDLET_EXPECTED_COMMIT")
            .unwrap();
        assert_eq!(head.1.len(), 40);
        assert!(events.iter().any(|(k, v)| k == "command.started" && v["count"] == 2));
        assert!(events.iter().any(|(k, v)| k == "transcript" && v["kind"] == "command"));
    }

    #[test]
    fn a_failing_command_stops_the_stage_with_a_redacted_tail_and_zero_collected_tests_fail() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|req, line| {
                if req.argv[0] == "pytest" {
                    line(Channel::Stdout, "no tests ran; password hunter2-secret-value");
                    return exit(5);
                }
                exit(0)
            }),
        };
        let commands = json!([["cargo", "test"], ["pytest"], ["never"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(!result.ok);
        assert_eq!(result.extra["error"], "command_failed");
        assert!(result.summary.starts_with("Test command 2 failed.\n"));
        assert!(!result.summary.contains("hunter2-secret-value"));
        assert_eq!(exec.calls.lock().unwrap().len(), 2);
        assert_eq!(result.extra["data"]["commands"][1]["returncode"], 5);
    }

    // TEST-TIME-01: the failed tests a runner names stay in the result even when its closing summary fills the tail,
    // redacted like the tail; a command that names none keeps the summary it had.
    #[test]
    fn a_failed_test_command_names_its_failed_tests_before_a_tail_its_summary_fills() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|req, line| {
                if req.argv[0] == "cargo" {
                    line(Channel::Stdout, "running 4 tests");
                    line(Channel::Stdout, "test net::canary ... ok");
                    line(Channel::Stdout, "test net::grouped_canary ... FAILED");
                    line(Channel::Stdout, "test spool::refuses - should panic ... FAILED");
                    line(Channel::Stdout, "test leak_hunter2-secret-value ... FAILED");
                    line(Channel::Stdout, "test split_hun\u{1b}[0mter2-secret-value ... FAILED");
                    line(Channel::Stdout, "test net::grouped_canary ... FAILED");
                    line(
                        Channel::Stdout,
                        "test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out",
                    );
                    for step in 0..TAIL_LINES {
                        line(Channel::Stderr, &format!("    step-{step}   1.0s"));
                    }
                    return exit(101);
                }
                line(Channel::Stdout, "error: something else broke");
                exit(1)
            }),
        };
        let commands = json!([["cargo", "test"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(!result.ok);
        let named = result.summary.lines().nth(1).expect("a second line");
        assert!(
            named.starts_with("Failed tests (4): net::grouped_canary, spool::refuses, leak_"),
            "{named}"
        );
        assert!(named.contains(", split_"), "{named}");
        assert!(!result.summary.contains("hunter2-secret-value"));
        assert!(
            !result.summary.contains("test net::grouped_canary"),
            "the tail holds only the summary lines"
        );
        assert!(result.summary.ends_with(&format!("    step-{}   1.0s", TAIL_LINES - 1)));
        let data = &result.extra["data"]["failed_tests"];
        assert_eq!(data["names"][0], "net::grouped_canary");
        assert_eq!(data["names"][1], "spool::refuses");
        assert_eq!(data["more"], 0);
        assert!(!data.to_string().contains("hunter2-secret-value"));

        let (dir, root) = repo();
        let commands = json!([["make", "check"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert_eq!(result.summary, "Test command 1 failed.\nerror: something else broke");
        assert!(result.extra["data"].get("failed_tests").is_none());
    }

    // TEST-TIME-01: each known runner's failure line names its failed test; summaries and passing lines name none;
    // names are kept once each, and past the cap only counted.
    #[test]
    fn each_known_runners_failure_line_names_the_failed_test() {
        let named = |line: &str| {
            let mut failed = FailedTests::default();
            failed.line(line);
            failed.names.first().cloned()
        };
        let cases = [
            ("test tests::flaky ... FAILED", Some("tests::flaky")),
            ("test tests::boom - should panic ... FAILED", Some("tests::boom")),
            (
                "test src/lib.rs - one (line 3) ... FAILED",
                Some("src/lib.rs - one (line 3)"),
            ),
            ("\u{1b}[31mtest tests::red ... FAILED\u{1b}[0m", Some("tests::red")),
            ("test result: FAILED. 1 passed; 1 failed; 0 ignored", None),
            ("test tests::fine ... ok", None),
            (
                "        FAIL [   0.004s] kordlet-domain tests::x",
                Some("kordlet-domain tests::x"),
            ),
            ("--- FAIL: TestParse (0.00s)", Some("TestParse")),
            (
                "Test Case '-[App.Tests testLogin]' failed (0.010 seconds).",
                Some("-[App.Tests testLogin]"),
            ),
            ("Test Case '-[App.Tests testLogin]' passed (0.010 seconds).", None),
            ("not ok 3 - parses dates", Some("parses dates")),
            ("    not ok 1 - nested # TODO", Some("nested")),
            ("ok 2 - fine", None),
            (
                "FAILED tests/test_x.py::test_y - AssertionError: 1 != 2",
                Some("tests/test_x.py::test_y"),
            ),
            (
                " FAIL  src/a.test.ts > dates > parses",
                Some("src/a.test.ts > dates > parses"),
            ),
            (" FAIL  src/a.test.ts", Some("src/a.test.ts")),
            ("    ✕ adds numbers (5 ms)", Some("adds numbers")),
            ("   × adds numbers 12ms", Some("adds numbers")),
            ("   × keeps (its) words", Some("keeps (its) words")),
            ("error: test failed, to rerun pass `-p a --lib`", None),
        ];
        for (line, want) in cases {
            assert_eq!(named(line).as_deref(), want, "{line:?}");
        }

        let mut failed = FailedTests::default();
        for n in 0..FAILED_TESTS_MAX + 3 {
            failed.line(&format!("test t{n} ... FAILED"));
            failed.line(&format!("test t{n} ... FAILED"));
        }
        assert_eq!(failed.names.len(), FAILED_TESTS_MAX);
        assert_eq!(failed.more, 3);
        let line = failed.summary().expect("a summary");
        assert!(line.starts_with(&format!("Failed tests ({}): t0, t1,", FAILED_TESTS_MAX + 3)));
        assert!(line.ends_with(", and 3 more"));
        assert_eq!(FailedTests::default().summary(), None);
    }

    // Incident `zero-tests-collected`: each known runner's summary is read for how many tests it collected; output
    // that names no runner is not read; counts add up over the whole output.
    #[test]
    fn each_known_runners_summary_says_how_many_tests_it_collected() {
        let read = |lines: &[&str]| {
            let mut c = Collected::default();
            for l in lines {
                c.line(l);
            }
            c
        };
        let zero = [
            &[
                "running 0 tests",
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out",
            ][..],
            &["     Starting 0 tests across 3 binaries (12 tests skipped)"],
            &[
                "collected 4 items / 4 deselected / 0 selected",
                "==== 4 deselected in 0.01s ====",
            ],
            &["collected 0 items"],
            &["============================ no tests ran in 0.01s ============================"],
            &["Ran 0 tests in 0.000s", "", "OK"],
            &["TAP version 13", "1..0", "# tests 0", "# pass 0"],
            &["\u{2139} tests 0", "\u{2139} suites 0"],
            &["No tests found, exiting with code 0"],
            &["No test files found, exiting with code 0"],
            &[
                "ok  \texample.com/pkg\t0.012s [no tests to run]",
                "?   \texample.com/cmd\t[no test files]",
            ],
            &["\t Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.001) seconds"],
            &["\u{2714} Test run with 0 tests passed after 0.001 seconds."],
            &["\u{1b}[1m\u{1b}[32mrunning 0 tests\u{1b}[0m"],
            &[
                "running 0 tests",
                "test result: ok. 0 passed; 0 failed",
                "0 passing (1ms)",
                "0 tests passed",
            ],
        ];
        for lines in zero {
            let c = read(lines);
            assert!(c.zero(), "{lines:?}: {c:?}");
        }
        let ran = [
            &["running 0 tests", "running 3 tests", "test result: ok. 3 passed"][..],
            &["Starting 12 tests across 3 binaries"],
            &["collected 3 items"],
            &["Ran 1 test in 0.001s"],
            &["# tests 2"],
            &["Tests:       1 failed, 2 passed, 3 total"],
            &[" Tests  2 passed (2)"],
            &[
                "ok  \texample.com/pkg\t0.012s",
                "?   \texample.com/cmd\t[no test files]",
            ],
            &[
                "Executed 0 tests, with 0 failures",
                "Test run with 4 tests passed after 0.01 seconds.",
            ],
            // Two runners in one command, the second one's summary not a known collection line: `cargo test` then
            // `pytest -q`, and `go test ./...` then mocha.
            &[
                "running 0 tests",
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                "....",
                "4 passed in 0.10s",
            ],
            &["?   \texample.com/cmd\t[no test files]", "", "  5 passing (12ms)"],
            &["running 0 tests", "===== 3 passed, 1 warning in 0.20s ====="],
            &["running 0 tests", "2 tests passed"],
            &["running 0 tests", "TAP: 7 ok"],
        ];
        for lines in ran {
            let c = read(lines);
            assert!(c.recognised && !c.zero(), "{lines:?}: {c:?}");
        }
        for unknown in [
            &["ok"][..],
            &["all checks passed", "0 problems"],
            &[],
            &["running the linter"],
            &["4 passed in 0.10s"],
            &["5 passing"],
        ] {
            let c = read(unknown);
            assert!(!c.recognised && !c.zero(), "{unknown:?}: {c:?}");
        }
    }

    // Incident `zero-tests-collected`: a test command that exits 0 while its runner collected no tests fails the test
    // stage with a plain reason, v1's category `code` and the code `env.zero_tests_collected`, and the next command
    // does not run. A command that ran tests, or prints no runner summary, passes as before.
    #[test]
    fn a_test_run_that_collects_zero_tests_fails_the_stage_even_when_it_exits_0() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|req, line| {
                match req.argv[0].as_str() {
                    "cargo" => {
                        line(Channel::Stdout, "running 0 tests");
                        line(Channel::Stdout, "test result: ok. 0 passed; 0 failed; 5 filtered out");
                    }
                    "go" => line(Channel::Stdout, "ok  \texample.com/pkg\t0.010s"),
                    _ => line(Channel::Stdout, "lint clean"),
                }
                exit(0)
            }),
        };
        let commands = json!([["go", "test"], ["cargo", "test", "missing_filter"], ["never"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(!result.ok);
        assert_eq!(result.extra["error"], ZERO_TESTS_REASON);
        assert!(
            result
                .summary
                .starts_with("Test command 2 collected no tests: its test runner reported zero tests"),
            "{}",
            result.summary
        );
        assert!(result.summary.ends_with("5 filtered out"), "{}", result.summary);
        assert_eq!(result.extra["data"]["failure"]["category"], "code");
        assert_eq!(result.extra["data"]["failure"]["reason"], ZERO_TESTS_REASON);
        assert_eq!(result.extra["data"]["failure_code"], ZERO_TESTS_CODE);
        assert_eq!(result.extra["data"]["commands"][1]["returncode"], 0);
        assert_eq!(exec.calls.lock().unwrap().len(), 2, "the stage stops there");

        let commands = json!([["go", "test"], ["lint"]]);
        let (passed, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(passed.ok, "{passed:?}");
    }

    // Incident `zero-tests-collected`: one test command that runs two runners, the first collecting nothing and the
    // second reporting tests that passed in a summary that is not a known collection line, ran tests: the stage passes.
    #[test]
    fn a_command_whose_second_runner_passed_tests_is_not_a_zero_test_run() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|req, line| {
                match req.argv[1].as_str() {
                    "cargo-then-pytest" => {
                        line(Channel::Stdout, "running 0 tests");
                        line(Channel::Stdout, "test result: ok. 0 passed; 0 failed; 0 ignored");
                        line(Channel::Stdout, "....");
                        line(Channel::Stdout, "4 passed in 0.10s");
                    }
                    _ => {
                        line(Channel::Stdout, "?   \texample.com/cmd\t[no test files]");
                        line(Channel::Stdout, "  5 passing (12ms)");
                    }
                }
                exit(0)
            }),
        };
        let commands = json!([["sh", "cargo-then-pytest"], ["sh", "go-then-mocha"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(result.ok, "{result:?}");
        assert_eq!(exec.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_missing_executable_is_a_dependency_finding() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|_, _| Err(ExecError::Missing)),
        };
        let commands = json!([["vitest", "run"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert_eq!(result.extra["error"], "dependency_tool_missing");
        assert_eq!(result.extra["data"]["failure"]["category"], "dependency");
        assert_eq!(result.extra["data"]["commands"][0]["returncode"], 127);
        assert_eq!(
            result.summary,
            "The enrolled test executable vitest is not installed on this worker."
        );
    }

    #[test]
    fn tests_that_change_tracked_source_do_not_verify_the_snapshot() {
        let (dir, root) = repo();
        let exec = FakeExec {
            calls: Mutex::default(),
            act: Box::new(|req, _| {
                std::fs::write(req.cwd.join("app.txt"), "changed\n").unwrap();
                exit(0)
            }),
        };
        let commands = json!([["cargo", "test"]]);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &job(commands), &exec);
        assert!(!result.ok);
        assert_eq!(result.extra["error"], "tests_modified_source");
        assert!(result.summary.ends_with("app.txt"));
    }

    #[test]
    fn adapters_take_no_arguments_never_recurse_and_must_be_enrolled() {
        let l = local(json!([]));
        assert!(expand_command(&["@adapter:lint".into(), "x".into()], &l).is_err());
        assert!(expand_command(&["@adapter:loop".into()], &l).is_err());
        assert!(expand_command(&["@adapter:other".into()], &l).is_err());
        assert!(resolve_command(&["@unknown".into()], &l, None, None).is_err());
        let py = resolve_command(&["pytest".into(), "-q".into()], &l, None, Some("/venv/bin/python")).unwrap();
        assert_eq!(py, ["/venv/bin/python", "-m", "pytest", "-q"]);
        assert!(commands(&sh(&["x"])).is_err());
        assert!(commands(&json!([["a", ""]])).is_err());
    }

    struct Forge(Value, Value);
    impl ForgeRead for Forge {
        fn read(&self, path: &str) -> Result<Value, String> {
            Ok(if path.starts_with("/branches/") {
                self.0.clone()
            } else {
                self.1.clone()
            })
        }
    }

    #[test]
    fn a_moved_destination_is_reported_only_when_the_forge_confirms_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = "a".repeat(40);
        let moved = "b".repeat(40);
        let job = json!({"run_id": "run-1", "target_branch": "main", "workspace": {"expected_commit": "c".repeat(40), "base_commit": base}});
        std::fs::write(
            dir.path().join("merge-destination-moved.json"),
            json!({"target_branch": "main", "source_branch": "codex/kordlet/run-1", "head": "c".repeat(40), "tested_base": base}).to_string(),
        )
        .unwrap();
        let local = json!({"github_repo": "acme/demo"});
        let mut result = new_result();
        destination_moved(
            &job,
            &local,
            dir.path(),
            &Forge(
                json!({"name": "main", "commit": {"sha": moved}}),
                json!([{"number": 1}]),
            ),
            1.0,
            &mut result,
        );
        assert!(!result.extra.contains_key("error"));
        destination_moved(
            &job,
            &local,
            dir.path(),
            &Forge(json!({"name": "main", "commit": {"sha": moved}}), json!([])),
            1.0,
            &mut result,
        );
        assert_eq!(result.extra["error"], "destination_changed");
        assert_eq!(result.extra["data"]["destination"]["target_head"], moved);
    }

    // STOP-REMINDERS-01 (P4-13 first step): dependency setup keys the npm cache by the ready runtime's toolchain only
    // when the claim turned warm worktrees on; without the flag, a ready runtime or every version, setup is v1's.
    #[test]
    fn the_npm_cache_is_keyed_by_the_ready_runtime_only_with_warm_worktrees() {
        let mut runtime = PreflightResult {
            ready: true,
            ..PreflightResult::default()
        };
        for (k, v) in [("node", "20.11.1"), ("npm", "10.2.4"), ("arch", "arm64")] {
            runtime.versions.insert(k.into(), json!(v));
        }
        runtime.tools.insert(
            "npm".into(),
            vec![
                "/opt/node/bin/node".into(),
                "/opt/node/lib/node_modules/npm/bin/npm-cli.js".into(),
            ],
        );
        let warm = json!({"stage": "implement", "warm_worktrees": true});
        let tool = warm_npm(&warm, Some(&runtime)).expect("keyed");
        assert_eq!((tool.node.as_str(), tool.npm.as_str()), ("20.11.1", "10.2.4"));
        assert_eq!(tool.npm_path, "/opt/node/lib/node_modules/npm/bin/npm-cli.js");
        assert_eq!(tool.platform, kordlet_targets::worktree::cache::platform("arm64"));
        assert!(
            warm_npm(&json!({"stage": "implement"}), Some(&runtime)).is_none(),
            "flag off"
        );
        assert!(warm_npm(&warm, None).is_none(), "no runtime");
        let mut not_ready = runtime.clone();
        not_ready.ready = false;
        assert!(warm_npm(&warm, Some(&not_ready)).is_none());
        let mut partial = runtime.clone();
        partial.versions.remove("npm");
        assert!(warm_npm(&warm, Some(&partial)).is_none(), "every version or none");
    }
}
