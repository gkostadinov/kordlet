//! The Rust controller as a system under test: `kordlet controller` driven over the v1 HTTP API.
//!
//! The runner writes the scenario's fixture as a v1 `controller.json` (the same keys the Python oracle reads),
//! translates it with `kordlet_compat_v1::config_v1` into the `kordlet.toml` the controller reads, and starts the
//! `kordlet` binary built with the `test-clock` feature on a temporary directory, with `--test-clock` and
//! `KORDLET_TEST_CLOCK_FILE` together (build plan 3.8). Process workers are v1's Python worker, started through the
//! same shim as in the oracle, and read the same clock file. Requests go through `kordlet_net::Client`.
//!
//! The binary comes from `KORDLET_CONTROLLER_BIN` when that names a file, else from one build per test process:
//! `cargo build -p kordlet-cli --features test-clock` (never `--workspace`, which would unify the feature into a
//! release build).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::{Map, Value, json};

use crate::scenario::{Fixture, python_executable};
use crate::sut::{CLOCK_ENV, ControlClock, Endpoints, HttpRequest, HttpResponse, Sut, SutError};

/// The environment variable that names a prebuilt controller binary (it must have been built with `test-clock`).
pub const BIN_ENV: &str = "KORDLET_CONTROLLER_BIN";

/// What the controller prints once it listens.
const LISTENING: &str = "Kordlet controller listening on ";

/// How long a controller may take to start.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a stopping controller may take: its shutdown grace is ten seconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// v1's recovery clock runs every two seconds of real time; the Rust clock driver keeps that period in parity mode.
/// `tick` waits one full period and a margin so that at least one whole pass has run after the call.
const TICK_WAIT: Duration = Duration::from_millis(2600);

static BINARY: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The controller binary: the environment's, or the one this process builds once.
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

/// Builds the controller binary now, so the first scenarios do not spend their time limits on the build.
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
        .map_err(|e| format!("cannot run cargo to build the controller: {e}"))?;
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

/// The Rust controller with a Python worker.
pub struct RustControllerSut {
    repo_root: PathBuf,
    python: String,
    clock: Option<ControlClock>,
    workdir: PathBuf,
    config_path: PathBuf,
    config: toml::Table,
    data_dir: PathBuf,
    port: u16,
    run_dir: Option<tempfile::TempDir>,
    child: Option<Child>,
    workers: BTreeMap<String, Child>,
    runtime: tokio::runtime::Runtime,
    client: Client,
    grant: LiveGrant,
}

impl RustControllerSut {
    /// A system under test that runs the Rust controller of this repository.
    pub fn new(repo_root: &Path) -> RustControllerSut {
        RustControllerSut {
            repo_root: repo_root.to_path_buf(),
            python: python_executable(),
            clock: None,
            workdir: PathBuf::new(),
            config_path: PathBuf::new(),
            config: toml::Table::new(),
            data_dir: PathBuf::new(),
            port: 0,
            run_dir: None,
            child: None,
            workers: BTreeMap::new(),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime builds"),
            client: new_client(),
            grant: LiveGrant::issue("test conformance rust-controller"),
        }
    }

    /// The process workers whose process still runs.
    fn live_workers(&mut self) -> Vec<String> {
        live(&mut self.workers)
    }

    fn shim_path(&self) -> PathBuf {
        self.repo_root.join("conformance").join("python").join("sut_shim.py")
    }

    fn clock_path(&self) -> Result<PathBuf, SutError> {
        self.clock
            .as_ref()
            .map(|c| c.path().to_path_buf())
            .ok_or_else(|| SutError::Start("the clock file is not created".into()))
    }

    /// Writes the credential files and the v1 configuration, and answers the endpoints with the tokens.
    fn write_configs(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        let rt = &fx.runtime;
        let keys = self.workdir.join("keys");
        std::fs::create_dir_all(&keys)?;
        let secret = |name: &str, value: &str| -> Result<PathBuf, SutError> {
            let path = keys.join(format!("{name}.key"));
            write_private(&path, value)?;
            Ok(path)
        };
        let admin = rt.tokens.get("admin").cloned().unwrap_or_default();
        let mut config = Map::new();
        config.insert("data_dir".into(), json!(self.data_dir.to_string_lossy()));
        config.insert("token_file".into(), json!(secret("admin", &admin)?.to_string_lossy()));
        let mut worker_tokens = Map::new();
        let mut endpoints = Endpoints {
            admin_token: admin,
            ..Endpoints::default()
        };
        for w in &fx.workers {
            let t = rt.tokens.get(&format!("worker:{}", w.id)).cloned().unwrap_or_default();
            worker_tokens.insert(
                w.id.clone(),
                json!(secret(&format!("worker-{}", w.id), &t)?.to_string_lossy()),
            );
            endpoints.worker_tokens.insert(w.id.clone(), t);
        }
        config.insert("worker_tokens".into(), Value::Object(worker_tokens));
        let mut brains = Map::new();
        for b in &fx.brains {
            let t = rt.tokens.get(&format!("brain:{}", b.name)).cloned().unwrap_or_default();
            let path = secret(&format!("brain-{}", b.name), &t)?;
            brains.insert(
                b.name.clone(),
                json!({"token_file": path.to_string_lossy(), "scopes": b.scopes, "projects": b.projects}),
            );
            endpoints.brain_tokens.insert(b.name.clone(), t);
        }
        if !brains.is_empty() {
            config.insert("brain_tokens".into(), Value::Object(brains));
        }
        config.insert(
            "projects".into(),
            Value::Object(rt.projects.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        );
        for (k, v) in &rt.controller {
            config.insert(k.clone(), v.clone());
        }
        // The runner chooses the address: loopback, and a port the system picks.
        config.insert("host".into(), json!("127.0.0.1"));
        config.insert("port".into(), json!(0));
        let v1 = Value::Object(config);
        std::fs::write(
            self.workdir.join("controller.json"),
            serde_json::to_vec_pretty(&v1).unwrap_or_default(),
        )?;
        let translated = kordlet_compat_v1::config_v1::translate_in(&v1, Some(&self.workdir))
            .map_err(|e| SutError::Start(format!("the fixture's configuration cannot be translated: {e}")))?;
        self.config = translated.table;
        // The admin socket's path must fit a socket address (about 100 bytes), which a scenario's long working
        // directory does not, so the run directory is a short one of its own.
        let run = tempfile::Builder::new().prefix("kc-").tempdir()?;
        let server = self
            .config
            .entry("server")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(server) = server.as_table_mut() {
            server.insert(
                "run_dir".into(),
                toml::Value::String(run.path().to_string_lossy().into_owned()),
            );
        }
        self.run_dir = Some(run);
        // `cargo xtask conformance --flags a,b` turns parity-difference flags on in the controller under test.
        if let Ok(names) = std::env::var("KORDLET_CONFORMANCE_FLAGS") {
            let names: Vec<String> = if names.trim() == "all" {
                kordlet_types::Flag::ALL.iter().map(|f| f.to_string()).collect()
            } else {
                names
                    .split(',')
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .collect()
            };
            let flags: Vec<toml::Value> = names.into_iter().map(toml::Value::String).collect();
            self.config.insert("flags".into(), toml::Value::Array(flags));
        }
        self.save_config()?;
        Ok(endpoints)
    }

    /// Writes the configuration, the credential files and the clock file of a fixture, and starts nothing.
    fn prepare(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        self.workdir = fx.runtime.workdir.join("sut");
        std::fs::create_dir_all(&self.workdir)?;
        self.data_dir = self.workdir.join("controller-data");
        self.config_path = self.workdir.join("kordlet.toml");
        self.port = 0;
        self.clock = Some(ControlClock::create(&self.workdir.join("clock"))?);
        self.write_configs(fx)
    }

    /// Makes the next start listen on `port` and writes it into the configuration now, so an admin command that
    /// reads the configuration before the start sees the address the controller will have.
    fn pin_port(&mut self, port: u16) -> Result<(), SutError> {
        self.port = port;
        if let Some(server) = self.config.get_mut("server").and_then(toml::Value::as_table_mut) {
            server.insert("port".into(), toml::Value::Integer(i64::from(port)));
        }
        self.save_config()
    }

    fn save_config(&self) -> Result<(), SutError> {
        let text = toml::to_string_pretty(&self.config)
            .map_err(|e| SutError::Start(format!("the configuration cannot be written: {e}")))?;
        std::fs::write(&self.config_path, text)?;
        Ok(())
    }

    fn start_controller(&mut self) -> Result<(), SutError> {
        if self.port != 0 {
            // A restart listens on the address of the first start.
            if let Some(server) = self.config.get_mut("server").and_then(toml::Value::as_table_mut) {
                server.insert("port".into(), toml::Value::Integer(i64::from(self.port)));
            }
            self.save_config()?;
        }
        let bin = binary(&self.repo_root)?;
        let log_path = self.workdir.join("controller.log");
        let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
        let mut child = crate::sut::sut_command(&bin)
            .arg("controller")
            .arg("--config")
            .arg(&self.config_path)
            .arg("--test-clock")
            .env(CLOCK_ENV, self.clock_path()?)
            .env("RUST_LOG", "warn")
            .current_dir(&self.workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|e| SutError::Start(format!("cannot start {}: {e}", bin.display())))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SutError::Start("the controller has no standard output".into()))?;
        // A reader thread keeps the pipe drained after the first line, so the controller never blocks on it.
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    // Nobody listens any more; keep reading so the pipe stays open.
                    continue;
                }
            }
        });
        let deadline = Instant::now() + START_TIMEOUT;
        let addr = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(line) => {
                    if let Some(addr) = line.strip_prefix(LISTENING) {
                        break addr.trim().to_string();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Err(SutError::Start(format!(
                            "the controller exited with {status}; see {}",
                            log_path.display()
                        )));
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(SutError::Start(format!(
                            "the controller did not start in time; see {}",
                            log_path.display()
                        )));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = child.wait().map(|s| s.to_string()).unwrap_or_default();
                    return Err(SutError::Start(format!(
                        "the controller exited ({status}); see {}",
                        log_path.display()
                    )));
                }
            }
        };
        let port = addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .ok_or_else(|| {
                SutError::Start(format!(
                    "the controller reported an address that is not understood: {addr}"
                ))
            })?;
        self.port = port;
        self.child = Some(child);
        Ok(())
    }

    fn stop_controller(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        terminate(&mut child);
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn start_workers(&mut self, fx: &Fixture) -> Result<(), SutError> {
        let rt = &fx.runtime;
        for w in fx.workers.iter().filter(|w| w.kind == "process") {
            let dir = self.workdir.join("workers").join(&w.id);
            std::fs::create_dir_all(&dir)?;
            let token_file = self.workdir.join("keys").join(format!("worker-{}.key", w.id));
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
                if let Some(cmds) = rt.projects.get(p).and_then(|c| c.get("test_commands")) {
                    entry.insert("test_commands".into(), cmds.clone());
                }
                projects.insert(p.clone(), Value::Object(entry));
            }
            let mut config = Map::new();
            config.insert("id".into(), json!(w.id));
            config.insert(
                "machine".into(),
                json!(w.machine.clone().unwrap_or_else(|| w.id.clone())),
            );
            config.insert("controller".into(), json!(format!("http://127.0.0.1:{}", self.port)));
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
            let log = std::fs::File::create(dir.join("worker.log"))?;
            // Git sees no developer configuration (signing, hooks); v1 sets the commit identity itself.
            let git_config = dir.join("gitconfig");
            std::fs::write(&git_config, "")?;
            let child = crate::sut::sut_command(&self.python)
                .arg(self.shim_path())
                .arg("worker")
                .arg("--config")
                .arg(&path)
                .env(CLOCK_ENV, self.clock_path()?)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .env("PYTHONUNBUFFERED", "1")
                .env("GIT_CONFIG_GLOBAL", &git_config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|e| SutError::Start(format!("cannot start worker {}: {e}", w.id)))?;
            self.workers.insert(w.id.clone(), child);
        }
        Ok(())
    }
}

