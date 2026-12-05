//! The Rust worker as a system under test: `kordlet worker run` processes against v1's controller (`rust-worker`) or
//! against the Rust controller (`rust`).
//!
//! The controller side is the Python oracle's or the Rust controller's system under test, started on a copy of the fixture whose process workers are marked as
//! scripted, so the oracle starts no Python worker of its own but still writes their credentials. This module then
//! writes each process worker's v1 `worker.json` (the same keys the oracle's worker reads; the worker's own reader
//! takes v1's format as an imported enrollment) and starts the `kordlet` binary on it. Every worker names its fake
//! provider binaries by explicit path, so no real provider CLI is ever resolved.
//!
//! The binary comes from `KORDLET_WORKER_BIN` when that names a file, else from one build per test process:
//! `cargo build -p kordlet-cli --features test-clock` (the feature set of the controller's system under test, so the
//! two share one build; never `--workspace`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::python_sut::PythonSut;
use crate::rust_controller_sut::RustControllerSut;
use crate::scenario::Fixture;
use crate::sut::{CLOCK_ENV, Endpoints, HttpRequest, HttpResponse, Sut, SutError};

/// The environment variable that names a prebuilt `kordlet` binary for the workers.
pub const BIN_ENV: &str = "KORDLET_WORKER_BIN";

static BINARY: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The worker binary: the environment's, or the one this process builds once.
fn binary(repo_root: &Path) -> Result<PathBuf, SutError> {
    if let Some(path) = std::env::var_os(BIN_ENV).map(PathBuf::from)
        && path.is_file()
    {
        return Ok(path);
    }
    BINARY
        .get_or_init(|| build_binary(repo_root))
        .clone()
        .map_err(SutError::Start)
}

/// Builds the worker binary now, so the first scenarios do not spend their time limits on the build.
pub fn prepare(repo_root: &Path) -> Result<PathBuf, String> {
    binary(repo_root).map_err(|e| e.to_string())
}

fn build_binary(repo_root: &Path) -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "build",
            "--locked",
            "-q",
            "-p",
            "kordlet-cli",
            "--features",
            "test-clock",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run cargo to build the worker: {e}"))?;
    if !out.status.success() {
        return Err("cargo could not build `kordlet-cli --features test-clock`".to_string());
    }
    let mut found = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if message["reason"] == "compiler-artifact"
            && message["target"]["name"] == "kordlet"
            && let Some(exe) = message["executable"].as_str()
        {
            found = Some(PathBuf::from(exe));
        }
    }
    found.ok_or_else(|| "cargo built no `kordlet` executable".to_string())
}

/// A controller with Rust workers.
pub struct RustWorkerSut {
    name: &'static str,
    repo_root: PathBuf,
    controller: Box<dyn Sut + Send>,
    workdir: PathBuf,
    port: u16,
    workers: BTreeMap<String, Child>,
}

impl RustWorkerSut {
    /// A system under test that runs the v1 controller and the Rust worker of this repository.
    pub fn new(repo_root: &Path) -> RustWorkerSut {
        RustWorkerSut::over("rust-worker", repo_root, Box::new(PythonSut::new(repo_root)))
    }

    /// A system under test that runs the Rust controller and the Rust worker of this repository.
    pub fn with_rust_controller(repo_root: &Path) -> RustWorkerSut {
        RustWorkerSut::over("rust", repo_root, Box::new(RustControllerSut::new(repo_root)))
    }

    fn over(name: &'static str, repo_root: &Path, controller: Box<dyn Sut + Send>) -> RustWorkerSut {
        RustWorkerSut {
            name,
            repo_root: repo_root.to_path_buf(),
            controller,
            workdir: PathBuf::new(),
            port: 0,
            workers: BTreeMap::new(),
        }
    }

    /// Writes one process worker's `worker.json` and starts the worker on it.
    fn start_worker(&mut self, fx: &Fixture, id: &str) -> Result<(), SutError> {
        let clock = self.workdir.join("clock");
        let child = spawn_worker(&self.repo_root, fx, id, &self.workdir, self.port, &clock)?;
        self.workers.insert(id.to_string(), child);
        Ok(())
    }
}

