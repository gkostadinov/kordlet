//! `kordlet worker import-v1`: a v2 configuration from a v1 worker's, reading the v1 state without changing it
//! (`ARCHITECTURE.md` 11.5, handover step 3).
//!
//! The v2 configuration is written into a new directory (`<v1 config dir>/kordlet-v2/worker.toml` by default) and keeps
//! every v1 key, the worker id, the token file and the state directory included, so the Rust worker registers as the
//! same worker over the same state: the receipts outbox, the worktree registries, the hub registration receipt and
//! the retained dirty checkouts. Those are counted, never changed. `--check` also lists, by name only, the variables
//! of the service environment that no longer reach agent sessions (the stripped environment of P2-04).

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::config::WorkerConfig;

/// The default directory of the v2 configuration, beside the v1 one.
pub const OUT_DIR: &str = "kordlet-v2";
/// The v2 configuration's file name.
pub const OUT_FILE: &str = "worker.toml";

/// What the v1 state holds, counted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StateFacts {
    pub exists: bool,
    pub receipts: usize,
    pub worktree_registries: usize,
    pub hub_registration: bool,
    pub retained_checkouts: usize,
}

/// What an import found and wrote.
#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub config: PathBuf,
    pub worker_id: String,
    pub token_file: PathBuf,
    pub state_dir: PathBuf,
    pub projects: Vec<String>,
    pub state: StateFacts,
    /// Names only; set by `--check`.
    pub env_not_forwarded: Option<Vec<String>>,
}

fn count(dir: &Path, keep: impl Fn(&std::fs::DirEntry) -> bool) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().filter(|e| keep(e)).count())
        .unwrap_or(0)
}

/// Counts the v1 state without changing it.
pub fn state_facts(state: &Path) -> StateFacts {
    let worktrees = state.join("worktrees");
    StateFacts {
        exists: state.is_dir(),
        receipts: count(&state.join("receipts"), |e| e.file_type().is_ok_and(|t| t.is_file())),
        worktree_registries: count(&worktrees, |e| {
            e.path().extension().is_some_and(|x| x == "json") && e.file_type().is_ok_and(|t| t.is_file())
        }),
        hub_registration: state.join("hub-registration.json").is_file(),
        retained_checkouts: count(&worktrees, |e| e.file_type().is_ok_and(|t| t.is_dir())),
    }
}

/// TOML from a v1 JSON object. A `null` value has no TOML form and is left out, as v1 treats a missing key.
fn to_toml(object: &serde_json::Map<String, Value>) -> Result<String, String> {
    fn convert(v: &Value) -> Option<toml::Value> {
        Some(match v {
            Value::Null => return None,
            Value::Bool(b) => toml::Value::Boolean(*b),
            Value::Number(n) => match n.as_i64() {
                Some(i) => toml::Value::Integer(i),
                None => toml::Value::Float(n.as_f64()?),
            },
            Value::String(s) => toml::Value::String(s.clone()),
            Value::Array(items) => toml::Value::Array(items.iter().filter_map(convert).collect()),
            Value::Object(map) => toml::Value::Table(
                map.iter()
                    .filter_map(|(k, v)| convert(v).map(|v| (k.clone(), v)))
                    .collect(),
            ),
        })
    }
    let table: toml::map::Map<String, toml::Value> = object
        .iter()
        .filter_map(|(k, v)| convert(v).map(|v| (k.clone(), v)))
        .collect();
    toml::to_string(&toml::Value::Table(table)).map_err(|e| e.to_string())
}

