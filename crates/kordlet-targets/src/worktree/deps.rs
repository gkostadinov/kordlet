//! Declared dependency setup in an isolated job worktree, and the trusted command executor it shares with the
//! command stage and the runtime preflight.
//!
//! Setup installs only what the project declares, once per manifest digest and worktree: npm through `npm ci` with
//! a lockfile, pnpm and Yarn through the exact Corepack pin, Python from pinned `name==version` requirements into a
//! worktree virtual environment. Lifecycle scripts never run, every manifest and lockfile is hashed before and after
//! the install (a change stops verification), and the install is isolated from the owner's source: it runs only in a
//! worker-created worktree, never in the enrolled root.
//!
//! `WarmWorktrees` (the caller's [`Prepare::warm_npm`]): an npm package's tree may instead be cloned by copy-on-write
//! from the dependency cache, where a fresh install with the same inputs stored it, and the receipt says so (status
//! `cloned`); every other package, and every miss, installs as above ([`super::cache`] says what is safe and why).
//!
//! Ported from `swarmhub/dependencies.py:1-244`.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kordlet_proc::EnvSpec;
use kordlet_proc::run::{
    BoundedCommand, CancelToken, OutputSink, RunError, Runner, StdinSpec, StreamCaps, SystemRunner,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Manifests and lockfiles larger than this are refused (v1 `_file`).
pub const MAX_MANIFEST: u64 = 8 * 1024 * 1024;
/// The whole setup's time budget.
pub const SETUP_BUDGET: Duration = Duration::from_secs(600);
/// Directories the bounded package walk never enters.
const IGNORED: &[&str] = &[
    ".git",
    "node_modules",
    ".venv",
    ".kordlet-dependencies",
    "vendor",
    "target",
    "build",
    "dist",
    ".yarn",
];

/// A dependency setup failure with v1's reason code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct DependencyError {
    pub reason: String,
    pub message: String,
}

impl DependencyError {
    pub fn new(reason: &str, message: &str) -> Self {
        DependencyError {
            reason: reason.to_string(),
            message: message.to_string(),
        }
    }
}

fn dep(reason: &str, message: &str) -> DependencyError {
    DependencyError::new(reason, message)
}

// ------------------------------------------------------------------------------------------------ trusted executor

/// Which stream a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Stdout,
    Stderr,
}

/// One trusted command: argv only, never a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// Variables set for this command on top of the executor's environment.
    pub set: Vec<(String, String)>,
    /// Variables removed for this command.
    pub unset: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    /// A lower output cap than the command default (probes).
    pub max_bytes: Option<usize>,
}

impl CommandRequest {
    pub fn new(argv: Vec<String>, cwd: &Path, timeout: Duration) -> Self {
        CommandRequest {
            argv,
            cwd: cwd.to_path_buf(),
            set: Vec::new(),
            unset: Vec::new(),
            stdin: None,
            timeout,
            max_bytes: None,
        }
    }
}

/// How a trusted command ended (v1 `run_process` outcome).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutcome {
    pub returncode: Option<i64>,
    /// `timeout`, `output_limit`, `cancelled` or `completed_cleanup_failed`; `None` when it ran to its exit.
    pub error: Option<String>,
    pub duration_s: f64,
}

impl CommandOutcome {
    pub fn failed(&self) -> bool {
        self.returncode != Some(0) || self.error.is_some()
    }
}

/// Why a command could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExecError {
    #[error("the executable is not installed")]
    Missing,
    #[error("the executable has the wrong format for this machine")]
    ExecFormat,
    #[error("the command could not run: {0}")]
    Unavailable(String),
}

/// Runs trusted commands. The worker uses [`ProcExec`]; tests script it.
pub trait CommandExec: Send + Sync {
    fn run(
        &self,
        req: &CommandRequest,
        on_line: &mut dyn FnMut(Channel, &str),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<CommandOutcome, ExecError>;
}

/// The executor over `kordlet_proc`'s bounded runner: its own process tree, stream caps and a deadline.
///
/// `BoundedCommand` carries an [`EnvSpec`] only, so per-command variables reach the child through `/usr/bin/env`
/// on Unix (`env -u NAME ... NAME=value ... argv`); the wrapper is generated here from worker-owned names and values,
/// never from model text. On Windows those variables are not delivered yet (reported to the orchestrator).
pub struct ProcExec {
    runner: Arc<dyn Runner>,
    env: EnvSpec,
}

impl Default for ProcExec {
    fn default() -> Self {
        ProcExec::new(Arc::new(SystemRunner), EnvSpec::InheritStripped)
    }
}

impl ProcExec {
    pub fn new(runner: Arc<dyn Runner>, env: EnvSpec) -> Self {
        ProcExec { runner, env }
    }
}

struct LineSink<'a> {
    out: Vec<u8>,
    err: Vec<u8>,
    cb: &'a mut dyn FnMut(Channel, &str),
}

impl LineSink<'_> {
    fn push(&mut self, channel: Channel, chunk: &[u8]) {
        let buf = match channel {
            Channel::Stdout => &mut self.out,
            Channel::Stderr => &mut self.err,
        };
        buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            lines.push(buf.drain(..=pos).collect::<Vec<u8>>());
        }
        for line in lines {
            let text = String::from_utf8_lossy(&line);
            (self.cb)(channel, text.trim_end_matches('\n').trim_end_matches('\r'));
        }
    }

    fn flush(&mut self) {
        for channel in [Channel::Stdout, Channel::Stderr] {
            let rest = match channel {
                Channel::Stdout => std::mem::take(&mut self.out),
                Channel::Stderr => std::mem::take(&mut self.err),
            };
            if !rest.is_empty() {
                let text = String::from_utf8_lossy(&rest).trim_end_matches('\r').to_string();
                (self.cb)(channel, &text);
            }
        }
    }
}

impl OutputSink for LineSink<'_> {
    fn stdout(&mut self, chunk: &[u8]) {
        self.push(Channel::Stdout, chunk);
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.push(Channel::Stderr, chunk);
    }
}

fn now_s() -> f64 {
    kordlet_proc::continuous_us() as f64 / 1_000_000.0
}

