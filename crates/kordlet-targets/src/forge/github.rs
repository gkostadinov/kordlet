//! The GitHub adapter: the `Forge` trait, its implementation over the `gh` command, and the read-only reader a worker
//! uses to confirm a publication independently.
//!
//! Every GitHub call is `gh api --hostname github.com ...` with a fixed argument vector (no shell, 60 s, 2 MiB), and
//! every git call has a fixed shape. Nothing here forces a push, adds an administrator or bypass flag, or changes branch
//! settings: GitHub's own rules stay authoritative. A response that is missing, ambiguous or different from what was
//! tested stops the publication with a message instead of guessing. After a mutation the real state is read back; a
//! lost or ambiguous answer never implies success. Only enrolled non-default branches take a direct fast-forward push;
//! the default branch and every known pull request go through a pull request.
//!
//! Ported from `scripts/merge_github_pr.py:50-442` (the API client, identity checks, check waiting, CI failure
//! diagnosis, `push_direct` and `publish`) and `swarmhub/github_api.py:53-122` (the reader). The reader's token-file
//! and direct-HTTP paths are not ported: only `kordlet-net` opens sockets (R7), so reads go through `gh`.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::run::{BoundedCommand, CollectSink, LongLines, Runner, StdinSpec, StreamCaps, SystemRunner};
use kordlet_proc::{CancelToken, EnvSpec};
use serde_json::{Value, json};

use super::ci_diag::{
    CheckRecord, CiFailure, DIAGNOSTIC_MAX, Diagnostic, LOG_MAX, SNIPPET_MAX, actions_ref, env_secrets, error_windows,
    log_windows, safe_excerpt, take_chars,
};
use super::merge::{
    CI_FAILED_RECEIPT, CREATED_RECEIPT, Evidence, IdeaPublication, MOVED_RECEIPT, MergeReceipt, MergeSpec,
    OCCUPIED_RECEIPT, PROGRESS_RECEIPT, PULL_REQUEST_ONLY, PendingPublication, Publication, PublishOptions,
    PullRequestReceipt, RESULT_RECEIPT, repo_ok,
};
use crate::worktree::checkout::is_revision;

/// A publication that cannot go on. The text says why and is safe to show; the repository's own protection stays
/// authoritative.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MergeBlocked(pub String);

/// Why a check poll ended without an answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    Blocked(MergeBlocked),
    /// A repairable failed check: the failed check rows (at most eight).
    ChecksFailed(Vec<Value>),
}

impl From<MergeBlocked> for Stop {
    fn from(blocked: MergeBlocked) -> Stop {
        Stop::Blocked(blocked)
    }
}

fn blocked(text: &str) -> MergeBlocked {
    MergeBlocked(text.to_string())
}

const UNCERTAIN: &str = "Command outcome is uncertain; inspect private receipt before retrying";
const REJECTED: &str = "GitHub or Git rejected the operation; normal repository protection remains authoritative";
const BOUND: usize = 2 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(60);
/// How long a pull request that is neither clean nor visibly waiting is read again before a publication fails.
const SETTLE: Duration = Duration::from_secs(60);
/// NEW-TARGET-BRANCH-01: how many times, and how far apart, a destination GitHub does not show right after its
/// creation is read again before it counts as not created.
const CREATED_READS: usize = 2;
const CREATED_READ_PAUSE: Duration = Duration::from_secs(2);

/// The clock and the pause of a publication's wait loop; tests advance a manual one.
pub trait Pacer {
    /// Microseconds on a clock that keeps counting while the machine sleeps.
    fn now_us(&self) -> u64;
    /// Wall-clock seconds since the epoch, for receipts.
    fn wall_s(&self) -> f64;
    /// Waits.
    fn pause(&self, duration: Duration);
}

/// The real clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealPacer;

impl Pacer for RealPacer {
    fn now_us(&self) -> u64 {
        kordlet_proc::continuous_us()
    }
    fn wall_s(&self) -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }
    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

// ------------------------------------------------------------------------------------------------------ transport

/// What a bounded command printed.
#[derive(Debug)]
pub struct Raw {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub truncated: bool,
    pub timed_out: bool,
}

/// Runs `gh` and `git` as bounded children with fixed argument vectors.
#[derive(Clone)]
pub struct Gh {
    runner: Arc<dyn Runner>,
    cwd: PathBuf,
    env: EnvSpec,
    cancel: CancelToken,
    git_config: Vec<String>,
    program: String,
}

impl std::fmt::Debug for Gh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gh").field("cwd", &self.cwd).finish_non_exhaustive()
    }
}

impl Gh {
    /// Commands run by the system runner in `cwd`, with the worker's environment minus secrets except the GitHub token
    /// variables the `gh` command reads.
    pub fn new(cwd: &Path) -> Gh {
        Gh::with_runner(cwd, Arc::new(SystemRunner))
    }

    pub fn with_runner(cwd: &Path, runner: Arc<dyn Runner>) -> Gh {
        Gh {
            runner,
            cwd: cwd.to_path_buf(),
            env: EnvSpec::stripped(vec!["GH_TOKEN".into(), "GITHUB_TOKEN".into()]),
            cancel: CancelToken::new(),
            git_config: Vec::new(),
            program: "gh".into(),
        }
    }

    pub fn with_env(mut self, env: EnvSpec) -> Gh {
        self.env = env;
        self
    }