/// Imports the v1 worker configuration at `v1_config`. Writes only the new file, which must not exist yet unless it
/// already holds exactly this translation. `service_env` is the environment the v1 service runs with (for `check`).
pub fn import<I, K, V>(
    v1_config: &Path,
    out_dir: Option<&Path>,
    check: bool,
    service_env: I,
) -> Result<ImportReport, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<std::ffi::OsString>,
    V: Into<std::ffi::OsString>,
{
    let text =
        std::fs::read_to_string(v1_config).map_err(|e| format!("cannot read {}: {}", v1_config.display(), e.kind()))?;
    WorkerConfig::from_v1_json(&text).map_err(|e| e.0)?;
    let mut object: serde_json::Map<String, Value> =
        serde_json::from_str(&text).map_err(|_| "the v1 configuration is not a JSON object".to_string())?;
    let base = v1_config.parent().unwrap_or(Path::new("."));
    // v1 resolves these against the configuration's own directory; the translation names them absolutely, so the Rust
    // worker finds the same files whatever its working directory.
    let v1_dir = std::fs::canonicalize(v1_config)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .ok_or_else(|| format!("cannot resolve the directory of {}", v1_config.display()))?;
    v1_local_paths(
        &mut object,
        &v1_dir,
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    );
    let cfg = WorkerConfig::from_v1_json(&Value::Object(object.clone()).to_string()).map_err(|e| e.0)?;
    let dir = out_dir.map_or_else(|| base.join(OUT_DIR), Path::to_path_buf);
    let rendered = format!(
        "# Translated by `kordlet worker import-v1` from {}; the v1 file is not changed.\n{}",
        v1_config
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        to_toml(&object)?
    );
    // What is written must load as the same worker.
    let loaded = WorkerConfig::from_toml(&rendered).map_err(|e| format!("the translation does not load: {}", e.0))?;
    if loaded.id != cfg.id || loaded.state_dir != cfg.state_dir || loaded.token_file != cfg.token_file {
        return Err("the translation names another worker, state or token".into());
    }
    let path = dir.join(OUT_FILE);
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == rendered => {}
        Ok(_) => {
            return Err(format!(
                "{} already exists with other content; it is not overwritten",
                path.display()
            ));
        }
        Err(_) => {
            kordlet_proc::private_dir(&dir).map_err(|e| e.to_string())?;
            kordlet_proc::atomic_write(&path, rendered.as_bytes(), true).map_err(|e| e.to_string())?;
        }
    }
    Ok(ImportReport {
        config: path,
        worker_id: cfg.id.clone(),
        token_file: cfg.token_file.clone(),
        state_dir: cfg.state_dir.clone(),
        projects: cfg.projects.keys().cloned().collect(),
        state: state_facts(&cfg.state_dir),
        env_not_forwarded: check.then(|| kordlet_proc::env::stripped_names(service_env)),
    })
}

/// The keys v1 resolves against its configuration file's directory (`swarmhub/config.py` `load`), `~` expanded.
pub const V1_LOCAL_PATHS: [&str; 5] = ["data_dir", "state_dir", "worktree_dir", "token_file", "ca_file"];

/// Rewrites [`V1_LOCAL_PATHS`] in a v1 configuration as v1 reads them: `~/` under `home`, a relative path under
/// `config_dir`, and `.` and `..` folded away.
pub fn v1_local_paths(object: &mut serde_json::Map<String, Value>, config_dir: &Path, home: Option<&Path>) {
    for key in V1_LOCAL_PATHS {
        let Some(text) = object.get(key).and_then(Value::as_str) else {
            continue;
        };
        let child = match (text.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ if text == "~" && home.is_some() => home.map(Path::to_path_buf).unwrap_or_default(),
            _ => PathBuf::from(text),
        };
        let joined = if child.is_absolute() {
            child
        } else {
            config_dir.join(child)
        };
        let mut clean = PathBuf::new();
        for part in joined.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    clean.pop();
                }
                other => clean.push(other),
            }
        }
        object.insert(key.into(), Value::String(clean.display().to_string()));
    }
}

/// The exit code of a confirmed handover trial.
pub const TRIAL_CONFIRMED: u8 = 86;

/// What a handover trial checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Trial {
    pub registered: bool,
    pub heartbeat: bool,
    /// Every enrolled project path, readable by this binary.
    pub projects: Vec<(String, bool)>,
}

impl Trial {
    pub fn confirmed(&self) -> bool {
        self.registered && self.heartbeat && self.projects.iter().all(|(_, ok)| *ok)
    }
}