/// The ids of the processes in `children` that have not exited.
pub(crate) fn live(children: &mut BTreeMap<String, Child>) -> Vec<String> {
    children
        .iter_mut()
        .filter_map(|(id, child)| matches!(child.try_wait(), Ok(None)).then(|| id.clone()))
        .collect()
}

/// The runner's client to the controller on loopback. Its connect limit is the request limit, not the network default:
/// on a loaded machine the first connection to a freshly built controller can stall past 10 seconds.
fn new_client() -> Client {
    Client::new(
        NetPolicy::new()
            .with_max_body(64 * 1024 * 1024)
            .with_connect_timeout(Duration::from_secs(60)),
    )
}

/// Asks a child to stop the way a supervisor does (SIGTERM); elsewhere, kills it.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let asked = Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if asked {
            return;
        }
    }
    let _ = child.kill();
}

/// Writes a credential file readable only by its owner, as v1 requires.
fn write_private(path: &Path, value: &str) -> std::io::Result<()> {
    std::fs::write(path, value)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

impl Sut for RustControllerSut {
    fn name(&self) -> &str {
        "rust-controller"
    }

    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        let mut endpoints = self.prepare(fx)?;
        self.start_controller()?;
        endpoints.base_url = format!("http://127.0.0.1:{}", self.port);
        self.start_workers(fx)?;
        Ok(endpoints)
    }

    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
        if self.child.is_none() {
            return Err(SutError::Protocol("the controller is not running".into()));
        }
        let method = http::Method::from_bytes(req.method.as_bytes())
            .map_err(|_| SutError::Protocol(format!("`{}` is not an HTTP method", req.method)))?;
        let url = format!("http://127.0.0.1:{}{}", self.port, req.path);
        let bad = |e: kordlet_net::NetError| SutError::Protocol(e.to_string());
        let mut request = Request::new(method, &url).map_err(bad)?.timeout(req.timeout);
        for (name, value) in &req.headers {
            request = request.header(name, value).map_err(bad)?;
        }
        if let Some(raw) = &req.raw_body {
            request = request.body(raw.clone().into_bytes());
        } else if let Some(body) = &req.body {
            request = request.json(body);
        }
        let response = self
            .runtime
            .block_on(self.client.send(&self.grant, request))
            .map_err(bad)?;
        let content_type = response
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        Ok(HttpResponse {
            status: response.status.as_u16(),
            body_text: String::from_utf8_lossy(&response.body).into_owned(),
            content_type,
        })
    }

    fn advance_clock(&mut self, by: Duration) -> Result<(), SutError> {
        self.clock
            .as_mut()
            .ok_or_else(|| SutError::Protocol("not started".into()))?
            .advance(by)
            .map_err(SutError::from)
    }

    fn now_us(&self) -> i64 {
        self.clock
            .as_ref()
            .map(ControlClock::now_us)
            .unwrap_or_else(crate::sut::real_now_us)
    }

    /// The controller's clock driver passes every two seconds of real time on its own; this waits for one.
    fn tick(&mut self) -> Result<(), SutError> {
        if self.child.is_none() {
            return Err(SutError::Protocol("the controller is not running".into()));
        }
        std::thread::sleep(TICK_WAIT);
        Ok(())
    }

    fn restart_controller(&mut self) -> Result<(), SutError> {
        self.stop_controller();
        // The old process took its connections with it; a pooled one would fail the first request.
        self.client = new_client();
        self.start_controller()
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
        vec![self.data_dir.clone()]
    }

    fn stop(&mut self) {
        for (_, mut child) in std::mem::take(&mut self.workers) {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stop_controller();
    }
}