    /// The `gh` program to run (default `gh`, found on the path); a test names a fake one.
    pub fn with_program(mut self, program: &Path) -> Gh {
        self.program = program.to_string_lossy().into_owned();
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Gh {
        self.cancel = cancel;
        self
    }

    /// Extra `git -c key=value` options for a push. Empty in production; a test points the fixed repository address at
    /// a bare repository with one.
    pub fn with_git_config(mut self, config: Vec<String>) -> Gh {
        self.git_config = config;
        self
    }

    fn caps(limit: usize, long_lines: LongLines) -> StreamCaps {
        StreamCaps {
            line: limit + 1,
            general: limit + 1,
            session: limit + 1,
            long_lines,
        }
    }

    /// Runs a command and returns what it printed; the standard error is dropped.
    pub fn exec_raw(
        &self,
        argv: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        caps: StreamCaps,
        deadline: Duration,
        cwd: &Path,
    ) -> Result<Raw, MergeBlocked> {
        let mut command = BoundedCommand::new(argv, cwd, deadline);
        command.env = self.env.clone();
        command.caps = caps;
        if let Some(bytes) = stdin {
            command.stdin = StdinSpec::Bytes(bytes);
        }
        let mut sink = CollectSink::default();
        match self.runner.run(&command, &mut sink, &self.cancel) {
            Ok(result) => Ok(Raw {
                code: result.exit_code,
                stdout: sink.stdout,
                truncated: result.stdout_truncated || result.stderr_truncated,
                timed_out: result.timed_out,
            }),
            Err(_) => Err(blocked(UNCERTAIN)),
        }
    }

    fn exec(&self, argv: Vec<OsString>, stdin: Option<Vec<u8>>, cwd: &Path) -> Result<Vec<u8>, MergeBlocked> {
        let raw = self.exec_raw(argv, stdin, Gh::caps(BOUND, LongLines::Kill), DEADLINE, cwd)?;
        if raw.timed_out {
            return Err(blocked(UNCERTAIN));
        }
        if raw.truncated {
            return Err(blocked("Operation response exceeded its bound"));
        }
        if raw.code != Some(0) {
            return Err(blocked(REJECTED));
        }
        Ok(raw.stdout)
    }

    fn argv<S: AsRef<str>>(parts: &[S]) -> Vec<OsString> {
        parts.iter().map(|p| OsString::from(p.as_ref())).collect()
    }

    /// `gh api` of `repos/<repo><suffix>`; a body makes it a POST unless a method is given.
    pub fn api(
        &self,
        repo: &str,
        suffix: &str,
        body: Option<&Value>,
        method: Option<&str>,
    ) -> Result<Value, MergeBlocked> {
        let method = method.unwrap_or(if body.is_some() { "POST" } else { "GET" });
        let path = format!("repos/{repo}{suffix}");
        let mut argv = Gh::argv(&[
            &self.program,
            "api",
            "--hostname",
            "github.com",
            "--method",
            method,
            &path,
        ]);
        let stdin = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        if stdin.is_some() {
            argv.extend(Gh::argv(&["--input", "-"]));
        }
        let out = self.exec(argv, stdin, &self.cwd)?;
        serde_json::from_slice(&out).map_err(|_| blocked("GitHub returned an invalid response"))
    }

    /// A Git command in `cwd`; its standard output.
    pub fn git(&self, cwd: &Path, args: &[&str]) -> Result<String, MergeBlocked> {
        let mut parts = vec!["git"];
        parts.extend(args);
        let out = self.exec(Gh::argv(&parts), None, cwd)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// The raw log of one Actions job: bounded in size and time, with no headers, download address or error text.
    pub fn job_log(&self, repo: &str, job_id: u64, maximum: usize) -> Result<Vec<u8>, MergeBlocked> {
        let path = format!("repos/{repo}/actions/jobs/{job_id}/logs");
        let argv = Gh::argv(&[
            &self.program,
            "api",
            "--hostname",
            "github.com",
            "--method",
            "GET",
            &path,
        ]);
        let caps = StreamCaps {
            line: 1 << 20,
            general: maximum.max(1),
            session: maximum.max(1),
            long_lines: LongLines::Skip,
        };
        let raw = self
            .exec_raw(argv, None, caps, Duration::from_secs(60), &self.cwd)
            .map_err(|_| blocked("CI job logs are unavailable"))?;
        if raw.timed_out {
            return Err(blocked("CI job log read timed out"));
        }
        if raw.truncated {
            return Err(blocked("CI job logs exceed the bounded read"));
        }
        if raw.code != Some(0) {
            return Err(blocked("CI job logs are unavailable"));
        }
        Ok(raw.stdout)
    }

    fn push(&self, repo: &str, refspec: &str, lease: Option<&str>) -> Result<(), MergeBlocked> {
        self.remote(repo, "push", refspec, lease)
    }

    /// IDEAS-01: fetches one ref of the repository into the checkout, with the same credential rules as a push.
    fn fetch(&self, repo: &str, refspec: &str) -> Result<(), MergeBlocked> {
        self.remote(repo, "fetch", refspec, None)
    }

    fn remote(&self, repo: &str, verb: &str, refspec: &str, lease: Option<&str>) -> Result<(), MergeBlocked> {
        let mut parts: Vec<String> = [
            "git",
            "-c",
            "credential.interactive=false",
            "-c",
            "http.followRedirects=false",
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for config in &self.git_config {
            parts.push("-c".into());
            parts.push(config.clone());
        }
        parts.push(verb.into());
        parts.push(if verb == "push" { "--porcelain" } else { "--no-tags" }.into());
        if let Some(lease) = lease {
            parts.push(format!("--force-with-lease={lease}"));
        }
        parts.push(format!("https://github.com/{repo}.git"));
        parts.push(refspec.to_string());
        self.exec(Gh::argv(&parts), None, &self.cwd).map(|_| ())
    }
}

// ------------------------------------------------------------------------------------------------------ value helpers

static NULL: Value = Value::Null;

fn at<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    path.iter().fold(value, |v, key| v.get(*key).unwrap_or(&NULL))
}

fn text_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    at(value, path).as_str()
}

fn is_true(value: &Value) -> bool {
    value == &Value::Bool(true)
}

fn is_false(value: &Value) -> bool {
    value == &Value::Bool(false)
}

/// Python truth.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(value or "")`.
fn text_or_empty(value: &Value) -> String {
    match value {
        v if !truthy(v) => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_sha(value: Option<&str>) -> bool {
    value.is_some_and(is_revision)
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Python's `urllib.parse.quote`: unreserved characters and `safe` stay, every other byte becomes `%XX`.
pub fn quote(text: &str, safe: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || "_.-~".contains(c) || safe.contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn quote_plus(text: &str) -> String {
    quote(text, " ").replace(' ', "+")
}

fn in_flight(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("queued" | "in_progress" | "waiting" | "requested" | "pending")
    )
}

// ------------------------------------------------------------------------------------------------------ the trait

/// What a publication needs from a code host.
pub trait Forge {
    /// The destination branch is still the tested base. With `unpublished` a moved destination is recorded for
    /// integration; with `protection` the enrolled strict protection policy is required too. Returns the branch row.
    fn checked_target(&self, unpublished: bool, protection: bool) -> Result<Value, MergeBlocked>;
    /// A pull request row belongs to this repository, this tested head, this source branch and this destination.
    fn checked_pr(&self, number: u64, row: &Value) -> Result<(), MergeBlocked>;
    /// Whether checks or reviews still wait. A terminal failure is never "waiting": it stops, and a repairable one asks
    /// for a diagnosis.
    fn checks_waiting(&self, row: &Value) -> Result<bool, Stop>;
    /// The read-only diagnosis of a known open pull request whose checks failed; it never merges or reruns anything.
    fn ci_failed(&self, number: u64, checks: &[Value]) -> Result<CiFailure, MergeBlocked>;
    /// Fast-forwards the destination to the tested head, with no pull request, never forced.
    fn push_direct(&self, tree: &str) -> Result<MergeReceipt, MergeBlocked>;
    /// Publishes the tested head: directly for an enrolled non-default branch, otherwise through its exact pull request;
    /// a pull-request-only request (EMPTY-TARGET-PR-01) opens that pull request and merges nothing. A request that
    /// names the branch a missing destination is created from (NEW-TARGET-BRANCH-01) creates it there first.
    fn publish(&self, options: PublishOptions) -> Result<Publication, MergeBlocked>;
}

/// The forge over the `gh` command.
pub struct GitHubForge {
    spec: MergeSpec,
    gh: Gh,
    workdir: PathBuf,
    evidence: Evidence,
    pacer: Arc<dyn Pacer>,
    secrets: Vec<String>,
}

impl GitHubForge {
    /// A forge for one validated request, run in the verified source checkout `workdir`.
    pub fn new(spec: MergeSpec, gh: Gh, workdir: &Path) -> Result<GitHubForge, MergeBlocked> {
        let checked = gh
            .git(workdir, &["check-ref-format", "--branch", &spec.target])
            .map_err(|_| blocked("Invalid enrolled destination branch"))?;
        if checked != spec.target {
            return Err(blocked("Invalid enrolled destination branch"));
        }
        Ok(GitHubForge {
            evidence: Evidence::new(&spec.evidence),
            spec,
            gh,
            workdir: workdir.to_path_buf(),
            pacer: Arc::new(RealPacer),
            secrets: env_secrets(),
        })
    }

    pub fn with_pacer(mut self, pacer: Arc<dyn Pacer>) -> GitHubForge {
        self.pacer = pacer;
        self
    }

    /// Secret values removed from every diagnostic (default: the secret-named environment variables).
    pub fn with_secrets(mut self, secrets: Vec<String>) -> GitHubForge {
        self.secrets = secrets;
        self
    }

    pub fn spec(&self) -> &MergeSpec {
        &self.spec
    }

    fn api(&self, suffix: &str) -> Result<Value, MergeBlocked> {
        self.gh.api(&self.spec.repo, suffix, None, None)
    }

    fn branch_path(&self) -> String {
        format!("/branches/{}", quote(&self.spec.target, ""))
    }

    fn git(&self, args: &[&str]) -> Result<String, MergeBlocked> {
        self.gh.git(&self.workdir, args)
    }

    fn progress(&self, value: Value) -> Result<(), MergeBlocked> {
        self.evidence.write(PROGRESS_RECEIPT, &value)
    }

    /// Both repositories of a pull request row are this one.
    fn same_repository(&self, row: &Value) -> bool {
        ["head", "base"]
            .iter()
            .all(|side| text_at(row, &[side, "repo", "full_name"]).is_some_and(|n| eq_ci(n, &self.spec.repo)))
    }

    fn check_page(&self, kind: &str, page: u32) -> Result<Value, MergeBlocked> {
        let head = &self.spec.head;
        let suffix = if kind == "checks" {
            format!("/commits/{head}/check-runs?filter=latest&per_page=100&page={page}")
        } else {
            format!("/commits/{head}/status?per_page=100&page={page}")
        };
        self.api(&suffix)
    }
}

const WAITING_BOUND: &str = "Check metadata is unavailable or exceeds the bounded poll";

impl Forge for GitHubForge {
    fn checked_target(&self, unpublished: bool, protection: bool) -> Result<Value, MergeBlocked> {
        let branch = self.api(&self.branch_path())?;
        let current = text_at(&branch, &["commit", "sha"]);
        if current != Some(self.spec.base.as_str()) {
            if unpublished && let Some(current) = current.filter(|c| is_revision(c)) {
                // Nothing was pushed yet, so the controller may integrate the newer destination and retest.
                self.evidence.write(
                    MOVED_RECEIPT,
                    &json!({"target_branch": self.spec.target, "target_head": current, "tested_base": self.spec.base,
                            "head": self.spec.head, "source_branch": self.spec.source}),
                )?;
            }
            return Err(blocked("Destination changed; integrate and retest before publication"));
        }
        if !self.spec.require_protection || !protection {
            // The normal PR merge API (or GitHub's push rules) enforces the repository's own rules. This mode never adds
            // an administrator or bypass flag or changes branch settings.
            return Ok(branch);
        }
        self.checked_protection(&branch)?;
        Ok(branch)
    }

    fn checked_pr(&self, number: u64, row: &Value) -> Result<(), MergeBlocked> {
        let (head, base) = (at(row, &["head"]), at(row, &["base"]));
        let known = self.spec.expected_pr;
        let number_ok = match row.get("number") {
            None => true,
            Some(n) => n.as_u64() == Some(number),
        };
        if !head.is_object()
            || !base.is_object()
            || text_at(head, &["sha"]) != Some(self.spec.head.as_str())
            || text_at(base, &["ref"]) != Some(self.spec.target.as_str())
            || !number_ok
        {
            return Err(blocked("Pull request source or destination changed"));
        }
        if let Some(expected) = known
            && row.get("number").and_then(Value::as_u64) != Some(expected)
        {
            return Err(blocked("Recorded pull request identity is missing or changed"));
        }
        let source_ok = match head.get("ref") {
            None => known.is_none(),
            Some(r) => r.as_str() == Some(self.spec.source.as_str()),
        };
        if !source_ok {
            return Err(blocked("Pull request repository or source branch changed"));
        }
        for side in [head, base] {
            let repo_ok = match side.get("repo") {
                None if known.is_none() => true,
                other => other
                    .and_then(|r| r.get("full_name"))
                    .and_then(Value::as_str)
                    .is_some_and(|n| eq_ci(n, &self.spec.repo)),
            };
            if !repo_ok {
                return Err(blocked("Pull request repository or source branch changed"));
            }
        }
        Ok(())
    }

    fn checks_waiting(&self, row: &Value) -> Result<bool, Stop> {
        let mut waiting = false;
        let mut failed: Vec<Value> = Vec::new();
        let mut terminal: Option<&str> = None;
        let mut repairable = true;
        for (kind, field) in [("checks", "check_runs"), ("statuses", "statuses")] {
            let mut seen: i64 = 0;
            let mut expected_total: Option<i64> = None;
            for page in 1..=5u32 {
                let response = self.check_page(kind, page)?;
                let total = response.get("total_count").and_then(Value::as_i64);
                let items = response.get(field).and_then(Value::as_array);
                let (Some(total), Some(items)) = (total, items) else {
                    return Err(blocked(WAITING_BOUND).into());
                };
                if !(0..=500).contains(&total)
                    || items.len() > 100
                    || seen + items.len() as i64 > total
                    || expected_total.is_some_and(|e| e != total)
                {
                    return Err(blocked(WAITING_BOUND).into());
                }
                expected_total = Some(total);
                if kind == "statuses" {
                    let state = text_at(&response, &["state"]);
                    let same_source = response
                        .get("sha")
                        .is_none_or(|s| s.as_str() == Some(self.spec.head.as_str()));
                    if !matches!(state, Some("pending" | "success" | "failure" | "error")) || !same_source {
                        return Err(
                            blocked("Repository status metadata is unknown or belongs to different source").into(),
                        );
                    }
                    if matches!(state, Some("failure" | "error")) {
                        terminal = Some("A repository status check failed; publication needs attention");
                        repairable = false;
                    }
                }
                for item in items {
                    if !item.is_object() {
                        return Err(blocked("Invalid repository check metadata").into());
                    }
                    if kind == "checks" {
                        self.observe_check(item, &mut waiting, &mut failed, &mut terminal, &mut repairable)?;
                    } else {
                        match text_at(item, &["state"]) {
                            Some("error" | "failure") => {
                                terminal = Some("A repository status check failed; publication needs attention");
                                repairable = false;
                            }
                            Some("pending") => waiting = true,
                            Some("success") => {}
                            _ => {
                                return Err(blocked("Repository status outcome is unknown; inspect publication").into());
                            }
                        }
                    }
                }
                seen += items.len() as i64;
                if seen >= total {
                    break;
                }
                if items.is_empty() || page == 5 {
                    return Err(blocked("Repository check pagination was incomplete; inspect publication").into());
                }
            }
        }
        let listed = |key: &str| match row.get(key) {
            None => Some(false),
            Some(Value::Array(items)) => Some(!items.is_empty()),
            Some(_) => None,
        };
        let (Some(reviewers), Some(teams)) = (listed("requested_reviewers"), listed("requested_teams")) else {
            return Err(blocked("Repository review state is unknown").into());
        };
        if waiting {
            return Ok(true);
        }
        if let Some(terminal) = terminal {
            if self.spec.ci_autofix && repairable && !failed.is_empty() {
                failed.truncate(8);
                return Err(Stop::ChecksFailed(failed));
            }
            return Err(blocked(terminal).into());
        }
        let unknown = at(row, &["mergeable"]).is_null()
            && (matches!(row.get("mergeable_state"), None | Some(Value::Null))
                || text_at(row, &["mergeable_state"]) == Some("unknown"));
        Ok(reviewers || teams || unknown)
    }

    fn ci_failed(&self, number: u64, checks: &[Value]) -> Result<CiFailure, MergeBlocked> {
        let row = self.api(&format!("/pulls/{number}"))?;
        self.checked_pr(number, &row)?;
        if !is_false(at(&row, &["merged"]))
            || text_at(&row, &["state"]) != Some("open")
            || is_true(at(&row, &["draft"]))
            || text_at(&row, &["head", "ref"]) != Some(self.spec.source.as_str())
            || !self.same_repository(&row)
        {
            return Err(blocked("CI recovery requires the exact known open unmerged PR"));
        }
        let branch = self.api(&self.branch_path())?;
        let target_head = text_at(&branch, &["commit", "sha"]);
        if text_at(&branch, &["name"]) != Some(self.spec.target.as_str()) || !is_sha(target_head) {
            return Err(blocked("CI recovery destination identity is unavailable"));
        }
        let target_head = target_head.unwrap_or_default().to_string();
        let mut records = Vec::new();
        let mut diagnostics = Vec::new();
        let mut remaining = DIAGNOSTIC_MAX;
        let mut logs_remaining = LOG_MAX;
        for item in checks {
            let Some(check_id) = item.get("id").and_then(Value::as_u64) else {
                return Err(blocked("CI check changed while collecting diagnosis"));
            };
            let check = self.api(&format!("/check-runs/{check_id}"))?;
            if check.get("id").and_then(Value::as_u64) != Some(check_id)
                || text_at(&check, &["head_sha"]) != Some(self.spec.head.as_str())
                || text_at(&check, &["status"]) != Some("completed")
                || text_at(&check, &["conclusion"]) != Some("failure")
            {
                return Err(blocked("CI check changed while collecting diagnosis"));
            }
            let name = text_at(&check, &["name"]).unwrap_or("Failed check");
            let mut record = CheckRecord {
                id: check_id,
                name: take_chars(&safe_excerpt(name, &self.secrets), 160),
                conclusion: "failure".into(),
                run_id: None,
                job_id: None,
            };
            let mut excerpts: Vec<String> = Vec::new();
            let output = at(&check, &["output"]);
            if output.is_object() {
                for field in ["summary", "text"] {
                    excerpts.push(take_chars(&text_or_empty(at(output, &[field])), 4000));
                }
            }
            if let Ok(Value::Array(annotations)) =
                self.api(&format!("/check-runs/{check_id}/annotations?per_page=20&page=1"))
                && annotations.len() <= 20
            {
                excerpts.extend(
                    annotations
                        .iter()
                        .filter(|a| a.is_object())
                        .map(|a| take_chars(&text_or_empty(at(a, &["message"])), 1000)),
                );
            }
            let mut snippet = error_windows(&excerpts.join("\n"), &self.secrets, SNIPPET_MAX.min(remaining));
            let job_ref = actions_ref(&self.spec.repo, text_at(&check, &["details_url"]).unwrap_or_default());
            if let Some(job_ref) = job_ref
                && logs_remaining > 0
                && remaining > 0
            {
                let job = self.api(&format!("/actions/jobs/{}", job_ref.job_id))?;
                let check_url = format!("https://api.github.com/repos/{}/check-runs/{check_id}", self.spec.repo);
                if job.get("id").and_then(Value::as_u64) != Some(job_ref.job_id)
                    || job.get("run_id").and_then(Value::as_u64) != Some(job_ref.run_id)
                    || text_at(&job, &["head_sha"]) != Some(self.spec.head.as_str())
                    || text_at(&job, &["status"]) != Some("completed")
                    || text_at(&job, &["conclusion"]) != Some("failure")
                    || !text_at(&job, &["check_run_url"]).is_some_and(|u| eq_ci(u, &check_url))
                {
                    return Err(blocked(
                        "CI log job does not match the failed check and verified source",
                    ));
                }
                record.run_id = Some(job_ref.run_id);
                record.job_id = Some(job_ref.job_id);
                if let Ok(raw) = self.gh.job_log(&self.spec.repo, job_ref.job_id, logs_remaining) {
                    let windows = log_windows(&raw, &self.secrets, remaining);
                    if !windows.is_empty() {
                        snippet = windows;
                    }
                }
                // A failed bounded stream may already have consumed the whole allowance: never start a second raw
                // log download.
                logs_remaining = 0;
            }
            if !snippet.is_empty() && remaining > 0 {
                let text = take_chars(&safe_excerpt(&snippet, &self.secrets), remaining);
                remaining -= text.chars().count();
                diagnostics.push(Diagnostic { check_id, text });
            }
            records.push(record);
        }
        let current = self.api(&format!("/pulls/{number}"))?;
        self.checked_pr(number, &current)?;
        if !is_false(at(&current, &["merged"])) || text_at(&current, &["state"]) != Some("open") {
            return Err(blocked("PR outcome changed during CI diagnosis; reconcile publication"));
        }
        let failure = CiFailure {
            failed: true,
            pr_number: number,
            pr_url: self.spec.pr_url(number),
            head: self.spec.head.clone(),
            target_branch: self.spec.target.clone(),
            target_head,
            source_branch: self.spec.source.clone(),
            checks: records,
            diagnostics,
            observed_at: self.pacer.wall_s(),
        };
        self.evidence.write(
            CI_FAILED_RECEIPT,
            &serde_json::to_value(&failure).unwrap_or(Value::Null),
        )?;
        Ok(failure)
    }

    fn push_direct(&self, tree: &str) -> Result<MergeReceipt, MergeBlocked> {
        self.checked_target(true, false)?;
        self.git(&["merge-base", "--is-ancestor", &self.spec.base, &self.spec.head])?;
        self.progress(json!({"head": self.spec.head, "target_branch": self.spec.target, "phase": "pushing_direct"}))?;
        let refspec = format!("{}:refs/heads/{}", self.spec.head, self.spec.target);
        if let Err(error) = self.gh.push(&self.spec.repo, &refspec, None) {
            // Moved meanwhile: reported as such.
            self.checked_target(true, false)?;
            return Err(error);
        }
        let branch = self.api(&self.branch_path())?;
        if text_at(&branch, &["commit", "sha"]) != Some(self.spec.head.as_str()) {
            return Err(blocked(
                "GitHub has not confirmed the pushed destination; inspect publication",
            ));
        }
        let receipt = MergeReceipt {
            merged: true,
            target_branch: self.spec.target.clone(),
            head: self.spec.head.clone(),
            method: Some("direct_push".into()),
            pr_number: None,
            pr_url: None,
            merge_commit: self.spec.head.clone(),
            tree: tree.to_string(),
            // The destination holds the tested head itself.
            merged_tree: tree.to_string(),
        };
        self.evidence.write(RESULT_RECEIPT, &receipt.to_v1())?;
        Ok(receipt)
    }

    fn publish(&self, options: PublishOptions) -> Result<Publication, MergeBlocked> {
        let spec = &self.spec;
        if self.git(&["rev-parse", "HEAD"])? != spec.head
            || !self.git(&["status", "--porcelain", "--untracked-files=no"])?.is_empty()
        {
            return Err(blocked("Working source differs from the exact tested snapshot"));
        }
        let tree = self.git(&["rev-parse", &format!("{}^{{tree}}", spec.head)])?;
        if options.dry_run {
            // NEW-TARGET-BRANCH-01: a dry run creates nothing; it says it would create the missing destination.
            if let Some(from) = &spec.create_from
                && self.destination_head(&spec.target)?.is_none()
            {
                return Ok(Publication::DryRun(
                    json!({"dry_run": true, "repository": spec.repo, "target_branch": spec.target,
                           "head": spec.head, "source_branch": spec.source, "create_target_from": from}),
                ));
            }
            self.checked_target(false, true)?;
            return Ok(Publication::DryRun(
                json!({"dry_run": true, "repository": spec.repo, "target_branch": spec.target,
                       "head": spec.head, "source_branch": spec.source}),
            ));
        }
        if let Some(from) = &spec.create_from {
            self.create_target(from)?;
        }
        if spec.direct {
            return self.push_direct(&tree).map(Publication::Merged);
        }
        match &spec.idea {
            Some(IdeaPublication::Branch { recorded }) => {
                return self
                    .land_in_idea_branch(&tree, recorded.as_deref())
                    .map(Publication::Idea);
            }
            Some(IdeaPublication::PullRequest { .. }) => return self.publish_idea_pull_request(&tree, options),
            None => {}
        }
        let existing = self.existing_pull_request()?;
        if spec.expected_pr.is_none()
            && let Some(number) = self.foreign_pull_request(&existing)
        {
            return Err(self.occupied(
                json!({"pr_number": number}),
                "Publication branch already has a pull request of different source",
            ));
        }
        if spec.pull_request_only {
            return self.open_only(existing).map(Publication::Opened);
        }
        let list = match existing.as_array() {
            Some(list) if list.len() <= 1 => list,
            _ => return Err(blocked("Ambiguous prior PR; inspect before retrying")),
        };
        let pr = match list.first() {
            Some(pr) => pr.clone(),
            None => self.open_pull_request(true)?,
        };
        let number = match pr.get("number").and_then(Value::as_u64) {
            Some(n) if n > 0 => n,
            _ => return Err(blocked("Missing pull request identity")),
        };
        self.progress(json!({"head": spec.head, "pr_number": number, "phase": "pr_created"}))?;
        let started = self.pacer.now_us();
        let deadline = started + options.wait.as_micros() as u64;
        // A pull request that is neither clean nor visibly waiting may be GitHub catching up (the last check finished
        // between the two reads, mergeability not recomputed yet, a required job not queued yet), so a short wait that
        // defers pending checks reads it again for this long before calling it final. Without deferral the enrolled
        // wait stands.
        let settled = if options.defer_pending {
            started + options.wait.max(SETTLE).as_micros() as u64
        } else {
            deadline
        };
        let merged = loop {
            let row = self.api(&format!("/pulls/{number}"))?;
            self.checked_pr(number, &row)?;
            if is_true(at(&row, &["merged"])) {
                break row;
            }
            if text_at(&row, &["state"]) == Some("closed") {
                return Err(blocked("Pull request was closed without merging; inspect publication"));
            }
            if options.defer_pending
                && (!is_false(at(&row, &["merged"]))
                    || text_at(&row, &["state"]) != Some("open")
                    || is_true(at(&row, &["draft"])))
            {
                return Err(blocked("Pull request is not an exact open publication request"));
            }
            let mut waiting = if options.defer_pending {
                match self.checks_waiting(&row) {
                    Ok(w) => w,
                    Err(Stop::ChecksFailed(checks)) => {
                        return self.ci_failed(number, &checks).map(Publication::CiFailed);
                    }
                    Err(Stop::Blocked(error)) => return Err(error),
                }
            } else {
                false
            };
            self.checked_target(false, true)?;
            // A newly created PR can briefly look clean before workflows register. Persist its identity first; only a
            // later anchored poll may publish it.
            if options.defer_pending && spec.expected_pr.is_none() {
                waiting = true;
            }
            // GitHub evaluates required checks and reviews; neither an administrator nor a bypass switch exists here.
            if is_true(at(&row, &["mergeable"])) && text_at(&row, &["mergeable_state"]) == Some("clean") && !waiting {
                self.gh.api(
                    &spec.repo,
                    &format!("/pulls/{number}/merge"),
                    Some(&json!({"sha": spec.head, "merge_method": "merge"})),
                    Some("PUT"),
                )?;
                // Read the actual state after the mutation: a lost or ambiguous answer never implies success.
                break self.api(&format!("/pulls/{number}"))?;
            }
            let now = self.pacer.now_us();
            if now >= deadline && (waiting || now >= settled) {
                let state = row.get("mergeable_state");
                let state_ok = matches!(state, None | Some(Value::Null))
                    || matches!(
                        state.and_then(Value::as_str),
                        Some("unknown" | "blocked" | "unstable" | "behind" | "clean")
                    );
                if options.defer_pending
                    && is_false(at(&row, &["merged"]))
                    && text_at(&row, &["state"]) == Some("open")
                    && !is_true(at(&row, &["draft"]))
                    && state_ok
                    && waiting
                {
                    let pending = PendingPublication {
                        pending: true,
                        pr_number: number,
                        pr_url: spec.pr_url(number),
                        head: spec.head.clone(),
                        target_branch: spec.target.clone(),
                        phase: "waiting_checks".into(),
                    };
                    self.evidence.write(
                        super::merge::PENDING_RECEIPT,
                        &serde_json::to_value(&pending).unwrap_or(Value::Null),
                    )?;
                    return Ok(Publication::Pending(pending));
                }
                return Err(blocked(
                    "PR remains pending normal checks/reviews; it has not been marked Done",
                ));
            }
            let until = if now >= deadline { settled } else { deadline };
            self.pacer.pause(Duration::from_micros((until - now).min(10_000_000)));
        };
        let commit_sha = text_at(&merged, &["merge_commit_sha"]).filter(|c| is_revision(c));
        let (true, Some(commit_sha)) = (is_true(at(&merged, &["merged"])), commit_sha) else {
            return Err(blocked("GitHub has not confirmed the completed merge"));
        };
        if text_at(&merged, &["head", "sha"]) != Some(spec.head.as_str())
            || text_at(&merged, &["base", "ref"]) != Some(spec.target.as_str())
        {
            return Err(blocked(
                "The final merged source or destination differs; inspect publication",
            ));
        }
        let commit = self.api(&format!("/git/commits/{commit_sha}"))?;
        let merged_tree = text_at(&commit, &["tree", "sha"]).unwrap_or_default().to_string();
        if merged_tree != tree {
            return Err(blocked(
                "Merged tree differs from tested source; publication needs operator inspection",
            ));
        }
        let receipt = MergeReceipt {
            merged: true,
            target_branch: spec.target.clone(),
            head: spec.head.clone(),
            method: None,
            pr_number: Some(number),
            pr_url: Some(spec.pr_url(number)),
            merge_commit: commit_sha.to_string(),
            tree,
            merged_tree,
        };
        self.evidence.write(RESULT_RECEIPT, &receipt.to_v1())?;
        self.evidence.clear_pending();
        Ok(Publication::Merged(receipt))
    }
}

impl GitHubForge {
    /// The destination row shows the enrolled strict protection: strict named status checks, administrator
    /// enforcement and no force pushes.
    fn checked_protection(&self, branch: &Value) -> Result<(), MergeBlocked> {
        if !truthy(at(branch, &["protected"])) {
            return Err(blocked("Destination lacks the enrolled strict protection policy"));
        }
        let rules = self.api(&format!("{}/protection", self.branch_path()))?;
        let checks = at(&rules, &["required_status_checks"]);
        let named = truthy(at(checks, &["contexts"])) || truthy(at(checks, &["checks"]));
        if !is_true(at(checks, &["strict"]))
            || !named
            || !is_true(at(&rules, &["enforce_admins", "enabled"]))
            || is_true(at(&rules, &["allow_force_pushes", "enabled"]))
        {
            return Err(blocked(
                "Require strict status checks, administrator enforcement and disabled force pushes",
            ));
        }
        Ok(())
    }

    /// NEW-TARGET-BRANCH-01: the head of a branch of the repository, or `None` when GitHub has no such branch.
    fn destination_head(&self, branch: &str) -> Result<Option<String>, MergeBlocked> {
        let reader = GitHubReader::new(self.gh.clone(), &self.spec.repo);
        match reader.read(&format!("/branches/{}", quote(branch, ""))) {
            Ok(row) => text_at(&row, &["commit", "sha"])
                .filter(|c| is_revision(c))
                .map(|c| Some(c.to_string()))
                .ok_or_else(|| blocked("The head of a branch is unavailable; inspect publication")),
            Err(ReadError::NotFound) => Ok(None),
            Err(_) => Err(blocked("A branch could not be read; inspect publication")),
        }
    }

    /// NEW-TARGET-BRANCH-01: creates the missing destination at the head of `from` (the default branch), create-only:
    /// a destination that exists is left as it is, and GitHub refuses a reference that exists (a publication that
    /// created it meanwhile), so a branch is never moved. Whatever GitHub answers, the destination is read back:
    /// at the head it was created from, its receipt is written for the controller (whichever publication created it);
    /// at another head it is published as any destination (a moved one is recorded as moved); missing after a few
    /// reads (GitHub may not show a branch at once), nothing is published.
    fn create_target(&self, from: &str) -> Result<(), MergeBlocked> {
        let spec = &self.spec;
        if self.destination_head(&spec.target)?.is_some() {
            return Ok(());
        }
        let reader = GitHubReader::new(self.gh.clone(), &spec.repo);
        if reader.default_branch().as_deref() != Some(from) {
            return Err(blocked(
                "A destination branch is created only from the repository's default branch; inspect publication",
            ));
        }
        let Some(origin) = self.destination_head(from)? else {
            return Err(blocked(
                "The branch the destination is created from is missing; inspect publication",
            ));
        };
        let progress = json!({"head": spec.head, "target_branch": spec.target, "from_branch": from, "commit": origin,
            "phase": "creating_destination"});
        self.progress(progress)?;
        // A refused or lost answer (an existing reference is refused with 422) is settled by reading the branch.
        let _ = self.gh.api(
            &spec.repo,
            "/git/refs",
            Some(&json!({"ref": format!("refs/heads/{}", spec.target), "sha": origin})),
            Some("POST"),
        );
        let mut current = self.destination_head(&spec.target)?;
        for _ in 0..CREATED_READS {
            if current.is_some() {
                break;
            }
            self.pacer.pause(CREATED_READ_PAUSE);
            current = self.destination_head(&spec.target)?;
        }
        match current {
            Some(current) if current == origin => self.evidence.write(
                CREATED_RECEIPT,
                &json!({"target_branch": spec.target, "from_branch": from, "commit": origin,
                        "observed_at": self.pacer.wall_s(), "verified_via": "github_api"}),
            ),
            Some(_) => Ok(()),
            None => Err(blocked(
                "GitHub did not create the destination branch; nothing was published",
            )),
        }
    }

    /// IDEAS-01: the head of a branch of the repository, or `None` when GitHub has no such branch.
    fn branch_head(&self, branch: &str) -> Result<Option<String>, MergeBlocked> {
        let reader = GitHubReader::new(self.gh.clone(), &self.spec.repo);
        match reader.read(&format!("/branches/{}", quote(branch, ""))) {
            Ok(row) => text_at(&row, &["commit", "sha"])
                .filter(|c| is_revision(c))
                .map(|c| Some(c.to_string()))
                .ok_or_else(|| blocked("The idea branch head is unavailable; inspect publication")),
            Err(ReadError::NotFound) => Ok(None),
            Err(_) => Err(blocked("The idea branch could not be read; inspect publication")),
        }
    }

    /// Whether `ancestor` is the tested head or one of its ancestors in the checkout.
    fn reaches(&self, ancestor: &str) -> bool {
        ancestor == self.spec.head
            || self
                .git(&["merge-base", "--is-ancestor", ancestor, &self.spec.head])
                .is_ok()
    }

    /// IDEAS-01: lands the tested head in the idea branch (`target`), only when the branch is the idea's: absent
    /// before the idea's first landing (`recorded` is `None`; a branch already at the tested head is a retried
    /// landing), else descending from the head the controller recorded, so a branch another publication took is never
    /// pushed to. An absent branch is created at the tested head (a lease that it does not exist); one at an ancestor
    /// of the tested head is fast-forwarded (a lease on its head); a moved one gets a merge commit of its head and the
    /// tested head, pushed with a lease on its head when the merge is clean. A conflict pushes nothing and is reported
    /// as a moved destination. GitHub's branch head is re-read before the receipt, and a merge commit's parents must be
    /// exactly the branch head and the tested head.
    fn land_in_idea_branch(&self, tree: &str, recorded: Option<&str>) -> Result<Value, MergeBlocked> {
        let spec = &self.spec;
        let branch = format!("refs/heads/{}", spec.target);
        let current = self.branch_head(&spec.target)?;
        let local = "refs/kordlet/idea-base";
        if let Some(current) = current.as_deref().filter(|c| *c != spec.head && !self.reaches(c)) {
            self.gh.fetch(&spec.repo, &format!("+{branch}:{local}"))?;
            if self.git(&["rev-parse", local])? != current {
                return Err(blocked("The idea branch moved while it was read; inspect publication"));
            }
        }
        let foreign = |why: &str| {
            Err(blocked(&format!(
                "The branch {} on GitHub {why}, so it is not this idea's; nothing was pushed",
                spec.target
            )))
        };
        match (current.as_deref(), recorded) {
            (None, None) => {}
            (Some(c), None) if c == spec.head => {}
            (Some(_), None) => return foreign("already exists before the idea's first card landed"),
            (None, Some(_)) => return foreign("is missing although the idea recorded its head"),
            (Some(c), Some(h)) => {
                if c != h && self.git(&["merge-base", "--is-ancestor", h, c]).is_err() {
                    return foreign("does not descend from the idea's recorded head");
                }
            }
        }
        let direct = |created: bool| {
            let mut receipt = json!({"merged": true, "method": "direct_push", "target_branch": spec.target,
                "head": spec.head, "merge_commit": spec.head, "tree": tree, "merged_tree": tree});
            if created {
                receipt["created"] = json!(true);
            }
            receipt
        };
        self.progress(json!({"head": spec.head, "target_branch": spec.target, "phase": "landing_in_idea_branch"}))?;
        let (receipt, expected) = match current {
            None => {
                self.gh.push(
                    &spec.repo,
                    &format!("{}:{branch}", spec.head),
                    Some(&format!("{branch}:")),
                )?;
                (direct(true), spec.head.clone())
            }
            Some(current) if current == spec.head => (direct(false), spec.head.clone()),
            Some(current) if self.reaches(&current) => {
                self.gh.push(
                    &spec.repo,
                    &format!("{}:{branch}", spec.head),
                    Some(&format!("{branch}:{current}")),
                )?;
                (direct(false), spec.head.clone())
            }
            Some(current) => {
                let Ok(merged) = self.git(&["merge-tree", "--write-tree", &current, &spec.head]) else {
                    self.evidence.write(
                        MOVED_RECEIPT,
                        &json!({"target_branch": spec.target, "target_head": current, "tested_base": spec.base,
                                "head": spec.head, "source_branch": spec.source}),
                    )?;
                    return Err(blocked("Destination changed; integrate and retest before publication"));
                };
                let merged_tree = merged.lines().next().unwrap_or_default().to_string();
                let message = format!("Merge {} into {}", spec.title, spec.target);
                // The worker's own commit identity, as for the tested head.
                let commit = self.git(&[
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Kordlet",
                    "-c",
                    "user.email=kordlet@localhost",
                    "commit-tree",
                    &merged_tree,
                    "-p",
                    &current,
                    "-p",
                    &spec.head,
                    "-m",
                    &message,
                ])?;
                if !is_revision(&commit) || !is_revision(&merged_tree) {
                    return Err(blocked("The merge into the idea branch could not be made"));
                }
                self.gh.push(
                    &spec.repo,
                    &format!("{commit}:{branch}"),
                    Some(&format!("{branch}:{current}")),
                )?;
                let receipt = json!({"merged": true, "method": kordlet_types::link::IDEA_MERGE_METHOD,
                    "target_branch": spec.target, "head": spec.head, "base_head": current, "merge_commit": commit,
                    "tree": tree, "merged_tree": merged_tree});
                (receipt, commit)
            }
        };
        if self.branch_head(&spec.target)?.as_deref() != Some(expected.as_str()) {
            return Err(blocked("GitHub has not confirmed the idea branch; inspect publication"));
        }
        if expected != spec.head {
            let commit = self.api(&format!("/git/commits/{expected}"))?;
            let parents: Vec<&str> = at(&commit, &["parents"])
                .as_array()
                .map(|p| p.iter().filter_map(|x| text_at(x, &["sha"])).collect())
                .unwrap_or_default();
            if parents
                != [
                    text_at(&receipt, &["base_head"]).unwrap_or_default(),
                    spec.head.as_str(),
                ]
            {
                return Err(blocked(
                    "GitHub's merge commit does not join the idea branch and the tested head",
                ));
            }
        }
        self.evidence.write(RESULT_RECEIPT, &receipt)?;
        Ok(receipt)
    }

    /// IDEAS-01: the destination of the idea's pull request still is what the tested head contains (its head is the
    /// tested head or one of its ancestors), and, when enrolled, strictly protected. A destination that moved past
    /// it is recorded for the controller, which brings the finish run up to date and tests it again.
    fn checked_idea_target(&self) -> Result<(), MergeBlocked> {
        let branch = self.api(&self.branch_path())?;
        let current = text_at(&branch, &["commit", "sha"]).filter(|c| is_revision(c));
        let Some(current) = current else {
            return Err(blocked("The destination head is unavailable; inspect publication"));
        };
        if !self.reaches(current) {
            self.evidence.write(
                MOVED_RECEIPT,
                &json!({"target_branch": self.spec.target, "target_head": current, "tested_base": self.spec.base,
                        "head": self.spec.head, "source_branch": self.spec.source}),
            )?;
            return Err(blocked("Destination changed; integrate and retest before publication"));
        }
        if self.spec.require_protection {
            self.checked_protection(&branch)?;
        }
        Ok(())
    }

    /// IDEAS-01: the finish publication. The tested head goes to the idea branch only as a fast-forward (an idea
    /// branch it does not descend from is never replaced), its pull request into the target is opened or updated with
    /// the reviewed title and description, and the checks are awaited up to the step's wait. With `auto_merge` the
    /// worker merges it
    /// (squash) once its checks passed, only as the normal merge does: the destination unmoved (the tested head
    /// contains it) and strictly protected when enrolled, GitHub showing the pull request mergeable and clean, and the
    /// merged tree the tested tree. Otherwise, and while a merge check does not hold yet, the open pull request is
    /// reported. GitHub's own auto-merge is never turned on. A merge made on GitHub meanwhile is read back the same
    /// way.
    fn publish_idea_pull_request(&self, tree: &str, options: PublishOptions) -> Result<Publication, MergeBlocked> {
        let spec = &self.spec;
        let Some(IdeaPublication::PullRequest {
            title,
            body,
            auto_merge,
        }) = &spec.idea
        else {
            return Err(blocked("Unknown publication mode"));
        };
        // The idea branch only ever moves forward: at the tested head nothing is pushed, below it the tested head is
        // fast-forwarded onto it (a lease on the head read), and anything else is refused with nothing pushed.
        let branch = format!("refs/heads/{}", spec.source);
        match self.branch_head(&spec.source)? {
            Some(current) if current == spec.head => {}
            Some(current) if self.reaches(&current) => self.gh.push(
                &spec.repo,
                &format!("{}:{branch}", spec.head),
                Some(&format!("{branch}:{current}")),
            )?,
            Some(_) => {
                return Err(blocked(
                    "The idea branch on GitHub is not an ancestor of the tested head, so it is never replaced; nothing was pushed",
                ));
            }
            None => {
                return Err(blocked(
                    "The idea branch is missing on GitHub, so the tested head has nothing to fast-forward; nothing was pushed",
                ));
            }
        }
        if self.branch_head(&spec.source)?.as_deref() != Some(spec.head.as_str()) {
            return Err(blocked("GitHub has not confirmed the idea branch; inspect publication"));
        }
        self.progress(json!({"head": spec.head, "source_branch": spec.source, "phase": "pushed"}))?;
        let existing = self.existing_pull_request()?;
        let open: Vec<&Value> = existing
            .as_array()
            .map(|rows| rows.iter().filter(|r| text_at(r, &["state"]) == Some("open")).collect())
            .unwrap_or_default();
        let fields = json!({"title": title, "body": body});
        let pr = match open.as_slice() {
            [] => {
                let mut create = fields.clone();
                create["head"] = json!(spec.source);
                create["base"] = json!(spec.target);
                self.gh.api(&spec.repo, "/pulls", Some(&create), None)?
            }
            [row] => {
                let number = row.get("number").and_then(Value::as_u64).unwrap_or(0);
                self.gh
                    .api(&spec.repo, &format!("/pulls/{number}"), Some(&fields), Some("PATCH"))?
            }
            _ => return Err(blocked("Ambiguous prior PR; inspect before retrying")),
        };
        let number = match pr.get("number").and_then(Value::as_u64) {
            Some(n) if n > 0 => n,
            _ => return Err(blocked("Missing pull request identity")),
        };
        self.progress(json!({"head": spec.head, "pr_number": number, "phase": "pr_created"}))?;
        // A pull request the worker may merge: a destination that moved past the tested head, or is not protected as
        // enrolled, is reported before the checks are awaited, so the finish run brings the branch up to date and
        // tests it again.
        if *auto_merge {
            self.checked_idea_target()?;
        }
        let deadline = self.pacer.now_us() + options.wait.as_micros() as u64;
        let finished = |checks: &str| -> Result<Publication, MergeBlocked> {
            let receipt = json!({"method": kordlet_types::link::PUBLISH_IDEA_PULL_REQUEST, "pull_request_opened": true,
                "merged": false, "checks": checks, "pr_number": number, "pr_url": spec.pr_url(number),
                "head": spec.head, "target_branch": spec.target, "source_branch": spec.source});
            self.evidence.write(RESULT_RECEIPT, &receipt)?;
            Ok(Publication::Idea(receipt))
        };
        let merged = loop {
            let row = self.api(&format!("/pulls/{number}"))?;
            self.checked_pr(number, &row)?;
            if is_true(at(&row, &["merged"])) {
                break row;
            }
            if text_at(&row, &["state"]) != Some("open") {
                return Err(blocked("Pull request was closed without merging; inspect publication"));
            }
            let checks = match self.checks_waiting(&row) {
                Ok(true) => "pending",
                Ok(false) => "passed",
                Err(Stop::ChecksFailed(checks)) => return self.ci_failed(number, &checks).map(Publication::CiFailed),
                Err(Stop::Blocked(error)) => return Err(error),
            };
            if checks == "passed" && !*auto_merge {
                return finished(checks);
            }
            if checks == "passed" {
                // The checks of the normal merge path: a destination that moved past the tested head is reported, so
                // the finish run brings the branch up to date and tests it again.
                self.checked_idea_target()?;
                if is_true(at(&row, &["mergeable"])) && text_at(&row, &["mergeable_state"]) == Some("clean") {
                    self.gh.api(
                        &spec.repo,
                        &format!("/pulls/{number}/merge"),
                        Some(
                            &json!({"sha": spec.head, "merge_method": "squash", "commit_title": title,
                            "commit_message": body}),
                        ),
                        Some("PUT"),
                    )?;
                    // Read the actual state after the mutation: a lost or ambiguous answer never implies success.
                    break self.api(&format!("/pulls/{number}"))?;
                }
            }
            let now = self.pacer.now_us();
            if now >= deadline {
                return finished(checks);
            }
            self.pacer
                .pause(Duration::from_micros((deadline - now).min(10_000_000)));
        };
        let commit_sha = text_at(&merged, &["merge_commit_sha"]).filter(|c| is_revision(c));
        let (true, Some(commit_sha)) = (is_true(at(&merged, &["merged"])), commit_sha) else {
            return Err(blocked("GitHub has not confirmed the completed merge"));
        };
        if text_at(&merged, &["head", "sha"]) != Some(spec.head.as_str())
            || text_at(&merged, &["base", "ref"]) != Some(spec.target.as_str())
        {
            return Err(blocked(
                "The final merged source or destination differs; inspect publication",
            ));
        }
        let commit = self.api(&format!("/git/commits/{commit_sha}"))?;
        let merged_tree = text_at(&commit, &["tree", "sha"]).unwrap_or_default().to_string();
        if merged_tree != tree {
            return Err(blocked(
                "Merged tree differs from tested source; publication needs operator inspection",
            ));
        }
        let receipt = MergeReceipt {
            merged: true,
            target_branch: spec.target.clone(),
            head: spec.head.clone(),
            method: None,
            pr_number: Some(number),
            pr_url: Some(spec.pr_url(number)),
            merge_commit: commit_sha.to_string(),
            tree: tree.to_string(),
            merged_tree,
        };
        self.evidence.write(RESULT_RECEIPT, &receipt.to_v1())?;
        Ok(Publication::Merged(receipt))
    }

    /// One check run of the current head: waiting, terminal failure (and whether source repair could fix it), or an
    /// outcome nobody knows how to read.
    fn observe_check(
        &self,
        item: &Value,
        waiting: &mut bool,
        failed: &mut Vec<Value>,
        terminal: &mut Option<&'static str>,
        repairable: &mut bool,
    ) -> Result<(), MergeBlocked> {
        if text_at(item, &["head_sha"]) != Some(self.spec.head.as_str()) {
            return Err(blocked("Repository check belongs to different source"));
        }
        let (status, conclusion) = (text_at(item, &["status"]), text_at(item, &["conclusion"]));
        if matches!(
            conclusion,
            Some("failure" | "cancelled" | "action_required" | "timed_out" | "stale")
        ) {
            *terminal = Some("A repository check failed or was cancelled; publication needs attention");
            if conclusion != Some("failure") {
                *repairable = false;
            }
            let numbered = item.get("id").and_then(Value::as_u64).is_some_and(|n| n > 0);
            if conclusion == Some("failure") && status == Some("completed") && numbered {
                failed.push(item.clone());
                let url = text_at(item, &["details_url"]).unwrap_or_default();
                if let Some(job) = actions_ref(&self.spec.repo, url) {
                    let workflow = self.api(&format!("/actions/runs/{}", job.run_id))?;
                    if workflow.get("id").and_then(Value::as_u64) != Some(job.run_id)
                        || text_at(&workflow, &["head_sha"]) != Some(self.spec.head.as_str())
                    {
                        return Err(blocked("CI workflow identity differs from the verified source"));
                    }
                    let run_status = text_at(&workflow, &["status"]);
                    if in_flight(run_status) {
                        *waiting = true;
                    } else if run_status == Some("completed") && text_at(&workflow, &["conclusion"]) == Some("success")
                    {
                        // A superseding successful rerun can race the latest check list. Reobserve; do not repair it.
                        *waiting = true;
                    } else if run_status != Some("completed") {
                        return Err(blocked("CI workflow outcome is unknown"));
                    }
                }
            }
            return Ok(());
        }
        if in_flight(status) {
            *waiting = true;
        } else if status != Some("completed") || !matches!(conclusion, Some("success" | "neutral" | "skipped")) {
            return Err(blocked("Repository check outcome is unknown; inspect publication"));
        }
        Ok(())
    }

    /// PR-BRANCH-OCCUPIED-01: a pull request of the source branch into the destination that holds another change and
    /// is not this run's own (Kordlet writes `Kordlet run: <run id>` into the pull requests it opens): the name was
    /// used before, by another run or by hand, so this publication must not take it over.
    fn foreign_pull_request(&self, existing: &Value) -> Option<u64> {
        if self.spec.source == format!("{}{}", super::merge::RUN_SOURCE_PREFIX, self.spec.run_id) {
            // The run's own `codex/kordlet/<run id>` branch: no other run publishes from it.
            return None;
        }
        let own = format!("Kordlet run: {}", self.spec.run_id);
        existing.as_array()?.iter().find_map(|row| {
            let other_head = text_at(row, &["head", "sha"]) != Some(self.spec.head.as_str());
            let ours = text_at(row, &["body"]).is_some_and(|body| body.lines().any(|line| line.trim() == own));
            (other_head && !ours)
                .then(|| row.get("number").and_then(Value::as_u64))
                .flatten()
        })
    }

    /// PR-BRANCH-OCCUPIED-01: records that the source branch is taken (by `by`: its head, or a pull request) and
    /// refuses; nothing was pushed, so the controller may publish from another name.
    fn occupied(&self, by: Value, text: &str) -> MergeBlocked {
        let spec = &self.spec;
        let receipt = json!({"source_branch": spec.source, "head": spec.head, "target_branch": spec.target,
                             "occupied_by": by});
        match self.evidence.write(OCCUPIED_RECEIPT, &receipt) {
            Ok(()) => blocked(text),
            Err(error) => error,
        }
    }

    /// The pull request a publication already has: the recorded one, else every pull request of the source branch
    /// into the destination, in any state.
    fn existing_pull_request(&self) -> Result<Value, MergeBlocked> {
        let spec = &self.spec;
        match spec.expected_pr {
            Some(expected) => {
                let recorded = self.api(&format!("/pulls/{expected}"))?;
                self.checked_pr(expected, &recorded)?;
                Ok(Value::Array(vec![recorded]))
            }
            None => {
                let owner = spec.repo.split('/').next().unwrap_or_default();
                let query = format!(
                    "state=all&head={}&base={}",
                    quote_plus(&format!("{owner}:{}", spec.source)),
                    quote_plus(&spec.target)
                );
                self.api(&format!("/pulls?{query}"))
            }
        }
    }

    /// EMPTY-TARGET-PR-01: pushes the tested head to the source branch, opens its pull request into the destination
    /// (or finds the one already open) and merges nothing. Nothing merges, so the destination's protection is not
    /// required; it must still be the tested base, as for a merge. GitHub's answer is re-read before the receipt.
    fn open_only(&self, existing: Value) -> Result<PullRequestReceipt, MergeBlocked> {
        let spec = &self.spec;
        let pr = match existing.as_array().map(Vec::as_slice) {
            Some([]) => self.open_pull_request(false)?,
            Some([pr]) => pr.clone(),
            _ => return Err(blocked("Ambiguous prior PR; inspect before retrying")),
        };
        let number = match pr.get("number").and_then(Value::as_u64) {
            Some(n) if n > 0 => n,
            _ => return Err(blocked("Missing pull request identity")),
        };
        self.progress(json!({"head": spec.head, "pr_number": number, "phase": "pr_created"}))?;
        let row = self.api(&format!("/pulls/{number}"))?;
        self.checked_pr(number, &row)?;
        if !is_false(at(&row, &["merged"]))
            || text_at(&row, &["state"]) != Some("open")
            || text_at(&row, &["head", "ref"]) != Some(spec.source.as_str())
            || !self.same_repository(&row)
        {
            return Err(blocked(
                "The pull request is not open from the exact tested head; inspect publication",
            ));
        }
        let receipt = PullRequestReceipt {
            pull_request_opened: true,
            merged: false,
            method: PULL_REQUEST_ONLY.into(),
            target_branch: spec.target.clone(),
            head: spec.head.clone(),
            source_branch: spec.source.clone(),
            pr_number: number,
            pr_url: spec.pr_url(number),
        };
        self.evidence.write(RESULT_RECEIPT, &receipt.to_v1())?;
        self.evidence.clear_pending();
        Ok(receipt)
    }

    fn open_pull_request(&self, protection: bool) -> Result<Value, MergeBlocked> {
        let spec = &self.spec;
        self.checked_target(true, protection)?;
        let refspec = format!("{}:refs/heads/{}", spec.head, spec.source);
        let lease = format!("refs/heads/{}:", spec.source);
        // Create-only: an occupied branch is inspected, never overwritten.
        if self.gh.push(&spec.repo, &refspec, Some(&lease)).is_err() {
            let remote = self.api(&format!("/git/ref/heads/{}", quote(&spec.source, "/")))?;
            let current = text_at(&remote, &["object", "sha"]);
            if current != Some(spec.head.as_str()) {
                return Err(self.occupied(
                    json!({"branch_head": current}),
                    "Publication branch is occupied by different source",
                ));
            }
        }
        self.progress(json!({"head": spec.head, "source_branch": spec.source, "phase": "pushed"}))?;
        let body = if spec.pull_request_only {
            format!(
                "{title}.\n\nThe implementation was integrated with {target} and passed the enrolled verification commands and independent review. Kordlet opened this pull request and merged nothing: review and merge it here.\n\nVerified head: {head}.\nKordlet run: {run}",
                title = spec.title,
                target = spec.target,
                head = spec.head,
                run = spec.run_id
            )
        } else {
            format!(
                "{title}.\n\nThe implementation was integrated into {target} and passed the enrolled verification commands and independent review.\n\nVerified head: {head}.\nKordlet run: {run}",
                title = spec.title,
                target = spec.target,
                head = spec.head,
                run = spec.run_id
            )
        };
        self.gh.api(
            &spec.repo,
            "/pulls",
            Some(&json!({"title": spec.title, "body": body, "head": spec.source, "base": spec.target})),
            None,
        )
    }
}

// ------------------------------------------------------------------------------------------------------ the reader

/// Why a read failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// GitHub answered 404, for example for a commit that was never pushed.
    #[error("GitHub has no such object")]
    NotFound,
    #[error("{0}")]
    Unavailable(String),
}

fn unavailable(text: &str) -> ReadError {
    ReadError::Unavailable(text.to_string())
}

/// A branch name as git accepts it for a destination.
pub fn branch_name(value: &str) -> Option<&str> {
    let bad_edge = value.is_empty()
        || value.chars().count() > 240
        || value.starts_with(['-', '/', '.'])
        || value.ends_with(['/', '.'])
        || value.ends_with(".lock");
    let bad_char = value
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c));
    let bad_shape = value.contains("..") || value.contains("@{") || value.contains("//") || value == "@";
    let bad_part = value.split('/').any(|p| p.starts_with('.') || p.ends_with(".lock"));
    (!(bad_edge || bad_char || bad_shape || bad_part)).then_some(value)
}

/// Bounded read-only GitHub metadata, read with the worker's own credential. A worker uses it to confirm a publication
/// the helper reported, outside every controller lock.
#[derive(Debug, Clone)]
pub struct GitHubReader {
    gh: Gh,
    repo: String,
}

impl GitHubReader {
    pub fn new(gh: Gh, repo: &str) -> GitHubReader {
        GitHubReader {
            gh,
            repo: repo.to_string(),
        }
    }