/// Writes one process worker's v1 `worker.json` under `<workdir>/workers/<id>` and starts `kordlet worker run` on it,
/// against the controller on loopback `port`, with the token file `<workdir>/keys/worker-<id>.key` that the
/// controller's system under test wrote, reading the clock control file `clock`. A drill with Rust workers
/// (`crate::rust_controller_sut::Drill`) starts them through this as well.
pub(crate) fn spawn_worker(
    repo_root: &Path,
    fx: &Fixture,
    id: &str,
    workdir: &Path,
    port: u16,
    clock: &Path,
) -> Result<Child, SutError> {
    let rt = &fx.runtime;
    let w = fx
        .workers
        .iter()
        .find(|w| w.id == id && w.kind == "process")
        .ok_or_else(|| SutError::Protocol(format!("no process worker `{id}` in the fixture")))?;
    let dir = workdir.join("workers").join(&w.id);
    std::fs::create_dir_all(&dir)?;
    let token_file = workdir.join("keys").join(format!("worker-{}.key", w.id));
    let mut harnesses = Map::new();
    for h in &w.harnesses {
        if let Some(bin) = rt.fake_clis.get(h) {
            harnesses.insert(h.clone(), json!({"binary": bin.to_string_lossy(), "transport": "exec"}));
        }
    }
    let mut projects = Map::new();
    for p in &w.projects {
        let root = rt.vars.get(&format!("repo.{p}")).cloned().unwrap_or(Value::Null);
        let mut entry = Map::new();
        entry.insert("root".into(), root);
        // The trusted commands a scenario's project enrolls, the same on both sides as an owner enrolls them: the
        // tests, and a workflow template's capture profile and observation commands.
        for key in ["test_commands", "capture", "observe_commands"] {
            if let Some(value) = rt.projects.get(p).and_then(|c| c.get(key)) {
                entry.insert(key.into(), value.clone());
            }
        }
        projects.insert(p.clone(), Value::Object(entry));
    }
    let mut config = Map::new();
    config.insert("id".into(), json!(w.id));
    config.insert(
        "machine".into(),
        json!(w.machine.clone().unwrap_or_else(|| w.id.clone())),
    );
    config.insert("controller".into(), json!(format!("http://127.0.0.1:{port}")));
    config.insert("token_file".into(), json!(token_file.to_string_lossy()));
    config.insert("state_dir".into(), json!(dir.join("state").to_string_lossy()));
    config.insert("poll_s".into(), json!(1));
    // The host's free disk is not part of a scenario: under the default floor (40 GiB) every finished checkout
    // is removed as disk pressure. A scenario that is about the floor sets it in `extra`.
    config.insert("min_free_disk_gb".into(), json!(1));
    config.insert("capacity".into(), json!(w.capacity));
    config.insert("harnesses".into(), Value::Object(harnesses));
    config.insert("projects".into(), Value::Object(projects));
    for (k, v) in &w.extra {
        config.insert(
            k.clone(),
            crate::scenario::substitute(v, &rt.vars).map_err(SutError::Start)?,
        );
    }
    let path = dir.join("worker.json");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&Value::Object(config)).unwrap_or_default(),
    )?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("worker.log"))?;
    // Git sees no developer configuration (signing, hooks); the worker sets the commit identity itself.
    let git_config = dir.join("gitconfig");
    std::fs::write(&git_config, "")?;
    let bin = binary(repo_root)?;
    crate::sut::sut_command(&bin)
        .arg("worker")
        .arg("run")
        .arg("--config")
        .arg(&path)
        .env(CLOCK_ENV, clock)
        .env("RUST_LOG", "warn")
        .env("GIT_CONFIG_GLOBAL", &git_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // The worker's own environment as the v1 SUT starts its worker: a scenario checks that a child keeps it.
        .env("PYTHONUNBUFFERED", "1")
        // Hermetic: the worker never sees the developer's home, their CLI configuration or the PATH entries
        // where real claude and codex installs live, and only the configured fake binaries resolve.
        .env("HOME", &dir)
        .env("PATH", path_without_home())
        .env(kordlet_exec::probe::STRICT_BINARY_ENV, "1")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| SutError::Start(format!("cannot start worker {}: {e}", w.id)))
}

impl Sut for RustWorkerSut {
    fn name(&self) -> &str {
        self.name
    }

    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        self.workdir = fx.runtime.workdir.join("sut");
        // The oracle starts the controller and writes every worker's credentials; for a fixture whose workers are
        // all scripted it starts no worker.
        let mut scripted = fx.clone();
        for w in &mut scripted.workers {
            w.kind = "scripted".to_string();
        }
        let endpoints = self.controller.start(&scripted)?;
        self.port = endpoints
            .base_url
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .ok_or_else(|| SutError::Start("the controller reported no port".into()))?;
        let ids: Vec<String> = fx
            .workers
            .iter()
            .filter(|w| w.kind == "process")
            .map(|w| w.id.clone())
            .collect();
        // A worker whose first registration finds no controller exits (as v1's does). The listener is bound before
        // the controller says it listens, but it may not answer yet: the workers start once it has answered once.
        if !ids.is_empty() {
            self.controller
                .http(&crate::sut::HttpRequest::new("GET", "/health"))
                .map_err(|e| SutError::Start(format!("the controller does not answer: {e}")))?;
        }
        for id in ids {
            self.start_worker(fx, &id)?;
        }
        Ok(endpoints)
    }

    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
        self.controller.http(req)
    }

    fn advance_clock(&mut self, by: Duration) -> Result<(), SutError> {
        self.controller.advance_clock(by)
    }

    fn now_us(&self) -> i64 {
        self.controller.now_us()
    }

    fn tick(&mut self) -> Result<(), SutError> {
        self.controller.tick()
    }

    fn restart_controller(&mut self) -> Result<(), SutError> {
        self.controller.restart_controller()
    }

    fn kill_worker(&mut self, id: &str) -> Result<(), SutError> {
        let mut child = self
            .workers
            .remove(id)
            .ok_or_else(|| SutError::Protocol(format!("no running process worker `{id}`")))?;
        child.kill()?;
        let _ = child.wait();
        Ok(())
    }

    fn state_dirs(&self) -> Vec<PathBuf> {
        self.controller.state_dirs()
    }

    fn stop(&mut self) {
        for (_, mut child) in std::mem::take(&mut self.workers) {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.controller.stop();
    }
}

impl Drop for RustWorkerSut {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The developer's `PATH` without the entries inside their home directory, where per-user installs of the real
/// claude and codex CLIs live (`~/.local/bin`, version managers). System tool order is kept, so the interpreter and
/// git the scenarios expect are found as before.
fn path_without_home() -> std::ffi::OsString {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let kept: Vec<std::path::PathBuf> = std::env::split_paths(&path)
        .filter(|p| p.is_absolute() && home.as_ref().is_none_or(|h| !p.starts_with(h)))
        .collect();
    std::env::join_paths(kept).unwrap_or_default()
}
