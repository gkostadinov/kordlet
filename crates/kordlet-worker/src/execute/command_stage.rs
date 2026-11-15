//! The trusted command stage: checks that run outside the model loop.
//!
//! Only argv from the worker's local project enrollment ever runs, and only when the controller's copy matches it
//! exactly; model text supplies no argv. `@adapter:<name>` expands through the local adapter registry and accepts no
//! dynamic arguments; `@python` resolves to the dependency or runtime Python. Each command is a live `command` entry;
//! the result carries an exact receipt (`argv`, `returncode`, `duration_s`, `error`) and a bounded redacted tail. A
//! non-zero exit fails the stage, so a test runner that collected nothing (pytest exit 5) is a failure, and a test
//! run that changed tracked source is not a verified snapshot.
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
    };
    let mut receipt = deps::prepare(input.cwd, &trusted, scope.cache, &opts)?;
    let python = receipt
        .as_object_mut()
        .and_then(|m| m.remove("python"))
        .and_then(|p| p.as_str().map(str::to_string));
    Ok(Some((receipt, python)))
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

/// Runs the enrolled commands in order under one stage deadline. Returns `false` (with `result` filled) when one
/// failed or could not start; `extra_env` is added for every command (merge adapter variables).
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
        let outcome = input.exec.run(
            &req,
            &mut |_, line| {
                // Bounded receipt tail for the result; the live entry carries the rest.
                tail.push(clip(&redact_with(line, &refs), 1000));
                if tail.len() > TAIL_LINES {
                    tail.remove(0);
                }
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
            result.summary = format!(
                "{} command {} failed.\n{}",
                capitalized(&stage),
                index + 1,
                tail.join("\n")
            );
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
        if let Some(seen) = atlas_of(input) {
            data(&mut result).insert(ATLAS_KEY.into(), seen);
        }
    }
    result
}

/// The claim key that asks a test step for the repository structure at its tested head (`MemoryBriefs`, the repo
/// atlas; `kordlet_domain::claim::ATLAS_KEY` holds the same literal), and the result key that carries it.
pub const ATLAS_KEY: &str = "atlas";
/// The most bytes the structure may take as JSON in a result; a larger one is left out.
pub const MAX_ATLAS_BYTES: usize = 256 * 1024;

/// The repository structure at the tested head for the repo atlas (P6-04): only when the claim asked for it
/// ([`ATLAS_KEY`], sent only with `MemoryBriefs`), read from Git by this trusted stage (`Git::atlas`), never by an
/// agent, and left out when Git cannot list it or it is larger than [`MAX_ATLAS_BYTES`]. It never fails the stage.
fn atlas_of(input: &StageInput<'_>) -> Option<Value> {
    if input.job.get(ATLAS_KEY) != Some(&Value::Bool(true)) {
        return None;
    }
    let head = input
        .git
        .git(input.cwd, &["rev-parse", "HEAD"])
        .ok()?
        .text()
        .to_string();
    let seen = input.git.atlas(input.cwd, &head).ok()?;
    (serde_json::to_vec(&seen).ok()?.len() <= MAX_ATLAS_BYTES).then_some(seen)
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
    let source = format!(
        "codex/kordlet/{}",
        job.get("run_id")
            .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
            .unwrap_or_else(|| "None".into())
    );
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
        let git = Git::new(&dir.join("state"));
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
        let mut asked = job(commands.clone());
        asked[ATLAS_KEY] = json!(true);
        let (result, _) = check(dir.path(), &root, &local(commands.clone()), &asked, &exec);
        assert!(result.ok, "{result:?}");
        let seen = &result.extra["data"][ATLAS_KEY];
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(seen["head"], String::from_utf8_lossy(&head.stdout).trim());
        assert_eq!(seen["subtrees"][0]["path"], ".");
        assert_eq!(seen["subtrees"][0]["entries"], json!(["app.txt"]));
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
}