impl CommandExec for ProcExec {
    fn run(
        &self,
        req: &CommandRequest,
        on_line: &mut dyn FnMut(Channel, &str),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<CommandOutcome, ExecError> {
        let Some(program) = req.argv.first() else {
            return Err(ExecError::Unavailable("the command has no program".into()));
        };
        if program.starts_with('-') || program.contains('=') {
            return Err(ExecError::Unavailable("invalid program name".into()));
        }
        let path_value = req
            .set
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| OsString::from(v))
            .or_else(|| std::env::var_os("PATH"));
        if which(program, path_value.as_deref()).is_none() {
            return Err(ExecError::Missing);
        }
        let wrapped = cfg!(unix) && (!req.set.is_empty() || !req.unset.is_empty());
        let mut argv: Vec<OsString> = Vec::new();
        if wrapped {
            argv.push("/usr/bin/env".into());
            for name in &req.unset {
                argv.push("-u".into());
                argv.push(name.into());
            }
            for (name, value) in &req.set {
                argv.push(format!("{name}={value}").into());
            }
        }
        argv.extend(req.argv.iter().map(OsString::from));
        let mut cmd = BoundedCommand::new(argv, &req.cwd, req.timeout);
        cmd.env = self.env.clone();
        if let Some(bytes) = &req.stdin {
            cmd.stdin = StdinSpec::Bytes(bytes.clone());
        }
        if let Some(max) = req.max_bytes {
            cmd.caps = StreamCaps {
                line: max,
                general: max,
                ..StreamCaps::COMMAND
            };
        }
        let token = CancelToken::new();
        let done = AtomicBool::new(false);
        let started = now_s();
        let mut sink = LineSink {
            out: Vec::new(),
            err: Vec::new(),
            cb: on_line,
        };
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    if cancelled() {
                        token.cancel();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let r = self.runner.run(&cmd, &mut sink, &token);
            done.store(true, Ordering::SeqCst);
            r
        });
        sink.flush();
        let duration_s = ((now_s() - started) * 1000.0).round() / 1000.0;
        let outcome = |returncode: Option<i64>, error: Option<&str>| CommandOutcome {
            returncode,
            error: error.map(str::to_string),
            duration_s,
        };
        match result {
            Ok(r) => {
                let code = r.exit_code.map(i64::from).or(r.signal.map(|s| -i64::from(s)));
                if wrapped && code == Some(126) {
                    return Err(ExecError::ExecFormat);
                }
                let error = if r.timed_out {
                    Some("timeout")
                } else if r.stdout_truncated || r.stderr_truncated {
                    Some("output_limit")
                } else {
                    None
                };
                Ok(outcome(code, error))
            }
            Err(RunError::Cancelled { .. }) => Ok(outcome(None, Some("cancelled"))),
            Err(RunError::CleanupFailed { result }) => Ok(outcome(
                result.exit_code.map(i64::from),
                Some("completed_cleanup_failed"),
            )),
            Err(RunError::Spawn(e)) if e.kind() == ErrorKind::NotFound => Err(ExecError::Missing),
            Err(RunError::Spawn(e)) if e.raw_os_error() == Some(8) || e.raw_os_error() == Some(193) => {
                Err(ExecError::ExecFormat)
            }
            Err(e) => Err(ExecError::Unavailable(e.to_string())),
        }
    }
}

/// Finds a program the way a shell lookup would, without running anything: a path with a separator must be a file;
/// a bare name is searched on `path` (and with `PATHEXT` suffixes on Windows).
pub fn which(program: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if program.contains('/') || program.contains('\\') {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let exts: Vec<String> = if cfg!(windows) {
        let mut v = vec![String::new()];
        v.extend(
            std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
                .split(';')
                .filter(|e| !e.is_empty())
                .map(str::to_string),
        );
        v
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(path?) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let full = dir.join(format!("{program}{ext}"));
            if full.is_file() && executable(&full) {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    true
}

// ------------------------------------------------------------------------------------------------------ paths

/// Python's `Path.resolve()` (non-strict): the longest existing prefix is canonicalized, the rest appended lexically.
pub fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    let mut existing = true;
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => {
                out.push(other.as_os_str());
                if existing {
                    match std::fs::canonicalize(&out) {
                        Ok(c) => out = c,
                        Err(_) => existing = false,
                    }
                }
            }
        }
    }
    out
}

/// Whether `path` (resolved) lies inside `root` (resolved).
pub fn inside(path: &Path, root: &Path) -> bool {
    resolve(path).starts_with(resolve(root))
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A manifest's bytes: a regular file inside the worktree within the size limit (v1 `_file`).
pub fn file_bytes(path: &Path, root: &Path) -> Result<Vec<u8>, DependencyError> {
    if is_symlink(path) || !path.is_file() || !inside(path, root) {
        return Err(dep(
            "dependency_scope",
            "Dependency manifest must be a regular file inside the isolated worktree",
        ));
    }
    let meta = std::fs::metadata(path).map_err(|_| invalid())?;
    if meta.len() > MAX_MANIFEST {
        return Err(dep(
            "dependency_manifest_limit",
            "Dependency manifest exceeds the setup limit",
        ));
    }
    std::fs::read(path).map_err(|_| invalid())
}

fn invalid() -> DependencyError {
    dep(
        "dependency_manifest_invalid",
        "Declared dependency setup could not be prepared",
    )
}

fn json_file(path: &Path, root: &Path) -> Result<Value, DependencyError> {
    serde_json::from_slice(&file_bytes(path, root)?).map_err(|_| invalid())
}

/// A package directory named by a command or a lockfile; it must stay inside the worktree (v1 `_directory`).
pub fn directory(root: &Path, value: &str) -> Result<PathBuf, DependencyError> {
    let target = resolve(&root.join(value));
    if !target.starts_with(resolve(root)) {
        return Err(dep(
            "dependency_scope",
            "Dependency package path is outside the isolated worktree",
        ));
    }
    Ok(target)
}

fn tool_name(argv0: &str) -> String {
    let name = argv0.replace('\\', "/");
    let name = name.rsplit('/').next().unwrap_or_default().to_lowercase();
    let name = name.strip_suffix(".cmd").unwrap_or(&name).to_string();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// npm, npx and Corepack resolved to a native executable, never a `.cmd` shim (v1 `resolve_command`).
pub fn resolve_command(
    argv: &[String],
    windows: bool,
    path: Option<&std::ffi::OsStr>,
) -> Result<Vec<String>, DependencyError> {
    let Some(first) = argv.first() else {
        return Ok(Vec::new());
    };
    let tool = tool_name(first);
    if !matches!(tool.as_str(), "npm" | "npx" | "corepack") {
        return Ok(argv.to_vec());
    }
    let binary = which(first, path);
    if !windows {
        let Some(binary) = binary else {
            return Err(dep(
                "dependency_tool_missing",
                &format!("{tool} is not installed on this worker; configure its Node.js runtime"),
            ));
        };
        let mut out = vec![binary.to_string_lossy().into_owned()];
        out.extend(argv[1..].iter().cloned());
        return Ok(out);
    }
    let node = which("node", path).or_else(|| which("node.exe", path));
    let Some(node) = node else {
        return Err(dep(
            "dependency_tool_missing",
            "Node.js is not installed on this worker",
        ));
    };
    let mut roots = vec![node.parent().map(Path::to_path_buf).unwrap_or_default()];
    if let Some(parent) = binary.as_deref().and_then(Path::parent) {
        roots.insert(0, parent.to_path_buf());
    }
    let suffix = match tool.as_str() {
        "corepack" => "node_modules/corepack/dist/corepack.js",
        "npx" => "node_modules/npm/bin/npx-cli.js",
        _ => "node_modules/npm/bin/npm-cli.js",
    };
    for root in roots {
        let script = root.join(suffix);
        if script.is_file() && !is_symlink(&script) {
            let mut out = vec![
                node.to_string_lossy().into_owned(),
                script.to_string_lossy().into_owned(),
            ];
            out.extend(argv[1..].iter().cloned());
            return Ok(out);
        }
    }
    Err(dep(
        "dependency_tool_missing",
        &format!("{tool} CLI is missing from the worker's installed Node.js runtime"),
    ))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn is_python_command(argv0: &str) -> bool {
    argv0 == "@python" || {
        let name = Path::new(argv0)
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        name.starts_with("python") || name.starts_with("pytest")
    }
}

/// The package directories the trusted commands use (v1 `_package_roots`): those named by a JavaScript manager's
/// `--prefix`, `--cwd`, `--dir` or `-C`, else nothing for Python-only commands, else a bounded walk of the source.
pub fn package_roots(root: &Path, commands: &[Vec<String>]) -> Result<Vec<PathBuf>, DependencyError> {
    let mut selected: Vec<PathBuf> = Vec::new();
    for argv in commands {
        let Some(first) = argv.first() else { continue };
        let name = Path::new(first)
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let name = name.strip_suffix(".cmd").unwrap_or(&name);
        let name = name.strip_suffix(".exe").unwrap_or(name);
        if !matches!(name, "npm" | "npx" | "pnpm" | "yarn" | "corepack") {
            continue;
        }
        let mut path = root.to_path_buf();
        for (index, arg) in argv.iter().enumerate().skip(1) {
            if matches!(arg.as_str(), "--prefix" | "--cwd" | "--dir" | "-C") && index + 1 < argv.len() {
                path = directory(root, &argv[index + 1])?;
            } else if ["--prefix=", "--cwd=", "--dir="].iter().any(|p| arg.starts_with(p)) {
                path = directory(root, arg.split_once('=').map(|x| x.1).unwrap_or_default())?;
            }
        }
        if exists(&path.join("package.json")) && !selected.contains(&path) {
            selected.push(path);
        }
    }
    if !selected.is_empty() {
        return Ok(selected);
    }
    if !commands.is_empty() && commands.iter().all(|a| a.first().is_some_and(|f| is_python_command(f))) {
        return Ok(Vec::new());
    }
    // Bounded source-only walk. Never traverse dependency or build trees or symlinks.
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0;
    while let Some(here) = stack.pop() {
        visited += 1;
        if visited > 150 || found.len() >= 12 {
            break;
        }
        let depth = here.strip_prefix(root).map(|p| p.components().count()).unwrap_or(0);
        let mut dirs = Vec::new();
        let mut has_manifest = false;
        if let Ok(entries) = std::fs::read_dir(&here) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() && !IGNORED.contains(&name.as_str()) {
                    dirs.push(name);
                } else if name == "package.json" && !kind.is_dir() {
                    has_manifest = true;
                }
            }
        }
        if has_manifest {
            let manifest = json_file(&here.join("package.json"), root)?;
            if ["dependencies", "devDependencies", "workspaces"]
                .iter()
                .any(|k| truthy(manifest.get(*k)))
            {
                found.push(here.clone());
            }
        }
        if depth < 3 {
            dirs.sort();
            for name in dirs.into_iter().rev() {
                stack.push(here.join(name));
            }
        }
    }
    Ok(found)
}

/// `npm|pnpm|yarn@X.Y.Z[(-|+)suffix]` split into manager and version.
pub fn manager_pin(value: &str) -> Option<(&str, &str)> {
    let (name, version) = value.split_once('@')?;
    if !matches!(name, "npm" | "pnpm" | "yarn") {
        return None;
    }
    let core_end = version.find(['-', '+']).unwrap_or(version.len());
    let (core, suffix) = version.split_at(core_end);
    let parts: Vec<&str> = core.split('.').collect();
    let digits = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let suffix_ok = suffix.is_empty()
        || (suffix.len() > 1
            && suffix[1..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-')));
    (digits && suffix_ok).then_some((name, version))
}

fn yarn_hook(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        ["plugins", "yarnpath", "yarn-path"].iter().any(|key| {
            line.len() >= key.len()
                && line.is_char_boundary(key.len())
                && line[..key.len()].eq_ignore_ascii_case(key)
                && {
                    let rest = &line[key.len()..];
                    rest.starts_with(' ') || rest.trim_start().starts_with(':')
                }
        })
    })
}

/// One package's setup plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    pub package: PathBuf,
    pub files: Vec<PathBuf>,
    pub argv: Vec<String>,
    pub artifact: PathBuf,
    pub manager: String,
}

