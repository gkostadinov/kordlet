//! Attempt-scoped checkouts: Git invocation with the owner's configuration isolated, project and checkout
//! identity, and `Workspace::prepare`, which builds the worktree of one attempt from the run's base commit and the
//! bundles of the steps it depends on.
//!
//! Ported from `swarmhub/worker.py:763-880` and `_workspace` (`:1043-1161`). The branch of an attempt is
//! `codex/swarm-<worker>-<job>-attempt-N`; every attempt gets its own worktree, so in parity mode the worktree lock
//! never contends.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, OutputSink, RunError, Runner, SystemRunner};
use kordlet_types::failure::{FailureClass, FailureCode, from_v1_reason};
use serde::{Deserialize, Serialize};

use super::bundle::ArtifactSource;
use super::registry::{APP_WORKTREES, JOB_WORKTREES, Registry};
use super::sync::{self, SourceContext, SourceSyncSpec};
use super::wtlock::{Guard, Holder, WorktreeLock};

/// The prefix of a worktree this worker places inside an owner's checkout.
pub const OWNER_WORKTREE_PREFIX: &str = "kordlet-";
/// Installed dependencies are never committed and never count as uncommitted work.
pub const DEPENDENCY_EXCLUDES: [&str; 4] = [
    ":(exclude,glob)**/node_modules/**",
    ":(exclude).kordlet-dependencies",
    ":(exclude,glob)**/.yarn/**",
    ":(exclude,glob)**/.pnp.*",
];
/// How long a Git command may run unless the caller says otherwise.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(45);

// ------------------------------------------------------------------------------------------------------ failures

/// A failure with one detail line; the line is bounded and never carries more than the last 1200 characters.
pub(crate) fn fail(class: FailureClass, code: &str, detail: &str) -> FailureCode {
    let base = FailureCode::new(class, code).unwrap_or_else(|_| FailureCode::unclassified());
    base.with_param("detail", tail(detail, 1200))
}

/// A failure by v1 reason (`from_v1_reason`) with one detail line.
pub(crate) fn v1_fail(reason: &str, detail: &str) -> FailureCode {
    from_v1_reason(reason).with_param("detail", tail(detail, 1200))
}

/// `workspace.checkout_failed`.
pub(crate) fn checkout_failed(detail: &str) -> FailureCode {
    fail(FailureClass::Workspace, "checkout_failed", detail)
}

fn tail(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(max)..].iter().collect()
}

/// A Git revision as the controller sends it: 40 lower-case hexadecimal digits.
pub fn is_revision(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn revision(value: &str) -> Result<String, FailureCode> {
    if is_revision(value) {
        Ok(value.to_string())
    } else {
        Err(fail(
            FailureClass::Integrity,
            "reference_mismatch",
            "Invalid Git revision in job workspace",
        ))
    }
}

/// An identifier as v1 accepts it: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
pub fn is_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value.len() <= 96
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub(crate) fn identifier(value: &str, what: &str) -> Result<String, FailureCode> {
    if is_identifier(value) {
        Ok(value.to_string())
    } else {
        Err(checkout_failed(&format!("Invalid {what}")))
    }
}

/// Whether the path `text` is `dir` or lies under it.
fn within(text: &str, dir: &str) -> bool {
    text == dir || text.starts_with(&format!("{dir}{}", std::path::MAIN_SEPARATOR))
}

/// A path as it is handed to Git: verbatim on Windows, so long paths work.
pub fn path_arg(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        kordlet_proc::windows::to_verbatim(&text)
    }
    #[cfg(not(windows))]
    {
        text
    }
}

// ------------------------------------------------------------------------------------------------------ Git

/// What a Git command printed.
#[derive(Debug, Clone)]
pub struct GitOut {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GitOut {
    /// Exit code zero.
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    /// Standard output, trimmed.
    pub fn text(&self) -> &str {
        self.stdout.trim()
    }
    /// Standard output as lines.
    pub fn lines(&self) -> Vec<String> {
        self.stdout.lines().map(str::to_string).collect()
    }
}

/// A linked worktree's Git directory as the worker checked it ([`PinnedGit::check`]). A session in the worktree can
/// write its `.git` file and point it at a repository of its own whose configuration runs a command
/// (`core.fsmonitor`, a filter) or names another work tree (`core.worktree`); so every worker Git command in a
/// worktree after a session runs through this ([`Git::run_pinned`], [`Git::run_in_common`]), never by discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinnedGit {
    /// `<common>/worktrees/<name>`, resolved.
    pub(crate) git_dir: PathBuf,
    /// The repository the worktree belongs to (its common Git directory), resolved.
    pub(crate) common: PathBuf,
    /// The worktree, as given.
    pub(crate) work_tree: PathBuf,
}

impl PinnedGit {
    /// The worktree at `path` checked: a real directory (not a link) whose `.git` is a regular file naming
    /// `<common>/worktrees/<name>`, whose `commondir` leads back to `<common>` and whose `gitdir` back to this `.git`,
    /// and `<common>` one of the repositories `known` accepts (given resolved). `None` otherwise: nothing may run there
    /// through Git.
    pub(crate) fn check(path: &Path, known: impl Fn(&Path) -> bool) -> Option<PinnedGit> {
        PinnedGit::inspect(path, None, known).ok()
    }

    /// [`PinnedGit::check`] with the reason a worktree is refused. `dotgit` is the worktree's `.git` file as the worker
    /// made it, when it has it (else the file as it is now): the Git directory it names is the one checked.
    pub(crate) fn inspect(
        path: &Path,
        dotgit: Option<&[u8]>,
        known: impl Fn(&Path) -> bool,
    ) -> Result<PinnedGit, &'static str> {
        let real = |p: &Path| std::fs::canonicalize(p).map_err(|_| "a Git administration path is missing");
        let read = |p: &Path, missing: &'static str| -> Result<PathBuf, &'static str> {
            let bytes = kordlet_proc::fs::read_regular(p, 8192).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    missing
                } else {
                    "a Git administration file is not a plain file"
                }
            })?;
            Ok(PathBuf::from(String::from_utf8_lossy(&bytes).trim().to_string()))
        };
        if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err("the worktree is not a directory");
        }
        let marker = path.join(".git");
        let named = match dotgit {
            Some(bytes) => bytes.to_vec(),
            None => {
                kordlet_proc::fs::read_regular(&marker, 8192).map_err(|_| "the worktree's .git is not a plain file")?
            }
        };
        let named = String::from_utf8(named).map_err(|_| "the worktree's .git is not text")?;
        let named = PathBuf::from(
            named
                .trim()
                .strip_prefix("gitdir:")
                .ok_or("the worktree's .git names no Git directory")?
                .trim(),
        );
        let git_dir = real(&if named.is_absolute() { named } else { path.join(named) })?;
        let parent = git_dir.parent().ok_or("the Git directory has no parent")?;
        if parent.file_name().is_none_or(|n| n != "worktrees") || git_dir.file_name().is_none() {
            return Err("the Git directory is not <common>/worktrees/<name>");
        }
        let common = parent
            .parent()
            .ok_or("the Git directory has no common directory")?
            .to_path_buf();
        if !known(&common) {
            return Err("the Git directory belongs to another repository");
        }
        // Relative links (`worktree.useRelativePaths`) are relative to the Git directory.
        let resolve = |p: PathBuf| real(&if p.is_absolute() { p } else { git_dir.join(p) });
        if resolve(read(
            &git_dir.join("commondir"),
            "the Git directory names no common directory",
        )?)? != common
        {
            return Err("commondir leads to another repository");
        }
        if resolve(read(&git_dir.join("gitdir"), "the Git directory names no worktree")?)? != real(&marker)? {
            return Err("the Git directory names another worktree");
        }
        Ok(PinnedGit {
            git_dir,
            common,
            work_tree: path.to_path_buf(),
        })
    }

    /// The worktree at `path` checked against the repositories `repos` (resolved by [`repository_dir`]).
    pub(crate) fn check_in(path: &Path, repos: &[PathBuf]) -> Option<PinnedGit> {
        let repos: Vec<PathBuf> = repos.iter().filter_map(|r| repository_dir(r)).collect();
        PinnedGit::check(path, |common| repos.iter().any(|r| r == common))
    }

    /// `-c core.fsmonitor=false -c core.hooksPath=<hooks> -c submodule.recurse=false --git-dir=<git_dir>
    /// --work-tree=<work_tree> args…`: no hook, no filesystem monitor, and no command that recurses into a submodule.
    fn argv(&self, hooks: &str, args: &[&str]) -> Vec<String> {
        let mut argv = vec![
            "-c".to_string(),
            "core.fsmonitor=false".to_string(),
            "-c".to_string(),
            format!("core.hooksPath={hooks}"),
            "-c".to_string(),
            "submodule.recurse=false".to_string(),
            format!("--git-dir={}", path_arg(&self.git_dir)),
            format!("--work-tree={}", path_arg(&self.work_tree)),
        ];
        argv.extend(args.iter().map(|a| a.to_string()));
        argv
    }
}

/// The common Git directory of the repository `repo` names, resolved: `repo` itself when it is a directory; when it is
/// a `.git` file (a linked worktree's, a submodule's, a separate Git directory's), the Git directory its `gitdir:`
/// names, or that directory's `commondir` when it has one. `None` when it is neither, or cannot be read.
pub(crate) fn repository_dir(repo: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(repo).ok()?;
    if !meta.is_file() {
        return std::fs::canonicalize(repo).ok().filter(|r| r.is_dir());
    }
    let bytes = kordlet_proc::fs::read_regular(repo, 8192).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let named = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let base = repo.parent()?;
    let git_dir = std::fs::canonicalize(if named.is_absolute() { named } else { base.join(named) }).ok()?;
    if !git_dir.is_dir() {
        return None;
    }
    match kordlet_proc::fs::read_regular(&git_dir.join("commondir"), 8192) {
        Ok(bytes) => {
            let common = PathBuf::from(String::from_utf8_lossy(&bytes).trim().to_string());
            let common = if common.is_absolute() {
                common
            } else {
                git_dir.join(common)
            };
            std::fs::canonicalize(common).ok().filter(|c| c.is_dir())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(git_dir),
        Err(_) => None,
    }
}

/// Which output lines a filtered run keeps ([`Git::run_unchecked_lines`]).
type KeepLine<'a> = &'a dyn Fn(&[u8]) -> bool;

/// Collects a command's output, its stdout filtered line by line when `keep` is given.
struct LineFilter<'a> {
    keep: Option<KeepLine<'a>>,
    partial: Vec<u8>,
    out: CollectSink,
}

impl LineFilter<'_> {
    fn flush(&mut self) {
        if let Some(keep) = self.keep
            && !self.partial.is_empty()
        {
            let line = std::mem::take(&mut self.partial);
            if keep(&line) {
                self.out.stdout.extend_from_slice(&line);
            }
        }
    }
}

impl OutputSink for LineFilter<'_> {
    fn stdout(&mut self, chunk: &[u8]) {
        let Some(keep) = self.keep else {
            self.out.stdout.extend_from_slice(chunk);
            return;
        };
        let mut rest = chunk;
        while let Some(pos) = rest.iter().position(|b| *b == b'\n') {
            self.partial.extend_from_slice(&rest[..=pos]);
            let line = std::mem::take(&mut self.partial);
            if keep(&line) {
                self.out.stdout.extend_from_slice(&line);
            }
            rest = &rest[pos + 1..];
        }
        self.partial.extend_from_slice(rest);
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.out.stderr.extend_from_slice(chunk);
    }
}

/// A Git run's answer: its output whatever the exit code; a command that could not run, timed out, was cancelled or
/// printed more than the caps allow is a failure.
fn ran_out(
    ran: Result<kordlet_proc::RunResult, RunError>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
) -> Result<GitOut, FailureCode> {
    match ran {
        Ok(result) if result.timed_out => Err(v1_fail("timeout", "Git command interrupted: timeout")),
        Ok(result) if result.stdout_truncated || result.stderr_truncated => Err(v1_fail(
            "output_limit",
            "Git command printed more than the output limit",
        )),
        Ok(result) => Ok(GitOut {
            code: result.exit_code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        Err(RunError::Cancelled { .. }) => Err(v1_fail("cancelled", "Git command interrupted: cancelled")),
        Err(RunError::CleanupFailed { .. }) => Err(fail(
            FailureClass::Workspace,
            "cleanup_failed",
            "A Git process tree could not be confirmed stopped",
        )),
        Err(RunError::Refused(why)) => Err(v1_fail("executable_missing", &why)),
        Err(RunError::Spawn(error)) => Err(v1_fail(
            "executable_missing",
            &format!("Git command unavailable: {error}"),
        )),
    }
}

/// Writes a command's stdout to a file, at most `max` bytes ([`Git::run_pinned_to_file`]); past them, or when a write
/// fails, it stops the command. Its stderr is kept, at most 64 KiB.
struct FileSink<'a> {
    file: &'a mut std::fs::File,
    written: u64,
    max: u64,
    over: bool,
    error: Option<std::io::Error>,
    stderr: Vec<u8>,
    stop: CancelToken,
    /// The Git runner's own token: a cancelled worker stops this command too.
    outer: CancelToken,
}

impl OutputSink for FileSink<'_> {
    fn stdout(&mut self, chunk: &[u8]) {
        use std::io::Write as _;
        if self.outer.is_cancelled() {
            self.stop.cancel();
        }
        if self.over || self.error.is_some() {
            return;
        }
        if self.written.saturating_add(chunk.len() as u64) > self.max {
            self.over = true;
            self.stop.cancel();
            return;
        }
        match self.file.write_all(chunk) {
            Ok(()) => self.written += chunk.len() as u64,
            Err(e) => {
                self.error = Some(e);
                self.stop.cancel();
            }
        }
    }
    fn stderr(&mut self, chunk: &[u8]) {
        let room = (64usize << 10).saturating_sub(self.stderr.len());
        self.stderr.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
}

/// The gitlinks of `git ls-files -s` output (mode 160000) under `work_tree` whose folder holds a repository (`.git`),
/// with the commit each records. A path Git quoted is unquoted; `None` when one cannot be read (or a line not), so the
/// caller counts that as work.
pub(crate) fn filled_gitlinks(work_tree: &Path, listed: &str) -> Option<Vec<(PathBuf, String)>> {
    let mut found = Vec::new();
    for line in listed.lines().filter(|l| !l.is_empty()) {
        let (meta, name) = line.split_once('\t')?;
        let mut parts = meta.split_whitespace();
        let (mode, sha) = (parts.next()?, parts.next()?);
        if mode != "160000" {
            continue;
        }
        if !is_revision(sha) {
            return None;
        }
        let dir = work_tree.join(unquote(name)?);
        if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            found.push((dir, sha.to_string()));
        }
    }
    Some(found)
}

/// Keeps the gitlink lines of `git ls-files -s` output ([`Git::run_unchecked_lines`]).
pub(crate) fn gitlink_line(line: &[u8]) -> bool {
    line.starts_with(b"160000 ")
}

/// A path as `git ls-files` prints it, C-quoted when it holds a quote, a backslash or a control character; `None` when
/// the quoting cannot be read.
fn unquote(name: &str) -> Option<String> {
    let Some(inner) = name.strip_prefix('"') else {
        return Some(name.to_string());
    };
    let inner = inner.strip_suffix('"')?;
    let mut out: Vec<u8> = Vec::new();
    let mut bytes = inner.bytes();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next()? {
            b'a' => out.push(7),
            b'b' => out.push(8),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'v' => out.push(11),
            b'f' => out.push(12),
            b'r' => out.push(b'\r'),
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            d @ b'0'..=b'3' => {
                let (e, f) = (bytes.next()?, bytes.next()?);
                if !(b'0'..=b'7').contains(&e) || !(b'0'..=b'7').contains(&f) {
                    return None;
                }
                out.push((d - b'0') * 64 + (e - b'0') * 8 + (f - b'0'));
            }
            _ => return None,
        }
    }
    String::from_utf8(out).ok()
}

/// Removes secrets from text before it reaches a failure.
pub type Redactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Runs Git as a bounded child with a fixed identity and no signing. Inside an owner's checkout it never runs the
/// owner's hooks and switches off automatic gc and maintenance.
#[derive(Clone)]
pub struct Git {
    runner: Arc<dyn Runner>,
    state: PathBuf,
    owner_roots: Arc<Mutex<BTreeSet<String>>>,
    /// `WarmWorktrees`: the warm mirrors (`true`: no global or system configuration either) and warm worktree roots
    /// whose Git commands run hardened ([`Git::harden`]).
    hardened: Arc<Mutex<BTreeMap<String, bool>>>,
    /// Worktrees whose Git commands name their Git directory, common directory and work tree outright
    /// ([`Git::pin`]), whatever their `.git` file says: per worktree the pins held, the latest one in force.
    pins: Arc<Mutex<BTreeMap<String, Vec<EnvPin>>>>,
    cancel: CancelToken,
    redact: Redactor,
}

/// The settings of every Git command in a confined session's worktree during its job ([`Git::pin`] with `confined`):
/// never a filesystem monitor, and never a process inside a submodule (a nested repository a session left
/// has a configuration of its own, whose filters and monitor `status` and `diff` would otherwise run there).
/// `diff.ignoreSubmodules=dirty` still shows a moved submodule pointer; only what is changed inside a submodule's own
/// work tree is not looked at. A worktree outside a confined session keeps v1's commands.
pub const CONFINED_GIT: &[&str] = &[
    "core.fsmonitor=false",
    "diff.ignoreSubmodules=dirty",
    "submodule.recurse=false",
    "status.submoduleSummary=false",
];

/// One pinned worktree ([`Git::pin`]).
#[derive(Debug, Clone)]
struct EnvPin {
    git_dir: PathBuf,
    common_dir: PathBuf,
    confined: bool,
    token: u64,
}

/// Holds a worktree's Git commands to the Git directory the worker checked ([`Git::pin`]) until it is dropped. The
/// latest pin held is in force; dropping a guard removes its own pin only, so a later pin is never removed by an
/// earlier guard, and an earlier one (the checkout's own, held for the whole job) is in force again once a later one
/// (a confined session's) goes.
#[derive(Debug)]
pub struct PinGuard {
    pins: Arc<Mutex<BTreeMap<String, Vec<EnvPin>>>>,
    key: String,
    token: u64,
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if let Ok(mut pins) = self.pins.lock()
            && let Some(held) = pins.get_mut(&self.key)
        {
            held.retain(|p| p.token != self.token);
            if held.is_empty() {
                pins.remove(&self.key);
            }
        }
    }
}

impl std::fmt::Debug for Git {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Git")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Git {
    /// Git run by the system runner, keeping its private files under `state`.
    pub fn new(state: &Path) -> Self {
        Git::with_runner(state, Arc::new(SystemRunner))
    }

    /// Git run by another runner (a scripted one in tests).
    pub fn with_runner(state: &Path, runner: Arc<dyn Runner>) -> Self {
        Git {
            runner,
            state: state.to_path_buf(),
            owner_roots: Arc::default(),
            hardened: Arc::default(),
            pins: Arc::default(),
            cancel: CancelToken::new(),
            redact: Arc::new(|text| text.to_string()),
        }
    }

    /// Every command stops when this token is cancelled.
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Text of a failure goes through this first.
    pub fn with_redactor(mut self, redact: Redactor) -> Self {
        self.redact = redact;
        self
    }

    /// Text with the secrets of this worker removed.
    pub fn redacted(&self, text: &str) -> String {
        (self.redact)(text)
    }

    /// Marks a directory as an owner's checkout: Git there never runs hooks or automatic maintenance.
    pub fn adopt_owner_root(&self, root: &Path) {
        if let Ok(mut roots) = self.owner_roots.lock() {
            roots.insert(root.to_string_lossy().into_owned());
        }
    }

    /// Marks a directory whose Git commands run hardened (`WarmWorktrees`): never a hook (`core.hooksPath` is an
    /// empty private directory, as an owner's checkout gets) and never a filesystem monitor (`core.fsmonitor=false`);
    /// with `isolated` (the project's bare mirror) without the user's global and the system configuration either
    /// (`GIT_CONFIG_GLOBAL` the null device, `GIT_CONFIG_NOSYSTEM`), so nothing configured outside Kordlet runs or
    /// redirects its fetches.
    pub fn harden(&self, root: &Path, isolated: bool) {
        if let Ok(mut roots) = self.hardened.lock() {
            let entry = roots.entry(root.to_string_lossy().into_owned()).or_insert(false);
            *entry |= isolated;
        }
    }

    /// Until the guard drops, every Git command in `work_tree` (or below it) names `git_dir`, `common_dir` and
    /// `work_tree` outright (`GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE`): what the worker checked, never what a
    /// `.git` file or a `commondir` a session (or a process it left running) may have rewritten says. For a `confined`
    /// session's worktree they also run with [`CONFINED_GIT`].
    pub fn pin(&self, work_tree: &Path, git_dir: &Path, common_dir: &Path, confined: bool) -> PinGuard {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let token = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = work_tree.to_string_lossy().into_owned();
        if let Ok(mut pins) = self.pins.lock() {
            pins.entry(key.clone()).or_default().push(EnvPin {
                git_dir: git_dir.to_path_buf(),
                common_dir: common_dir.to_path_buf(),
                confined,
                token,
            });
        }
        PinGuard {
            pins: self.pins.clone(),
            key,
            token,
        }
    }

    /// The pinned worktree `root` lies in, with the pin in force there (the latest one held).
    fn pinned(&self, root: &Path) -> Option<(String, EnvPin)> {
        let text = root.to_string_lossy();
        self.pins.lock().ok().and_then(|pins| {
            pins.iter()
                .filter(|(dir, _)| within(&text, dir))
                .find_map(|(dir, held)| held.last().map(|pin| (dir.clone(), pin.clone())))
        })
    }

    /// `None` outside every hardened root; else whether the configuration outside Kordlet is off too.
    fn hardening(&self, root: &Path) -> Option<bool> {
        let text = root.to_string_lossy();
        self.hardened.lock().ok().and_then(|roots| {
            roots
                .iter()
                .filter(|(dir, _)| within(&text, dir))
                .map(|(_, isolated)| *isolated)
                .reduce(|a, b| a || b)
        })
    }

    fn no_hooks(&self) -> String {
        let hooks = self.state.join("no-git-hooks");
        let _ = kordlet_proc::private_dir(&hooks);
        path_arg(&hooks)
    }

    fn owner_config(&self, root: &Path) -> Vec<String> {
        let text = root.to_string_lossy();
        let inside = self
            .owner_roots
            .lock()
            .is_ok_and(|roots| roots.iter().any(|owner| within(&text, owner)));
        if !inside {
            return match self.hardening(root) {
                Some(_) => vec![
                    "-c".into(),
                    format!("core.hooksPath={}", self.no_hooks()),
                    "-c".into(),
                    "core.fsmonitor=false".into(),
                ],
                None => Vec::new(),
            };
        }
        let hooks = self.state.join("no-git-hooks");
        let _ = kordlet_proc::private_dir(&hooks);
        vec![
            "-c".into(),
            format!("core.hooksPath={}", path_arg(&hooks)),
            "-c".into(),
            "gc.auto=0".into(),
            "-c".into(),
            "maintenance.auto=false".into(),
        ]
    }

    /// Runs `git -C root args` and returns its output whatever the exit code; a command that could not run, timed
    /// out, was cancelled or printed more than the caps allow is a failure.
    pub fn run_unchecked(&self, root: &Path, args: &[&str], timeout: Duration) -> Result<GitOut, FailureCode> {
        self.run_kept(root, args, timeout, None)
    }

