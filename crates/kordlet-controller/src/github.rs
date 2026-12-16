//! Forge metadata: the controller's bounded, read-only reads of GitHub (`swarmhub/github_api.py`, the forge reads of
//! `swarmhub/projects.py`, `publication.py`, `ci_recovery.py` and the branch lists of `swarmhub/board.py`).
//!
//! The domain decides and the facades route; every read of GitHub the controller needs happens here, outside any
//! writer transaction, and only ever reads. Nothing here creates, pushes, merges or comments, and a credential value
//! never leaves this module: errors carry fixed texts, never a URL, a header, a body or a path.
//!
//! **Three ways to read** (`GitHubAPI._read`), chosen per project:
//!
//! 1. a project that names a `github_token_file` reads `https://api.github.com` with that token as a bearer credential
//!    (the file must be private and hold one line of 20 to 8192 characters, as for every secret file);
//! 2. otherwise, unless the project switched it off with `github_cli_fallback: false`, the owner's own `gh` login:
//!    `gh api --hostname github.com <path>`, run with a fixed argv and no shell through `kordlet_proc::run`;
//! 3. otherwise the same API without a credential.
//!
//! An answer is at most 1 MiB. A 404 is a [`ForgeErrorKind::NotFound`] (a commit GitHub never saw is not a lost
//! login) and every other failure is [`ForgeErrorKind::Unavailable`]. Redirects are never followed.
//!
//! **What the facades call.** [`GitHubService`] is this module's shared state (`Handle::service_state(SERVICE)`):
//!
//! * [`GitHubService::branches`] is v1's `BoardManager.branches`: a 30 s cache, then the project's own read when it has
//!   a token, then the branches a worker observed (the domain's `board::card::branches`), then the CLI read; it never
//!   invents a branch.
//! * [`GitHubService::preview`] and [`GitHubService::preview_repo`] run the domain's `preview_with` over the owner's
//!   `gh` login (`projects._read`: 12 s, 2 MiB) for project setup; the facade passes the result to `create` through
//!   `with_github_preview`.
//! * [`GitHubService::reconcile_observation`], [`GitHubService::destination_observation`] and
//!   [`GitHubService::followup_reads`] perform the reads that the domain asks the facade for
//!   (`publication::reconcile`, `destination::update_reads`, `publication::followups::PrepareRead`) and return the
//!   observations in the shape the domain expects. The facade submits them in the command's trusted slot, never from
//!   a client's body.
//!
//! * [`watch_idea_pull_requests`] (IDEAS-01) reads each idea's open pull request at most every two minutes from the
//!   clock's pass and stores what it saw (`idea_pr:<draft id>`), so an auto-merge that completes after the finish step
//!   ended still finishes the idea.
//!
//! Credentials come from the configuration's project policies (`github_token_file`, `github_cli`,
//! `github_cli_fallback`, and `project_management.github_cli` / `github_connections.default.github_cli` for project
//! setup), read as v1 reads them.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kordlet_domain::Rejection;
use kordlet_domain::View;
use kordlet_domain::config::{Config as DomainConfig, effective_projects};
use kordlet_domain::entities::run::truthy;
use kordlet_domain::projects::{ForgeRead, Unavailable, branch_name as checked_branch_name, preview_with};
use kordlet_domain::publication::followups::PrepareRead;
use kordlet_domain::publication::reconcile::quote;
use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
use kordlet_proc::env::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, LongLines, OutputSink, Runner, StdinSpec, StreamCaps, SystemRunner, WindowMode,
};
use kordlet_secrets::file::read_file;
use kordlet_types::{BoxFut, Clock, TsUs, parse_rfc3339};
use serde_json::{Map, Value, json};

use crate::startup::{ServiceDeps, ServiceHandle};

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "github";
/// The only host a project read goes to (`GitHubAPI`).
pub const API_BASE: &str = "https://api.github.com";
/// The most bytes of one answer of a project read (`GitHubAPI._read`).
pub const RESPONSE_LIMIT: usize = 1024 * 1024;
/// The most bytes of one answer of a project-setup read (`projects._read`).
pub const PREVIEW_LIMIT: usize = 2 * 1024 * 1024;
/// How long a direct read may take.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
/// How long a `gh` read for a project may take.
pub const CLI_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a `gh` read for project setup may take.
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(12);
/// How long a branch list is kept (`BoardManager.branches`).
pub const BRANCH_CACHE_S: u64 = 30;
/// How old a worker's branch observation may be and still be served from the cache (`BoardManager.branches`).
pub const OBSERVATION_FRESH_S: i64 = 300;
/// Branch pages read at most, 100 branches each (`GitHubAPI.branches`).
pub const BRANCH_PAGES: usize = 10;
/// What a project read says when it has nothing to show (`GitHubAPI.branches`).
pub const NO_BRANCHES: &str = "Configure trusted github_repo and repository read access; no branches were fabricated";

// ------------------------------------------------------------------------------------------------------- errors

/// What went wrong with a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeErrorKind {
    /// GitHub answered 404: the thing is not there (for example a commit that was never pushed).
    NotFound,
    /// GitHub could not be read, or answered something unusable.
    Unavailable,
    /// The caller's input is not usable (a malformed commit or pull request number).
    Invalid,
}

/// A failed read. The text is fixed: it never carries a URL, a credential, a header or an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ForgeError {
    pub kind: ForgeErrorKind,
    pub message: &'static str,
}

impl ForgeError {
    const fn unavailable(message: &'static str) -> ForgeError {
        ForgeError {
            kind: ForgeErrorKind::Unavailable,
            message,
        }
    }

    const fn not_found() -> ForgeError {
        ForgeError {
            kind: ForgeErrorKind::NotFound,
            message: "GitHub metadata is unavailable; check repository access",
        }
    }

    const fn invalid(message: &'static str) -> ForgeError {
        ForgeError {
            kind: ForgeErrorKind::Invalid,
            message,
        }
    }
}

impl From<ForgeError> for Rejection {
    /// v1 raised `ValueError` for all of them, which the routes answer as 400.
    fn from(error: ForgeError) -> Rejection {
        Rejection::BadRequest(error.message.to_string())
    }
}

const NOT_CONFIGURED: &str = "GitHub repository is not configured";
const CHECK_ACCESS: &str = "GitHub metadata is unavailable; check configured read access";
const CHECK_CONFIGURED_ACCESS: &str = "GitHub metadata is unavailable; check the configured read access";
const TOO_LARGE: &str = "GitHub metadata exceeded the response limit";

// ---------------------------------------------------------------------------------------------------- transport

/// The answer to one read over HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Vec<u8>,
    /// The body was cut at the limit.
    pub truncated: bool,
}

/// One read over HTTP; redirects are errors.
pub trait Http: Send + Sync {
    fn get<'a>(
        &'a self,
        g: &'a LiveGrant,
        url: &'a str,
        bearer: Option<&'a str>,
        timeout: Duration,
        limit: usize,
    ) -> BoxFut<'a, Result<HttpReply, NetError>>;
}

/// The real HTTP reads, over the network boundary's client. The client is built at the first read.
pub struct NetHttp {
    policy: NetPolicy,
    client: OnceLock<Client>,
}

impl NetHttp {
    pub fn new(policy: NetPolicy) -> NetHttp {
        NetHttp {
            policy,
            client: OnceLock::new(),
        }
    }
}

impl Http for NetHttp {
    fn get<'a>(
        &'a self,
        g: &'a LiveGrant,
        url: &'a str,
        bearer: Option<&'a str>,
        timeout: Duration,
        limit: usize,
    ) -> BoxFut<'a, Result<HttpReply, NetError>> {
        Box::pin(async move {
            let mut request = Request::get(url)?
                .header("Accept", "application/vnd.github+json")?
                .header("X-GitHub-Api-Version", "2022-11-28")?
                .timeout(timeout)
                .max_body(limit)
                .allow_truncated();
            if let Some(token) = bearer {
                request = request.bearer(token)?;
            }
            let client = self.client.get_or_init(|| Client::new(self.policy.clone()));
            let response = client.send(g, request).await?;
            Ok(HttpReply {
                status: response.status.as_u16(),
                body: response.body.to_vec(),
                truncated: response.truncated,
            })
        })
    }
}

/// Collects standard output and throws standard error away: no diagnostic of `gh` is ever kept.
#[derive(Default)]
struct StdoutOnly(Vec<u8>);

impl OutputSink for StdoutOnly {
    fn stdout(&mut self, chunk: &[u8]) {
        self.0.extend_from_slice(chunk);
    }
    fn stderr(&mut self, _chunk: &[u8]) {}
}

/// How a run of `gh` ended.
#[derive(Debug, PartialEq, Eq)]
enum Cli {
    /// Exit 0 with this output.
    Output(Vec<u8>),
    /// A nonzero exit; the head of its output (an HTTP error's JSON body is printed on standard output).
    Failed(Vec<u8>),
    /// More output than the limit.
    TooLarge,
    /// It could not run, or timed out, or was stopped.
    Unreadable,
}

/// Runs `<binary> api --hostname github.com <path>`: a fixed argv, no shell, no input.
fn run_gh(runner: &dyn Runner, cwd: &Path, binary: &Path, path: &str, deadline: Duration, limit: usize) -> Cli {
    let command = BoundedCommand {
        argv: vec![
            binary.as_os_str().to_os_string(),
            OsString::from("api"),
            OsString::from("--hostname"),
            OsString::from("github.com"),
            OsString::from(path),
        ],
        cwd: cwd.to_path_buf(),
        env: EnvSpec::InheritStripped,
        stdin: StdinSpec::Null,
        caps: StreamCaps {
            line: limit + 1,
            general: limit + 1,
            session: limit + 1,
            long_lines: LongLines::Kill,
        },
        deadline,
        window: WindowMode::Hidden,
    };
    let mut sink = StdoutOnly::default();
    let result = match runner.run(&command, &mut sink, &CancelToken::new()) {
        Ok(result) => result,
        Err(_) => return Cli::Unreadable,
    };
    if result.timed_out {
        return Cli::Unreadable;
    }
    match result.exit_code {
        Some(0) => {}
        Some(_) => {
            sink.0.truncate(4096);
            return Cli::Failed(sink.0);
        }
        None => return Cli::Unreadable,
    }
    if result.stdout_truncated || result.stderr_truncated || sink.0.len() > limit {
        return Cli::TooLarge;
    }
    Cli::Output(sink.0)
}