fn rel(path: &Path, root: &Path) -> String {
    let r = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    if r.is_empty() { ".".into() } else { r }
}

/// The install plan for a JavaScript package (v1 `_javascript`).
pub fn javascript(root: &Path, package: &Path) -> Result<Setup, DependencyError> {
    let manifest_path = package.join("package.json");
    let manifest = json_file(&manifest_path, root)?;
    let mut files = vec![manifest_path];
    let manager = manifest.get("packageManager");
    let pin = match manager {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match manager_pin(s) {
            Some(p) => Some(p),
            None => return Err(unpinned()),
        },
        Some(_) => return Err(unpinned()),
    };
    if let Some((name, version)) = pin.filter(|(n, _)| *n != "npm") {
        let lock = package.join(if name == "pnpm" { "pnpm-lock.yaml" } else { "yarn.lock" });
        file_bytes(&lock, root)?;
        files.push(lock);
        let classic = version.split('.').next() == Some("1");
        let argv: Vec<&str> = if name == "pnpm" {
            vec![
                "corepack",
                "pnpm",
                "install",
                "--frozen-lockfile",
                "--ignore-scripts",
                "--ignore-pnpmfile",
                "--prefer-offline",
            ]
        } else if classic {
            vec!["corepack", "yarn", "install", "--frozen-lockfile", "--ignore-scripts"]
        } else {
            vec!["corepack", "yarn", "install", "--immutable"]
        };
        if name == "yarn" {
            for config in [".yarnrc", ".yarnrc.yml"] {
                let path = package.join(config);
                if exists(&path) {
                    let text = String::from_utf8_lossy(&file_bytes(&path, root)?).into_owned();
                    if yarn_hook(&text) {
                        return Err(dep(
                            "dependency_hooks_policy",
                            "Automatic Yarn setup does not execute repository plugins or a custom yarnPath",
                        ));
                    }
                    files.push(path);
                }
            }
        }
        let artifact = if name == "pnpm" || version.starts_with("1.") {
            package.join("node_modules")
        } else {
            package.join(".yarn/install-state.gz")
        };
        return Ok(Setup {
            package: package.to_path_buf(),
            files,
            argv: argv.into_iter().map(str::to_string).collect(),
            artifact,
            manager: name.to_string(),
        });
    }
    let shrinkwrap = package.join("npm-shrinkwrap.json");
    let lock = if exists(&shrinkwrap) {
        shrinkwrap
    } else {
        package.join("package-lock.json")
    };
    if !exists(&lock) {
        return Err(dep(
            "dependency_lock_missing",
            "Automatic npm setup requires a declared package-lock.json; it will not generate or change one",
        ));
    }
    let contents = json_file(&lock, root)?;
    files.push(lock);
    let base = rel(package, root);
    // Local dependencies must not escape the enrolled isolated source.
    fn inspect(value: &Value, root: &Path, base: &str) -> Result<(), DependencyError> {
        match value {
            Value::Object(map) => {
                if map.get("link") == Some(&Value::Bool(true))
                    && let Some(Value::String(resolved)) = map.get("resolved")
                {
                    directory(root, &format!("{base}/{resolved}"))?;
                }
                for item in map.values() {
                    inspect(item, root, base)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    inspect(item, root, base)?;
                }
            }
            Value::String(s) => {
                if let Some(rest) = s.strip_prefix("file:") {
                    directory(root, &format!("{base}/{rest}"))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    inspect(&manifest, root, &base)?;
    inspect(&contents, root, &base)?;
    let prefix = package.to_string_lossy().into_owned();
    let argv = [
        "npm",
        "ci",
        "--include=dev",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
        "--prefer-offline",
        "--global=false",
        "--prefix",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([prefix])
    .collect();
    Ok(Setup {
        package: package.to_path_buf(),
        files,
        argv,
        artifact: package.join("node_modules"),
        manager: "npm".into(),
    })
}

fn unpinned() -> DependencyError {
    dep(
        "dependency_manager_unpinned",
        "packageManager must declare an exact npm, pnpm or yarn version",
    )
}

/// A pinned `name[extras]==version` requirement line without options, paths or indexes.
pub fn pinned_requirement(line: &str) -> bool {
    let Some((name, version)) = line.split_once("==") else {
        return false;
    };
    let (base, extras) = match name.find('[') {
        Some(i) => (&name[..i], Some(&name[i..])),
        None => (name, None),
    };
    let base_ok = !base.is_empty()
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    let extras_ok = extras.is_none_or(|e| {
        e.len() > 2
            && e.ends_with(']')
            && e[1..e.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b',' | b'.' | b'-'))
    });
    let version_ok = !version.is_empty()
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'!' | b'-'));
    base_ok && extras_ok && version_ok
}

/// The default Python for creating a virtual environment.
pub fn console_python(selected: Option<&str>) -> String {
    selected.map(str::to_string).unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    })
}