impl Drop for RustControllerSut {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------------------------------------- drills

/// The environment variable that turns a `rust-controller` run into a drill: `flip` or `handback`.
pub const DRILL_ENV: &str = "KORDLET_CONFORMANCE_DRILL";
/// The environment variable that holds a drill's seed (a decimal `u64`).
pub const DRILL_SEED_ENV: &str = "KORDLET_CONFORMANCE_DRILL_SEED";

/// How long one `kordlet admin flip` or `kordlet admin handback` may take in a drill.
const ADMIN_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a drill waits for its running process workers to have registered before it moves authority.
const REGISTRATION_WAIT: Duration = Duration::from_secs(60);

/// Which way a drill moves authority (`ARCHITECTURE.md` 11.5, "Drills").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrillKind {
    /// Start on the Python controller, flip to the Rust controller at a step boundary, finish on Rust.
    Flip,
    /// Start on the Rust controller, hand authority back to the Python controller at a step boundary, finish on
    /// Python.
    Handback,
}

impl DrillKind {
    /// Parses `flip` or `handback`.
    pub fn parse(text: &str) -> Result<DrillKind, String> {
        match text.trim() {
            "flip" => Ok(DrillKind::Flip),
            "handback" => Ok(DrillKind::Handback),
            other => Err(format!("unknown drill `{other}`; one of flip, handback")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            DrillKind::Flip => "flip",
            DrillKind::Handback => "handback",
        }
    }
}

/// The step boundary a drill moves authority at, from its seed and the scenario's name: `0..=steps`, where `i < steps`
/// is "before step `i + 1`" and `steps` is "after the last step, before the final expectations". The same seed gives
/// the same boundary for the same scenario, and different scenarios of one run get different ones.
pub fn drill_boundary(seed: u64, scenario: &str, steps: usize) -> usize {
    // FNV-1a of the name, mixed with the seed through splitmix64.
    let mut name = 0xcbf2_9ce4_8422_2325_u64;
    for b in scenario.bytes() {
        name ^= u64::from(b);
        name = name.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut z = (seed ^ name).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let choices = u64::try_from(steps).unwrap_or(u64::MAX - 1) + 1;
    usize::try_from(z % choices).unwrap_or(0)
}

/// `boundary` moved out of a scenario's `memory_steps`: a move before any step from `first + 1` to `last` would clear
/// state v1 keeps only in memory, so it happens before step `last + 1` instead (after the last step when `last` is it).
pub fn memory_safe_boundary(boundary: usize, memory_steps: Option<[usize; 2]>) -> usize {
    match memory_steps {
        Some([first, last]) if boundary >= first && boundary < last => last,
        _ => boundary,
    }
}

/// How a boundary reads in a report.
fn boundary_text(index: usize, steps: usize) -> String {
    if index >= steps {
        format!("after the last step ({steps})")
    } else {
        format!("before step {} of {steps}", index + 1)
    }
}

/// A conformance drill: one scenario runs on one controller until a step boundary chosen from the seed, authority
/// moves to the other controller through the real admin procedure, and the rest of the scenario, its expectations
/// included, runs there.
///
/// - **flip**: v1's controller and its Python workers start; at the boundary `kordlet admin flip` runs against v1's
///   database with `--exec-hooks`, whose hooks hand control back to the drill: `stop_v1` stops the Python controller,
///   `start_v1` (an abort) starts it again, `bind_rust` starts the Rust controller on v1's port and data. The Python
///   workers keep running and keep their leases across the swap. A boundary where a job is in its publication or
///   deploy critical section is passed over (the flip would wait for it, and a scripted worker cannot finish it
///   while the runner waits); the move happens at the next boundary without one.
/// - **handback**: the Rust controller and its Python workers start; at the boundary the controller is paused and
///   stopped, `kordlet admin handback --install-to` releases authority and installs the checked mirror into v1's data
///   directory, and v1's controller starts there on the Rust controller's port. A boundary where a merge or deploy
///   step runs is passed over for the same reason as in the flip: the handback refuses it
///   (`kordlet_compat_v1::handback::critical_running_in`).
///
/// Both procedures pause the controller; the drill resumes it afterwards unless the scenario had paused it itself.
/// The two systems keep one clock: every clock move goes to both control files.
///
/// The process workers are v1's Python worker (`--sut rust-controller`) or the Rust worker (`--sut rust`,
/// [`DrillWorkers::Rust`]). Rust workers are started by the drill itself against the first controller, with that
/// system's credentials and clock file, and keep running across the move as Python workers do. They speak the v1
/// protocol with capacity 1 on either side, which is what a handback leaves them with (`ARCHITECTURE.md` 11.5).
pub struct Drill {
    kind: DrillKind,
    seed: u64,
    scenario: String,
    area: String,
    planned: usize,
    steps: usize,
    /// The scenario's `memory_steps`: no move happens before any step from `first + 1` to `last`.
    memory_steps: Option<[usize; 2]>,
    moved_at: Option<usize>,
    notes: Vec<String>,
    repo_root: PathBuf,
    admin_token: String,
    python: crate::python_sut::PythonSut,
    rust: RustControllerSut,
    workers: DrillWorkers,
    /// The Rust process workers, when [`DrillWorkers::Rust`].
    rust_workers: BTreeMap<String, Child>,
    /// The scenario's fake CLI directory (`<workdir>/bin`).
    bin_dir: PathBuf,
}

/// Which worker a drill's process workers run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrillWorkers {
    /// v1's Python worker: `--sut rust-controller`.
    Python,
    /// The Rust worker (`kordlet worker run`): `--sut rust`.
    Rust,
}

impl DrillWorkers {
    /// The system under test a drill with these workers is reported and replayed as.
    pub fn sut(self) -> &'static str {
        match self {
            DrillWorkers::Python => "rust-controller",
            DrillWorkers::Rust => "rust",
        }
    }
}