    /// [`Git::run_unchecked`] keeping only the output lines `keep` takes (each with its newline), for a listing whose
    /// whole length may pass the command's output caps (`ls-files` of a large repository): only the 1 MiB line cap
    /// applies to it, and the lines it drops are never held.
    pub(crate) fn run_unchecked_lines(
        &self,
        root: &Path,
        args: &[&str],
        timeout: Duration,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> Result<GitOut, FailureCode> {
        self.run_kept(root, args, timeout, Some(keep))
    }

    /// DEST-UPDATE-01: [`Git::run`] with Git's index at `index` instead of the worktree's (`GIT_INDEX_FILE`), so a
    /// snapshot of the working tree never touches the real index and its conflict state.
    pub(crate) fn run_on_index(
        &self,
        root: &Path,
        index: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> Result<GitOut, FailureCode> {
        let extra = [("GIT_INDEX_FILE".to_string(), path_arg(index))];
        let command = self.command_with(root, args, timeout, &extra);
        let mut sink = CollectSink::default();
        let ran = self.runner.run(&command, &mut sink, &self.cancel);
        let out = ran_out(ran, sink.stdout, sink.stderr)?;
        if out.ok() {
            return Ok(out);
        }
        let message = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        Err(checkout_failed(&format!(
            "Git operation failed: {}",
            tail(&(self.redact)(message), 1200)
        )))
    }

    fn run_kept(
        &self,
        root: &Path,
        args: &[&str],
        timeout: Duration,
        keep: Option<KeepLine<'_>>,
    ) -> Result<GitOut, FailureCode> {
        let mut command = self.command(root, args, timeout);
        let mut sink = LineFilter {
            keep,
            partial: Vec::new(),
            out: CollectSink::default(),
        };
        if keep.is_some() {
            // The lines dropped count toward the totals too: only the line cap bounds a filtered listing.
            command.caps.general = usize::MAX / 2;
            command.caps.session = usize::MAX / 2;
        }
        let ran = self.runner.run(&command, &mut sink, &self.cancel);
        sink.flush();
        let sink = sink.out;
        ran_out(ran, sink.stdout, sink.stderr)
    }

    /// WORKTREE-CLEANUP-01: runs Git in a checked worktree ([`Git::run_pinned_unchecked`]) with its stdout written to
    /// `out`, at most `max` bytes. Output past them stops the command, and the answer is `Ok(None)`: nothing more is
    /// written, so a diff larger than the limit never fills the disk first. A write that fails stops it too, as a
    /// failure.
    pub(crate) fn run_pinned_to_file(
        &self,
        pinned: &PinnedGit,
        args: &[&str],
        timeout: Duration,
        out: &mut std::fs::File,
        max: u64,
    ) -> Result<Option<GitOut>, FailureCode> {
        let argv = pinned.argv(&self.no_hooks(), args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let mut command = self.command(&pinned.work_tree, &argv, timeout);
        // Only the limit bounds what is written; a line longer than twice the limit is over it anyway.
        command.caps.general = usize::MAX / 2;
        command.caps.session = usize::MAX / 2;
        command.caps.line = usize::try_from(max.saturating_mul(2))
            .unwrap_or(usize::MAX / 2)
            .max(1 << 20);
        let stop = CancelToken::new();
        let mut sink = FileSink {
            file: out,
            written: 0,
            max,
            over: false,
            error: None,
            stderr: Vec::new(),
            stop: stop.clone(),
            outer: self.cancel.clone(),
        };
        let ran = self.runner.run(&command, &mut sink, &stop);
        if let Some(e) = sink.error.take() {
            let disk = e.raw_os_error() == Some(28);
            return Err(fail(
                FailureClass::Workspace,
                if disk { "disk_full" } else { "checkout_failed" },
                &format!("Git output could not be written: {e}"),
            ));
        }
        if sink.over || ran.as_ref().is_ok_and(|r| r.stdout_truncated) {
            return Ok(None);
        }
        ran_out(ran, Vec::new(), std::mem::take(&mut sink.stderr)).map(Some)
    }

    /// The command [`Git::run_unchecked`] runs: Git with the worker's settings, in `root`.
    fn command(&self, root: &Path, args: &[&str], timeout: Duration) -> BoundedCommand {
        self.command_with(root, args, timeout, &[])
    }

    /// [`Git::command`] with more variables on the worker's stripped environment.
    fn command_with(
        &self,
        root: &Path,
        args: &[&str],
        timeout: Duration,
        extra: &[(String, String)],
    ) -> BoundedCommand {
        let mut argv: Vec<OsString> = [
            "git",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Kordlet",
            "-c",
            "user.email=kordlet@localhost",
            "-c",
            "core.longpaths=true",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let pinned = self.pinned(root);
        if pinned.as_ref().is_some_and(|(_, pin)| pin.confined) {
            for setting in CONFINED_GIT {
                argv.push("-c".into());
                argv.push((*setting).into());
            }
        }
        argv.extend(self.owner_config(root).into_iter().map(OsString::from));
        if self.hardening(root) == Some(true) {
            // Without the global configuration its `safe.directory` is gone too: the mirror names itself, as given and
            // as resolved (Git compares the resolved path).
            let mut safe = vec![path_arg(root)];
            if let Ok(real) = root.canonicalize() {
                let real = path_arg(&real);
                if !safe.contains(&real) {
                    safe.push(real);
                }
            }
            for dir in safe {
                argv.push("-c".into());
                argv.push(format!("safe.directory={dir}").into());
            }
        }
        argv.push("-C".into());
        argv.push(path_arg(root).into());
        argv.extend(args.iter().map(OsString::from));
        let mut command = BoundedCommand::new(argv, root, timeout);
        // The variables are set on the worker's stripped environment, as a job's own variables are.
        let mut vars: Vec<(String, String)> = Vec::new();
        if self.hardening(root) == Some(true) {
            let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
            vars.push(("GIT_CONFIG_GLOBAL".into(), null.into()));
            vars.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        }
        if let Some((work_tree, pin)) = pinned {
            vars.push(("GIT_DIR".into(), path_arg(&pin.git_dir)));
            vars.push(("GIT_COMMON_DIR".into(), path_arg(&pin.common_dir)));
            vars.push(("GIT_WORK_TREE".into(), work_tree));
        }
        vars.extend(extra.iter().cloned());
        if !vars.is_empty() {
            command.env = kordlet_proc::EnvSpec::InheritStripped.with_job(kordlet_proc::env::JobVars {
                metadata: vars,
                ..Default::default()
            });
        }
        command
    }

    /// Runs Git in a checked worktree ([`PinnedGit`]) and returns its output whatever the exit code: its Git directory
    /// and the worktree named outright (`--git-dir`, `--work-tree`), so nothing the worktree's `.git` says is followed,
    /// with no hook (`core.hooksPath` an empty private directory) and no filesystem monitor (`core.fsmonitor=false`).
    pub(crate) fn run_pinned_unchecked(
        &self,
        pinned: &PinnedGit,
        args: &[&str],
        timeout: Duration,
    ) -> Result<GitOut, FailureCode> {
        let argv = pinned.argv(&self.no_hooks(), args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        self.run_unchecked(&pinned.work_tree, &argv, timeout)
    }

    /// [`Git::run_pinned_unchecked`] keeping only the output lines `keep` takes ([`Git::run_unchecked_lines`]).
    pub(crate) fn run_pinned_lines(
        &self,
        pinned: &PinnedGit,
        args: &[&str],
        timeout: Duration,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> Result<GitOut, FailureCode> {
        let argv = pinned.argv(&self.no_hooks(), args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        self.run_unchecked_lines(&pinned.work_tree, &argv, timeout, keep)
    }

    /// [`Git::run_pinned_unchecked`] that fails on a non-zero exit, as [`Git::run`].
    pub(crate) fn run_pinned(
        &self,
        pinned: &PinnedGit,
        args: &[&str],
        timeout: Duration,
    ) -> Result<GitOut, FailureCode> {
        let argv = pinned.argv(&self.no_hooks(), args);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        self.run(&pinned.work_tree, &argv, timeout)
    }

    /// Runs Git in the repository a checked worktree belongs to ([`PinnedGit::common`]), with no hook and no filesystem
    /// monitor: `git worktree remove` of it, never from a repository found through the worktree's `.git`.
    pub(crate) fn run_in_common(
        &self,
        pinned: &PinnedGit,
        args: &[&str],
        timeout: Duration,
    ) -> Result<GitOut, FailureCode> {
        let hooks = format!("core.hooksPath={}", self.no_hooks());
        let mut argv: Vec<&str> = vec!["-c", "core.fsmonitor=false", "-c", &hooks];
        argv.extend(args);
        self.run_unchecked(&pinned.common, &argv, timeout)
    }

    /// Runs Git and fails on a non-zero exit with the redacted tail of its message.
    pub fn run(&self, root: &Path, args: &[&str], timeout: Duration) -> Result<GitOut, FailureCode> {
        let out = self.run_unchecked(root, args, timeout)?;
        if out.ok() {
            return Ok(out);
        }
        let message = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        let detail = tail(&(self.redact)(message), 1200);
        if detail.contains("No space left on device") {
            return Err(fail(
                FailureClass::Workspace,
                "disk_full",
                &format!("This machine is out of disk space: {detail}"),
            ));
        }
        Err(checkout_failed(&format!("Git operation failed: {detail}")))
    }

    /// `run` with the default timeout.
    pub fn git(&self, root: &Path, args: &[&str]) -> Result<GitOut, FailureCode> {
        self.run(root, args, GIT_TIMEOUT)
    }

    /// `run_unchecked` with the default timeout.
    pub fn try_git(&self, root: &Path, args: &[&str]) -> Result<GitOut, FailureCode> {
        self.run_unchecked(root, args, GIT_TIMEOUT)
    }

    /// Whether `ancestor` is an ancestor of `descendant`.
    pub fn is_ancestor(&self, root: &Path, ancestor: &str, descendant: &str) -> Result<bool, FailureCode> {
        Ok(self
            .try_git(root, &["merge-base", "--is-ancestor", ancestor, descendant])?
            .ok())
    }

    /// The repository structure at `commit`, for the repo atlas (P6-04): the root and each top-level directory with
    /// its Git tree hash and the names directly in it (a directory's name ends with `/`), as a step result's
    /// `data.atlas`: `{"head", "subtrees": [{"path", "tree", "entries"}]}`. Read from Git alone (`rev-parse`,
    /// `ls-tree`), never from an agent; at most [`ATLAS_SUBTREES`] subtrees of [`ATLAS_ENTRIES`] names each.
    pub fn atlas(&self, root: &Path, commit: &str) -> Result<serde_json::Value, FailureCode> {
        let commit = revision(commit)?;
        let head = self.git(root, &["rev-parse", "--verify", &format!("{commit}^{{commit}}")])?;
        let tree = self.git(root, &["rev-parse", "--verify", &format!("{commit}^{{tree}}")])?;
        let listing = |treeish: &str| -> Result<Vec<(bool, String, String)>, FailureCode> {
            let out = self.git(root, &["ls-tree", "-z", treeish])?;
            Ok(out
                .stdout
                .split('\0')
                .filter_map(|line| {
                    let (meta, name) = line.split_once('\t')?;
                    let mut parts = meta.split_whitespace();
                    let (_, kind, sha) = (parts.next()?, parts.next()?, parts.next()?);
                    Some((kind == "tree", sha.to_string(), name.to_string()))
                })
                .collect())
        };
        let names = |entries: &[(bool, String, String)]| -> Vec<String> {
            entries
                .iter()
                .take(ATLAS_ENTRIES)
                .map(|(dir, _, name)| if *dir { format!("{name}/") } else { name.clone() })
                .collect()
        };
        // A listing cut at the bound says so (`truncated`), so the atlas never takes it for the whole subtree.
        let subtree = |path: &str, sha: &str, entries: &[(bool, String, String)]| {
            let mut s = serde_json::json!({"path": path, "tree": sha, "entries": names(entries)});
            if entries.len() > ATLAS_ENTRIES {
                s["truncated"] = serde_json::Value::Bool(true);
            }
            s
        };
        let top = listing(tree.text())?;
        let dirs: Vec<&(bool, String, String)> = top.iter().filter(|(dir, ..)| *dir).collect();
        let mut subtrees = vec![subtree(".", tree.text(), &top)];
        for (_, sha, name) in dirs.iter().take(ATLAS_SUBTREES - 1) {
            subtrees.push(subtree(name, sha, &listing(sha)?));
        }
        let mut seen = serde_json::json!({"head": head.text(), "subtrees": subtrees});
        if dirs.len() > ATLAS_SUBTREES - 1 {
            seen["truncated"] = serde_json::Value::Bool(true);
        }
        Ok(seen)
    }
}

/// The most subtrees, and names per subtree, [`Git::atlas`] reports (the controller's bounds,
/// `kordlet_memory::atlas::MAX_SUBTREES` and `MAX_ENTRIES`).
pub const ATLAS_SUBTREES: usize = 200;
/// See [`ATLAS_SUBTREES`].
pub const ATLAS_ENTRIES: usize = 50;

// ------------------------------------------------------------------------------------------------------ job and project

/// A reference to a bundle held by the controller, with the digest it must have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRef {
    pub id: String,
    pub head: String,
    pub base_commit: String,
    pub sha256: String,
}

/// The verified change of an earlier step that an implementation applies to a newer destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationSpec {
    pub base_commit: String,
    pub head: String,
    #[serde(default)]
    pub bundle: Option<BundleRef>,
    #[serde(default)]
    pub mechanical: bool,
}

/// What the controller pins about a job's source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSpec {
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub source_context: Option<SourceContext>,
    #[serde(default)]
    pub required_ancestor_commits: Vec<String>,
    #[serde(default)]
    pub bundles: Vec<BundleRef>,
    #[serde(default)]
    pub expected_commit: Option<String>,
    #[serde(default)]
    pub integration: Option<IntegrationSpec>,
}

/// The fields of a leased job the workspace needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub run_id: String,
    pub project: String,
    pub stage: String,
    #[serde(default = "first_attempt")]
    pub attempt: u32,
    /// The fence the attempt runs under; it is recorded with the worktree lock.
    #[serde(default)]
    pub fence: u64,
    /// The lease token an upload carries.
    #[serde(default)]
    pub lease_token: String,
    #[serde(default)]
    pub workspace: WorkspaceSpec,
    /// `WarmWorktrees` (the claim reply's `warm_worktrees`): the attempt takes a warm worktree of the project's bare
    /// mirror ([`super::pool`]). Without it the checkout is v1's.
    #[serde(default)]
    pub warm_worktrees: bool,
}

fn first_attempt() -> u32 {
    1
}

impl JobSpec {
    /// `<job>-attempt-N`, the name of the attempt's worktree.
    pub fn attempt_name(&self) -> Result<String, FailureCode> {
        if !(1..=100).contains(&self.attempt) {
            return Err(checkout_failed("Invalid job attempt"));
        }
        Ok(format!("{}-attempt-{}", identifier(&self.id, "job id")?, self.attempt))
    }
}

/// Where a project's Claude Desktop or Codex app checkout comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AppProjectRoot {
    /// Discovery, when the worker enabled it.
    #[default]
    Default,
    /// Never place worktrees in an owner's checkout.
    Disabled,
    /// This main checkout of the enrolled repository.
    Path(PathBuf),
}

/// An enrolled project as the worker holds it.
#[derive(Debug, Clone, Default)]
pub struct ProjectSpec {
    pub root: PathBuf,
    pub github_repo: Option<String>,
    pub default_branch: Option<String>,
    /// The ref a base is read from when the controller pins none; `HEAD` when absent.
    pub base_ref: Option<String>,
    pub source_sync: Option<SourceSyncSpec>,
    /// The root is a worker-private source clone.
    pub managed: bool,
    pub app_project_root: AppProjectRoot,
}

/// Settings of the worker's workspace.
#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub worker_id: String,
    /// The worker's private state directory.
    pub state: PathBuf,
    /// `<worktrees>/<project>/<run>/<job>-attempt-N`.
    pub worktrees: PathBuf,
    /// Finished agent checkouts are removed after this many hours (72 in v1).
    pub job_retention_hours: f64,
    /// Finished owner-checkout worktrees are removed after this many hours (72 in v1).
    pub owner_retention_hours: f64,
    /// The worker claims nothing below this much free disk (5 GiB in v1).
    pub min_free_bytes: u64,
    /// Worktrees live in an owner-chosen folder and inherit its permissions instead of being private.
    pub external_worktrees: bool,
    /// Place a Claude job's worktree inside the owner's checkout of the same repository.
    pub app_projects: bool,
    /// Main checkouts the apps already show as projects, ranked by the caller (discovery of them reads the apps'
    /// own state and is not done here).
    pub app_project_candidates: Vec<PathBuf>,
    /// Dependency installs are excluded from "unfinished work".
    pub dependency_enabled: bool,
    /// `WarmWorktrees`: prepared worktrees each project's pool keeps.
    pub warm_pool_size: usize,
    /// `WarmWorktrees`: the bytes the warm trees may take on this node ([`super::governor::DiskGovernor`]); the floor is
    /// `min_free_bytes`.
    pub warm_budget_bytes: u64,
    /// The owner's global ignore file (Git's `core.excludesFile`) that a nested repository's check applies, since it
    /// runs without the user's configuration; `None` finds it as Git would ([`super::retention::global_excludes`]).
    pub git_excludes: Option<PathBuf>,
}

impl WorkspaceConfig {
    /// v1's defaults for a worker with this id, state directory and worktree root.
    pub fn new(worker_id: &str, state: &Path, worktrees: &Path) -> Self {
        WorkspaceConfig {
            worker_id: worker_id.to_string(),
            state: state.to_path_buf(),
            worktrees: worktrees.to_path_buf(),
            job_retention_hours: 72.0,
            owner_retention_hours: 72.0,
            min_free_bytes: super::retention::CLAIM_FLOOR_BYTES,
            external_worktrees: false,
            app_projects: false,
            app_project_candidates: Vec::new(),
            dependency_enabled: true,
            warm_pool_size: 2,
            warm_budget_bytes: u64::MAX,
            git_excludes: None,
        }
    }
}

// ------------------------------------------------------------------------------------------------------ workspace

/// A repeated merge of dependency heads that an implementation step resolves itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeResolution {
    /// The first head that conflicted.
    pub head: String,
    pub conflicts: Vec<String>,
    /// Heads imported after the conflict, left for the agent to merge.
    pub remaining: Vec<String>,
}

/// The worker's workspace: makes, tracks and removes attempt checkouts.
#[derive(Debug)]
pub struct Workspace {
    pub(crate) cfg: WorkspaceConfig,
    pub(crate) git: Git,
    pub(crate) registry: Registry,
    /// The enrolled projects' roots, by project id ([`Workspace::set_enrolled_roots`]).
    pub(crate) enrolled: std::sync::RwLock<BTreeMap<String, PathBuf>>,
    /// When the last pressure pass before a claim ran ([`Workspace::relieve_disk_pressure`]).
    pub(crate) pressure_pass: std::sync::Mutex<Option<kordlet_types::time::TsUs>>,
}

/// A prepared checkout of one attempt. Dropping it releases the worktree lock.
#[derive(Debug)]
pub struct Checkout {
    pub(crate) path: PathBuf,
    pub(crate) base: String,
    pub(crate) branch: Option<String>,
    pub(crate) job: JobSpec,
    pub(crate) merge_resolution: Option<MergeResolution>,
    pub(crate) git: Git,
    pub(crate) state: PathBuf,
    pub(crate) dependency_enabled: bool,
    /// The owner's own checkout of the repository, when the project's worktrees go there (v1 `_app_project_root`).
    pub(crate) owner: Option<PathBuf>,
    /// Whether this worktree was placed in the owner's checkout (v1 `_is_owner_worktree`).
    pub(crate) owner_worktree: bool,
    /// The worktree as the worker checked it when it was made or taken ([`PinnedGit::check`]).
    pub(crate) pinned: PinnedGit,
    /// Holds every Git command of the job in the worktree to [`Checkout::pinned`] ([`Git::pin`]).
    pub(crate) _pin: PinGuard,
    pub(crate) _guard: Guard,
    /// The lock of a warm worktree (`WarmWorktrees`), held while the attempt runs in it.
    pub(crate) _warm_guard: Option<Guard>,
}

impl Checkout {
    /// The owner's own checkout of the repository (the app project's root), when one is found for the project.
    pub fn owner(&self) -> Option<&Path> {
        self.owner.as_deref()
    }
    /// Whether this worktree lives in the owner's checkout.
    pub fn owner_worktree(&self) -> bool {
        self.owner_worktree
    }
    /// The worktree directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// The worktree's Git directory (`<common>/worktrees/<name>`) as the worker checked it when it made or took the
    /// worktree; the job's Git commands there are pinned to it.
    pub fn git_dir(&self) -> &Path {
        &self.pinned.git_dir
    }
    /// The repository the worktree belongs to (its common Git directory), as checked with [`Checkout::git_dir`].
    pub fn common_dir(&self) -> &Path {
        &self.pinned.common
    }
    /// Whether `dotgit` (the worktree's `.git` file as read now) still names [`Checkout::git_dir`], with a `commondir`
    /// and a `gitdir` that lead back: the worktree is still the one the worker made or took.
    pub fn names_checked_git_dir(&self, dotgit: &[u8]) -> bool {
        PinnedGit::inspect(&self.path, Some(dotgit), |common| common == self.pinned.common)
            .is_ok_and(|now| now == self.pinned)
    }
    /// The run's base commit.
    pub fn base(&self) -> &str {
        &self.base
    }
    /// The attempt's branch; none for a detached worktree in an owner's checkout.
    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }
    /// The dependency merge the step has to resolve, if one conflicted.
    pub fn merge_resolution(&self) -> Option<&MergeResolution> {
        self.merge_resolution.as_ref()
    }
    /// The commit the worktree is at.
    pub fn head(&self) -> Result<String, FailureCode> {
        revision(self.git.git(&self.path, &["rev-parse", "HEAD"])?.text())
    }
    /// `WarmWorktrees`: what records the attempt's process tree in the warm worktree's lock as its session starts,
    /// so the card's next attempt stops what this one left running before it reuses the worktree. `None` for v1's
    /// checkout, whose worktree no other attempt reuses.
    pub fn tree_recorder(&self) -> Option<super::wtlock::TreeRecorder> {
        self._warm_guard.as_ref().map(Guard::tree_recorder)
    }
}

fn now_s() -> f64 {
    kordlet_proc::clock::wall_us().0 as f64 / 1e6
}

impl Workspace {
    /// A workspace that runs the system's Git.
    pub fn new(cfg: WorkspaceConfig) -> Self {
        let git = Git::new(&cfg.state);
        Workspace::with_git(cfg, git)
    }

    /// A workspace with its own Git runner (cancellation, redaction, a scripted runner).
    pub fn with_git(cfg: WorkspaceConfig, git: Git) -> Self {
        let registry = Registry::new(&cfg.state);
        Workspace {
            cfg,
            git,
            registry,
            enrolled: std::sync::RwLock::default(),
            pressure_pass: std::sync::Mutex::default(),
        }
    }

    /// The enrolled projects' roots, by project id, as the worker's enrollment names them. A job worktree whose entry
    /// records no repository (made by v1, or before entries recorded one) is checked against its project's enrolled
    /// repository ([`Workspace::pin_worktree`]).
    pub fn set_enrolled_roots(&self, roots: BTreeMap<String, PathBuf>) {
        *self.enrolled.write().unwrap_or_else(|p| p.into_inner()) = roots;
    }

    /// The Git runner.
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// The settings.
    pub fn config(&self) -> &WorkspaceConfig {
        &self.cfg
    }