fn venv_python(root: &Path) -> PathBuf {
    root.join(".kordlet-dependencies/python").join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    })
}

/// Resolves a JavaScript tool's argv to the selected runtime.
pub type Resolver<'a> = dyn Fn(&[String]) -> Result<Vec<String>, DependencyError> + 'a;

/// Where a dependency cache keeps its npm trees (`WarmWorktrees`, [`super::cache::store_npm`]).
pub const NPM_TREES: &str = "npm-trees";

/// What [`prepare`] needs besides the worktree and the commands.
pub struct Prepare<'a> {
    /// `WarmWorktrees`: the toolchain of the ready runtime, when the claim turned warm worktrees on. An npm package
    /// then takes its tree from the dependency cache by copy-on-write clone when a fresh install with the same inputs
    /// was stored, and a fresh install is stored ([`super::cache`]). `None` keeps v1's setup exactly.
    pub warm_npm: Option<super::cache::NpmToolchain>,
    pub exec: &'a dyn CommandExec,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
    pub emit: &'a dyn Fn(&str, Value),
    /// The command environment the caller built (worker metadata, runtime `PATH`).
    pub env: Vec<(String, String)>,
    pub secrets: Vec<String>,
    /// The runtime preflight's resolver for JavaScript tools, when a runtime is ready.
    pub command_resolver: Option<&'a Resolver<'a>>,
    pub python_executable: Option<String>,
    /// Where the package managers keep their caches (`npm-cache`, `corepack-cache`, `yarn-cache`, `pnpm-store`):
    /// `None` keeps v1's, the dependency cache itself. A job whose trusted commands run under Kordlet's OS profile
    /// names its project's own directory, the only one of them its installs may write.
    pub tools: Option<PathBuf>,
}

/// The package managers' cache directories below [`Prepare::tools`].
pub const TOOL_CACHES: &[&str] = &["npm-cache", "corepack-cache", "yarn-cache", "pnpm-store"];

fn digest_files(files: &[PathBuf], root: &Path) -> Result<std::collections::BTreeMap<String, String>, DependencyError> {
    let mut out = std::collections::BTreeMap::new();
    for path in files {
        out.insert(rel(path, root), hex::encode(Sha256::digest(file_bytes(path, root)?)));
    }
    Ok(out)
}

/// Whether a manifest or lockfile names a package on the local disk: a linked package (`"link": true`) or a `file:`
/// or `link:` specifier. Such a tree points outside itself and never comes from the cache.
fn names_local_package(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.get("link") == Some(&Value::Bool(true)) || map.values().any(names_local_package),
        Value::Array(items) => items.iter().any(names_local_package),
        Value::String(s) => s.starts_with("file:") || s.starts_with("link:"),
        _ => false,
    }
}

/// A configuration file npm reads, by its bytes: `None` when absent; `Err` when it cannot be read within the
/// manifest bound (the cache is then not used).
fn config_bytes(path: &Path) -> Result<Option<Vec<u8>>, ()> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() && m.len() <= MAX_MANIFEST => std::fs::read(path).map(Some).map_err(|_| ()),
        _ => Err(()),
    }
}

/// `WarmWorktrees`: the dependency-cache key of an npm package's tree ([`super::cache::npm_key`]) over `files` (the
/// digest of its manifest and lockfile), the toolchain, the project's and the user's `.npmrc` and every
/// `npm_config_*` variable the install sees (`set` over the worker's own environment). `None` when the tree may not
/// come from the cache: a package with workspaces or a local package, or a configuration file that cannot be read.
fn npm_cache_key(
    root: &Path,
    item: &Setup,
    files: &str,
    set: &[(String, String)],
    tool: &super::cache::NpmToolchain,
) -> Option<String> {
    if item.manager != "npm" {
        return None;
    }
    let manifest = json_file(&item.package.join("package.json"), root).ok()?;
    if truthy(manifest.get("workspaces")) || names_local_package(&manifest) {
        return None;
    }
    for lock in item.files.iter().skip(1) {
        if names_local_package(&json_file(lock, root).ok()?) {
            return None;
        }
    }
    let npm_reads = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.starts_with("npm_config_") || name == "home"
    };
    // A variable npm reads that is not text cannot be keyed: the cache is not used.
    let mut inherited = Vec::new();
    for (k, v) in std::env::vars_os() {
        match (k.into_string(), v.into_string()) {
            (Ok(k), Ok(v)) => inherited.push((k, v)),
            (Ok(k), Err(_)) if npm_reads(&k) => return None,
            (Err(k), _) if npm_reads(&k.to_string_lossy()) => return None,
            _ => {}
        }
    }
    let mut vars: std::collections::BTreeMap<String, String> = inherited
        .into_iter()
        .chain(set.iter().cloned())
        .filter(|(k, _)| npm_reads(k))
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    let home = vars.remove("home");
    let user = vars
        .get("npm_config_userconfig")
        .map(PathBuf::from)
        .or_else(|| home.map(|h| Path::new(&h).join(".npmrc")));
    let mut config: Vec<(String, Option<Vec<u8>>)> = vec![
        (
            "package/.npmrc".into(),
            config_bytes(&item.package.join(".npmrc")).ok()?,
        ),
        ("root/.npmrc".into(), config_bytes(&root.join(".npmrc")).ok()?),
    ];
    if let Some(user) = user {
        config.push(("user/.npmrc".into(), config_bytes(&user).ok()?));
    }
    config.extend(
        vars.into_iter()
            .map(|(k, v)| (format!("env:{k}"), Some(v.into_bytes()))),
    );
    Some(super::cache::npm_key(files, &config, tool))
}

/// Installs the declared dependencies once per manifest digest in one worktree (v1 `prepare`). Returns
/// `{"packages": [...], "python": <venv python or null>}`.
pub fn prepare(
    cwd: &Path,
    trusted: &[Vec<String>],
    state: &Path,
    opts: &Prepare<'_>,
) -> Result<Value, DependencyError> {
    let root = resolve(cwd);
    let marker = root.join(".git");
    let marker_ok = !is_symlink(&marker)
        && marker.is_file()
        && std::fs::metadata(&marker).map(|m| m.len() <= 8192).unwrap_or(false)
        && std::fs::read_to_string(&marker).is_ok_and(|t| t.starts_with("gitdir: "));
    if !marker_ok {
        return Err(dep(
            "dependency_scope",
            "Automatic dependency setup requires a worker-created isolated Git worktree",
        ));
    }
    prepare_inner(&root, trusted, state, opts).map_err(|e| match e {
        Inner::Dep(d) => d,
        Inner::Io => invalid(),
    })
}