/// What every project read shares: the HTTP client, the command runner, where commands run, and the API's address.
pub struct ForgeIo {
    http: Arc<dyn Http>,
    runner: Arc<dyn Runner>,
    cwd: PathBuf,
    base: String,
}

impl ForgeIo {
    /// The real thing: reads `https://api.github.com` and runs commands in `cwd` (the data directory).
    pub fn new(cwd: PathBuf) -> ForgeIo {
        ForgeIo {
            http: Arc::new(NetHttp::new(NetPolicy::new())),
            runner: Arc::new(SystemRunner),
            cwd,
            base: API_BASE.to_string(),
        }
    }

    /// Reads through `http` and runs commands through `runner`, for a test.
    pub fn with(http: Arc<dyn Http>, runner: Arc<dyn Runner>, cwd: PathBuf, base: &str) -> ForgeIo {
        ForgeIo {
            http,
            runner,
            cwd,
            base: base.trim_end_matches('/').to_string(),
        }
    }
}

// ----------------------------------------------------------------------------------------------- one project

fn repo_shape(repo: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    matches!(repo.split_once('/'), Some((owner, name)) if part(owner) && part(name))
}

/// Whether a read path stays below the repository: empty or starting with `/` or `?`, no control character, `\`,
/// `#` or `@`, and no `.` or `..` segment (in any percent-encoding), so no path can climb out of `repos/<repo>` and
/// carry the credential to another endpoint. The paths come from the controller's own code and the domain's read
/// requests; this is the last check before they are sent.
fn safe_suffix(suffix: &str) -> bool {
    if !(suffix.is_empty() || suffix.starts_with('/') || suffix.starts_with('?')) {
        return false;
    }
    if suffix
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '#' | '@'))
    {
        return false;
    }
    let path = suffix.split('?').next().unwrap_or_default();
    !path.split('/').any(|segment| {
        let plain = segment.replace("%2e", ".").replace("%2E", ".");
        plain == "." || plain == ".."
    })
}

fn sha40(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// v1's `GitHubAPI` for one project.
pub struct GitHubApi {
    repo: Option<String>,
    token_file: Option<PathBuf>,
    gh_binary: Option<String>,
    use_cli: bool,
    io: Arc<ForgeIo>,
    grant: LiveGrant,
}

impl GitHubApi {
    /// From a project policy: `github_repo`, `github_token_file`, `github_cli` (default `gh`) and
    /// `github_cli_fallback` (default on).
    pub fn new(project: &Value, io: Arc<ForgeIo>, grant: LiveGrant) -> GitHubApi {
        let text = |key: &str| project.get(key).and_then(Value::as_str).map(str::to_string);
        GitHubApi {
            repo: text("github_repo"),
            token_file: text("github_token_file")
                .filter(|p| !p.is_empty())
                .map(|p| crate::private_history::expand_user(&p)),
            gh_binary: match project.get("github_cli") {
                None => Some("gh".to_string()),
                Some(Value::String(s)) if !s.is_empty() && !s.contains('\0') => Some(s.clone()),
                Some(_) => None,
            },
            use_cli: project.get("github_cli_fallback").is_none_or(truthy),
            io,
            grant,
        }
    }

    /// The repository, when it is configured.
    pub fn repo(&self) -> Option<&str> {
        self.repo.as_deref()
    }

    /// `GitHubAPI._read`: one GET of `repos/<repo><suffix>`, parsed as JSON. `suffix` is empty or starts with `/` or `?`
    /// and comes from the controller's own code, never from a client.
    pub async fn read(&self, suffix: &str) -> Result<Value, ForgeError> {
        let Some(repo) = self.repo.as_deref().filter(|r| repo_shape(r)) else {
            return Err(ForgeError::unavailable(NOT_CONFIGURED));
        };
        if !safe_suffix(suffix) {
            return Err(ForgeError::invalid("Invalid GitHub read path"));
        }
        let path = format!("repos/{repo}{suffix}");
        let raw = if let Some(token_file) = &self.token_file {
            let token = read_file(&self.grant, token_file).map_err(|_| ForgeError::unavailable(CHECK_ACCESS))?;
            let bearer = token.expose_str().ok_or(ForgeError::unavailable(CHECK_ACCESS))?;
            self.http_read(&path, Some(bearer)).await?
        } else if self.use_cli {
            self.cli_read(&path).await?
        } else {
            self.http_read(&path, None).await?
        };
        serde_json::from_slice(&raw).map_err(|_| ForgeError::unavailable(CHECK_ACCESS))
    }

    async fn http_read(&self, path: &str, bearer: Option<&str>) -> Result<Vec<u8>, ForgeError> {
        let url = format!("{}/{path}", self.io.base);
        let reply = self
            .io
            .http
            .get(&self.grant, &url, bearer, HTTP_TIMEOUT, RESPONSE_LIMIT)
            .await
            .map_err(|_| ForgeError::unavailable(CHECK_ACCESS))?;
        match reply.status {
            200..=299 if reply.truncated => Err(ForgeError::unavailable(TOO_LARGE)),
            200..=299 => Ok(reply.body),
            404 => Err(ForgeError::not_found()),
            _ => Err(ForgeError::unavailable(
                "GitHub metadata is unavailable; check repository access",
            )),
        }
    }

    async fn cli_read(&self, path: &str) -> Result<Vec<u8>, ForgeError> {
        let Some(binary) = self.gh_binary.clone() else {
            return Err(ForgeError::unavailable(CHECK_ACCESS));
        };
        let io = self.io.clone();
        let path = path.to_string();
        let ran = tokio::task::spawn_blocking(move || {
            run_gh(
                &*io.runner,
                &io.cwd,
                Path::new(&binary),
                &path,
                CLI_TIMEOUT,
                RESPONSE_LIMIT,
            )
        })
        .await
        .unwrap_or(Cli::Unreadable);
        match ran {
            Cli::Output(raw) => Ok(raw),
            Cli::Failed(head) => {
                let missing = serde_json::from_slice::<Value>(&head)
                    .ok()
                    .is_some_and(|v| v.get("status").and_then(Value::as_str) == Some("404"));
                Err(if missing {
                    ForgeError::not_found()
                } else {
                    ForgeError::unavailable(CHECK_CONFIGURED_ACCESS)
                })
            }
            Cli::TooLarge => Err(ForgeError::unavailable(TOO_LARGE)),
            Cli::Unreadable => Err(ForgeError::unavailable(CHECK_ACCESS)),
        }
    }

    /// `GitHubAPI.branches`: every branch with its protection flag, at most 1,000, and the default branch. When GitHub
    /// cannot be read or answers anything malformed the answer is `{"available": false, "branches": [], "reason"}`:
    /// no branch is made up and no error text is copied.
    pub async fn branches(&self) -> Value {
        match self.list_branches().await {
            Ok(listing) => listing,
            Err(_) => json!({"available": false, "branches": [], "reason": NO_BRANCHES}),
        }
    }

    async fn list_branches(&self) -> Result<Value, ForgeError> {
        let invalid = || ForgeError::unavailable("GitHub returned invalid branch metadata");
        let mut output: Vec<Value> = Vec::new();
        for page in 1..=BRANCH_PAGES {
            let rows = self.read(&format!("/branches?per_page=100&page={page}")).await?;
            let Value::Array(rows) = rows else {
                return Err(ForgeError::unavailable("GitHub returned an invalid branch list"));
            };
            for item in &rows {
                let protected = item.get("protected").and_then(Value::as_bool).ok_or_else(invalid)?;
                let name = checked_branch_name(item.get("name").unwrap_or(&Value::Null)).map_err(|_| invalid())?;
                output.push(json!({"name": name, "protected": protected}));
            }
            if rows.len() < 100 {
                let default = self.default_branch().await;
                return Ok(json!({"available": true, "branches": output, "default_branch": default}));
            }
        }
        let default = self.default_branch().await;
        Ok(json!({"available": true, "branches": output, "default_branch": default, "truncated": true}))
    }

    /// `GitHubAPI.default_branch`: the repository's default branch, or `None` when it cannot be read.
    pub async fn default_branch(&self) -> Option<String> {
        let metadata = self.read("").await.ok()?;
        if !metadata.is_object() {
            return None;
        }
        checked_branch_name(metadata.get("default_branch").unwrap_or(&Value::Null)).ok()
    }

    /// `GitHubAPI.pushed_branch`: the destination now contains the exact tested head (a later push may already sit
    /// on top of it).
    pub async fn pushed_branch(&self, target_branch: &str, tested_commit: &str) -> Result<Value, ForgeError> {
        if !sha40(tested_commit) {
            return Err(ForgeError::invalid("Invalid tested commit"));
        }
        let target =
            checked_branch_name(&json!(target_branch)).map_err(|_| ForgeError::invalid("Invalid target branch"))?;
        let row = self
            .read(&format!("/compare/{tested_commit}...{}", quote(&target)))
            .await?;
        let contained = matches!(row.get("status").and_then(Value::as_str), Some("identical" | "ahead"))
            && row.get("behind_by") == Some(&json!(0));
        if !row.is_object() || !contained {
            return Err(ForgeError::unavailable(
                "The destination does not contain the exact tested head",
            ));
        }
        Ok(
            json!({"merged": true, "target_branch": target_branch, "head": tested_commit, "method": "direct_push",
            "merge_commit": tested_commit}),
        )
    }

    /// `GitHubAPI.merged_pull_request`: the pull request is merged, into the requested branch, from the exact tested
    /// head.
    pub async fn merged_pull_request(
        &self,
        number: i64,
        target_branch: &str,
        tested_commit: &str,
    ) -> Result<Value, ForgeError> {
        if number <= 0 {
            return Err(ForgeError::invalid("Invalid pull request number"));
        }
        let target =
            checked_branch_name(&json!(target_branch)).map_err(|_| ForgeError::invalid("Invalid target branch"))?;
        let row = self.read(&format!("/pulls/{number}")).await?;
        let reference = |side: &str, key: &str| row.get(side).and_then(|s| s.get(key)).and_then(Value::as_str);
        let exact = row.get("merged") == Some(&Value::Bool(true))
            && reference("base", "ref") == Some(target.as_str())
            && reference("head", "sha") == Some(tested_commit);
        if !exact {
            return Err(ForgeError::unavailable(
                "Pull request is not merged from the exact tested head into the requested branch",
            ));
        }
        Ok(
            json!({"merged": true, "target_branch": target_branch, "head": tested_commit, "pr_number": number,
            "pr_url": format!("https://github.com/{}/pull/{number}", self.repo.as_deref().unwrap_or_default())}),
        )
    }
}

// ----------------------------------------------------------------------------------------------- project setup

/// `shutil.which`: a program name found on `PATH`, or a path that names an executable file.
pub fn which(name: &str) -> Option<PathBuf> {
    fn executable(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    }
    if name.contains('/') || name.contains(std::path::MAIN_SEPARATOR) {
        return executable(Path::new(name)).then(|| PathBuf::from(name));
    }
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .map(str::to_string)
            .chain(std::iter::once(String::new()))
            .collect()
    } else {
        vec![String::new()]
    };
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        for extension in &extensions {
            let candidate = dir.join(format!("{name}{extension}"));
            if executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// `projects._cli`: the `gh` command project setup reads through, as the configuration names it
/// (`project_management.github_cli`, else `github_connections.default.github_cli`, else `gh`), found on `PATH`.
pub fn setup_cli(config: &DomainConfig) -> Option<PathBuf> {
    let configured = config
        .get("project_management")
        .and_then(|m| m.get("github_cli"))
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            config
                .get("github_connections")
                .and_then(|c| c.get("default"))
                .and_then(|d| d.get("github_cli"))
                .cloned()
        })
        .unwrap_or_else(|| json!("gh"));
    let name = configured.as_str().filter(|n| !n.is_empty() && !n.contains('\0'))?;
    which(name)
}

