//! `kordlet worker`: the worker role.
//!
//! `worker run` reads the worker configuration (a v1 `worker.json`, or the worker's own TOML), mints the worker's
//! `LiveGrant`, reads the token, builds the controller transport and the job host (enrollments, drivers, workspace,
//! command runner, hub bridge) and runs the pull loop until it is stopped or the controller refuses the worker.
//!
//! A configuration read from a v1 `worker.json` is an imported enrollment: its sessions run without an OS profile, as
//! v1's did, and with the stripped environment.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::LiveGrant;
use kordlet_targets::deploy::NetHealth;
use kordlet_targets::worktree::retention::GcPolicy;
use kordlet_targets::worktree::deps::ProcExec;
use kordlet_worker::config::WorkerConfig;
use kordlet_worker::evidence::FetchError;
use kordlet_worker::execute::agent::{self, ControllerArtifacts, HostParts, SystemDrivers, WorkerHost};
use kordlet_worker::hub_bridge::HubBridge;
use kordlet_worker::run_loop::{self, Deps, ExitReason, RealWaiter, STARTUP_LOCK_WAIT};
use kordlet_worker::v1_client::{HttpTransport, V1Client};
use serde_json::{Map, Value};

/// The `worker` command.
pub fn command() -> Command {
    Command::new("worker")
        .about("Run the worker, or import a v1 worker configuration")
        .subcommand(
            Command::new("run")
                .about("Run the worker")
                .arg(
                    Arg::new("config")
                        .long("config")
                        .value_name("PATH")
                        .help("Path of the worker configuration")
                        .required(true),
                )
                .arg(
                    Arg::new("once")
                        .long("once")
                        .action(ArgAction::SetTrue)
                        .help("Process at most one lease, then exit"),
                )
                .arg(
                    Arg::new("handover-trial")
                        .long("handover-trial")
                        .action(ArgAction::SetTrue)
                        .help("Run as a trial under a v1 supervisor"),
                ),
        )
        .subcommand(
            Command::new("import-v1")
                .about("Translate a v1 worker configuration")
                .arg(
                    Arg::new("config")
                        .long("config")
                        .value_name("PATH")
                        .help("The v1 worker.json")
                        .required(true),
                )
                .arg(
                    Arg::new("check")
                        .long("check")
                        .action(ArgAction::SetTrue)
                        .help("Check only; write nothing"),
                ),
        )
}