enum Inner {
    Dep(DependencyError),
    Io,
}

impl From<DependencyError> for Inner {
    fn from(e: DependencyError) -> Self {
        Inner::Dep(e)
    }
}

impl From<std::io::Error> for Inner {
    fn from(_: std::io::Error) -> Self {
        Inner::Io
    }
}

fn prepare_inner(root: &Path, trusted: &[Vec<String>], state: &Path, opts: &Prepare<'_>) -> Result<Value, Inner> {
    kordlet_proc::private_dir(state)?;
    let record = state.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(root.to_string_lossy().as_bytes()))
    ));
    let saved: Map<String, Value> = if record.is_file() && !is_symlink(&record) {
        std::fs::read(&record)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let tools = opts.tools.as_deref().unwrap_or(state);
    let st = |name: &str| tools.join(name).to_string_lossy().into_owned();
    let mut set: Vec<(String, String)> = opts.env.clone();
    let unset: Vec<String> = ["PIP_TARGET", "PIP_PREFIX", "PIP_USER", "PYTHONHOME", "PYTHONPATH"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    set.retain(|(k, _)| !unset.contains(k));
    let devnull = if cfg!(windows) { "nul" } else { "/dev/null" };
    for (k, v) in [
        ("CI", "true".to_string()),
        ("npm_config_cache", st("npm-cache")),
        ("COREPACK_HOME", st("corepack-cache")),
        ("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0".into()),
        ("YARN_ENABLE_SCRIPTS", "false".into()),
        ("YARN_CACHE_FOLDER", st("yarn-cache")),
        ("YARN_ENABLE_GLOBAL_CACHE", "false".into()),
        ("PIP_CONFIG_FILE", devnull.into()),
        ("PIP_REQUIRE_VIRTUALENV", "true".into()),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1".into()),
    ] {
        set.retain(|(n, _)| n != k);
        set.push((k.to_string(), v));
    }
    let mut setup: Vec<Setup> = Vec::new();
    for package in package_roots(root, trusted)? {
        let manifest = json_file(&package.join("package.json"), root)?;
        if !["dependencies", "devDependencies", "optionalDependencies", "workspaces"]
            .iter()
            .any(|k| truthy(manifest.get(*k)))
        {
            continue;
        }
        setup.push(javascript(root, &package)?);
    }
    let requirements = root.join("requirements.txt");
    let python_commands = trusted.iter().any(|a| a.first().is_some_and(|f| is_python_command(f)));
    if exists(&requirements) && python_commands {
        let text = String::from_utf8_lossy(&file_bytes(&requirements, root)?).into_owned();
        let lines: Vec<&str> = text
            .lines()
            .map(|l| l.split('#').next().unwrap_or_default().trim())
            .filter(|l| !l.is_empty())
            .collect();
        if lines.iter().any(|l| !pinned_requirement(l)) {
            return Err(dep(
                "dependency_requirements_policy",
                "Automatic Python setup supports pinned package==version requirements without executable/path/index directives",
            )
            .into());
        }
        if !lines.is_empty() {
            let python = venv_python(root);
            setup.push(Setup {
                package: root.to_path_buf(),
                files: vec![requirements.clone()],
                argv: vec![
                    python.to_string_lossy().into_owned(),
                    "-m".into(),
                    "pip".into(),
                    "install".into(),
                    "--only-binary=:all:".into(),
                    "--no-input".into(),
                    "-r".into(),
                    requirements.to_string_lossy().into_owned(),
                ],
                artifact: python,
                manager: "python".into(),
            });
        }
    }
    let refs: Vec<&str> = opts.secrets.iter().map(String::as_str).collect();
    let mut results = Vec::new();
    let mut current = Map::new();
    let started = now_s();
    for item in &setup {
        let before = digest_files(&item.files, root)?;
        let digest = hex::encode(Sha256::digest(
            serde_json::to_string(&before).unwrap_or_default().as_bytes(),
        ));
        let key = format!("{}:{}", rel(&item.package, root), item.manager);
        if is_symlink(&item.artifact) || (exists(&item.artifact) && !inside(&item.artifact, root)) {
            return Err(dep(
                "dependency_scope",
                "Dependency runtime directory must stay inside the isolated worktree",
            )
            .into());
        }
        if saved.get(&key).and_then(Value::as_str) == Some(digest.as_str()) && exists(&item.artifact) {
            current.insert(key, json!(digest));
            results.push(json!({"manager": item.manager, "path": rel(&item.package, root), "status": "cached", "lock_sha256": digest}));
            continue;
        }
        if (opts.cancelled)() {
            return Err(dep(
                "dependency_cancelled",
                "Dependency setup was cancelled before execution",
            )
            .into());
        }
        // `WarmWorktrees`: an npm tree a fresh install with the same inputs stored is cloned instead of installed,
        // checked against its seal; on any miss setup installs as before.
        let trees = state.join(NPM_TREES);
        let tree_key = match &opts.warm_npm {
            Some(tool) if cfg!(unix) => npm_cache_key(root, item, &digest, &set, tool),
            _ => None,
        }
        .filter(|_| kordlet_proc::private_dir(&trees).is_ok());
        if let Some(tree_key) = tree_key.as_deref().filter(|k| super::cache::has_npm(&trees, k)) {
            let cleared = !exists(&item.artifact) || std::fs::remove_dir_all(&item.artifact).is_ok();
            if cleared && let Ok(Some(seal)) = super::cache::clone_npm(&trees, tree_key, &item.artifact) {
                if digest_files(&item.files, root)? != before {
                    return Err(dep(
                        "dependency_lock_changed",
                        "Dependency installer changed a declared manifest/lockfile; source verification stopped",
                    )
                    .into());
                }
                current.insert(key, json!(digest));
                results.push(
                    json!({"manager": item.manager, "path": rel(&item.package, root), "status": "cloned",
                    "lock_sha256": digest, "scripts": "disabled",
                    "cache": {"used": true, "how": "clone", "key": tree_key, "tree_sha256": seal}}),
                );
                continue;
            }
        }
        (opts.emit)(
            "command.started",
            json!({"stage": "dependencies", "manager": item.manager, "path": rel(&item.package, root)}),
        );
        let mut tail: Vec<String> = Vec::new();
        let mut line = |_: Channel, text: &str| {
            tail.push(
                kordlet_secrets::redact::redact_with(text, &refs)
                    .chars()
                    .take(700)
                    .collect(),
            );
            if tail.len() > 6 {
                tail.remove(0);
            }
        };
        if item.manager == "python" && !item.artifact.is_file() {
            let argv = vec![
                console_python(opts.python_executable.as_deref()),
                "-m".into(),
                "venv".into(),
                root.join(".kordlet-dependencies/python").to_string_lossy().into_owned(),
            ];
            let mut req = CommandRequest::new(argv, root, Duration::from_secs(120));
            req.set = set.clone();
            req.unset = unset.clone();
            let outcome = opts.exec.run(&req, &mut line, opts.cancelled).map_err(exec_failure)?;
            if outcome.failed() {
                return Err(dep(
                    "dependency_install_failed",
                    &format!("Python environment setup failed. {}", tail.join("\n")),
                )
                .into());
            }
        }
        let mut command = item.argv.clone();
        if item.manager == "npm" {
            command.extend(["--cache".to_string(), st("npm-cache")]);
        } else if item.manager == "pnpm" {
            command.extend(["--store-dir".to_string(), st("pnpm-store")]);
        }
        let executable = if item.manager == "python" {
            command.clone()
        } else if let Some(resolver) = opts.command_resolver {
            resolver(&command)?
        } else {
            let path = set
                .iter()
                .rev()
                .find(|(k, _)| k == "PATH")
                .map(|(_, v)| OsString::from(v));
            resolve_command(
                &command,
                cfg!(windows),
                path.as_deref().or(std::env::var_os("PATH").as_deref()),
            )?
        };
        let elapsed = now_s() - started;
        if elapsed >= SETUP_BUDGET.as_secs_f64() {
            return Err(dep(
                "dependency_timeout",
                "Dependency setup exceeded its bounded time budget",
            )
            .into());
        }
        let remaining = (SETUP_BUDGET.as_secs_f64() - elapsed).max(1.0);
        let mut req = CommandRequest::new(executable, &item.package, Duration::from_secs_f64(remaining));
        req.set = set.clone();
        req.unset = unset.clone();
        let outcome = opts.exec.run(&req, &mut line, opts.cancelled).map_err(exec_failure)?;
        (opts.emit)(
            "command.completed",
            json!({"stage": "dependencies", "manager": item.manager, "returncode": outcome.returncode, "error": outcome.error}),
        );
        let after = digest_files(&item.files, root)?;
        if after != before {
            return Err(dep(
                "dependency_lock_changed",
                "Dependency installer changed a declared manifest/lockfile; source verification stopped",
            )
            .into());
        }
        if outcome.failed() {
            let reason = if outcome.error.as_deref() == Some("cancelled") {
                "dependency_cancelled"
            } else {
                "dependency_install_failed"
            };
            return Err(dep(
                reason,
                &format!("Declared dependency installation failed. {}", tail.join("\n")),
            )
            .into());
        }
        if !exists(&item.artifact) {
            return Err(dep(
                "dependency_install_incomplete",
                "Dependency installer returned success without its declared runtime files",
            )
            .into());
        }
        current.insert(key, json!(digest));
        let mut entry = json!({"manager": item.manager, "path": rel(&item.package, root), "status": "installed",
            "lock_sha256": digest, "argv": command, "returncode": outcome.returncode, "duration_s": outcome.duration_s,
            "scripts": "disabled"});
        // `WarmWorktrees`: the tree `npm ci` just installed, before anything else ran here, is stored for the next slot.
        if let Some(tree_key) = &tree_key {
            let stored = super::cache::store_npm(&item.artifact, &trees, tree_key).unwrap_or(false);
            entry["cache"] = json!({"used": false, "stored": stored, "key": tree_key});
        }
        results.push(entry);
    }
    kordlet_proc::atomic_write(&record, Value::Object(current).to_string().as_bytes(), true)?;
    let python = setup
        .iter()
        .any(|s| s.manager == "python")
        .then(|| venv_python(root).to_string_lossy().into_owned());
    Ok(json!({"packages": results, "python": python}))
}

fn exec_failure(e: ExecError) -> DependencyError {
    match e {
        ExecError::Missing => dep("dependency_tool_missing", "Required worker executable is unavailable"),
        _ => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Plays an installer: records the request and runs a closure on the worktree.
    struct FakeExec {
        calls: Mutex<Vec<CommandRequest>>,
        act: Box<dyn Fn(&CommandRequest) -> CommandOutcome + Send + Sync>,
    }

    impl CommandExec for FakeExec {
        fn run(
            &self,
            req: &CommandRequest,
            on_line: &mut dyn FnMut(Channel, &str),
            _: &(dyn Fn() -> bool + Sync),
        ) -> Result<CommandOutcome, ExecError> {
            self.calls.lock().unwrap().push(req.clone());
            let planted = ["installer says token=sk", "-ant-api03-", &"A".repeat(32)].concat();
            on_line(Channel::Stderr, &planted);
            Ok((self.act)(req))
        }
    }

    fn ok() -> CommandOutcome {
        CommandOutcome {
            returncode: Some(0),
            error: None,
            duration_s: 0.1,
        }
    }

    fn worktree() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".git"), "gitdir: /elsewhere\n").unwrap();
        (dir, root)
    }

    fn npm_project(root: &Path) {
        std::fs::write(root.join("package.json"), r#"{"devDependencies":{"left-pad":"1.3.0"}}"#).unwrap();
        std::fs::write(root.join("package-lock.json"), r#"{"packages":{}}"#).unwrap();
    }

    fn run(root: &Path, state: &Path, exec: &FakeExec) -> Result<Value, DependencyError> {
        run_warm(root, state, exec, None)
    }

    fn run_warm(
        root: &Path,
        state: &Path,
        exec: &FakeExec,
        warm_npm: Option<super::super::cache::NpmToolchain>,
    ) -> Result<Value, DependencyError> {
        let opts = Prepare {
            warm_npm,
            exec,
            cancelled: &|| false,
            emit: &|_, _| {},
            env: vec![("PYTHONPATH".into(), "/x".into())],
            secrets: vec![],
            command_resolver: Some(&|argv: &[String]| Ok(argv.to_vec())),
            python_executable: None,
            tools: None,
        };
        prepare(root, &[vec!["npm".into(), "test".into()]], state, &opts)
    }

    fn installer() -> FakeExec {
        FakeExec {
            calls: Mutex::new(Vec::new()),
            act: Box::new(|req| {
                std::fs::create_dir_all(req.cwd.join("node_modules")).unwrap();
                ok()
            }),
        }
    }

    #[test]
    fn npm_ci_runs_without_scripts_and_a_second_run_is_cached() {
        let (dir, root) = worktree();
        npm_project(&root);
        let exec = installer();
        let state = dir.path().join("state");
        let first = run(&root, &state, &exec).unwrap();
        assert_eq!(first["packages"][0]["status"], "installed");
        assert_eq!(first["packages"][0]["scripts"], "disabled");
        let calls = exec.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].argv.contains(&"--ignore-scripts".to_string()));
        assert!(calls[0].argv.contains(&"--prefix".to_string()));
        assert!(calls[0].unset.contains(&"PYTHONPATH".to_string()));
        assert!(!calls[0].set.iter().any(|(k, _)| k == "PYTHONPATH"));
        assert!(calls[0].set.contains(&("CI".into(), "true".into())));
        let second = run(&root, &state, &exec).unwrap();
        assert_eq!(second["packages"][0]["status"], "cached");
        assert_eq!(exec.calls.lock().unwrap().len(), 1);
    }

    // SANDBOX-COMMANDS-01: a job whose commands run under Kordlet's OS profile names its project's own package-manager
    // caches; the record of what was installed stays in the worker's dependency cache, and without them v1's paths stay.
    #[test]
    fn the_package_managers_caches_move_only_when_named() {
        let (dir, root) = worktree();
        npm_project(&root);
        let exec = installer();
        let state = dir.path().join("state");
        let tools = dir.path().join("project-tools");
        let opts = Prepare {
            warm_npm: None,
            exec: &exec,
            cancelled: &|| false,
            emit: &|_, _| {},
            env: vec![],
            secrets: vec![],
            command_resolver: Some(&|argv: &[String]| Ok(argv.to_vec())),
            python_executable: None,
            tools: Some(tools.clone()),
        };
        prepare(&root, &[vec!["npm".into(), "test".into()]], &state, &opts).unwrap();
        let call = exec.calls.lock().unwrap()[0].clone();
        let at = |name: &str| tools.join(name).to_string_lossy().into_owned();
        assert!(
            call.argv.ends_with(&["--cache".to_string(), at("npm-cache")]),
            "{:?}",
            call.argv
        );
        for (name, dir) in [
            ("npm_config_cache", "npm-cache"),
            ("COREPACK_HOME", "corepack-cache"),
            ("YARN_CACHE_FOLDER", "yarn-cache"),
        ] {
            assert!(
                call.set.contains(&(name.to_string(), at(dir))),
                "{name}: {:?}",
                call.set
            );
        }
        assert!(
            std::fs::read_dir(&state)
                .unwrap()
                .any(|e| e.unwrap().path().extension().is_some_and(|x| x == "json")),
            "the install record stays in the dependency cache"
        );
        let (dir, root) = worktree();
        npm_project(&root);
        let exec = installer();
        let state = dir.path().join("state");
        run(&root, &state, &exec).unwrap();
        let call = exec.calls.lock().unwrap()[0].clone();
        let v1 = state.join("npm-cache").to_string_lossy().into_owned();
        assert!(call.argv.ends_with(&["--cache".to_string(), v1.clone()]));
        assert!(call.set.contains(&("npm_config_cache".to_string(), v1)));
    }

    #[test]
    fn a_missing_lock_or_a_changed_lock_fails_closed() {
        let (dir, root) = worktree();
        std::fs::write(root.join("package.json"), r#"{"dependencies":{"a":"1.0.0"}}"#).unwrap();
        let exec = installer();
        let err = run(&root, &dir.path().join("s"), &exec).unwrap_err();
        assert_eq!(err.reason, "dependency_lock_missing");
        npm_project(&root);
        let mutating = FakeExec {
            calls: Mutex::new(Vec::new()),
            act: Box::new(|req| {
                std::fs::create_dir_all(req.cwd.join("node_modules")).unwrap();
                std::fs::write(req.cwd.join("package-lock.json"), "{}").unwrap();
                ok()
            }),
        };
        let err = run(&root, &dir.path().join("s"), &mutating).unwrap_err();
        assert_eq!(err.reason, "dependency_lock_changed");
    }

    #[test]
    fn the_primary_checkout_and_escaping_local_dependencies_are_refused() {
        let (dir, root) = worktree();
        npm_project(&root);
        std::fs::remove_file(root.join(".git")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let exec = installer();
        assert_eq!(
            run(&root, &dir.path().join("s"), &exec).unwrap_err().reason,
            "dependency_scope"
        );
        let (dir, root) = worktree();
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"x":"file:../../outside"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("package-lock.json"), "{}").unwrap();
        assert_eq!(
            run(&root, &dir.path().join("s"), &exec).unwrap_err().reason,
            "dependency_scope"
        );
        assert!(exec.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_install_has_a_bounded_redacted_tail_and_unpinned_managers_are_refused() {
        let (dir, root) = worktree();
        npm_project(&root);
        let failing = FakeExec {
            calls: Mutex::new(Vec::new()),
            act: Box::new(|_| CommandOutcome {
                returncode: Some(1),
                error: None,
                duration_s: 0.0,
            }),
        };
        let err = run(&root, &dir.path().join("s"), &failing).unwrap_err();
        assert_eq!(err.reason, "dependency_install_failed");
        assert!(!err.message.contains("AAAAAAAAAAAAAAAA"));
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"a":"1"},"packageManager":"pnpm@latest"}"#,
        )
        .unwrap();
        assert_eq!(
            run(&root, &dir.path().join("s"), &failing).unwrap_err().reason,
            "dependency_manager_unpinned"
        );
        assert_eq!(manager_pin("pnpm@9.1.0"), Some(("pnpm", "9.1.0")));
        assert_eq!(manager_pin("yarn@4.0.0+sha.abc"), Some(("yarn", "4.0.0+sha.abc")));
    }

    #[cfg(unix)]
    #[test]
    fn the_process_executor_sets_and_removes_variables_and_reports_a_missing_program() {
        let dir = tempfile::tempdir().unwrap();
        let mut req = CommandRequest::new(
            vec![
                "sh".into(),
                "-c".into(),
                "echo \"$KORDLET_X-${HOME:-none}\"; exit 3".into(),
            ],
            dir.path(),
            Duration::from_secs(20),
        );
        req.set = vec![("KORDLET_X".into(), "a b".into())];
        req.unset = vec!["HOME".into()];
        let mut lines = Vec::new();
        let outcome = ProcExec::default()
            .run(&req, &mut |c, l| lines.push((c, l.to_string())), &|| false)
            .unwrap();
        assert_eq!(outcome.returncode, Some(3));
        assert_eq!(lines, vec![(Channel::Stdout, "a b-none".to_string())]);
        req.argv = vec!["kordlet-no-such-program".into()];
        assert_eq!(
            ProcExec::default().run(&req, &mut |_, _| {}, &|| false),
            Err(ExecError::Missing)
        );
    }

    #[test]
    fn python_requirements_must_be_pinned() {
        assert!(pinned_requirement("requests==2.31.0"));
        assert!(pinned_requirement("uvicorn[standard]==0.30.0"));
        for bad in [
            "requests>=2",
            "-e .",
            "--index-url x",
            "pkg @ file:///x",
            "pkg==1.0 ; extra",
        ] {
            assert!(!pinned_requirement(bad), "{bad}");
        }
        let (dir, root) = worktree();
        std::fs::write(root.join("requirements.txt"), "requests>=2\n").unwrap();
        let exec = installer();
        let opts = Prepare {
            warm_npm: None,
            exec: &exec,
            cancelled: &|| false,
            emit: &|_, _| {},
            env: vec![],
            secrets: vec![],
            command_resolver: None,
            python_executable: None,
            tools: None,
        };
        let err = prepare(
            &root,
            &[vec!["@python".into(), "-m".into(), "pytest".into()]],
            &dir.path().join("s"),
            &opts,
        )
        .unwrap_err();
        assert_eq!(err.reason, "dependency_requirements_policy");
    }

    mod warm {
        use super::super::super::cache::{self, NpmToolchain};
        use super::*;

        fn tool(node: &str) -> NpmToolchain {
            NpmToolchain {
                node: node.into(),
                npm: "10.2.4".into(),
                npm_path: "/opt/node/lib/node_modules/npm/bin/npm-cli.js".into(),
                platform: cache::platform("arm64"),
            }
        }

        /// Plays `npm ci`: a package, a `.bin` link and npm's hidden lockfile.
        fn npm_ci() -> FakeExec {
            FakeExec {
                calls: Mutex::new(Vec::new()),
                act: Box::new(|req| {
                    let modules = req.cwd.join("node_modules");
                    let _ = std::fs::remove_dir_all(&modules);
                    std::fs::create_dir_all(modules.join("left-pad")).unwrap();
                    std::fs::write(modules.join("left-pad/index.js"), "module.exports = 1;\n").unwrap();
                    std::fs::write(modules.join("left-pad/package.json"), "{}\n").unwrap();
                    std::fs::write(modules.join(".package-lock.json"), "{}\n").unwrap();
                    #[cfg(unix)]
                    {
                        std::fs::create_dir_all(modules.join(".bin")).unwrap();
                        std::os::unix::fs::symlink("../left-pad/index.js", modules.join(".bin/left-pad")).unwrap();
                    }
                    ok()
                }),
            }
        }

        /// A worker's job directory with `n` worktrees of one npm project, and the worker's dependency cache.
        fn worker(n: usize) -> (tempfile::TempDir, Vec<PathBuf>, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let roots = (0..n)
                .map(|i| {
                    let root = dir.path().join(format!("wt-{i}"));
                    std::fs::create_dir_all(&root).unwrap();
                    std::fs::write(root.join(".git"), "gitdir: /elsewhere\n").unwrap();
                    npm_project(&root);
                    root
                })
                .collect();
            let state = dir.path().join("dependency-cache");
            (dir, roots, state)
        }

        fn calls(exec: &FakeExec) -> usize {
            exec.calls.lock().unwrap().len()
        }

        // STOP-REMINDERS-01 (P4-13 first step): with warm worktrees, the next worktree of the same npm project on the
        // same toolchain gets the tree a fresh install stored, by copy-on-write clone (never a hard link), checked
        // against its seal, and the receipt says the cache was used. Where the filesystem does not clone, every
        // worktree installs as before.
        #[cfg(unix)]
        #[test]
        fn the_next_worktree_clones_the_stored_npm_tree_and_its_receipt_says_so() {
            use std::os::unix::fs::MetadataExt;
            let (dir, roots, state) = worker(3);
            let cow = cache::clones_between(dir.path(), &roots[0]);
            // APFS clones: on macOS this test always takes the clone path.
            assert!(
                cow || !cfg!(target_os = "macos"),
                "a temporary directory on APFS clones"
            );
            let exec = npm_ci();
            let first = run_warm(&roots[0], &state, &exec, Some(tool("20.11.1"))).unwrap();
            let installed = &first["packages"][0];
            assert_eq!(installed["status"], "installed");
            assert_eq!(installed["cache"]["used"], json!(false));
            assert_eq!(installed["cache"]["stored"], json!(cow));
            let key = installed["cache"]["key"].as_str().unwrap().to_string();
            let second = run_warm(&roots[1], &state, &exec, Some(tool("20.11.1"))).unwrap();
            let entry = &second["packages"][0];
            if !cow {
                assert_eq!(entry["status"], "installed");
                assert_eq!(calls(&exec), 2);
                return;
            }
            assert_eq!(entry["status"], "cloned", "{entry}");
            assert_eq!(calls(&exec), 1, "no second install");
            assert_eq!(entry["cache"]["used"], json!(true));
            assert_eq!(entry["cache"]["how"], "clone");
            assert_eq!(entry["cache"]["key"], json!(key));
            assert_eq!(entry["cache"]["tree_sha256"].as_str().unwrap().len(), 64);
            assert_eq!(entry["lock_sha256"], installed["lock_sha256"]);
            assert_eq!(entry["scripts"], "disabled");
            let modules = roots[1].join("node_modules");
            for f in ["left-pad/index.js", "left-pad/package.json", ".package-lock.json"] {
                assert_eq!(
                    std::fs::metadata(modules.join(f)).unwrap().nlink(),
                    1,
                    "{f} is not linked"
                );
            }
            assert_eq!(
                std::fs::read_link(modules.join(".bin/left-pad")).unwrap(),
                PathBuf::from("../left-pad/index.js")
            );
            // A write in one clone stays there: the third worktree gets the stored tree unchanged.
            std::fs::write(modules.join("left-pad/index.js"), "patched\n").unwrap();
            let third = run_warm(&roots[2], &state, &exec, Some(tool("20.11.1"))).unwrap();
            assert_eq!(third["packages"][0]["status"], "cloned");
            assert_eq!(
                std::fs::read_to_string(roots[2].join("node_modules/left-pad/index.js")).unwrap(),
                "module.exports = 1;\n"
            );
            // The worktree's own record still answers a repeat run.
            let again = run_warm(&roots[1], &state, &exec, Some(tool("20.11.1"))).unwrap();
            assert_eq!(again["packages"][0]["status"], "cached");
            assert_eq!(calls(&exec), 1);
        }

        // STOP-REMINDERS-01 (P4-13 first step): a stored tree is never taken on another toolchain, with the flag off,
        // for a package with workspaces or local packages, or when it changed since it was sealed; each installs.
        // With the flag off the receipt is v1's, without a cache entry.
        #[test]
        fn a_stored_tree_is_taken_only_for_the_same_inputs_and_unchanged() {
            let (dir, roots, state) = worker(6);
            let cow = cfg!(unix) && cache::clones_between(dir.path(), &roots[0]);
            let exec = npm_ci();
            let first = run_warm(&roots[0], &state, &exec, Some(tool("20.11.1"))).unwrap();
            let key = first["packages"][0]["cache"]["key"].as_str().map(str::to_string);
            assert_eq!(key.is_some(), cfg!(unix));
            // Another Node version: another key, a fresh install.
            let other = run_warm(&roots[1], &state, &exec, Some(tool("22.1.0"))).unwrap();
            assert_eq!(other["packages"][0]["status"], "installed");
            if cfg!(unix) {
                assert_ne!(
                    other["packages"][0]["cache"]["key"],
                    first["packages"][0]["cache"]["key"]
                );
            }
            // The flag off: v1's setup and receipt.
            let off = run_warm(&roots[2], &state, &exec, None).unwrap();
            assert_eq!(off["packages"][0]["status"], "installed");
            assert!(off["packages"][0].get("cache").is_none(), "{off}");
            // Workspaces never come from the cache.
            std::fs::write(
                roots[3].join("package.json"),
                r#"{"devDependencies":{"left-pad":"1.3.0"},"workspaces":["packages/*"]}"#,
            )
            .unwrap();
            let spaces = run_warm(&roots[3], &state, &exec, Some(tool("20.11.1"))).unwrap();
            assert_eq!(spaces["packages"][0]["status"], "installed");
            assert!(spaces["packages"][0].get("cache").is_none(), "{spaces}");
            assert_eq!(calls(&exec), 4);
            // A project `.npmrc` shapes the tree: another key, a fresh install.
            std::fs::write(roots[5].join(".npmrc"), "omit=optional\n").unwrap();
            let configured = run_warm(&roots[5], &state, &exec, Some(tool("20.11.1"))).unwrap();
            assert_eq!(configured["packages"][0]["status"], "installed");
            if cfg!(unix) {
                assert_ne!(
                    configured["packages"][0]["cache"]["key"],
                    first["packages"][0]["cache"]["key"]
                );
            }
            assert_eq!(calls(&exec), 5);
            // The stored tree changed since it was sealed: the next worktree installs.
            if cow {
                let key = key.unwrap();
                std::fs::write(state.join(NPM_TREES).join(&key).join("left-pad/index.js"), "poisoned\n").unwrap();
                let fallback = run_warm(&roots[4], &state, &exec, Some(tool("20.11.1"))).unwrap();
                assert_eq!(fallback["packages"][0]["status"], "installed", "{fallback}");
                assert_eq!(fallback["packages"][0]["cache"]["used"], json!(false));
                assert_eq!(
                    fallback["packages"][0]["cache"]["stored"],
                    json!(true),
                    "the fresh tree replaces it"
                );
                assert_eq!(calls(&exec), 6);
                assert_eq!(
                    std::fs::read_to_string(roots[4].join("node_modules/left-pad/index.js")).unwrap(),
                    "module.exports = 1;\n"
                );
            }
        }
    }
}