/// `projects._read`: one project-setup read through `gh`, parsed as JSON; every failure is one of the four fixed
/// texts of the domain.
fn setup_read(runner: &dyn Runner, cwd: &Path, binary: Option<&Path>, path: &str) -> Result<Value, Unavailable> {
    let Some(binary) = binary else {
        return Err(Unavailable(Unavailable::NO_CLI.to_string()));
    };
    match run_gh(runner, cwd, binary, path, PREVIEW_TIMEOUT, PREVIEW_LIMIT) {
        Cli::Output(raw) => serde_json::from_slice(&raw).map_err(|_| Unavailable(Unavailable::UNREADABLE.to_string())),
        Cli::Failed(_) => Err(Unavailable(Unavailable::READ_FAILED.to_string())),
        Cli::TooLarge => Err(Unavailable(Unavailable::TOO_LARGE.to_string())),
        Cli::Unreadable => Err(Unavailable(Unavailable::UNREADABLE.to_string())),
    }
}

// -------------------------------------------------------------------------------------------------- the service

/// The reads that finish a merge follow-up's preparation (`publication.prepare_merge_followup`).
#[derive(Debug, Clone, PartialEq)]
pub struct FollowupReads {
    pub branch: Value,
    pub compare: Option<Value>,
    /// The time after the reads, in epoch seconds.
    pub observed_at: f64,
}

/// The service: forge reads for the facades.
pub struct GitHubService {
    config: DomainConfig,
    clock: Arc<dyn Clock>,
    grant: LiveGrant,
    io: Arc<ForgeIo>,
    branch_cache: Mutex<HashMap<String, (u64, Value)>>,
    /// When a direct branch read of a project last failed, on the monotonic clock: no new one starts for 30 s.
    branch_failed: Mutex<HashMap<String, u64>>,
    /// IDEAS-01: when each idea's pull request was last read, on the monotonic clock.
    idea_read: Mutex<HashMap<String, u64>>,
}

fn epoch_seconds(ts: TsUs) -> f64 {
    ts.0 as f64 / 1e6
}

impl GitHubService {
    pub fn new(config: DomainConfig, clock: Arc<dyn Clock>, grant: LiveGrant, io: Arc<ForgeIo>) -> GitHubService {
        GitHubService {
            config,
            clock,
            grant,
            io,
            branch_cache: Mutex::new(HashMap::new()),
            branch_failed: Mutex::new(HashMap::new()),
            idea_read: Mutex::new(HashMap::new()),
        }
    }

    /// IDEAS-01: an idea's open pull request as the controller's read-only access sees it (`{"number", "state",
    /// "merged", "checks", "head"}`), read at most once every [`WATCH_SECONDS`](kordlet_domain::idea_finish::WATCH_SECONDS)
    /// per idea; `None` when it is not due or GitHub cannot be read.
    pub async fn idea_pull_request_observation(
        &self,
        policy: &Value,
        watch: &kordlet_domain::idea_finish::Watch,
    ) -> Option<Value> {
        let every = kordlet_domain::idea_finish::WATCH_SECONDS * 1_000_000;
        let now = self.clock.monotonic_us();
        {
            let mut read = self.idea_read.lock().unwrap_or_else(|p| p.into_inner());
            if read
                .get(&watch.draft_id)
                .is_some_and(|at| now.saturating_sub(*at) < every)
            {
                return None;
            }
            read.insert(watch.draft_id.clone(), now);
        }
        let api = self.api(policy);
        let pull = api.read(&format!("/pulls/{}", watch.number)).await.ok()?;
        let head = pull
            .pointer("/head/sha")
            .and_then(Value::as_str)
            .filter(|h| sha40(h))?
            .to_string();
        if pull.get("number").and_then(Value::as_u64) != Some(watch.number) {
            return None;
        }
        let merged = pull.get("merged") == Some(&Value::Bool(true));
        let state = if pull.get("state").and_then(Value::as_str) == Some("open") && !merged {
            "open"
        } else {
            "closed"
        };
        let checks = if merged {
            "passed"
        } else {
            let runs = api
                .read(&format!("/commits/{head}/check-runs?per_page=100"))
                .await
                .ok()?;
            let status = api.read(&format!("/commits/{head}/status")).await.ok()?;
            kordlet_domain::idea_finish::checks_state(&runs, &status)
        };
        // IDEAS-01: whether GitHub's auto-merge is on, so the idea shows it and a turning off is followed up.
        let auto_merge = pull.get("auto_merge").is_some_and(|a| !a.is_null());
        Some(
            json!({"number": watch.number, "state": state, "merged": merged, "checks": checks, "head": head,
            "auto_merge": auto_merge}),
        )
    }

    /// The reads of one project policy.
    pub fn api(&self, policy: &Value) -> GitHubApi {
        GitHubApi::new(policy, self.io.clone(), self.grant.clone())
    }

    /// The effective policy of an enrolled project (`Controller.project`): the file's, with the owner's changes.
    pub fn policy(&self, view: &dyn View, project_id: &str) -> Result<Value, Rejection> {
        effective_projects(view, &self.config)
            .remove(project_id)
            .ok_or_else(|| Rejection::BadRequest("Project is not enrolled".to_string()))
    }

    /// The reads of an enrolled project.
    pub fn project_api(&self, view: &dyn View, project_id: &str) -> Result<GitHubApi, Rejection> {
        Ok(self.api(&self.policy(view, project_id)?))
    }

    fn cached(&self, project_id: &str) -> Option<Value> {
        let cache = self.branch_cache.lock().unwrap_or_else(|p| p.into_inner());
        let (at, listing) = cache.get(project_id)?;
        let young = self.clock.monotonic_us().saturating_sub(*at) < BRANCH_CACHE_S * 1_000_000;
        let observed = listing.get("source").and_then(Value::as_str) == Some("worker_github_api");
        let fresh = !observed
            || listing
                .get("observed_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
                .is_some_and(|at| self.clock.now().since(at) / TsUs::SECOND <= OBSERVATION_FRESH_S);
        (young && fresh).then(|| listing.clone())
    }

    /// `BoardManager.branches` (`board.py:745-777`): what the owner may pick as a destination.
    ///
    /// A listing is kept 30 s (a worker's observation only while it is at most 5 minutes old). A project with a token
    /// file is read directly first; when that does not answer, the branches a worker observed (still valid for the
    /// project's own repository, at most 5 minutes old) are used; and a project with no token file, and no valid
    /// observation, is read through the owner's `gh` login. A project that has a token file but could not be read and
    /// has no observation answers "unavailable" without a second try.
    pub async fn branches(&self, view: &dyn View, project_id: &str) -> Result<Value, Rejection> {
        let policy = self.policy(view, project_id)?;
        if let Some(listing) = self.cached(project_id) {
            return Ok(listing);
        }
        let api = self.api(&policy);
        let mut result: Option<Value> = None;
        if policy.get("github_token_file").is_some_and(truthy) {
            result = Some(api.branches().await);
        }
        let available = |v: &Value| v.get("available") == Some(&Value::Bool(true));
        if !result.as_ref().is_some_and(available) {
            let observed = kordlet_domain::board::card::branches(view, &self.config, project_id, self.clock.now())?;
            if available(&observed) {
                result = Some(observed);
            } else if result.is_none() {
                result = Some(api.branches().await);
            }
        }
        let listing = result.unwrap_or_else(|| json!({"available": false, "branches": [], "reason": NO_BRANCHES}));
        self.branch_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(project_id.to_string(), (self.clock.monotonic_us(), listing.clone()));
        Ok(listing)
    }

    /// The branch list of a project as the controller's own forge read saw it, in the shape of a worker's
    /// observation (the `github:<project>` setting, which `board::card::branches` reads), or `None` when a valid
    /// observation is stored already or GitHub cannot be read. This is what v1's `BoardManager.branches` reads
    /// directly under its lock when a card moves to Done; the caller stores the answer before it submits the move.
    pub async fn branch_observation(&self, live: Arc<crate::live_state::LiveState>, project_id: &str) -> Option<Value> {
        let policy = self.policy(&*live, project_id).ok()?;
        let seen = kordlet_domain::board::card::branches(&*live, &self.config, project_id, self.clock.now()).ok()?;
        if seen.get("available") == Some(&Value::Bool(true)) {
            return None;
        }
        drop(live);
        let backoff = BRANCH_CACHE_S * 1_000_000;
        let recently = self
            .branch_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(project_id)
            .is_some_and(|at| self.clock.monotonic_us().saturating_sub(*at) < backoff);
        if recently {
            return None;
        }
        let listing = self.api(&policy).branches().await;
        if listing.get("available") != Some(&Value::Bool(true)) {
            self.branch_failed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(project_id.to_string(), self.clock.monotonic_us());
            return None;
        }
        Some(json!({
            "repo": policy.get("github_repo").cloned().unwrap_or(Value::Null),
            "default_branch": listing.get("default_branch").cloned().unwrap_or(Value::Null),
            "branches": listing.get("branches").cloned().unwrap_or_else(|| json!([])),
            "observed_at": kordlet_types::rfc3339(self.clock.now()),
            "source": "controller_github_api",
            "truncated": listing.get("truncated") == Some(&Value::Bool(true)),
        }))
    }

    /// `projects.preview` over the owner's `gh` login: the repository's real name, default branch and branches, and a
    /// suggested test command, or why none can be had. `body` is exactly `{"github_repo": ...}`, as the domain's
    /// `preview_with` requires.
    pub async fn preview(&self, body: Map<String, Value>) -> Result<Value, Rejection> {
        let binary = setup_cli(&self.config);
        let io = self.io.clone();
        let ran = tokio::task::spawn_blocking(move || {
            let mut read = |path: &str| setup_read(&*io.runner, &io.cwd, binary.as_deref(), path);
            let reader: &mut ForgeRead<'_> = &mut read;
            preview_with(&body, reader)
        })
        .await;
        ran.map_err(|_| Rejection::BadRequest("GitHub metadata is unavailable".to_string()))?
    }

    /// [`GitHubService::preview`] for a repository name.
    pub async fn preview_repo(&self, repo: &Value) -> Result<Value, Rejection> {
        let mut body = Map::new();
        body.insert("github_repo".to_string(), repo.clone());
        self.preview(body).await
    }

    /// The reads of `publication.reconcile` that the domain's first answer asks for (`publication_reconcile_read`):
    /// the pull request and, when it is not merged, the destination branch. Answers the observation to submit
    /// beside the owner's unchanged body: `{"observed_at", "expected", "pull", "branch"?}`. `observed_at` is the time
    /// before the first read.
    pub async fn reconcile_observation(
        &self,
        view: &dyn View,
        project_id: &str,
        request: &Value,
    ) -> Result<Map<String, Value>, ForgeError> {
        let api = self
            .project_api(view, project_id)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        let run = request
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|id| view.run(id));
        let source = source_branch_of(run.map(|r| r.to_v1()), request);
        self.reconcile_with(api, request, &source).await
    }