/// Runs the `worker` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    match matches.subcommand() {
        Some(("run", sub)) => {
            let path = PathBuf::from(sub.get_one::<String>("config").expect("required"));
            match serve(&path, sub.get_flag("once")) {
                Ok(code) => code,
                Err(message) => {
                    eprintln!("kordlet worker: {message}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(("import-v1", _)) => crate::not_built("worker import-v1"),
        _ => {
            let _ = command().print_help();
            ExitCode::FAILURE
        }
    }
}

/// Where agent checkouts live: the configured folder, else `<state>/worktrees`.
fn worktree_dir(cfg: &WorkerConfig, state: &Path) -> PathBuf {
    match cfg.worktree_dir.as_ref().and_then(Value::as_str) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => state.join("worktrees"),
    }
}

fn serve(path: &Path, once: bool) -> Result<ExitCode, String> {
    let cfg = WorkerConfig::load(path).map_err(|e| e.0)?;
    cfg.validate().map_err(|e| e.0)?;
    let imported = path.extension().is_some_and(|e| e == "json");
    let base = cfg.controller_url().map_err(|e| e.0)?;
    let grant = LiveGrant::issue("worker");
    let token = kordlet_secrets::file::read_file(&grant, &cfg.token_file)
        .map_err(|e| format!("cannot read the worker token: {e}"))?;
    let token = String::from_utf8(token.expose().to_vec())
        .map_err(|_| "the worker token is not text".to_string())?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err("the worker token is empty".into());
    }
    let ca_pem = match &cfg.ca_file {
        Some(file) => Some(std::fs::read(file).map_err(|e| format!("cannot read the CA file: {e}"))?),
        None => None,
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime: {e}"))?;
    let secrets = vec![token.clone()];
    let transport = HttpTransport::new(
        grant.clone(),
        &base,
        token,
        cfg.allow_insecure_http,
        ca_pem,
        Vec::new(),
        runtime.handle().clone(),
    )
    .map_err(|e| format!("cannot build the controller client: {e}"))?;
    let transport = Arc::new(transport);
    let client = V1Client::new(transport.clone(), &cfg.id);
    let state = cfg.prepare_state_dir().map_err(|e| e.0)?;
    let worktrees = worktree_dir(&cfg, &state);
    let helper = std::env::current_exe().map_err(|e| format!("cannot find the kordlet binary: {e}"))?;
    let history_client = client.clone();
    let fetch_client = client.clone();
    let mut host = WorkerHost::new(HostParts {
        worker_id: cfg.id.clone(),
        machine: cfg.machine.clone(),
        state: state.clone(),
        worktrees: worktrees.clone(),
        projects: cfg.projects.clone(),
        harnesses: cfg.harnesses.clone(),
        grant: grant.clone(),
        drivers: Arc::new(SystemDrivers { helper }),
        artifacts: Arc::new(ControllerArtifacts(client.clone())),
        exec: Arc::new(ProcExec::default()),
        clock: Arc::new(kordlet_proc::clock::SystemClock),
        health: Arc::new(NetHealth::new(grant.clone(), runtime.handle().clone())),
    });
    host.imported = imported;
    host.evidence_answers = cfg.evidence_answers();
    host.secrets = secrets.clone();
    host.runtime_preflight = cfg.runtime_preflight.clone();
    let upload_client = client.clone();
    host.upload_evidence = Arc::new(move |body| upload_client.artifact(body).map_err(|e| e.message));
    let mut workspace = kordlet_targets::worktree::checkout::WorkspaceConfig::new(&cfg.id, &state, &worktrees);
    workspace.job_retention_hours = cfg.retention_hours("job_worktree_retention_hours").map_err(|e| e.0)?;
    workspace.owner_retention_hours = cfg.retention_hours("app_worktree_retention_hours").map_err(|e| e.0)?;
    workspace.min_free_bytes = cfg.min_free_bytes();
    workspace.external_worktrees = cfg.worktree_dir.is_some();
    host.workspace = kordlet_targets::worktree::checkout::Workspace::new(workspace);
    host.history_grants = Arc::new(move || history_client.history_grants().map_err(|e| e.message));
    host.fetch = Arc::new(move |path| {
        let id = path.rsplit('/').next().unwrap_or_default();
        fetch_client.fetch_artifact(id).map_err(|e| match e.status {
            Some(status) => FetchError::Status(status),
            None if e.transient => FetchError::Network,
            None => FetchError::Other,
        })
    });
    if cfg.hub_configured() {
        match HubBridge::from_config(&cfg.hub) {
            Ok(bridge) => host.hub = Some(std::sync::Mutex::new(bridge)),
            Err(e) => tracing::warn!(error = %e.0, "the hub bridge is unavailable; hub-locked projects are refused"),
        }
    }
    let stop = host.stop.clone();
    let host = Arc::new(host);
    agent::install(host.clone());
    let available: Vec<String> = cfg.harnesses.keys().cloned().collect();
    let evidence: Vec<String> = cfg
        .harnesses
        .iter()
        .filter(|(_, s)| s.get("context_only_enabled").is_none_or(|v| v == &Value::Bool(true)))
        .map(|(h, _)| h.clone())
        .collect();
    let mut register_body = run_loop::advertise(
        &cfg,
        &available,
        &evidence,
        env!("CARGO_PKG_VERSION"),
        host.hub.is_some(),
    );
    let harnesses: BTreeMap<String, Value> = cfg.harnesses.clone();
    if let Ok(profiles) = kordlet_worker::execute::modes::local_profiles(&harnesses) {
        register_body["local_harness_profiles"] = profiles;
    }
    let gc_host = host.clone();
    let last_gc: Arc<std::sync::Mutex<Option<std::time::Instant>>> = Arc::new(std::sync::Mutex::new(None));
    let deps = Deps {
        client,
        clock: Arc::new(kordlet_proc::clock::SystemClock),
        waiter: Arc::new(RealWaiter),
        runtime: runtime.handle().clone(),
        runner: Box::new(host.clone()),
        interactive_runner: cfg.interactive_lane().then(|| {
            let lane: Box<dyn run_loop::JobRunner + Send> = Box::new(host.clone());
            lane
        }),
        stop: stop.clone(),
        disk_ok: Arc::new(move || {
            let now = gc_host.clock.now();
            let due = {
                let mut last = last_gc.lock().unwrap_or_else(|p| p.into_inner());
                let due = last.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(600));
                if due {
                    *last = Some(std::time::Instant::now());
                }
                due
            };
            if due {
                let policy = GcPolicy::from_config(gc_host.workspace.config(), false);
                let _ = gc_host.workspace.gc(&policy, now);
            }
            gc_host.workspace.relieve_disk_pressure(now).is_ok()
        }),
        heartbeat_fields: Arc::new(Map::new),
        register_body,
        secrets,
        once,
        lock_wait: STARTUP_LOCK_WAIT,
    };
    let reason = run_loop::run(&cfg, deps);
    stop.store(true, Ordering::SeqCst);
    Ok(match reason {
        ExitReason::Stopped | ExitReason::Once => ExitCode::SUCCESS,
        ExitReason::Rejected(e) => {
            eprintln!("kordlet worker: the controller refused the worker: {e}");
            ExitCode::FAILURE
        }
        ExitReason::StateLocked(e) => {
            eprintln!("kordlet worker: the state directory is in use: {e}");
            ExitCode::FAILURE
        }
        ExitReason::Config(e) => {
            eprintln!("kordlet worker: {}", e.0);
            ExitCode::FAILURE
        }
    })
}
