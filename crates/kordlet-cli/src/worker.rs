//! `kordlet worker`: the worker role.
//!
//! `worker run` reads the worker configuration (a v1 `worker.json`, or the worker's own TOML), mints the worker's
//! `LiveGrant`, reads the token, builds the controller transport and the job host (enrollments, drivers, workspace,
//! command runner, hub bridge) and runs the pull loop until it is stopped or the controller refuses the worker.
//!
//! A configuration read from a v1 `worker.json` is an imported enrollment: its sessions run without an OS profile, as
//! v1's did, and with the stripped environment.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::LiveGrant;
use kordlet_proc::sandbox::profile::SandboxProfile;
use kordlet_targets::deploy::NetHealth;
use kordlet_targets::worktree::deps::ProcExec;
use kordlet_targets::worktree::retention::GcPolicy;
use kordlet_worker::config::WorkerConfig;
use kordlet_worker::evidence::FetchError;
use kordlet_worker::execute::agent::{self, ControllerArtifacts, HostParts, SystemDrivers, WorkerHost};
use kordlet_worker::hub_bridge::HubLink;
use kordlet_worker::link::{HttpLink, LinkClient};
use kordlet_worker::run_loop::{self, Deps, ExitReason, LinkDeps, RealWaiter, STARTUP_LOCK_WAIT};
use kordlet_worker::spool::Spool;
use kordlet_worker::v1_client::{HttpTransport, V1Client};
use serde_json::Value;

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
                        .help("Also list, by name, the service variables that no longer reach agent sessions"),
                ),
        )
}

/// Runs the `worker` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    match matches.subcommand() {
        Some(("run", sub)) if sub.get_flag("handover-trial") => {
            let path = PathBuf::from(sub.get_one::<String>("config").expect("required"));
            match handover_trial(&path) {
                Ok(code) => code,
                Err(message) => {
                    eprintln!("kordlet worker: handover trial: {message}");
                    ExitCode::FAILURE
                }
            }
        }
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
        Some(("import-v1", sub)) => {
            let path = PathBuf::from(sub.get_one::<String>("config").expect("required"));
            match kordlet_worker::import_v1::import(&path, None, sub.get_flag("check"), std::env::vars_os()) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("kordlet worker import-v1: {message}");
                    ExitCode::FAILURE
                }
            }
        }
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

/// Counts the jobs a runner is executing, so the updater acts only while the worker is idle.
struct Counting<R> {
    inner: R,
    busy: Arc<AtomicUsize>,
}