    /// [`GitHubService::reconcile_observation`] for a request that names its run (`publication_reconcile_read`
    /// carries `run_id`): the project is the run's, resolved before the first read, so no view is held across one.
    /// This is the form a facade calls from a task that must be `Send`.
    pub async fn reconcile_run_observation(
        &self,
        live: Arc<crate::live_state::LiveState>,
        request: &Value,
    ) -> Result<Map<String, Value>, ForgeError> {
        let run = request
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|id| live.run(id));
        let project = run.as_ref().map(|run| run.project().to_string()).unwrap_or_default();
        let source = source_branch_of(run.map(|r| r.to_v1()), request);
        let api = self
            .project_api(&*live, &project)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        drop(live);
        self.reconcile_with(api, request, &source).await
    }

    async fn reconcile_with(
        &self,
        api: GitHubApi,
        request: &Value,
        source: &str,
    ) -> Result<Map<String, Value>, ForgeError> {
        let path = |key: &str| {
            request
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or(ForgeError::invalid("Invalid publication read request"))
        };
        let observed_at = epoch_seconds(self.clock.now());
        let pull = api.read(&path("pull_path")?).await?;
        let mut observation = Map::new();
        observation.insert("observed_at".into(), json!(observed_at));
        observation.insert(
            "expected".into(),
            request.get("expected").cloned().unwrap_or(Value::Null),
        );
        // v1 reads the destination only for a pull request it has found to be exactly the known, open one
        // (`publication.reconcile`, `publication.py:83-98`); a mismatching or closed one is refused first, and the
        // read it would not make is not made. A request that names no run or number is read as before.
        let named = request.get("run_id").is_some() && request.get("pr_number").is_some();
        if pull.get("merged") != Some(&Value::Bool(true)) && (!named || open_pull_matches(request, &pull, source)) {
            observation.insert("branch".into(), api.read(&path("branch_path")?).await?);
        }
        observation.insert("pull".into(), pull);
        Ok(observation)
    }

    /// The reads of `destination::update_reads`: the destination branch, the pull requests of the task's publication
    /// branch and the comparison of the tested head with the destination. Answers the `github` observation:
    /// `{"checkpoint", "branch", "pulls", "compare" | "compare_missing": true}`. A comparison GitHub answers 404 for
    /// (a direct push publishes the tested head only when it merges, so GitHub never saw it) is `compare_missing`.
    pub async fn destination_observation(
        &self,
        view: &dyn View,
        project_id: &str,
        reads: &Value,
    ) -> Result<Value, ForgeError> {
        let api = self
            .project_api(view, project_id)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        self.destination_with(api, reads).await
    }

    /// [`GitHubService::destination_observation`] for the run the reads belong to: the project is the run's,
    /// resolved before the first read, so no view is held across one. This is the form a facade calls from a task
    /// that must be `Send`.
    pub async fn destination_run_observation(
        &self,
        live: Arc<crate::live_state::LiveState>,
        run_id: &str,
        reads: &Value,
    ) -> Result<Value, ForgeError> {
        let project = live
            .run(run_id)
            .map(|run| run.project().to_string())
            .unwrap_or_default();
        let api = self
            .project_api(&*live, &project)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        drop(live);
        self.destination_with(api, reads).await
    }

    async fn destination_with(&self, api: GitHubApi, reads: &Value) -> Result<Value, ForgeError> {
        let path = |key: &str| {
            reads
                .get("reads")
                .and_then(|r| r.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or(ForgeError::invalid("Invalid destination read request"))
        };
        let branch = api.read(&path("branch")?).await?;
        let pulls = api.read(&path("pulls")?).await?;
        let mut observation = Map::new();
        observation.insert(
            "checkpoint".into(),
            reads.get("checkpoint").cloned().unwrap_or(Value::Null),
        );
        // v1 reads the comparison only after the destination is found to have moved and no open or merged pull
        // request exists (`ci_recovery.start_destination_update`, `ci_recovery.py:471-481`); a read it would not make
        // is not made, and the decider refuses on the first two before it looks for the third.
        let moved = {
            let target = reads.get("target_branch").and_then(Value::as_str);
            let head = branch.get("commit").and_then(|c| c.get("sha")).and_then(Value::as_str);
            branch.get("name").and_then(Value::as_str) == target
                && head.is_some_and(sha40)
                && head != reads.get("base_commit").and_then(Value::as_str)
        };
        let quiet = pulls.as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row.is_object()
                    && row.get("state").and_then(Value::as_str) == Some("closed")
                    && !row.get("merged_at").is_some_and(truthy)
            })
        });
        observation.insert("branch".into(), branch);
        observation.insert("pulls".into(), pulls);
        if !moved || !quiet {
            observation.insert("compare_missing".into(), Value::Bool(true));
            return Ok(Value::Object(observation));
        }
        match api.read(&path("compare")?).await {
            Ok(compare) => {
                observation.insert("compare".into(), compare);
            }
            Err(ForgeError {
                kind: ForgeErrorKind::NotFound,
                ..
            }) => {
                observation.insert("compare_missing".into(), Value::Bool(true));
            }
            Err(error) => return Err(error),
        }
        Ok(Value::Object(observation))
    }

    /// The reads of `publication::followups::PrepareRead`: the destination branch, and the comparison when a stored
    /// publication needs one and the branch names a full commit id (a hostile `sha` never becomes part of a path).
    pub async fn followup_reads(
        &self,
        view: &dyn View,
        project_id: &str,
        read: &PrepareRead,
    ) -> Result<FollowupReads, ForgeError> {
        let api = self
            .project_api(view, project_id)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        self.followup_with(api, read).await
    }

    /// [`GitHubService::followup_reads`] for the run that the request names (`PrepareRead::parent_id`): the project is
    /// the run's, resolved before the first read, so no view is held across one. This is the form a facade calls from
    /// a task that must be `Send`.
    pub async fn followup_run_reads(
        &self,
        live: Arc<crate::live_state::LiveState>,
        read: &PrepareRead,
    ) -> Result<FollowupReads, ForgeError> {
        let project = live
            .run(&read.parent_id)
            .map(|run| run.project().to_string())
            .unwrap_or_default();
        let api = self
            .project_api(&*live, &project)
            .map_err(|_| ForgeError::unavailable(NOT_CONFIGURED))?;
        drop(live);
        self.followup_with(api, read).await
    }

    async fn followup_with(&self, api: GitHubApi, read: &PrepareRead) -> Result<FollowupReads, ForgeError> {
        let branch = api.read(&read.branch_path()).await?;
        let compare = match read.compare_path(&branch) {
            Some(path) => Some(api.read(&path).await?),
            None => None,
        };
        Ok(FollowupReads {
            branch,
            compare,
            observed_at: epoch_seconds(self.clock.now()),
        })
    }
}

/// Whether a pull request row is the exact open one a publication reconciliation asks about: the number, the
/// canonical URL, the source branch of the run, the tested head, the destination and both repositories, not merged,
/// open and not a draft (`swarmhub/publication.py:83-94`).
/// The branch a run's pull request comes from, as the domain names it (`publication::state::source_branch`: the run's
/// stored publication branch, PR-BRANCH-NAME-01, else `codex/kordlet/<run id>`); for a run not found, the run id's.
fn source_branch_of(run: Option<Value>, request: &Value) -> String {
    match run {
        Some(run) => kordlet_domain::publication::state::source_branch(&run),
        None => format!(
            "codex/kordlet/{}",
            request.get("run_id").and_then(Value::as_str).unwrap_or_default()
        ),
    }
}