    /// `gh api repos/<repo><suffix>`, at most 1 MiB, 15 s.
    pub fn read(&self, suffix: &str) -> Result<Value, ReadError> {
        if !repo_ok(&self.repo) {
            return Err(unavailable("GitHub repository is not configured"));
        }
        let path = format!("repos/{}{suffix}", self.repo);
        let argv = Gh::argv(&[&self.gh.program, "api", "--hostname", "github.com", &path]);
        let caps = Gh::caps(1024 * 1024, LongLines::Kill);
        let cwd = self.gh.cwd.clone();
        let raw = self
            .gh
            .exec_raw(argv, None, caps, Duration::from_secs(15), &cwd)
            .map_err(|_| unavailable("GitHub metadata is unavailable; check configured read access"))?;
        if raw.timed_out {
            return Err(unavailable(
                "GitHub metadata is unavailable; check configured read access",
            ));
        }
        if raw.code != Some(0) {
            let head = &raw.stdout[..raw.stdout.len().min(4096)];
            let missing = serde_json::from_slice::<Value>(head).ok().is_some_and(|v| {
                matches!(v.get("status"), Some(Value::String(s)) if s == "404") || v.get("status") == Some(&json!(404))
            });
            return Err(if missing {
                ReadError::NotFound
            } else {
                unavailable("GitHub metadata is unavailable; check the configured read access")
            });
        }
        if raw.truncated {
            return Err(unavailable("GitHub metadata exceeded the response limit"));
        }
        serde_json::from_slice(&raw.stdout)
            .map_err(|_| unavailable("GitHub metadata is unavailable; check configured read access"))
    }