impl<R: run_loop::JobRunner> run_loop::JobRunner for Counting<R> {
    fn execute(&mut self, job: run_loop::Job, ctx: run_loop::JobCtx) -> run_loop::JobResult {
        self.busy.fetch_add(1, Ordering::SeqCst);
        let result = self.inner.execute(job, ctx);
        self.busy.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

/// What the self-update thread needs.
struct Updater {
    release: kordlet_worker::config::ReleaseSettings,
    config: PathBuf,
    base: String,
    token: String,
    allow_insecure_http: bool,
    ca_pem: Option<Vec<u8>>,
    grant: LiveGrant,
    runtime: tokio::runtime::Handle,
    busy: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

/// How long a new self-check may take.
const SELF_CHECK_DEADLINE: Duration = Duration::from_secs(120);
/// The first check waits this long, so a version on trial commits before it looks for the next one.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(300);

/// Checks for a release every `check_minutes` while idle; once one is staged as `pending`, stops the worker so the
/// launcher starts it. A failure is logged and retried at the next turn.
fn start_updater(u: Updater) {
    let Some(key) = kordlet_secrets::sign::PublicKey::from_hex(&u.release.public_key) else {
        return;
    };
    let channel = u.release.channel.clone().unwrap_or_else(|| "fleet".to_string());
    let allow_http = if u.allow_insecure_http {
        kordlet_worker::v1_client::url_host_port(&u.base)
    } else {
        None
    };
    let source = match kordlet_worker::update::HttpSource::new(
        u.grant.clone(),
        &u.base,
        u.token.clone(),
        &channel,
        allow_http,
        u.ca_pem.clone(),
        u.runtime.clone(),
    ) {
        Ok(source) => source,
        Err(e) => {
            tracing::warn!(target: "kordlet::update", error = %e, "the release client could not be built");
            return;
        }
    };
    let every = Duration::from_secs(u.release.check_minutes.unwrap_or(30).max(1) * 60);
    let _ = std::thread::Builder::new()
        .name("kordlet-update".into())
        .spawn(move || {
            let mut wait = FIRST_CHECK_AFTER;
            loop {
                let mut waited = Duration::ZERO;
                while waited < wait {
                    if u.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    waited += Duration::from_secs(5);
                }
                wait = every;
                if u.busy.load(Ordering::SeqCst) > 0 {
                    continue;
                }
                let config = u.config.clone();
                let self_check = move |binary: &Path| -> Result<(), String> {
                    let argv = [
                        binary.as_os_str().to_os_string(),
                        "self-check".into(),
                        "--role".into(),
                        "worker".into(),
                        "--config".into(),
                        config.as_os_str().to_os_string(),
                    ];
                    let cwd = binary.parent().unwrap_or(Path::new("."));
                    let cmd = kordlet_proc::BoundedCommand::new(argv, cwd, SELF_CHECK_DEADLINE);
                    let mut sink = kordlet_proc::run::NullSink;
                    match kordlet_proc::run(&cmd, &mut sink, &kordlet_proc::CancelToken::new()) {
                        Ok(r) if r.success() => Ok(()),
                        Ok(r) => Err(format!("exit {:?}", r.exit_code)),
                        Err(e) => Err(e.to_string()),
                    }
                };
                match kordlet_worker::update::check(&u.release.install, &key, &source, &self_check) {
                    Ok(kordlet_worker::update::Checked::Staged { version }) => {
                        eprintln!("kordlet worker: release {version} is installed; stopping so the launcher starts it");
                        u.stop.store(true, Ordering::SeqCst);
                        return;
                    }
                    Ok(kordlet_worker::update::Checked::UpToDate) => {}
                    Err(e) => tracing::warn!(target: "kordlet::update", error = %e, "the release check failed"),
                }
            }
        });
}

/// `worker run --handover-trial`: under a v1 supervisor, take the state lock, register as the same worker, beat
/// once, reach every enrolled project, and exit with `TRIAL_CONFIRMED` when all of it worked.
fn handover_trial(path: &Path) -> Result<ExitCode, String> {
    let cfg = WorkerConfig::load(path).map_err(|e| e.0)?;
    let state = cfg.prepare_state_dir().map_err(|e| e.0)?;
    let _lock = kordlet_proc::StateLock::acquire_wait(&state, STARTUP_LOCK_WAIT, &|| false)
        .map_err(|e| format!("the state directory is in use: {e}"))?;
    let base = cfg.controller_url().map_err(|e| e.0)?;
    let grant = LiveGrant::issue("worker handover trial");
    let token = kordlet_secrets::file::read_file(&grant, &cfg.token_file)
        .map_err(|e| format!("cannot read the worker token: {e}"))?;
    let token = String::from_utf8_lossy(token.expose()).trim().to_string();
    let ca_pem = match &cfg.ca_file {
        Some(file) => Some(std::fs::read(file).map_err(|e| format!("cannot read the CA file: {e}"))?),
        None => None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let transport = HttpTransport::new(
        grant,
        &base,
        token,
        cfg.allow_insecure_http,
        ca_pem,
        Vec::new(),
        runtime.handle().clone(),
    )
    .map_err(|e| format!("cannot build the controller client: {e}"))?;
    let client = V1Client::new(Arc::new(transport), &cfg.id);
    let trial = kordlet_worker::import_v1::handover_trial(&cfg, &client, this_version());
    println!("{}", serde_json::to_string(&trial).unwrap_or_default());
    Ok(if trial.confirmed() {
        ExitCode::from(kordlet_worker::import_v1::TRIAL_CONFIRMED)
    } else {
        ExitCode::FAILURE
    })
}

/// Installs the archive stage (P6-06) from the worker's `private_history` section: the loopback reader when the
/// section enables it, the summariser it names, and the controller's archive route. What is missing is kept as the
/// reason an archive job reports; nothing here opens a connection.
fn install_archive(
    cfg: &WorkerConfig,
    grant: &LiveGrant,
    runtime: &tokio::runtime::Handle,
    client: &V1Client,
    host: Arc<WorkerHost>,
) {
    use kordlet_worker::execute::archive::{self, ArchiveHost, ArchiveRead, ControllerSink, LoopbackReader};
    let section = &cfg.private_history;
    let reader = archive::ReaderSettings::from_section(section)
        .and_then(|s| LoopbackReader::connect(grant, &s, runtime.clone()))
        .map(|r| Arc::new(r) as Arc<dyn ArchiveRead>)
        .map_err(|e| e.to_string());
    archive::install(Arc::new(ArchiveHost {
        worker_id: cfg.id.clone(),
        machine: cfg.machine.clone(),
        reader,
        summariser: archive::summariser_from(section, grant, runtime.clone()),
        sink: Arc::new(ControllerSink(client.clone())),
        project: Arc::new(move |id| host.project(id)),
    }));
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
    let update_token = token.clone();
    let link_token = token.clone();
    let transport = HttpTransport::new(
        grant.clone(),
        &base,
        token,
        cfg.allow_insecure_http,
        ca_pem.clone(),
        Vec::new(),
        runtime.handle().clone(),
    )
    .map_err(|e| format!("cannot build the controller client: {e}"))?;
    let transport = Arc::new(transport);
    let client = V1Client::new(transport.clone(), &cfg.id);
    let state = cfg.prepare_state_dir().map_err(|e| e.0)?;
    // Link v2, when configured: the down link, beats and the spool of journaled frames. Each start takes a boot
    // above the last, so its beats never go back. A controller without link v2 sends the worker back to v1.
    let link_client = match &cfg.link {
        Some(settings) => {
            let spool_dir = state.join("spool");
            let wall_ms =
                u64::try_from(kordlet_types::Clock::now(&kordlet_proc::clock::SystemClock).0 / 1000).unwrap_or(0);
            let boot = Spool::next_boot(&spool_dir, wall_ms).map_err(|e| format!("cannot open the link spool: {e}"))?;
            let spool = Spool::open(&spool_dir, boot).map_err(|e| format!("cannot open the link spool: {e}"))?;
            let http = HttpLink::new(
                grant.clone(),
                &base,
                link_token,
                cfg.allow_insecure_http,
                ca_pem.clone(),
                runtime.handle().clone(),
            )
            .map_err(|e| format!("cannot build the link client: {e}"))?;
            let client = LinkClient::new(&cfg.id, Arc::new(http), spool);
            Some((
                if settings.stream {
                    client
                } else {
                    client.long_poll_only()
                },
                settings.slots,
            ))
        }
        None => None,
    };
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
    host.upload_evidence = Arc::new(move |body| {
        retry_transient(EVIDENCE_PATIENCE, || upload_client.artifact(body)).map_err(|e| e.message)
    });
    let mut workspace = kordlet_targets::worktree::checkout::WorkspaceConfig::new(&cfg.id, &state, &worktrees);
    workspace.job_retention_hours = cfg.retention_hours("job_worktree_retention_hours").map_err(|e| e.0)?;
    workspace.owner_retention_hours = cfg.retention_hours("app_worktree_retention_hours").map_err(|e| e.0)?;
    workspace.min_free_bytes = cfg.min_free_bytes();
    workspace.external_worktrees = cfg.worktree_dir.is_some();
    host.workspace = kordlet_targets::worktree::checkout::Workspace::new(workspace);
    host.node.default_bypass = cfg.sandbox_default.as_deref() == Some("bypass");
    if !imported {
        // A native enrollment is confined by Kordlet's own OS profile, so the node first shows it can apply one. The
        // canary runs a local child only: it opens no connection to anything.
        let profile = SandboxProfile::workspace_write(&worktrees, Vec::new());
        let _ = std::fs::create_dir_all(&worktrees);
        host.node.kordlet_os_supported = kordlet_proc::sandbox::canary::run(&profile, &worktrees).passed(true);
    }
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
        host.hub = Some(std::sync::Mutex::new(HubLink::new(cfg.hub.clone(), &state, &cfg.id)));
    }
    let stop = host.stop.clone();
    let host = Arc::new(host);
    agent::install(host.clone());
    install_archive(&cfg, &grant, runtime.handle(), &client, host.clone());
    let live = live::Live::new(&cfg, host.clone(), client.clone(), &state, &worktrees);
    // The hub is tried before the first registration, so the worker advertises what it can really do.
    live.hub_heartbeat("active", false);
    let register_body = live.advertise();
    let busy = Arc::new(AtomicUsize::new(0));
    if let Some(release) = cfg.release.clone() {
        start_updater(Updater {
            release,
            config: path.to_path_buf(),
            base: base.clone(),
            token: update_token,
            allow_insecure_http: cfg.allow_insecure_http,
            ca_pem,
            grant: grant.clone(),
            runtime: runtime.handle().clone(),
            busy: busy.clone(),
            stop: stop.clone(),
        });
    }
    let gc_host = host.clone();
    let last_gc: Arc<std::sync::Mutex<Option<std::time::Instant>>> = Arc::new(std::sync::Mutex::new(None));
    let deps = Deps {
        client,
        clock: Arc::new(kordlet_proc::clock::SystemClock),
        waiter: Arc::new(RealWaiter),
        runtime: runtime.handle().clone(),
        runner: Box::new(Counting {
            inner: host.clone(),
            busy: busy.clone(),
        }),
        interactive_runner: cfg.interactive_lane().then(|| {
            let lane: Box<dyn run_loop::JobRunner + Send> = Box::new(Counting {
                inner: host.clone(),
                busy: busy.clone(),
            });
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
        heartbeat_fields: {
            let live = live.clone();
            // The first heartbeat comes after the controller accepted the registration: under the launcher, that is
            // when a new version commits.
            let committed = std::sync::Once::new();
            Arc::new(move || {
                committed.call_once(|| {
                    let _ = crate::launcher::slots::commit();
                });
                live.tick();
                live.heartbeat_fields()
            })
        },
        register_body,
        secrets,
        once,
        lock_wait: STARTUP_LOCK_WAIT,
        // Link v2 is chosen by the worker configuration (`link`); against a controller without `LinkV2` the worker
        // keeps the v1 protocol, unchanged. One runner per slot.
        link: link_client.map(|(client, slots)| LinkDeps {
            client,
            runners: (1..slots)
                .map(|_| {
                    let runner: Box<dyn run_loop::JobRunner + Send> = Box::new(Counting {
                        inner: host.clone(),
                        busy: busy.clone(),
                    });
                    runner
                })
                .collect(),
            // A `probe` frame is answered with the same bounded health request the deploy stage uses.
            health: Some(Arc::new(NetHealth::new(grant.clone(), runtime.handle().clone()))),
        }),
    };
    let reason = run_loop::run(&cfg, deps);
    stop.store(true, Ordering::SeqCst);
    live.hub_heartbeat("offline", false);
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

/// The version a worker registers with. The controller keeps a registration's `version` only in v1's shape (8 to 64
/// lowercase hex characters, v1's code digest) and stores anything else as unknown. So: the launcher's slot version
/// (`KORDLET_LAUNCHER_VERSION`) when it has that shape, else the SHA-256 of this binary (what is actually running),
/// else the crate version (which the controller then shows as unknown).
pub fn registered_version(launcher: Option<&str>, binary: Option<&Path>) -> String {
    let hex =
        |v: &str| (8..=64).contains(&v.len()) && v.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if let Some(v) = launcher.filter(|v| hex(v)) {
        return v.to_string();
    }
    binary
        .and_then(|b| std::fs::read(b).ok())
        .map(|bytes| kordlet_types::hash::sha256_hex(&bytes))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// [`registered_version`] of this process, read once.
fn this_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let launcher = std::env::var(crate::launcher::slots::VERSION_ENV).ok();
        registered_version(launcher.as_deref(), std::env::current_exe().ok().as_deref())
    })
}

/// What the worker keeps live beside its jobs: the hub session, the owner-approved managed projects and the body it
/// registers with (v1 `Worker._advertise`, `_heartbeat_hub` and `managed_worker_projects.py`).
mod live {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use kordlet_targets::worktree::deps::CommandRequest;
    use kordlet_targets::worktree::sync;
    use kordlet_worker::config::{WorkerConfig, identifier_ok};
    use kordlet_worker::execute::agent::{WorkerHost, project_spec};
    use kordlet_worker::execute::command_stage::commands;
    use kordlet_worker::run_loop;
    use kordlet_worker::v1_client::V1Client;
    use serde_json::{Map, Value, json};

    /// A managed project's source is looked at again at most this often.
    const SYNC_EVERY: Duration = Duration::from_secs(30);
    /// The hub hears from the worker at least this often.
    const HUB_EVERY: Duration = Duration::from_secs(180);

    fn truthy(value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Number(n)) => n.as_f64() != Some(0.0),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
            Some(Value::Bool(true)) => true,
        }
    }

    /// An executable by name on `PATH`, or by path.
    fn which(name: &str) -> Option<PathBuf> {
        let candidate = Path::new(name);
        if candidate.components().count() > 1 {
            return candidate.is_file().then(|| candidate.to_path_buf());
        }
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }

    /// Whether a harness enrollment names an executable this machine has (v1 `resolve_binary`).
    pub fn resolvable(harness: &str, settings: &Value) -> bool {
        if settings.get("enabled") == Some(&Value::Bool(false)) {
            return false;
        }
        let configured = settings.get("binary").and_then(Value::as_str).filter(|b| !b.is_empty());
        configured.and_then(which).or_else(|| which(harness)).is_some()
    }

    /// The managed projects of the worker: what the owner approved, what is cloned, and the status reported.
    struct Managed {
        enabled: bool,
        options: Value,
        root: PathBuf,
        cache: PathBuf,
        hub: bool,
        status: Mutex<BTreeMap<String, Value>>,
        entries: Mutex<BTreeMap<String, Value>>,
        last_sync: Mutex<Option<Instant>>,
        running: AtomicBool,
    }

    impl Managed {
        fn new(cfg: &WorkerConfig, state: &Path, worktrees: &Path) -> Managed {
            let options = cfg.managed_projects.clone();
            let enabled = options == Value::Bool(true) || options.get("enabled") == Some(&Value::Bool(true));
            let root = worktrees
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| state.to_path_buf())
                .join("managed-sources")
                .join(&cfg.id);
            let managed = Managed {
                enabled,
                options: if options.is_object() { options } else { json!({}) },
                root,
                cache: state.join("managed-projects.json"),
                hub: cfg.hub_configured(),
                status: Mutex::new(BTreeMap::new()),
                entries: Mutex::new(BTreeMap::new()),
                last_sync: Mutex::new(None),
                running: AtomicBool::new(false),
            };
            if enabled
                && std::fs::symlink_metadata(&managed.cache).is_ok_and(|m| m.is_file())
                && let Some(saved) = std::fs::read_to_string(&managed.cache)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok())
            {
                // A saved manifest is a local cache, not current authorization: it is published only after the
                // live owner manifest is reconciled.
                let mut kept = BTreeMap::new();
                for (name, entry) in saved {
                    let id = entry.get("id").and_then(Value::as_str).map(str::to_string);
                    if managed.local(&entry).is_ok() && id.as_deref() == Some(name.as_str()) && managed.owned(&entry) {
                        kept.insert(name, entry);
                    } else {
                        kept.clear();
                        break;
                    }
                }
                *managed.entries.lock().unwrap_or_else(|p| p.into_inner()) = kept;
            }
            managed
        }

        fn path(&self, entry: &Value) -> PathBuf {
            self.root
                .join(entry.get("id").and_then(Value::as_str).unwrap_or_default())
        }

        fn owned(&self, entry: &Value) -> bool {
            let (Some(id), Some(repo)) = (
                entry.get("id").and_then(Value::as_str),
                entry.get("github_repo").and_then(Value::as_str),
            ) else {
                return false;
            };
            sync::is_owned(&self.path(entry), id, repo)
        }

        /// The worker's local enrollment of an owner-approved project (v1 `_local`): verification, or publication
        /// only through the fixed pull-request adapter the worker's own registry enrolls.
        fn local(&self, entry: &Value) -> Result<Value, String> {
            let invalid = |m: &str| m.to_string();
            if !entry.is_object() {
                return Err(invalid("Invalid project manifest"));
            }
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|i| identifier_ok(i))
                .ok_or_else(|| invalid("Invalid project"))?;
            let settings = sync::policy(&project_spec(entry))
                .map_err(|e| e.full_code())?
                .ok_or_else(|| {
                    invalid("Managed project requires verification or separately enrolled PR publication")
                })?;
            let action = entry.get("completion_action").and_then(Value::as_str);
            if !matches!(action, Some("verify" | "merge"))
                || truthy(entry.get("auto_deploy"))
                || truthy(entry.get("deploy_commands"))
            {
                return Err(invalid(
                    "Managed project requires verification or separately enrolled PR publication",
                ));
            }
            let publishing = action == Some("merge");
            let adapter = json!([["@adapter:github-merge"]]);
            if publishing
                && (!matches!(
                    entry.get("merge_policy").and_then(Value::as_str),
                    Some("pull_request" | "protected_pr")
                ) || entry.get("merge_commands") != Some(&adapter))
            {
                return Err(invalid("Managed publication requires the fixed PR adapter"));
            }
            if !publishing && truthy(entry.get("merge_commands")) {
                return Err(invalid("Verification enrollment cannot contain publication commands"));
            }
            let checks = commands(entry.get("test_commands").unwrap_or(&json!([]))).map_err(|e| e.message)?;
            let auto_install = match entry.get("auto_install_dependencies") {
                None => true,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(invalid("Invalid managed dependency policy")),
            };
            let evidence = json!(["*.png", "*.json"]);
            if entry.get("evidence_globs").unwrap_or(&evidence) != &evidence {
                return Err(invalid(
                    "Managed evidence collection accepts only private PNG and JSON outputs",
                ));
            }
            let mut local = json!({
                "root": self.path(entry).to_string_lossy(), "managed": true,
                "github_repo": settings.github_repo, "github_metadata": true,
                "source_sync": entry.get("source_sync").cloned().unwrap_or(Value::Null), "test_commands": checks,
                "completion_action": "verify", "auto_deploy": false, "merge_policy": "never",
                "merge_commands": [], "deploy_commands": [], "environment": {"CI": "true"},
                "auto_install_dependencies": auto_install, "evidence_globs": evidence,
            });
            if self.hub {
                local["hub_resource"] = json!("kordlet:managed:{worker_id}:{project_id}");
            }
            if publishing {
                local["completion_action"] = json!("merge");
                // Controller enrollment alone cannot authorize a local publisher.
                let registry = self.options.get("publication").and_then(Value::as_object);
                let private = registry
                    .into_iter()
                    .flatten()
                    .find(|(repo, value)| {
                        repo.to_lowercase() == settings.github_repo.to_lowercase() && value.is_object()
                    })
                    .map(|(_, value)| value.clone());
                if let Some(private) = private {
                    let branches: Vec<String> = private
                        .get("branches")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    let policy = private.get("policy").and_then(Value::as_str).unwrap_or_default();
                    if branches.is_empty()
                        || private.get("branches").and_then(Value::as_array).map(Vec::len) != Some(branches.len())
                        || !branches.iter().all(|b| settings.branches.contains(b))
                        || !matches!(policy, "pull_request" | "protected_pr")
                    {
                        return Err(invalid("Invalid private publication enrollment"));
                    }
                    let mut named = Vec::new();
                    for branch in &branches {
                        let name = sync::branch_name(branch).map_err(|e| e.full_code())?.to_string();
                        if !named.contains(&name) {
                            named.push(name);
                        }
                    }
                    let command = commands(&json!([private.get("command").cloned().unwrap_or(Value::Null)]))
                        .map_err(|e| e.message)?
                        .remove(0);
                    if entry.get("merge_policy").and_then(Value::as_str) == Some(policy) {
                        let allowed: Vec<&Value> = entry
                            .get("merge_branches")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|b| b.as_str().is_some_and(|b| named.iter().any(|n| n == b)))
                            .collect();
                        local["merge_enabled"] = json!(!allowed.is_empty());
                        local["merge_policy"] = json!(policy);
                        local["merge_branches"] = json!(allowed);
                        local["merge_commands"] = adapter;
                        local["command_adapters"] = json!({"github-merge": command});
                        // Pushing straight to a non-default branch needs this machine's own enrollment too.
                        if private.get("direct_push") == Some(&json!(true))
                            && entry.get("direct_push") == Some(&json!(true))
                            && let Some(default) = entry.get("default_branch").and_then(Value::as_str)
                        {
                            local["direct_push"] = json!(true);
                            local["default_branch"] = json!(default);
                        }
                    }
                }
            }
            let _ = id;
            Ok(local)
        }

        /// The projects the worker runs: its configured ones and the provisioned managed ones.
        fn publish(&self, statics: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
            let mut all: BTreeMap<String, Value> = statics
                .iter()
                .filter(|(_, v)| v.get("managed") != Some(&json!(true)))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (key, entry) in self.entries.lock().unwrap_or_else(|p| p.into_inner()).iter() {
                if let Ok(local) = self.local(entry) {
                    all.insert(key.clone(), local);
                }
            }
            all
        }

        fn save(&self) {
            let text = serde_json::to_vec(&*self.entries.lock().unwrap_or_else(|p| p.into_inner())).unwrap_or_default();
            let temporary = self.cache.with_extension("tmp");
            if kordlet_proc::atomic_write(&temporary, &text, true).is_ok() {
                let _ = std::fs::rename(&temporary, &self.cache);
            }
        }

        fn observations(&self) -> Value {
            json!(*self.status.lock().unwrap_or_else(|p| p.into_inner()))
        }

        fn set_status(&self, key: &str, status: &str, reason: &str) {
            self.status
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.to_string(), json!({"status": status, "reason": reason}));
        }

        /// Clones a project's repository without a checkout into the worker's private sources, with the owner's
        /// GitHub CLI when it is installed (v1 `_clone`).
        fn clone_one(&self, host: &WorkerHost, entry: &Value) -> Result<(), String> {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
            let repo = entry.get("github_repo").and_then(Value::as_str).unwrap_or_default();
            let target = self.path(entry);
            let conflict = || "managed_source_conflict".to_string();
            if std::fs::symlink_metadata(&target).is_ok() {
                return if self.owned(entry) { Ok(()) } else { Err(conflict()) };
            }
            std::fs::create_dir_all(&self.root).map_err(|_| conflict())?;
            if std::fs::canonicalize(&self.root).map_err(|_| conflict())? != self.root {
                return Err(conflict());
            }
            let cli = self.options.get("github_cli").and_then(Value::as_str).unwrap_or("gh");
            let Some(binary) = which(cli) else {
                return sync::provision(host.workspace.git(), &self.root, id, repo).map_err(|e| e.to_string());
            };
            let temporary = self.root.join(format!(
                ".provision-{}-{}",
                std::process::id(),
                kordlet_proc::continuous_us()
            ));
            let outcome = self.clone_with(host, &binary, id, repo, &temporary, &target);
            if std::fs::symlink_metadata(&temporary).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_dir_all(&temporary);
            }
            outcome
        }

        fn clone_with(
            &self,
            host: &WorkerHost,
            binary: &Path,
            id: &str,
            repo: &str,
            temporary: &Path,
            target: &Path,
        ) -> Result<(), String> {
            let mut request = CommandRequest::new(
                vec![
                    binary.to_string_lossy().into_owned(),
                    "repo".into(),
                    "clone".into(),
                    format!("https://github.com/{repo}"),
                    temporary.to_string_lossy().into_owned(),
                    "--".into(),
                    "--no-checkout".into(),
                ],
                &self.root,
                Duration::from_secs(180),
            );
            request.set = vec![
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
                ("GH_PROMPT_DISABLED".into(), "1".into()),
            ];
            let cloned = host.exec.run(&request, &mut |_, _| {}, &|| false);
            if !cloned.is_ok_and(|o| o.returncode == Some(0) && o.error.is_none()) {
                return Err("repository_access_required".into());
            }
            let origin = host
                .workspace
                .git()
                .run_unchecked(
                    temporary,
                    &["remote", "get-url", "--all", "origin"],
                    Duration::from_secs(15),
                )
                .map_err(|_| "repository_connection_failed".to_string())?;
            if !origin.ok() || sync::remote_repo(origin.text()).as_deref() != Some(repo.to_lowercase().as_str()) {
                return Err("repository_remote_mismatch".into());
            }
            let marker = temporary.join(".git");
            if !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_dir()) {
                return Err("managed_source_conflict".into());
            }
            std::fs::write(
                marker.join(sync::OWNER_MARKER),
                json!({"project": id, "github_repo": repo}).to_string(),
            )
            .map_err(|_| "repository_connection_failed".to_string())?;
            if std::fs::symlink_metadata(target).is_ok() {
                return Err("managed_source_conflict".into());
            }
            std::fs::rename(temporary, target).map_err(|_| "repository_connection_failed".to_string())
        }
    }

    /// Everything the worker advertises and reports besides its jobs.
    pub struct Live {
        cfg: WorkerConfig,
        host: Arc<WorkerHost>,
        client: V1Client,
        available: Vec<String>,
        evidence: Vec<String>,
        profiles: Value,
        statics: BTreeMap<String, Value>,
        managed: Managed,
        last_hub: Mutex<Option<Instant>>,
    }

    impl Live {
        pub fn new(
            cfg: &WorkerConfig,
            host: Arc<WorkerHost>,
            client: V1Client,
            state: &Path,
            worktrees: &Path,
        ) -> Arc<Live> {
            let available: Vec<String> = cfg
                .harnesses
                .iter()
                .filter(|(h, s)| resolvable(h, s))
                .map(|(h, _)| h.clone())
                .collect();
            let evidence = available
                .iter()
                .filter(|h| {
                    let s = &cfg.harnesses[*h];
                    s.get("context_only_enabled").is_none_or(|v| v == &Value::Bool(true)) && !truthy(s.get("args"))
                })
                .cloned()
                .collect();
            let profiles = kordlet_worker::execute::modes::local_profiles(&cfg.harnesses).unwrap_or_else(|_| json!({}));
            Arc::new(Live {
                cfg: cfg.clone(),
                host,
                client,
                available,
                evidence,
                profiles,
                statics: cfg.projects.clone(),
                managed: Managed::new(cfg, state, worktrees),
                last_hub: Mutex::new(None),
            })
        }

        fn hub_ready(&self) -> bool {
            self.host
                .hub
                .as_ref()
                .is_some_and(|h| h.lock().unwrap_or_else(|p| p.into_inner()).ready())
        }

        /// The publication scopes the worker's own registry enrolls (v1 `_advertise`): public metadata only.
        fn publication_scopes(&self) -> Vec<Value> {
            let mut scopes: Vec<Value> = Vec::new();
            let Some(registry) = self.managed.options.get("publication").and_then(Value::as_object) else {
                return scopes;
            };
            if !self.managed.enabled || registry.len() > 32 {
                return scopes;
            }
            for (repo, enrollment) in registry {
                let valid = (|| -> Option<Value> {
                    let enrollment = enrollment.as_object()?;
                    commands(&json!([enrollment.get("command")?])).ok()?;
                    if !sync::is_repo_name(repo) || repo.len() > 201 {
                        return None;
                    }
                    let policy = enrollment.get("policy")?.as_str()?;
                    let branches = enrollment.get("branches")?.as_array()?;
                    if !matches!(policy, "pull_request" | "protected_pr") || !(1..=100).contains(&branches.len()) {
                        return None;
                    }
                    let mut named: Vec<String> = Vec::new();
                    for branch in branches {
                        let name = sync::branch_name(branch.as_str()?).ok()?.to_string();
                        if !named.contains(&name) {
                            named.push(name);
                        }
                    }
                    Some(json!({"repo": repo.to_lowercase(), "branches": named, "policy": policy}))
                })();
                match valid {
                    Some(scope) if !scopes.iter().any(|s| s["repo"] == scope["repo"]) => scopes.push(scope),
                    Some(_) => return Vec::new(),
                    None => tracing::warn!("invalid private publication enrollment; not advertising its scope"),
                }
            }
            scopes
        }

        /// The registration body.
        pub fn advertise(&self) -> Value {
            let hub_ready = self.hub_ready();
            let mut body = run_loop::advertise(
                &self.cfg,
                &self.available,
                &self.evidence,
                super::this_version(),
                hub_ready,
            );
            let projects: Vec<String> = self
                .host
                .projects()
                .into_iter()
                .filter(|(_, p)| hub_ready || !truthy(p.get("hub_resource")))
                .map(|(name, _)| name)
                .collect();
            body["projects"] = json!(projects);
            body["project_enrollment"] = self.managed.observations();
            body["local_harness_profiles"] = self.profiles.clone();
            let scopes = self.publication_scopes();
            if !scopes.is_empty()
                && let Some(list) = body["capabilities"].as_array_mut()
            {
                list.push(json!("github-pr-merge-v1"));
            }
            body["publication_scopes"] = json!(scopes);
            body
        }

        /// Heartbeats the hub; when its availability changed the worker advertises again (v1 `_heartbeat_hub`).
        pub fn hub_heartbeat(&self, status: &str, advertise: bool) {
            let Some(link) = &self.host.hub else {
                return;
            };
            let nonce = format!("{:x}", kordlet_proc::continuous_us());
            let (_, changed) =
                link.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .heartbeat(status, kordlet_proc::continuous_us(), &nonce);
            *self.last_hub.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
            if changed && advertise {
                let _ = self.client.register(&self.advertise());
            }
        }

        /// What the idle loop and every running job do between heartbeats: look at the managed projects again,
        /// keep the hub informed.
        pub fn tick(self: &Arc<Self>) {
            self.start_sync();
            let due = self
                .last_hub
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none_or(|t| t.elapsed() > HUB_EVERY);
            if due && self.host.hub.is_some() {
                self.hub_heartbeat("active", true);
            }
        }

        /// The extra fields of a heartbeat.
        pub fn heartbeat_fields(&self) -> Map<String, Value> {
            let mut fields = Map::new();
            let hub = match &self.host.hub {
                Some(link) => link.lock().unwrap_or_else(|p| p.into_inner()).status().clone(),
                None => json!({"availability": "not_configured"}),
            };
            fields.insert("hub".into(), hub);
            let accounts = self.host.merge_accounts(&[]);
            if !accounts.is_empty() {
                fields.insert("accounts".into(), json!(accounts));
            }
            fields.insert("project_enrollment".into(), self.managed.observations());
            fields
        }

        fn start_sync(self: &Arc<Self>) {
            if !self.managed.enabled || self.managed.running.load(Ordering::SeqCst) {
                return;
            }
            {
                let mut last = self.managed.last_sync.lock().unwrap_or_else(|p| p.into_inner());
                if last.is_some_and(|t| t.elapsed() < SYNC_EVERY) {
                    return;
                }
                *last = Some(Instant::now());
            }
            self.managed.running.store(true, Ordering::SeqCst);
            let live = self.clone();
            let spawned = std::thread::Builder::new()
                .name("project-enrollment".into())
                .spawn(move || {
                    live.sync();
                    live.managed.running.store(false, Ordering::SeqCst);
                });
            if spawned.is_err() {
                self.managed.running.store(false, Ordering::SeqCst);
            }
        }

        /// Reads the owner's manifest, provisions what is approved and reports each project's status. Operational
        /// status never carries CLI output or URLs; work already enrolled stays available when anything fails.
        fn sync(&self) {
            let Ok(reply) = self.client.projects() else {
                return;
            };
            let Some(listed) = reply
                .get("projects")
                .and_then(Value::as_array)
                .filter(|l| l.len() <= 100)
            else {
                return;
            };
            let mut approved: BTreeMap<String, Value> = BTreeMap::new();
            for entry in listed {
                if self.managed.local(entry).is_err() {
                    return;
                }
                if let Some(id) = entry.get("id").and_then(Value::as_str) {
                    approved.insert(id.to_string(), entry.clone());
                }
            }
            // Revocation removes dispatch eligibility; retained owned sources are never deleted automatically.
            self.managed
                .entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|k, _| approved.contains_key(k));
            self.managed
                .status
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|k, _| approved.contains_key(k));
            for (key, entry) in &approved {
                self.managed.set_status(key, "connecting", "cloning_repository");
                match self.managed.clone_one(&self.host, entry) {
                    Ok(()) => {
                        self.managed
                            .entries
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(key.clone(), entry.clone());
                        self.managed.set_status(key, "ready", "");
                    }
                    Err(reason) => {
                        self.managed
                            .entries
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(key);
                        let known = matches!(
                            reason.as_str(),
                            "repository_access_required" | "repository_remote_mismatch" | "managed_source_conflict"
                        );
                        self.managed.set_status(
                            key,
                            "error",
                            if known { &reason } else { "repository_connection_failed" },
                        );
                    }
                }
            }
            self.host.set_projects(self.managed.publish(&self.statics));
            self.managed.save();
            let _ = self.client.register(&self.advertise());
        }
    }
}