impl Drill {
    /// The drill `KORDLET_CONFORMANCE_DRILL` asks for, or `None` when it is not set.
    pub fn from_env(
        sut: &str,
        repo_root: &Path,
        scenario: &crate::scenario::Scenario,
    ) -> Result<Option<Drill>, String> {
        let Some(kind) = std::env::var(DRILL_ENV).ok().filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        let kind = DrillKind::parse(&kind)?;
        let workers = match sut {
            "rust-controller" => DrillWorkers::Python,
            "rust" => DrillWorkers::Rust,
            _ => {
                return Err(format!(
                    "the {} drill runs with --sut rust-controller (Python workers) or --sut rust (Rust workers); \
                     `{sut}` has no drill",
                    kind.name()
                ));
            }
        };
        let seed = match std::env::var(DRILL_SEED_ENV) {
            Ok(text) => text
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("{DRILL_SEED_ENV} must be a number, not `{text}`"))?,
            Err(_) => u64::try_from(crate::sut::real_now_us()).unwrap_or(0),
        };
        Ok(Some(Drill::new(kind, seed, repo_root, scenario).with_workers(workers)))
    }

    /// A drill of `scenario` with this seed, with Python process workers.
    pub fn new(kind: DrillKind, seed: u64, repo_root: &Path, scenario: &crate::scenario::Scenario) -> Drill {
        let steps = scenario.steps.len();
        let planned = memory_safe_boundary(drill_boundary(seed, &scenario.name, steps), scenario.memory_steps);
        eprintln!(
            "drill {} {}: seed {seed}, authority moves {}",
            kind.name(),
            scenario.name,
            boundary_text(planned, steps)
        );
        Drill {
            kind,
            seed,
            scenario: scenario.name.clone(),
            area: scenario.area.clone(),
            planned,
            steps,
            memory_steps: scenario.memory_steps,
            moved_at: None,
            notes: Vec::new(),
            repo_root: repo_root.to_path_buf(),
            admin_token: String::new(),
            python: crate::python_sut::PythonSut::new(repo_root),
            rust: RustControllerSut::new(repo_root),
            workers: DrillWorkers::Python,
            rust_workers: BTreeMap::new(),
            bin_dir: PathBuf::new(),
        }
    }

    /// The same drill with these process workers.
    pub fn with_workers(mut self, workers: DrillWorkers) -> Drill {
        self.workers = workers;
        self
    }

    /// Starts the fixture's process workers as Rust workers against the first controller, which listens on `port`
    /// and whose system wrote its credentials and clock file under `sut_dir`.
    fn start_rust_workers(&mut self, fx: &Fixture, sut_dir: &Path, port: u16) -> Result<(), SutError> {
        let ids: Vec<String> = fx
            .workers
            .iter()
            .filter(|w| w.kind == "process")
            .map(|w| w.id.clone())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        // A worker whose first registration finds no controller exits: start them once it has answered once.
        self.active()
            .http(&HttpRequest::new("GET", "/health"))
            .map_err(|e| SutError::Start(format!("the controller does not answer: {e}")))?;
        let clock = sut_dir.join("clock");
        for id in ids {
            let child = crate::rust_worker_sut::spawn_worker(&self.repo_root, fx, &id, sut_dir, port, &clock)?;
            self.rust_workers.insert(id, child);
        }
        Ok(())
    }

    /// The boundary the seed chose.
    pub fn planned(&self) -> usize {
        self.planned
    }

    /// Where authority moved, if it did.
    pub fn moved_at(&self) -> Option<usize> {
        self.moved_at
    }

    /// One line for the report: the seed, where authority moved, what the procedure said, and how to replay it.
    pub fn summary(&self) -> String {
        let moved = match self.moved_at {
            Some(i) => format!("authority moved {}", boundary_text(i, self.steps)),
            None => format!(
                "authority did not move (planned {})",
                boundary_text(self.planned, self.steps)
            ),
        };
        let mut text = format!("drill {} seed {}: {moved}", self.kind.name(), self.seed);
        for note in &self.notes {
            text.push_str("; ");
            text.push_str(note);
        }
        text.push_str(&format!(
            "; replay: cargo xtask conformance --sut {} --area {} --filter {} --drill {} --seed {}",
            self.workers.sut(),
            self.area,
            self.scenario,
            self.kind.name(),
            self.seed
        ));
        text
    }

    /// The controller that holds authority now.
    fn active(&mut self) -> &mut dyn Sut {
        match (self.kind, self.moved_at.is_some()) {
            (DrillKind::Flip, false) | (DrillKind::Handback, true) => &mut self.python,
            _ => &mut self.rust,
        }
    }

    /// The system that started the Python process workers; they stay its children across the move.
    fn first(&mut self) -> &mut dyn Sut {
        match self.kind {
            DrillKind::Flip => &mut self.python,
            DrillKind::Handback => &mut self.rust,
        }
    }

    fn admin(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value, SutError> {
        let mut req = HttpRequest::new(method, path).bearer(&self.admin_token);
        req.body = body;
        let resp = self.active().http(&req)?;
        if resp.status != 200 {
            return Err(SutError::Protocol(format!(
                "{method} {path} answered {}: {}",
                resp.status,
                resp.body_text.chars().take(300).collect::<String>()
            )));
        }
        Ok(resp.json().unwrap_or(Value::Null))
    }

    /// Waits until every process worker that still runs has registered with the controller holding authority.
    ///
    /// A fleet's workers are registered before an owner moves authority. v1's worker registers once at start and exits
    /// when that finds no controller; in production its service (`Restart=always`, launchd `KeepAlive`) starts it
    /// again, but the drill supervises nothing. Without the wait, a boundary right after the first step stops the
    /// controller while a worker is still starting, the worker exits unregistered, and the other controller has no
    /// worker to run the scenario's jobs. A worker that exits on its own (a refused registration) is not waited for;
    /// one still unregistered after [`REGISTRATION_WAIT`] is named in the report and the move goes ahead.
    fn await_registration(&mut self) -> Result<(), SutError> {
        let deadline = Instant::now() + REGISTRATION_WAIT;
        loop {
            let mut pending = match (self.workers, self.kind) {
                (DrillWorkers::Rust, _) => live(&mut self.rust_workers),
                (DrillWorkers::Python, DrillKind::Flip) => self.python.live_workers(),
                (DrillWorkers::Python, DrillKind::Handback) => self.rust.live_workers(),
            };
            if pending.is_empty() {
                return Ok(());
            }
            let snapshot = self.admin("GET", "/api/v1/snapshot", None)?;
            let registered: Vec<&str> = snapshot["workers"]
                .as_array()
                .map(|ws| ws.iter().filter_map(|w| w["id"].as_str()).collect())
                .unwrap_or_default();
            pending.retain(|id| !registered.contains(&id.as_str()));
            if pending.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                self.notes.push(format!(
                    "worker {} had not registered after {} s",
                    pending.join(", "),
                    REGISTRATION_WAIT.as_secs()
                ));
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Whether the controller holding authority is paused.
    fn paused(&mut self) -> Result<bool, SutError> {
        Ok(self.admin("GET", "/api/v1/snapshot", None)?["paused"] == true)
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), SutError> {
        self.admin("POST", "/api/v1/control", Some(json!({"paused": paused})))
            .map(|_| ())
    }

    /// The `kordlet` binary with `admin <verb> --config <the Rust controller's configuration>`, its output in `dir`.
    fn admin_command(&self, verb: &str, dir: &Path) -> Result<(Command, PathBuf, PathBuf), SutError> {
        let out = dir.join(format!("{verb}.out"));
        let err = dir.join(format!("{verb}.err"));
        let mut cmd = crate::sut::sut_command(binary(&self.repo_root)?);
        cmd.arg("admin")
            .arg(verb)
            .arg("--config")
            .arg(&self.rust.config_path)
            .current_dir(dir)
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .stdout(Stdio::from(std::fs::File::create(&out)?))
            .stderr(Stdio::from(std::fs::File::create(&err)?));
        Ok((cmd, out, err))
    }

    /// Gives the controller about to take authority, which starts with an empty branch-list cache, one more read of
    /// each cached GitHub observation already used. Called just before that controller starts, so none of its reads
    /// can run ahead of the copies.
    fn rearm_cached_reads(&mut self) {
        let rearmed = crate::fake_cli::claude::rearm_cached_observations(&self.bin_dir);
        if rearmed > 0 {
            self.notes.push(format!(
                "{rearmed} cached GitHub reads were given back to the new controller"
            ));
        }
    }

    /// Waits for an admin command, answering the flip's hook requests while it runs.
    fn supervise(&mut self, verb: &str, mut child: Child, dir: &Path) -> Result<std::process::ExitStatus, SutError> {
        let deadline = Instant::now() + ADMIN_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            for hook in ["stop_v1", "start_v1", "bind_rust"] {
                let request = dir.join(format!("{hook}.req"));
                if !request.exists() {
                    continue;
                }
                let _ = std::fs::remove_file(&request);
                let done = match hook {
                    "stop_v1" => {
                        self.python.stop_controller();
                        Ok(())
                    }
                    "start_v1" => {
                        self.notes.push("the flip aborted and started v1 again".into());
                        self.python.start_controller()
                    }
                    _ => {
                        self.rearm_cached_reads();
                        self.rust.start_controller()
                    }
                };
                match done {
                    Ok(()) => std::fs::write(dir.join(format!("{hook}.done")), "")?,
                    Err(e) => {
                        self.notes.push(format!("the {hook} hook failed: {e}"));
                        std::fs::write(dir.join(format!("{hook}.fail")), e.to_string())?;
                    }
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SutError::Protocol(format!(
                    "kordlet admin {verb} did not finish in {} s; see {}",
                    ADMIN_TIMEOUT.as_secs(),
                    dir.display()
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn flip(&mut self, index: usize) -> Result<(), SutError> {
        // A job in its publication or deploy critical section is always waited for; a scripted worker cannot finish
        // one while the runner waits here, so the move goes to the next boundary.
        let critical: Vec<String> =
            kordlet_compat_v1::flip::v1_running_jobs(&self.python.database(), &kordlet_journal::db::Pragmas::default())
                .map_err(SutError::Protocol)?
                .into_iter()
                .filter(|j| j.critical)
                .map(|j| format!("{} ({})", j.id, j.stage))
                .collect();
        if !critical.is_empty() {
            if index < self.steps {
                self.notes.push(format!(
                    "{}: passed over, in a critical section: {}",
                    boundary_text(index, self.steps),
                    critical.join(", ")
                ));
                return Ok(());
            }
            return Err(SutError::Protocol(format!(
                "still in a critical section after the last step: {}",
                critical.join(", ")
            )));
        }
        let paused = self.paused()?;
        let port = self.python.port();
        self.rust.pin_port(port)?;
        let dir = self.rust.workdir.join("drill");
        std::fs::create_dir_all(&dir)?;
        let hooks: Map<String, Value> = ["stop_v1", "start_v1", "bind_rust"]
            .iter()
            .map(|name| (name.to_string(), json!(hook_argv(&dir, name))))
            .collect();
        let hooks_path = dir.join("hooks.json");
        std::fs::write(
            &hooks_path,
            serde_json::to_vec_pretty(&Value::Object(hooks)).unwrap_or_default(),
        )?;
        let (mut cmd, out, err) = self.admin_command("flip", &dir)?;
        cmd.arg("--v1-url")
            .arg(format!("http://127.0.0.1:{port}"))
            .arg("--v1-db")
            .arg(self.python.database())
            .args(["--wait-bound", "0"])
            .arg("--pin")
            .arg(&self.repo_root)
            .arg("--exec-hooks")
            .arg(&hooks_path);
        let child = cmd
            .spawn()
            .map_err(|e| SutError::Start(format!("cannot run kordlet admin flip: {e}")))?;
        let status = self.supervise("flip", child, &dir)?;
        if !status.success() {
            return Err(SutError::Protocol(format!(
                "kordlet admin flip failed ({status}): {}",
                tail(&err)
            )));
        }
        if self.rust.child.is_none() {
            return Err(SutError::Protocol(
                "kordlet admin flip finished without starting the Rust controller".into(),
            ));
        }
        let report: Value = serde_json::from_slice(&std::fs::read(&out)?).unwrap_or(Value::Null);
        let carried = report["state"]["carried"].as_array().map_or(0, Vec::len);
        self.notes.push(format!(
            "the flip took epoch {} and carried {carried} running jobs across",
            report["state"]["epoch"]
        ));
        self.moved_at = Some(index);
        if !paused {
            self.set_paused(false)?;
        }
        Ok(())
    }

    fn handback(&mut self, index: usize) -> Result<(), SutError> {
        let paused = self.paused()?;
        if !paused {
            self.set_paused(true)?;
        }
        // As in the flip: a merge or deploy step that runs is a critical section the handback always waits for, and a
        // scripted worker cannot finish it while the runner waits here, so the move goes to the next boundary. Read
        // while paused, so no such step can start between the read and the stop.
        let critical = kordlet_compat_v1::handback::critical_running_in(
            &self.rust.data_dir,
            &kordlet_journal::db::Pragmas::default(),
        )
        .map_err(SutError::Protocol)?;
        if !critical.is_empty() {
            if !paused {
                self.set_paused(false)?;
            }
            if index < self.steps {
                self.notes.push(format!(
                    "{}: passed over, in a critical section: {}",
                    boundary_text(index, self.steps),
                    critical.join(", ")
                ));
                return Ok(());
            }
            return Err(SutError::Protocol(format!(
                "still in a critical section after the last step: {}",
                critical.join(", ")
            )));
        }
        self.rust.stop_controller();
        let port = self.rust.port;
        let dir = self.rust.workdir.join("drill");
        std::fs::create_dir_all(&dir)?;
        let (mut cmd, out, err) = self.admin_command("handback", &dir)?;
        cmd.arg("--install-to")
            .arg(self.python.data_dir())
            .arg("--note")
            .arg(format!("conformance drill, seed {}", self.seed));
        let child = cmd
            .spawn()
            .map_err(|e| SutError::Start(format!("cannot run kordlet admin handback: {e}")))?;
        let status = self.supervise("handback", child, &dir)?;
        if !status.success() {
            return Err(SutError::Protocol(format!(
                "kordlet admin handback failed ({status}); the Rust controller is stopped: {}",
                tail(&err)
            )));
        }
        let report: Value = serde_json::from_slice(&std::fs::read(&out)?).unwrap_or(Value::Null);
        self.notes.push(format!(
            "the handback released epoch {} with the mirror at watermark {}",
            report["released_epoch"], report["mirror"]["watermark"]
        ));
        self.python.set_port(port);
        self.rearm_cached_reads();
        self.python.start_controller()?;
        self.moved_at = Some(index);
        if !paused {
            self.set_paused(false)?;
        }
        Ok(())
    }
}

/// Makes the journal of `data_dir` hold the write authority before the Rust controller first starts on it, as the
/// flip's step 6 leaves it (`kordlet_compat_v1::flip`): epoch + 1 taken by `controller:<address>`, and
/// `system.authority_acquired` journaled by `admin:flip`. A handback drill then releases a real epoch and runs the
/// mirror maps' `at_handback` in the same transaction, and the services that only run under authority (the custody
/// fact, the sentinel heartbeat, push) run as they do on a flipped controller. Opened as `kordlet admin flip` opens
/// it: the domain's indexes, the configuration's chain-head key (a conformance configuration has none).
fn take_authority(data_dir: &Path, config: &toml::Table) -> Result<i64, SutError> {
    use kordlet_types::events::system::{AuthorityAcquired, SystemEvent};
    use kordlet_types::{Clock, Event, NewEvent};

    if config
        .get("secrets")
        .and_then(toml::Value::as_table)
        .is_some_and(|s| s.contains_key("head_key_file"))
    {
        return Err(SutError::Start(
            "a drill cannot take authority on a journal with a chain-head key".into(),
        ));
    }
    let clock: std::sync::Arc<dyn Clock> = std::sync::Arc::new(kordlet_proc::clock::SystemClock);
    let now = clock.now();
    let mut opts = kordlet_journal::OpenOpts::new(clock);
    opts.indexes = kordlet_domain::indexes();
    let journal = kordlet_journal::Journal::open(data_dir, opts)
        .map_err(|e| SutError::Start(format!("the drill cannot open the Rust controller's journal: {e}")))?;
    let server = config.get("server").and_then(toml::Value::as_table);
    let host = server
        .and_then(|s| s.get("host"))
        .and_then(toml::Value::as_str)
        .unwrap_or("127.0.0.1");
    let port = server
        .and_then(|s| s.get("port"))
        .and_then(toml::Value::as_integer)
        .unwrap_or(0);
    let holder = format!("controller:{host}:{port}");
    let epoch = journal
        .writer()
        .submit(move |tx| {
            let previous = tx.current_epoch()?;
            let epoch = tx.authority_acquire(&holder, now)?;
            tx.append(
                vec![NewEvent {
                    stream: kordlet_compat_v1::flip::STREAM.to_string(),
                    event: Event::System(SystemEvent::AuthorityAcquired(AuthorityAcquired {
                        epoch,
                        holder: holder.clone(),
                        previous_epoch: (previous > 0).then_some(previous),
                        note: Some("conformance drill: the Rust controller starts as a flipped one".into()),
                    })),
                    actor: "admin:flip".to_string(),
                    cause: None,
                    corr: None,
                }],
                now,
            )?;
            Ok(epoch)
        })
        .wait()
        .map_err(|e| SutError::Start(format!("the drill cannot take authority: {e}")))?
        .value;
    journal.close();
    Ok(epoch)
}

/// A hook for `kordlet admin flip --exec-hooks`: it asks the drill to act through a request file and waits for the
/// drill's answer (`<hook>.done`, or `<hook>.fail`, which fails the hook).
fn hook_argv(dir: &Path, hook: &str) -> Vec<String> {
    let script = format!(
        ": > \"$1/{hook}.req\"; while [ ! -e \"$1/{hook}.done\" ]; do \
         if [ -e \"$1/{hook}.fail\" ]; then exit 1; fi; sleep 0.05; done"
    );
    vec![
        "/bin/sh".into(),
        "-c".into(),
        script,
        "drill-hook".into(),
        dir.to_string_lossy().into_owned(),
    ]
}

/// The last lines of a log file, on one line.
fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(8)..].join(" | ")
}

/// The fixture as one system of a drill sees it: a working directory of its own, so the two systems keep separate
/// configurations and data.
fn fixture_for(fx: &Fixture, name: &str) -> Fixture {
    let mut own = fx.clone();
    own.runtime.workdir = fx.runtime.workdir.join(name);
    own
}

impl Sut for Drill {
    fn name(&self) -> &str {
        self.workers.sut()
    }

    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        if !cfg!(unix) {
            return Err(SutError::Unsupported(
                "a drill runs the flip's hooks through /bin/sh".into(),
            ));
        }
        self.bin_dir = fx.runtime.workdir.join("bin");
        let python_fx = fixture_for(fx, "python");
        let rust_fx = fixture_for(fx, "rust");
        let rust_workers = self.workers == DrillWorkers::Rust;
        let (mut endpoints, port) = match self.kind {
            DrillKind::Flip => {
                let endpoints = self.python.prepare(&python_fx)?;
                self.rust.prepare(&rust_fx)?;
                self.python.start_controller()?;
                let port = self.python.port();
                if rust_workers {
                    self.start_rust_workers(&python_fx, &python_fx.runtime.workdir.join("sut"), port)?;
                } else {
                    self.python.start_workers(&python_fx)?;
                }
                (endpoints, port)
            }
            DrillKind::Handback => {
                let endpoints = self.rust.prepare(&rust_fx)?;
                self.python.prepare(&python_fx)?;
                let epoch = take_authority(&self.rust.data_dir, &self.rust.config)?;
                self.notes.push(format!(
                    "the Rust controller started as a flipped one, holding epoch {epoch}"
                ));
                self.rust.start_controller()?;
                let port = self.rust.port;
                if rust_workers {
                    self.start_rust_workers(&rust_fx, &rust_fx.runtime.workdir.join("sut"), port)?;
                } else {
                    self.rust.start_workers(&rust_fx)?;
                }
                (endpoints, port)
            }
        };
        endpoints.base_url = format!("http://127.0.0.1:{port}");
        self.admin_token = endpoints.admin_token.clone();
        Ok(endpoints)
    }

    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
        self.active().http(req)
    }

    fn advance_clock(&mut self, by: Duration) -> Result<(), SutError> {
        self.python.advance_clock(by)?;
        self.rust.advance_clock(by)
    }

    fn now_us(&self) -> i64 {
        self.rust.now_us()
    }

    fn tick(&mut self) -> Result<(), SutError> {
        self.active().tick()
    }

    fn restart_controller(&mut self) -> Result<(), SutError> {
        self.active().restart_controller()
    }

    fn kill_worker(&mut self, id: &str) -> Result<(), SutError> {
        if self.workers == DrillWorkers::Rust {
            let mut child = self
                .rust_workers
                .remove(id)
                .ok_or_else(|| SutError::Protocol(format!("no running process worker `{id}`")))?;
            child.kill()?;
            let _ = child.wait();
            return Ok(());
        }
        self.first().kill_worker(id)
    }

    fn state_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self.python.state_dirs();
        dirs.extend(self.rust.state_dirs());
        dirs
    }

    fn stop(&mut self) {
        for (_, mut child) in std::mem::take(&mut self.rust_workers) {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.python.stop();
        self.rust.stop();
    }

    fn at_boundary(&mut self, index: usize, steps: usize) -> Result<(), SutError> {
        self.steps = steps;
        // A boundary passed over (a critical section) must not move the authority inside `memory_steps` either.
        if self.moved_at.is_some() || index < self.planned || memory_safe_boundary(index, self.memory_steps) != index {
            return Ok(());
        }
        let moved = self.await_registration().and_then(|()| match self.kind {
            DrillKind::Flip => self.flip(index),
            DrillKind::Handback => self.handback(index),
        });
        moved.map_err(|e| {
            SutError::Protocol(format!(
                "the {} drill {}: {e}",
                self.kind.name(),
                boundary_text(index, steps)
            ))
        })
    }
}

impl Drop for Drill {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A scenario the Rust system under test differs on, on purpose (`conformance/matrix.toml`).
#[derive(Debug, Clone, PartialEq)]
pub struct FlaggedDifference {
    pub scenario: String,
    /// The systems under test that skip the scenario.
    pub systems: Vec<String>,
    /// The `Flag` of `kordlet-types` that will change the behaviour; empty when none guards it yet.
    pub flag: String,
    /// What v1 does and what the Rust side does instead.
    pub reason: String,
}

/// A scenario the Rust system under test fails today, for a parity defect that is known and not yet fixed
/// (`[[open-gap]]` in `conformance/matrix.toml`). It is skipped so that the rest of the area can gate, and it is
/// listed in every report so that it is not forgotten: each one is a defect to fix, never a difference to keep.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenGap {
    pub scenario: String,
    pub systems: Vec<String>,
    /// What fails and where the cause is thought to be.
    pub reason: String,
}

/// A scenario whose v1 expectation a flag changes on purpose (`[[flag-difference]]` in `conformance/matrix.toml`):
/// with the flag on in a run (`cargo xtask conformance --flags`), the scenario is skipped and reported with the
/// flag's behaviour; with the flag off it runs as any other.
#[derive(Debug, Clone, PartialEq)]
pub struct FlagDifference {
    pub scenario: String,
    pub flag: String,
    /// What v1 expects and what the flag does instead.
    pub reason: String,
}

/// A scenario of a behaviour that exists only behind flags (`[[flag-only]]` in `conformance/matrix.toml`): it runs
/// only against a system whose controller takes flags (the Rust controller), and only in a run with every one of its
/// flags on (`cargo xtask conformance --flags a,b` or `--flags all`). Everywhere else it is skipped and reported, so v1
/// and a run without the flags never see it.
#[derive(Debug, Clone, PartialEq)]
pub struct FlagOnly {
    pub scenario: String,
    /// The flags the scenario needs, all of them.
    pub flags: Vec<String>,
    /// The systems that may run it: those with the Rust controller unless the entry names them.
    pub systems: Vec<String>,
    /// What the flags do that the scenario shows.
    pub reason: String,
}

/// The systems whose controller takes flags: the default of a `[[flag-only]]` entry.
pub const FLAG_SYSTEMS: [&str; 2] = ["rust-controller", "rust"];

/// The parsed `conformance/matrix.toml`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Matrix {
    /// System under test to the areas it runs.
    pub areas: BTreeMap<String, Vec<String>>,
    pub flagged: Vec<FlaggedDifference>,
    pub gaps: Vec<OpenGap>,
    pub flag_differences: Vec<FlagDifference>,
    pub flag_only: Vec<FlagOnly>,
}

impl Matrix {
    /// Reads `conformance/matrix.toml` of a repository.
    pub fn load(repo_root: &Path) -> Result<Matrix, String> {
        let path = repo_root.join("conformance").join("matrix.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Matrix::parse(&text)
    }

    /// Parses the text of a matrix.
    pub fn parse(text: &str) -> Result<Matrix, String> {
        let doc: toml::Table = toml::from_str(text).map_err(|e| format!("matrix.toml: {e}"))?;
        let strings = |value: Option<&toml::Value>| -> Vec<String> {
            value
                .and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let mut matrix = Matrix::default();
        if let Some(systems) = doc.get("systems").and_then(toml::Value::as_table) {
            for (name, entry) in systems {
                matrix.areas.insert(name.clone(), strings(entry.get("areas")));
            }
        }
        for item in doc
            .get("flagged-difference")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |key: &str| item.get(key).and_then(toml::Value::as_str).map(str::to_string);
            let scenario = text("scenario").ok_or("a flagged-difference needs a scenario")?;
            matrix.flagged.push(FlaggedDifference {
                scenario,
                systems: strings(item.get("systems")),
                flag: text("flag").unwrap_or_default(),
                reason: text("reason").unwrap_or_default(),
            });
        }
        for item in doc
            .get("flag-difference")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |key: &str| item.get(key).and_then(toml::Value::as_str).map(str::to_string);
            matrix.flag_differences.push(FlagDifference {
                scenario: text("scenario").ok_or("a flag-difference needs a scenario")?,
                flag: text("flag").ok_or("a flag-difference needs a flag")?,
                reason: text("reason").unwrap_or_default(),
            });
        }
        for item in doc
            .get("flag-only")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |key: &str| item.get(key).and_then(toml::Value::as_str).map(str::to_string);
            let systems = strings(item.get("systems"));
            matrix.flag_only.push(FlagOnly {
                scenario: text("scenario").ok_or("a flag-only entry needs a scenario")?,
                flags: strings(item.get("flags")),
                systems: if systems.is_empty() {
                    FLAG_SYSTEMS.iter().map(|s| s.to_string()).collect()
                } else {
                    systems
                },
                reason: text("reason").unwrap_or_default(),
            });
        }
        for item in doc
            .get("open-gap")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |key: &str| item.get(key).and_then(toml::Value::as_str).map(str::to_string);
            matrix.gaps.push(OpenGap {
                scenario: text("scenario").ok_or("an open-gap needs a scenario")?,
                systems: strings(item.get("systems")),
                reason: text("reason").unwrap_or_default(),
            });
        }
        Ok(matrix)
    }

    /// The scenarios `sut` does not run because of a known, unfixed defect.
    pub fn gaps_for(&self, sut: &str) -> Vec<&OpenGap> {
        self.gaps
            .iter()
            .filter(|g| g.systems.iter().any(|s| s == sut))
            .collect()
    }

    /// The scenarios a run with `flags` on does not take to v1's expectation (`all` turns every flag on).
    pub fn flag_differences_for(&self, flags: &[String]) -> Vec<&FlagDifference> {
        let all = flags.iter().any(|f| f == "all");
        self.flag_differences
            .iter()
            .filter(|d| all || flags.contains(&d.flag))
            .collect()
    }

    /// The flag-only scenarios that `sut` does not run with `flags` on: every one on a system that takes no flags,
    /// and on the others each one that needs a flag the run leaves off (`all` turns every flag on).
    pub fn flag_only_skipped(&self, sut: &str, flags: &[String]) -> Vec<&FlagOnly> {
        let all = flags.iter().any(|f| f == "all");
        self.flag_only
            .iter()
            .filter(|f| !f.systems.iter().any(|s| s == sut) || !(all || f.flags.iter().all(|n| flags.contains(n))))
            .collect()
    }

    /// The scenarios `sut` does not run, and why.
    pub fn flagged_for(&self, sut: &str) -> Vec<&FlaggedDifference> {
        self.flagged
            .iter()
            .filter(|f| f.systems.iter().any(|s| s == sut))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_matrix_names_real_areas_scenarios_and_flags() {
        let root = crate::pyfunc::repo_root();
        let matrix = Matrix::load(&root).expect("the matrix parses");
        let dir = root.join("conformance");
        let known = crate::scenario::areas(&dir);
        for (sut, areas) in &matrix.areas {
            for area in areas {
                assert!(
                    known.contains(area),
                    "{sut} lists the area `{area}`, which has no scenarios"
                );
            }
        }
        for gap in &matrix.gaps {
            let found = known.iter().any(|area| {
                dir.join("scenarios")
                    .join(area)
                    .join(format!("{}.toml", gap.scenario))
                    .is_file()
            });
            assert!(
                found,
                "the open gap `{}` names a scenario that does not exist",
                gap.scenario
            );
            assert!(!gap.systems.is_empty(), "`{}` names no system", gap.scenario);
            assert!(
                !gap.reason.is_empty(),
                "`{}` says nothing about the defect",
                gap.scenario
            );
        }
        for only in &matrix.flag_only {
            let found = known.iter().any(|area| {
                dir.join("scenarios")
                    .join(area)
                    .join(format!("{}.toml", only.scenario))
                    .is_file()
            });
            assert!(found, "the flag-only scenario `{}` does not exist", only.scenario);
            assert!(!only.flags.is_empty(), "`{}` names no flag", only.scenario);
            assert!(
                !only.reason.is_empty(),
                "`{}` says nothing about the flags",
                only.scenario
            );
            for flag in &only.flags {
                assert!(
                    flag.parse::<kordlet_types::Flag>().is_ok(),
                    "`{}` names the unknown flag `{flag}`",
                    only.scenario
                );
            }
        }
        for flagged in &matrix.flagged {
            let found = known.iter().any(|area| {
                dir.join("scenarios")
                    .join(area)
                    .join(format!("{}.toml", flagged.scenario))
                    .is_file()
            });
            assert!(found, "the flagged scenario `{}` does not exist", flagged.scenario);
            assert!(!flagged.systems.is_empty(), "`{}` names no system", flagged.scenario);
            assert!(
                !flagged.reason.is_empty(),
                "`{}` says nothing about the difference",
                flagged.scenario
            );
            if !flagged.flag.is_empty() {
                assert!(
                    flagged.flag.parse::<kordlet_types::Flag>().is_ok(),
                    "`{}` names the unknown flag `{}`",
                    flagged.scenario,
                    flagged.flag
                );
            }
        }
    }

    // A flag-only scenario runs on a Rust controller with all of its flags on, and nowhere else.
    #[test]
    fn a_flag_only_scenario_runs_only_on_a_flagged_rust_controller() {
        let matrix = Matrix::parse(
            "schema = 1\n[[flag-only]]\nscenario = \"x\"\nflags = [\"effect_reconcile\", \"waits_stops\"]\nreason = \"r\"\n\
             [[flag-only]]\nscenario = \"y\"\nflags = [\"landing_train\"]\nsystems = [\"rust\"]\nreason = \"r\"\n",
        )
        .expect("parses");
        let flags = |list: &[&str]| list.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let skipped = |sut: &str, on: &[&str]| -> Vec<String> {
            matrix
                .flag_only_skipped(sut, &flags(on))
                .iter()
                .map(|f| f.scenario.clone())
                .collect()
        };
        assert_eq!(matrix.flag_only[0].systems, ["rust-controller", "rust"]);
        assert_eq!(skipped("python", &["all"]), ["x", "y"], "v1 takes no flags");
        assert_eq!(skipped("rust-controller", &[]), ["x", "y"]);
        assert_eq!(
            skipped("rust-controller", &["effect_reconcile"]),
            ["x", "y"],
            "every flag is needed"
        );
        assert_eq!(
            skipped("rust-controller", &["effect_reconcile", "waits_stops", "landing_train"]),
            ["y"]
        );
        assert!(skipped("rust", &["all"]).is_empty());
    }

    #[test]
    fn a_drill_seed_chooses_a_replayable_boundary_and_every_boundary_is_reachable() {
        for steps in [0, 1, 7, 30] {
            let mut seen = BTreeMap::new();
            for seed in 0..2000 {
                let at = drill_boundary(seed, "pipeline-happy-path", steps);
                assert!(at <= steps, "{at} is past the boundary after the last step ({steps})");
                assert_eq!(at, drill_boundary(seed, "pipeline-happy-path", steps), "replayable");
                *seen.entry(at).or_insert(0) += 1;
            }
            assert_eq!(
                seen.len(),
                steps + 1,
                "every boundary of {steps} steps is chosen by some seed"
            );
        }
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let spread: std::collections::BTreeSet<usize> = names.iter().map(|n| drill_boundary(7, n, 20)).collect();
        assert!(
            spread.len() > 1,
            "one seed moves different scenarios at different steps"
        );
        assert_eq!(boundary_text(2, 5), "before step 3 of 5");
        assert_eq!(boundary_text(5, 5), "after the last step (5)");
        assert_eq!(DrillKind::parse("flip"), Ok(DrillKind::Flip));
        assert_eq!(DrillKind::parse(" handback "), Ok(DrillKind::Handback));
        assert!(DrillKind::parse("sideways").is_err());
    }

    #[test]
    fn a_boundary_inside_memory_steps_moves_after_them() {
        // Boundary i is "before step i + 1"; memory_steps [1, 14] forbids moving before steps 2 to 14.
        assert_eq!(memory_safe_boundary(0, Some([1, 14])), 0);
        for i in 1..14 {
            assert_eq!(memory_safe_boundary(i, Some([1, 14])), 14, "boundary {i}");
        }
        assert_eq!(memory_safe_boundary(14, Some([1, 14])), 14);
        assert_eq!(memory_safe_boundary(17, Some([1, 14])), 17);
        assert_eq!(memory_safe_boundary(5, None), 5);
        assert_eq!(memory_safe_boundary(3, Some([2, 18])), 18, "after the last step");
        let scenario = crate::scenario::parse(
            "name = \"x\"\narea = \"core\"\ndescription = \"d\"\nmemory_steps = [1, 3]\n[[step]]\ntick = true\n[[step]]\ntick = true\n[[step]]\ntick = true\n",
            Path::new("x.toml"),
        )
        .expect("parses");
        let root = crate::pyfunc::repo_root();
        for seed in 0..40 {
            let drill = Drill::new(DrillKind::Flip, seed, &root, &scenario);
            assert!(!(1..3).contains(&drill.planned()), "seed {seed}: {}", drill.planned());
        }
        // A boundary passed over (a critical section at boundary 0) is not retried inside the range either.
        let mut drill = Drill::new(DrillKind::Flip, 0, &root, &scenario);
        drill.planned = 0;
        for index in 1..3 {
            drill.at_boundary(index, 3).expect("passes over");
            assert_eq!(drill.moved_at(), None, "boundary {index}");
        }
    }

    #[test]
    fn a_drill_is_asked_for_by_the_environment() {
        let scenario = crate::scenario::parse(
            "name = \"x\"\narea = \"core\"\ndescription = \"d\"\n[[step]]\ntick = true\n[[step]]\ntick = true\n",
            Path::new("x.toml"),
        )
        .expect("parses");
        let root = crate::pyfunc::repo_root();
        let drill = Drill::new(DrillKind::Handback, 3, &root, &scenario);
        assert_eq!(drill.planned(), drill_boundary(3, "x", 2));
        assert_eq!(drill.moved_at(), None);
        let summary = drill.summary();
        assert!(
            summary.starts_with("drill handback seed 3: authority did not move"),
            "{summary}"
        );
        assert!(
            summary.ends_with("--area core --filter x --drill handback --seed 3"),
            "{summary}"
        );
        // The environment is read by every test of this process, so only its absence is checked here.
        if std::env::var_os(DRILL_ENV).is_none() {
            assert!(Drill::from_env("rust-controller", &root, &scenario).unwrap().is_none());
        }
    }

    #[test]
    fn a_drill_with_rust_workers_is_reported_and_replayed_as_the_rust_system() {
        let scenario = crate::scenario::parse(
            "name = \"y\"\narea = \"leases\"\ndescription = \"d\"\n[[step]]\ntick = true\n",
            Path::new("y.toml"),
        )
        .expect("parses");
        let root = crate::pyfunc::repo_root();
        let python = Drill::new(DrillKind::Flip, 1, &root, &scenario);
        assert_eq!(python.name(), "rust-controller");
        let rust = Drill::new(DrillKind::Flip, 1, &root, &scenario).with_workers(DrillWorkers::Rust);
        assert_eq!(rust.name(), "rust");
        assert!(
            rust.summary()
                .ends_with("replay: cargo xtask conformance --sut rust --area leases --filter y --drill flip --seed 1"),
            "{}",
            rust.summary()
        );
        assert_eq!(DrillWorkers::Python.sut(), "rust-controller");
    }

    #[test]
    fn a_handback_drill_starts_on_a_journal_holding_authority_that_the_handback_releases() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = toml::Table::new();
        let server: toml::Table = toml::from_str("host = \"127.0.0.1\"\nport = 0").expect("toml");
        config.insert("server".into(), toml::Value::Table(server));
        assert_eq!(take_authority(dir.path(), &config).expect("authority is taken"), 1);

        let clock: std::sync::Arc<dyn kordlet_types::Clock> = std::sync::Arc::new(kordlet_proc::clock::SystemClock);
        // Opened with the domain's indexes, as `kordlet admin handback` opens it: the handback reads running steps.
        let mut opened = kordlet_journal::OpenOpts::new(clock.clone());
        opened.indexes = kordlet_domain::indexes();
        let journal = kordlet_journal::Journal::open(dir.path(), opened).expect("the journal opens again");
        assert_eq!(journal.readers().epoch().expect("epoch"), 1);
        let first = journal.readers().event(1).expect("read").expect("an event");
        assert_eq!(first.actor, "admin:flip");
        assert_eq!(first.stream, kordlet_compat_v1::flip::STREAM);

        // The real handback now has an epoch to release, as after a flip.
        let report = kordlet_compat_v1::handback::handback(
            &journal,
            &kordlet_compat_v1::handback::HandbackOpts {
                now: clock.now(),
                ..Default::default()
            },
        )
        .expect("the handback runs");
        assert_eq!(report.released_epoch, Some(1));
        assert_eq!(journal.readers().epoch().expect("epoch"), 1);

        let mut keyed = toml::Table::new();
        let secrets: toml::Table = toml::from_str("head_key_file = \"k\"").expect("toml");
        keyed.insert("secrets".into(), toml::Value::Table(secrets));
        assert!(
            take_authority(dir.path(), &keyed).is_err(),
            "a chain-head key is refused"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_drill_waits_only_for_worker_processes_that_still_run() {
        let mut children = BTreeMap::new();
        let mut done = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().expect("sh runs");
        let _ = done.wait();
        children.insert("exited".to_string(), done);
        children.insert(
            "running".to_string(),
            Command::new("/bin/sh")
                .args(["-c", "sleep 30"])
                .spawn()
                .expect("sh runs"),
        );
        assert_eq!(live(&mut children), vec!["running".to_string()]);
        for (_, mut child) in children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_flip_hook_waits_for_the_drill_and_fails_when_the_drill_says_so() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (hook, answer, ok) in [("bind_rust", "done", true), ("stop_v1", "fail", false)] {
            let argv = hook_argv(dir.path(), hook);
            let mut child = Command::new(&argv[0]).args(&argv[1..]).spawn().expect("sh runs");
            let request = dir.path().join(format!("{hook}.req"));
            let deadline = Instant::now() + Duration::from_secs(20);
            while !request.exists() {
                assert!(Instant::now() < deadline, "the hook never asked");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                child.try_wait().expect("waits").is_none(),
                "the hook waits for an answer"
            );
            std::fs::write(dir.path().join(format!("{hook}.{answer}")), "").expect("answer");
            assert_eq!(child.wait().expect("exits").success(), ok, "{hook}");
        }
    }

    #[test]
    fn a_matrix_lists_areas_and_flagged_scenarios_per_system() {
        let text = r#"
schema = 1
[systems.rust-controller]
areas = ["leases"]
[[flagged-difference]]
scenario = "a-case"
systems = ["rust-controller"]
flag = "waits_stops"
reason = "v1 does one thing, v2 another"
"#;
        let matrix = Matrix::parse(text).expect("parses");
        assert_eq!(matrix.areas["rust-controller"], vec!["leases".to_string()]);
        assert_eq!(matrix.flagged_for("rust-controller").len(), 1);
        assert!(matrix.flagged_for("python").is_empty());
        assert!(Matrix::parse("[[flagged-difference]]\nflag = \"x\"").is_err());
    }
}