    /// The repository's default branch.
    pub fn default_branch(&self) -> Option<String> {
        let metadata = self.read("").ok()?;
        branch_name(metadata.get("default_branch")?.as_str()?).map(str::to_string)
    }

    /// The destination contains the exact tested head (a later push may already sit on top of it).
    pub fn pushed_branch(&self, target: &str, tested: &str) -> Result<Value, ReadError> {
        let target = branch_name(target).ok_or_else(|| unavailable("Invalid target branch"))?;
        if !is_revision(tested) {
            return Err(unavailable("Invalid tested commit"));
        }
        let row = self.read(&format!("/compare/{tested}...{}", quote(target, "")))?;
        let status = text_at(&row, &["status"]);
        if !matches!(status, Some("identical" | "ahead")) || row.get("behind_by").and_then(Value::as_i64) != Some(0) {
            return Err(unavailable("The destination does not contain the exact tested head"));
        }
        Ok(
            json!({"merged": true, "target_branch": target, "head": tested, "method": "direct_push", "merge_commit": tested}),
        )
    }

    /// EMPTY-TARGET-PR-01: the pull request is open and unmerged, from the exact tested head on `source` of this
    /// repository into the requested branch.
    pub fn opened_pull_request(
        &self,
        number: u64,
        target: &str,
        tested: &str,
        source: &str,
    ) -> Result<Value, ReadError> {
        if number == 0 {
            return Err(unavailable("Invalid pull request number"));
        }
        let row = self.read(&format!("/pulls/{number}"))?;
        let same_repo = ["head", "base"]
            .iter()
            .all(|side| text_at(&row, &[side, "repo", "full_name"]).is_some_and(|n| eq_ci(n, &self.repo)));
        if !is_false(at(&row, &["merged"]))
            || text_at(&row, &["state"]) != Some("open")
            || row.get("number").and_then(Value::as_u64) != Some(number)
            || text_at(&row, &["base", "ref"]) != Some(target)
            || text_at(&row, &["head", "sha"]) != Some(tested)
            || text_at(&row, &["head", "ref"]) != Some(source)
            || !same_repo
        {
            return Err(unavailable(
                "Pull request is not open from the exact tested head into the requested branch",
            ));
        }
        Ok(
            json!({"pull_request_opened": true, "merged": false, "method": PULL_REQUEST_ONLY, "target_branch": target,
                  "head": tested, "source_branch": source, "pr_number": number,
                  "pr_url": format!("https://github.com/{}/pull/{number}", self.repo)}),
        )
    }

