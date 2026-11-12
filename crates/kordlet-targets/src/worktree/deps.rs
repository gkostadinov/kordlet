//! Declared dependency setup in an isolated job worktree, and the trusted command executor it shares with the
//! command stage and the runtime preflight.
//!
//! Setup installs only what the project declares, once per manifest digest and worktree: npm through `npm ci` with
//! a lockfile, pnpm and Yarn through the exact Corepack pin, Python from pinned `name==version` requirements into a
//! worktree virtual environment. Lifecycle scripts never run, every manifest and lockfile is hashed before and after
//! the install (a change stops verification), and the install is isolated from the owner's source: it runs only in a
//! worker-created worktree, never in the enrolled root.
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

/// What [`prepare`] needs besides the worktree and the commands.
pub struct Prepare<'a> {
    pub exec: &'a dyn CommandExec,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
    pub emit: &'a dyn Fn(&str, Value),
    /// The command environment the caller built (worker metadata, runtime `PATH`).
    pub env: Vec<(String, String)>,
    pub secrets: Vec<String>,
    /// The runtime preflight's resolver for JavaScript tools, when a runtime is ready.
    pub command_resolver: Option<&'a Resolver<'a>>,
    pub python_executable: Option<String>,
}

fn digest_files(files: &[PathBuf], root: &Path) -> Result<std::collections::BTreeMap<String, String>, DependencyError> {
    let mut out = std::collections::BTreeMap::new();
    for path in files {
        out.insert(rel(path, root), hex::encode(Sha256::digest(file_bytes(path, root)?)));
    }
    Ok(out)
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
    let st = |name: &str| state.join(name).to_string_lossy().into_owned();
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
        results.push(
            json!({"manager": item.manager, "path": rel(&item.package, root), "status": "installed",
            "lock_sha256": digest, "argv": command, "returncode": outcome.returncode, "duration_s": outcome.duration_s,
            "scripts": "disabled"}),
        );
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
        let opts = Prepare {
            exec,
            cancelled: &|| false,
            emit: &|_, _| {},
            env: vec![("PYTHONPATH".into(), "/x".into())],
            secrets: vec![],
            command_resolver: Some(&|argv: &[String]| Ok(argv.to_vec())),
            python_executable: None,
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
            exec: &exec,
            cancelled: &|| false,
            emit: &|_, _| {},
            env: vec![],
            secrets: vec![],
            command_resolver: None,
            python_executable: None,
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
}