/// How long an evidence upload keeps trying while the controller is out of reach (a restart, a flip, a handback):
/// the job's lease is renewed meanwhile, so the finished work is not redone for a short gap.
const EVIDENCE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

/// Calls `f` again with growing pauses (0.5 s up to 5 s) while it fails with a transient error (no connection, a
/// timeout, a 5xx), for at most `patience`; a refusal (4xx) is answered at once.
fn retry_transient<T>(
    patience: std::time::Duration,
    mut f: impl FnMut() -> Result<T, kordlet_worker::v1_client::ControllerError>,
) -> Result<T, kordlet_worker::v1_client::ControllerError> {
    retry_transient_with(patience, &mut f, &mut |d| std::thread::sleep(d))
}

fn retry_transient_with<T>(
    patience: std::time::Duration,
    f: &mut dyn FnMut() -> Result<T, kordlet_worker::v1_client::ControllerError>,
    sleep: &mut dyn FnMut(std::time::Duration),
) -> Result<T, kordlet_worker::v1_client::ControllerError> {
    let mut waited = std::time::Duration::ZERO;
    let mut pause = std::time::Duration::from_millis(500);
    loop {
        match f() {
            Err(e) if e.transient && waited + pause <= patience => {
                sleep(pause);
                waited += pause;
                pause = (pause * 2).min(std::time::Duration::from_secs(5));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod evidence_retry_tests {
    use super::*;
    use kordlet_worker::v1_client::ControllerError;

    // A worker registers with a version the controller keeps (v1's hex shape): the launcher's when it has that
    // shape, else its binary's digest; only without either the crate version.
    #[test]
    fn a_worker_registers_with_a_version_the_controller_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("kordlet");
        std::fs::write(&binary, b"binary").unwrap();
        assert_eq!(registered_version(Some("0123abcd"), Some(&binary)), "0123abcd");
        let digest = kordlet_types::hash::sha256_hex(b"binary");
        assert_eq!(registered_version(Some("2026.11.15"), Some(&binary)), digest);
        assert_eq!(registered_version(None, Some(&binary)), digest);
        assert_eq!(
            registered_version(None, Some(&dir.path().join("gone"))),
            env!("CARGO_PKG_VERSION")
        );
    }

    #[test]
    fn a_transient_failure_is_retried_within_its_patience_and_a_refusal_is_not() {
        let mut slept = Vec::new();
        let mut calls = 0;
        let ok = retry_transient_with(
            EVIDENCE_PATIENCE,
            &mut || {
                calls += 1;
                if calls < 4 {
                    Err(ControllerError::transport())
                } else {
                    Ok(calls)
                }
            },
            &mut |d| slept.push(d),
        );
        assert_eq!(ok.unwrap(), 4);
        assert_eq!(slept.len(), 3);
        let mut calls = 0;
        let refused: Result<(), _> = retry_transient_with(
            EVIDENCE_PATIENCE,
            &mut || {
                calls += 1;
                Err(ControllerError::rejected(409, "conflict"))
            },
            &mut |_| {},
        );
        assert!(refused.is_err());
        assert_eq!(calls, 1, "a refusal is not retried");
        let mut total = std::time::Duration::ZERO;
        let gone: Result<(), _> =
            retry_transient_with(EVIDENCE_PATIENCE, &mut || Err(ControllerError::transport()), &mut |d| {
                total += d
            });
        assert!(gone.is_err());
        assert!(total <= EVIDENCE_PATIENCE, "it gives up within its patience: {total:?}");
    }
}