    /// IDEAS-01: the idea branch's head is exactly `merge`, a commit whose parents are `base` and the tested head.
    pub fn idea_merged(&self, target: &str, merge: &str, base: &str, tested: &str) -> Result<Value, ReadError> {
        let target = branch_name(target).ok_or_else(|| unavailable("Invalid target branch"))?;
        let branch = self.read(&format!("/branches/{}", quote(target, "")))?;
        let commit = self.read(&format!("/git/commits/{merge}"))?;
        let parents: Vec<&str> = at(&commit, &["parents"])
            .as_array()
            .map(|p| p.iter().filter_map(|x| text_at(x, &["sha"])).collect())
            .unwrap_or_default();
        if text_at(&branch, &["commit", "sha"]) != Some(merge) || parents != [base, tested] {
            return Err(unavailable(
                "The idea branch does not hold the merge of the tested head",
            ));
        }
        Ok(json!({"merged": true, "target_branch": target, "head": tested, "merge_commit": merge}))
    }

    /// IDEAS-FIX-05: whether `branch` of this repository is exactly at `tested` now (a missing branch is not).
    pub fn branch_at(&self, branch: &str, tested: &str) -> Result<bool, ReadError> {
        let branch = branch_name(branch).ok_or_else(|| unavailable("Invalid branch"))?;
        if !is_revision(tested) {
            return Err(unavailable("Invalid tested commit"));
        }
        let row = match self.read(&format!("/branches/{}", quote(branch, ""))) {
            Err(ReadError::NotFound) => return Ok(false),
            other => other?,
        };
        Ok(text_at(&row, &["name"]) == Some(branch) && text_at(&row, &["commit", "sha"]) == Some(tested))
    }

    /// IDEAS-01: what GitHub shows of the idea branch's pull request `number` into `target` of this repository, at any
    /// head: `{state ("open", "merged", "closed"), pr_number, pr_url, pr_head, source_branch, target_branch}`.
    pub fn idea_pull_request_state(&self, number: u64, target: &str, source: &str) -> Result<Value, ReadError> {
        if number == 0 {
            return Err(unavailable("Invalid pull request number"));
        }
        let row = self.read(&format!("/pulls/{number}"))?;
        let same_repo = ["head", "base"]
            .iter()
            .all(|side| text_at(&row, &[side, "repo", "full_name"]).is_some_and(|n| eq_ci(n, &self.repo)));
        if row.get("number").and_then(Value::as_u64) != Some(number)
            || text_at(&row, &["base", "ref"]) != Some(target)
            || text_at(&row, &["head", "ref"]) != Some(source)
            || !same_repo
        {
            return Err(unavailable(
                "The pull request is not the idea branch's into the requested branch",
            ));
        }
        let state = if is_true(at(&row, &["merged"])) {
            "merged"
        } else if text_at(&row, &["state"]) == Some("open") {
            "open"
        } else {
            "closed"
        };
        Ok(
            json!({"state": state, "pull_request_opened": state == "open", "merged": state == "merged", "pr_number": number,
                  "pr_url": format!("https://github.com/{}/pull/{number}", self.repo),
                  "pr_head": at(&row, &["head", "sha"]).clone(), "source_branch": source, "target_branch": target}),
        )
    }

    /// IDEAS-01: [`Self::merged_pull_request`] for the idea's pull request, which comes from `source`.
    pub fn merged_idea_pull_request(
        &self,
        number: u64,
        target: &str,
        tested: &str,
        source: &str,
    ) -> Result<Value, ReadError> {
        let mut merged = self.merged_pull_request(number, target, tested)?;
        let state = self.idea_pull_request_state(number, target, source)?;
        if state.get("state").and_then(Value::as_str) != Some("merged") {
            return Err(unavailable("The idea's pull request is not merged"));
        }
        merged["source_branch"] = json!(source);
        Ok(merged)
    }

