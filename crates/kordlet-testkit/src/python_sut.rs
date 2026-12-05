//! The Python oracle: v1's controller and worker, unmodified, driven through `conformance/python/sut_shim.py`.
//!
//! The shim runs v1's own `serve(config)` and relays the runner's HTTP requests to it over loopback, so this crate
//! opens no socket itself (rule R7: only `kordlet-net` does). Process workers run v1's `Worker` through the same
//! shim. Every Python process gets `KORDLET_TEST_CLOCK_FILE`, so they all read the runner's clock.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::scenario::{Fixture, python_executable};
use crate::sut::{CLOCK_ENV, ControlClock, Endpoints, HttpRequest, HttpResponse, Sut, SutError};

/// The controller shim process and its pipes.
struct Shim {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

/// The Python system under test.
pub struct PythonSut {
    repo_root: PathBuf,
    python: String,
    clock: Option<ControlClock>,
    workdir: PathBuf,
    config_path: PathBuf,
    port: u16,
    shim: Option<Shim>,
    workers: BTreeMap<String, Child>,
    data_dir: PathBuf,
}

impl PythonSut {
    /// A system under test that runs the v1 package of this repository.
    pub fn new(repo_root: &Path) -> PythonSut {
        PythonSut {
            repo_root: repo_root.to_path_buf(),
            python: python_executable(),
            clock: None,
            workdir: PathBuf::new(),
            config_path: PathBuf::new(),
            port: 0,
            shim: None,
            workers: BTreeMap::new(),
            data_dir: PathBuf::new(),
        }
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

    /// Starts the controller shim, on the port of the last start (or one passed to [`PythonSut::set_port`]) when
    /// there is one.
    pub(crate) fn start_controller(&mut self) -> Result<(), SutError> {
        let log = std::fs::File::create(self.workdir.join("controller.log"))?;
        let mut cmd = crate::sut::sut_command(&self.python);
        cmd.arg(self.shim_path())
            .arg("controller")
            .arg("--config")
            .arg(&self.config_path)
            .env(CLOCK_ENV, self.clock_path()?)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUNBUFFERED", "1")
            .current_dir(&self.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        if self.port != 0 {
            cmd.arg("--port").arg(self.port.to_string());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| SutError::Start(format!("cannot start {}: {e}", self.python)))?;
        let stdin = child.stdin.take().ok_or_else(|| SutError::Start("no stdin".into()))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| SutError::Start("no stdout".into()))?);
        let mut shim = Shim {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let ready = read_line(&mut shim.stdout)
            .map_err(|e| SutError::Start(format!("{e}; see {}", self.workdir.join("controller.log").display())))?;
        if ready["ready"] != true {
            return Err(SutError::Start(format!("unexpected first line from the shim: {ready}")));
        }
        self.port = ready["port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| SutError::Start("the shim reported no port".into()))?;
        self.shim = Some(shim);
        Ok(())
    }

    fn call(&mut self, mut request: Value) -> Result<Value, SutError> {
        let shim = self
            .shim
            .as_mut()
            .ok_or_else(|| SutError::Protocol("the controller is not running".into()))?;
        let id = shim.next_id;
        shim.next_id += 1;
        request["id"] = json!(id);
        writeln!(shim.stdin, "{request}").map_err(|e| SutError::Protocol(format!("cannot write to the shim: {e}")))?;
        shim.stdin.flush()?;
        loop {
            let reply = read_line(&mut shim.stdout)?;
            if reply["id"] == json!(id) {
                if reply["ok"] == true {
                    return Ok(reply);
                }
                return Err(SutError::Protocol(format!(
                    "the shim failed: {}",
                    reply["error"].as_str().unwrap_or("unknown error")
                )));
            }
        }
    }

    /// Stops the controller shim and leaves the process workers running.
    pub(crate) fn stop_controller(&mut self) {
        if self.shim.is_some() {
            let _ = self.call(json!({"op": "stop"}));
        }
        if let Some(mut shim) = self.shim.take() {
            drop(shim.stdin);
            for _ in 0..100 {
                if matches!(shim.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = shim.child.kill();
            let _ = shim.child.wait();
        }
    }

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
        std::fs::write(
            &self.config_path,
            serde_json::to_vec_pretty(&Value::Object(config)).unwrap_or_default(),
        )?;
        Ok(endpoints)
    }

    pub(crate) fn start_workers(&mut self, fx: &Fixture) -> Result<(), SutError> {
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

impl PythonSut {
    /// Writes the configuration, the credential files and the clock file of a fixture, and starts nothing.
    pub(crate) fn prepare(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        self.workdir = fx.runtime.workdir.join("sut");
        std::fs::create_dir_all(&self.workdir)?;
        self.data_dir = self.workdir.join("controller-data");
        self.config_path = self.workdir.join("controller.json");
        self.port = 0;
        self.clock = Some(ControlClock::create(&self.workdir.join("clock"))?);
        self.write_configs(fx)
    }

    /// The port the controller listens on (0 before its first start).
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// The port the next start listens on.
    pub(crate) fn set_port(&mut self, port: u16) {
        self.port = port;
    }

    /// v1's data directory.
    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// v1's database.
    pub(crate) fn database(&self) -> PathBuf {
        self.data_dir.join("controller.sqlite3")
    }

    /// The process workers whose process still runs.
    pub(crate) fn live_workers(&mut self) -> Vec<String> {
        crate::rust_controller_sut::live(&mut self.workers)
    }
}

fn read_line(stdout: &mut BufReader<ChildStdout>) -> Result<Value, SutError> {
    let mut line = String::new();
    let n = stdout
        .read_line(&mut line)
        .map_err(|e| SutError::Protocol(format!("cannot read from the shim: {e}")))?;
    if n == 0 {
        return Err(SutError::Protocol("the shim exited".into()));
    }
    serde_json::from_str(&line).map_err(|e| SutError::Protocol(format!("the shim wrote a line that is not JSON: {e}")))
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

impl Sut for PythonSut {
    fn name(&self) -> &str {
        "python"
    }

    fn start(&mut self, fx: &Fixture) -> Result<Endpoints, SutError> {
        let mut endpoints = self.prepare(fx)?;
        self.start_controller()?;
        endpoints.base_url = format!("http://127.0.0.1:{}", self.port);
        self.start_workers(fx)?;
        Ok(endpoints)
    }

    fn http(&mut self, req: &HttpRequest) -> Result<HttpResponse, SutError> {
        let headers: Map<String, Value> = req.headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let mut msg = json!({
            "op": "http",
            "method": req.method,
            "path": req.path,
            "headers": headers,
            "body": req.body,
            "timeout_s": req.timeout.as_secs_f64(),
        });
        if let Some(raw) = &req.raw_body {
            msg["raw_body"] = json!(raw);
        }
        let reply = self.call(msg)?;
        Ok(HttpResponse {
            status: reply["status"]
                .as_u64()
                .and_then(|s| u16::try_from(s).ok())
                .unwrap_or(0),
            body_text: reply["body_text"].as_str().unwrap_or_default().to_string(),
            content_type: reply["content_type"].as_str().unwrap_or_default().to_string(),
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

    fn tick(&mut self) -> Result<(), SutError> {
        self.call(json!({"op": "tick"})).map(|_| ())
    }

    fn restart_controller(&mut self) -> Result<(), SutError> {
        self.stop_controller();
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

impl Drop for PythonSut {
    fn drop(&mut self) {
        self.stop();
    }
}