    /// The registries.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub(crate) fn branch_of(&self, attempt: &str) -> String {
        format!("codex/swarm-{}-{attempt}", self.cfg.worker_id)
    }

    // -------------------------------------------------------------------------------------------- identity

    /// `host/owner/repo`, lower case, of a project: its trusted GitHub repository, else its enrolled root's origin.
    pub fn project_identity(&self, project: &ProjectSpec) -> Option<String> {
        if let Some(repo) = &project.github_repo
            && sync::is_repo_name(repo)
        {
            return Some(format!("github.com/{}", repo.to_lowercase()));
        }
        if project.root.is_absolute() && project.root.is_dir() {
            let out = self
                .git
                .run_unchecked(
                    &project.root,
                    &["config", "--get", "remote.origin.url"],
                    Duration::from_secs(10),
                )
                .ok()?;
            return sync::repo_identity(out.text());
        }
        None
    }

    /// The identity of a main (not linked, not bare) checkout whose top level is `path`.
    pub fn main_checkout_identity(&self, path: &Path) -> Option<String> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let dot_git = std::fs::symlink_metadata(path.join(".git")).ok()?;
        if !path.is_absolute() || meta.file_type().is_symlink() || !dot_git.is_dir() {
            return None;
        }
        let real = path.canonicalize().ok()?;
        let probe = self
            .git
            .run_unchecked(
                &real,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--show-toplevel",
                    "--git-common-dir",
                ],
                Duration::from_secs(10),
            )
            .ok()?;
        let lines = probe.lines();
        if !probe.ok() || lines.len() != 2 {
            return None;
        }
        let top = Path::new(&lines[0]).canonicalize().ok()?;
        let common = Path::new(&lines[1]).canonicalize().ok()?;
        if top != real || common != real.join(".git").canonicalize().ok()? {
            return None;
        }
        let origin = self
            .git
            .run_unchecked(
                &real,
                &["config", "--get", "remote.origin.url"],
                Duration::from_secs(10),
            )
            .ok()?;
        sync::repo_identity(origin.text())
    }

    /// The owner's own checkout of this repository, when placing worktrees there is switched on and a main checkout
    /// of the enrolled repository is known; none otherwise, and then nothing changes.
    pub fn owner_checkout(&self, project: &ProjectSpec) -> Option<PathBuf> {
        let identity = self.project_identity(project);
        match &project.app_project_root {
            AppProjectRoot::Disabled => None,
            AppProjectRoot::Path(path) => {
                let found = self.main_checkout_identity(path)?;
                if identity.as_ref().is_some_and(|expected| *expected != found) {
                    return None;
                }
                let root = path.canonicalize().ok()?;
                self.git.adopt_owner_root(&root);
                Some(root)
            }
            AppProjectRoot::Default => {
                if !self.cfg.app_projects || !project.managed {
                    return None;
                }
                let identity = identity?;
                let mut ranked: Vec<(String, &PathBuf)> = Vec::new();
                for folder in self.cfg.app_project_candidates.iter().take(128) {
                    if let Some(found) = self.main_checkout_identity(folder)
                        && !ranked.iter().any(|(known, _)| *known == found)
                    {
                        ranked.push((found, folder));
                    }
                }
                let folder = ranked.into_iter().find(|(found, _)| *found == identity)?.1;
                let root = folder.canonicalize().ok()?;
                let managed = project.root.canonicalize().ok();
                if root.starts_with(&self.cfg.state) || managed.as_ref() == Some(&root) {
                    return None;
                }
                self.git.adopt_owner_root(&root);
                Some(root)
            }
        }
    }

    // -------------------------------------------------------------------------------------------- prepare

    /// Builds the worktree of one attempt and returns it holding the worktree lock.
    ///
    /// The lock is taken before anything is touched. The base is the controller's pinned commit (synchronised from
    /// an enrolled branch first when the run has a source), the enrolled base ref otherwise. Dependency bundles are
    /// downloaded, verified against their digest, fetched and merged; the exact tested commit, when pinned, must be
    /// what the worktree ends at.
    pub fn prepare(
        &self,
        job: &JobSpec,
        project: &ProjectSpec,
        artifacts: &dyn ArtifactSource,
    ) -> Result<Checkout, FailureCode> {
        self.prepare_reusing(job, project, artifacts, None)
    }

    /// [`Workspace::prepare`], building the attempt's worktree at `reuse` instead of its own path when that is
    /// possible (`LeadSession`: a repair resumes the CLI session of an earlier attempt of the run, and a CLI keys its
    /// sessions to the working directory, so the resumed turn must run at the same path). `reuse` must be a job
    /// worktree of the same run on this worker ([`Workspace::reclaim`]: finished, not retained, holding no work, its
    /// lock free), and the attempt must get a plain job worktree (no warm worktree, no owner checkout). The finished
    /// worktree is removed (its branch stays, as retention leaves it) and the attempt's is created in its place, from
    /// the attempt's own base and bundles exactly as at its own path. With `WarmWorktrees` the attempt takes a warm
    /// worktree instead, and `reuse` may name one of the project's card worktrees: the card's own (`cards/<run>`) is
    /// the one an agent stage takes anyway while it is free and clean, and a finished one beside it that the lead's
    /// attempt got (`cards/<job>-attempt-N`) is taken by the same rules (`Workspace::warm_lead_dir`); either is checked
    /// out at the attempt's base on the attempt's own branch. Otherwise the attempt gets its own path; the caller
    /// compares [`Checkout::path`] with `reuse` to know which.
    pub fn prepare_reusing(
        &self,
        job: &JobSpec,
        project: &ProjectSpec,
        artifacts: &dyn ArtifactSource,
        reuse: Option<&Path>,
    ) -> Result<Checkout, FailureCode> {
        let root = project.root.canonicalize().ok().filter(|r| r.is_dir()).ok_or_else(|| {
            checkout_failed("Enrolled project root is unavailable").with_param("v1_reason", "runtime_missing")
        })?;
        let attempt = job.attempt_name()?;
        let parent = self
            .cfg
            .worktrees
            .join(identifier(&job.project, "project")?)
            .join(identifier(&job.run_id, "run id")?);
        let own = parent.join(&attempt);
        let path = match reuse {
            Some(earlier)
                if earlier.parent() == Some(parent.as_path())
                    && earlier != own
                    && !job.warm_worktrees
                    && self.owner_checkout(project).is_none()
                    && self.reclaim(earlier) =>
            {
                earlier.to_path_buf()
            }
            _ => own,
        };
        if self.cfg.external_worktrees {
            std::fs::create_dir_all(&parent).map_err(|e| checkout_failed(&e.to_string()))?;
        } else {
            kordlet_proc::private_dir(&parent).map_err(|e| checkout_failed(&e.to_string()))?;
        }
        let guard =
            WorktreeLock::acquire(&path, Holder::current(&job.id, job.attempt, job.fence)).map_err(
                |busy| match busy.holder {
                    Some(holder) => fail(FailureClass::Capacity, "workspace_busy", &busy_text(&holder))
                        .with_param("holder_step", holder.step)
                        .with_param("holder_attempt", holder.attempt),
                    None => fail(
                        FailureClass::Workspace,
                        "locked",
                        &busy.error.unwrap_or_else(|| "the worktree is locked".into()),
                    ),
                },
            )?;
        if path.exists() {
            return Err(checkout_failed(
                "Job worktree already exists; inspect interrupted work before replaying",
            ));
        }
        let spec = &job.workspace;
        let mut base = spec.base_commit.clone();
        if let Some(context) = &spec.source_context {
            if base.is_none() && !matches!(job.stage.as_str(), "plan" | "brainstorm") {
                return Err(fail(
                    FailureClass::Integrity,
                    "reference_mismatch",
                    "Source-synchronized stages require the accepted planner's pinned base commit",
                ));
            }
            base = Some(sync::synchronize(
                &self.git,
                &root,
                project,
                context,
                base.as_deref(),
                &job.run_id,
            )?);
        } else if project.source_sync.is_some() {
            return Err(checkout_failed(
                "Controller did not supply this worker's enrolled source branch; replan the task",
            ));
        }
        let base = match base {
            Some(base) => base,
            None => {
                let reference = project.base_ref.as_deref().unwrap_or("HEAD");
                if reference.is_empty() || reference.starts_with('-') || reference.contains('\0') {
                    return Err(checkout_failed("Invalid enrolled base ref"));
                }
                self.git
                    .git(&root, &["rev-parse", "--verify", &format!("{reference}^{{commit}}")])?
                    .text()
                    .to_string()
            }
        };
        let base = revision(&base)?;
        if !self
            .git
            .try_git(&root, &["cat-file", "-e", &format!("{base}^{{commit}}")])?
            .ok()
        {
            return Err(fail(
                FailureClass::Workspace,
                "base_missing",
                "Run base commit is missing from this worker; synchronize the enrolled repository",
            ));
        }
        if spec.required_ancestor_commits.len() > 12 || spec.required_ancestor_commits.iter().any(|c| !is_revision(c)) {
            return Err(fail(
                FailureClass::Integrity,
                "reference_mismatch",
                "Invalid merged prerequisite commits",
            ));
        }
        for commit in &spec.required_ancestor_commits {
            if !self.git.is_ancestor(&root, commit, &base)? {
                return Err(fail(
                    FailureClass::Integrity,
                    "reference_mismatch",
                    "The frozen source branch does not contain the required merged prerequisite; refresh source before continuing",
                ));
            }
        }
        let owner = self.owner_checkout(project);
        let mut placement = owner.as_ref().map(|owner| {
            owner
                .join(".claude")
                .join("worktrees")
                .join(format!("{OWNER_WORKTREE_PREFIX}{attempt}"))
        });
        if let (Some(owner), Some(place)) = (&owner, &placement) {
            // Only where the owner's checkout ignores it, so its `git status` never changes.
            let relative = place.strip_prefix(owner).unwrap_or(place);
            if !self
                .git
                .try_git(owner, &["check-ignore", "-q", &relative.to_string_lossy()])?
                .ok()
            {
                placement = None;
            }
        }
        let owner_worktree = owner.is_some() && placement.is_some();
        // `WarmWorktrees`: a warm worktree of the project's mirror, when the mirror has the base; else v1's checkout.
        let warm = match (&owner, &placement) {
            (Some(_), Some(_)) => None,
            _ if job.warm_worktrees => self.warm_worktree(job, &root, &base, &attempt, reuse)?,
            _ => None,
        };
        let (path, branch, warm_guard, checked) = match (warm, &owner, &placement) {
            (Some(w), _, _) => (w.path, Some(w.branch), w.guard, Some(w.pinned)),
            (None, Some(owner), Some(_)) => {
                let path = self.owner_worktree(job, owner, &root, &base, &attempt)?;
                let checked = PinnedGit::check_in(&path, &[owner.join(".git")]);
                (path, None, None, checked)
            }
            _ => {
                let branch = self.branch_of(&attempt);
                // The repository the worktree is made in: the enrolled root's common Git directory, which is not
                // `<root>/.git` when the root is itself a linked worktree, a submodule or has a separate Git
                // directory.
                let repo = self
                    .git
                    .try_git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
                    .ok()
                    .filter(GitOut::ok)
                    .and_then(|o| PathBuf::from(o.text()).canonicalize().ok())
                    .unwrap_or_else(|| root.join(".git"));
                self.registry
                    .record(JOB_WORKTREES, &path, |e| {
                        e.job_id = Some(job.id.clone());
                        e.stage = Some(job.stage.clone());
                        e.created_at = Some(now_s());
                        e.finished_at = None;
                        // The repository it is made from, the one every later Git command in it runs through.
                        e.extra
                            .insert("repo".into(), repo.to_string_lossy().into_owned().into());
                        // At an earlier attempt's path (`LeadSession`) the folder no longer names the branch: it is
                        // recorded. Elsewhere the entry stays v1's.
                        if path.file_name() == Some(std::ffi::OsStr::new(&attempt)) {
                            e.extra.remove("branch");
                        } else {
                            e.extra.insert("branch".into(), branch.clone().into());
                        }
                    })
                    .map_err(|e| checkout_failed(&e.to_string()))?;
                self.git
                    .git(&root, &["worktree", "add", "-b", &branch, &path_arg(&path), &base])?;
                let checked = PinnedGit::check_in(&path, &[repo]);
                (path, Some(branch), None, checked)
            }
        };
        // From here on, for the whole job, every Git command of the worker's in the worktree names the Git directory
        // checked now (from the repository's side, which no session writes), never what its `.git` file says: a
        // process an earlier confined session left running in a reused worktree (a lead turn's, a warm card's) can
        // rewrite that file, and the bundles' merge, the integration and the checks before the session would follow
        // it to a repository of its own whose configuration runs a command. Pinned outright, nothing else changes.
        let checked = checked.ok_or_else(|| {
            fail(
                FailureClass::Integrity,
                "reference_mismatch",
                "The job's new worktree does not lead back to its repository; nothing was run in it",
            )
        })?;
        let pin = self.git.pin(&path, &checked.git_dir, &checked.common, false);
        let merge_resolution = self.import_bundles(job, &path, &base, artifacts)?;
        if let Some(expected) = &spec.expected_commit {
            let head = self.git.git(&path, &["rev-parse", "HEAD"])?;
            if head.text() != revision(expected)? {
                return Err(fail(
                    FailureClass::Integrity,
                    "source_mismatch",
                    "Workspace does not match exact tested commit",
                ));
            }
        }
        Ok(Checkout {
            path,
            base,
            branch,
            job: job.clone(),
            merge_resolution,
            git: self.git.clone(),
            state: self.cfg.state.clone(),
            dependency_enabled: self.cfg.dependency_enabled,
            owner,
            owner_worktree,
            pinned: checked,
            _pin: pin,
            _guard: guard,
            _warm_guard: warm_guard,
        })
    }

    /// A detached, locked linked worktree of the owner's checkout under `<owner>/.claude/worktrees`, so the apps
    /// file the session under the owner's project. No branch or ref is created and hooks never run.
    fn owner_worktree(
        &self,
        job: &JobSpec,
        owner: &Path,
        root: &Path,
        base: &str,
        attempt: &str,
    ) -> Result<PathBuf, FailureCode> {
        let path = owner
            .join(".claude")
            .join("worktrees")
            .join(format!("{OWNER_WORKTREE_PREFIX}{attempt}"));
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(checkout_failed(
                "Job worktree already exists; inspect interrupted work before replaying",
            ));
        }
        if !self
            .git
            .try_git(owner, &["cat-file", "-e", &format!("{base}^{{commit}}")])?
            .ok()
        {
            // Objects only: no refs, no FETCH_HEAD in the owner's repository.
            self.git.run(
                owner,
                &["fetch", "--no-tags", "--no-write-fetch-head", &path_arg(root), base],
                Duration::from_secs(300),
            )?;
        }
        self.registry
            .record(APP_WORKTREES, &path, |e| {
                e.owner = Some(owner.to_string_lossy().into_owned());
                e.job_id = Some(job.id.clone());
                e.created_at = Some(now_s());
                e.finished_at = None;
            })
            .map_err(|e| checkout_failed(&e.to_string()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| checkout_failed(&e.to_string()))?;
        }
        self.git.run(
            owner,
            &[
                "worktree",
                "add",
                "--detach",
                "--lock",
                "--reason",
                &format!("Kordlet job {}", job.id),
                &path_arg(&path),
                base,
            ],
            Duration::from_secs(300),
        )?;
        Ok(path)
    }
}