/// Whether `pull` is exactly the known, open pull request of the publication `request` names, from the run's source
/// branch `source`: only then is the destination branch read, as v1 reads it.
fn open_pull_matches(request: &Value, pull: &Value, source: &str) -> bool {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let expected = request.get("expected").cloned().unwrap_or(Value::Null);
    let (Some(repo), Some(run_id)) = (text(&expected, "repo"), text(request, "run_id")) else {
        return false;
    };
    let number = request.get("pr_number").and_then(Value::as_i64);
    let named = |side: &str| {
        pull.get(side)
            .and_then(|s| s.get("repo"))
            .and_then(|r| text(r, "full_name"))
            .is_some_and(|name| name.to_lowercase() == repo.to_lowercase())
    };
    number.is_some()
        && pull.get("number").and_then(Value::as_i64) == number
        && text(pull, "html_url").as_deref() == Some(&format!("https://github.com/{repo}/pull/{}", number.unwrap_or(0)))
        && pull.get("head").and_then(|h| text(h, "sha")) == text(&expected, "head")
        && !run_id.is_empty()
        && pull.get("head").and_then(|h| text(h, "ref")).as_deref() == Some(source)
        && named("head")
        && pull.get("base").and_then(|b| text(b, "ref")) == text(&expected, "target")
        && named("base")
        && pull.get("merged") == Some(&Value::Bool(false))
        && text(pull, "state").as_deref() == Some("open")
        && pull.get("draft") != Some(&Value::Bool(true))
}

/// What one pass of the clock does for the board tick before it ticks: v1's tick reads a project's branches itself
/// (`BoardManager.tick`, `board.py:802`); the domain's tick reads what is stored, so the controller's own read of
/// each project an autopilot card is about to merge in is stored first, as a worker's observation is. A read that
/// fails is not repeated for 30 s.
pub async fn refresh_board_branches(handle: &crate::startup::Handle) {
    let Some(any) = handle.service_state(SERVICE) else {
        return;
    };
    let Ok(service) = any.downcast::<GitHubService>() else {
        return;
    };
    let live = handle.live();
    let wanted = kordlet_domain::board::tick::branches_wanted(&*live, &service.config, service.clock.now());
    for project in wanted {
        let Some(record) = service.branch_observation(live.clone(), &project).await else {
            continue;
        };
        let setting = kordlet_domain::command::system::Cmd::PollerSetting {
            key: format!("github:{project}"),
            data: record,
        };
        let submission = kordlet_domain::Submission::new(
            kordlet_domain::Command::System(setting),
            kordlet_domain::Actor::system(),
        );
        let _ = handle.submit_detailed(submission).await;
    }
}

