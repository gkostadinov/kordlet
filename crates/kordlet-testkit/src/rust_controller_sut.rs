//! The Rust controller as a system under test: `kordlet controller` driven over the v1 HTTP API.
//!
//! The runner writes the scenario's fixture as a v1 `controller.json` (the keys of v1's controller configuration),
//! translates it with `kordlet_compat_v1::config_v1` into the `kordlet.toml` the controller reads, and starts the
//! `kordlet` binary built with the `test-clock` feature on a temporary directory, with `--test-clock` and
//! `KORDLET_TEST_CLOCK_FILE` together (build plan 3.8). It starts no worker: the Rust worker's system under test
//! ([`crate::rust_worker_sut::RustWorkerSut`]) runs it with the fixture's process workers marked as scripted and
//! starts `kordlet worker run` for each of them. Requests go through `kordlet_net::Client`.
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

use crate::scenario::Fixture;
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

/// The Rust controller, without workers of its own.
pub struct RustControllerSut {
    repo_root: PathBuf,
    clock: Option<ControlClock>,
    workdir: PathBuf,
    config_path: PathBuf,
    config: toml::Table,
    data_dir: PathBuf,
    port: u16,
    run_dir: Option<tempfile::TempDir>,
    child: Option<Child>,
    runtime: tokio::runtime::Runtime,
    client: Client,
    grant: LiveGrant,
}

impl RustControllerSut {
    /// A system under test that runs the Rust controller of this repository.
    pub fn new(repo_root: &Path) -> RustControllerSut {
        RustControllerSut {
            repo_root: repo_root.to_path_buf(),
            clock: None,
            workdir: PathBuf::new(),
            config_path: PathBuf::new(),
            config: toml::Table::new(),
            data_dir: PathBuf::new(),
            port: 0,
            run_dir: None,
            child: None,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime builds"),
            client: new_client(),
            grant: LiveGrant::issue("test conformance rust"),
        }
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
        "rust"
    }

    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        if let Some(w) = fx.workers.iter().find(|w| w.kind == "process") {
            return Err(SutError::Start(format!(
                "process worker `{}`: the Rust worker's system under test starts process workers",
                w.id
            )));
        }
        let mut endpoints = self.prepare(fx)?;
        self.start_controller()?;
        endpoints.base_url = format!("http://127.0.0.1:{}", self.port);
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
        Err(SutError::Protocol(format!("no running process worker `{id}`")))
    }

    fn state_dirs(&self) -> Vec<PathBuf> {
        vec![self.data_dir.clone()]
    }

    fn stop(&mut self) {
        self.stop_controller();
    }
}

impl Drop for RustControllerSut {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------------------------------------- matrix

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
pub const FLAG_SYSTEMS: [&str; 1] = ["rust"];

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
    use std::collections::BTreeSet;

    // The Rust system is the only system under test, so an area it does not list would never run.
    #[test]
    fn the_rust_system_runs_every_area_that_has_scenarios() {
        let root = crate::repo_root();
        let matrix = Matrix::load(&root).expect("the matrix parses");
        assert_eq!(
            matrix.areas.keys().collect::<Vec<_>>(),
            ["rust"],
            "one system under test"
        );
        let listed: BTreeSet<&String> = matrix.areas["rust"].iter().collect();
        let known = crate::scenario::areas(&root.join("conformance"));
        let known: BTreeSet<&String> = known.iter().collect();
        assert_eq!(listed, known);
        assert!(FLAG_SYSTEMS.iter().all(|s| matrix.areas.contains_key(*s)));
    }

    #[test]
    fn the_matrix_names_real_areas_scenarios_and_flags() {
        let root = crate::repo_root();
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
        assert_eq!(matrix.flag_only[0].systems, ["rust"]);
        assert_eq!(
            skipped("other", &["all"]),
            ["x", "y"],
            "a system without the Rust controller takes no flags"
        );
        assert_eq!(skipped("rust", &[]), ["x", "y"]);
        assert_eq!(
            skipped("rust", &["effect_reconcile"]),
            ["x", "y"],
            "every flag is needed"
        );
        assert_eq!(skipped("rust", &["effect_reconcile", "waits_stops"]), ["y"]);
        assert!(skipped("rust", &["all"]).is_empty());
    }

    #[test]
    fn a_matrix_lists_areas_and_flagged_scenarios_per_system() {
        let text = r#"
schema = 1
[systems.rust]
areas = ["leases"]
[[flagged-difference]]
scenario = "a-case"
systems = ["rust"]
flag = "waits_stops"
reason = "v1 does one thing, v2 another"
"#;
        let matrix = Matrix::parse(text).expect("parses");
        assert_eq!(matrix.areas["rust"], vec!["leases".to_string()]);
        assert_eq!(matrix.flagged_for("rust").len(), 1);
        assert!(matrix.flagged_for("other").is_empty());
        assert!(Matrix::parse("[[flagged-difference]]\nflag = \"x\"").is_err());
    }
}