    /// The pull request is merged from the exact tested head into the requested branch.
    pub fn merged_pull_request(&self, number: u64, target: &str, tested: &str) -> Result<Value, ReadError> {
        if number == 0 {
            return Err(unavailable("Invalid pull request number"));
        }
        let row = self.read(&format!("/pulls/{number}"))?;
        if !is_true(at(&row, &["merged"]))
            || text_at(&row, &["base", "ref"]) != Some(target)
            || text_at(&row, &["head", "sha"]) != Some(tested)
        {
            return Err(unavailable(
                "Pull request is not merged from the exact tested head into the requested branch",
            ));
        }
        Ok(
            json!({"merged": true, "target_branch": target, "head": tested, "pr_number": number,
                  "pr_url": format!("https://github.com/{}/pull/{number}", self.repo)}),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use kordlet_testkit::fake_endpoint::ForgeServer;
    use kordlet_testkit::fixture_repo::{FixtureRepo, RepoSpec};

    use super::*;
    use crate::forge::merge::{CI_FAILED_RECEIPT, CREATE_TARGET_FROM_ENV, PENDING_RECEIPT};

    const REPO: &str = "acme/demo";

    /// A manual clock: pausing advances it.
    #[derive(Default)]
    struct Manual(Cell<u64>);

    impl Pacer for Manual {
        fn now_us(&self) -> u64 {
            self.0.get()
        }
        fn wall_s(&self) -> f64 {
            1.0
        }
        fn pause(&self, duration: Duration) {
            self.0.set(self.0.get() + duration.as_micros() as u64);
        }
    }

    fn vcs(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(at)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("the version control tool runs");
        assert!(out.status.success(), "{args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    struct Rig {
        dir: tempfile::TempDir,
        repo: FixtureRepo,
        forge: ForgeServer,
        base: String,
        head: String,
    }

    impl Rig {
        fn checkout(&self) -> PathBuf {
            self.repo.path().to_path_buf()
        }
        fn evidence(&self) -> PathBuf {
            self.dir.path().join("evidence")
        }
        fn receipt(&self, name: &str) -> Option<Value> {
            Evidence::new(&self.evidence()).read(name, 1 << 20)
        }
        fn bare_branch(&self, name: &str) -> String {
            vcs(self.repo.origin(), &["rev-parse", &format!("refs/heads/{name}")])
        }
        fn bare_has(&self, branch: &str) -> bool {
            std::process::Command::new("git")
                .arg("-C")
                .arg(self.repo.origin())
                .args(["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")])
                .output()
                .is_ok_and(|o| o.status.success())
        }
        fn forge_with(&self, extra: &[(&str, &str)], pacer: Arc<Manual>) -> GitHubForge {
            let mut env: BTreeMap<String, String> = [
                ("KORDLET_GITHUB_REPO", REPO),
                ("KORDLET_EXPECTED_COMMIT", self.head.as_str()),
                ("KORDLET_BASE_COMMIT", self.base.as_str()),
                ("KORDLET_TARGET_BRANCH", "main"),
                ("KORDLET_RUN_ID", "run-1"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            env.insert(
                "KORDLET_EVIDENCE_DIR".into(),
                self.evidence().to_string_lossy().into_owned(),
            );
            env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let spec = MergeSpec::from_env(&env, true).expect("a valid request");
            let redirect = format!(
                "url.{}.insteadOf=https://github.com/{REPO}.git",
                self.repo.origin().to_string_lossy()
            );
            let gh = Gh::new(&self.checkout())
                .with_program(self.forge.gh())
                .with_git_config(vec![redirect]);
            GitHubForge::new(spec, gh, &self.checkout())
                .expect("the destination is a valid branch")
                .with_pacer(pacer)
                .with_secrets(Vec::new())
        }
        fn reader(&self) -> GitHubReader {
            GitHubReader::new(Gh::new(&self.checkout()).with_program(self.forge.gh()), REPO)
        }
        fn mutations(&self) -> Vec<String> {
            self.forge
                .mutations()
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect()
        }
    }

    fn rig(tweak: impl FnOnce(&mut Value, &str, &str)) -> Rig {
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        vcs(repo.path(), &["push", "-q", "origin", "main:release"]);
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(dir.path().join("evidence")).expect("evidence");
        let mut model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": true, "protection": {
                "required_status_checks": {"strict": true, "contexts": ["ci"]},
                "enforce_admins": {"enabled": true}, "allow_force_pushes": {"enabled": false}}}}});
        tweak(&mut model, &head, &base);
        let forge = ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}}))
            .expect("the fake forge starts (it needs Python 3)");
        Rig {
            dir,
            repo,
            forge,
            base,
            head,
        }
    }

    #[test]
    fn a_pull_request_merges_only_with_the_tested_tree_and_no_forced_push() {
        let rig = rig(|_, _, _| {});
        let forge = rig.forge_with(&[], Arc::default());
        let Publication::Merged(receipt) = forge.publish(PublishOptions::default()).expect("publishes") else {
            panic!("expected a merge");
        };
        assert!(receipt.tree_equal() && receipt.pr_number == Some(1));
        assert_eq!(rig.bare_branch("codex/kordlet/run-1"), rig.head);
        assert_eq!(
            rig.mutations(),
            vec!["POST /repos/acme/demo/pulls", "PUT /repos/acme/demo/pulls/1/merge"]
        );
        assert_eq!(
            rig.receipt(RESULT_RECEIPT).expect("receipt")["merge_commit"],
            receipt.merge_commit
        );
        let confirmed = rig
            .reader()
            .merged_pull_request(1, "main", &rig.head)
            .expect("reads back");
        assert_eq!(confirmed["pr_url"], "https://github.com/acme/demo/pull/1");
        assert!(
            rig.reader().merged_pull_request(1, "main", &rig.base).is_err(),
            "another head is not the merged one"
        );
    }

    /// NEW-TARGET-BRANCH-01: a publication into `releases/v1.8.0` that creates it from `main` when it is missing.
    fn creating(rig: &Rig, target: &str) -> GitHubForge {
        rig.forge_with(
            &[
                ("KORDLET_TARGET_BRANCH", target),
                (CREATE_TARGET_FROM_ENV, "main"),
                ("KORDLET_DEFAULT_BRANCH", "main"),
            ],
            Arc::default(),
        )
    }

    /// NEW-TARGET-BRANCH-01: the rig's model, where a branch created through the API takes `main`'s protection, as a
    /// ruleset covering new branches gives it.
    fn protect_new_branches(model: &mut Value) {
        let protection = model["branches"]["main"]["protection"].clone();
        model["new_branch"] = json!({"protected": true, "protection": protection});
    }

    // NEW-TARGET-BRANCH-01: a missing destination is created at the default branch's head (create-only, never pushed
    // over), read back, recorded for the controller, and then published into through its pull request as usual. A dry
    // run only says it would create it.
    #[test]
    fn a_missing_destination_is_created_at_the_default_branch_head_and_published_into() {
        let rig = rig(|model, _, _| protect_new_branches(model));
        let dry = creating(&rig, "releases/v1.8.0")
            .publish(PublishOptions {
                dry_run: true,
                ..PublishOptions::default()
            })
            .expect("a dry run");
        let Publication::DryRun(said) = dry else {
            panic!("expected a dry run");
        };
        assert_eq!(said["create_target_from"], "main");
        assert!(rig.mutations().is_empty() && !rig.bare_has("releases/v1.8.0"));

        let Publication::Merged(receipt) = creating(&rig, "releases/v1.8.0")
            .publish(PublishOptions::default())
            .expect("publishes")
        else {
            panic!("expected a merge");
        };
        assert!(receipt.tree_equal() && receipt.pr_number == Some(1));
        assert_eq!(
            rig.mutations(),
            vec![
                "POST /repos/acme/demo/git/refs",
                "POST /repos/acme/demo/pulls",
                "PUT /repos/acme/demo/pulls/1/merge"
            ]
        );
        assert_eq!(
            rig.receipt(CREATED_RECEIPT).expect("the creation receipt"),
            json!({"target_branch": "releases/v1.8.0", "from_branch": "main", "commit": rig.base,
                   "observed_at": 1.0, "verified_via": "github_api"})
        );
        assert!(rig.bare_has("releases/v1.8.0"));
        assert_eq!(rig.bare_branch("main"), rig.base, "the default branch is untouched");
        rig.reader()
            .merged_pull_request(1, "releases/v1.8.0", &rig.head)
            .expect("merged into the new branch");
    }

    // NEW-TARGET-BRANCH-01: a destination that exists is never created again or moved: one that moved past the tested
    // base is reported as moved, as any destination.
    #[test]
    fn an_existing_destination_is_never_created_again_or_moved() {
        let mut rig = rig(|model, _, base| {
            let protection = model["branches"]["main"]["protection"].clone();
            model["branches"]["release"] = json!({"sha": base, "protected": true, "protection": protection});
        });
        let files = [("c.txt".to_string(), "3".to_string())].into();
        let newer = rig
            .repo
            .advance_destination(Some("release"), &files, "newer")
            .expect("moves");
        let blocked = creating(&rig, "release")
            .publish(PublishOptions::default())
            .expect_err("a moved destination stops the publication");
        assert!(blocked.0.contains("Destination changed"), "{}", blocked.0);
        assert!(rig.mutations().is_empty(), "nothing created, pushed or opened");
        assert_eq!(rig.bare_branch("release"), newer);
        assert_eq!(rig.receipt(MOVED_RECEIPT).expect("moved")["target_head"], newer);
        assert!(rig.receipt(CREATED_RECEIPT).is_none());
    }

    // NEW-TARGET-BRANCH-01: another publication that created the destination first makes GitHub refuse the creation;
    // the destination is read back at the default branch's head and the publication goes on. A destination still
    // missing after the creation stops it before anything is pushed.
    #[test]
    fn a_creation_race_is_read_back_and_a_failed_creation_publishes_nothing() {
        let raced = rig(|model, _, base| {
            let protection = model["branches"]["main"]["protection"].clone();
            model["branches"]["releases/v1.8.0"] = json!({"sha": base, "protected": true, "protection": protection});
            protect_new_branches(model);
        });
        raced
            .forge
            .patch(
                &json!({"script": [{"match": "GET /repos/acme/demo/branches/releases%2Fv1.8.0",
            "responses": [{"status": 404, "body": {"message": "Branch not found"}}, {"pass": true}]}]}),
            )
            .expect("scripted");
        let Publication::Merged(_) = creating(&raced, "releases/v1.8.0")
            .publish(PublishOptions::default())
            .expect("publishes")
        else {
            panic!("expected a merge");
        };
        let refused = raced.forge.mutations();
        assert_eq!(
            (refused[0].path.as_str(), refused[0].status),
            ("/repos/acme/demo/git/refs", 422)
        );
        assert_eq!(
            raced.receipt(CREATED_RECEIPT).expect("read back")["commit"],
            json!(raced.base)
        );

        let failed = rig(|model, _, _| protect_new_branches(model));
        failed
            .forge
            .patch(&json!({"script": [{"match": "POST /repos/acme/demo/git/refs",
            "responses": [{"status": 502, "body": {"message": "Bad gateway"}}]}]}))
            .expect("scripted");
        let blocked = creating(&failed, "releases/v1.8.0")
            .publish(PublishOptions::default())
            .expect_err("not created");
        assert!(blocked.0.contains("did not create"), "{}", blocked.0);
        assert_eq!(failed.mutations(), vec!["POST /repos/acme/demo/git/refs"]);
        assert!(!failed.bare_has("releases/v1.8.0") && !failed.bare_has("codex/kordlet/run-1"));
        assert!(failed.receipt(CREATED_RECEIPT).is_none());

        // GitHub does not show the new branch at once: it is read again, found and published into.
        let late = rig(|model, _, _| protect_new_branches(model));
        late.forge
            .patch(
                &json!({"script": [{"match": "GET /repos/acme/demo/branches/releases%2Fv1.8.0",
            "responses": [{"status": 404, "body": {"message": "Branch not found"}},
                          {"status": 404, "body": {"message": "Branch not found"}}, {"pass": true}]}]}),
            )
            .expect("scripted");
        let Publication::Merged(_) = creating(&late, "releases/v1.8.0")
            .publish(PublishOptions::default())
            .expect("publishes")
        else {
            panic!("expected a merge");
        };
        assert_eq!(
            late.receipt(CREATED_RECEIPT).expect("read again")["commit"],
            json!(late.base)
        );
    }

    // EMPTY-TARGET-PR-01 and PR-BRANCH-NAME-01: a pull-request-only publication pushes the tested head to the run's
    // named branch, opens its pull request (or finds the open one) and merges nothing, whatever the destination's
    // protection; GitHub's read-back names the exact branch, head and destination. A moved destination still stops it
    // before anything is pushed.
    #[test]
    fn a_pull_request_only_publication_opens_the_named_branch_and_merges_nothing() {
        let opened = rig(|model, _, _| {
            model["branches"]["main"]["protection"]["enforce_admins"] = json!({"enabled": false});
        });
        let only = [
            ("KORDLET_PUBLISH_MODE", "pull_request_only"),
            ("KORDLET_SOURCE_BRANCH", "kordlet/add-b"),
        ];
        let Publication::Opened(receipt) = opened
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect("opens")
        else {
            panic!("expected an opened pull request");
        };
        assert_eq!(
            (receipt.pr_number, receipt.source_branch.as_str(), receipt.merged),
            (1, "kordlet/add-b", false)
        );
        assert_eq!(receipt.pr_url, "https://github.com/acme/demo/pull/1");
        assert_eq!(opened.bare_branch("kordlet/add-b"), opened.head);
        assert_eq!(opened.bare_branch("main"), opened.base, "nothing was merged");
        assert!(!opened.bare_has("codex/kordlet/run-1"));
        assert_eq!(opened.mutations(), vec!["POST /repos/acme/demo/pulls"]);
        let written = opened.receipt(RESULT_RECEIPT).expect("receipt");
        assert_eq!(
            (written["pull_request_opened"].clone(), written["merged"].clone()),
            (json!(true), json!(false))
        );
        let confirmed = opened
            .reader()
            .opened_pull_request(1, "main", &opened.head, "kordlet/add-b")
            .expect("reads back");
        assert_eq!(confirmed["source_branch"], "kordlet/add-b");
        assert!(
            opened
                .reader()
                .opened_pull_request(1, "main", &opened.head, "codex/kordlet/run-1")
                .is_err()
        );
        assert!(
            opened
                .reader()
                .opened_pull_request(1, "main", &opened.base, "kordlet/add-b")
                .is_err()
        );
        assert!(
            opened
                .reader()
                .opened_pull_request(1, "release", &opened.head, "kordlet/add-b")
                .is_err()
        );
        // Again: the open pull request is found and no other is opened.
        let Publication::Opened(again) = opened
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect("finds it")
        else {
            panic!("expected an opened pull request");
        };
        assert_eq!(again.pr_number, 1);
        assert_eq!(opened.mutations(), vec!["POST /repos/acme/demo/pulls"]);

        let mut moved = rig(|_, _, _| {});
        let files = [("c.txt".to_string(), "3".to_string())].into();
        moved
            .repo
            .advance_destination(None, &files, "newer")
            .expect("destination moves");
        let error = moved
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect_err("moved");
        assert!(error.0.starts_with("Destination changed"), "{error}");
        assert_eq!(
            moved.receipt(MOVED_RECEIPT).expect("recorded")["source_branch"],
            "kordlet/add-b"
        );
        assert!(moved.mutations().is_empty() && !moved.bare_has("kordlet/add-b"));
    }

    // PR-BRANCH-OCCUPIED-01: a source branch that already holds another head, or that has a pull request of another
    // run (open or closed), is never pushed over or taken over: the publication stops before any change and records
    // what occupies the name, so the controller can publish from the next free one. A pull request this run opened
    // itself is not a stranger.
    #[test]
    fn an_occupied_source_branch_is_recorded_and_never_pushed_over() {
        let only = [
            ("KORDLET_PUBLISH_MODE", "pull_request_only"),
            ("KORDLET_SOURCE_BRANCH", "kordlet/add-b"),
        ];
        // Another head on the branch: the create-only push is refused and nothing changes.
        let taken = rig(|_, _, _| {});
        vcs(
            taken.repo.path(),
            &[
                "push",
                "-q",
                "origin",
                &format!("{}:refs/heads/kordlet/add-b", taken.base),
            ],
        );
        let error = taken
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect_err("occupied");
        assert_eq!(error.0, "Publication branch is occupied by different source");
        let receipt = taken.receipt(OCCUPIED_RECEIPT).expect("recorded");
        assert_eq!(
            (receipt["source_branch"].clone(), receipt["head"].clone()),
            (json!("kordlet/add-b"), json!(taken.head))
        );
        assert_eq!(receipt["occupied_by"]["branch_head"], json!(taken.base));
        assert_eq!(taken.bare_branch("kordlet/add-b"), taken.base, "never pushed over");
        assert!(taken.mutations().is_empty());
        // A merge refuses the same way.
        let merging = rig(|_, _, _| {});
        vcs(
            merging.repo.path(),
            &[
                "push",
                "-q",
                "origin",
                &format!("{}:refs/heads/kordlet/add-b", merging.base),
            ],
        );
        let error = merging
            .forge_with(&[("KORDLET_SOURCE_BRANCH", "kordlet/add-b")], Arc::default())
            .publish(PublishOptions::default())
            .expect_err("occupied");
        assert_eq!(error.0, "Publication branch is occupied by different source");
        assert!(merging.receipt(OCCUPIED_RECEIPT).is_some() && merging.mutations().is_empty());
        // A closed pull request of another run under the same name: nothing is pushed or opened.
        let pull = |body: &str, base: &str| {
            json!({"number": 9, "state": "closed", "merged": false, "body": body,
                   "head": {"ref": "kordlet/add-b", "sha": base, "repo": {"full_name": REPO}},
                   "base": {"ref": "main", "repo": {"full_name": REPO}}})
        };
        let reused = rig(|model, _, base| {
            model["pulls"] = json!([pull("Older work.\n\nKordlet run: run-0", base)]);
        });
        let error = reused
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect_err("occupied");
        assert_eq!(
            error.0,
            "Publication branch already has a pull request of different source"
        );
        assert_eq!(
            reused.receipt(OCCUPIED_RECEIPT).expect("recorded")["occupied_by"],
            json!({"pr_number": 9})
        );
        assert!(!reused.bare_has("kordlet/add-b") && reused.mutations().is_empty());
        // This run's own earlier pull request is not a stranger: it is inspected as before, and no name is given up.
        let own = rig(|model, _, base| {
            model["pulls"] = json!([pull("Earlier attempt.\n\nKordlet run: run-1", base)]);
        });
        let error = own
            .forge_with(&only, Arc::default())
            .publish(PublishOptions::default())
            .expect_err("changed");
        assert_ne!(
            error.0,
            "Publication branch already has a pull request of different source"
        );
        assert!(own.receipt(OCCUPIED_RECEIPT).is_none() && own.mutations().is_empty());
    }

    #[test]
    fn a_different_merged_tree_never_yields_a_receipt() {
        let rig = rig(|_, _, _| {});
        let different = json!({"sha": "x", "tree": {"sha": "9".repeat(40)}});
        let rule =
            json!({"match": "GET /repos/acme/demo/git/commits/*", "responses": [{"status": 200, "body": different}]});
        rig.forge.patch(&json!({"script": [rule]})).expect("patch");
        let error = rig
            .forge_with(&[], Arc::default())
            .publish(PublishOptions::default())
            .expect_err("tree differs");
        assert!(error.0.starts_with("Merged tree differs"), "{error}");
        assert!(rig.receipt(RESULT_RECEIPT).is_none());
    }

    #[test]
    fn a_weak_policy_and_a_dry_run_change_nothing_and_a_moved_destination_is_recorded() {
        let weak = rig(|model, _, _| {
            model["branches"]["main"]["protection"]["enforce_admins"] = json!({"enabled": false});
        });
        let error = weak
            .forge_with(&[], Arc::default())
            .publish(PublishOptions::default())
            .expect_err("weak protection");
        assert!(error.0.starts_with("Require strict status checks"), "{error}");
        assert!(weak.mutations().is_empty() && !weak.bare_has("codex/kordlet/run-1"));

        let mut moved = rig(|_, _, _| {});
        let dry = moved
            .forge_with(&[], Arc::default())
            .publish(PublishOptions {
                dry_run: true,
                ..PublishOptions::default()
            })
            .expect("dry run");
        assert!(matches!(dry, Publication::DryRun(_)) && moved.mutations().is_empty());
        let files = [("c.txt".to_string(), "3".to_string())].into();
        let newer = moved
            .repo
            .advance_destination(None, &files, "newer")
            .expect("destination moves");
        let error = moved
            .forge_with(&[], Arc::default())
            .publish(PublishOptions::default())
            .expect_err("moved");
        assert!(error.0.starts_with("Destination changed"), "{error}");
        assert_eq!(moved.receipt(MOVED_RECEIPT).expect("recorded")["target_head"], newer);
        assert!(moved.mutations().is_empty() && !moved.bare_has("codex/kordlet/run-1"));
    }

    #[test]
    fn a_non_default_branch_takes_the_tested_head_directly_and_never_the_default_branch() {
        let rig = rig(|_, _, _| {});
        let direct = [
            ("KORDLET_MERGE_METHOD", "direct"),
            ("KORDLET_DEFAULT_BRANCH", "main"),
            ("KORDLET_TARGET_BRANCH", "release"),
        ];
        let forge = rig.forge_with(&direct, Arc::default());
        let Publication::Merged(receipt) = forge.publish(PublishOptions::default()).expect("pushes") else {
            panic!("expected a push");
        };
        assert_eq!(receipt.method.as_deref(), Some("direct_push"));
        assert_eq!(rig.bare_branch("release"), rig.head);
        assert!(rig.mutations().is_empty(), "no pull request and no forge write");
        assert!(rig.reader().pushed_branch("release", &rig.head).is_ok());
        assert_eq!(
            rig.reader().pushed_branch("release", &"7".repeat(40)),
            Err(ReadError::NotFound)
        );
        let env: BTreeMap<String, String> = [("KORDLET_MERGE_METHOD", "direct"), ("KORDLET_DEFAULT_BRANCH", "main")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert!(
            MergeSpec::from_env(&env, true).is_err(),
            "no destination, no direct push"
        );
    }

    #[test]
    fn a_pull_request_waiting_for_checks_is_recorded_then_published_once_they_pass() {
        let rig = rig(|model, head, _| {
            model["checks"] = json!({head: [{"id": 5, "name": "ci", "head_sha": head, "status": "in_progress"}]});
            model["statuses"] = json!({head: {"state": "success", "statuses": []}});
        });
        let defer = PublishOptions {
            wait: Duration::ZERO,
            defer_pending: true,
            ..PublishOptions::default()
        };
        let Publication::Pending(pending) = rig.forge_with(&[], Arc::default()).publish(defer).expect("pending") else {
            panic!("expected a pending publication");
        };
        assert_eq!((pending.pr_number, pending.phase.as_str()), (1, "waiting_checks"));
        assert!(rig.receipt(PENDING_RECEIPT).is_some() && rig.receipt(RESULT_RECEIPT).is_none());
        assert_eq!(
            rig.mutations(),
            vec!["POST /repos/acme/demo/pulls"],
            "never merged while checks run"
        );
        let done = json!({"id": 5, "name": "ci", "head_sha": rig.head, "status": "completed", "conclusion": "success"});
        let patch = json!({"repos": {REPO: {"checks": {rig.head.as_str(): [done]}}}});
        rig.forge.patch(&patch).expect("patch");
        let anchored = rig.forge_with(&[("KORDLET_PUBLICATION_PR_NUMBER", "1")], Arc::default());
        let Publication::Merged(receipt) = anchored.publish(defer).expect("merges") else {
            panic!("expected a merge");
        };
        assert_eq!(receipt.pr_number, Some(1));
        assert!(rig.receipt(PENDING_RECEIPT).is_none(), "the pending receipt is cleared");
    }

    // MANAGED-MERGE-WAIT-01: with no wait, a pull request whose checks visibly run goes back pending at once, but one
    // that is neither clean nor visibly waiting (GitHub catching up after its last check) is read again for a minute
    // before the publication fails.
    #[test]
    fn a_short_wait_reads_a_blocked_pull_request_again_before_it_fails() {
        let rig = rig(|model, head, _| {
            model["checks"] = json!({head: [{"id": 5, "name": "ci", "head_sha": head, "status": "queued"}]});
            model["statuses"] = json!({head: {"state": "success", "statuses": []}});
            model["pull_defaults"] = json!({"mergeable": false, "mergeable_state": "blocked"});
        });
        let defer = PublishOptions {
            wait: Duration::ZERO,
            defer_pending: true,
            ..PublishOptions::default()
        };
        let clock: Arc<Manual> = Arc::default();
        let Publication::Pending(_) = rig.forge_with(&[], clock.clone()).publish(defer).expect("pending") else {
            panic!("expected a pending publication");
        };
        let anchored = rig.forge_with(&[("KORDLET_PUBLICATION_PR_NUMBER", "1")], clock.clone());
        let Publication::Pending(_) = anchored.publish(defer).expect("pending") else {
            panic!("expected a pending publication");
        };
        assert_eq!(
            clock.now_us(),
            0,
            "visibly running checks go back to the controller without waiting"
        );

        let done = json!({"id": 5, "name": "ci", "head_sha": rig.head, "status": "completed", "conclusion": "success"});
        let patch = json!({"repos": {REPO: {"checks": {rig.head.as_str(): [done]}}}});
        rig.forge.patch(&patch).expect("patch");
        let reads = || {
            rig.forge
                .requests()
                .iter()
                .filter(|r| r.method == "GET" && r.path == "/repos/acme/demo/pulls/1")
                .count()
        };
        let before = reads();
        let error = anchored.publish(defer).expect_err("still blocked");
        assert!(error.0.contains("PR remains pending"), "{}", error.0);
        assert_eq!(clock.now_us(), SETTLE.as_micros() as u64, "read again for a minute");
        assert!(reads() - before > 2, "the pull request was read again while it settled");
        assert!(rig.mutations().iter().all(|m| !m.ends_with("/merge")), "nothing merged");
    }

    #[test]
    fn a_failed_check_is_diagnosed_read_only_with_a_bounded_redacted_excerpt() {
        let token = concat!("ghp", "_abcdefghijklmnopqrstuvwxyz0123456789");
        let rig = rig(|model, head, base| {
            let check = json!({"id": 71, "name": "Engine tests", "head_sha": head, "status": "completed",
                "conclusion": "failure", "details_url": "https://github.com/acme/demo/actions/runs/90/job/800"});
            model["checks"] = json!({head: [check.clone()]});
            model["check_runs"] = json!({"71": check});
            model["annotations"] = json!({"71": []});
            model["statuses"] = json!({head: {"state": "success", "statuses": []}});
            model["workflow_runs"] =
                json!({"90": {"id": 90, "head_sha": head, "status": "completed", "conclusion": "failure"}});
            model["jobs"] = json!({"800": {"id": 800, "run_id": 90, "head_sha": head, "status": "completed",
                "conclusion": "failure", "check_run_url": "https://api.github.com/repos/acme/demo/check-runs/71"}});
            model["logs"] =
                json!({"800": format!("ok\nFAILED frame_fixture token={token} https://example.com/x\nok\n")});
            model["pulls"] = json!([{"number": 3, "state": "open", "merged": false, "draft": false, "mergeable": false,
                "mergeable_state": "blocked", "html_url": "https://github.com/acme/demo/pull/3",
                "head": {"sha": head, "ref": "codex/kordlet/run-1", "repo": {"full_name": REPO}},
                "base": {"sha": base, "ref": "main", "repo": {"full_name": REPO}}}]);
        });
        let forge = rig.forge_with(
            &[("KORDLET_PUBLICATION_PR_NUMBER", "3"), ("KORDLET_CI_AUTOFIX", "1")],
            Arc::default(),
        );
        let defer = PublishOptions {
            defer_pending: true,
            ..PublishOptions::default()
        };
        let Publication::CiFailed(failure) = forge.publish(defer).expect("diagnosed") else {
            panic!("expected a diagnosis");
        };
        let text = &failure.diagnostics[0].text;
        assert!(text.contains("FAILED frame_fixture"), "{text}");
        assert!(!text.contains(token) && !text.contains("example.com"), "{text}");
        assert_eq!(
            (failure.checks[0].run_id, failure.checks[0].job_id),
            (Some(90), Some(800))
        );
        assert!(rig.mutations().is_empty(), "diagnosis never writes to the forge");
        assert!(rig.receipt(CI_FAILED_RECEIPT).is_some());
        // Without the opt-in the same failure is a block, not a repair request.
        let plain = rig.forge_with(&[("KORDLET_PUBLICATION_PR_NUMBER", "3")], Arc::default());
        let error = plain.publish(defer).expect_err("blocked");
        assert!(error.0.contains("check failed"), "{error}");
    }

    #[test]
    fn a_pull_request_of_another_head_branch_or_repository_is_refused() {
        let rig = rig(|_, _, _| {});
        let forge = rig.forge_with(&[("KORDLET_PUBLICATION_PR_NUMBER", "4")], Arc::default());
        let row = |head: &str, branch: &str, repo: &str| {
            json!({"number": 4, "head": {"sha": head, "ref": branch, "repo": {"full_name": repo}},
                   "base": {"ref": "main", "repo": {"full_name": REPO}}})
        };
        assert!(
            forge
                .checked_pr(4, &row(&rig.head, "codex/kordlet/run-1", "ACME/demo"))
                .is_ok()
        );
        for bad in [
            row(&rig.base, "codex/kordlet/run-1", REPO),
            row(&rig.head, "feature", REPO),
            row(&rig.head, "codex/kordlet/run-1", "acme/other"),
        ] {
            assert!(forge.checked_pr(4, &bad).is_err());
        }
        assert!(
            forge
                .checked_pr(5, &row(&rig.head, "codex/kordlet/run-1", REPO))
                .is_err()
        );
    }

    const IDEA: &str = "kordlet/add-login";

    /// A commit on `base` that writes `file`, pushed to the idea branch; the checkout is back at the tested head.
    fn move_idea_branch(rig: &Rig, file: &str, text: &str) -> String {
        let at = rig.checkout();
        vcs(&at, &["checkout", "-q", "--detach", &rig.base]);
        std::fs::write(at.join(file), text).expect("write");
        vcs(&at, &["add", "-A"]);
        vcs(&at, &["commit", "-q", "-m", "another card"]);
        let side = vcs(&at, &["rev-parse", "HEAD"]);
        vcs(
            &at,
            &["push", "-q", "--force", "origin", &format!("{side}:refs/heads/{IDEA}")],
        );
        vcs(&at, &["checkout", "-q", "--detach", &rig.head]);
        side
    }

    // IDEAS-01: a card's tested head lands in its idea branch: it creates the branch, fast-forwards it, or, when another
    // card landed first, is merged onto it with a merge commit whose parents GitHub shows to be exactly the branch head
    // and the tested head. A conflict pushes nothing and is reported as a moved destination.
    #[test]
    fn a_card_lands_in_its_idea_branch_by_creating_fast_forwarding_or_merging() {
        let rig = rig(|_, _, _| {});
        let landing = [
            ("KORDLET_PUBLISH_MODE", "idea_branch"),
            ("KORDLET_TARGET_BRANCH", IDEA),
            ("KORDLET_TASK_TITLE", "Login form"),
        ];
        let Publication::Idea(created) = rig
            .forge_with(&landing, Arc::default())
            .publish(PublishOptions::default())
            .expect("lands")
        else {
            panic!("expected an idea receipt");
        };
        assert_eq!(
            (&created["method"], &created["created"]),
            (&json!("direct_push"), &json!(true))
        );
        assert_eq!(rig.bare_branch(IDEA), rig.head);
        let Publication::Idea(again) = rig
            .forge_with(&landing, Arc::default())
            .publish(PublishOptions::default())
            .expect("lands")
        else {
            panic!("expected an idea receipt");
        };
        assert!(again.get("created").is_none() && again["merge_commit"] == json!(rig.head));
        // Another card landed first (the controller recorded its head).
        let side = move_idea_branch(&rig, "c.txt", "three");
        let after = |head: &str| {
            let mut env = landing.to_vec();
            env.push(("KORDLET_IDEA_HEAD", head));
            rig.forge_with(&env, Arc::default()).publish(PublishOptions::default())
        };
        let Publication::Idea(merged) = after(&side).expect("merges") else {
            panic!("expected an idea receipt");
        };
        assert_eq!(
            (&merged["method"], &merged["base_head"]),
            (&json!("idea_merge"), &json!(side))
        );
        let merge = merged["merge_commit"].as_str().unwrap().to_string();
        assert_eq!(rig.bare_branch(IDEA), merge);
        let message = vcs(rig.repo.origin(), &["log", "-1", "--format=%s", &merge]);
        assert_eq!(message, format!("Merge Login form into {IDEA}"));
        assert!(rig.reader().idea_merged(IDEA, &merge, &side, &rig.head).is_ok());
        assert!(rig.reader().idea_merged(IDEA, &merge, &rig.head, &side).is_err());
        assert_eq!(rig.receipt(RESULT_RECEIPT).unwrap()["merge_commit"], json!(merge));
        // The same file written two ways is a conflict: nothing is pushed and the moved head is recorded.
        let conflict = move_idea_branch(&rig, "b.txt", "not two");
        let error = after(&conflict).unwrap_err();
        assert!(error.0.contains("Destination changed"), "{}", error.0);
        assert_eq!(rig.bare_branch(IDEA), conflict);
        assert_eq!(rig.receipt(MOVED_RECEIPT).unwrap()["target_head"], json!(conflict));
        // The default branch is never an idea branch.
        let mut env: BTreeMap<String, String> = landing.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        env.insert("KORDLET_TARGET_BRANCH".into(), "main".into());
        assert!(MergeSpec::from_env(&env, true).is_err());
    }

    // IDEAS-FIX-01 (1): a landing uses the idea branch only when it is the idea's: absent before the idea's first card
    // landed, else descending from the head the controller recorded. A branch another publication took is never
    // pushed to.
    #[test]
    fn a_landing_never_uses_a_branch_that_is_not_the_ideas() {
        let rig = rig(|_, _, _| {});
        let landing = |recorded: &str| {
            let mut env = vec![
                ("KORDLET_PUBLISH_MODE", "idea_branch"),
                ("KORDLET_TARGET_BRANCH", IDEA),
                ("KORDLET_TASK_TITLE", "Login form"),
            ];
            if !recorded.is_empty() {
                env.push(("KORDLET_IDEA_HEAD", recorded));
            }
            rig.forge_with(&env, Arc::default()).publish(PublishOptions::default())
        };
        // Another publication's branch of the same name exists before the idea's first card lands.
        let other = move_idea_branch(&rig, "c.txt", "three");
        let error = landing("").unwrap_err();
        assert!(error.0.contains("not this idea's"), "{}", error.0);
        assert_eq!(rig.bare_branch(IDEA), other, "nothing was pushed");
        // A branch that does not descend from the recorded head is not the idea's either.
        let error = landing(&rig.head.clone()).unwrap_err();
        assert!(error.0.contains("does not descend"), "{}", error.0);
        assert_eq!(rig.bare_branch(IDEA), other);
        // The recorded head, or a branch descending from it, is the idea's.
        let Publication::Idea(merged) = landing(&other).expect("lands") else {
            panic!("expected an idea receipt");
        };
        assert_eq!(merged["method"], json!("idea_merge"));
        // A recorded head with no branch on GitHub stops too.
        let gone = self::rig(|_, _, _| {});
        let mut env = vec![("KORDLET_PUBLISH_MODE", "idea_branch"), ("KORDLET_TARGET_BRANCH", IDEA)];
        let base = gone.base.clone();
        env.push(("KORDLET_IDEA_HEAD", base.as_str()));
        let error = gone
            .forge_with(&env, Arc::default())
            .publish(PublishOptions::default())
            .unwrap_err();
        assert!(error.0.contains("missing"), "{}", error.0);
        assert!(!gone.bare_has(IDEA));
    }

    fn finish_env(auto: &'static str) -> Vec<(&'static str, String)> {
        vec![
            ("KORDLET_PUBLISH_MODE", "idea_pull_request".to_string()),
            ("KORDLET_SOURCE_BRANCH", IDEA.to_string()),
            ("KORDLET_PR_TITLE", "Add login".to_string()),
            ("KORDLET_PR_BODY", "Done.".to_string()),
            ("KORDLET_PR_AUTO_MERGE", auto.to_string()),
        ]
    }

    fn publish_finish(rig: &Rig, env: &[(&'static str, String)]) -> Result<Publication, MergeBlocked> {
        let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        rig.forge_with(&pairs, Arc::default())
            .publish(PublishOptions::default())
    }

    // IDEAS-FIX-01 (3): the worker's own squash merge checks what the normal merge checks: an unmoved destination (else
    // a moved-destination receipt and nothing merged), the enrolled strict protection, and GitHub showing the pull
    // request mergeable and clean.
    #[test]
    fn the_workers_squash_merge_checks_what_the_normal_merge_checks() {
        let setup = |tweak: fn(&mut Value)| {
            let rig = rig(move |model, _, _| tweak(model));
            vcs(
                &rig.checkout(),
                &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", rig.base)],
            );
            rig
        };
        let merged = |rig: &Rig| rig.mutations().iter().any(|m| m.ends_with("/merge"));
        // The destination moved past what the tested head contains.
        let moved = setup(|_| {});
        let at = moved.checkout();
        vcs(&at, &["checkout", "-q", "--detach", &moved.base]);
        std::fs::write(at.join("d.txt"), "four").expect("write");
        vcs(&at, &["add", "-A"]);
        vcs(&at, &["commit", "-q", "-m", "main moved"]);
        let main = vcs(&at, &["rev-parse", "HEAD"]);
        vcs(&at, &["push", "-q", "origin", &format!("{main}:refs/heads/main")]);
        vcs(&at, &["checkout", "-q", "--detach", &moved.head]);
        let error = publish_finish(&moved, &finish_env("1")).unwrap_err();
        assert!(error.0.contains("Destination changed"), "{}", error.0);
        assert_eq!(moved.receipt(MOVED_RECEIPT).unwrap()["target_head"], json!(main));
        assert!(!merged(&moved));
        // The enrolled strict protection is missing.
        let loose =
            setup(|model| model["branches"]["main"]["protection"]["enforce_admins"] = json!({"enabled": false}));
        let error = publish_finish(&loose, &finish_env("1")).unwrap_err();
        assert!(error.0.contains("strict status checks"), "{}", error.0);
        assert!(!merged(&loose));
        // GitHub does not show the pull request clean: nothing merges, the open pull request is reported.
        let blocked = setup(|model| model["pull_defaults"] = json!({"mergeable": true, "mergeable_state": "blocked"}));
        let Publication::Idea(open) = publish_finish(&blocked, &finish_env("1")).expect("reports") else {
            panic!("expected an open pull request");
        };
        assert_eq!((&open["merged"], &open["checks"]), (&json!(false), &json!("passed")));
        assert!(open.get("auto_merge").is_none());
        assert!(!merged(&blocked));
        // All of it holds: the worker merges, and the merged tree is the tested tree.
        let clean = setup(|_| {});
        let Publication::Merged(receipt) = publish_finish(&clean, &finish_env("1")).expect("merges") else {
            panic!("expected a merge");
        };
        assert!(receipt.tree_equal());
    }

    // IDEAS-01: the finish publication pushes the tested head to the idea branch, opens its pull request with the
    // reviewed title and description, and with auto-merge on merges it (squash) itself once the checks passed;
    // without auto-merge it reports the open pull request with its checks, and it updates the open one on a retry.
    #[test]
    fn the_idea_pull_request_is_opened_updated_and_merged_by_the_worker() {
        let finish = |auto: &'static str, title: &'static str| {
            move |rig: &Rig| {
                let env = [
                    ("KORDLET_PUBLISH_MODE", "idea_pull_request"),
                    ("KORDLET_SOURCE_BRANCH", IDEA),
                    ("KORDLET_PR_TITLE", title),
                    ("KORDLET_PR_BODY", "## Login form\nDone."),
                    ("KORDLET_PR_AUTO_MERGE", auto),
                ];
                rig.forge_with(&env, Arc::default()).publish(PublishOptions::default())
            }
        };
        let open = rig(|model, _, _| {
            model["branches"]["main"]["protection"]["enforce_admins"] = json!({"enabled": false});
        });
        vcs(
            &open.checkout(),
            &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", open.base)],
        );
        let Publication::Idea(receipt) = finish("0", "Add login")(&open).expect("opens") else {
            panic!("expected an open pull request");
        };
        assert_eq!(
            (&receipt["merged"], &receipt["checks"], &receipt["source_branch"]),
            (&json!(false), &json!("passed"), &json!(IDEA))
        );
        assert_eq!(open.bare_branch(IDEA), open.head);
        let state = open.forge.state();
        let pull = &state["repos"][REPO]["pulls"][0];
        assert_eq!(
            (&pull["title"], &pull["body"]),
            (&json!("Add login"), &json!("## Login form\nDone."))
        );
        finish("0", "Add the login page")(&open).expect("updates");
        assert_eq!(
            open.forge.state()["repos"][REPO]["pulls"][0]["title"],
            "Add the login page"
        );
        assert!(open.mutations().contains(&"PATCH /repos/acme/demo/pulls/1".to_string()));
        assert!(open.reader().opened_pull_request(1, "main", &open.head, IDEA).is_ok());
        // Auto-merge: the worker merges the pull request (squash) once the checks passed.
        let auto = rig(|_, _, _| {});
        vcs(
            &auto.checkout(),
            &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", auto.base)],
        );
        let Publication::Merged(merged) = finish("1", "Add login")(&auto).expect("merges") else {
            panic!("expected a merge");
        };
        assert_eq!((merged.pr_number, merged.method.as_deref()), (Some(1), None));
        assert!(merged.tree_equal());
        assert!(
            auto.mutations()
                .contains(&"PUT /repos/acme/demo/pulls/1/merge".to_string())
        );
    }

    // IDEAS-FIX-04 (1b): the finish push only ever moves the idea branch forward. A branch at the tested head is left
    // as it is and one below it is fast-forwarded; a branch the tested head does not descend from (another card's
    // commit, or a head past the tested one) and a missing branch are refused with nothing pushed and no pull request
    // opened, whatever head the controller once recorded.
    #[test]
    fn the_finish_push_never_replaces_the_idea_branch() {
        let opened = |rig: &Rig| {
            rig.mutations()
                .iter()
                .any(|m| m.starts_with("POST /repos/acme/demo/pulls"))
        };
        let at_head = rig(|_, _, _| {});
        vcs(
            &at_head.checkout(),
            &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", at_head.head)],
        );
        publish_finish(&at_head, &finish_env("0")).expect("publishes");
        assert_eq!(at_head.bare_branch(IDEA), at_head.head);
        // Another card's commit the tested head lacks: not an ancestor, so never pushed over.
        let side = rig(|_, _, _| {});
        let other = move_idea_branch(&side, "c.txt", "three");
        let error = publish_finish(&side, &finish_env("1")).unwrap_err();
        assert!(
            error.0.contains("never replaced") && error.0.contains("nothing was pushed"),
            "{}",
            error.0
        );
        assert_eq!(side.bare_branch(IDEA), other);
        assert!(!opened(&side), "{:?}", side.mutations());
        // A branch already past the tested head.
        let ahead = rig(|_, _, _| {});
        let at = ahead.checkout();
        std::fs::write(at.join("e.txt"), "five").expect("write");
        vcs(&at, &["add", "-A"]);
        vcs(&at, &["commit", "-q", "-m", "past the tested head"]);
        let past = vcs(&at, &["rev-parse", "HEAD"]);
        vcs(&at, &["push", "-q", "origin", &format!("{past}:refs/heads/{IDEA}")]);
        vcs(&at, &["checkout", "-q", "--detach", &ahead.head]);
        let error = publish_finish(&ahead, &finish_env("1")).unwrap_err();
        assert!(error.0.contains("never replaced"), "{}", error.0);
        assert_eq!(ahead.bare_branch(IDEA), past);
        assert!(!opened(&ahead), "{:?}", ahead.mutations());
        // No idea branch at all: nothing is created.
        let gone = rig(|_, _, _| {});
        let error = publish_finish(&gone, &finish_env("1")).unwrap_err();
        assert!(error.0.contains("missing"), "{}", error.0);
        assert!(!gone.bare_has(IDEA));
        assert!(!opened(&gone), "{:?}", gone.mutations());
    }

    // IDEAS-FIX-05: the worker's own read tells whether the idea branch is exactly at the tested head (what a stopped
    // finish publication reports as the head it left), and never for another head or a missing branch.
    #[test]
    fn the_reader_tells_whether_the_idea_branch_is_at_the_tested_head() {
        let rig = rig(|_, _, _| {});
        let reader = rig.reader();
        assert!(!reader.branch_at(IDEA, &rig.head).expect("read"), "no idea branch yet");
        vcs(
            &rig.checkout(),
            &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", rig.base)],
        );
        assert!(
            !reader.branch_at(IDEA, &rig.head).expect("read"),
            "below the tested head"
        );
        publish_finish(&rig, &finish_env("0")).expect("publishes");
        assert!(reader.branch_at(IDEA, &rig.head).expect("read"));
        assert!(reader.branch_at(IDEA, "not-a-commit").is_err());
        assert!(reader.branch_at("..", &rig.head).is_err());
    }

    // IDEAS-MERGE-01: Kordlet merges an idea's pull request itself and never has GitHub do it: no finish publication
    // sends a GraphQL request (GitHub's auto-merge mutations go there), whether it merges, waits for checks that have
    // not passed (nothing merges then) or only opens the pull request, and the forge names neither mutation.
    #[test]
    fn no_finish_publication_turns_on_githubs_auto_merge() {
        let source = include_str!("github.rs");
        for verb in ["enable", "disable"] {
            let mutation = format!("{verb}PullRequestAutoMerge");
            assert!(!source.contains(&mutation), "{mutation}");
        }
        let finish = |rig: &Rig, auto: &'static str| {
            vcs(
                &rig.checkout(),
                &["push", "-q", "origin", &format!("{}:refs/heads/{IDEA}", rig.base)],
            );
            let env = finish_env(auto);
            let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let options = PublishOptions {
                wait: Duration::from_secs(20),
                ..PublishOptions::default()
            };
            rig.forge_with(&pairs, Arc::default()).publish(options)
        };
        let graphql = |rig: &Rig| rig.forge.requests().iter().any(|r| r.path.contains("graphql"));
        let merging = rig(|_, _, _| {});
        let Publication::Merged(_) = finish(&merging, "1").expect("merges") else {
            panic!("expected a merge");
        };
        // Checks still running: nothing merges, and the open pull request is reported with its checks pending.
        let pending = rig(|model, head, _| {
            model["checks"] = json!({head: [{"id": 1, "name": "ci", "head_sha": head,
                "status": "in_progress", "conclusion": null}]});
        });
        let Publication::Idea(open) = finish(&pending, "1").expect("reports") else {
            panic!("expected an open pull request");
        };
        assert_eq!((&open["merged"], &open["checks"]), (&json!(false), &json!("pending")));
        assert!(!pending.mutations().iter().any(|m| m.ends_with("/merge")));
        let manual = rig(|_, _, _| {});
        let Publication::Idea(_) = finish(&manual, "0").expect("opens") else {
            panic!("expected an open pull request");
        };
        for rig in [&merging, &pending, &manual] {
            assert!(!graphql(rig), "{:?}", rig.mutations());
        }
    }
}