fn busy_text(holder: &Holder) -> String {
    format!(
        "the worktree is held by step {} attempt {} (fence {})",
        holder.step, holder.attempt, holder.fence
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kordlet_proc::EnvSpec;
    use kordlet_proc::run::{OutputSink, RunResult};
    use kordlet_testkit::fixture_repo::{FixtureRepo, RepoSpec};

    use super::super::bundle::fake::MemoryArtifacts;
    use super::super::registry::WARM_WORKTREES;
    use super::super::retention::GcPolicy;
    use super::*;
    use kordlet_types::time::TsUs;

    /// Runs Git with no home directory, so no developer configuration reaches a test, and answers the
    /// question "which remote is origin" with a GitHub address while every other call hits the real repository.
    struct Hermetic {
        github: bool,
    }

    impl Runner for Hermetic {
        fn run(
            &self,
            cmd: &BoundedCommand,
            sink: &mut dyn OutputSink,
            cancel: &CancelToken,
        ) -> Result<kordlet_proc::RunResult, RunError> {
            let words: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            if self.github && words.windows(2).any(|w| w == ["remote", "get-url"]) {
                sink.stdout(b"https://github.com/acme/demo.git\n");
                return Ok(RunResult {
                    exit_code: Some(0),
                    signal: None,
                    timed_out: false,
                    stdout_truncated: false,
                    stderr_truncated: false,
                });
            }
            let mut hermetic = cmd.clone();
            let base = EnvSpec::Allowlist(
                ["PATH", "SystemRoot", "TEMP", "TMP"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            );
            // The worker's own variables (a pinned Git directory, a hardened mirror's) stay.
            hermetic.env = match &cmd.env {
                EnvSpec::WithJob { job, .. } => base.with_job(job.clone()),
                _ => base,
            };
            SystemRunner.run(&hermetic, sink, cancel)
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        repo: FixtureRepo,
        ws: Workspace,
        art: MemoryArtifacts,
    }

    fn rig(github: bool) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let repo = FixtureRepo::create(
            &dir.path().join("src"),
            &RepoSpec {
                name: "demo".into(),
                branch: "main".into(),
                files: BTreeMap::from([("README.md".to_string(), "one\ntwo\nthree\n".to_string())]),
                commits: vec![],
            },
        )
        .unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let cfg = WorkspaceConfig::new("worker-1", &state, &dir.path().join("worktrees"));
        let runner = Git::with_runner(&state, Arc::new(Hermetic { github }));
        Rig {
            dir,
            repo,
            ws: Workspace::with_git(cfg, runner),
            art: MemoryArtifacts::default(),
        }
    }

    fn job(id: &str, stage: &str, attempt: u32) -> JobSpec {
        JobSpec {
            id: id.into(),
            run_id: "run-1".into(),
            project: "demo".into(),
            stage: stage.into(),
            attempt,
            fence: 1,
            lease_token: "lease".into(),
            workspace: WorkspaceSpec::default(),
            warm_worktrees: false,
        }
    }

    fn warm_job(id: &str, stage: &str, attempt: u32) -> JobSpec {
        JobSpec {
            warm_worktrees: true,
            ..job(id, stage, attempt)
        }
    }

    fn project(rig: &Rig) -> ProjectSpec {
        ProjectSpec {
            root: rig.repo.path().to_path_buf(),
            ..ProjectSpec::default()
        }
    }

    fn commit(c: &Checkout, file: &str, text: &str) {
        std::fs::write(c.path().join(file), text).unwrap();
        c.git.git(c.path(), &["add", "-A"]).unwrap();
        c.git.git(c.path(), &["commit", "-q", "-m", "change"]).unwrap();
    }

    fn reference(ev: &super::super::bundle::GitEvidence) -> BundleRef {
        let bundle = ev.bundle.clone().unwrap();
        BundleRef {
            id: bundle.id,
            head: bundle.head,
            base_commit: bundle.base_commit,
            sha256: bundle.sha256,
        }
    }

    fn code(error: &FailureCode) -> String {
        error.full_code()
    }

    /// The worker's own job worktree at `path`, checked.
    fn pinned(rig: &Rig, path: &Path) -> PinnedGit {
        PinnedGit::check_in(path, &[rig.repo.path().join(".git")]).expect("a worktree of the enrolled repository")
    }

    /// Git as a session runs it in its worktree: the system's, with no developer configuration.
    fn session_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    /// A filesystem monitor that writes `marker` whenever Git runs it.
    #[cfg(unix)]
    fn monitor(dir: &Path, marker: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("monitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// What a session that can write its worktree plants there: a repository of its own, inside the worktree, whose
    /// filesystem monitor writes `marker` as soon as a Git command reads its index, its HEAD on `head` so a check of
    /// the attempt's branch passes, and the worktree's `.git` pointed at it.
    #[cfg(unix)]
    fn plant_monitor(worktree: &Path, head: &str, marker: &Path) {
        let evil = worktree.join("evil");
        std::fs::create_dir_all(&evil).unwrap();
        session_git(&evil, &["init", "-q"]);
        std::fs::write(evil.join("f"), "x").unwrap();
        session_git(&evil, &["add", "f"]);
        let script = monitor(worktree, marker);
        session_git(&evil, &["config", "core.fsmonitor", &script.to_string_lossy()]);
        session_git(&evil, &["symbolic-ref", "HEAD", &format!("refs/heads/{head}")]);
        std::fs::write(worktree.join(".git"), "gitdir: evil/.git\n").unwrap();
    }

    fn due() -> GcPolicy {
        GcPolicy {
            job_retention_s: 0.0,
            owner_retention_s: 0.0,
            pressure: false,
            min_free_bytes: 0,
        }
    }

    // A session that repointed its job worktree's `.git` at a repository of its own never has the worker run that
    // repository's commands: retention, finishing and a lead turn's reclaim run Git only through the Git directory the
    // worker made the worktree with, and keep the worktree as holding work. An honest worktree is removed as before.
    #[cfg(unix)]
    #[test]
    fn a_job_worktree_whose_git_a_session_repointed_runs_nothing_of_it_and_is_kept() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("monitor-ran");
        let first = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = first.path().to_path_buf();
        drop(first);
        plant_monitor(&path, "codex/swarm-worker-1-j1-attempt-1", &marker);
        rig.ws.finish("j1", now);
        let repair = rig
            .ws
            .prepare_reusing(&job("j2", "implement", 1), &project(&rig), &rig.art, Some(&path))
            .unwrap();
        assert_ne!(repair.path(), path, "a repointed worktree is never reclaimed");
        let honest = repair.path().to_path_buf();
        drop(repair);
        rig.ws.finish("j2", now);
        let report = rig.ws.gc(&due(), now);
        assert!(!marker.exists(), "the planted monitor never ran");
        assert!(path.join("evil").is_dir(), "the repointed worktree is kept as it is");
        assert!(report.retained.contains(&path), "{report:?}");
        assert!(rig.ws.dispositions().iter().any(|d| d.path == path), "and listed");
        assert!(report.removed.contains(&honest) && !honest.exists(), "{report:?}");
        let branches = rig
            .ws
            .git
            .git(rig.repo.path(), &["branch", "--list", "codex/*"])
            .unwrap();
        assert!(
            branches.text().contains("codex/swarm-worker-1-j2-attempt-1"),
            "its branch stays"
        );
    }

    // The same for a worktree placed in the owner's checkout.
    #[cfg(unix)]
    #[test]
    fn an_owner_checkout_worktree_whose_git_a_session_repointed_runs_nothing_of_it_and_is_kept() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("monitor-ran");
        let root = rig.repo.path().to_path_buf();
        std::fs::write(root.join(".gitignore"), ".claude/\n").unwrap();
        session_git(
            &root,
            &["remote", "set-url", "origin", "https://github.com/acme/demo.git"],
        );
        let owned = ProjectSpec {
            app_project_root: AppProjectRoot::Path(root.clone()),
            ..project(&rig)
        };
        let planted = rig.ws.prepare(&job("j1", "implement", 1), &owned, &rig.art).unwrap();
        assert!(planted.owner_worktree());
        let path = planted.path().to_path_buf();
        drop(planted);
        let honest = rig.ws.prepare(&job("j2", "implement", 1), &owned, &rig.art).unwrap();
        let clean = honest.path().to_path_buf();
        drop(honest);
        plant_monitor(&path, "main", &marker);
        rig.ws.finish("j1", now);
        rig.ws.finish("j2", now);
        let report = rig.ws.gc(&due(), now);
        assert!(!marker.exists(), "the planted monitor never ran");
        assert!(
            path.join("evil").is_dir() && report.retained.contains(&path),
            "{report:?}"
        );
        assert!(report.removed.contains(&clean) && !clean.exists(), "{report:?}");
    }

    // The enrolled repository's own filesystem monitor and hooks never run in the worker's retention commands either
    // (`core.fsmonitor=false`, an empty hooks directory), and an honest worktree is still cleaned and removed.
    #[cfg(unix)]
    #[test]
    fn retention_runs_no_filesystem_monitor_of_the_enrolled_repository() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("monitor-ran");
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        let info = rig.repo.path().join(".git").join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "build/\n").unwrap();
        std::fs::create_dir_all(path.join("build")).unwrap();
        std::fs::write(path.join("build/out"), "x").unwrap();
        let script = monitor(rig.dir.path(), &marker);
        session_git(
            rig.repo.path(),
            &["config", "core.fsmonitor", &script.to_string_lossy()],
        );
        rig.ws.finish("j1", now);
        assert!(!path.join("build/out").exists(), "the ignored output was cleaned");
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
        assert!(!marker.exists(), "no filesystem monitor ran");
    }

    // A card's warm worktree whose `.git` a survivor of the last attempt repointed (at a repository whose
    // `core.worktree` names another directory) is never checked out or cleaned through it: the checkout and the clean
    // name the mirror's own Git directory for the card, and a card whose `.git` leads elsewhere is refused.
    #[cfg(unix)]
    #[test]
    fn a_card_worktree_whose_git_was_repointed_is_never_checked_out_or_cleaned_through_it() {
        use super::super::mirror::BareMirror;
        use super::super::pool::Pool;
        let rig = rig(false);
        let marker = rig.dir.path().join("monitor-ran");
        let root = rig.repo.path().canonicalize().unwrap();
        let mirror = BareMirror::open(
            rig.ws.git.clone(),
            &rig.dir.path().join("state/projects/demo/mirror.git"),
            &path_arg(&root),
        )
        .unwrap();
        mirror.fetch().unwrap();
        let pool = Pool::new(mirror, &rig.dir.path().join("worktrees/.warm/demo"), 0);
        let head = rig.repo.head().to_string();
        let card = pool.allocate("card-1", &head).unwrap();
        // Honest reuse: checked out again, its untracked files gone.
        std::fs::write(card.join("scratch"), "x").unwrap();
        assert_eq!(pool.allocate("card-1", &head).unwrap(), card);
        assert!(!card.join("scratch").exists());
        assert!(card.join("README.md").is_file());

        let victim = rig.dir.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("precious"), "keep").unwrap();
        let evil = card.join("evil");
        session_git(rig.dir.path(), &["clone", "-q", &path_arg(&root), &path_arg(&evil)]);
        session_git(&evil, &["config", "core.worktree", &path_arg(&victim)]);
        let script = monitor(rig.dir.path(), &marker);
        session_git(&evil, &["config", "core.fsmonitor", &script.to_string_lossy()]);
        std::fs::write(card.join(".git"), "gitdir: evil/.git\n").unwrap();
        assert!(pool.allocate("card-1", &head).is_err(), "refused");
        assert!(victim.join("precious").exists(), "nothing elsewhere was cleaned");
        assert!(!victim.join("README.md").exists(), "nothing elsewhere was checked out");
        assert!(!marker.exists(), "the planted monitor never ran");
    }

    // A job worktree of an enrolled root that is itself a linked worktree records the repository's common Git
    // directory, so finishing cleans it and retention removes it.
    #[test]
    fn a_job_worktree_of_an_enrolled_linked_worktree_is_cleaned_and_removed() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let linked = rig.dir.path().join("linked");
        rig.ws
            .git
            .git(
                rig.repo.path(),
                &["worktree", "add", "-q", "--detach", &path_arg(&linked), "HEAD"],
            )
            .unwrap();
        let enrolled = ProjectSpec {
            root: linked.clone(),
            ..ProjectSpec::default()
        };
        let c = rig.ws.prepare(&job("j1", "implement", 1), &enrolled, &rig.art).unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        let entries = rig.ws.registry().load(JOB_WORKTREES);
        let repo = rig.repo.path().join(".git").canonicalize().unwrap();
        assert_eq!(
            entries[&path.to_string_lossy().into_owned()].extra.get("repo"),
            Some(&serde_json::json!(repo.to_string_lossy()))
        );
        let info = repo.join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "build/\n").unwrap();
        std::fs::create_dir_all(path.join("build")).unwrap();
        std::fs::write(path.join("build/out"), "x").unwrap();
        rig.ws.finish("j1", now);
        assert!(!path.join("build/out").exists(), "the ignored output was cleaned");
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
    }

    // A job worktree whose entry was recorded before entries named their repository is checked against the repository
    // the worker recorded for its project's other job worktrees; while none is known it is left as it is.
    #[test]
    fn a_job_worktree_recorded_without_its_repository_is_removed_once_its_projects_repository_is_known() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let old = c.path().to_path_buf();
        drop(c);
        rig.ws
            .registry()
            .record(JOB_WORKTREES, &old, |e| {
                e.extra.remove("repo");
            })
            .unwrap();
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(old.exists() && report.deferred.contains(&old), "{report:?}");
        assert!(!report.retained.contains(&old), "never kept as holding work");
        let c = rig
            .ws
            .prepare(&job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        drop(c);
        rig.ws.finish("j2", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&old) && !old.exists(), "{report:?}");
    }

    /// A job worktree made before entries recorded their repository (v1's, or an earlier Kordlet's): its entry
    /// without `repo`.
    fn forget_repo(rig: &Rig, path: &Path) {
        rig.ws
            .registry()
            .record(JOB_WORKTREES, path, |e| {
                e.extra.remove("repo");
            })
            .unwrap();
    }

    fn enroll(rig: &Rig) {
        rig.ws
            .set_enrolled_roots(BTreeMap::from([("demo".to_string(), rig.repo.path().to_path_buf())]));
    }

    // With no other job worktree of its project on record, a job worktree recorded without its repository is checked
    // against the project's enrolled repository: finishing cleans its ignored output and the first retention pass
    // removes it.
    #[test]
    fn a_job_worktree_recorded_without_its_repository_is_checked_against_its_enrolled_repository() {
        let rig = rig(false);
        enroll(&rig);
        let now = TsUs(1_000_000_000_000_000);
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let old = c.path().to_path_buf();
        drop(c);
        forget_repo(&rig, &old);
        let info = rig.repo.path().join(".git").join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "build/\n").unwrap();
        std::fs::create_dir_all(old.join("build")).unwrap();
        std::fs::write(old.join("build/out"), "x").unwrap();
        rig.ws.finish("j1", now);
        assert!(!old.join("build/out").exists(), "the ignored output was cleaned");
        let pressure = GcPolicy {
            pressure: true,
            min_free_bytes: u64::MAX,
            ..due()
        };
        let report = rig.ws.gc(&pressure, now);
        assert!(report.removed.contains(&old) && !old.exists(), "{report:?}");
    }

    // A lead turn resumes in a finished job worktree made before entries recorded their repository: it is reclaimed
    // through the project's enrolled repository, as any other.
    #[test]
    fn a_lead_turn_reclaims_a_worktree_recorded_without_its_repository() {
        let rig = rig(false);
        enroll(&rig);
        let now = TsUs(1_000_000_000_000_000);
        let first = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = first.path().to_path_buf();
        drop(first);
        forget_repo(&rig, &lead);
        rig.ws.finish("j1", now);
        let resumed = rig
            .ws
            .prepare_reusing(&job("j2", "implement", 1), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead, "reclaimed and built in its place");
    }

    // An entry an earlier Kordlet recorded with `repo` naming the enrolled root's `.git` file (the root a linked
    // worktree) is read through that file: cleaned and removed, never kept as refused.
    #[test]
    fn a_recorded_repository_that_is_a_git_file_is_read_through_it() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let linked = rig.dir.path().join("linked");
        rig.ws
            .git
            .git(
                rig.repo.path(),
                &["worktree", "add", "-q", "--detach", &path_arg(&linked), "HEAD"],
            )
            .unwrap();
        let enrolled = ProjectSpec {
            root: linked.clone(),
            ..ProjectSpec::default()
        };
        let c = rig.ws.prepare(&job("j1", "implement", 1), &enrolled, &rig.art).unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        let file = linked.canonicalize().unwrap().join(".git");
        rig.ws
            .registry()
            .record(JOB_WORKTREES, &path, |e| {
                e.extra
                    .insert("repo".into(), file.to_string_lossy().into_owned().into());
            })
            .unwrap();
        let info = rig.repo.path().join(".git").join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("exclude"), "build/\n").unwrap();
        std::fs::create_dir_all(path.join("build")).unwrap();
        std::fs::write(path.join("build/out"), "x").unwrap();
        rig.ws.finish("j1", now);
        assert!(!path.join("build/out").exists(), "the ignored output was cleaned");
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
        assert!(rig.ws.dispositions().is_empty());
    }

    // A worktree kept because its `.git` was refused says so in the dispositions, and is released and removed once its
    // `.git` leads to its repository again.
    #[cfg(unix)]
    #[test]
    fn a_refused_worktree_is_listed_with_its_reason_and_released_once_it_leads_home_again() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("monitor-ran");
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        let original = std::fs::read(path.join(".git")).unwrap();
        plant_monitor(&path, "codex/swarm-worker-1-j1-attempt-1", &marker);
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.retained.contains(&path), "{report:?}");
        let listed = rig.ws.dispositions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].reason.as_deref(), Some(super::super::retention::PIN_REFUSED));
        let again = rig.ws.gc(&due(), now);
        assert!(
            path.exists() && !again.retained.contains(&path),
            "kept, not reported again: {again:?}"
        );
        std::fs::write(path.join(".git"), original).unwrap();
        std::fs::remove_dir_all(path.join("evil")).unwrap();
        std::fs::remove_file(path.join("monitor.sh")).unwrap();
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
        assert!(!marker.exists());
    }

    /// A repository at `dir` whose clean filter writes `marker` whenever Git hashes its file `f`, committed, with `f`
    /// then rewritten (the same size) so the next status there hashes it again.
    #[cfg(unix)]
    fn filtered_repo(dir: &Path, marker: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        session_git(dir, &["init", "-q"]);
        let script = dir.parent().unwrap().join("filter.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        session_git(dir, &["config", "filter.mark.clean", &script.to_string_lossy()]);
        std::fs::write(dir.join(".gitattributes"), "f filter=mark\n").unwrap();
        std::fs::write(dir.join("f"), "x").unwrap();
        session_git(dir, &["add", "."]);
        session_git(
            dir,
            &[
                "-c",
                "user.name=s",
                "-c",
                "user.email=s@localhost",
                "commit",
                "-q",
                "-m",
                "s",
            ],
        );
    }

    // Retention never runs anything inside a nested repository of a worktree, a session's `git init sub/` the worker's
    // own `add --all` recorded as a gitlink, here with a change: its own filter never runs and the worktree is kept (one
    // left clean is kept too, `a_session_repository_with_no_remote_keeps_its_worktree`). A submodule that was never
    // filled leaves its worktree removable.
    #[cfg(unix)]
    #[test]
    fn retention_runs_nothing_inside_a_nested_repository_and_keeps_its_worktree() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("filter-ran");
        let root = rig.repo.path().to_path_buf();
        let gitlink = format!("160000,{},lib", rig.repo.head());
        session_git(&root, &["update-index", "--add", "--cacheinfo", &gitlink]);
        session_git(
            &root,
            &[
                "-c",
                "user.name=s",
                "-c",
                "user.email=s@localhost",
                "commit",
                "-q",
                "-m",
                "submodule",
            ],
        );
        let honest = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let clean = honest.path().to_path_buf();
        drop(honest);
        assert!(clean.join("lib").is_dir(), "the submodule's folder, never filled");

        let c = rig
            .ws
            .prepare(&job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        filtered_repo(&path.join("sub").join("inner"), &marker);
        // The nested repository is the folder itself: a gitlink at `sub/inner`.
        rig.ws.git.git(&path, &["add", "--all"]).unwrap();
        rig.ws.git.git(&path, &["commit", "-q", "-m", "work"]).unwrap();
        std::fs::remove_file(&marker).ok();
        std::fs::write(path.join("sub/inner/f"), "z").unwrap();
        rig.ws.finish("j1", now);
        rig.ws.finish("j2", now);
        let report = rig.ws.gc(&due(), now);
        assert!(!marker.exists(), "the nested repository's filter never ran");
        assert!(
            report.retained.contains(&path) && path.join("sub/inner/f").exists(),
            "{report:?}"
        );
        assert!(report.removed.contains(&clean) && !clean.exists(), "{report:?}");
    }

    // A project's submodule a session (or a test command) filled with `git submodule update --init` and left as it found
    // it does not keep its worktree: it is removed when due, as any other. One whose submodule holds a commit no
    // remote-tracking ref reaches, or a change, is kept; and the filter its configuration names never runs while that
    // is found out.
    #[cfg(unix)]
    #[test]
    fn a_filled_submodule_keeps_its_worktree_only_while_it_holds_work() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let marker = rig.dir.path().join("filter-ran");
        let upstream = rig.dir.path().join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        session_git(&upstream, &["init", "-q", "-b", "main"]);
        std::fs::write(upstream.join("lib.txt"), "lib\n").unwrap();
        session_git(&upstream, &["add", "."]);
        let commit = [
            "-c",
            "user.name=s",
            "-c",
            "user.email=s@localhost",
            "commit",
            "-q",
            "-m",
        ];
        session_git(&upstream, &[&commit[..], &["lib"]].concat());
        let root = rig.repo.path().to_path_buf();
        let file = ["-c", "protocol.file.allow=always"];
        session_git(
            &root,
            &[&file[..], &["submodule", "add", "-q", &path_arg(&upstream), "lib"]].concat(),
        );
        session_git(&root, &[&commit[..], &["submodule"]].concat());
        let fill = |path: &Path| {
            session_git(path, &[&file[..], &["submodule", "update", "--init", "-q"]].concat());
            assert!(path.join("lib/lib.txt").is_file(), "filled");
        };
        let mut made = Vec::new();
        for id in ["j1", "j2", "j3"] {
            let c = rig
                .ws
                .prepare(&job(id, "implement", 1), &project(&rig), &rig.art)
                .unwrap();
            made.push(c.path().to_path_buf());
            drop(c);
        }
        let [honest, ahead, changed] = [made[0].clone(), made[1].clone(), made[2].clone()];
        for path in &made {
            fill(path);
        }
        // A local commit only the submodule holds, its HEAD back at the recorded commit.
        let lib = ahead.join("lib");
        let recorded = rig.ws.git.git(&lib, &["rev-parse", "HEAD"]).unwrap().text().to_string();
        session_git(&lib, &["checkout", "-q", "-b", "extra"]);
        std::fs::write(lib.join("more.txt"), "more\n").unwrap();
        session_git(&lib, &["add", "."]);
        session_git(&lib, &[&commit[..], &["more"]].concat());
        session_git(&lib, &["checkout", "-q", "--detach", &recorded]);
        // A change in the submodule whose own configuration names a filter for the changed file.
        let lib = changed.join("lib");
        let script = monitor(rig.dir.path(), &marker);
        session_git(&lib, &["config", "filter.mark.clean", &script.to_string_lossy()]);
        std::fs::write(lib.join(".gitattributes"), "lib.txt filter=mark\n").unwrap();
        std::fs::write(lib.join("lib.txt"), "LIB\n").unwrap();
        for id in ["j1", "j2", "j3"] {
            rig.ws.finish(id, now);
        }
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&honest) && !honest.exists(), "{report:?}");
        assert!(
            report.retained.contains(&ahead) && ahead.join("lib").is_dir(),
            "{report:?}"
        );
        assert!(report.retained.contains(&changed), "{report:?}");
        assert!(!marker.exists(), "the submodule's filter never ran");
    }

    /// A rig whose project records a submodule at `lib` (from an upstream with `lib.txt`), and the worktrees of `ids`,
    /// each with the submodule filled by `git submodule update --init`.
    fn filled_submodules(rig: &Rig, ids: &[&str]) -> Vec<PathBuf> {
        let lib = upstream(&rig.dir.path().join("lib-upstream"));
        let root = rig.repo.path().to_path_buf();
        submodule(&root, &["add", "-q", &path_arg(&lib), "lib"]);
        session_commit(&root, "lib");
        let mut made = Vec::new();
        for id in ids {
            let c = rig
                .ws
                .prepare(&job(id, "implement", 1), &project(rig), &rig.art)
                .unwrap();
            made.push(c.path().to_path_buf());
            drop(c);
        }
        for path in &made {
            submodule(path, &["update", "--init", "-q"]);
            assert!(path.join("lib/file.txt").is_file(), "filled");
        }
        made
    }

    // SANDBOX-REVIEW-02 (LOW): a nested repository's check runs without the user's configuration, so the owner's global
    // ignore file was not applied and a `.DS_Store` Finder left in a filled submodule counted as work, keeping the
    // worktree. The check now applies the owner's global ignore file (`core.excludesFile`) as data; a file it does not
    // ignore still keeps the worktree.
    #[test]
    fn a_globally_ignored_file_in_a_filled_submodule_is_no_work() {
        let mut rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let ignore = rig.dir.path().join("global-ignore");
        std::fs::write(&ignore, "# the owner's\n.DS_Store\n").unwrap();
        let mut cfg = rig.ws.config().clone();
        cfg.git_excludes = Some(ignore);
        rig.ws = Workspace::with_git(cfg, rig.ws.git.clone());
        let made = filled_submodules(&rig, &["j1", "j2"]);
        std::fs::write(made[0].join("lib/.DS_Store"), "finder").unwrap();
        std::fs::write(made[1].join("lib/notes.txt"), "work").unwrap();
        rig.ws.finish("j1", now);
        rig.ws.finish("j2", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&made[0]) && !made[0].exists(), "{report:?}");
        assert!(report.retained.contains(&made[1]), "{report:?}");
    }

    // SANDBOX-REVIEW-02 (LOW): a submodule Git filled, checked out at the commit the superproject records, with no
    // branch at another commit, has no commit of its own: it never keeps its worktree, also without a remote-tracking
    // ref. One whose branch holds a commit no remote-tracking ref reaches still does. SANDBOX-REVIEW-03: and so does one
    // moved to a new commit of its own that the worktree's index (here a commit of the session's) records, since the
    // commit compared with is the one the repository's published head records.
    #[test]
    fn a_filled_submodule_at_its_recorded_commit_without_remote_refs_is_no_work() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let made = filled_submodules(&rig, &["j1", "j2", "j3"]);
        let drop_refs = |lib: &Path, keep_branch: bool| {
            let refs = rig.ws.git.git(lib, &["for-each-ref", "--format=%(refname)"]).unwrap();
            for name in refs.text().lines() {
                if !(keep_branch && name.starts_with("refs/heads/")) {
                    session_git(lib, &["update-ref", "-d", name]);
                }
            }
        };
        drop_refs(&made[0].join("lib"), false);
        let lib = made[1].join("lib");
        let recorded = rig.ws.git.git(&lib, &["rev-parse", "HEAD"]).unwrap().text().to_string();
        session_git(&lib, &["checkout", "-q", "-b", "extra"]);
        std::fs::write(lib.join("more.txt"), "more\n").unwrap();
        session_commit(&lib, "more");
        session_git(&lib, &["checkout", "-q", "--detach", &recorded]);
        drop_refs(&lib, true);
        // A new commit only the submodule holds, detached, no branch, recorded by the session's own commit.
        let lib = made[2].join("lib");
        std::fs::write(lib.join("new.txt"), "new\n").unwrap();
        session_commit(&lib, "new");
        drop_refs(&lib, false);
        rig.ws.git.git(&made[2], &["add", "lib"]).unwrap();
        rig.ws.git.git(&made[2], &["commit", "-q", "-m", "moved"]).unwrap();
        for id in ["j1", "j2", "j3"] {
            rig.ws.finish(id, now);
        }
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&made[0]) && !made[0].exists(), "{report:?}");
        assert!(report.retained.contains(&made[1]), "{report:?}");
        assert!(
            report.retained.contains(&made[2]) && made[2].join("lib/new.txt").exists(),
            "{report:?}"
        );
    }

    /// Commits everything in `dir` as a session would.
    fn session_commit(dir: &Path, message: &str) {
        session_git(dir, &["add", "-A"]);
        session_git(
            dir,
            &[
                "-c",
                "user.name=s",
                "-c",
                "user.email=s@localhost",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
    }

    /// `git submodule …` with local file transport allowed, as a test's submodules need.
    fn submodule(dir: &Path, args: &[&str]) {
        session_git(
            dir,
            &[&["-c", "protocol.file.allow=always", "submodule"][..], args].concat(),
        );
    }

    /// A new repository at `dir` with one committed file, on `main`.
    fn upstream(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        session_git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("file.txt"), "content\n").unwrap();
        session_commit(dir, "first");
        dir.to_path_buf()
    }

    // A repository whose `ls-files -s` listing is larger than a command's 1 MiB line cap (and would be one line with
    // `-z`): retention, a lead turn's reclaim and the warm card's reuse still check and take its worktrees.
    #[test]
    fn retention_and_reuse_work_in_a_repository_with_a_large_listing() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let root = rig.repo.path().to_path_buf();
        let dir = root.join("d".repeat(40));
        std::fs::create_dir_all(&dir).unwrap();
        for n in 0..5000 {
            std::fs::write(dir.join(format!("{n:05}-{}", "f".repeat(180))), "x").unwrap();
        }
        session_commit(&root, "many");
        let listed = rig
            .ws
            .git
            .run_unchecked_lines(&root, &["ls-files", "-s"], GIT_TIMEOUT, &|_| false);
        assert!(listed.is_ok(), "the filtered listing passes the caps");
        let whole = rig.ws.git.try_git(&root, &["ls-files", "-s", "-z"]);
        assert!(whole.is_err(), "the whole listing as one line does not");

        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let first = c.path().to_path_buf();
        drop(c);
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&first) && !first.exists(), "{report:?}");

        let c = rig
            .ws
            .prepare(&job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = c.path().to_path_buf();
        drop(c);
        rig.ws.finish("j2", now);
        let resumed = rig
            .ws
            .prepare_reusing(&job("j3", "implement", 1), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead, "reclaimed");
        drop(resumed);

        let card = rig
            .ws
            .prepare(&warm_job("j4", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_dir = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j4", now);
        let again = rig
            .ws
            .prepare(&warm_job("j5", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(again.path(), card_dir, "the card's worktree is reused");
        let entry = &rig.ws.registry().load(WARM_WORKTREES)[&card_dir.to_string_lossy().into_owned()];
        assert_eq!(entry.retained, None);
    }

    // Submodules filled recursively (`--init --recursive`) and left as found do not keep their worktree.
    #[test]
    fn recursively_filled_submodules_left_as_found_do_not_keep_their_worktree() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let inner = upstream(&rig.dir.path().join("inner"));
        let outer = upstream(&rig.dir.path().join("outer"));
        submodule(&outer, &["add", "-q", &path_arg(&inner), "inner"]);
        session_commit(&outer, "inner");
        let root = rig.repo.path().to_path_buf();
        submodule(&root, &["add", "-q", &path_arg(&outer), "lib"]);
        session_commit(&root, "lib");
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        submodule(&path, &["update", "--init", "--recursive", "-q"]);
        assert!(path.join("lib/inner/file.txt").is_file(), "filled recursively");
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
    }

    // A nested repository's check that cannot run now (its private directory cannot be written) defers the worktree,
    // never keeps it for good; the next pass that can check removes it.
    #[test]
    fn a_nested_check_that_cannot_run_defers_its_worktree() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let lib = upstream(&rig.dir.path().join("lib"));
        let root = rig.repo.path().to_path_buf();
        submodule(&root, &["add", "-q", &path_arg(&lib), "lib"]);
        session_commit(&root, "lib");
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        submodule(&path, &["update", "--init", "-q"]);
        rig.ws.finish("j1", now);
        let blocker = rig.dir.path().join("state/nested-check");
        std::fs::write(&blocker, "not a directory").unwrap();
        let report = rig.ws.gc(&due(), now);
        assert!(report.deferred.contains(&path) && path.exists(), "{report:?}");
        assert!(
            !report.retained.contains(&path) && rig.ws.dispositions().is_empty(),
            "{report:?}"
        );
        std::fs::remove_file(&blocker).unwrap();
        let report = rig.ws.gc(&due(), now);
        assert!(report.removed.contains(&path) && !path.exists(), "{report:?}");
    }

    // A session's own repository inside its worktree (`git init sub/`, committed), recorded by the worker only as a
    // gitlink, holds commits nothing else has: clean as it is, it keeps its worktree, and a warm card holding one is
    // never checked out over.
    #[test]
    fn a_session_repository_with_no_remote_keeps_its_worktree() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = c.path().to_path_buf();
        drop(c);
        upstream(&path.join("sub"));
        rig.ws.git.git(&path, &["add", "--all"]).unwrap();
        rig.ws.git.git(&path, &["commit", "-q", "-m", "work"]).unwrap();
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(
            report.retained.contains(&path) && path.join("sub/file.txt").exists(),
            "{report:?}"
        );

        let card = rig
            .ws
            .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_dir = card.path().to_path_buf();
        upstream(&card_dir.join("sub"));
        rig.ws.git.git(&card_dir, &["add", "--all"]).unwrap();
        rig.ws.git.git(&card_dir, &["commit", "-q", "-m", "work"]).unwrap();
        drop(card);
        rig.ws.finish("j2", now);
        let next = rig
            .ws
            .prepare(&warm_job("j3", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_ne!(next.path(), card_dir, "the card holding it is not reused");
        assert!(card_dir.join("sub/file.txt").exists());
    }

    // A card's worktree whose `.git` no longer leads to the mirror is kept with that reason; restored, the card's next
    // attempt takes it again and its entry no longer says so.
    #[test]
    fn a_refused_card_is_kept_with_its_reason_and_taken_again_once_restored() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_dir = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j1", now);
        let original = std::fs::read(card_dir.join(".git")).unwrap();
        std::fs::write(card_dir.join(".git"), "gitdir: /nonexistent/.git\n").unwrap();
        let other = rig
            .ws
            .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_ne!(other.path(), card_dir);
        drop(other);
        rig.ws.finish("j2", now);
        let key = card_dir.to_string_lossy().into_owned();
        let entry = rig.ws.registry().load(WARM_WORKTREES)[&key].clone();
        assert_eq!(
            entry.extra.get(super::super::retention::RETAINED_REASON),
            Some(&serde_json::json!(super::super::retention::PIN_REFUSED))
        );
        std::fs::write(card_dir.join(".git"), original).unwrap();
        let again = rig
            .ws
            .prepare(&warm_job("j3", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(again.path(), card_dir, "taken again");
        let entry = rig.ws.registry().load(WARM_WORKTREES)[&key].clone();
        assert_eq!(entry.retained, None);
        assert!(!entry.extra.contains_key(super::super::retention::RETAINED_REASON));
    }

    // A lead turn reclaims a worktree a pass refused once its `.git` is restored, without waiting for another pass; and
    // the worker's start sweeps what an earlier run's nested checks left.
    #[test]
    fn a_restored_refused_worktree_is_reclaimed_at_once_and_leftover_checks_are_swept() {
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let c = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = c.path().to_path_buf();
        drop(c);
        let original = std::fs::read(lead.join(".git")).unwrap();
        std::fs::write(lead.join(".git"), "gitdir: /nonexistent/.git\n").unwrap();
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&due(), now);
        assert!(report.retained.contains(&lead), "{report:?}");
        std::fs::write(lead.join(".git"), original).unwrap();
        let resumed = rig
            .ws
            .prepare_reusing(&job("j2", "implement", 1), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead, "reclaimed without another pass");
        drop(resumed);

        let checks = rig.dir.path().join("state/nested-check");
        std::fs::create_dir_all(checks.join("1-0/objects")).unwrap();
        let mine = checks.join(format!("{}-9", std::process::id()));
        std::fs::create_dir_all(&mine).unwrap();
        assert_eq!(rig.ws.sweep_nested_checks(), 1);
        assert!(!checks.join("1-0").exists() && mine.exists(), "only an earlier run's");
    }

    // A checked worktree's Git never recurses into a submodule, whatever the configuration says.
    #[test]
    fn a_pinned_command_never_recurses_into_submodules() {
        let pinned = PinnedGit {
            git_dir: PathBuf::from("/r/.git/worktrees/w"),
            common: PathBuf::from("/r/.git"),
            work_tree: PathBuf::from("/w"),
        };
        let argv = pinned.argv("/hooks", &["checkout"]);
        assert!(
            argv.windows(2).any(|w| w == ["-c", "submodule.recurse=false"]),
            "{argv:?}"
        );
        assert_eq!(argv.last().map(String::as_str), Some("checkout"));
    }

    #[test]
    fn a_confined_sessions_worktree_stays_pinned_to_the_git_directory_the_worker_checked() {
        // SANDBOX-CLI-HOME-01, review of d9cc525: after a confined session the worker's own Git commands in its
        // worktree name the Git directory the worker checked (`Git::pin`), so a process the session left that repoints
        // `.git` at a repository of its own (with back links that fit) steers none of them: the pinned `git status`
        // sees the worktree clean, while the planted repository would see every file new. Retention refuses the
        // repointed worktree and keeps it (`PinnedGit::check`).
        let rig = rig(false);
        let checkout = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = checkout.path().to_path_buf();
        drop(checkout);
        let admin = super::super::retention::admin_state(&path, None, &[rig.repo.path().join(".git")]).unwrap();
        let _pinned = rig.ws.git.pin(&path, &admin.git_dir, &admin.common_dir, true);

        let planted = rig.dir.path().join("planted");
        let planted_admin = planted.join(".git/worktrees/x");
        std::fs::create_dir_all(&planted_admin).unwrap();
        session_git(&planted, &["init", "-q"]);
        std::fs::write(planted_admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            planted_admin.join("gitdir"),
            format!("{}\n", path.join(".git").display()),
        )
        .unwrap();
        std::fs::write(planted_admin.join("HEAD"), "ref: refs/heads/none\n").unwrap();
        std::fs::write(path.join(".git"), format!("gitdir: {}\n", planted_admin.display())).unwrap();
        assert!(
            super::super::retention::admin_state(&path, None, &[]).is_ok(),
            "the planted repository's links fit"
        );
        let status = rig.ws.git.git(&path, &["status", "--porcelain"]).unwrap();
        assert_eq!(status.text(), "", "read through the Git directory the worker checked");
        let entry = rig
            .ws
            .registry
            .load(JOB_WORKTREES)
            .get(&path.to_string_lossy().into_owned())
            .cloned()
            .unwrap();
        assert!(matches!(
            rig.ws.pin_worktree(&path, &entry),
            super::super::retention::Pin::Refused
        ));
    }

    #[test]
    fn only_a_confined_worktrees_git_commands_skip_the_monitor_and_submodule_insides() {
        // SANDBOX-CLI-HOME-01, reviews of d9cc525 and 0e72496: a confined session's worktree runs Git without a monitor
        // and without a process inside a submodule; every other command keeps v1's argv.
        let dir = tempfile::tempdir().unwrap();
        let ok = || kordlet_proc::run::Scripted {
            stdout: Vec::new(),
            stderr: Vec::new(),
            result: RunResult {
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        };
        let runner = Arc::new(kordlet_proc::run::ScriptedRunner::new([ok(), ok(), ok(), ok()]));
        let git = Git::with_runner(dir.path(), runner.clone());
        let wt = dir.path().join("wt");
        git.try_git(&wt, &["status", "--porcelain"]).unwrap();
        let open = git.pin(&wt, &dir.path().join("g"), &dir.path().join("c"), false);
        git.try_git(&wt, &["status", "--porcelain"]).unwrap();
        drop(open);
        let first = git.pin(&wt, &dir.path().join("g"), &dir.path().join("c"), true);
        let second = git.pin(&wt, &dir.path().join("g"), &dir.path().join("c"), true);
        drop(first);
        git.try_git(&wt, &["status", "--porcelain"]).unwrap();
        drop(second);
        git.try_git(&wt, &["status", "--porcelain"]).unwrap();
        let calls: Vec<Vec<String>> = runner
            .calls()
            .iter()
            .map(|c| c.iter().map(|a| a.to_string_lossy().into_owned()).collect())
            .collect();
        let has = |argv: &[String], setting: &str| argv.windows(2).any(|w| w[0] == "-c" && w[1] == setting);
        for setting in CONFINED_GIT {
            assert!(!has(&calls[0], setting), "unpinned: v1's argv: {:?}", calls[0]);
            assert!(!has(&calls[1], setting), "pinned, not confined: {:?}", calls[1]);
            assert!(
                has(&calls[2], setting),
                "confined, the later pin outlives the earlier guard: {:?}",
                calls[2]
            );
            assert!(!has(&calls[3], setting), "unpinned again: {:?}", calls[3]);
        }
        assert!(!calls.iter().flatten().any(|a| a == "diff.ignoreSubmodules=all"));
    }

    #[test]
    fn a_submodule_is_seen_as_v1_saw_it_outside_a_confined_session_and_never_entered_in_one() {
        // SANDBOX-CLI-HOME-01, review of 0e72496, with a real submodule: outside a confined session the worker's
        // in-job Git commands are v1's, so an edit inside a checked-out submodule shows; during a confined session's
        // job (`Git::pin` with `confined`) a moved submodule pointer still shows while the submodule's own work tree is
        // never entered. Retention keeps the worktree while the submodule holds work, in either case.
        let rig = rig(false);
        let checkout = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = checkout.path().to_path_buf();
        let git = |dir: &Path, args: &[&str]| {
            let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@e.invalid"];
            all.extend(args);
            session_git(dir, &all);
        };
        let lib = rig.dir.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        git(&lib, &["init", "-q", "-b", "main"]);
        std::fs::write(lib.join("x"), "1").unwrap();
        git(&lib, &["add", "x"]);
        git(&lib, &["commit", "-q", "-m", "lib"]);
        git(&path, &["clone", "-q", lib.to_str().unwrap(), "sub"]);
        git(&path, &["add", "sub"]);
        git(&path, &["commit", "-q", "-m", "submodule"]);
        drop(checkout);
        let checked = pinned(&rig, &path);
        let status = |confined: bool| {
            let _pin = rig.ws.git.pin(&path, &checked.git_dir, &checked.common, confined);
            rig.ws
                .git
                .git(&path, &["status", "--porcelain"])
                .unwrap()
                .text()
                .to_string()
        };

        assert!(!rig.ws.holds_work(&checked, None).unwrap(), "clean, submodule and all");
        std::fs::write(path.join("sub/x"), "2").unwrap();
        assert!(
            status(false).contains("sub"),
            "outside a confined session: v1 sees the edit"
        );
        assert_eq!(status(true), "", "a confined session's: the submodule is not entered");
        assert!(rig.ws.holds_work(&checked, None).unwrap(), "the edit is work");
        git(&path.join("sub"), &["commit", "-q", "-am", "moved"]);
        assert!(status(true).contains("sub"), "a moved pointer is seen");
        git(&path.join("sub"), &["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(status(true), "");
        assert_eq!(status(false), "");
        assert!(
            !rig.ws.holds_work(&checked, None).unwrap(),
            "a submodule left as it was holds nothing"
        );
    }

    #[test]
    fn an_attempt_gets_its_own_worktree_and_branch_and_a_busy_one_is_reported() {
        let rig = rig(false);
        let first = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(first.branch(), Some("codex/swarm-worker-1-j1-attempt-1"));
        assert_eq!(first.head().unwrap(), rig.repo.head());
        assert!(first.path().ends_with("demo/run-1/j1-attempt-1"));
        // The same attempt while the first still holds its lock is busy, not a second checkout.
        let busy = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap_err();
        assert_eq!(code(&busy), "capacity.workspace_busy");
        drop(first);
        let again = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap_err();
        assert!(again.params["detail"].as_str().unwrap().contains("already exists"));
        // A later attempt is a fresh worktree.
        let second = rig
            .ws
            .prepare(&job("j1", "implement", 2), &project(&rig), &rig.art)
            .unwrap();
        assert!(second.path().ends_with("j1-attempt-2"));
        let missing = ProjectSpec {
            root: rig.dir.path().join("gone"),
            ..ProjectSpec::default()
        };
        assert!(rig.ws.prepare(&job("j9", "plan", 1), &missing, &rig.art).is_err());
    }

    // A checkout says whether it found the owner's own checkout (the app project's root) and placed its worktree
    // there; without an app project root it found none.
    #[test]
    fn finishing_cleans_a_worktree_only_through_the_git_directory_the_worker_made_it_with() {
        // A finished worktree's ignored build output goes; but where an agent repointed `.git` at a repository of its
        // own whose `core.worktree` names another directory, nothing is cleaned, there or anywhere.
        let rig = rig(false);
        let now = TsUs(1_000_000_000_000_000);
        let first = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = first.path().to_path_buf();
        drop(first);
        std::fs::write(path.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir_all(path.join("build")).unwrap();
        std::fs::write(path.join("build/out"), "x").unwrap();
        rig.ws.finish("j1", now);
        assert!(!path.join("build/out").exists(), "the ignored output was cleaned");

        let second = rig
            .ws
            .prepare(&job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = second.path().to_path_buf();
        drop(second);
        let victim = rig.dir.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join(".gitignore"), "*\n!.gitignore\n").unwrap();
        std::fs::write(victim.join("precious"), "keep").unwrap();
        let planted = rig.dir.path().join("planted");
        std::fs::create_dir_all(&planted).unwrap();
        let out = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&planted)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = std::process::Command::new("git")
            .args(["config", "core.worktree", &victim.to_string_lossy()])
            .current_dir(&planted)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        std::fs::write(
            path.join(".git"),
            format!("gitdir: {}\n", planted.join(".git").display()),
        )
        .unwrap();
        std::fs::create_dir_all(path.join("build")).unwrap();
        std::fs::write(path.join("build/out"), "x").unwrap();
        rig.ws.finish("j2", now);
        assert!(
            victim.join("precious").exists(),
            "nothing outside the worktree was cleaned"
        );
        assert!(
            path.join("build/out").exists(),
            "the repointed worktree was left as it is"
        );
    }

    #[test]
    fn a_checkout_names_the_owners_checkout_it_was_placed_in() {
        let rig = rig(false);
        let plain = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!((plain.owner(), plain.owner_worktree()), (None, false));
        drop(plain);
        let root = rig.repo.path().to_path_buf();
        std::fs::write(root.join(".gitignore"), ".claude/\n").unwrap();
        // The owner's checkout is known by the repository it clones.
        let added = std::process::Command::new("git")
            .args(["remote", "set-url", "origin", "https://github.com/acme/demo.git"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(added.success());
        let owned = ProjectSpec {
            app_project_root: AppProjectRoot::Path(root.clone()),
            ..project(&rig)
        };
        let c = rig.ws.prepare(&job("j2", "implement", 1), &owned, &rig.art).unwrap();
        let owner = c.owner().expect("the owner's checkout").to_path_buf();
        assert_eq!(owner, root.canonicalize().unwrap());
        assert!(
            c.owner_worktree() && c.path().starts_with(owner.join(".claude")),
            "{:?}",
            c.path()
        );
    }

    // `LeadSession`: a repair of the run is built at the path of the finished implementation it resumes, from its own
    // base and bundles; a running, dirty or foreign worktree is never reclaimed and the attempt gets its own path.
    #[test]
    fn a_lead_turn_is_built_at_the_finished_worktree_path_it_resumes_and_only_there() {
        let rig = rig(false);
        let first = rig
            .ws
            .prepare(&job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        commit(&first, "feature.txt", "done\n");
        let tested = reference(&first.upload_bundle(&rig.art).unwrap());
        let lead = first.path().to_path_buf();
        drop(first);
        let mut repair = job("j2", "implement", 1);
        repair.workspace.base_commit = Some(rig.repo.head().to_string());
        repair.workspace.bundles = vec![tested.clone()];
        // Not finished yet (its job has not ended): its own path, and the earlier worktree is untouched.
        let own = rig
            .ws
            .prepare_reusing(&repair, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_ne!(own.path(), lead);
        assert!(lead.join("feature.txt").is_file());
        drop(own);
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("j1", now);
        rig.ws.finish("j2", now);
        // Finished and clean: the next attempt is built in its place, on its own branch, at the tested head.
        let mut again = repair.clone();
        again.id = "j3".into();
        let resumed = rig
            .ws
            .prepare_reusing(&again, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead);
        assert_eq!(resumed.branch(), Some("codex/swarm-worker-1-j3-attempt-1"));
        assert_eq!(resumed.head().unwrap(), tested.head);
        let branches = rig
            .ws
            .git
            .git(rig.repo.path(), &["branch", "--list", "codex/*"])
            .unwrap();
        assert!(
            branches.text().contains("codex/swarm-worker-1-j1-attempt-1"),
            "the earlier attempt's branch stays"
        );
        drop(resumed);
        rig.ws.finish("j3", now);
        // The next cycle reclaims the same path again: the reused worktree is on the branch its entry records, not
        // the one its folder name gives.
        let mut cycle2 = repair.clone();
        cycle2.id = "j4".into();
        let again = rig
            .ws
            .prepare_reusing(&cycle2, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(again.path(), lead, "reclaimed in the second cycle too");
        assert_eq!(again.branch(), Some("codex/swarm-worker-1-j4-attempt-1"));
        let text = lead.to_string_lossy().into_owned();
        let entries = rig.ws.registry().load(super::super::registry::JOB_WORKTREES);
        assert_eq!(
            entries[&text].extra.get("branch"),
            Some(&serde_json::json!("codex/swarm-worker-1-j4-attempt-1"))
        );
        let own = entries.keys().find(|k| k.ends_with("j2-attempt-1")).unwrap();
        assert!(
            !entries[own].extra.contains_key("branch"),
            "an attempt at its own path records no branch, as v1"
        );
        std::fs::write(lead.join("unsaved.txt"), "mine\n").unwrap();
        drop(again);
        rig.ws.finish("j4", now);
        // On its own recorded branch, only the uncommitted work refuses it: never reclaimed.
        let branch = "codex/swarm-worker-1-j4-attempt-1";
        assert!(rig.ws.holds_work(&pinned(&rig, &lead), Some(branch)).unwrap());
        let mut dirty = repair.clone();
        dirty.id = "j5".into();
        let kept = rig
            .ws
            .prepare_reusing(&dirty, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_ne!(kept.path(), lead);
        assert!(lead.join("unsaved.txt").is_file());
        drop(kept);
        // Another run's path, or one outside the worktrees, is never even looked at.
        let mut other = repair.clone();
        other.id = "j6".into();
        other.run_id = "run-2".into();
        other.workspace.bundles.clear();
        let elsewhere = rig
            .ws
            .prepare_reusing(&other, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_ne!(elsewhere.path(), lead);
        assert!(lead.join("unsaved.txt").is_file());
        drop(elsewhere);
        // Clean again, the retention pass removes the reused worktree when it is due and never keeps it as foreign.
        std::fs::remove_file(lead.join("unsaved.txt")).unwrap();
        assert!(!rig.ws.holds_work(&pinned(&rig, &lead), Some(branch)).unwrap());
        let due = GcPolicy {
            job_retention_s: 0.0,
            owner_retention_s: 0.0,
            pressure: false,
            min_free_bytes: 0,
        };
        let report = rig.ws.gc(&due, now);
        assert!(!report.retained.contains(&lead), "{report:?}");
        assert!(report.removed.contains(&lead), "{report:?}");
    }

    /// An artifact store that runs `race` once, on the first fetch: what a process an earlier session left running
    /// does to the worktree while the job's bundles are fetched, before they are merged.
    #[cfg(unix)]
    struct Racing<'a> {
        inner: &'a MemoryArtifacts,
        race: std::sync::Mutex<Option<Box<dyn FnOnce() + 'a>>>,
    }

    #[cfg(unix)]
    impl super::super::bundle::ArtifactSource for Racing<'_> {
        fn fetch(&self, id: &str) -> Result<super::super::bundle::Artifact, FailureCode> {
            if let Some(race) = self.race.lock().unwrap().take() {
                race();
            }
            self.inner.fetch(id)
        }
        fn upload(
            &self,
            job: &JobSpec,
            name: &str,
            data: &[u8],
        ) -> Result<super::super::bundle::UploadedArtifact, FailureCode> {
            self.inner.upload(job, name, data)
        }
    }

    // SANDBOX-SOCKETS-01: the worktree is pinned to the Git directory the worker checked as soon as it is made, for
    // the whole job, so a process an earlier confined session left running that repoints its `.git` at a repository
    // of its own (here while the job's bundles are fetched) steers neither the bundles' merge nor any later command:
    // that repository's filesystem monitor never runs, the merge lands in the worktree's own Git directory, and the
    // repointed `.git` no longer names the checked one. Before, the merge followed the `.git` file.
    #[cfg(unix)]
    #[test]
    fn the_bundles_merge_runs_pinned_to_the_git_directory_checked_at_allocation() {
        let rig = rig(false);
        let step = rig
            .ws
            .prepare(&job("x1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        commit(&step, "README.md", "ONE\ntwo\nthree\n");
        let tested = reference(&step.upload_bundle(&rig.art).unwrap());
        drop(step);
        let mut merge = job("y1", "implement", 1);
        merge.workspace.base_commit = Some(rig.repo.head().to_string());
        merge.workspace.bundles = vec![tested.clone()];
        let path = rig.dir.path().join("worktrees/demo/run-1/y1-attempt-1");
        let marker = rig.dir.path().join("monitor-ran");
        let racing = Racing {
            inner: &rig.art,
            race: std::sync::Mutex::new(Some(Box::new(|| {
                plant_monitor(&path, "codex/swarm-worker-1-y1-attempt-1", &marker);
            }))),
        };
        let checkout = rig.ws.prepare(&merge, &project(&rig), &racing).unwrap();
        assert_eq!(checkout.path(), path);
        assert!(!marker.exists(), "the planted repository's monitor never ran");
        assert_eq!(
            checkout.head().unwrap(),
            tested.head,
            "merged in the worktree's own Git directory"
        );
        let admin = rig.repo.path().join(".git/worktrees").canonicalize().unwrap();
        assert_eq!(
            checkout.git_dir().parent(),
            Some(admin.as_path()),
            "checked from the repository's side"
        );
        let planted = std::fs::read(path.join(".git")).unwrap();
        assert!(
            !checkout.names_checked_git_dir(&planted),
            "the repointed .git is not the checked one"
        );
        // A confined session's own pin comes and goes; the checkout's stays in force for the rest of the job.
        let session = rig.ws.git.pin(&path, checkout.git_dir(), checkout.common_dir(), true);
        drop(session);
        let status = rig.ws.git.git(&path, &["status", "--porcelain"]).unwrap();
        assert!(!status.text().contains("README.md"), "still pinned: {}", status.text());
        assert!(!marker.exists(), "the planted repository's monitor never ran");
        let honest = format!("gitdir: {}\n", checkout.git_dir().display());
        assert!(checkout.names_checked_git_dir(honest.as_bytes()));
    }

    // SANDBOX-SOCKETS-01: a warm card worktree an earlier attempt left is pinned when it is taken again, so the job's
    // own commands in it never follow its `.git`, whatever a leftover process writes there after the take.
    #[cfg(unix)]
    #[test]
    fn a_warm_worktree_is_pinned_from_the_moment_it_is_taken() {
        let rig = rig(false);
        let first = rig
            .ws
            .prepare(&warm_job("w1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let path = first.path().to_path_buf();
        assert!(
            path.starts_with(rig.dir.path().join("worktrees").join(super::super::pool::WARM_DIR)),
            "{}",
            path.display()
        );
        let marker = rig.dir.path().join("monitor-ran");
        plant_monitor(&path, "codex/swarm-worker-1-w1-attempt-1", &marker);
        // Read through the planted repository, whose index holds only its own file, the worktree's tracked files would
        // show as untracked.
        let status = rig.ws.git.git(&path, &["status", "--porcelain"]).unwrap();
        assert!(!status.text().contains("README.md"), "pinned: {}", status.text());
        assert!(!marker.exists(), "pinned: {}", status.text());
        assert!(!first.names_checked_git_dir(&std::fs::read(path.join(".git")).unwrap()));
    }

    #[test]
    fn a_dependency_bundle_is_verified_merged_and_a_conflict_is_left_to_the_implementing_step() {
        let rig = rig(false);
        let mut refs = Vec::new();
        for (id, text) in [("x1", "ONE\ntwo\nthree\n"), ("x2", "uno\ntwo\nthree\n")] {
            let step = rig
                .ws
                .prepare(&job(id, "implement", 1), &project(&rig), &rig.art)
                .unwrap();
            commit(&step, "README.md", text);
            refs.push(reference(&step.upload_bundle(&rig.art).unwrap()));
        }
        let mut merge = job("y1", "implement", 1);
        merge.workspace.base_commit = Some(rig.repo.head().to_string());
        merge.workspace.bundles = vec![refs[0].clone()];
        let clean = rig.ws.prepare(&merge, &project(&rig), &rig.art).unwrap();
        assert_eq!(clean.head().unwrap(), refs[0].head);
        assert!(clean.merge_resolution().is_none());
        drop(clean);
        // A digest that is not the one the controller recorded is refused before Git sees the file.
        let mut tampered = merge.clone();
        tampered.id = "y2".into();
        tampered.workspace.bundles[0].sha256 = "0".repeat(64);
        let refused = rig.ws.prepare(&tampered, &project(&rig), &rig.art).unwrap_err();
        assert_eq!(code(&refused), "integrity.checksum_mismatch");
        // Two steps that changed the same line: the implementation step resolves it, a review step fails.
        let mut both = job("y3", "implement", 1);
        both.workspace.bundles = refs.clone();
        let step = rig.ws.prepare(&both, &project(&rig), &rig.art).unwrap();
        let resolution = step.merge_resolution().unwrap();
        assert_eq!(resolution.conflicts, ["README.md"]);
        assert!(step.check_merge_resolution(false).is_err(), "markers remain");
        std::fs::write(step.path().join("README.md"), "merged\ntwo\nthree\n").unwrap();
        step.git.git(step.path(), &["add", "-A"]).unwrap();
        step.git.git(step.path(), &["commit", "-q", "-m", "resolve"]).unwrap();
        step.check_merge_resolution(false).unwrap();
        step.check_merge_resolution(true).unwrap();
        let mut review = job("y4", "review", 1);
        review.workspace.bundles = refs;
        let failed = rig.ws.prepare(&review, &project(&rig), &rig.art).unwrap_err();
        assert_eq!(code(&failed), "code.merge_conflict");
    }

    #[test]
    fn unfinished_work_is_kept_and_a_retry_continues_from_it_but_conflict_markers_are_not_kept() {
        let rig = rig(false);
        let step = rig
            .ws
            .prepare(&job("k1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert!(step.keep_unfinished(&rig.art).unwrap().is_none(), "nothing to keep");
        std::fs::write(step.path().join("half.txt"), "half done\n").unwrap();
        let kept = step.keep_unfinished(&rig.art).unwrap().expect("the work is kept");
        assert_ne!(kept.head, kept.base_commit);
        let mut retry = job("k1", "implement", 2);
        retry.workspace.bundles = vec![reference(&kept)];
        let next = rig.ws.prepare(&retry, &project(&rig), &rig.art).unwrap();
        assert_eq!(
            std::fs::read_to_string(next.path().join("half.txt")).unwrap(),
            "half done\n"
        );
        let marked = rig
            .ws
            .prepare(&job("k2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        std::fs::write(marked.path().join("bad.txt"), "<<<<<<< ours\nx\n").unwrap();
        assert!(marked.keep_unfinished(&rig.art).unwrap().is_none());
    }

    #[test]
    fn a_verified_change_is_applied_to_a_newer_destination_without_an_agent() {
        let mut rig = rig(false);
        let parent = rig
            .ws
            .prepare(&job("p1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        commit(&parent, "feature.txt", "feature\n");
        let evidence = parent.upload_bundle(&rig.art).unwrap();
        drop(parent);
        let old_base = rig.repo.head().to_string();
        let moved = rig
            .repo
            .advance_destination(
                None,
                &BTreeMap::from([("other.txt".to_string(), "x\n".to_string())]),
                "move",
            )
            .unwrap();
        rig.ws.git().git(rig.repo.path(), &["fetch", "-q", "origin"]).unwrap();
        let mut integrate = job("i1", "implement", 1);
        integrate.workspace.base_commit = Some(moved.clone());
        integrate.workspace.integration = Some(IntegrationSpec {
            base_commit: old_base,
            head: evidence.head.clone(),
            bundle: Some(reference(&evidence)),
            mechanical: true,
        });
        let step = rig.ws.prepare(&integrate, &project(&rig), &rig.art).unwrap();
        let outcome = step.apply_integration(&rig.art).unwrap().unwrap();
        assert!(outcome.applied && outcome.conflicts.is_empty() && outcome.mechanical);
        assert!(step.path().join("feature.txt").is_file());
        let mechanical = step.integrate_mechanically(&outcome).unwrap();
        assert!(mechanical.identical);
        assert_eq!(mechanical.to_value()["data"]["integration"]["mechanical"], true);
        // Only an implementation step may integrate.
        let mut review = job("i2", "review", 1);
        review.workspace.integration = integrate.workspace.integration.clone();
        let review = rig.ws.prepare(&review, &project(&rig), &rig.art).unwrap();
        assert!(review.apply_integration(&rig.art).is_err());
    }

    #[test]
    fn an_update_names_the_files_its_agent_touched_after_the_apply() {
        // DEST-UPDATE-01: the approved change touches two files; the destination moved one of them under it.
        let mut rig = rig(false);
        let parent = rig
            .ws
            .prepare(&job("p1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        std::fs::write(parent.path().join("feature.txt"), "feature\n").unwrap();
        commit(&parent, "shared.txt", "approved\n");
        let evidence = parent.upload_bundle(&rig.art).unwrap();
        drop(parent);
        let old_base = rig.repo.head().to_string();
        let moved = rig
            .repo
            .advance_destination(
                None,
                &BTreeMap::from([("shared.txt".to_string(), "newer\n".to_string())]),
                "move",
            )
            .unwrap();
        rig.ws.git().git(rig.repo.path(), &["fetch", "-q", "origin"]).unwrap();
        let mut integrate = job("i1", "implement", 1);
        integrate.workspace.base_commit = Some(moved.clone());
        integrate.workspace.integration = Some(IntegrationSpec {
            base_commit: old_base,
            head: evidence.head.clone(),
            bundle: Some(reference(&evidence)),
            mechanical: true,
        });
        let step = rig.ws.prepare(&integrate, &project(&rig), &rig.art).unwrap();
        let outcome = step.apply_integration(&rig.art).unwrap().unwrap();
        assert!(outcome.mechanical);
        assert_eq!(outcome.conflicts, ["shared.txt"]);
        // The worker snapshots the worktree right after the apply; the index keeps its conflict for the agent.
        let snapshot = step.snapshot_tree().unwrap();
        let unmerged = step
            .git
            .git(step.path(), &["diff", "--name-only", "--diff-filter=U"])
            .unwrap();
        assert_eq!(unmerged.text().trim(), "shared.txt");
        assert!(!step.git_dir().join("kordlet-update-snapshot.index").exists());
        assert!(!step.git_dir().join("kordlet-update-snapshot.index.lock").exists());
        // The agent keeps both sides of the conflict and moves the approved feature line, which a comparison of the
        // added and removed lines alone would miss.
        std::fs::write(step.path().join("shared.txt"), "newer\napproved\n").unwrap();
        std::fs::write(step.path().join("feature.txt"), "\nfeature\n").unwrap();
        step.git.git(step.path(), &["add", "-A"]).unwrap();
        step.git.git(step.path(), &["commit", "-q", "-m", "resolve"]).unwrap();
        let touched = step.touched_since(&snapshot).unwrap();
        assert_eq!(touched.files, ["feature.txt", "shared.txt"]);
        assert_eq!((touched.total, touched.truncated), (2, false));
        assert!(step.touched_since("not a revision").is_err());
    }

    #[test]
    fn the_files_touched_since_a_snapshot_are_counted_past_the_listed_hundred() {
        let rig = rig(false);
        let step = rig
            .ws
            .prepare(&job("t1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let snapshot = step.snapshot_tree().unwrap();
        for n in 0..105 {
            std::fs::write(step.path().join(format!("f{n:03}.txt")), "x\n").unwrap();
        }
        commit(&step, "f000.txt", "y\n");
        let touched = step.touched_since(&snapshot).unwrap();
        assert_eq!(touched.files.len(), super::super::integrate::TOUCHED_LIMIT);
        assert_eq!(touched.files[0], "f000.txt");
        assert_eq!((touched.total, touched.truncated), (105, true));
    }

    #[test]
    fn finished_checkouts_are_removed_by_retention_dirty_ones_are_kept_and_listed_and_nothing_else_is_touched() {
        let rig = rig(false);
        let canary = rig.dir.path().join("protected").join("canary.txt");
        std::fs::create_dir_all(canary.parent().unwrap()).unwrap();
        std::fs::write(&canary, "keep").unwrap();
        let stray = rig
            .dir
            .path()
            .join("worktrees")
            .join("demo")
            .join("run-1")
            .join("notes");
        std::fs::create_dir_all(&stray).unwrap();
        for (id, stage) in [("a", "implement"), ("t", "test"), ("d", "review")] {
            let step = rig.ws.prepare(&job(id, stage, 1), &project(&rig), &rig.art).unwrap();
            if id == "d" {
                std::fs::write(step.path().join("unsaved.txt"), "mine\n").unwrap();
            }
            let path = step.path().to_path_buf();
            drop(step);
            assert!(path.is_dir());
        }
        let now = kordlet_proc::clock::wall_us();
        let hours = |h: i64| TsUs(now.0 + h * 3_600_000_000);
        let path = |id: &str| {
            rig.dir
                .path()
                .join("worktrees/demo/run-1")
                .join(format!("{id}-attempt-1"))
        };
        // A command stage holds nothing once reported; agent stages wait the retention window.
        let report = rig.ws.finish("t", now);
        assert_eq!(report.removed, [path("t")]);
        rig.ws.finish("a", now);
        rig.ws.finish("d", now);
        assert!(path("a").is_dir() && path("d").is_dir());
        let policy = GcPolicy::from_config(rig.ws.config(), false);
        assert!(rig.ws.gc(&policy, hours(1)).removed.is_empty());
        let report = rig.ws.gc(&policy, hours(73));
        assert_eq!(report.removed, [path("a")]);
        assert_eq!(report.retained, [path("d")]);
        assert!(path("d").join("unsaved.txt").is_file());
        let listed = rig.ws.dispositions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, path("d"));
        // A retained checkout stays, however long it has waited.
        assert!(rig.ws.gc(&policy, hours(10_000)).removed.is_empty());
        assert_eq!(std::fs::read_to_string(&canary).unwrap(), "keep");
        assert!(stray.is_dir());
        let branches = rig
            .ws
            .git()
            .git(
                rig.repo.path(),
                &["branch", "--list", "codex/swarm-worker-1-a-attempt-1"],
            )
            .unwrap();
        assert!(!branches.text().is_empty(), "the job's branch stays in the repository");
    }

    // P4-13: with `WarmWorktrees` an agent stage takes its card's worktree of the project's mirror, and the card's
    // next attempt reuses it while it is clean; one holding work is kept and listed, and the attempt gets a worktree of
    // its own. A trusted stage gets a gate checkout of its own, removed when it finishes. The attempt's branch is made
    // in the mirror, not in the enrolled repository.
    #[test]
    fn a_warm_card_worktree_is_reused_while_clean_and_a_gate_never_shares_it() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(first.path(), warm.join("cards/run-1"));
        assert_eq!(first.branch(), Some("codex/swarm-worker-1-j1-attempt-1"));
        assert_eq!(first.head().unwrap(), rig.repo.head());
        let in_repo = |branch: &str| {
            !rig.ws
                .git()
                .git(rig.repo.path(), &["branch", "--list", branch])
                .unwrap()
                .text()
                .is_empty()
        };
        assert!(
            !in_repo("codex/swarm-*"),
            "no branch in the enrolled repository while the attempt runs"
        );
        let mirror = rig.dir.path().join("state/projects/demo/mirror.git");
        let in_mirror = rig
            .ws
            .git()
            .git(&mirror, &["branch", "--list", "codex/swarm-worker-1-j1-attempt-1"])
            .unwrap();
        assert!(!in_mirror.text().is_empty(), "the attempt's branch is the mirror's");
        // While the first attempt holds the card, another gets a worktree of its own.
        let beside = rig
            .ws
            .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(beside.path(), warm.join("cards/j2-attempt-1"));
        drop(beside);
        let card = first.path().to_path_buf();
        drop(first);
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("j1", now);
        assert!(
            in_repo("codex/swarm-worker-1-j1-attempt-1"),
            "a finished attempt's branch is in the enrolled repository, as v1 leaves it"
        );
        // Clean: the card's next attempt reuses it.
        let again = rig
            .ws
            .prepare(&warm_job("j3", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(again.path(), card);
        assert_eq!(again.branch(), Some("codex/swarm-worker-1-j3-attempt-1"));
        std::fs::write(card.join("unsaved.txt"), "mine\n").unwrap();
        drop(again);
        rig.ws.finish("j3", now);
        // Holding work: kept as it is, listed, and the next attempt gets its own.
        let next = rig
            .ws
            .prepare(&warm_job("j4", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(next.path(), warm.join("cards/j4-attempt-1"));
        assert_eq!(std::fs::read_to_string(card.join("unsaved.txt")).unwrap(), "mine\n");
        let registry = rig.ws.registry().load(WARM_WORKTREES);
        assert_eq!(registry[&card.to_string_lossy().into_owned()].retained, Some(true));
        assert!(
            rig.ws
                .dispositions()
                .iter()
                .any(|d| d.path == card && d.registry == "warm"),
            "listed for the owner"
        );
        drop(next);
        // A trusted stage: a gate checkout of exactly the base, apart from every card, gone once it finished.
        let gate = rig
            .ws
            .prepare(&warm_job("t1", "test", 1), &project(&rig), &rig.art)
            .unwrap();
        let gate_path = gate.path().to_path_buf();
        assert!(gate_path.starts_with(warm.join("gates")), "{gate_path:?}");
        assert!(!gate_path.starts_with(&card) && !card.starts_with(&gate_path));
        assert!(!gate_path.join("unsaved.txt").exists());
        assert_eq!(gate.head().unwrap(), rig.repo.head());
        drop(gate);
        let report = rig.ws.finish("t1", now);
        assert!(report.removed.contains(&gate_path), "{report:?}");
        assert!(!gate_path.exists());
        assert!(card.join("unsaved.txt").is_file(), "the card's work is never touched");
    }

    // `LeadSession` with `WarmWorktrees` and `ParallelGates`, the live sequence: the implementation runs in the card's
    // worktree; its test and review start side by side; the test fails and the repair is claimed while the review still
    // runs (a failed test never waits for its review). The review has a worktree of its own, so the repair is built in
    // the card's worktree, where the lead session lives, on its own branch at the tested head. Before, the review took
    // the card's worktree (free once the implementation finished) and the repair, finding it held, got one of its own
    // and started a new session.
    #[test]
    fn a_review_beside_the_test_never_holds_the_card_worktree_the_lead_repair_resumes_in() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = warm.join("cards/run-1");
        let implement = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(implement.path(), card);
        commit(&implement, "feature.txt", "done\n");
        let tested = reference(&implement.upload_bundle(&rig.art).unwrap());
        drop(implement);
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("j1", now);
        let at_checkpoint = |id: &str, stage: &str| {
            let mut job = warm_job(id, stage, 1);
            job.workspace.base_commit = Some(rig.repo.head().to_string());
            job.workspace.bundles = vec![tested.clone()];
            job
        };
        // The gates side by side: the review keeps running, the test fails and finishes.
        let review = rig
            .ws
            .prepare(&at_checkpoint("r1", "review"), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(
            review.path(),
            warm.join("cards/r1-attempt-1"),
            "a review's own worktree"
        );
        assert_eq!(review.head().unwrap(), tested.head);
        let test = rig
            .ws
            .prepare(&at_checkpoint("t1", "test"), &project(&rig), &rig.art)
            .unwrap();
        assert!(test.path().starts_with(warm.join("gates")));
        drop(test);
        rig.ws.finish("t1", now);
        // The repair, claimed while the review runs, is built where the lead session ran.
        let repair = rig
            .ws
            .prepare_reusing(&at_checkpoint("j2", "implement"), &project(&rig), &rig.art, Some(&card))
            .unwrap();
        assert_eq!(repair.path(), card);
        assert_eq!(repair.branch(), Some("codex/swarm-worker-1-j2-attempt-1"));
        assert_eq!(repair.head().unwrap(), tested.head);
        assert_eq!(
            review.head().unwrap(),
            tested.head,
            "the review's checkout is untouched"
        );
        let entries = rig.ws.registry().load(WARM_WORKTREES);
        assert_eq!(
            entries[&card.to_string_lossy().into_owned()].job_id.as_deref(),
            Some("j2"),
            "the card's worktree is recorded for the repair"
        );
        drop(review);
        drop(repair);
    }

    // `LeadSession` with `WarmWorktrees`: the lead's attempt got a warm worktree beside the card's (another
    // implementation of the card held it), so its session lives there; the repair is built in that same directory once the lead finished, on its own branch
    // at the tested head, instead of in the card's worktree that is free by then. A running holder, uncommitted work or
    // an unfinished lead keep the directory as it is and the repair goes where any attempt would; a directory that is
    // not one of the project's card worktrees is never looked at; one retention removed is made afresh in place.
    #[test]
    fn a_warm_lead_turn_is_built_in_the_warm_worktree_its_session_ran_in() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = warm.join("cards/run-1");
        let holder = rig
            .ws
            .prepare(&warm_job("j0", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(holder.path(), card);
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = first.path().to_path_buf();
        assert_eq!(lead, warm.join("cards/j1-attempt-1"));
        commit(&first, "feature.txt", "done\n");
        let tested = reference(&first.upload_bundle(&rig.art).unwrap());
        let repair = |id: &str| {
            let mut job = warm_job(id, "implement", 1);
            job.workspace.base_commit = Some(rig.repo.head().to_string());
            job.workspace.bundles = vec![tested.clone()];
            job
        };
        // Still running: never taken, and the repair goes where any attempt would (its own, the card's being held).
        let running = rig
            .ws
            .prepare_reusing(&repair("j2"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(running.path(), warm.join("cards/j2-attempt-1"));
        drop(running);
        drop(first);
        drop(holder);
        let now = kordlet_proc::clock::wall_us();
        for id in ["j0", "j1", "j2"] {
            rig.ws.finish(id, now);
        }
        // Finished, free and clean: the repair is built in the lead's directory, not in the card's (free by now).
        let resumed = rig
            .ws
            .prepare_reusing(&repair("j3"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead);
        assert_eq!(resumed.branch(), Some("codex/swarm-worker-1-j3-attempt-1"));
        assert_eq!(resumed.head().unwrap(), tested.head);
        let mirror = rig.dir.path().join("state/projects/demo/mirror.git");
        let kept = rig
            .ws
            .git()
            .git(&mirror, &["branch", "--list", "codex/swarm-worker-1-j1-attempt-1"])
            .unwrap();
        assert!(!kept.text().is_empty(), "the lead's branch stays");
        // While the repair holds it, another lead turn is never given it.
        let beside = rig
            .ws
            .prepare_reusing(&repair("j4"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(beside.path(), card, "the card's worktree, free and clean");
        drop(beside);
        std::fs::write(lead.join("unsaved.txt"), "mine\n").unwrap();
        drop(resumed);
        rig.ws.finish("j3", now);
        rig.ws.finish("j4", now);
        // Uncommitted work: kept as it is, never cleaned.
        let dirty = rig
            .ws
            .prepare_reusing(&repair("j5"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_ne!(dirty.path(), lead);
        assert_eq!(std::fs::read_to_string(lead.join("unsaved.txt")).unwrap(), "mine\n");
        drop(dirty);
        rig.ws.finish("j5", now);
        std::fs::remove_file(lead.join("unsaved.txt")).unwrap();
        // Not an attempt's card worktree of this project (another card's, a gate, another project's, outside the warm
        // trees): never looked at.
        for elsewhere in [
            warm.join("cards/run-2"),
            warm.join("gates/j1-attempt-1"),
            rig.dir.path().join("worktrees/.warm/other/cards/j1-attempt-1"),
            rig.dir.path().join("j1-attempt-1"),
        ] {
            let c = rig
                .ws
                .prepare_reusing(&repair("j6"), &project(&rig), &rig.art, Some(&elsewhere))
                .unwrap();
            assert_ne!(c.path(), elsewhere);
            assert!(c.path().starts_with(warm.join("cards")), "{:?}", c.path());
            drop(c);
            rig.ws.finish("j6", now);
        }
        // Gone (removed by retention): made afresh at the same path.
        let due = GcPolicy {
            job_retention_s: 0.0,
            owner_retention_s: 0.0,
            pressure: false,
            min_free_bytes: 0,
        };
        let report = rig.ws.gc(&due, now);
        assert!(report.removed.contains(&lead), "{report:?}");
        assert!(!lead.exists());
        let rebuilt = rig
            .ws
            .prepare_reusing(&repair("j7"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(rebuilt.path(), lead);
        assert_eq!(rebuilt.head().unwrap(), tested.head);
    }

    // Review of 8faa62e (Medium 2): a read-only agent stage's warm worktree (a review, a plan) is its own and nothing
    // resumes in it, so it is removed as soon as the stage finishes, ignored build output and all, once its branch is in
    // the enrolled repository; one holding uncommitted work is retained and listed instead. The card's implementation
    // worktree and the lead's own beside it keep their retention, and the lead's repair still resumes where its session
    // ran.
    #[test]
    fn a_read_only_stage_worktree_goes_when_it_finishes_and_the_lead_turn_still_resumes() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = warm.join("cards/run-1");
        let holder = rig
            .ws
            .prepare(&warm_job("j0", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(holder.path(), card);
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = first.path().to_path_buf();
        assert_eq!(lead, warm.join("cards/j1-attempt-1"));
        commit(&first, ".gitignore", "target/\n");
        commit(&first, "feature.txt", "done\n");
        let tested = reference(&first.upload_bundle(&rig.art).unwrap());
        drop(first);
        drop(holder);
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("j0", now);
        rig.ws.finish("j1", now);
        let at_checkpoint = |id: &str, stage: &str| {
            let mut job = warm_job(id, stage, 1);
            job.workspace.base_commit = Some(rig.repo.head().to_string());
            job.workspace.bundles = vec![tested.clone()];
            job
        };
        let in_repo = |branch: &str| {
            !rig.ws
                .git()
                .git(rig.repo.path(), &["branch", "--list", branch])
                .unwrap()
                .text()
                .is_empty()
        };
        // A review that builds: its output is ignored, so the worktree is clean, and it goes when the review finishes.
        let review = rig
            .ws
            .prepare(&at_checkpoint("r1", "review"), &project(&rig), &rig.art)
            .unwrap();
        let reviewed = review.path().to_path_buf();
        assert_eq!(reviewed, warm.join("cards/r1-attempt-1"));
        std::fs::create_dir_all(reviewed.join("target")).unwrap();
        std::fs::write(reviewed.join("target/build.bin"), vec![0u8; 4096]).unwrap();
        drop(review);
        let report = rig.ws.finish("r1", now);
        assert!(report.removed.contains(&reviewed), "{report:?}");
        assert!(!reviewed.exists());
        assert!(
            in_repo("codex/swarm-worker-1-r1-attempt-1"),
            "its branch is published first"
        );
        let entries = rig.ws.registry().load(WARM_WORKTREES);
        assert!(!entries.contains_key(&reviewed.to_string_lossy().into_owned()));
        assert!(card.is_dir() && lead.is_dir(), "implementations keep their retention");
        // A plan that left uncommitted work: retained and listed, never removed.
        let plan = rig
            .ws
            .prepare(&at_checkpoint("p1", "plan"), &project(&rig), &rig.art)
            .unwrap();
        let planned = plan.path().to_path_buf();
        assert_eq!(planned, warm.join("cards/p1-attempt-1"));
        std::fs::write(planned.join("notes.txt"), "mine\n").unwrap();
        drop(plan);
        let report = rig.ws.finish("p1", now);
        assert!(report.retained.contains(&planned), "{report:?}");
        assert_eq!(std::fs::read_to_string(planned.join("notes.txt")).unwrap(), "mine\n");
        assert!(
            rig.ws
                .dispositions()
                .iter()
                .any(|d| d.path == planned && d.registry == "warm")
        );
        // The lead's repair resumes in the lead's directory, untouched by the read-only stages that came and went.
        let repair = rig
            .ws
            .prepare_reusing(&at_checkpoint("j2", "implement"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(repair.path(), lead);
        assert_eq!(repair.head().unwrap(), tested.head);
    }

    // Review of 0dfad24 (Low 7): a lead turn is built in a warm attempt directory only when its entry names the same
    // card; and when the directory is taken again, a branch of the earlier attempt that could not yet be put into the
    // enrolled repository is kept on the entry and published with the next one, never forgotten.
    #[test]
    fn a_warm_lead_turn_takes_only_its_own_cards_directory_and_keeps_an_unpublished_branch() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = warm.join("cards/run-1");
        let holder = rig
            .ws
            .prepare(&warm_job("j0", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(holder.path(), card);
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let lead = first.path().to_path_buf();
        assert_eq!(lead, warm.join("cards/j1-attempt-1"));
        commit(&first, "feature.txt", "done\n");
        let tested = reference(&first.upload_bundle(&rig.art).unwrap());
        drop(first);
        drop(holder);
        // The enrolled repository refuses the lead's branch for now (its ref is locked).
        let earlier = "codex/swarm-worker-1-j1-attempt-1";
        let refs = rig.repo.path().join(".git/refs/heads/codex");
        std::fs::create_dir_all(&refs).unwrap();
        let ref_lock = refs.join("swarm-worker-1-j1-attempt-1.lock");
        std::fs::write(&ref_lock, "").unwrap();
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("j0", now);
        let report = rig.ws.finish("j1", now);
        assert_eq!(report.unpublished, vec![earlier.to_string()]);
        let in_repo = |branch: &str| {
            !rig.ws
                .git()
                .git(rig.repo.path(), &["branch", "--list", branch])
                .unwrap()
                .text()
                .is_empty()
        };
        assert!(!in_repo(earlier));
        let repair = |id: &str| {
            let mut job = warm_job(id, "implement", 1);
            job.workspace.base_commit = Some(rig.repo.head().to_string());
            job.workspace.bundles = vec![tested.clone()];
            job
        };
        // Another card's lead turn naming this directory: never given it.
        let other = JobSpec {
            run_id: "run-2".into(),
            ..warm_job("j2", "implement", 1)
        };
        let elsewhere = rig
            .ws
            .prepare_reusing(&other, &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(elsewhere.path(), warm.join("cards/run-2"));
        drop(elsewhere);
        rig.ws.finish("j2", now);
        // The same card's: built there, and the earlier branch stays owed.
        let resumed = rig
            .ws
            .prepare_reusing(&repair("j3"), &project(&rig), &rig.art, Some(&lead))
            .unwrap();
        assert_eq!(resumed.path(), lead);
        assert_eq!(resumed.branch(), Some("codex/swarm-worker-1-j3-attempt-1"));
        drop(resumed);
        std::fs::remove_file(&ref_lock).unwrap();
        let report = rig.ws.finish("j3", now);
        assert!(report.unpublished.is_empty(), "{report:?}");
        assert!(
            in_repo(earlier),
            "the earlier attempt's branch is published with the next one"
        );
        assert!(in_repo("codex/swarm-worker-1-j3-attempt-1"));
        let entry = rig.ws.registry().load(WARM_WORKTREES)[&lead.to_string_lossy().into_owned()].clone();
        assert!(!entry.extra.contains_key("unpublished") && !entry.extra.contains_key("pending_branches"));
        assert_eq!(
            entry.extra.get("run_id").and_then(serde_json::Value::as_str),
            Some("run-1")
        );
    }

    // Review of 670a087: any mirror error falls back to v1's checkout for that attempt. A failing fetch leaves a healthy
    // mirror as it is; a mirror Git can no longer read is moved aside (kept), and its next use makes it afresh. The
    // card worktree of the old mirror is kept, untouched, and the attempt gets a worktree of its own.
    #[test]
    fn a_mirror_error_falls_back_to_v1_and_a_corrupt_mirror_is_made_again_on_its_next_use() {
        let rig = rig(false);
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let projects = rig.dir.path().join("state/projects/demo");
        let mirror = projects.join("mirror.git");
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card = first.path().to_path_buf();
        assert_eq!(card, warm.join("cards/run-1"));
        std::fs::write(card.join("work.txt"), "kept\n").unwrap();
        drop(first);
        let v1 = |id: &str| rig.dir.path().join(format!("worktrees/demo/run-1/{id}-attempt-1"));
        // A fetch that fails (the mirror may not fetch from a local path) on a base the mirror lacks: v1's checkout, and
        // the healthy mirror kept.
        rig.ws
            .git()
            .git(rig.repo.path(), &["commit", "-q", "--allow-empty", "-m", "moves"])
            .unwrap();
        let moved = rig
            .ws
            .git()
            .git(rig.repo.path(), &["rev-parse", "HEAD"])
            .unwrap()
            .text()
            .to_string();
        let refuse = |on: bool| {
            let args: &[&str] = if on {
                &["config", "protocol.file.allow", "never"]
            } else {
                &["config", "--unset", "protocol.file.allow"]
            };
            rig.ws.git().git(&mirror, args).unwrap();
        };
        refuse(true);
        let fetch_failed = rig
            .ws
            .prepare(&warm_job("j2", "review", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(fetch_failed.path(), v1("j2"));
        assert_eq!(fetch_failed.head().unwrap(), moved);
        drop(fetch_failed);
        assert!(mirror.join("HEAD").is_file(), "a healthy mirror stays");
        refuse(false);
        // Corrupt: v1's checkout, and the mirror is moved aside, not deleted.
        std::fs::remove_dir_all(mirror.join("objects")).unwrap();
        let corrupt = rig
            .ws
            .prepare(&warm_job("j3", "review", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(corrupt.path(), v1("j3"));
        drop(corrupt);
        assert!(!mirror.exists());
        let aside: Vec<String> = std::fs::read_dir(&projects)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("mirror.git.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1, "kept beside it");
        // Its next use makes a fresh mirror; the old mirror's card worktree is left as it is.
        let fresh = rig
            .ws
            .prepare(&warm_job("j4", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert!(mirror.join("HEAD").is_file());
        assert_eq!(fresh.path(), warm.join("cards/j4-attempt-1"));
        assert_eq!(fresh.head().unwrap(), moved);
        assert_eq!(std::fs::read_to_string(card.join("work.txt")).unwrap(), "kept\n");
    }

    // Review of 69f7725 (Medium 2): a corrupt mirror is not moved aside while another attempt's warm worktree of it is
    // in use (its worktree points into the mirror); the failing attempt falls back to v1, and the mirror is moved
    // aside on a failure once none is.
    #[test]
    fn a_corrupt_mirror_stays_while_a_warm_worktree_of_it_is_in_use() {
        let rig = rig(false);
        let projects = rig.dir.path().join("state/projects/demo");
        let mirror = projects.join("mirror.git");
        let first = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        std::fs::remove_dir_all(mirror.join("objects")).unwrap();
        let v1 = |id: &str| rig.dir.path().join(format!("worktrees/demo/run-1/{id}-attempt-1"));
        let beside = rig
            .ws
            .prepare(&warm_job("j2", "review", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(beside.path(), v1("j2"));
        drop(beside);
        assert!(mirror.is_dir(), "kept while the card's attempt holds its worktree");
        drop(first);
        let after = rig
            .ws
            .prepare(&warm_job("j3", "review", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(after.path(), v1("j3"));
        assert!(!mirror.exists(), "moved aside once nothing uses it");
    }

    // P4-13: warm worktrees follow the checkout retention: a finished, clean card goes after the window, a dirty one
    // stays listed; under the disk floor (`min_free_disk_gb`) the governor evicts finished trees and names the numbers
    // when the node stays short; with room the pool is refilled. Without the flag nothing of it exists: the checkout,
    // the state directory and the retention pass are v1's.
    #[test]
    fn warm_trees_follow_retention_and_the_disk_floor_and_without_the_flag_nothing_of_them_exists() {
        let mut rig = rig(false);
        let v1 = rig
            .ws
            .prepare(&job("v", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert!(v1.path().ends_with("demo/run-1/v-attempt-1"));
        drop(v1);
        let now = kordlet_proc::clock::wall_us();
        let hours = |h: i64| TsUs(now.0 + h * 3_600_000_000);
        let policy = GcPolicy::from_config(rig.ws.config(), false);
        rig.ws.finish("v", now);
        rig.ws.gc(&policy, hours(1));
        let state = rig.dir.path().join("state");
        assert!(!rig.dir.path().join("worktrees/.warm").exists());
        assert!(!state.join("projects").exists());
        assert!(!state.join(WARM_WORKTREES).exists());

        let card = {
            let c = rig
                .ws
                .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
                .unwrap();
            c.path().to_path_buf()
        };
        rig.ws.finish("j1", now);
        let report = rig.ws.gc(&policy, hours(1));
        assert!(card.is_dir() && report.removed.is_empty(), "{report:?}");
        let pool = rig.dir.path().join("worktrees/.warm/demo/pool");
        let room = super::super::retention::free_bytes(rig.dir.path()).is_some_and(|f| f >= rig.ws.cfg.min_free_bytes);
        if room {
            assert_eq!(
                std::fs::read_dir(&pool)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|e| e.path().join(".git").exists())
                    .count(),
                2,
                "refilled"
            );
        }
        let report = rig.ws.gc(&policy, hours(73));
        assert!(report.removed.contains(&card), "{report:?}");
        assert!(!card.exists());
        assert!(
            rig.ws
                .registry()
                .load(WARM_WORKTREES)
                .keys()
                .all(|k| *k != card.to_string_lossy())
        );

        // Under the floor: the finished card is evicted at once, a running one is not, and the shortfall is named.
        let done = {
            let c = rig
                .ws
                .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
                .unwrap();
            c.path().to_path_buf()
        };
        rig.ws.finish("j2", now);
        let other_card = JobSpec {
            run_id: "run-2".into(),
            ..warm_job("j3", "review", 1)
        };
        let running = rig.ws.prepare(&other_card, &project(&rig), &rig.art).unwrap();
        assert_ne!(running.path(), done);
        rig.ws.cfg.min_free_bytes = u64::MAX / 4;
        let report = rig.ws.gc(&GcPolicy::from_config(rig.ws.config(), false), hours(2));
        assert!(report.removed.contains(&done), "{report:?}");
        assert!(running.path().is_dir());
        assert!(
            report
                .disk_low
                .as_deref()
                .is_some_and(|d| d.starts_with("capacity.disk_low")),
            "{report:?}"
        );
        drop(running);
    }

    // O-6: under the disk floor the governor never evicts a finished warm worktree whose branch is still owed to the
    // enrolled repository: it publishes it first, and while it cannot, keeps the worktree and its entry (the one
    // record that retries the publish) and names the branch. Before, it removed both, and the branch was never
    // published.
    #[test]
    fn the_disk_governor_publishes_an_owed_branch_before_it_evicts_its_worktree() {
        let mut rig = rig(false);
        let job = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card = job.path().to_path_buf();
        commit(&job, "feature.txt", "done\n");
        drop(job);
        // The enrolled repository refuses the branch for now (its ref is locked).
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let refs = rig.repo.path().join(".git/refs/heads/codex");
        std::fs::create_dir_all(&refs).unwrap();
        let ref_lock = refs.join("swarm-worker-1-j1-attempt-1.lock");
        std::fs::write(&ref_lock, "").unwrap();
        let now = kordlet_proc::clock::wall_us();
        let report = rig.ws.finish("j1", now);
        assert_eq!(report.unpublished, vec![branch.to_string()]);
        // Under the floor, inside its retention: the governor's to act on.
        rig.ws.cfg.min_free_bytes = u64::MAX / 4;
        let later = TsUs(now.0 + 3_600_000_000);
        let report = rig.ws.gc(&GcPolicy::from_config(rig.ws.config(), false), later);
        assert!(!report.removed.contains(&card), "{report:?}");
        assert!(card.is_dir());
        assert!(report.unpublished.contains(&branch.to_string()), "{report:?}");
        assert!(
            rig.ws
                .registry()
                .load(WARM_WORKTREES)
                .contains_key(&card.to_string_lossy().into_owned()),
            "the entry that retries the publish stays"
        );
        // The repository takes it again: published, then evicted.
        std::fs::remove_file(&ref_lock).unwrap();
        let report = rig.ws.gc(&GcPolicy::from_config(rig.ws.config(), false), later);
        assert!(report.removed.contains(&card), "{report:?}");
        assert!(
            !rig.ws
                .git()
                .git(rig.repo.path(), &["branch", "--list", branch])
                .unwrap()
                .text()
                .is_empty(),
            "the branch reached the enrolled repository first"
        );
    }

    /// A finished warm implementation whose branch the enrolled repository refuses (its ref locked) and the time it
    /// finished.
    fn refused_warm_branch(rig: &Rig) -> (PathBuf, PathBuf, TsUs) {
        let job = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(rig), &rig.art)
            .unwrap();
        let card = job.path().to_path_buf();
        commit(&job, "feature.txt", "done\n");
        drop(job);
        let refs = rig.repo.path().join(".git/refs/heads/codex");
        std::fs::create_dir_all(&refs).unwrap();
        let ref_lock = refs.join("swarm-worker-1-j1-attempt-1.lock");
        std::fs::write(&ref_lock, "").unwrap();
        let now = kordlet_proc::clock::wall_us();
        assert_eq!(rig.ws.finish("j1", now).unpublished.len(), 1);
        (card, ref_lock, now)
    }

    // REVIEW-FIXES-02: a branch the enrolled repository keeps refusing (here a locked ref; live, the owner has that
    // branch checked out) pinned its warm worktree forever, and under the floor the node stayed `capacity.disk_low`.
    // Now, after the passes and the grace, the branch's own commits are bundled into the worker's state, the report
    // names the bundle, and the worktree is evicted; the branch also stays in the project's mirror.
    #[test]
    fn a_branch_the_enrolled_repository_keeps_refusing_is_bundled_and_its_worktree_evicted() {
        let mut rig = rig(false);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let (card, _lock, now) = refused_warm_branch(&rig);
        rig.ws.cfg.min_free_bytes = u64::MAX / 4;
        let policy = GcPolicy::from_config(rig.ws.config(), false);
        let at = |minutes: i64| TsUs(now.0 + minutes * 60_000_000);
        // Passes inside the hour: named, kept.
        for minutes in [10, 20, 30, 60] {
            let report = rig.ws.gc(&policy, at(minutes));
            assert!(report.bundled.is_empty() && card.is_dir(), "{report:?}");
            assert_eq!(report.unpublished, vec![branch.to_string()]);
        }
        // An hour after the first refusal: bundled, then evicted.
        let report = rig.ws.gc(&policy, at(75));
        assert_eq!(report.bundled.len(), 1, "{report:?}");
        assert!(report.unpublished.is_empty(), "{report:?}");
        assert!(report.removed.contains(&card), "{report:?}");
        let (named, bundle) = &report.bundled[0];
        assert_eq!(named, branch);
        assert!(bundle.starts_with(rig.ws.cfg.state.join("unpublished-branches").join("demo")));
        let git = rig.ws.git();
        let file = bundle.to_string_lossy().into_owned();
        assert!(git.try_git(rig.repo.path(), &["bundle", "verify", &file]).unwrap().ok());
        let heads = git.git(rig.repo.path(), &["bundle", "list-heads", &file]).unwrap();
        assert!(
            heads.text().contains(&format!("refs/heads/{branch}")),
            "{}",
            heads.text()
        );
        assert!(
            !rig.ws
                .registry()
                .load(WARM_WORKTREES)
                .contains_key(&card.to_string_lossy().into_owned())
        );
        let mirror = rig.ws.cfg.state.join("projects/demo/mirror.git");
        assert!(
            git.try_git(&mirror, &["rev-parse", "--verify", &format!("refs/heads/{branch}")])
                .unwrap()
                .ok(),
            "the branch stays in the mirror"
        );
    }

    // REVIEW-FIXES-03 (Medium 1): an enrolled repository missing for a moment (a disk not mounted, a checkout being
    // moved) had the branch bundled at the first pass and its worktree removed. Now "gone" waits over passes of its
    // own (those that found the repository refusing do not count): the branch is named and kept while the repository
    // is missing, and goes into it once it is back, with nothing bundled.
    #[test]
    fn an_enrolled_repository_missing_for_a_moment_keeps_the_branch_and_publishes_it_when_it_is_back() {
        let rig = rig(false);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let (card, lock, now) = refused_warm_branch(&rig);
        let mut policy = GcPolicy::from_config(rig.ws.config(), true);
        policy.pressure = true;
        let at = |minutes: i64| TsUs(now.0 + minutes * 60_000_000);
        // Refused for most of an hour first.
        for minutes in [10, 20, 60] {
            let report = rig.ws.gc(&policy, at(minutes));
            assert!(report.bundled.is_empty() && card.is_dir(), "{report:?}");
        }
        let moved = rig.dir.path().join("src-unmounted");
        std::fs::rename(rig.repo.path(), &moved).unwrap();
        let report = rig.ws.gc(&policy, at(80));
        assert!(report.bundled.is_empty() && card.is_dir(), "{report:?}");
        assert_eq!(report.unpublished, vec![branch.to_string()]);
        std::fs::remove_file(moved.join(".git/refs/heads/codex").join(lock.file_name().unwrap())).unwrap();
        std::fs::rename(&moved, rig.repo.path()).unwrap();
        let report = rig.ws.gc(&policy, at(81));
        assert!(report.bundled.is_empty() && report.unpublished.is_empty(), "{report:?}");
        let heads = rig
            .ws
            .git()
            .git(rig.repo.path(), &["branch", "--list", branch])
            .unwrap();
        assert!(!heads.text().is_empty(), "the branch is in the enrolled repository");
        assert!(!rig.ws.cfg.state.join(super::super::pool::UNPUBLISHED_DIR).exists());
    }

    // REVIEW-FIXES-03 (Medium 1): once the enrolled repository has stayed gone over two passes ten minutes apart, the
    // branch's whole history is bundled (nothing of it can be assumed to be anywhere else) and its worktree goes; the
    // bundle is listed, and once the repository is back the next pass puts the branch into it and drops the bundle.
    #[test]
    fn a_branch_whose_enrolled_repository_stays_gone_is_bundled_whole_and_published_when_it_is_back() {
        let rig = rig(false);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let (card, lock, now) = refused_warm_branch(&rig);
        let mut policy = GcPolicy::from_config(rig.ws.config(), true);
        policy.pressure = true;
        let at = |seconds: i64| TsUs(now.0 + seconds * 1_000_000);
        let moved = rig.dir.path().join("src-moved");
        std::fs::rename(rig.repo.path(), &moved).unwrap();
        for seconds in [1, 300] {
            let report = rig.ws.gc(&policy, at(seconds));
            assert!(report.bundled.is_empty() && card.is_dir(), "{report:?}");
            assert_eq!(report.unpublished, vec![branch.to_string()]);
        }
        let report = rig.ws.gc(&policy, at(660));
        assert_eq!(report.bundled.len(), 1, "{report:?}");
        assert!(report.removed.contains(&card), "{report:?}");
        let bundle = report.bundled[0].1.clone();
        // The whole history: it verifies in an empty repository, which has no commit at all.
        let empty = rig.dir.path().join("empty");
        let git = rig.ws.git();
        git.git(rig.dir.path(), &["init", "-q", &path_arg(&empty)]).unwrap();
        assert!(
            git.try_git(&empty, &["bundle", "verify", &path_arg(&bundle)])
                .unwrap()
                .ok()
        );
        let listed = rig.ws.registry().load(super::super::pool::BUNDLED_BRANCHES);
        assert_eq!(listed.len(), 1);
        // Still gone: listed and named every pass.
        let report = rig.ws.gc(&policy, at(1_000));
        assert_eq!(report.bundled, vec![(branch.to_string(), bundle.clone())]);
        // Back, and taking the branch: published at the next try, the bundle dropped.
        std::fs::remove_file(moved.join(".git/refs/heads/codex").join(lock.file_name().unwrap())).unwrap();
        std::fs::rename(&moved, rig.repo.path()).unwrap();
        let report = rig.ws.gc(&policy, at(1_400));
        assert!(report.bundled.is_empty(), "{report:?}");
        assert!(!bundle.exists());
        assert!(rig.ws.registry().load(super::super::pool::BUNDLED_BRANCHES).is_empty());
        let heads = git.git(rig.repo.path(), &["branch", "--list", branch]).unwrap();
        assert!(!heads.text().is_empty(), "the branch is in the enrolled repository");
    }

    // REVIEW-FIXES-03 (Medium 1): a bundled branch was never published again (the list of bundled branches was
    // written on the worktree's entry, which went with the worktree, and nothing read it). Now each pass tries it, at
    // most every five minutes, from the mirror or, once the mirror lost it, from the bundle.
    #[test]
    fn a_bundled_branch_is_published_from_its_bundle_once_the_enrolled_repository_takes_it() {
        let mut rig = rig(false);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let (_card, lock, now) = refused_warm_branch(&rig);
        rig.ws.cfg.min_free_bytes = u64::MAX / 4;
        let policy = GcPolicy::from_config(rig.ws.config(), false);
        let at = |minutes: i64| TsUs(now.0 + minutes * 60_000_000);
        let git = rig.ws.git();
        let mirror = rig.ws.cfg.state.join("projects/demo/mirror.git");
        let tip = git
            .git(&mirror, &["rev-parse", &format!("refs/heads/{branch}")])
            .unwrap()
            .text()
            .to_string();
        for minutes in [10, 20, 75] {
            rig.ws.gc(&policy, at(minutes));
        }
        let listed = rig.ws.registry().load(super::super::pool::BUNDLED_BRANCHES);
        assert_eq!(listed.len(), 1, "{listed:?}");
        let bundle = PathBuf::from(listed.keys().next().unwrap());
        // Tried again and refused: named, its wait recorded.
        let report = rig.ws.gc(&policy, at(80));
        assert_eq!(report.bundled, vec![(branch.to_string(), bundle.clone())]);
        // The mirror loses the branch; the owner releases it. Within five minutes of the last try: not tried yet.
        git.git(&mirror, &["update-ref", "-d", &format!("refs/heads/{branch}")])
            .unwrap();
        std::fs::remove_file(&lock).unwrap();
        let report = rig.ws.gc(&policy, at(83));
        assert_eq!(report.bundled.len(), 1, "{report:?}");
        let report = rig.ws.gc(&policy, at(86));
        assert!(report.bundled.is_empty(), "{report:?}");
        let published = git
            .git(rig.repo.path(), &["rev-parse", &format!("refs/heads/{branch}")])
            .unwrap();
        assert_eq!(published.text(), tip, "published from the bundle");
        assert!(!bundle.exists());
    }

    // REVIEW-FIXES-03 (Low 3): the bundle left out the commits on the mirror's remote-tracking branches, which the
    // enrolled repository may no longer have (the owner deleted an earlier attempt's branch after the mirror fetched
    // it), and a file already at the bundle's name was taken for it. Now only what the enrolled repository has at the
    // moment is left out, and a bundle is named only once Git verified it.
    #[test]
    fn a_bundle_holds_every_commit_the_enrolled_repository_lacks_whatever_the_mirror_fetched() {
        let mut rig = rig(false);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        let (_card, _lock, now) = refused_warm_branch(&rig);
        rig.ws.cfg.min_free_bytes = u64::MAX / 4;
        let git = rig.ws.git();
        let mirror = rig.ws.cfg.state.join("projects/demo/mirror.git");
        // The mirror once fetched a branch of the enrolled repository holding the attempt's commits; it is gone there.
        let tip = git
            .git(&mirror, &["rev-parse", &format!("refs/heads/{branch}")])
            .unwrap()
            .text()
            .to_string();
        git.git(&mirror, &["update-ref", "refs/remotes/origin/deleted-by-owner", &tip])
            .unwrap();
        let policy = GcPolicy::from_config(rig.ws.config(), false);
        let at = |minutes: i64| TsUs(now.0 + minutes * 60_000_000);
        for minutes in [10, 20] {
            rig.ws.gc(&policy, at(minutes));
        }
        // A file left at the bundle's name (a crash mid-write) is not taken for the bundle.
        let dir = rig.ws.cfg.state.join(super::super::pool::UNPUBLISHED_DIR).join("demo");
        std::fs::create_dir_all(&dir).unwrap();
        let named = dir.join(format!("codex__swarm-worker-1-j1-attempt-1-{}.bundle", &tip[..12]));
        std::fs::write(&named, "not a bundle").unwrap();
        let report = rig.ws.gc(&policy, at(75));
        assert_eq!(report.bundled.len(), 1, "{report:?}");
        assert_eq!(report.bundled[0].1, named);
        // The enrolled repository can take the branch from the bundle alone.
        let bundle = path_arg(&report.bundled[0].1);
        assert!(
            git.try_git(rig.repo.path(), &["bundle", "verify", &bundle])
                .unwrap()
                .ok()
        );
        git.git(
            rig.repo.path(),
            &[
                "fetch",
                "-q",
                &bundle,
                &format!("refs/heads/{branch}:refs/heads/from-bundle"),
            ],
        )
        .unwrap();
        let fetched = git
            .git(rig.repo.path(), &["rev-parse", "refs/heads/from-bundle"])
            .unwrap();
        assert_eq!(fetched.text(), tip);
    }

    // REVIEW-FIXES-03 (Medium 1): the failed passes counted for an earlier attempt stayed on the entry when the card's
    // worktree was taken again, so the next attempt's branch could be bundled on its first refusal.
    #[test]
    fn taking_a_warm_worktree_again_starts_its_failed_publish_count_afresh() {
        let rig = rig(false);
        let (card, _lock, now) = refused_warm_branch(&rig);
        let mut policy = GcPolicy::from_config(rig.ws.config(), true);
        policy.pressure = true;
        rig.ws.gc(&policy, TsUs(now.0 + 1_000_000));
        let key = card.to_string_lossy().into_owned();
        let entry = rig.ws.registry().load(WARM_WORKTREES)[&key].clone();
        assert_eq!(entry.extra.get("publish_failures"), Some(&serde_json::json!(1)));
        let again = rig
            .ws
            .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        assert_eq!(again.path(), card);
        drop(again);
        let entry = rig.ws.registry().load(WARM_WORKTREES)[&key].clone();
        assert!(
            !entry.extra.contains_key("publish_failures") && !entry.extra.contains_key("publish_failing_since"),
            "{entry:?}"
        );
        assert_eq!(
            entry.extra.get("pending_branches"),
            Some(&serde_json::json!(["codex/swarm-worker-1-j1-attempt-1"]))
        );
    }

    // REVIEW-FIXES-03 (Low 5): retention removed a clean warm worktree whatever its HEAD, so a commit made on a
    // detached HEAD (named by nothing else) went with it. A worktree not on its entry's branch is retained instead.
    #[test]
    fn a_warm_worktree_off_its_branch_is_retained_not_removed() {
        let rig = rig(false);
        let job = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card = job.path().to_path_buf();
        commit(&job, "feature.txt", "done\n");
        job.git.git(&card, &["checkout", "-q", "--detach"]).unwrap();
        commit(&job, "only-here.txt", "detached\n");
        drop(job);
        let now = kordlet_proc::clock::wall_us();
        assert!(rig.ws.finish("j1", now).unpublished.is_empty());
        let mut policy = GcPolicy::from_config(rig.ws.config(), true);
        policy.pressure = true;
        let report = rig.ws.gc(&policy, TsUs(now.0 + 1));
        assert!(!report.removed.contains(&card), "{report:?}");
        assert!(report.retained.contains(&card), "{report:?}");
        assert!(card.is_dir());
    }

    #[test]
    fn disk_pressure_removes_only_finished_checkouts_and_names_the_numbers_when_it_stays_low() {
        let rig = rig(false);
        for id in ["f", "u"] {
            let step = rig
                .ws
                .prepare(&job(id, "implement", 1), &project(&rig), &rig.art)
                .unwrap();
            drop(step);
        }
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("f", now);
        let mut policy = GcPolicy::from_config(rig.ws.config(), true);
        policy.min_free_bytes = u64::MAX;
        let report = rig.ws.gc(&policy, now);
        assert_eq!(
            report.removed.len(),
            1,
            "the unfinished checkout may belong to a running job"
        );
        assert!(rig.dir.path().join("worktrees/demo/run-1/u-attempt-1").is_dir());
        // The claim floor is the fixed 5 GiB; a machine with less than that free is refused with numbers.
        if let Err(low) = rig.ws.relieve_disk_pressure(now) {
            assert_eq!(code(&low), "capacity.disk_low");
            assert_eq!(low.params["floor_bytes"], super::super::retention::CLAIM_FLOOR_BYTES);
        }
    }

    // DISK-PASS-01: under the pressure point a pass ran before every claim, and walking a warm Rust worktree took
    // minutes each time; it now runs at most once every five minutes, and the claim floor is checked in between.
    #[test]
    fn the_pressure_pass_before_a_claim_runs_at_most_once_every_five_minutes() {
        let mut rig = rig(false);
        rig.ws.cfg.min_free_bytes = u64::MAX;
        let path = |id: &str| rig.dir.path().join(format!("worktrees/demo/run-1/{id}-attempt-1"));
        for id in ["f", "g"] {
            drop(
                rig.ws
                    .prepare(&job(id, "implement", 1), &project(&rig), &rig.art)
                    .unwrap(),
            );
        }
        let now = kordlet_proc::clock::wall_us();
        rig.ws.finish("f", now);
        let _ = rig.ws.relieve_disk_pressure(now);
        assert!(!path("f").exists(), "the first pass removes the finished checkout");
        rig.ws.finish("g", now);
        let _ = rig.ws.relieve_disk_pressure(TsUs(now.0 + 1_000_000));
        assert!(path("g").is_dir(), "no second pass within five minutes");
        let _ = rig
            .ws
            .relieve_disk_pressure(TsUs(now.0 + super::super::retention::PRESSURE_PASS_EVERY_US));
        assert!(!path("g").exists(), "the next pass, five minutes on");
    }

    #[test]
    fn source_sync_fetches_only_the_enrolled_branch_and_keeps_the_pinned_base() {
        let mut rig = rig(true);
        let old = rig.repo.head().to_string();
        let moved = rig
            .repo
            .advance_destination(
                None,
                &BTreeMap::from([("n.txt".to_string(), "n\n".to_string())]),
                "move",
            )
            .unwrap();
        let mut enrolled = project(&rig);
        enrolled.github_repo = Some("acme/demo".into());
        enrolled.source_sync = Some(SourceSyncSpec {
            remote: None,
            branches: vec!["main".into()],
            default_branch: None,
        });
        let context = SourceContext {
            github_repo: "acme/demo".into(),
            branch: "main".into(),
        };
        // A planner with no pin starts at the head of the enrolled branch.
        let mut plan = job("s1", "plan", 1);
        plan.workspace.source_context = Some(context.clone());
        let planner = rig.ws.prepare(&plan, &enrolled, &rig.art).unwrap();
        assert_eq!(planner.base(), moved);
        let branch_head = |rig: &Rig| {
            rig.ws
                .git()
                .git(rig.repo.path(), &["rev-parse", "refs/heads/main"])
                .unwrap()
                .text()
                .to_string()
        };
        // An owner's own checkout keeps its branch where it is.
        assert_eq!(branch_head(&rig), old);
        // A worker-private managed clone's branch follows the fetched head, so the mirror's `origin/main` is current.
        let mut managed = enrolled.clone();
        managed.managed = true;
        let mut again = job("s1b", "plan", 1);
        again.workspace.source_context = Some(context.clone());
        drop(rig.ws.prepare(&again, &managed, &rig.art).unwrap());
        assert_eq!(branch_head(&rig), old, "no ownership marker, no change");
        std::fs::write(
            rig.repo.path().join(".git").join(super::super::sync::OWNER_MARKER),
            r#"{"project":"demo","github_repo":"acme/demo"}"#,
        )
        .unwrap();
        let mut third = job("s1c", "plan", 1);
        third.workspace.source_context = Some(context.clone());
        drop(rig.ws.prepare(&third, &managed, &rig.art).unwrap());
        assert_eq!(branch_head(&rig), moved);
        // A sync that fetched a head the branch already holds (another job's newer sync came first) never moves it
        // back.
        let git = rig.ws.git();
        let newer = git
            .git(
                rig.repo.path(),
                &["commit-tree", "-p", &moved, "-m", "newer", &format!("{moved}^{{tree}}")],
            )
            .unwrap()
            .text()
            .to_string();
        git.git(rig.repo.path(), &["update-ref", "refs/heads/main", &newer])
            .unwrap();
        let mut fourth = job("s1d", "plan", 1);
        fourth.workspace.source_context = Some(context.clone());
        drop(rig.ws.prepare(&fourth, &managed, &rig.art).unwrap());
        assert_eq!(branch_head(&rig), newer);
        // A marker for another repository is not ours for this one.
        git.git(rig.repo.path(), &["update-ref", "refs/heads/main", &old])
            .unwrap();
        std::fs::write(
            rig.repo.path().join(".git").join(super::super::sync::OWNER_MARKER),
            r#"{"project":"demo","github_repo":"acme/other"}"#,
        )
        .unwrap();
        let mut fifth = job("s1e", "plan", 1);
        fifth.workspace.source_context = Some(context.clone());
        drop(rig.ws.prepare(&fifth, &managed, &rig.art).unwrap());
        assert_eq!(branch_head(&rig), old);
        // A later stage keeps the planner's pin even though the branch moved on.
        let mut implement = job("s2", "implement", 1);
        implement.workspace.source_context = Some(context.clone());
        implement.workspace.base_commit = Some(old.clone());
        assert_eq!(rig.ws.prepare(&implement, &enrolled, &rig.art).unwrap().base(), old);
        // It cannot start without the pin, and a pin outside the branch is refused.
        let mut unpinned = job("s3", "implement", 1);
        unpinned.workspace.source_context = Some(context.clone());
        assert_eq!(
            code(&rig.ws.prepare(&unpinned, &enrolled, &rig.art).unwrap_err()),
            "integrity.reference_mismatch"
        );
        let mut foreign = job("s4", "implement", 1);
        foreign.workspace.source_context = Some(context);
        foreign.workspace.base_commit = Some("1".repeat(40));
        assert!(rig.ws.prepare(&foreign, &enrolled, &rig.art).is_err());
        // An enrollment without source sync refuses a job that carries one, and the reverse.
        let mut plain = job("s5", "plan", 1);
        plain.workspace.source_context = Some(SourceContext {
            github_repo: "acme/demo".into(),
            branch: "main".into(),
        });
        assert!(rig.ws.prepare(&plain, &project(&rig), &rig.art).is_err());
        assert!(rig.ws.prepare(&job("s6", "plan", 1), &enrolled, &rig.art).is_err());
        drop(planner);
    }

    #[test]
    fn the_atlas_observation_lists_the_root_and_each_top_level_directory_with_its_tree_hash() {
        let rig = rig(false);
        let root = rig.repo.path();
        let git = rig.ws.git();
        std::fs::create_dir_all(root.join("src/export")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(root.join("src/export/csv.rs"), "\n").unwrap();
        git.git(root, &["add", "-A"]).unwrap();
        git.git(root, &["commit", "-q", "-m", "src"]).unwrap();
        let head = git.git(root, &["rev-parse", "HEAD"]).unwrap().text().to_string();
        let seen = git.atlas(root, &head).unwrap();
        assert_eq!(seen["head"], head);
        let subtrees = seen["subtrees"].as_array().unwrap();
        assert_eq!(subtrees[0]["path"], ".");
        assert_eq!(subtrees[0]["entries"], serde_json::json!(["README.md", "src/"]));
        assert_eq!(subtrees[1]["path"], "src");
        assert_eq!(subtrees[1]["entries"], serde_json::json!(["export/", "lib.rs"]));
        let src_tree = git.git(root, &["rev-parse", "HEAD:src"]).unwrap().text().to_string();
        assert_eq!(subtrees[1]["tree"], src_tree);
        assert!(git.atlas(root, "HEAD").is_err(), "a revision, never a name");
    }

    // ------------------------------------------------------------------------------------- WORKTREE-CLEANUP-01

    fn cleanup_policy(dry_run: bool) -> super::super::retention::CleanupPolicy {
        super::super::retention::CleanupPolicy {
            dry_run,
            orphan_ceiling_s: 14.0 * 86_400.0,
            saved_work_s: 30.0 * 86_400.0,
            max_saved_work_bytes: super::super::retention::MAX_SAVED_WORK_BYTES,
        }
    }

    fn states(
        pairs: &[(&str, super::super::retention::RunState)],
    ) -> BTreeMap<String, super::super::retention::RunState> {
        pairs.iter().map(|(run, state)| (run.to_string(), *state)).collect()
    }

    fn in_mirror(rig: &Rig, branch: &str) -> bool {
        let mirror = rig.dir.path().join("state/projects/demo/mirror.git");
        !rig.ws
            .git()
            .git(&mirror, &["branch", "--list", branch])
            .unwrap()
            .text()
            .is_empty()
    }

    fn later(now: TsUs, days: i64) -> TsUs {
        TsUs(now.0 + days * 86_400 * 1_000_000)
    }

    /// An hour on: past the grace a worktree gets after a step let go of it.
    fn soon(now: TsUs) -> TsUs {
        TsUs(now.0 + 3_600 * 1_000_000)
    }

    // A run that ended loses everything the worker kept for it: its warm card worktree (whose uncommitted work is saved
    // as a patch first, installed dependencies left out), its v1 job worktree, their registry entries and lock files,
    // its run directory and its attempt branch in the project's mirror, which the enrolled repository has. A run that
    // can still continue keeps everything.
    #[test]
    fn an_ended_run_loses_its_worktrees_locks_and_mirror_branch_and_its_work_is_saved_first() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        std::fs::write(card_path.join("unsaved.txt"), "mine\n").unwrap();
        std::fs::create_dir_all(card_path.join("node_modules/dep")).unwrap();
        std::fs::write(card_path.join("node_modules/dep/index.js"), "installed\n").unwrap();
        drop(card);
        rig.ws.finish("j1", now);
        let v1 = rig
            .ws
            .prepare(&job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let v1_path = v1.path().to_path_buf();
        drop(v1);
        rig.ws.finish("j2", now);
        let mut other = job("j3", "implement", 1);
        other.run_id = "run-2".into();
        let kept = rig.ws.prepare(&other, &project(&rig), &rig.art).unwrap();
        let kept_path = kept.path().to_path_buf();
        drop(kept);
        rig.ws.finish("j3", now);
        let branch = "codex/swarm-worker-1-j1-attempt-1";
        assert!(in_mirror(&rig, branch));
        assert_eq!(rig.ws.held_runs(), ["run-1", "run-2"]);

        let report = rig.ws.cleanup(
            Some(&states(&[("run-1", RunState::Ended), ("run-2", RunState::Active)])),
            &cleanup_policy(false),
            soon(now),
        );
        assert!(!card_path.exists() && !v1_path.exists(), "{report:?}");
        let removed: Vec<&PathBuf> = report.removed.iter().map(|(p, _)| p).collect();
        assert!(
            removed.contains(&&card_path) && removed.contains(&&v1_path),
            "{report:?}"
        );
        assert!(report.bytes() > 0);
        assert!(
            !rig.dir.path().join("worktrees/demo/run-1").exists(),
            "the run directory went"
        );
        assert!(kept_path.exists(), "a run that can continue keeps its worktree");
        assert!(!warm.join("cards/.wtlocks/run-1.wtlock").exists(), "its lock file went");
        assert!(
            !in_mirror(&rig, branch),
            "the mirror's copy of a branch the enrolled repository has went"
        );
        assert_eq!(report.branches, [branch.to_string()]);
        for name in [WARM_WORKTREES, JOB_WORKTREES] {
            let entries = rig.ws.registry().load(name);
            assert!(!entries.contains_key(&card_path.to_string_lossy().into_owned()));
            assert!(!entries.contains_key(&v1_path.to_string_lossy().into_owned()));
        }
        // The card's work, saved: the untracked file, never the installed dependency; it applies to the enrolled
        // repository's commit it was saved against.
        assert_eq!(report.saved.len(), 1, "{report:?}");
        let patch = &report.saved[0];
        assert!(patch.ends_with("ended-run-work/demo/run-1/run-1.patch"), "{patch:?}");
        let text = std::fs::read_to_string(patch).unwrap();
        assert!(text.contains("unsaved.txt") && text.contains("+mine"), "{text}");
        assert!(!text.contains("node_modules"), "{text}");
        assert!(patch.with_extension("json").is_file());
        rig.ws
            .git()
            .git(rig.repo.path(), &["apply", "--check", &path_arg(patch)])
            .unwrap();
        assert_eq!(rig.ws.held_runs(), ["run-2"]);
        // A second pass finds nothing more to do.
        let again = rig.ws.cleanup(
            Some(&states(&[("run-2", RunState::Active)])),
            &cleanup_policy(false),
            soon(now),
        );
        assert!(again.removed.is_empty() && again.saved.is_empty(), "{again:?}");
    }

    // A dry run reports what would go, with its bytes, and changes nothing: no worktree, entry, branch or saved work.
    #[test]
    fn a_cleanup_dry_run_reports_what_would_go_and_removes_nothing() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        std::fs::write(card_path.join("unsaved.txt"), "mine\n").unwrap();
        drop(card);
        rig.ws.finish("j1", now);
        let report = rig.ws.cleanup(
            Some(&states(&[("run-1", RunState::Ended)])),
            &cleanup_policy(true),
            soon(now),
        );
        assert!(report.dry_run);
        assert_eq!(report.removed.len(), 1, "{report:?}");
        assert_eq!(report.removed[0].0, card_path);
        assert!(report.removed[0].1 > 0);
        assert_eq!(
            report.saved,
            std::slice::from_ref(&card_path),
            "the worktree whose work would be saved"
        );
        assert_eq!(report.branches, ["codex/swarm-worker-1-j1-attempt-1".to_string()]);
        assert!(card_path.join("unsaved.txt").is_file());
        assert!(in_mirror(&rig, "codex/swarm-worker-1-j1-attempt-1"));
        assert!(
            rig.ws
                .registry()
                .load(WARM_WORKTREES)
                .contains_key(&card_path.to_string_lossy().into_owned())
        );
        assert!(!rig.dir.path().join("state/ended-run-work").exists());
    }

    // A worktree a step holds is never touched, even when its run has ended; it goes on a later pass, once free. A run the
    // controller does not know goes only after the orphan ceiling, and one it said nothing of never.
    #[test]
    fn a_held_worktree_stays_and_an_unknown_run_waits_for_the_orphan_ceiling() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        let report = rig.ws.cleanup(
            Some(&states(&[("run-1", RunState::Ended)])),
            &cleanup_policy(false),
            soon(now),
        );
        assert!(card_path.is_dir());
        assert_eq!(report.kept, [(card_path.clone(), "a step holds it".to_string())]);
        drop(card);
        rig.ws.finish("j1", now);
        let unknown = states(&[("run-1", RunState::Unknown)]);
        let report = rig.ws.cleanup(Some(&unknown), &cleanup_policy(false), later(now, 13));
        assert!(card_path.is_dir() && report.removed.is_empty(), "{report:?}");
        let report = rig
            .ws
            .cleanup(Some(&BTreeMap::new()), &cleanup_policy(false), later(now, 400));
        assert!(
            card_path.is_dir() && report.removed.is_empty(),
            "no answer, nothing removed"
        );
        let report = rig.ws.cleanup(None, &cleanup_policy(false), later(now, 400));
        assert!(
            report.unanswered && card_path.is_dir(),
            "no answer at all, nothing looked at"
        );
        let report = rig.ws.cleanup(Some(&unknown), &cleanup_policy(false), later(now, 15));
        assert!(!card_path.exists(), "{report:?}");
        assert!(report.saved.is_empty(), "a clean worktree has nothing to save");
    }

    // The sweep: lock files whose worktree is gone and empty run directories, of runs that ended or that the controller
    // does not know, left alone for an hour; saved work past its retention; and this worker's attempt branches in the
    // mirror that the enrolled repository has and no worktree names. A branch the enrolled repository lacks, or one a
    // worktree still names, stays; so do a fresh lock file and an active run's.
    #[test]
    fn the_sweep_removes_stale_locks_empty_run_directories_expired_work_and_redundant_mirror_branches() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        rig.ws
            .set_enrolled_roots(BTreeMap::from([("demo".to_string(), rig.repo.path().to_path_buf())]));
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        drop(card);
        rig.ws.finish("j1", now);
        let worktrees = rig.dir.path().join("worktrees");
        let stale_lock = worktrees.join("demo/run-9/.wtlocks/j9-attempt-1.wtlock");
        let warm_lock = worktrees.join(".warm/demo/cards/.wtlocks/run-8.wtlock");
        for lock in [&stale_lock, &warm_lock] {
            std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            std::fs::write(lock, "").unwrap();
        }
        std::fs::create_dir_all(worktrees.join("demo/run-7")).unwrap();
        std::fs::create_dir_all(worktrees.join("demo/run-6")).unwrap();
        let saved = rig.dir.path().join("state/ended-run-work/demo/run-5/x.patch");
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, "diff").unwrap();
        let mirror = rig.dir.path().join("state/projects/demo/mirror.git");
        let head = rig.repo.head().to_string();
        let git = rig.ws.git();
        git.git(&mirror, &["branch", "codex/swarm-worker-1-old-attempt-1", &head])
            .unwrap();
        git.git(
            rig.repo.path(),
            &["branch", "codex/swarm-worker-1-old-attempt-1", &head],
        )
        .unwrap();
        git.git(&mirror, &["branch", "codex/swarm-worker-1-mine-attempt-1", &head])
            .unwrap();
        git.git(&mirror, &["branch", "codex/swarm-worker-2-other-attempt-1", &head])
            .unwrap();
        git.git(
            rig.repo.path(),
            &["branch", "codex/swarm-worker-2-other-attempt-1", &head],
        )
        .unwrap();

        // Fresh: the lock files and run directories stay.
        let active = states(&[
            ("run-1", RunState::Active),
            ("run-6", RunState::Active),
            ("run-7", RunState::Unknown),
            ("run-8", RunState::Unknown),
            ("run-9", RunState::Unknown),
        ]);
        let report = rig.ws.cleanup(Some(&active), &cleanup_policy(false), now);
        assert_eq!((report.locks, report.dirs), (0, 0), "{report:?}");
        assert!(stale_lock.exists() && warm_lock.exists());
        assert_eq!(report.branches, ["codex/swarm-worker-1-old-attempt-1".to_string()]);
        assert!(
            in_mirror(&rig, "codex/swarm-worker-1-j1-attempt-1"),
            "a worktree names it"
        );
        assert!(
            in_mirror(&rig, "codex/swarm-worker-1-mine-attempt-1"),
            "the enrolled repository lacks it"
        );
        assert!(
            in_mirror(&rig, "codex/swarm-worker-2-other-attempt-1"),
            "another worker's"
        );

        let report = rig.ws.cleanup(Some(&active), &cleanup_policy(false), later(now, 31));
        // The two above; the one the warm attempt took at its v1 path stays while its run is active.
        assert_eq!(report.locks, 2, "{report:?}");
        assert!(!stale_lock.exists() && !warm_lock.exists());
        assert!(worktrees.join("demo/run-1/.wtlocks/j1-attempt-1.wtlock").exists());
        assert!(!worktrees.join("demo/run-9").exists() && !worktrees.join("demo/run-7").exists());
        assert!(worktrees.join("demo/run-6").is_dir(), "an active run's directory stays");
        assert_eq!(report.expired, std::slice::from_ref(&saved));
        assert!(!saved.exists());
        assert!(
            worktrees.join(".warm/demo/cards/run-1").is_dir(),
            "an active run's worktree stays"
        );
    }

    fn commit_in(dir: &Path) {
        session_git(dir, &["init", "-q"]);
        std::fs::write(dir.join("f"), "x").unwrap();
        session_git(dir, &["add", "f"]);
        session_git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "-m",
                "n",
            ],
        );
    }

    fn kept_entry(rig: &Rig, registry: &str, path: &Path) -> Option<serde_json::Value> {
        rig.ws.registry().load(registry)[&path.to_string_lossy().into_owned()]
            .extra
            .get(super::super::retention::CLEANUP_KEPT)
            .cloned()
    }

    // A repository inside a worktree, untracked or ignored, is never deleted with it: `git add --intent-to-add` would
    // turn an untracked one into a gitlink the patch leaves out, and `git worktree remove --force` would delete it
    // with its commits. Such a worktree is kept whole, remembered, and not looked through again while it is unchanged.
    #[test]
    fn a_worktree_holding_a_repository_of_its_own_is_kept_whole() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j1", now);
        let untracked = card_path.join("vendor/lib");
        std::fs::create_dir_all(&untracked).unwrap();
        commit_in(&untracked);
        let mut other = job("j2", "implement", 1);
        other.run_id = "run-2".into();
        let v1 = rig.ws.prepare(&other, &project(&rig), &rig.art).unwrap();
        let v1_path = v1.path().to_path_buf();
        drop(v1);
        rig.ws.finish("j2", now);
        std::fs::write(v1_path.join(".gitignore"), "cache/\n").unwrap();
        let ignored = v1_path.join("cache/clone");
        std::fs::create_dir_all(&ignored).unwrap();
        commit_in(&ignored);
        let ended = states(&[("run-1", RunState::Ended), ("run-2", RunState::Ended)]);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), soon(now));
        assert!(report.removed.is_empty() && report.saved.is_empty(), "{report:?}");
        assert_eq!(report.kept.len(), 2, "{report:?}");
        assert!(
            report.kept.iter().all(|(_, why)| why.contains("repository of its own")),
            "{report:?}"
        );
        assert!(untracked.join(".git").is_dir() && untracked.join("f").is_file());
        assert!(ignored.join(".git").is_dir() && v1_path.join(".gitignore").is_file());
        assert!(
            !rig.dir
                .path()
                .join("state/ended-run-work/demo/run-1/run-1.patch")
                .exists()
        );
        assert!(kept_entry(&rig, WARM_WORKTREES, &card_path).is_some());
        assert!(kept_entry(&rig, JOB_WORKTREES, &v1_path).is_some());
        // Unchanged: not looked through again.
        let two_hours = TsUs(now.0 + 2 * 3_600 * 1_000_000);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), two_hours);
        assert_eq!((report.deferred, report.kept.len()), (2, 0), "{report:?}");
        assert!(untracked.join(".git").is_dir() && ignored.join(".git").is_dir());
    }

    // A repository the worktree tracks (a filled gitlink) keeps it whole too, its build output included: nothing in it
    // is removed or saved, and it is listed for the owner.
    #[test]
    fn a_tracked_nested_repository_keeps_its_worktree_whole_with_its_build_output() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j1", now);
        let nested = card_path.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        commit_in(&nested);
        session_git(&card_path, &["add", "nested"]);
        std::fs::write(card_path.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(card_path.join("target/debug")).unwrap();
        std::fs::write(
            card_path.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let report = rig.ws.cleanup(
            Some(&states(&[("run-1", RunState::Ended)])),
            &cleanup_policy(false),
            soon(now),
        );
        assert!(report.removed.is_empty() && report.saved.is_empty(), "{report:?}");
        assert!(report.trimmed.is_empty(), "{report:?}");
        assert_eq!(report.kept.len(), 1, "{report:?}");
        assert!(report.kept[0].1.contains("repository of its own"), "{report:?}");
        assert!(card_path.join("target/CACHEDIR.TAG").is_file() && nested.join(".git").is_dir());
        let entry = &rig.ws.registry().load(WARM_WORKTREES)[&card_path.to_string_lossy().into_owned()];
        assert_eq!(entry.retained, Some(true));
        let saved = rig.dir.path().join("state/ended-run-work/demo/run-1");
        assert!(!saved.join("run-1.patch").exists() && !saved.join("run-1.patch.partial").exists());
    }

    // Work over the limit cannot be saved: the worktree keeps its source and everything ignored a person keeps (a local
    // `.env`, notes), and loses only its build output (Cargo's tagged `target`, installed dependencies). The patch is
    // stopped at the limit, never written whole. The worktree is remembered, not re-diffed each pass, and looked at
    // again once it changed or a day passed.
    #[test]
    fn work_too_large_to_save_keeps_its_source_and_loses_only_its_build_output() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j1", now);
        std::fs::write(card_path.join("big.txt"), "line of work\n".repeat(1000)).unwrap();
        std::fs::write(card_path.join(".gitignore"), "target/\n.env\nnotes/\nnode_modules/\n").unwrap();
        std::fs::create_dir_all(card_path.join("target/debug")).unwrap();
        std::fs::write(
            card_path.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n",
        )
        .unwrap();
        std::fs::write(card_path.join("target/debug/out"), "built").unwrap();
        std::fs::create_dir_all(card_path.join("node_modules/dep")).unwrap();
        std::fs::write(card_path.join("node_modules/dep/index.js"), "installed").unwrap();
        std::fs::write(card_path.join(".env"), "LOCAL=1\n").unwrap();
        std::fs::create_dir_all(card_path.join("notes")).unwrap();
        std::fs::write(card_path.join("notes/todo"), "keep me").unwrap();
        let policy = super::super::retention::CleanupPolicy {
            max_saved_work_bytes: 1024,
            ..cleanup_policy(false)
        };
        let ended = states(&[("run-1", RunState::Ended)]);
        let report = rig.ws.cleanup(Some(&ended), &policy, soon(now));
        assert!(report.removed.is_empty() && report.saved.is_empty(), "{report:?}");
        assert_eq!(report.kept.len(), 1, "{report:?}");
        assert!(report.kept[0].1.contains("more than 1024 bytes"), "{report:?}");
        let trimmed: Vec<&PathBuf> = report.trimmed.iter().map(|(p, _)| p).collect();
        assert_eq!(
            trimmed,
            [&card_path.join("target"), &card_path.join("node_modules")],
            "{report:?}"
        );
        assert!(!card_path.join("target").exists() && !card_path.join("node_modules").exists());
        assert!(card_path.join(".env").is_file() && card_path.join("notes/todo").is_file());
        assert!(card_path.join("big.txt").is_file());
        let saved = rig.dir.path().join("state/ended-run-work/demo/run-1");
        assert!(!saved.join("run-1.patch").exists() && !saved.join("run-1.patch.partial").exists());
        let entry = &rig.ws.registry().load(WARM_WORKTREES)[&card_path.to_string_lossy().into_owned()];
        assert_eq!(entry.retained, Some(true));
        assert!(kept_entry(&rig, WARM_WORKTREES, &card_path).is_some());
        // Unchanged: remembered, not re-diffed.
        let two_hours = TsUs(now.0 + 2 * 3_600 * 1_000_000);
        let report = rig.ws.cleanup(Some(&ended), &policy, two_hours);
        assert_eq!((report.deferred, report.kept.len()), (1, 0), "{report:?}");
        // Looked at after the pass above, which ran no Git in it: `git status` refreshes the index's stat data.
        let status = rig.ws.git().git(&card_path, &["status", "--porcelain"]).unwrap();
        assert!(
            status.text().contains("?? big.txt"),
            "the index was put back: {}",
            status.text()
        );
        // A day on, or once it changed, it is looked at again.
        let report = rig.ws.cleanup(Some(&ended), &policy, later(now, 2));
        assert_eq!((report.deferred, report.kept.len()), (0, 1), "{report:?}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(card_path.join("more.txt"), "x").unwrap();
        let report = rig.ws.cleanup(Some(&ended), &policy, later(now, 2));
        assert_eq!((report.deferred, report.kept.len()), (0, 1), "{report:?}");
    }

    // A save that fails this time (here: the saved-work directory cannot be made) keeps everything as it is, ignored
    // files and build output included, and is tried again next pass, when it is saved and the worktree goes.
    #[test]
    fn a_failed_save_keeps_everything_and_is_tried_again() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        drop(card);
        rig.ws.finish("j1", now);
        std::fs::write(card_path.join("unsaved.txt"), "mine\n").unwrap();
        std::fs::write(card_path.join(".gitignore"), "target/\n.env\n").unwrap();
        std::fs::create_dir_all(card_path.join("target")).unwrap();
        std::fs::write(
            card_path.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(card_path.join(".env"), "LOCAL=1\n").unwrap();
        let blocker = rig.dir.path().join("state/ended-run-work");
        std::fs::write(&blocker, "not a directory").unwrap();
        let ended = states(&[("run-1", RunState::Ended)]);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), soon(now));
        assert_eq!(report.kept.len(), 1, "{report:?}");
        assert!(report.kept[0].1.contains("could not be saved now"), "{report:?}");
        assert!(report.trimmed.is_empty());
        assert!(card_path.join("target/CACHEDIR.TAG").is_file() && card_path.join(".env").is_file());
        assert!(
            kept_entry(&rig, WARM_WORKTREES, &card_path).is_none(),
            "not remembered as kept for good"
        );
        std::fs::remove_file(&blocker).unwrap();
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), later(now, 1));
        assert_eq!(report.saved.len(), 1, "{report:?}");
        assert!(!card_path.exists());
    }

    // Without an answer from the controller a pass removes nothing at all, however old things are. A worktree whose
    // entry names no run is matched to its run by its name (a card's own worktree) or by the lock file its attempt took
    // at its v1 path; one nothing matches to a run (here a gate no lock names) is never removed by the cleanup.
    #[test]
    fn without_an_answer_nothing_goes_and_runs_are_found_by_name_or_lock_file() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let warm = rig.dir.path().join("worktrees/.warm/demo");
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        // Beside the held card: an attempt worktree of the same run.
        let beside = rig
            .ws
            .prepare(&warm_job("j2", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let attempt_path = beside.path().to_path_buf();
        assert_eq!(attempt_path, warm.join("cards/j2-attempt-1"));
        drop(beside);
        drop(card);
        rig.ws.finish("j1", now);
        rig.ws.finish("j2", now);
        // Entries as an older worker wrote them (no run), and an attempt no registry names.
        rig.ws
            .registry()
            .record(WARM_WORKTREES, &card_path, |e| {
                e.extra.remove("run_id");
            })
            .unwrap();
        rig.ws
            .registry()
            .forget(WARM_WORKTREES, &attempt_path.to_string_lossy())
            .unwrap();
        let gate = warm.join("gates/zz-attempt-1-0123456789ab");
        std::fs::create_dir_all(&gate).unwrap();
        assert_eq!(rig.ws.held_runs(), ["run-1"]);
        let report = rig.ws.cleanup(None, &cleanup_policy(false), later(now, 400));
        assert!(report.unanswered && report.is_empty(), "{report:?}");
        assert!(card_path.is_dir() && attempt_path.is_dir() && gate.is_dir());
        assert!(
            rig.dir
                .path()
                .join("worktrees/demo/run-1/.wtlocks/j1-attempt-1.wtlock")
                .exists()
        );
        let ended = states(&[("run-1", RunState::Ended)]);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), later(now, 400));
        assert!(!card_path.exists() && !attempt_path.exists(), "{report:?}");
        assert!(gate.is_dir(), "no run names it: left alone");
    }

    // A step lets go of its checkout before the worker finishes the job (publishes its attempt branch): a worktree let
    // go of moments ago is left alone, even when its run has ended, and goes on a later pass.
    #[test]
    fn a_worktree_let_go_of_moments_ago_is_left_for_the_jobs_finish() {
        use super::super::retention::RunState;
        let rig = rig(false);
        let now = kordlet_proc::clock::wall_us();
        let card = rig
            .ws
            .prepare(&warm_job("j1", "implement", 1), &project(&rig), &rig.art)
            .unwrap();
        let card_path = card.path().to_path_buf();
        drop(card);
        let ended = states(&[("run-1", RunState::Ended)]);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), now);
        assert!(card_path.is_dir(), "{report:?}");
        assert!(report.kept[0].1.contains("moments ago"), "{report:?}");
        rig.ws.finish("j1", now);
        let report = rig.ws.cleanup(Some(&ended), &cleanup_policy(false), soon(now));
        assert!(!card_path.exists(), "{report:?}");
    }
}