/// The handover trial (handover step 4): registers as the same worker id, sends one heartbeat, and touches every
/// enrolled project path. The caller holds the state lock and maps a confirmed trial to [`TRIAL_CONFIRMED`].
pub fn handover_trial(cfg: &WorkerConfig, client: &crate::v1_client::V1Client, version: &str) -> Trial {
    let body = crate::run_loop::advertise(cfg, &[], &[], version, false);
    let registered = client.register(&body).is_ok();
    let heartbeat = registered && client.heartbeat(&serde_json::json!({"active_jobs": 0})).is_ok();
    let projects = cfg
        .projects
        .iter()
        .map(|(id, p)| {
            let root = p.get("root").and_then(Value::as_str).map(PathBuf::from);
            (id.clone(), root.is_some_and(|r| std::fs::read_dir(r).is_ok()))
        })
        .collect();
    Trial {
        registered,
        heartbeat,
        projects,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn v1(dir: &Path) -> PathBuf {
        let state = dir.join("state");
        std::fs::create_dir_all(state.join("receipts")).unwrap();
        std::fs::write(state.join("receipts/r1.json"), "{}").unwrap();
        std::fs::create_dir_all(state.join("worktrees/job-1")).unwrap();
        std::fs::write(state.join("worktrees/registry.json"), "{}").unwrap();
        std::fs::write(state.join("hub-registration.json"), "{}").unwrap();
        let path = dir.join("worker.json");
        let config = json!({"id": "worker-1", "machine": "host-a", "controller": "https://ctl.example.com",
            "token_file": dir.join("worker.key"), "state_dir": state, "evidence_answers": false,
            "projects": {"demo": {"root": dir.join("demo"), "authorization": "Fixture scope"}},
            "hub": null, "poll_s": 3});
        std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        path
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        for entry in walk(dir) {
            out.push((entry.clone(), std::fs::read(&entry).unwrap_or_default()));
        }
        out.sort();
        out
    }

    // The translation names v1's local paths absolutely, resolved as v1 resolves them: against the configuration's
    // directory, `~` under the home directory; an absolute path stays, other keys are not touched.
    #[test]
    fn the_translation_names_v1s_local_paths_absolutely() {
        let mut object = json!({"state_dir": "state", "token_file": "./keys/../keys/w.key", "worktree_dir": "../wt",
            "ca_file": "~/ca.pem", "data_dir": "/abs/data", "id": "state"})
        .as_object()
        .cloned()
        .unwrap();
        v1_local_paths(&mut object, Path::new("/etc/kordlet"), Some(Path::new("/var/empty/h")));
        assert_eq!(object["state_dir"], "/etc/kordlet/state");
        assert_eq!(object["token_file"], "/etc/kordlet/keys/w.key");
        assert_eq!(object["worktree_dir"], "/etc/wt");
        assert_eq!(object["ca_file"], "/var/empty/h/ca.pem");
        assert_eq!(object["data_dir"], "/abs/data");
        assert_eq!(object["id"], "state");
        // End to end: a v1 file with relative paths translates to a configuration that finds the same files from
        // anywhere.
        let dir = tempfile::tempdir().unwrap();
        let config = v1(dir.path());
        let mut v1_doc: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        v1_doc["state_dir"] = json!("state");
        v1_doc["token_file"] = json!("worker.key");
        std::fs::write(&config, v1_doc.to_string()).unwrap();
        let report = import(&config, None, false, Vec::<(String, String)>::new()).unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let loaded = WorkerConfig::load(&report.config).unwrap();
        assert_eq!(
            (loaded.state_dir, loaded.token_file),
            (real.join("state"), real.join("worker.key"))
        );
        assert!(report.state.exists);
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                out.extend(walk(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[test]
    fn a_trial_confirms_only_when_it_registers_beats_and_reaches_every_project() {
        use crate::v1_client::{ControllerError, V1Client, fake::FakeController};
        let dir = tempfile::tempdir().unwrap();
        let config = v1(dir.path());
        let cfg = WorkerConfig::load(&config).unwrap();
        let fake = FakeController::new();
        let client = V1Client::new(fake.clone(), "worker-1");
        // The project root does not exist yet.
        assert!(!handover_trial(&cfg, &client, "2.1.0").confirmed());
        std::fs::create_dir_all(dir.path().join("demo")).unwrap();
        let trial = handover_trial(&cfg, &client, "2.1.0");
        assert!(trial.confirmed(), "{trial:?}");
        assert!(fake.paths().iter().any(|p| p.ends_with("/workers/register")));
        let refused = FakeController::new();
        refused.script(|path, _| {
            path.ends_with("register")
                .then(|| Err(ControllerError::rejected(403, "no")))
        });
        assert!(!handover_trial(&cfg, &V1Client::new(refused, "worker-1"), "2.1.0").confirmed());
    }

    #[test]
    fn the_v2_config_is_the_same_worker_and_the_v1_state_is_only_read() {
        let dir = tempfile::tempdir().unwrap();
        let config = v1(dir.path());
        let before = snapshot(&dir.path().join("state"));
        let v1_bytes = std::fs::read(&config).unwrap();
        let env = [
            ("PATH", "/usr/bin"),
            ("OPENAI_API_KEY", "sk-test"),
            ("DEPLOY_TOKEN", "x"),
        ];
        let report = import(&config, None, true, env).unwrap();
        assert_eq!(report.worker_id, "worker-1");
        assert_eq!(report.projects, ["demo"]);
        assert_eq!(
            report.state,
            StateFacts {
                exists: true,
                receipts: 1,
                worktree_registries: 1,
                hub_registration: true,
                retained_checkouts: 1
            }
        );
        let dropped = report.env_not_forwarded.unwrap();
        assert!(dropped.contains(&"OPENAI_API_KEY".to_string()) && dropped.contains(&"DEPLOY_TOKEN".to_string()));
        assert!(!dropped.contains(&"PATH".to_string()));
        let loaded = WorkerConfig::load(&report.config).unwrap();
        assert_eq!(loaded.id, "worker-1");
        assert_eq!(loaded.state_dir, dir.path().join("state"));
        assert_eq!(
            snapshot(&dir.path().join("state")),
            before,
            "the v1 state was not changed"
        );
        assert_eq!(
            std::fs::read(&config).unwrap(),
            v1_bytes,
            "the v1 configuration was not changed"
        );
        // A second run is a no-op; a different file in its place is never overwritten.
        assert!(import(&config, None, false, Vec::<(String, String)>::new()).is_ok());
        std::fs::write(&report.config, "id = \"someone-else\"\n").unwrap();
        assert!(import(&config, None, false, Vec::<(String, String)>::new()).is_err());
    }
}