/// IDEAS-01: what one pass of the clock does for ideas: each idea's open pull request is read at most every two
/// minutes, and what GitHub showed is stored (`idea_pr:<draft id>`), where the domain records its checks, a merge
/// or a close.
pub async fn watch_idea_pull_requests(handle: &crate::startup::Handle) {
    let Some(any) = handle.service_state(SERVICE) else {
        return;
    };
    let Ok(service) = any.downcast::<GitHubService>() else {
        return;
    };
    let watched: Vec<(kordlet_domain::idea_finish::Watch, Value)> = {
        let live = handle.live();
        kordlet_domain::idea_finish::watched(&*live, &service.config)
            .into_iter()
            .filter_map(|w| service.policy(&*live, &w.project).ok().map(|p| (w, p)))
            .collect()
    };
    for (watch, policy) in watched {
        let Some(data) = service.idea_pull_request_observation(&policy, &watch).await else {
            continue;
        };
        let setting = kordlet_domain::command::system::Cmd::PollerSetting {
            key: format!("{}{}", kordlet_domain::idea_finish::OBSERVATION_PREFIX, watch.draft_id),
            data,
        };
        let submission = kordlet_domain::Submission::new(
            kordlet_domain::Command::System(setting),
            kordlet_domain::Actor::system(),
        );
        let _ = handle.submit_detailed(submission).await;
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It always runs, so a facade can reach [`GitHubService`] through `Handle::service_state(SERVICE)`; it reads nothing
/// until a facade asks. Its task only keeps the service registered.
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    let io = Arc::new(ForgeIo::new(deps.handle.journal().dir().to_path_buf()));
    let service = Arc::new(GitHubService::new(
        deps.config.domain.clone(),
        deps.clock.clone(),
        deps.grant.clone(),
        io,
    ));
    let task = tokio::spawn(std::future::pending::<()>());
    let state: Arc<dyn Any + Send + Sync> = service;
    Some(ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod source_branch_tests {
    use super::*;

    // A run's pull request may come from the branch the run stored (PR-BRANCH-NAME-01), not only from
    // `codex/kordlet/<run id>`: the destination is read for it as for the older name.
    #[test]
    fn the_known_pull_request_is_matched_on_the_runs_own_branch() {
        let head = "a".repeat(40);
        let request = json!({"run_id": "run-1", "pr_number": 7,
            "expected": {"repo": "acme/demo", "head": head, "target": "main"}});
        let pull = |branch: &str| {
            json!({"number": 7, "html_url": "https://github.com/acme/demo/pull/7", "merged": false, "state": "open",
                "head": {"sha": head, "ref": branch, "repo": {"full_name": "acme/demo"}},
                "base": {"ref": "main", "repo": {"full_name": "Acme/Demo"}}})
        };
        let named = json!({"id": "run-1", "publication_branch": "kordlet/update-for-main-partners"});
        let source = source_branch_of(Some(named), &request);
        assert_eq!(source, "kordlet/update-for-main-partners");
        assert!(open_pull_matches(
            &request,
            &pull("kordlet/update-for-main-partners"),
            &source
        ));
        assert!(!open_pull_matches(&request, &pull("codex/kordlet/run-1"), &source));
        let older = source_branch_of(None, &request);
        assert_eq!(older, "codex/kordlet/run-1");
        assert!(open_pull_matches(&request, &pull("codex/kordlet/run-1"), &older));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use kordlet_domain::view::MemView;
    use kordlet_proc::run::{RunResult, Scripted, ScriptedRunner};

    use super::*;
    use crate::session_history::fakes::{StepClock, T0};

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";

    /// HTTP answers from a script; every request is recorded as (url, bearer).
    struct ScriptedHttp {
        answers: Mutex<VecDeque<Result<HttpReply, NetError>>>,
        seen: Mutex<Vec<(String, Option<String>)>>,
    }

    impl ScriptedHttp {
        fn new(answers: Vec<Result<HttpReply, NetError>>) -> Arc<ScriptedHttp> {
            Arc::new(ScriptedHttp {
                answers: Mutex::new(answers.into()),
                seen: Mutex::new(Vec::new()),
            })
        }
        fn urls(&self) -> Vec<String> {
            self.seen.lock().unwrap().iter().map(|(u, _)| u.clone()).collect()
        }
    }

    impl Http for ScriptedHttp {
        fn get<'a>(
            &'a self,
            _g: &'a LiveGrant,
            url: &'a str,
            bearer: Option<&'a str>,
            _timeout: Duration,
            _limit: usize,
        ) -> BoxFut<'a, Result<HttpReply, NetError>> {
            self.seen
                .lock()
                .unwrap()
                .push((url.to_string(), bearer.map(str::to_string)));
            let next = self.answers.lock().unwrap().pop_front();
            Box::pin(async move { next.unwrap_or(Err(NetError::Connect)) })
        }
    }

    fn reply(status: u16, body: &Value) -> Result<HttpReply, NetError> {
        Ok(HttpReply {
            status,
            body: serde_json::to_vec(body).unwrap(),
            truncated: false,
        })
    }

    fn exit(code: i32) -> RunResult {
        RunResult {
            exit_code: Some(code),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn printed(body: &Value) -> Scripted {
        Scripted {
            stdout: serde_json::to_vec(body).unwrap(),
            stderr: Vec::new(),
            result: exit(0),
        }
    }

    fn refused(body: &Value) -> Scripted {
        Scripted {
            stdout: serde_json::to_vec(body).unwrap(),
            stderr: b"gh: PRIVATE-DIAGNOSTIC".to_vec(),
            result: exit(1),
        }
    }

    struct Rig {
        http: Arc<ScriptedHttp>,
        runner: Arc<ScriptedRunner>,
        io: Arc<ForgeIo>,
    }

    fn rig(http: Vec<Result<HttpReply, NetError>>, cli: Vec<Scripted>) -> Rig {
        let http = ScriptedHttp::new(http);
        let runner = Arc::new(ScriptedRunner::new(cli));
        let io = Arc::new(ForgeIo::with(
            http.clone(),
            runner.clone(),
            std::env::temp_dir(),
            API_BASE,
        ));
        Rig { http, runner, io }
    }

    fn api(rig: &Rig, project: Value) -> GitHubApi {
        GitHubApi::new(&project, rig.io.clone(), kordlet_testkit::sut::test_grant())
    }

    fn argv(call: &[OsString]) -> Vec<String> {
        call.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn token_file(dir: &Path) -> PathBuf {
        let path = dir.join("github.key");
        std::fs::write(&path, "fixture-private-key-123456789").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn the_direct_api_uses_a_private_token_and_the_fixed_https_host() {
        let dir = tempfile::tempdir().unwrap();
        let key = token_file(dir.path());
        let rig = rig(
            vec![
                reply(200, &json!([{"name": "main", "protected": true}])),
                reply(200, &json!({"default_branch": "main"})),
            ],
            vec![],
        );
        let api = api(
            &rig,
            json!({"github_repo": "owner/repo", "github_token_file": key.to_string_lossy()}),
        );
        let result = api.branches().await;
        assert_eq!(result["available"], json!(true));
        assert_eq!(result["default_branch"], json!("main"));
        assert_eq!(result["branches"], json!([{"name": "main", "protected": true}]));
        let seen = rig.http.seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .all(|(url, _)| url.starts_with("https://api.github.com/repos/owner/repo"))
        );
        assert_eq!(
            seen[0].0,
            "https://api.github.com/repos/owner/repo/branches?per_page=100&page=1"
        );
        assert_eq!(seen[1].0, "https://api.github.com/repos/owner/repo");
        assert!(
            seen.iter()
                .all(|(_, bearer)| bearer.as_deref() == Some("fixture-private-key-123456789"))
        );
        assert!(!result.to_string().contains("fixture-private-key"));
        assert!(rig.runner.calls().is_empty(), "a token file means no command is run");
    }

    #[tokio::test]
    async fn a_token_file_that_others_can_read_is_never_used() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let key = token_file(dir.path());
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
            let rig = rig(vec![reply(200, &json!([]))], vec![]);
            let api = api(
                &rig,
                json!({"github_repo": "owner/repo", "github_token_file": key.to_string_lossy()}),
            );
            assert_eq!(api.read("").await.unwrap_err().kind, ForgeErrorKind::Unavailable);
            assert!(
                rig.http.urls().is_empty(),
                "nothing is sent with a credential that is not private"
            );
        }
    }

    #[tokio::test]
    async fn the_cli_read_is_a_fixed_read_only_argv_with_no_shell() {
        let rig = rig(
            vec![],
            vec![
                printed(&json!([{"name": "preview", "protected": false}])),
                printed(&json!({"default_branch": "preview"})),
            ],
        );
        let api = api(&rig, json!({"github_repo": "owner/repo"}));
        let result = api.branches().await;
        assert_eq!(result["default_branch"], json!("preview"));
        let calls: Vec<Vec<String>> = rig.runner.calls().iter().map(|c| argv(c)).collect();
        assert_eq!(
            calls[0],
            vec![
                "gh",
                "api",
                "--hostname",
                "github.com",
                "repos/owner/repo/branches?per_page=100&page=1"
            ]
        );
        assert_eq!(
            calls[1],
            vec!["gh", "api", "--hostname", "github.com", "repos/owner/repo"]
        );
        assert!(rig.http.urls().is_empty());
    }

    #[tokio::test]
    async fn the_cli_may_be_named_or_switched_off_per_project() {
        let rig = rig(
            vec![reply(200, &json!({"default_branch": "main"}))],
            vec![printed(&json!({}))],
        );
        api(
            &rig,
            json!({"github_repo": "owner/repo", "github_cli": "/opt/tools/gh"}),
        )
        .read("")
        .await
        .unwrap();
        assert_eq!(argv(&rig.runner.calls()[0])[0], "/opt/tools/gh");
        // Off: the same API without a credential.
        api(&rig, json!({"github_repo": "owner/repo", "github_cli_fallback": false}))
            .read("")
            .await
            .unwrap();
        assert_eq!(
            rig.http.seen.lock().unwrap()[0],
            (format!("{API_BASE}/repos/owner/repo"), None)
        );
        assert_eq!(rig.runner.calls().len(), 1);
        for bad in [json!([]), json!(""), json!(5)] {
            let rig = rig_none();
            let error = api(&rig, json!({"github_repo": "owner/repo", "github_cli": bad}))
                .read("")
                .await
                .unwrap_err();
            assert_eq!(error.kind, ForgeErrorKind::Unavailable);
            assert!(rig.runner.calls().is_empty());
        }
    }

    fn rig_none() -> Rig {
        rig(vec![], vec![])
    }

    #[tokio::test]
    async fn a_commit_github_never_saw_is_not_found_and_lost_access_is_not() {
        let missing = rig(vec![], vec![refused(&json!({"message": "Not Found", "status": "404"}))]);
        let error = api(&missing, json!({"github_repo": "owner/repo"}))
            .read(&format!("/compare/{HEAD}...release"))
            .await
            .unwrap_err();
        assert_eq!(error.kind, ForgeErrorKind::NotFound);
        let denied = rig(
            vec![],
            vec![refused(&json!({"message": "Bad credentials", "status": "401"}))],
        );
        let error = api(&denied, json!({"github_repo": "owner/repo"}))
            .read("/branches/release")
            .await
            .unwrap_err();
        assert_eq!(error.kind, ForgeErrorKind::Unavailable);
        assert!(!error.to_string().contains("PRIVATE-DIAGNOSTIC"));
        // The same over HTTP.
        let http = rig(
            vec![reply(404, &json!({})), reply(500, &json!({})), reply(301, &json!({}))],
            vec![],
        );
        let plain = api(
            &http,
            json!({"github_repo": "owner/repo", "github_cli_fallback": false}),
        );
        assert_eq!(plain.read("").await.unwrap_err().kind, ForgeErrorKind::NotFound);
        assert_eq!(plain.read("").await.unwrap_err().kind, ForgeErrorKind::Unavailable);
        assert_eq!(plain.read("").await.unwrap_err().kind, ForgeErrorKind::Unavailable);
    }

    #[tokio::test]
    async fn an_answer_over_the_limit_a_failed_run_and_text_that_is_not_json_are_all_unavailable() {
        let big = Scripted {
            stdout: b"[".to_vec(),
            stderr: Vec::new(),
            result: RunResult {
                stdout_truncated: true,
                ..exit(0)
            },
        };
        let cut = Ok(HttpReply {
            status: 200,
            body: vec![b' '; 10],
            truncated: true,
        });
        let garbage = Scripted {
            stdout: b"not json".to_vec(),
            stderr: Vec::new(),
            result: exit(0),
        };
        let timed_out = Scripted {
            stdout: Vec::new(),
            stderr: Vec::new(),
            result: RunResult {
                exit_code: None,
                signal: Some(9),
                timed_out: true,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        };
        let rig = rig(vec![cut], vec![big, garbage, timed_out]);
        let cli = api(&rig, json!({"github_repo": "owner/repo"}));
        assert_eq!(cli.read("").await.unwrap_err().message, TOO_LARGE);
        assert_eq!(cli.read("").await.unwrap_err().kind, ForgeErrorKind::Unavailable);
        assert_eq!(cli.read("").await.unwrap_err().kind, ForgeErrorKind::Unavailable);
        let direct = api(&rig, json!({"github_repo": "owner/repo", "github_cli_fallback": false}));
        assert_eq!(direct.read("").await.unwrap_err().message, TOO_LARGE);
    }

    #[tokio::test]
    async fn a_read_path_can_never_climb_out_of_the_repository_or_change_the_host() {
        for unsafe_path in [
            "/../../user",
            "/branches/../../../user",
            "/%2e%2e/%2E%2e/user",
            "/branches/./x",
            "repos/other/repo",
            "@evil.example.com/",
            "/branches#frag",
            "/branches\\x",
            "/branches x",
            "/branches\nHost: evil",
            "?x=1#frag",
        ] {
            let rig = rig_none();
            let error = api(&rig, json!({"github_repo": "owner/repo"}))
                .read(unsafe_path)
                .await
                .unwrap_err();
            assert_eq!(error.kind, ForgeErrorKind::Invalid, "{unsafe_path:?}");
            assert!(
                rig.runner.calls().is_empty() && rig.http.urls().is_empty(),
                "{unsafe_path:?}"
            );
        }
        for fine in [
            "",
            "/branches/release%2F1",
            "/compare/aaaa...main",
            "/pulls?state=all&head=owner%3Abranch&base=main",
            "?per_page=1",
        ] {
            assert!(safe_suffix(fine), "{fine:?}");
        }
    }

    #[tokio::test]
    async fn only_a_well_formed_repository_is_ever_read() {
        for repo in [
            json!(null),
            json!(""),
            json!("owner"),
            json!("owner/.."),
            json!("../repo"),
            json!("a/b/c"),
            json!("o w/r"),
            json!(5),
        ] {
            let rig = rig_none();
            let error = api(&rig, json!({"github_repo": repo})).read("").await.unwrap_err();
            assert_eq!(error.message, NOT_CONFIGURED, "{repo}");
            assert!(rig.runner.calls().is_empty() && rig.http.urls().is_empty());
        }
        let rig = rig(vec![], vec![printed(&json!({}))]);
        api(&rig, json!({"github_repo": "Owner-1/repo_2.x"}))
            .read("")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn missing_access_never_fabricates_a_branch() {
        let none = rig_none();
        assert_eq!(api(&none, json!({})).branches().await["available"], json!(false));
        let rig = rig(vec![], vec![refused(&json!({"message": "private error"}))]);
        let result = api(&rig, json!({"github_repo": "owner/repo"})).branches().await;
        assert_eq!(result["branches"], json!([]));
        assert_eq!(result["reason"], json!(NO_BRANCHES));
        assert!(!result.to_string().contains("private error"));
    }

    #[tokio::test]
    async fn branch_rows_must_be_real_git_refs_with_a_boolean_protection_flag() {
        for invalid in [
            json!([{"name": "main", "protected": null}]),
            json!([{"name": "../main", "protected": false}]),
            json!([{"name": "main", "protected": "false"}]),
            json!([{"name": "--force", "protected": false}]),
            json!(["main"]),
            json!({"name": "main"}),
        ] {
            let rig = rig(
                vec![],
                vec![printed(&invalid), printed(&json!({"default_branch": "main"}))],
            );
            let result = api(&rig, json!({"github_repo": "owner/repo"})).branches().await;
            assert_eq!(result["available"], json!(false), "{invalid}");
        }
    }

    #[tokio::test]
    async fn branches_are_read_a_hundred_at_a_time_up_to_ten_pages() {
        let page = |n: usize| {
            Value::Array(
                (0..100)
                    .map(|i| json!({"name": format!("b{n}-{i}"), "protected": false}))
                    .collect(),
            )
        };
        let mut cli: Vec<Scripted> = (1..=BRANCH_PAGES).map(|n| printed(&page(n))).collect();
        cli.push(printed(&json!({"default_branch": "b1-0"})));
        let rig = rig(vec![], cli);
        let result = api(&rig, json!({"github_repo": "owner/repo"})).branches().await;
        assert_eq!(result["branches"].as_array().unwrap().len(), 1000);
        assert_eq!(result["truncated"], json!(true));
        assert_eq!(rig.runner.calls().len(), BRANCH_PAGES + 1);
        // A short page ends the listing.
        let rig = self::rig(
            vec![],
            vec![
                printed(&page(1)),
                printed(&json!([{"name": "last", "protected": true}])),
                printed(&json!({"default_branch": "last"})),
            ],
        );
        let result = api(&rig, json!({"github_repo": "owner/repo"})).branches().await;
        assert_eq!(result["branches"].as_array().unwrap().len(), 101);
        assert!(result.get("truncated").is_none());
    }

    #[tokio::test]
    async fn the_default_branch_is_what_github_names_or_nothing() {
        let rig = rig(
            vec![],
            vec![
                printed(&json!({"default_branch": "trunk"})),
                printed(&json!({"default_branch": "a..b"})),
                printed(&json!([])),
            ],
        );
        let api = api(&rig, json!({"github_repo": "owner/repo"}));
        assert_eq!(api.default_branch().await.as_deref(), Some("trunk"));
        assert_eq!(api.default_branch().await, None);
        assert_eq!(api.default_branch().await, None);
    }

    #[tokio::test]
    async fn merge_evidence_requires_a_real_merged_target_and_the_exact_head() {
        let row = json!({"merged": true, "base": {"ref": "main"}, "head": {"sha": HEAD}});
        let good = rig(vec![], vec![printed(&row)]);
        let proof = api(&good, json!({"github_repo": "owner/repo"}))
            .merged_pull_request(3, "main", HEAD)
            .await
            .unwrap();
        assert_eq!(proof["pr_url"], json!("https://github.com/owner/repo/pull/3"));
        assert_eq!(proof["head"], json!(HEAD));
        for changed in [
            json!({"merged": false, "base": {"ref": "main"}, "head": {"sha": HEAD}}),
            json!({"merged": true, "base": {"ref": "other"}, "head": {"sha": HEAD}}),
            json!({"merged": true, "base": {"ref": "main"}, "head": {"sha": BASE}}),
            json!({"merged": "true", "base": {"ref": "main"}, "head": {"sha": HEAD}}),
        ] {
            let rig = rig(vec![], vec![printed(&changed)]);
            let error = api(&rig, json!({"github_repo": "owner/repo"}))
                .merged_pull_request(3, "main", HEAD)
                .await
                .unwrap_err();
            assert_eq!(error.kind, ForgeErrorKind::Unavailable, "{changed}");
        }
        let none = rig_none();
        for number in [0, -4] {
            assert_eq!(
                api(&none, json!({"github_repo": "owner/repo"}))
                    .merged_pull_request(number, "main", HEAD)
                    .await
                    .unwrap_err()
                    .kind,
                ForgeErrorKind::Invalid
            );
        }
        assert!(none.runner.calls().is_empty());
    }

    #[tokio::test]
    async fn a_direct_push_is_proven_by_a_comparison_that_is_ahead_or_identical_and_not_behind() {
        for (status, behind, proven) in [
            ("ahead", 0, true),
            ("identical", 0, true),
            ("ahead", 1, false),
            ("behind", 0, false),
            ("diverged", 0, false),
        ] {
            let rig = rig(vec![], vec![printed(&json!({"status": status, "behind_by": behind}))]);
            let outcome = api(&rig, json!({"github_repo": "owner/repo"}))
                .pushed_branch("release/1.0", HEAD)
                .await;
            assert_eq!(outcome.is_ok(), proven, "{status} {behind}");
            if proven {
                let calls = rig.runner.calls();
                assert!(
                    argv(&calls[0])[4].ends_with(&format!("/compare/{HEAD}...release%2F1.0")),
                    "{:?}",
                    argv(&calls[0])
                );
                assert_eq!(outcome.unwrap()["method"], json!("direct_push"));
            }
        }
        let none = rig_none();
        let bad = api(&none, json!({"github_repo": "owner/repo"}));
        assert_eq!(
            bad.pushed_branch("main", "abc").await.unwrap_err().kind,
            ForgeErrorKind::Invalid
        );
        assert_eq!(
            bad.pushed_branch("../main", HEAD).await.unwrap_err().kind,
            ForgeErrorKind::Invalid
        );
        assert!(none.runner.calls().is_empty());
    }

    // --- project setup ---------------------------------------------------------------------------------------

    fn service_with(config: Value, rig: &Rig) -> GitHubService {
        GitHubService::new(
            DomainConfig::from_v1(&config),
            StepClock::at(T0),
            kordlet_testkit::sut::test_grant(),
            rig.io.clone(),
        )
    }

    #[test]
    fn the_setup_cli_is_the_one_the_configuration_names_found_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("my-gh");
        std::fs::write(&named, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config = |v: Value| DomainConfig::from_v1(&v);
        let by_path = json!({"project_management": {"github_cli": named.to_string_lossy()}});
        assert_eq!(setup_cli(&config(by_path)), Some(named.clone()));
        let connection = json!({"github_connections": {"default": {"github_cli": named.to_string_lossy()}}});
        assert_eq!(setup_cli(&config(connection)), Some(named.clone()));
        let management_wins = json!({"project_management": {"github_cli": named.to_string_lossy()},
            "github_connections": {"default": {"github_cli": "/nonexistent/gh"}}});
        assert_eq!(setup_cli(&config(management_wins)), Some(named.clone()));
        for unusable in [json!(""), json!(5), json!(["gh"]), json!("/nonexistent/gh")] {
            assert_eq!(
                setup_cli(&config(json!({"project_management": {"github_cli": unusable}}))),
                None
            );
        }
        assert_eq!(which("definitely-not-a-program-kordlet"), None);
    }

    fn preview_runs() -> Vec<Scripted> {
        vec![
            printed(&json!({"full_name": "owner/demo", "name": "demo", "default_branch": "main"})),
            printed(&json!([{"name": "main", "protected": true}, {"name": "dev", "protected": false}])),
            printed(&json!([{"name": "Cargo.toml", "type": "file"}])),
        ]
    }

    #[tokio::test]
    async fn a_project_preview_is_read_through_the_owners_login_and_never_through_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("gh");
        std::fs::write(&named, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let rig = rig(vec![], preview_runs());
        let service = service_with(
            json!({"project_management": {"github_cli": named.to_string_lossy()}}),
            &rig,
        );
        let preview = service.preview_repo(&json!("owner/demo")).await.unwrap();
        assert_eq!(preview["available"], json!(true));
        assert_eq!(preview["default_branch"], json!("main"));
        assert_eq!(preview["suggested_test_command"], json!("cargo test"));
        let calls: Vec<Vec<String>> = rig.runner.calls().iter().map(|c| argv(c)).collect();
        assert_eq!(calls[0][1..], ["api", "--hostname", "github.com", "repos/owner/demo"]);
        assert_eq!(calls[1][4], "repos/owner/demo/branches?per_page=100&page=1");
        assert_eq!(calls[2][4], "repos/owner/demo/contents/?ref=main");
        assert!(rig.http.urls().is_empty());
    }

    #[tokio::test]
    async fn a_preview_without_a_cli_or_with_a_failing_one_says_why_in_fixed_words() {
        let rig = rig_none();
        let service = service_with(json!({"project_management": {"github_cli": "/nonexistent/gh"}}), &rig);
        let preview = service.preview_repo(&json!("owner/demo")).await.unwrap();
        assert_eq!(preview["available"], json!(false));
        assert_eq!(preview["reason"], json!(Unavailable::NO_CLI));
        assert!(rig.runner.calls().is_empty());
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("gh");
        std::fs::write(&named, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&named, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let failing = rig_with_cli(vec![refused(&json!({"message": "x"}))]);
        let service = service_with(
            json!({"project_management": {"github_cli": named.to_string_lossy()}}),
            &failing,
        );
        let preview = service.preview_repo(&json!("owner/demo")).await.unwrap();
        assert_eq!(preview["reason"], json!(Unavailable::READ_FAILED));
        assert!(!preview.to_string().contains("PRIVATE-DIAGNOSTIC"));
        assert!(
            service.preview(Map::new()).await.is_err(),
            "preview takes exactly the repository"
        );
        assert!(service.preview_repo(&json!("not a repository")).await.is_err());
    }

    fn rig_with_cli(cli: Vec<Scripted>) -> Rig {
        rig(vec![], cli)
    }

    // --- the facades' reads ----------------------------------------------------------------------------------

    fn enrolled(extra: Value) -> Value {
        let mut project = json!({"managed": true, "github_repo": "owner/repo"});
        project
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"projects": {"demo": project}})
    }

    #[tokio::test]
    async fn the_publication_read_takes_the_pull_and_the_branch_only_when_it_is_not_merged() {
        let request =
            json!({"pull_path": "/pulls/7", "branch_path": "/branches/release", "expected": {"repo": "owner/repo"}});
        let open = rig(
            vec![],
            vec![
                printed(&json!({"number": 7, "merged": false})),
                printed(&json!({"name": "release"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &open);
        let view = MemView::new();
        let observed = service.reconcile_observation(&view, "demo", &request).await.unwrap();
        assert_eq!(observed["pull"]["number"], json!(7));
        assert_eq!(observed["branch"]["name"], json!("release"));
        assert_eq!(observed["expected"], json!({"repo": "owner/repo"}));
        assert_eq!(observed["observed_at"], json!(1_767_225_600.0));
        let merged = rig(vec![], vec![printed(&json!({"number": 7, "merged": true}))]);
        let service = service_with(enrolled(json!({})), &merged);
        let observed = service.reconcile_observation(&view, "demo", &request).await.unwrap();
        assert!(observed.get("branch").is_none());
        assert_eq!(merged.runner.calls().len(), 1);
        let bad = service
            .reconcile_observation(&view, "demo", &json!({"expected": {}}))
            .await
            .unwrap_err();
        assert_eq!(bad.kind, ForgeErrorKind::Invalid);
        let unknown = service
            .reconcile_observation(&view, "other", &request)
            .await
            .unwrap_err();
        assert_eq!(unknown.kind, ForgeErrorKind::Unavailable);
    }

    #[tokio::test]
    async fn the_destination_read_takes_three_reads_and_marks_a_commit_github_never_saw() {
        let reads = json!({"checkpoint": {"job_id": "job-1", "attempt": 2, "base_commit": BASE},
            "target_branch": "release", "base_commit": BASE,
            "reads": {"branch": "/branches/release", "pulls": "/pulls?state=all&head=owner%3Acodex%2Fkordlet%2Frun-1&base=release",
                "compare": format!("/compare/{HEAD}...release")}});
        let seen = rig(
            vec![],
            vec![
                printed(&json!({"name": "release", "commit": {"sha": HEAD}})),
                printed(&json!([])),
                printed(&json!({"status": "diverged"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &seen);
        let view = MemView::new();
        let observed = service.destination_observation(&view, "demo", &reads).await.unwrap();
        assert_eq!(observed["checkpoint"]["attempt"], json!(2));
        assert_eq!(observed["branch"]["name"], json!("release"));
        assert_eq!(observed["compare"]["status"], json!("diverged"));
        assert!(observed.get("compare_missing").is_none());
        let paths: Vec<String> = seen.runner.calls().iter().map(|c| argv(c)[4].clone()).collect();
        assert_eq!(paths[0], "repos/owner/repo/branches/release");
        assert!(paths[1].starts_with("repos/owner/repo/pulls?state=all"));
        assert!(paths[2].starts_with(&format!("repos/owner/repo/compare/{HEAD}...")));
        let unseen = rig(
            vec![],
            vec![
                printed(&json!({"name": "release", "commit": {"sha": HEAD}})),
                printed(&json!([])),
                refused(&json!({"message": "Not Found", "status": "404"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &unseen);
        let observed = service.destination_observation(&view, "demo", &reads).await.unwrap();
        assert_eq!(observed["compare_missing"], json!(true));
        assert!(observed.get("compare").is_none());
        let denied = rig(
            vec![],
            vec![
                printed(&json!({"name": "release", "commit": {"sha": HEAD}})),
                printed(&json!([])),
                refused(&json!({"status": "401"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &denied);
        assert_eq!(
            service
                .destination_observation(&view, "demo", &reads)
                .await
                .unwrap_err()
                .kind,
            ForgeErrorKind::Unavailable
        );
    }

    #[tokio::test]
    async fn the_follow_up_read_compares_only_when_a_publication_is_stored_and_the_head_is_a_commit() {
        let read = |integrated: Option<&str>| PrepareRead {
            parent_id: "run-1".into(),
            source_head: json!(HEAD),
            target_branch: "release/1".into(),
            integrated: integrated.map(str::to_string),
        };
        let view = MemView::new();
        let with = rig(
            vec![],
            vec![
                printed(&json!({"name": "release/1", "commit": {"sha": BASE}})),
                printed(&json!({"status": "ahead"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &with);
        let reads = service.followup_reads(&view, "demo", &read(Some(HEAD))).await.unwrap();
        assert_eq!(reads.compare, Some(json!({"status": "ahead"})));
        assert_eq!(reads.observed_at, 1_767_225_600.0);
        let paths: Vec<String> = with.runner.calls().iter().map(|c| argv(c)[4].clone()).collect();
        assert_eq!(paths[0], "repos/owner/repo/branches/release%2F1");
        assert_eq!(paths[1], format!("repos/owner/repo/compare/{HEAD}...{BASE}"));
        let alone = rig(
            vec![],
            vec![printed(&json!({"name": "release/1", "commit": {"sha": BASE}}))],
        );
        let service = service_with(enrolled(json!({})), &alone);
        assert_eq!(
            service
                .followup_reads(&view, "demo", &read(None))
                .await
                .unwrap()
                .compare,
            None
        );
        let hostile = rig(
            vec![],
            vec![printed(&json!({"name": "release/1", "commit": {"sha": "../../x"}}))],
        );
        let service = service_with(enrolled(json!({})), &hostile);
        let reads = service.followup_reads(&view, "demo", &read(Some(HEAD))).await.unwrap();
        assert_eq!(
            reads.compare, None,
            "a head that is not a commit id never becomes part of a path"
        );
        assert_eq!(hostile.runner.calls().len(), 1);
    }

    // --- the branch list ---------------------------------------------------------------------------------------

    fn listing(names: &[&str]) -> Value {
        Value::Array(names.iter().map(|n| json!({"name": n, "protected": false})).collect())
    }

    fn observation_view(observed_at: &str) -> MemView {
        let mut view = MemView::new();
        view.put_setting(
            "github:demo",
            json!({"repo": "owner/repo", "observed_at": observed_at, "default_branch": "main",
                "branches": [{"name": "main", "protected": true}]}),
        );
        view
    }

    #[tokio::test]
    async fn the_branch_list_is_kept_for_thirty_seconds() {
        let rig = rig(
            vec![],
            vec![
                printed(&listing(&["main"])),
                printed(&json!({"default_branch": "main"})),
                printed(&listing(&["main", "next"])),
                printed(&json!({"default_branch": "main"})),
            ],
        );
        let clock = StepClock::at(T0);
        let service = GitHubService::new(
            DomainConfig::from_v1(&enrolled(json!({}))),
            clock.clone(),
            kordlet_testkit::sut::test_grant(),
            rig.io.clone(),
        );
        let view = MemView::new();
        let first = service.branches(&view, "demo").await.unwrap();
        assert_eq!(first["branches"].as_array().unwrap().len(), 1);
        clock.advance_s(29);
        assert_eq!(service.branches(&view, "demo").await.unwrap(), first);
        assert_eq!(rig.runner.calls().len(), 2, "served from the cache");
        clock.advance_s(1);
        let later = service.branches(&view, "demo").await.unwrap();
        assert_eq!(later["branches"].as_array().unwrap().len(), 2);
        assert_eq!(
            service.branches(&view, "unknown").await.unwrap_err(),
            Rejection::BadRequest("Project is not enrolled".into())
        );
    }

    #[tokio::test]
    async fn a_projects_own_token_read_comes_first_then_the_workers_observation_then_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let key = token_file(dir.path());
        let with_token = enrolled(json!({"github_token_file": key.to_string_lossy()}));
        // The token read works: no observation and no command is needed.
        let rig_ok = rig(
            vec![
                reply(200, &listing(&["main"])),
                reply(200, &json!({"default_branch": "main"})),
            ],
            vec![],
        );
        let service = service_with(with_token.clone(), &rig_ok);
        let view = observation_view("2026-01-01T00:00:00+00:00");
        let served = service.branches(&view, "demo").await.unwrap();
        assert!(
            served.get("source").is_none(),
            "the project's own read, not the worker's"
        );
        assert!(rig_ok.runner.calls().is_empty());
        // The token read fails: the worker's fresh observation is served and no command is run.
        let rig_down = rig(vec![Err(NetError::Connect)], vec![]);
        let service = service_with(with_token.clone(), &rig_down);
        let observed = service.branches(&view, "demo").await.unwrap();
        assert_eq!(observed["source"], json!("worker_github_api"));
        assert_eq!(observed["default_branch"], json!("main"));
        // The token read fails and there is no observation: unavailable, and no command is tried instead.
        let rig_none_seen = rig(vec![Err(NetError::Connect)], vec![]);
        let service = service_with(with_token, &rig_none_seen);
        let nothing = service.branches(&MemView::new(), "demo").await.unwrap();
        assert_eq!(nothing["available"], json!(false));
        assert!(rig_none_seen.runner.calls().is_empty());
        // No token: a fresh observation is served without any read; a stale one makes the CLI read.
        let rig_obs = rig_none();
        let service = service_with(enrolled(json!({})), &rig_obs);
        assert_eq!(
            service.branches(&view, "demo").await.unwrap()["source"],
            json!("worker_github_api")
        );
        assert!(rig_obs.runner.calls().is_empty());
        let stale = observation_view("2025-12-31T00:00:00+00:00");
        let rig_cli = rig(
            vec![],
            vec![
                printed(&listing(&["live"])),
                printed(&json!({"default_branch": "live"})),
            ],
        );
        let service = service_with(enrolled(json!({})), &rig_cli);
        let live = service.branches(&stale, "demo").await.unwrap();
        assert_eq!(live["default_branch"], json!("live"));
        assert_eq!(rig_cli.runner.calls().len(), 2);
    }

    #[test]
    fn errors_never_carry_a_url_a_header_or_a_path() {
        for error in [
            ForgeError::not_found(),
            ForgeError::unavailable(NOT_CONFIGURED),
            ForgeError::invalid("Invalid tested commit"),
        ] {
            let text = format!("{error} {error:?}");
            for private in ["http", "Bearer", "token_file", "api.github.com", "/"] {
                assert!(!text.contains(private), "{private} in {text}");
            }
        }
        let rejection: Rejection = ForgeError::not_found().into();
        assert_eq!(
            rejection,
            Rejection::BadRequest("GitHub metadata is unavailable; check repository access".into())
        );
    }

    // IDEAS-01: an idea's open pull request is read at most every two minutes: its state, its head and the checks of
    // that head; a merged one needs no checks read.
    #[tokio::test]
    async fn an_ideas_pull_request_is_read_at_most_every_two_minutes() {
        let rig = rig(
            vec![],
            vec![
                printed(
                    &json!({"number": 7, "state": "open", "merged": false, "head": {"sha": HEAD},
                    "auto_merge": {"merge_method": "squash"}}),
                ),
                printed(&json!({"check_runs": [{"status": "completed", "conclusion": "success"},
                    {"status": "in_progress"}]})),
                printed(&json!({"state": "success", "total_count": 1})),
                printed(&json!({"number": 7, "state": "closed", "merged": true, "head": {"sha": HEAD}})),
            ],
        );
        let clock = StepClock::at(T0);
        let service = GitHubService::new(
            DomainConfig::from_v1(&enrolled(json!({}))),
            clock.clone(),
            kordlet_testkit::sut::test_grant(),
            rig.io.clone(),
        );
        let policy = service.policy(&MemView::new(), "demo").unwrap();
        let watch = kordlet_domain::idea_finish::Watch {
            draft_id: "draft-1".into(),
            project: "demo".into(),
            number: 7,
        };
        let open = service
            .idea_pull_request_observation(&policy, &watch)
            .await
            .expect("read");
        assert_eq!(
            open,
            json!({"number": 7, "state": "open", "merged": false, "checks": "pending", "head": HEAD,
                "auto_merge": true})
        );
        let paths: Vec<String> = rig
            .runner
            .calls()
            .iter()
            .map(|c| argv(c).last().cloned().unwrap())
            .collect();
        assert_eq!(
            paths,
            [
                "repos/owner/repo/pulls/7".to_string(),
                format!("repos/owner/repo/commits/{HEAD}/check-runs?per_page=100"),
                format!("repos/owner/repo/commits/{HEAD}/status"),
            ]
        );
        clock.advance_s(119);
        assert!(service.idea_pull_request_observation(&policy, &watch).await.is_none());
        assert_eq!(rig.runner.calls().len(), 3, "not read again within two minutes");
        clock.advance_s(1);
        let merged = service
            .idea_pull_request_observation(&policy, &watch)
            .await
            .expect("read");
        assert_eq!(
            (
                &merged["merged"],
                &merged["state"],
                &merged["checks"],
                &merged["auto_merge"]
            ),
            (&json!(true), &json!("closed"), &json!("passed"), &json!(false))
        );
        assert_eq!(rig.runner.calls().len(), 4);
    }
}
