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
use kordlet_targets::worktree::retention::{GcPolicy, GcReport};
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

/// How often a supervised worker looks for a version an operator staged.
const DRAIN_LOOK: Duration = Duration::from_secs(15);

/// Whether the launcher's slots hold a version to start after `running`: `pending` names another version that never
/// failed (the launcher drops one that did and would start `running` again), and `running` has committed (a version
/// that stops on trial is marked failed and reverted).
fn upgrade_waiting(slots: &crate::launcher::slots::Slots, running: &str) -> bool {
    slots.committed.as_deref() == Some(running)
        && slots
            .pending
            .as_deref()
            .is_some_and(|p| p != running && !slots.failed.iter().any(|f| f == p))
}

/// One look of the drain: answers whether to stop now. Only after two looks in a row found an upgrade waiting and no
/// job held, so a job claimed just before the drain began has started (and counts as busy) by the second.
fn drain_look(waiting: bool, busy: usize, idle_looks: &mut u32) -> bool {
    if !waiting || busy > 0 {
        *idle_looks = 0;
        return false;
    }
    *idle_looks += 1;
    *idle_looks >= 2
}

/// The install directory of the launcher that started this worker, and the version it started, when there is one:
/// the commit file it names is `<install>/run/<role>.commit`.
fn launcher_slot() -> Option<(PathBuf, String)> {
    use crate::launcher::slots::{COMMIT_ENV, VERSION_ENV};
    let commit = std::env::var_os(COMMIT_ENV)?;
    let running = std::env::var(VERSION_ENV).ok()?;
    let install = Path::new(&commit).parent()?.parent()?.to_path_buf();
    Some((install, running))
}

/// Drains a worker for a version an operator staged as `pending` in the launcher's `current.json`: while one waits,
/// `draining` is set and the worker takes no new work; once two looks in a row found no job held, `stop` is set, the
/// worker exits and the launcher starts the pending version. A running job is never cut short: a worker restarted by
/// hand mid-job leaves its sessions running unowned and their leases to expire (the FD-LIMIT-01 deploy, 2026-12-05).
/// A staged version that is withdrawn ends the drain.
fn start_drain_watch(
    install: PathBuf,
    running: String,
    every: Duration,
    draining: Arc<AtomicBool>,
    busy: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kordlet-drain".into())
        .spawn(move || {
            let mut idle_looks = 0;
            while !stop.load(Ordering::SeqCst) {
                let slots = crate::launcher::slots::Slots::load(&install);
                let waiting = slots.as_ref().is_ok_and(|s| upgrade_waiting(s, &running));
                if waiting != draining.swap(waiting, Ordering::SeqCst) {
                    let pending = slots.ok().and_then(|s| s.pending).unwrap_or_default();
                    if waiting {
                        tracing::info!(pending = %pending, "a new version is staged: taking no new work until the jobs held end");
                    } else {
                        tracing::info!("the staged version was withdrawn: taking work again");
                    }
                }
                if drain_look(waiting, busy.load(Ordering::SeqCst), &mut idle_looks) {
                    eprintln!("kordlet worker: a new version is staged and no job is held; stopping so the launcher starts it");
                    stop.store(true, Ordering::SeqCst);
                    return;
                }
                let mut waited = Duration::ZERO;
                while waited < every && !stop.load(Ordering::SeqCst) {
                    let tick = (every - waited).min(Duration::from_millis(500));
                    std::thread::sleep(tick);
                    waited += tick;
                }
            }
        })
        .ok()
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

/// The agents whose spec carries computer-use data, among the enrolled harnesses: the ones the worker checks and
/// reports. An agent without data (omp) is left out and reads as none at the controller. No agent is named here: the
/// registry's specs decide (COMPUTER-USE-01).
fn computer_use_harnesses<'a>(
    registry: &kordlet_exec::registry::Registry,
    enrolled: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    enrolled
        .filter(|h| registry.by_harness(h).is_some_and(|spec| !spec.computer_use.is_empty()))
        .cloned()
        .collect()
}

/// The enrollment of one harness as the executor configuration the probes and the fingerprint read (its binary,
/// arguments and driver settings), whatever the harness: an enrollment the host cannot build (a harness name its driver
/// table does not know) is read from its own keys, so a new agent needs only its spec.
fn computer_use_config(
    spec: &kordlet_exec::registry::ProviderSpec,
    harness: &str,
    settings: &Value,
) -> kordlet_exec::registry::ExecutorConfig {
    agent::executor_config(harness, settings).unwrap_or_else(|_| {
        let mut cfg = kordlet_exec::registry::ExecutorConfig::new(&spec.id);
        cfg.binary = settings
            .get("binary")
            .and_then(Value::as_str)
            .filter(|b| !b.is_empty())
            .map(str::to_string);
        cfg.args = settings
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        cfg.driver_settings = settings.as_object().cloned().unwrap_or_default();
        if let Some(provider) = settings.get("provider").and_then(Value::as_str) {
            cfg.driver_settings.insert("provider".into(), provider.into());
        }
        cfg
    })
}

/// How long the worker waits at start for the first token-free computer-use check before it registers.
const COMPUTER_USE_START_WAIT: Duration = Duration::from_secs(8);

fn unix_now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The computer-use attester of this node (COMPUTER-USE-01): per enrolled agent whose spec has computer-use data, does
/// computer use really work here. Nothing is assumed:
/// - the token-free part ([`kordlet_exec::probe::token_free_run`]) reads the host (a GUI session, and on macOS the Screen
///   Recording and Accessibility grants of this process, asked without any system prompt), the agent's own report
///   (`features list`, `--help`, the plugin listing, the Paseo daemon's provider list) and the Chrome extension's files,
///   afresh at every run. It runs as this process, which is the one that starts every session;
/// - the live part ([`WorkerHost::computer_use_live`]) is a short session through the same driver factory, launch
///   context and sandbox layer card sessions use, that takes one screenshot and passes only with a real capture. It runs
///   only when the owner asked ([`run_loop::OwnerRequestOnly`]) and only while it holds the screen's lease
///   (SCREEN-GUARD-01); its passes are kept in the worker's state directory, keyed by the agent's CLI and settings.
fn install_computer_use(
    cfg: &WorkerConfig,
    host: Arc<WorkerHost>,
    runtime: tokio::runtime::Handle,
    state: &Path,
) -> Arc<run_loop::ComputerUseAttester> {
    use kordlet_exec::probe::resolve_binary;
    let registry = Arc::new(kordlet_exec::registry::Registry::builtin());
    let harnesses = computer_use_harnesses(&registry, cfg.harnesses.keys());
    let settings_of = {
        let enrolled = cfg.harnesses.clone();
        Arc::new(move |h: &str| enrolled.get(h).cloned())
    };
    let check: run_loop::ComputerUseCheckFn = {
        let (registry, settings_of, host, runtime) =
            (registry.clone(), settings_of.clone(), host.clone(), runtime.clone());
        Box::new(move |harness, now| {
            let spec = registry.by_harness(harness)?;
            let settings = settings_of(harness)?;
            let mut config = computer_use_config(spec, harness, &settings);
            let result = host.with_computer_use_probes(runtime.clone(), harness, |ctx, launch_key| {
                config
                    .driver_settings
                    .insert("computer_use_launch".into(), launch_key.into());
                kordlet_exec::probe::token_free_run(spec, &config, ctx, now)
            });
            Some(result.unwrap_or_else(|reason| {
                kordlet_exec::probe::TokenFreeRun {
                    at: now,
                    fingerprint: String::new(),
                    levels: spec
                        .computer_use
                        .levels()
                        .into_iter()
                        .map(|(level, _)| (level, Err(reason.clone())))
                        .collect(),
                }
            }))
        })
    };
    let live: run_loop::ComputerUseLiveFn = {
        let (registry, host, runtime) = (registry.clone(), host.clone(), runtime.clone());
        Box::new(move |harness, level| {
            let spec = registry
                .by_harness(harness)
                .ok_or_else(|| format!("The {harness} agent is not known"))?;
            host.computer_use_live(runtime.clone(), harness, spec, level)
        })
    };
    let prints: run_loop::ComputerUsePrintFn = {
        let (registry, settings_of) = (registry, settings_of);
        Box::new(move |harness| {
            let spec = registry.by_harness(harness)?;
            let settings = settings_of(harness)?;
            let mut config = computer_use_config(spec, harness, &settings);
            host.with_computer_use_probes(runtime.clone(), harness, |ctx, launch_key| {
                config
                    .driver_settings
                    .insert("computer_use_launch".into(), launch_key.into());
                let binary = spec
                    .cli
                    .as_ref()
                    .and_then(|cli| resolve_binary(cli, config.binary.as_deref(), ctx.env).ok());
                kordlet_exec::probe::fingerprint(spec, &config, binary.as_deref(), ctx)
            })
            .ok()
        })
    };
    run_loop::ComputerUseAttester::new(
        harnesses,
        check,
        Some(live),
        Some(prints),
        Box::new(run_loop::OwnerRequestOnly),
        Some(state.join(run_loop::COMPUTER_USE_FILE)),
    )
}

/// The route attester of this node (P5-01): one route per enrolled harness ([`run_loop::RouteAttester::routes_of`]).
/// It probes only while the controller asks (`QuotaDispatch`, in its claim replies), and each probe reads afresh:
/// - the driver's own check (`Executor::attest` through [`run_loop::driver_attest`]): it resolves the CLI as a
///   session would and asks it for its version, spending no tokens; its failure code is the micro-request's, and the
///   version it read is the route's CLI version, which the attester reads again every
///   [`run_loop::VERSION_CHECK_S`] so a changed CLI is attested again (a login that expired is found by the first job
///   that fails with an `auth` code, which has the route attested again);
/// - the tools of the project profiles ([`run_loop::RouteAttester::tools_of`]), present when they resolve on `PATH`; a
///   missing one refuses the route only for the projects that need it ([`run_loop::RouteAttester::project_tools_of`]);
/// - for a native enrollment, Kordlet's sandbox canary (`kordlet_proc::sandbox::canary`: can write the worktree and
///   run a toolchain, cannot read a planted secret; a local child only, no connection), run again at every
///   attestation, so a canary that failed once is not held against the node for good; the layer is Kordlet's OS
///   profile where the canary applied it, none otherwise;
/// - for an imported (v1) enrollment, whose sessions run under the provider tool's own sandbox, no Kordlet canary at
///   all: the route is attested on the provider tool's layer, where the canary does not apply;
/// - egress enforced, from the replay attester's egress canary when this worker runs replays;
/// - a key file named by the enrollment (`key_file`), refused when group or others can read it.
///
/// An `api-loop` route's check is a real micro-request to its model provider (one bounded turn offering `finish`
/// only), so the route is offered only while its provider is configured and answers; it has no CLI version, so it is
/// not probed again for one. A brokered `api-loop` route (`custody_provider`) has no key before a step is claimed:
/// its check asks the controller whether its credential broker could carry the route's turns now (custody isolated,
/// the provider's production terms, the model allowed, the custody process answering) over `broker`.
#[allow(clippy::too_many_arguments)]
fn install_routes(
    cfg: &WorkerConfig,
    imported: bool,
    worktrees: &Path,
    replay: Option<Arc<run_loop::ReplayAttester>>,
    grant: &LiveGrant,
    helper: &Path,
    broker: Option<kordlet_worker::execute::agent::BrokerLink>,
    bypass: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Arc<run_loop::RouteAttester> {
    use kordlet_exec::attest::{Canary, RouteProbe, SandboxLayer};
    let harnesses = cfg.harnesses.clone();
    let worktrees = worktrees.to_path_buf();
    let tools = run_loop::RouteAttester::tools_of(cfg);
    // DENY-SCOPE-02: what the owner should know of this configuration (a state directory below a credential
    // directory) travels with every route's attestation; it never refuses a route.
    let notes = cfg.warnings();
    // Whether each profile tool is on the `PATH` now: a lookup, nothing run.
    let look_up = {
        let tools = tools.clone();
        Arc::new(move || -> std::collections::BTreeMap<String, bool> {
            let path = std::env::var_os("PATH");
            tools
                .iter()
                .map(|t| {
                    let found = kordlet_targets::worktree::deps::which(t, path.as_deref()).is_some();
                    (t.clone(), found)
                })
                .collect()
        })
    };
    let drivers = Arc::new(SystemDrivers {
        helper: helper.to_path_buf(),
        broker,
    });
    let check = {
        let (harnesses, grant) = (harnesses.clone(), grant.clone());
        move |route: &kordlet_exec::attest::Route| {
            let settings = harnesses.get(&route.provider).cloned().unwrap_or(Value::Null);
            run_loop::driver_attest(&*drivers, &route.provider, &settings, &grant)
        }
    };
    let check = Arc::new(check);
    let versions: run_loop::RouteVersionFn = {
        let check = check.clone();
        Box::new(move |routes| {
            routes
                .iter()
                .map(|r| {
                    // An API-loop route's check is a model turn, and it has no CLI version to change.
                    if r.provider == kordlet_worker::execute::agent::API_LOOP {
                        return None;
                    }
                    check(r).ok().and_then(|a| a.cli_version)
                })
                .collect()
        })
    };
    let present_now = look_up.clone();
    run_loop::RouteAttester::with_tool_lookup(
        run_loop::RouteAttester::routes_of(cfg),
        Box::new(move |routes| {
            // RUN-MODE-01: a machine in bypass mode runs its sessions under no layer, and says so; no canary applies.
            let bypass_now = bypass();
            let (canary, layer) = if bypass_now {
                (Canary::default(), SandboxLayer::None)
            } else if imported {
                (Canary::default(), SandboxLayer::ProviderTool)
            } else {
                let profile = SandboxProfile::workspace_write(&worktrees, Vec::new());
                let _ = std::fs::create_dir_all(&worktrees);
                let report = kordlet_proc::sandbox::canary::run(&profile, &worktrees);
                let canary = Canary {
                    can_write_worktree: report.can_write_worktree,
                    can_run_toolchain: report.can_run_toolchain,
                    can_reach_registry: report.network != kordlet_proc::sandbox::canary::NetCheck::Blocked,
                    can_read_secret_store: report.secret_readable,
                };
                let layer = if report.passed(true) {
                    SandboxLayer::KordletOs
                } else {
                    SandboxLayer::None
                };
                (canary, layer)
            };
            let egress = replay.as_ref().is_some_and(|r| r.egress_enforced());
            // Whether a confined session gets a network namespace of its own here (Linux), so the gap of a node that
            // cannot make one shows in its attestation; an imported route runs under its tool's own sandbox instead.
            let net_isolation = if imported {
                None
            } else {
                kordlet_proc::sandbox::linux::net_isolation()
            };
            let present = look_up();
            routes
                .iter()
                .map(|route| {
                    let settings = harnesses.get(&route.provider).cloned().unwrap_or(Value::Null);
                    let key_file_mode = settings
                        .get("key_file")
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                        .and_then(|p| key_mode(Path::new(p)).map(|m| (p.to_string(), m)));
                    let attested = check(route);
                    RouteProbe {
                        micro_request: attested.as_ref().map(|_| ()).map_err(Clone::clone),
                        tools: present.clone(),
                        canary,
                        layer,
                        egress_enforced: egress,
                        net_isolation: net_isolation.clone(),
                        key_file_mode,
                        cli_version: attested.ok().and_then(|a| a.cli_version),
                        bypass: bypass_now,
                        notes: notes.clone(),
                    }
                })
                .collect()
        }),
        Some(versions),
        run_loop::RouteAttester::project_tools_of(cfg),
        Some(Box::new(move || present_now())),
    )
    .with_credential_stamps(Box::new(|routes| {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        routes
            .iter()
            .map(|r| credential_stamp(&r.provider, &|name| std::env::var(name).ok(), home.as_deref()))
            .collect()
    }))
}

/// A stamp of the login file of a route's CLI, which the route attester compares to tell a changed login
/// ([`run_loop::RouteCredentialFn`]): the file's modification time and size, never its contents. Claude's
/// `.credentials.json` in `$CLAUDE_CONFIG_DIR` (else `~/.claude`), Codex's `auth.json` in `$CODEX_HOME` (else
/// `~/.codex`), the directories the drivers' CLIs read. `None` for any other provider, a relative directory, and a
/// file that is not there (Claude on macOS keeps its login in the keychain).
fn credential_stamp(provider: &str, env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<String> {
    let dir = |var: &str, default: &str| {
        env(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(default)))
            .filter(|d| d.is_absolute())
    };
    let file = match provider {
        "claude" => dir("CLAUDE_CONFIG_DIR", ".claude")?.join(".credentials.json"),
        "codex" => dir("CODEX_HOME", ".codex")?.join("auth.json"),
        _ => return None,
    };
    let meta = std::fs::metadata(&file).ok().filter(std::fs::Metadata::is_file)?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", modified.as_nanos(), meta.len()))
}

/// How often an idle worker reads its accounts again (v1 `_telemetry`).
const ACCOUNT_TELEMETRY_EVERY: Duration = Duration::from_secs(120);

/// Whether the worker reads its accounts at all (v1: `usage.enabled`, on unless set to `false`).
fn account_telemetry_enabled(cfg: &WorkerConfig) -> bool {
    cfg.usage.get("enabled") != Some(&Value::Bool(false))
}

/// One idle reading of the worker's accounts, merged into what its heartbeats carry (v1 `collect`): Codex through a
/// short-lived, read-only app server with the configured binary, run in `cwd`, a configured `usage_command` through
/// the bounded runner, and a fixed reason for anything else.
fn read_accounts(harnesses: &std::collections::BTreeMap<String, Value>, cwd: &Path) -> Vec<Value> {
    use kordlet_exec::usage;
    let codex = |binary: &str| usage::read_codex_app_server(binary, cwd, usage::TIMEOUT);
    let commands = usage::ProcRunner { cwd: cwd.to_path_buf() };
    usage::collect(harnesses, &codex, &commands, kordlet_proc::clock::wall_us())
}

/// v1's telemetry thread: once at start and then every [`ACCOUNT_TELEMETRY_EVERY`], the accounts of the enrolled
/// harnesses are read and merged into what the heartbeats carry, on a thread of its own so no job waits for it. Each
/// read is bounded ([`kordlet_exec::usage::TIMEOUT`] per reader); the thread ends with the worker.
fn start_account_telemetry(cfg: &WorkerConfig, host: Arc<WorkerHost>, cwd: PathBuf, stop: Arc<AtomicBool>) {
    if !account_telemetry_enabled(cfg) {
        return;
    }
    let harnesses = cfg.harnesses.clone();
    let spawned = std::thread::Builder::new()
        .name("account-telemetry".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let observations = read_accounts(&harnesses, &cwd);
                host.merge_accounts(&observations);
                let next = kordlet_proc::continuous_us() + ACCOUNT_TELEMETRY_EVERY.as_micros() as u64;
                while !stop.load(Ordering::SeqCst) && kordlet_proc::continuous_us() < next {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
    if spawned.is_err() {
        tracing::warn!("account observations unavailable: the telemetry thread could not start");
    }
}

/// The mode bits of a file, where the system has them.
fn key_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).ok().map(|m| m.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Whether the owner turned managed projects on for this worker (`managed_projects = true` or `enabled = true`).
fn managed_projects_enabled(cfg: &WorkerConfig) -> bool {
    let options = &cfg.managed_projects;
    *options == serde_json::Value::Bool(true) || options.get("enabled") == Some(&serde_json::Value::Bool(true))
}

/// Where the worker clones its managed projects: `managed-sources/<worker id>` beside the worktree directory.
fn managed_sources_root(cfg: &WorkerConfig, state: &Path, worktrees: &Path) -> PathBuf {
    worktrees
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.to_path_buf())
        .join("managed-sources")
        .join(&cfg.id)
}

/// Installs the `replay` stage's hook (`replay::Composition`) and answers the worker's replay attester: the
/// known-answer canary, the egress canary under a loopback-only profile of the replay work root, and the dedicated user
/// as the configuration proves it for this process.
fn install_replay(
    cfg: &WorkerConfig,
    settings: &kordlet_worker::config::ReplaySettings,
    state: &Path,
    worktrees: &Path,
    grant: &LiveGrant,
    http: Arc<HttpLink>,
) -> Result<Arc<run_loop::ReplayAttester>, String> {
    use kordlet_worker::replay_session::{self, ReplayJobs};
    use kordlet_worker::verifier_lane::{SandboxedRunner, trusted_profile};
    let helper = std::env::current_exe().map_err(|e| format!("cannot find the kordlet binary: {e}"))?;
    let roots: std::collections::BTreeMap<String, PathBuf> = cfg
        .projects
        .iter()
        .filter_map(|(name, p)| Some((name.clone(), PathBuf::from(p.get("root")?.as_str()?))))
        .collect();
    // A managed project has no configured root: its replays are built from the worker's clone of it.
    let managed_root = managed_projects_enabled(cfg).then(|| managed_sources_root(cfg, state, worktrees));
    let mut must_deny = vec![cfg.token_file.clone(), state.to_path_buf(), worktrees.to_path_buf()];
    must_deny.extend(roots.values().cloned());
    must_deny.extend(managed_root.iter().cloned());
    // Asked again for every beat: an SSH agent that appears in the environment later is noticed.
    let (account, id) = (settings.clone(), cfg.id.clone());
    let dedicated = move || {
        account.dedicated_user(
            &id,
            kordlet_proc::peer::current_uid(),
            std::env::var_os("SSH_AUTH_SOCK").is_some(),
        )
    };
    // The egress canary runs under the profile replay sessions really use, in a workspace of its own.
    let canary_ws = settings.work_root.join("egress-canary");
    let canary_tmp = settings.work_root.join("egress-canary-tmp");
    let mut canary_profile = SandboxProfile::replay(&canary_ws).with_temp(&canary_tmp);
    for d in &must_deny {
        canary_profile = canary_profile.deny(d.clone());
    }
    let egress_grant = grant.clone();
    let attester = run_loop::ReplayAttester::new(
        Box::new(dedicated),
        Box::new(kordlet_worker::canary::run),
        Box::new(move || {
            let _ = std::fs::create_dir_all(&canary_ws);
            let _ = std::fs::create_dir_all(&canary_tmp);
            kordlet_worker::egress::replay_canary(&canary_profile, &egress_grant)
        }),
    );
    let mut lane_deny = must_deny.clone();
    lane_deny.push(settings.work_root.clone());
    let session_helper = helper.clone();
    let composition = replay::Composition {
        worker_id: cfg.id.clone(),
        settings: settings.clone(),
        state_dir: state.to_path_buf(),
        roots,
        managed_root,
        must_deny,
        session: Arc::new(move |spec, relay, cancel| replay_session::run(spec, relay, session_helper.clone(), cancel)),
        // Replays on this worker's own login: only with the owner's local opt-in to model calls (the controller also
        // needs the worker in its allowlist).
        login_session: cfg
            .model_calls()
            .then(|| Arc::new(kordlet_worker::execute::model_call::run_replay_session) as Arc<replay::LoginSessionFn>),
        login_patch: {
            let helper = helper.clone();
            Arc::new(move |spec, git, cancel| {
                replay_session::confined(&spec.profile, &spec.workspace, &spec.must_deny)
                    .map_err(|e| format!("the patch's profile is not confined: {e}"))?;
                let runner = Arc::new(SandboxedRunner {
                    helper: helper.clone(),
                    profile: spec.profile.clone(),
                });
                replay_session::take_patch(spec, git, runner, cancel)
            })
        },
        lane_runner: Arc::new(SandboxedRunner {
            helper,
            profile: trusted_profile(&settings.lane_dir, &lane_deny),
        }),
        attester: attester.clone(),
        one_at_a_time: std::sync::Mutex::new(()),
    };
    let installed = replay_session::install(ReplayJobs {
        transport: http,
        worker_id: cfg.id.clone(),
        runner: Arc::new(composition),
    });
    if !installed {
        return Err("the replay stage's hook is installed already".into());
    }
    Ok(attester)
}

/// The executor of a job's trusted commands under Kordlet's OS profile (`agent::JobCommands`): v1's executor with
/// the same environment, each command started through this binary's `sandbox-exec` helper under the job's profile,
/// and refused, never run unconfined, where the profile cannot be applied.
fn confined_commands(helper: &Path) -> agent::ConfinedExec {
    let helper = helper.to_path_buf();
    Arc::new(move |profile: SandboxProfile| {
        let runner = Arc::new(kordlet_worker::verifier_lane::SandboxedRunner {
            helper: helper.clone(),
            profile,
        });
        let exec: Arc<dyn kordlet_targets::worktree::deps::CommandExec> =
            Arc::new(ProcExec::new(runner, kordlet_proc::EnvSpec::InheritStripped));
        exec
    })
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
    // A launchd job starts with a soft limit of 256 open files, which a card's test suite runs out of; every job this
    // worker starts inherits the limit raised here.
    #[cfg(unix)]
    if let Err(e) = kordlet_proc::posix::raise_open_files(kordlet_proc::posix::OPEN_FILES_WANTED) {
        tracing::warn!(error = %e, "the open-file limit could not be raised; jobs keep the inherited one");
    }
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
            let http = Arc::new(http);
            let client = LinkClient::new(&cfg.id, http.clone(), spool);
            Some((
                if settings.stream {
                    client
                } else {
                    client.long_poll_only()
                },
                settings.slots,
                http,
            ))
        }
        None => None,
    };
    let worktrees = worktree_dir(&cfg, &state);
    let helper = std::env::current_exe().map_err(|e| format!("cannot find the kordlet binary: {e}"))?;
    // A brokered `api-loop` session's turns go up link v2 to the controller's credential broker (P5-04).
    let broker = link_client
        .as_ref()
        .map(|(_, _, http)| kordlet_worker::execute::agent::BrokerLink {
            transport: http.clone(),
            worker_id: cfg.id.clone(),
        });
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
        drivers: Arc::new(SystemDrivers {
            helper: helper.clone(),
            broker: broker.clone(),
        }),
        artifacts: Arc::new(ControllerArtifacts(client.clone())),
        exec: Arc::new(ProcExec::default()),
        clock: Arc::new(kordlet_proc::clock::SystemClock),
        health: Arc::new(NetHealth::new(grant.clone(), runtime.handle().clone())),
    });
    host.imported = imported;
    host.confined_exec = confined_commands(&helper);
    host.evidence_answers = cfg.evidence_answers();
    host.model_calls = cfg.model_calls();
    // No call runs yet: what a stopped worker left of its model calls' private directories goes.
    let swept = kordlet_worker::execute::model_call::sweep(&host.worktrees);
    if swept > 0 {
        tracing::info!(target: "kordlet::model_calls", swept, "removed leftover model-call directories");
    }
    host.secrets = secrets.clone();
    // A confined session's private CLI home gets a copy of this worker's own CLI logins; its token file stays denied.
    host.cli_logins = kordlet_worker::execute::modes::CliLogins::from_env();
    host.private_files = vec![cfg.token_file.clone(), managed_sources_root(&cfg, &state, &worktrees)];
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
    // The new workspace learns the enrolled roots (a job worktree recorded without its repository is checked against them).
    host.set_projects(host.projects());
    // No job runs yet: what a stopped worker left of its nested-repository checks goes.
    let swept = host.workspace.sweep_nested_checks();
    if swept > 0 {
        tracing::info!(target: "kordlet::worktree", swept, "removed leftover nested-repository check directories");
    }
    // RUN-MODE-01: the machine's configured run mode; the owner's override arrives with each claim.
    host.run_mode.set_default(if cfg.run_mode() == "bypass" {
        kordlet_worker::execute::modes::RunMode::Bypass
    } else {
        kordlet_worker::execute::modes::RunMode::System
    });
    // SCREEN-GUARD-01: the main display's screen guard, reading the console's lock state and the owner's hardware-input
    // idle time. A session tree an earlier run of this worker left on the screen (a crash, a restart) is stopped first,
    // so the lease is free again; the job host asks the guard for the screen, and the beats report it.
    // Conformance workers use the test-clock build with fake CLIs and temporary state. They must never recover a
    // real machine's screen lease or observe its console; presence/lease tests inject their own isolated guards.
    #[cfg(feature = "test-clock")]
    let screen = Arc::new(kordlet_worker::governor::ScreenGuard::unavailable());
    #[cfg(not(feature = "test-clock"))]
    let screen = Arc::new(kordlet_worker::governor::ScreenGuard::live());
    screen.recover();
    host.screen = screen.clone();
    // COMPUTER-USE-REQUEST-01: a step's computer-use request is settled with the controller over link v2 (with the
    // worker's own link credential) before its session takes the screen; without link v2 nothing answers, and a request
    // that lists apps waits.
    if let Some((_, _, http)) = &link_client {
        host.computer_use_settle = Arc::new(kordlet_worker::link::ComputerUseLink {
            transport: http.clone(),
            worker_id: cfg.id.clone(),
        });
        // AGENT-KORDLET-01: a card agent step's Kordlet tools: its participant registered with this worker's own
        // credential, its relay forwarding over the same link, its messages taken for its session.
        host.agent_kordlet = Arc::new(kordlet_worker::execute::agent_kordlet::AgentKordletHttp { http: http.clone() });
    }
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
        // v1 releases its own stale hub locks at startup, not only before each lock request (`W:2395-2396`).
        for resource in host.release_stale_hub_locks() {
            tracing::info!(resource = %resource, "released a stale hub lock at startup");
        }
    }
    // A session's kit comes from the controller's link route (#17); a worker without link v2 runs builtin-kit jobs
    // only. The body is capped before it is parsed: the kit's files hex-encoded, with room for the JSON around them.
    if let Some((_, _, http)) = &link_client {
        let http = http.clone();
        host.kit_get = Arc::new(move |path| {
            http.get_bytes(
                path,
                kordlet_worker::kit_surface::MAX_KIT_ANSWER_BYTES,
                Duration::from_secs(60),
            )
        });
    }
    let stop = host.stop.clone();
    let host = Arc::new(host);
    let replay_attester = match (&cfg.replay, &link_client) {
        (Some(settings), Some((_, _, http))) => Some(install_replay(
            &cfg,
            settings,
            &state,
            &worktrees,
            &grant,
            http.clone(),
        )?),
        _ => None,
    };
    // P5-01: what the node attests of its routes in every link beat (enforced by the controller with QuotaDispatch).
    let route_attester = link_client.as_ref().map(|_| {
        install_routes(
            &cfg,
            imported,
            &worktrees,
            replay_attester.clone(),
            &grant,
            &helper,
            broker.clone(),
            {
                let host = host.clone();
                Arc::new(move || host.run_mode.effective() == kordlet_worker::execute::modes::RunMode::Bypass)
            },
        )
    });
    agent::install(host.clone());
    // COMPUTER-USE-01: the token-free part runs now, so the first registration already says what it found (bounded: a
    // check that takes longer is reported as "Not checked yet" and the beats carry its result).
    let computer_use = install_computer_use(&cfg, host.clone(), runtime.handle().clone(), &state);
    computer_use.refresh_if_due(unix_now_s());
    computer_use.wait_idle(COMPUTER_USE_START_WAIT);
    // COMPUTER-USE-REQUEST-01: every beat and legacy heartbeat says which agents settle apps and sites ahead of time.
    computer_use.set_settle(host.settle_advert.clone());
    install_archive(&cfg, &grant, runtime.handle(), &client, host.clone());
    // The reader runs in an empty directory of its own, never beside the worker's state and credentials.
    let reader_dir = state.join("account-reader");
    if std::fs::create_dir_all(&reader_dir).is_ok() {
        start_account_telemetry(&cfg, host.clone(), reader_dir, stop.clone());
    } else {
        tracing::warn!("account observations unavailable: the reader's directory could not be made");
    }
    let live = live::Live::new(&cfg, host.clone(), client.clone(), &state, &worktrees);
    live.set_computer_use(computer_use.clone());
    // The hub is tried before the first registration, so the worker advertises what it can really do.
    live.hub_heartbeat("active", false);
    let register_body = live.startup_body();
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
    // A version an operator staged for the launcher: no new work, and a stop once no job is held.
    let draining = Arc::new(AtomicBool::new(false));
    if let Some((install, running)) = launcher_slot() {
        start_drain_watch(
            install,
            running,
            DRAIN_LOOK,
            draining.clone(),
            busy.clone(),
            stop.clone(),
        );
    }
    start_cleanup(&cfg, host.clone(), client.clone(), live.clone(), stop.clone());
    let gc_host = host.clone();
    let last_gc: Arc<std::sync::Mutex<Option<std::time::Instant>>> = Arc::new(std::sync::Mutex::new(None));
    // `Slots`' governor; it also carries what the logged retention pass found to every link beat.
    let machine = Arc::new(
        kordlet_worker::governor::Machine::live(state.to_path_buf()).with_thresholds(cfg.governor_thresholds()),
    );
    let gc_machine = machine.clone();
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
            // Draining for a staged version: no offer is taken and nothing is claimed, as under the disk floor.
            if draining.load(Ordering::SeqCst) {
                return false;
            }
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
                let report = gc_host.workspace.gc(&policy, now);
                log_gc(&report);
                gc_machine.note_worktrees(worktree_telemetry(&report));
            }
            // Under the floor this runs the same pass before every claim; the ten-minute pass above is the one logged.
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
        computer_use: Some(computer_use.clone()),
        register_body,
        secrets,
        once,
        lock_wait: STARTUP_LOCK_WAIT,
        // Link v2 is chosen by the worker configuration (`link`); against a controller without `LinkV2` the worker
        // keeps the v1 protocol, unchanged. One runner per slot.
        link: link_client.map(|(client, slots, _)| LinkDeps {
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
            replay: replay_attester,
            routes: route_attester,
            computer_use: Some(computer_use.clone()),
            registered_capacity: live.registered_capacity(),
            // `Slots`: the governor reads this machine's memory pressure, load and the state directory's free space,
            // and keeps the machine awake while a job is held, once the controller's beats say the flag is on.
            machine: Some(machine),
            // SCREEN-GUARD-01: each beat reports the screen and brings the owner's lend and idle threshold.
            screen: Some(screen),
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

/// What a checkout retention pass leaves the owner to know, one line each: the warm trees that still do not fit
/// (`capacity.disk_low` with the numbers, and how many worktrees only an unpublished branch keeps), the attempt branches
/// the enrolled repository has not taken yet, and those bundled into the worker's state instead.
fn gc_notices(report: &GcReport) -> Vec<String> {
    let mut notices = Vec::new();
    let mut owed = report.unpublished.clone();
    owed.sort();
    owed.dedup();
    if let Some(short) = &report.disk_low {
        let kept = if owed.is_empty() {
            String::new()
        } else {
            format!(
                "; {} attempt branch(es) not yet in the enrolled repository keep their warm worktrees",
                owed.len()
            )
        };
        notices.push(format!("{short}{kept}"));
    }
    if !owed.is_empty() {
        notices.push(format!(
            "attempt branches not yet in the enrolled repository (kept in the project's mirror with their worktrees, retried each pass): {}",
            owed.join(", ")
        ));
    }
    let mut bundled = report.bundled.clone();
    bundled.sort();
    bundled.dedup();
    for (branch, bundle) in &bundled {
        notices.push(format!(
            "attempt branch {branch} is not in the enrolled repository yet; its commits are held in {} and every pass tries to put it there",
            bundle.display()
        ));
    }
    notices
}

/// The most branch names of each kind [`worktree_telemetry`] carries, and the most characters of each.
const TELEMETRY_BRANCHES: usize = 3;
const TELEMETRY_BRANCH_CHARS: usize = 80;

/// The beat's `worktrees` telemetry of a retention pass, `None` when it found nothing the owner must know: how many
/// attempt branches are not yet in the enrolled repository (`unpublished`, kept with their worktrees) and how many are
/// held only in a bundle in the worker's state (`bundled`), the first few of each by name, and whether the warm trees
/// still do not fit (`disk_low`). Paths stay in the log.
fn worktree_telemetry(report: &GcReport) -> Option<Value> {
    let mut unpublished = report.unpublished.clone();
    unpublished.sort();
    unpublished.dedup();
    let mut bundled: Vec<String> = report.bundled.iter().map(|(b, _)| b.clone()).collect();
    bundled.sort();
    bundled.dedup();
    if unpublished.is_empty() && bundled.is_empty() && report.disk_low.is_none() {
        return None;
    }
    let names = |list: &[String]| -> Vec<String> {
        list.iter()
            .take(TELEMETRY_BRANCHES)
            .map(|b| b.chars().take(TELEMETRY_BRANCH_CHARS).collect())
            .collect()
    };
    Some(serde_json::json!({
        "unpublished": unpublished.len(),
        "bundled": bundled.len(),
        "disk_low": report.disk_low.is_some(),
        "unpublished_branches": names(&unpublished),
        "bundled_branches": names(&bundled),
    }))
}

/// Logs [`gc_notices`] of a retention pass.
fn log_gc(report: &GcReport) {
    for notice in gc_notices(report) {
        tracing::warn!(target: "kordlet::worktree", "{notice}");
    }
}

/// How long after the worker starts its first cleanup pass runs: after its registration, before most claims.
const CLEANUP_FIRST: Duration = Duration::from_secs(60);

/// WORKTREE-CLEANUP-01: the worker's cleanup (`[cleanup]`, on by default), one pass shortly after the start and then
/// every `sweep_minutes`, on a thread of its own. Each pass asks the controller about the runs this worker keeps
/// anything for ([`ask_run_states`]), removes what the runs that ended left ([`Workspace::cleanup`]: worktrees, their
/// build output, lock files, mirror branches; uncommitted work saved as a patch first), sweeps orphans, and trims the
/// cards' shared build directory under its builds' lock when `[cleanup.card_target]` names one. Each pass logs what it
/// removed, or on a dry run what it would; paths and byte counts only.
///
/// [`Workspace::cleanup`]: kordlet_targets::worktree::checkout::Workspace::cleanup
fn start_cleanup(
    cfg: &WorkerConfig,
    host: Arc<WorkerHost>,
    client: V1Client,
    live: Arc<live::Live>,
    stop: Arc<AtomicBool>,
) {
    use kordlet_targets::worktree::governor::SharedTarget;
    use kordlet_targets::worktree::retention::CleanupPolicy;
    let settings = cfg.cleanup_settings();
    if !settings.enabled {
        tracing::info!(target: "kordlet::worktree", "the worktree cleanup is off ([cleanup] enabled = false)");
        return;
    }
    let policy = CleanupPolicy {
        dry_run: settings.dry_run,
        orphan_ceiling_s: settings.orphan_ceiling_hours as f64 * 3600.0,
        saved_work_s: settings.saved_work_days as f64 * 86_400.0,
        max_saved_work_bytes: kordlet_targets::worktree::retention::MAX_SAVED_WORK_BYTES,
    };
    let target = settings.card_target.as_ref().map(|t| SharedTarget {
        dir: t.dir.clone(),
        lock: t.lock_path(),
        budget_bytes: t.budget_gb.saturating_mul(1_000_000_000),
        stale_s: t.stale_hours.saturating_mul(3600),
    });
    let every = Duration::from_secs(settings.sweep_minutes.saturating_mul(60));
    let wait = move |stop: &AtomicBool, span: Duration| {
        let until = kordlet_proc::continuous_us().saturating_add(span.as_micros() as u64);
        while !stop.load(Ordering::SeqCst) && kordlet_proc::continuous_us() < until {
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let spawned = std::thread::Builder::new()
        .name("worktree-cleanup".into())
        .spawn(move || {
            wait(&stop, CLEANUP_FIRST);
            while !stop.load(Ordering::SeqCst) {
                let runs = host.workspace.held_runs();
                let states = ask_run_states(&runs, live.heartbeat_fields(), |body| {
                    client.heartbeat(body).map_err(|e| e.message)
                });
                let report = host.workspace.cleanup(states.as_ref(), &policy, host.clock.now());
                log_cleanup(&report, runs.len(), states.as_ref().map_or(0, |s| s.len()));
                if let Some(target) = &target {
                    let now_s = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
                    match target.trim(now_s, policy.dry_run) {
                        Ok(trim) => log_trim(target, &trim),
                        Err(e) => {
                            tracing::warn!(target: "kordlet::worktree", dir = %target.dir.display(), error = %e, "the shared build directory could not be trimmed")
                        }
                    }
                }
                wait(&stop, every);
            }
        });
    if spawned.is_err() {
        tracing::warn!(target: "kordlet::worktree", "the worktree cleanup could not start its thread");
    }
}

/// What the controller says of `runs` (WORKTREE-CLEANUP-01): a heartbeat carrying `fields` (the worker's usual
/// heartbeat fields, so the controller's view of the worker stays as it was) and `runs_asked`, at most
/// [`kordlet_domain::command::worker::MAX_RUNS_ASKED`] runs a heartbeat, answered in the reply's `runs`. `None` unless
/// every heartbeat was answered with `runs` (a failed heartbeat, an older controller): the cleanup then removes
/// nothing at all this pass. A run the answer does not state, or states in a way this worker does not read, is left
/// out, and the cleanup leaves it alone.
fn ask_run_states(
    runs: &[String],
    fields: serde_json::Map<String, Value>,
    heartbeat: impl Fn(&Value) -> Result<Value, String>,
) -> Option<std::collections::BTreeMap<String, kordlet_targets::worktree::retention::RunState>> {
    use kordlet_targets::worktree::retention::RunState;
    let mut states = std::collections::BTreeMap::new();
    for chunk in runs.chunks(kordlet_domain::command::worker::MAX_RUNS_ASKED) {
        let mut body = fields.clone();
        body.insert("runs_asked".into(), serde_json::json!(chunk));
        let reply = match heartbeat(&Value::Object(body)) {
            Ok(reply) => reply,
            Err(e) => {
                tracing::warn!(target: "kordlet::worktree", error = %e, "the controller could not be asked which runs ended; nothing is removed this pass");
                return None;
            }
        };
        let Some(answered) = reply.get("runs").and_then(Value::as_object) else {
            tracing::info!(target: "kordlet::worktree", "the controller does not say which runs ended; nothing is removed this pass");
            return None;
        };
        for run in chunk {
            if let Some(state) = answered.get(run).and_then(Value::as_str).and_then(RunState::parse) {
                states.insert(run.clone(), state);
            }
        }
    }
    Some(states)
}

/// Logs a cleanup pass: one line with the counts when it found anything, and one per worktree removed, saved or kept.
fn log_cleanup(report: &kordlet_targets::worktree::retention::CleanupReport, asked: usize, answered: usize) {
    let would = if report.dry_run {
        "would remove (dry run)"
    } else {
        "removed"
    };
    for (path, bytes) in &report.removed {
        tracing::info!(target: "kordlet::worktree", path = %path.display(), mib = bytes / (1 << 20), "cleanup {would} the worktree of a run that ended");
    }
    for patch in &report.saved {
        tracing::info!(target: "kordlet::worktree", path = %patch.display(), dry_run = report.dry_run, "cleanup saved the uncommitted work of a removed worktree");
    }
    for (path, why) in &report.kept {
        tracing::info!(target: "kordlet::worktree", path = %path.display(), why = %why, "cleanup kept the worktree of a run that ended");
    }
    for (path, bytes) in &report.trimmed {
        tracing::info!(target: "kordlet::worktree", path = %path.display(), mib = bytes / (1 << 20), "cleanup {would} the build output of a kept worktree");
    }
    if report.unanswered {
        return;
    }
    if report.is_empty() {
        tracing::debug!(target: "kordlet::worktree", asked, answered, deferred = report.deferred, "cleanup pass found nothing to remove");
        return;
    }
    tracing::info!(
        target: "kordlet::worktree",
        dry_run = report.dry_run,
        runs_asked = asked,
        runs_answered = answered,
        worktrees = report.removed.len(),
        mib = report.bytes() / (1 << 20),
        saved = report.saved.len(),
        kept = report.kept.len(),
        kept_unchanged = report.deferred,
        build_output_dirs = report.trimmed.len(),
        branches = report.branches.len(),
        lock_files = report.locks,
        run_dirs = report.dirs,
        entries_forgotten = report.forgotten,
        saved_work_expired = report.expired.len(),
        "cleanup pass {would}"
    );
}

/// Logs a trim of the shared build directory when it removed anything or the builds held it.
fn log_trim(
    target: &kordlet_targets::worktree::governor::SharedTarget,
    trim: &kordlet_targets::worktree::governor::TrimReport,
) {
    if trim.busy {
        tracing::debug!(target: "kordlet::worktree", dir = %target.dir.display(), "a build holds the shared build directory; it is trimmed next pass");
        return;
    }
    if trim.removed() == 0 {
        tracing::debug!(target: "kordlet::worktree", dir = %target.dir.display(), mib = trim.bytes_before / (1 << 20), "the shared build directory needs no trim");
        return;
    }
    tracing::info!(
        target: "kordlet::worktree",
        dir = %target.dir.display(),
        dry_run = trim.dry_run,
        stale = trim.stale,
        incremental = trim.incremental,
        evicted = trim.evicted,
        mib_before = trim.bytes_before / (1 << 20),
        mib_freed = trim.freed / (1 << 20),
        budget_mib = target.budget_bytes / (1 << 20),
        "trimmed the shared build directory"
    );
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use kordlet_targets::worktree::deps::CommandRequest;
    use kordlet_targets::worktree::sync;
    use kordlet_worker::config::{WorkerConfig, identifier_ok};
    use kordlet_worker::execute::agent::{WorkerHost, project_spec};
    use kordlet_worker::execute::command_stage::commands;
    use kordlet_worker::hub_bridge::HubLink;
    use kordlet_worker::run_loop;
    use kordlet_worker::v1_client::V1Client;
    use serde_json::{Map, Value, json};

    /// A managed project's source is looked at again at most this often.
    const SYNC_EVERY: Duration = Duration::from_secs(30);
    /// The hub hears from the worker at least this often.
    const HUB_EVERY: Duration = Duration::from_secs(180);
    /// A failed advertisement of a changed hub readiness is tried again at most this often.
    const READVERTISE_EVERY: Duration = Duration::from_secs(60);
    /// The projects' branches are read from GitHub at most this often (v1 `_telemetry`, every 120 s). The controller
    /// takes a report up to an hour old and checks a card's target against one at most five minutes old.
    const GITHUB_EVERY: Duration = Duration::from_secs(120);
    /// IDEAS-01: whether this machine's GitHub login can push to a repository is read again at most this often.
    pub(crate) const PUSH_EVERY: Duration = Duration::from_secs(600);

    /// IDEAS-01: whether this machine's GitHub login can push to each publication repository
    /// (`permissions.push` of `GET /repos/<owner>/<name>`), each read again after [`PUSH_EVERY`]. A worker advertises
    /// the publishing capabilities and a repository's scope only while its login can push there; an unread or
    /// failed read counts as no push access.
    #[derive(Default)]
    pub(crate) struct PushAccess {
        seen: Mutex<BTreeMap<String, (Instant, bool)>>,
    }

    impl PushAccess {
        /// Reads every repository not read within [`PUSH_EVERY`]; answers whether any answer changed.
        pub(crate) fn refresh(
            &self,
            repos: &[String],
            now: Instant,
            read: &mut dyn FnMut(&str) -> Option<Value>,
        ) -> bool {
            let due: Vec<&String> = {
                let seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
                repos
                    .iter()
                    .filter(|r| {
                        seen.get(*r)
                            .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= PUSH_EVERY)
                    })
                    .collect()
            };
            let mut changed = false;
            for repo in due {
                let push = read(&format!("repos/{repo}"))
                    .is_some_and(|answer| answer.pointer("/permissions/push") == Some(&Value::Bool(true)));
                let before = self
                    .seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(repo.clone(), (now, push));
                changed |= before.is_none_or(|(_, was)| was != push);
            }
            changed
        }

        /// The scopes whose repository the login can push to, as last read.
        pub(crate) fn pushable(&self, scopes: Vec<Value>) -> Vec<Value> {
            let seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            scopes
                .into_iter()
                .filter(|s| {
                    s["repo"]
                        .as_str()
                        .is_some_and(|r| seen.get(r).is_some_and(|(_, push)| *push))
                })
                .collect()
        }
    }

    /// The models this machine's Codex lists, for the owner's model choices: its model cache (`models_cache.json` in
    /// `$CODEX_HOME`, else `~/.codex`, the home the worker's Codex and Paseo's Codex provider read), cut to the fields
    /// the controller keeps (`exec_settings::clean_machine_catalog`) and its first
    /// `exec_settings::MACHINE_CATALOG_MODELS` models. `null` when neither Codex nor Paseo is enabled, or the cache is
    /// missing, a symlink, too large or not JSON.
    pub(crate) fn codex_model_report(
        harnesses: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
        home: Option<&std::path::Path>,
    ) -> Value {
        use kordlet_domain::exec_settings::{MACHINE_CATALOG_MODELS, MAX_MODEL_CACHE};
        let enabled = |name: &str| {
            harnesses
                .get(name)
                .is_some_and(|h| h.get("enabled") != Some(&Value::Bool(false)))
        };
        if !enabled("codex") && !enabled("paseo") {
            return Value::Null;
        }
        let dir = match env("CODEX_HOME").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => match home {
                Some(home) => home.join(".codex"),
                None => return Value::Null,
            },
        };
        let path = dir.join("models_cache.json");
        let readable = dir.is_absolute()
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_MODEL_CACHE);
        let Some(cache) = readable
            .then(|| std::fs::read(&path).ok())
            .flatten()
            .filter(|raw| raw.len() as u64 <= MAX_MODEL_CACHE)
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        else {
            return Value::Null;
        };
        let Some(rows) = cache.get("models").and_then(Value::as_array) else {
            return Value::Null;
        };
        // Only short strings, so the report stays a few kilobytes whatever the cache holds: a longer value would be
        // dropped by the controller anyway.
        let short = |value: Option<&Value>, most: usize| {
            value
                .and_then(Value::as_str)
                .filter(|text| text.chars().count() <= most)
                .map_or(Value::Null, |text| json!(text))
        };
        let models: Vec<Value> = rows
            .iter()
            .take(MACHINE_CATALOG_MODELS)
            .map(|row| {
                let levels: Vec<Value> = row
                    .get("supported_reasoning_levels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .take(16)
                    .map(|level| short(level.get("effort"), 16))
                    .filter(|effort| !effort.is_null())
                    .map(|effort| json!({"effort": effort}))
                    .collect();
                json!({
                    "slug": short(row.get("slug"), 160),
                    "display_name": short(row.get("display_name"), 160),
                    "supported_reasoning_levels": levels,
                    "default_reasoning_level": short(row.get("default_reasoning_level"), 16),
                    "visibility": short(row.get("visibility"), 16),
                })
            })
            .collect();
        json!({"fetched_at": short(cache.get("fetched_at"), 80), "models": models})
    }

    /// The capacity a registration sends: what the run loop registered (`LinkDeps::registered_capacity`), within
    /// what the controller accepts.
    pub(crate) fn sent_capacity(registered: &AtomicUsize) -> usize {
        registered.load(Ordering::SeqCst).clamp(1, run_loop::MAX_CAPACITY)
    }

    /// Whether a registration body says the hub is ready.
    pub(crate) fn advertised_ready(body: &Value) -> bool {
        body["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x == "hub-ready"))
    }

    /// Whether the worker should advertise again: the heartbeat saw the hub's readiness change, or the readiness
    /// differs from what the controller holds (unknown counts as different) and no advertisement was tried within
    /// [`READVERTISE_EVERY`].
    pub(crate) fn hub_readvertise_due(
        changed: bool,
        held: Option<bool>,
        ready: bool,
        since_try: Option<Duration>,
    ) -> bool {
        changed || (held != Some(ready) && since_try.is_none_or(|t| t >= READVERTISE_EVERY))
    }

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

    /// Whether `repo` is a plain `owner/name` of GitHub (v1 `project_metadata`).
    pub(crate) fn repo_ok(repo: &str) -> bool {
        let part = |p: &str| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        };
        matches!(repo.split_once('/'), Some((owner, name)) if part(owner) && part(name))
    }

    /// A branch name as the controller keeps it: 1 to 240 characters, none of them a control character.
    fn branch_name(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .filter(|n| (1..=240).contains(&n.chars().count()) && !n.chars().any(char::is_control))
            .map(str::to_string)
    }

    /// One project's branch report (v1 `project_metadata.collect`), in the shape the controller keeps as
    /// `github:<project>`: the repository's default branch and up to 500 branches, read from `repos/<repo>` and at
    /// most five pages of `repos/<repo>/branches`. `None` when any answer is missing or not what GitHub sends, so a
    /// report is whole or absent.
    pub(crate) fn branch_report(
        repo: &str,
        read: &mut dyn FnMut(&str) -> Option<Value>,
        observed_at: &str,
    ) -> Option<Value> {
        let metadata = read(&format!("repos/{repo}"))?;
        let default = branch_name(metadata.get("default_branch"))?;
        let mut branches = Vec::new();
        let mut truncated = false;
        for page in 1..=5 {
            let values = read(&format!("repos/{repo}/branches?per_page=100&page={page}"))?;
            let values = values.as_array()?;
            for item in values {
                let protected = item.get("protected")?.as_bool()?;
                let name = branch_name(item.get("name"))?;
                branches.push(json!({"name": name, "protected": protected}));
            }
            if values.len() < 100 {
                break;
            }
            truncated = page == 5;
        }
        branches.truncate(500);
        Some(json!({
            "repo": repo,
            "default_branch": default,
            "branches": branches,
            "truncated": truncated,
            "observed_at": observed_at,
        }))
    }

    /// An executable by name on `PATH`, or by path.
    fn which(name: &str) -> Option<PathBuf> {
        which_on(name, &std::env::var_os("PATH").unwrap_or_default())
    }

    /// An executable by name on `path`, or by path. An empty `path` (a `PATH` that is not set) finds no name.
    fn which_on(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
        let candidate = Path::new(name);
        if candidate.components().count() > 1 {
            return candidate.is_file().then(|| candidate.to_path_buf());
        }
        if path.is_empty() {
            return None;
        }
        std::env::split_paths(path)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }

    /// Whether a harness enrollment names an executable this machine has. A harness the registry knows is looked up
    /// as a session looks up its binary (`kordlet_exec::probe::resolve_binary`: the configured binary, the CLI's
    /// preferred install paths, the CLI's name on `PATH` and its fallback paths), so an enrollment is offered exactly
    /// when a session would find the CLI. Any other harness keeps the v1 rule: the configured binary, else its name
    /// on `PATH`. An `api-loop` enrollment has no executable: it is offered when the worker takes its model provider
    /// (`kordlet_worker::execute::agent::api_loop_route`); whether the provider answers is its route's attestation.
    pub fn resolvable(harness: &str, settings: &Value) -> bool {
        let registry = kordlet_exec::registry::Registry::builtin();
        let cli = registry.by_harness(harness).and_then(|spec| spec.cli.as_ref());
        resolvable_in(harness, settings, cli, &kordlet_exec::probe::Env::current())
    }

    /// [`resolvable`] against a given CLI spec (`None`: the registry does not know the harness) and system.
    fn resolvable_in(
        harness: &str,
        settings: &Value,
        cli: Option<&kordlet_exec::registry::CliSpec>,
        env: &kordlet_exec::probe::Env,
    ) -> bool {
        if settings.get("enabled") == Some(&Value::Bool(false)) {
            return false;
        }
        if harness == kordlet_worker::execute::agent::API_LOOP {
            return match kordlet_worker::execute::agent::api_loop_route(settings) {
                Ok(_) => true,
                Err(why) => {
                    tracing::warn!(target: "kordlet::worker", reason = %why, "the api-loop harness is not offered");
                    false
                }
            };
        }
        let configured = settings.get("binary").and_then(Value::as_str).filter(|b| !b.is_empty());
        match cli {
            Some(cli) => kordlet_exec::probe::resolve_binary(cli, configured, env).is_ok(),
            None => configured
                .and_then(|c| which_on(c, &env.path))
                .or_else(|| which_on(harness, &env.path))
                .is_some(),
        }
    }

    // Fake executables in a temporary directory and an injected `Env`: neither the real `PATH`, the real home nor
    // the developer's CLIs are consulted. `resolve_binary` also reads `STRICT_BINARY_ENV` from the process
    // environment (only the SUT worker's child process sets it, never `cargo test`); a test that needs the lenient
    // lookup says so and stands down when a developer has it exported.
    #[cfg(all(test, unix))]
    mod resolvable_tests {
        use super::*;
        use kordlet_exec::probe::{Env, STRICT_BINARY_ENV};
        use kordlet_exec::registry::{CliSpec, KnownPath, Registry};
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;

        fn fake(dir: &Path, name: &str) -> PathBuf {
            std::fs::create_dir_all(dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn lenient() -> bool {
            let strict = std::env::var_os(STRICT_BINARY_ENV).is_some();
            if strict {
                eprintln!("{STRICT_BINARY_ENV} is set: skipping a test of the lenient lookup");
            }
            !strict
        }

        fn env(path: &Path, home: &Path) -> Env {
            Env {
                path: path.as_os_str().to_owned(),
                home: Some(home.to_path_buf()),
                os: "linux",
            }
        }

        /// The built-in CLI of a harness, with a home-relative preferred install path to point into a temp dir.
        fn spec() -> CliSpec {
            let mut cli = Registry::builtin()
                .by_harness("claude")
                .and_then(|s| s.cli.clone())
                .expect("the claude spec");
            cli.preferred_paths = vec![KnownPath {
                os: "linux".into(),
                home_relative: true,
                path: "opt/bin/fakecli".into(),
            }];
            cli.fallback_paths.clear();
            cli.binary = "fakecli".into();
            cli
        }

        #[test]
        fn a_configured_binary_that_exists_is_resolvable() {
            let tmp = tempfile::tempdir().unwrap();
            let binary = fake(&tmp.path().join("elsewhere"), "my-claude");
            let empty = tmp.path().join("empty");
            std::fs::create_dir_all(&empty).unwrap();
            let settings = json!({"binary": binary.to_str().unwrap()});
            let env = env(&empty, &empty);
            assert!(resolvable_in("claude", &settings, Some(&spec()), &env));
            assert!(
                !resolvable_in("claude", &json!({}), Some(&spec()), &env),
                "only the file satisfied it"
            );
        }

        #[test]
        fn a_moved_configured_binary_falls_back_to_the_cli_on_path() {
            if !lenient() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("bin");
            fake(&bin, "fakecli");
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let gone = tmp.path().join("moved").join("fakecli");
            let settings = json!({"binary": gone.to_str().unwrap()});
            assert!(resolvable_in("claude", &settings, Some(&spec()), &env(&bin, &home)));
            // The v1 rule found it too; with the CLI nowhere, neither does a session.
            let empty = tmp.path().join("empty");
            std::fs::create_dir_all(&empty).unwrap();
            assert!(!resolvable_in("claude", &settings, Some(&spec()), &env(&empty, &home)));
        }

        #[test]
        fn a_cli_found_only_in_a_preferred_install_path_is_resolvable() {
            if !lenient() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            fake(&home.join("opt/bin"), "fakecli");
            let empty = tmp.path().join("empty");
            std::fs::create_dir_all(&empty).unwrap();
            let env = env(&empty, &home);
            assert!(
                resolvable_in("claude", &json!({}), Some(&spec()), &env),
                "a session finds it too"
            );
            let other_os = Env { os: "macos", ..env };
            assert!(
                !resolvable_in("claude", &json!({}), Some(&spec()), &other_os),
                "the path is Linux-only"
            );
        }

        #[test]
        fn nothing_anywhere_is_not_resolvable() {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let env = env(&tmp.path().join("no-such-dir"), &home);
            assert!(!resolvable_in("claude", &json!({}), Some(&spec()), &env));
            assert!(!resolvable_in(
                "claude",
                &json!({"binary": "nope"}),
                Some(&spec()),
                &env
            ));
            assert!(!resolvable_in("claude", &json!({"binary": ""}), Some(&spec()), &env));
        }

        #[test]
        fn a_disabled_enrollment_is_never_resolvable() {
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("bin");
            let binary = fake(&bin, "fakecli");
            let home = tmp.path().join("home");
            fake(&home.join("opt/bin"), "fakecli");
            let env = env(&bin, &home);
            let off = json!({"enabled": false, "binary": binary.to_str().unwrap()});
            assert!(!resolvable_in("claude", &off, Some(&spec()), &env));
            assert!(!resolvable_in("unknown-cli", &off, None, &env));
            let on = json!({"enabled": true, "binary": binary.to_str().unwrap()});
            assert!(resolvable_in("claude", &on, Some(&spec()), &env));
        }

        #[test]
        fn a_harness_the_registry_does_not_know_keeps_the_v1_rule() {
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("bin");
            fake(&bin, "unknown-cli");
            let configured = fake(&tmp.path().join("elsewhere"), "custom");
            let empty = tmp.path().join("empty");
            std::fs::create_dir_all(&empty).unwrap();
            let on_path = env(&bin, &empty);
            let nowhere = env(&empty, &empty);
            assert!(
                resolvable_in("unknown-cli", &json!({}), None, &on_path),
                "its name on PATH"
            );
            assert!(!resolvable_in("unknown-cli", &json!({}), None, &nowhere));
            let by_path = json!({"binary": configured.to_str().unwrap()});
            assert!(
                resolvable_in("unknown-cli", &by_path, None, &nowhere),
                "the configured path"
            );
            let moved = json!({"binary": tmp.path().join("moved").to_str().unwrap()});
            assert!(
                resolvable_in("unknown-cli", &moved, None, &on_path),
                "v1 falls back to the name on PATH"
            );
            assert!(!resolvable_in("unknown-cli", &moved, None, &nowhere));
            assert!(!resolvable_in(
                "unknown-cli",
                &json!({}),
                None,
                &Env {
                    path: "".into(),
                    ..nowhere
                }
            ));
        }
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
        /// NEW-TARGET-BRANCH-01: the `<repository> <branch>` pairs of the private publication scope already logged as
        /// waiting for the controller to enroll them, so each is logged once.
        unenrolled: Mutex<std::collections::BTreeSet<String>>,
    }

    impl Managed {
        fn new(cfg: &WorkerConfig, state: &Path, worktrees: &Path) -> Managed {
            let options = cfg.managed_projects.clone();
            let enabled = super::managed_projects_enabled(cfg);
            let root = super::managed_sources_root(cfg, state, worktrees);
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
                unenrolled: Mutex::new(std::collections::BTreeSet::new()),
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
                        || !matches!(policy, "pull_request" | "protected_pr")
                    {
                        return Err(invalid("Invalid private publication enrollment"));
                    }
                    // NEW-TARGET-BRANCH-01: a branch the private scope lists ahead of the controller (a new merge
                    // branch the owner has yet to name on the project) is ignored until the controller enrolls it;
                    // it never takes the project's other branches with it. Every name must still be a valid one.
                    for branch in &branches {
                        sync::branch_name(branch).map_err(|e| e.full_code())?;
                    }
                    let branches = self.enrolled_scope(&settings.github_repo, branches, &settings.branches);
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

        /// NEW-TARGET-BRANCH-01: the private scope's branches the controller enrolls as source branches. Each other
        /// one is logged once, as waiting for the controller, and left out.
        fn enrolled_scope(&self, repo: &str, scope: Vec<String>, enrolled: &[String]) -> Vec<String> {
            let (kept, waiting): (Vec<String>, Vec<String>) = scope.into_iter().partition(|b| enrolled.contains(b));
            let mut logged = self.unenrolled.lock().unwrap_or_else(|p| p.into_inner());
            for branch in waiting {
                if logged.len() < 1024 && logged.insert(format!("{} {branch}", repo.to_lowercase())) {
                    tracing::info!(
                        repo = %repo,
                        branch = %branch,
                        "a private publication branch the controller does not enroll yet is ignored"
                    );
                }
            }
            kept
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
        /// Whether the periodic hub heartbeat's thread is running ([`Live::start_hub_heartbeat`]).
        hub_running: AtomicBool,
        /// Set by the `offline` hub heartbeat at shutdown: a periodic `active` one that has not reached the hub yet
        /// is then dropped, so it never follows the `offline`.
        hub_stopping: AtomicBool,
        /// The hub's status and readiness as last read ([`read_hub`]); `None` before the first read.
        hub_seen: Mutex<Option<(Value, bool)>>,
        /// The hub readiness the controller last accepted from this worker, and when an advertisement was last
        /// tried. The worker advertises again whenever its readiness differs from what the controller holds, so a
        /// hub that came back through any call (not only a heartbeat), or an advertisement the controller did not
        /// take, never leaves managed projects withheld.
        advertised_hub: Mutex<(Option<bool>, Option<Instant>)>,
        /// The capacity the run loop registered (`LinkDeps::registered_capacity`): every later registration sends it,
        /// so a project sync or a hub change never takes a link v2 worker's slots back to 1 (live, 2026-11-18).
        registered_capacity: Arc<AtomicUsize>,
        /// COMPUTER-USE-01: what every registration reports of computer use, per agent.
        computer_use: Mutex<Option<Arc<run_loop::ComputerUseAttester>>>,
        /// When the projects' branches were last read from GitHub, and whether a read runs ([`Live::start_github`]).
        github_last: Mutex<Option<Instant>>,
        github_running: AtomicBool,
        /// IDEAS-01: the publication repositories this machine's GitHub login can push to.
        push_access: PushAccess,
    }

    /// The hub link's status and readiness, without waiting for the link while something holds it: a job holds it for
    /// as long as it runs on a project with a hub resource (taking, keeping and releasing the project's lock), and a
    /// hub call over ssh can take the hub's whole timeout. A running job's lease heartbeat reads these through the
    /// heartbeat fields on the v1 path, so waiting here held the lease's renewal back until the job ended and every
    /// job over the lease's 90 s lost its lease (live, 2026-11-18). While the link is busy the values last read stand
    /// in; only the very first read waits.
    pub(crate) fn read_hub(link: &Mutex<HubLink>, seen: &Mutex<Option<(Value, bool)>>) -> (Value, bool) {
        let now = match link.try_lock() {
            Ok(link) => Some((link.status().clone(), link.ready())),
            Err(std::sync::TryLockError::Poisoned(p)) => {
                let link = p.into_inner();
                Some((link.status().clone(), link.ready()))
            }
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        if let Some(now) = now {
            *seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(now.clone());
            return now;
        }
        if let Some(last) = seen.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return last;
        }
        let link = link.lock().unwrap_or_else(|p| p.into_inner());
        let first = (link.status().clone(), link.ready());
        *seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(first.clone());
        first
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
            // Probed only for a worker the owner opted in: a CLI whose help lacks an isolation flag is never offered.
            let probes = kordlet_exec::probe::ProcRunner::default();
            let env = kordlet_exec::probe::Env::current();
            let evidence = if cfg.evidence_answers() {
                available
                    .iter()
                    .filter(|h| {
                        kordlet_worker::execute::evidence_answer::offers_context_only(
                            h,
                            &cfg.harnesses[*h],
                            &probes,
                            &env,
                        )
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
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
                hub_running: AtomicBool::new(false),
                hub_stopping: AtomicBool::new(false),
                hub_seen: Mutex::new(None),
                advertised_hub: Mutex::new((None, None)),
                registered_capacity: Arc::new(AtomicUsize::new(1)),
                computer_use: Mutex::new(None),
                github_last: Mutex::new(None),
                github_running: AtomicBool::new(false),
                push_access: PushAccess::default(),
            })
        }

        /// The attester every registration reports computer use from.
        pub fn set_computer_use(&self, attester: Arc<run_loop::ComputerUseAttester>) {
            *self.computer_use.lock().unwrap_or_else(|p| p.into_inner()) = Some(attester);
        }

        /// The capacity the run loop registers and every later registration sends, shared with the run loop.
        pub fn registered_capacity(&self) -> Arc<AtomicUsize> {
            self.registered_capacity.clone()
        }

        /// The hub's readiness, without waiting for a busy hub link ([`read_hub`]).
        fn hub_ready(&self) -> bool {
            self.host.hub.as_ref().is_some_and(|h| read_hub(h, &self.hub_seen).1)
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
            let report = self
                .computer_use
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map_or_else(|| json!({}), |a| a.telemetry(super::unix_now_s()));
            let mut body = run_loop::advertise_with(
                &self.cfg,
                &self.available,
                &self.evidence,
                super::this_version(),
                hub_ready,
                report,
            );
            body["capacity"] = json!(sent_capacity(&self.registered_capacity));
            // COMPUTER-USE-REQUEST-01: the agents whose computer-use requests this worker settles before a session
            // starts, and whether they approve apps and sites ahead of time (never Paseo).
            body[kordlet_types::link::COMPUTER_USE_SETTLE_KEY] = self.host.settle_advert.telemetry();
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
            // Read at every registration (at start, and when the hub's readiness changes): a changed CLI setting
            // shows once the worker registers again, in practice after it restarts.
            let home = std::env::var_os("HOME").map(PathBuf::from);
            body["effective_harness_defaults"] = kordlet_worker::execute::modes::effective_defaults(
                &self.cfg.harnesses,
                &|name| std::env::var(name).ok(),
                home.as_deref(),
            );
            body["codex_model_catalog"] =
                codex_model_report(&self.cfg.harnesses, &|name| std::env::var(name).ok(), home.as_deref());
            // IDEAS-01: a scope is advertised only while this machine's GitHub login can push to its repository.
            let scopes = self.publication_scopes();
            self.refresh_push_access(&scopes);
            let scopes = self.push_access.pushable(scopes);
            if !scopes.is_empty()
                && let Some(list) = body["capabilities"].as_array_mut()
            {
                list.push(json!(kordlet_domain::sched::eligible::PR_MERGE_CAPABILITY));
                // PR-OPEN-CAPABILITY-01: this worker opens a pull request and merges nothing for a step that asks
                // only for that (`kordlet_worker::execute::merge`), so it may be sent one.
                list.push(json!(kordlet_domain::sched::eligible::PR_OPEN_CAPABILITY));
            }
            body["publication_scopes"] = json!(scopes);
            body
        }

        /// Heartbeats the hub; when its availability changed the worker advertises again (v1 `_heartbeat_hub`).
        pub fn hub_heartbeat(&self, status: &str, advertise: bool) {
            let Some(link) = &self.host.hub else {
                return;
            };
            let offline = status == "offline";
            if offline {
                self.hub_stopping.store(true, Ordering::SeqCst);
            }
            let nonce = format!("{:x}", kordlet_proc::continuous_us());
            let changed = {
                let mut link = link.lock().unwrap_or_else(|p| p.into_inner());
                if !offline && self.hub_stopping.load(Ordering::SeqCst) {
                    return;
                }
                let (_, changed) = link.heartbeat(status, kordlet_proc::continuous_us(), &nonce);
                *self.hub_seen.lock().unwrap_or_else(|p| p.into_inner()) = Some((link.status().clone(), link.ready()));
                changed
            };
            *self.last_hub.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
            if advertise {
                self.advertise_if_hub_changed(changed);
            }
        }

        /// The registration body the run loop registers at start; the controller then holds its hub readiness.
        pub fn startup_body(&self) -> Value {
            let body = self.advertise();
            self.advertised_hub.lock().unwrap_or_else(|p| p.into_inner()).0 = Some(advertised_ready(&body));
            body
        }

        /// Registers the current advertisement; on success the controller holds its hub readiness. When the run loop
        /// changed the registered capacity while this was on its way (a link fallback registering capacity 1), it
        /// registers once more, so the last registration the controller takes carries the capacity that stands.
        fn register(&self) {
            for _ in 0..2 {
                let body = self.advertise();
                let ready = advertised_ready(&body);
                self.advertised_hub.lock().unwrap_or_else(|p| p.into_inner()).1 = Some(Instant::now());
                match self.client.register(&body) {
                    Ok(_) => self.advertised_hub.lock().unwrap_or_else(|p| p.into_inner()).0 = Some(ready),
                    Err(e) => {
                        tracing::warn!(
                            status = e.status,
                            "the controller refused the worker's new advertisement"
                        );
                        return;
                    }
                }
                if body["capacity"] == json!(sent_capacity(&self.registered_capacity)) {
                    return;
                }
            }
        }

        /// Advertises again when the hub's readiness differs from what the controller holds (or the heartbeat saw
        /// it change); a failed advertisement is retried at most once a minute.
        fn advertise_if_hub_changed(&self, changed: bool) {
            let (held, tried) = *self.advertised_hub.lock().unwrap_or_else(|p| p.into_inner());
            if hub_readvertise_due(changed, held, self.hub_ready(), tried.map(|t| t.elapsed())) {
                self.register();
            }
        }

        /// What the idle loop and every running job do between heartbeats: look at the managed projects again,
        /// keep the hub informed.
        pub fn tick(self: &Arc<Self>) {
            self.start_sync();
            self.start_github();
            // COMPUTER-USE-01: the checks that are due (a day old, a changed CLI) run off this thread.
            if let Some(a) = self.computer_use.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                a.refresh_if_due(super::unix_now_s());
            }
            let due = self
                .last_hub
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none_or(|t| t.elapsed() > HUB_EVERY);
            if due && self.host.hub.is_some() {
                self.start_hub_heartbeat();
            } else if self.host.hub.is_some() {
                self.advertise_if_hub_changed(false);
            }
        }

        /// The periodic hub heartbeat on its own thread: it goes over ssh with the hub's own timeout (up to 100 s),
        /// and a running job's lease heartbeat calls [`Live::tick`] on the v1 path, so a slow hub must not hold the
        /// lease's renewal back. At most one runs at a time.
        fn start_hub_heartbeat(self: &Arc<Self>) {
            if self.hub_running.swap(true, Ordering::SeqCst) {
                return;
            }
            let live = self.clone();
            let spawned = std::thread::Builder::new().name("hub-heartbeat".into()).spawn(move || {
                live.hub_heartbeat("active", true);
                live.hub_running.store(false, Ordering::SeqCst);
            });
            if spawned.is_err() {
                self.hub_running.store(false, Ordering::SeqCst);
            }
        }

        /// Reads the branches of every project that asks for it (`github_metadata`, which managed projects set) with
        /// the owner's GitHub CLI, at most every [`GITHUB_EVERY`] and on its own thread, and reports them in a heartbeat
        /// of their own (v1 `project_metadata.collect`). The controller checks a card's target branch against this
        /// list before it merges; it refuses a whole heartbeat whose report it does not accept, so the report never
        /// rides on a job's lease heartbeat.
        fn start_github(self: &Arc<Self>) {
            {
                let mut last = self.github_last.lock().unwrap_or_else(|p| p.into_inner());
                if last.is_some_and(|t| t.elapsed() < GITHUB_EVERY) {
                    return;
                }
                *last = Some(Instant::now());
            }
            if self.github_running.swap(true, Ordering::SeqCst) {
                return;
            }
            let live = self.clone();
            let spawned = std::thread::Builder::new()
                .name("github-branches".into())
                .spawn(move || {
                    live.report_github();
                    live.github_running.store(false, Ordering::SeqCst);
                });
            if spawned.is_err() {
                self.github_running.store(false, Ordering::SeqCst);
            }
        }

        /// IDEAS-01: reads the push access of the scopes' repositories that are due, with the GitHub CLI the managed
        /// projects use; answers whether any changed.
        fn refresh_push_access(&self, scopes: &[Value]) -> bool {
            let repos: Vec<String> = scopes
                .iter()
                .filter_map(|s| s["repo"].as_str().map(str::to_string))
                .collect();
            if repos.is_empty() {
                return false;
            }
            let cli = self
                .managed
                .options
                .get("github_cli")
                .and_then(Value::as_str)
                .unwrap_or("gh");
            let binary = (!cli.is_empty() && !cli.contains('\0')).then(|| which(cli)).flatten();
            let mut read = |path: &str| binary.as_deref().and_then(|b| self.gh_api(b, path));
            self.push_access.refresh(&repos, Instant::now(), &mut read)
        }

        fn report_github(&self) {
            // A project behind the hub is advertised only while the hub is ready; a report on one the controller
            // does not list for this worker would be refused with the rest of its heartbeat.
            let hub_ready = self
                .host
                .hub
                .as_ref()
                .is_none_or(|link| read_hub(link, &self.hub_seen).1);
            let fallback = self
                .managed
                .options
                .get("github_cli")
                .and_then(Value::as_str)
                .unwrap_or("gh");
            let mut reports = Vec::new();
            for (id, project) in self.host.projects() {
                if !truthy(project.get("github_metadata")) || (truthy(project.get("hub_resource")) && !hub_ready) {
                    continue;
                }
                let Some(repo) = project
                    .get("github_repo")
                    .and_then(Value::as_str)
                    .filter(|r| repo_ok(r))
                else {
                    continue;
                };
                let cli = project.get("github_cli").and_then(Value::as_str).unwrap_or(fallback);
                if cli.is_empty() || cli.contains('\0') {
                    continue;
                }
                let Some(binary) = which(cli) else {
                    continue;
                };
                let observed_at = kordlet_types::rfc3339(kordlet_types::Clock::now(&kordlet_proc::clock::SystemClock));
                let mut read = |path: &str| self.gh_api(&binary, path);
                if let Some(report) = branch_report(repo, &mut read, &observed_at) {
                    reports.push((id, report));
                }
            }
            // IDEAS-01: a change in push access is advertised at once.
            if self.refresh_push_access(&self.publication_scopes()) {
                self.register();
            }
            for chunk in reports.chunks(8) {
                let github: Map<String, Value> = chunk.iter().cloned().collect();
                if let Err(e) = self.client.heartbeat(&json!({ "github": github })) {
                    tracing::warn!(target: "kordlet::worker", error = %e.message, "the controller did not take the projects' branch report");
                }
            }
        }

        /// One read-only `gh api` answer, or `None`; nothing of a failed read (its stderr may name the login) is kept.
        fn gh_api(&self, binary: &Path, path: &str) -> Option<Value> {
            let mut request = CommandRequest::new(
                vec![
                    binary.to_string_lossy().into_owned(),
                    "api".into(),
                    "--hostname".into(),
                    "github.com".into(),
                    path.into(),
                ],
                &std::env::temp_dir(),
                Duration::from_secs(10),
            );
            request.set = vec![("GH_PROMPT_DISABLED".into(), "1".into())];
            request.max_bytes = Some(2 * 1024 * 1024);
            let mut out = String::new();
            let outcome = self.host.exec.run(
                &request,
                &mut |channel, line| {
                    if matches!(channel, kordlet_targets::worktree::deps::Channel::Stdout) {
                        out.push_str(line);
                        out.push('\n');
                    }
                },
                &|| false,
            );
            if !outcome.is_ok_and(|o| !o.failed()) {
                return None;
            }
            serde_json::from_str(&out).ok()
        }

        /// The extra fields of a heartbeat.
        pub fn heartbeat_fields(&self) -> Map<String, Value> {
            let mut fields = Map::new();
            let hub = match &self.host.hub {
                Some(link) => read_hub(link, &self.hub_seen).0,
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
            self.register();
        }
    }

    // NEW-TARGET-BRANCH-01: a private publication scope may list a merge branch before the controller enrolls it.
    #[cfg(test)]
    mod managed_scope_tests {
        use super::*;
        use serde_json::json;

        fn with_scope(scope: &[&str]) -> (tempfile::TempDir, Managed) {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let text = format!(
                "id = \"worker-1\"\nmachine = \"host-a\"\ncontroller = \"https://ctl.example.com/\"\n\
                 token_file = \"/tmp/token\"\nstate_dir = \"{}\"\n\
                 [managed_projects]\nenabled = true\n\
                 [managed_projects.publication.\"owner/repo\"]\nbranches = {}\npolicy = \"pull_request\"\n\
                 command = [\"kordlet\", \"merge\", \"--defer-pending\"]\n",
                state.display(),
                json!(scope)
            );
            let cfg = WorkerConfig::from_toml(&text).unwrap();
            let managed = Managed::new(&cfg, &state, &dir.path().join("worktrees"));
            (dir, managed)
        }

        fn entry(enrolled: &[&str], merge: &[&str]) -> Value {
            json!({
                "id": "demo", "github_repo": "owner/repo", "default_branch": "main",
                "source_sync": {"remote": "origin", "branches": enrolled, "default_branch": "main"},
                "completion_action": "merge", "merge_policy": "pull_request",
                "merge_commands": [["@adapter:github-merge"]], "merge_branches": merge,
                "test_commands": [["cargo", "test"]],
            })
        }

        #[test]
        fn a_scope_branch_the_controller_has_not_enrolled_is_ignored_not_fatal() {
            let (_dir, managed) = with_scope(&["main", "releases/v1.8.0"]);
            // Before the owner names the branch on the project, the project still publishes into `main`.
            let local = managed.local(&entry(&["main"], &["main"])).unwrap();
            assert_eq!(local["merge_branches"], json!(["main"]));
            assert_eq!(local["merge_enabled"], json!(true));
            // Logged once, however often the manifest is read.
            managed.local(&entry(&["main"], &["main"])).unwrap();
            assert_eq!(managed.unenrolled.lock().unwrap().len(), 1);
            // Once the controller enrolls it, it is a merge branch like any other.
            let local = managed
                .local(&entry(&["main", "releases/v1.8.0"], &["main", "releases/v1.8.0"]))
                .unwrap();
            assert_eq!(local["merge_branches"], json!(["main", "releases/v1.8.0"]));
        }

        #[test]
        fn a_merge_branch_outside_the_private_scope_is_still_never_published() {
            let (_dir, managed) = with_scope(&["main"]);
            let local = managed
                .local(&entry(&["main", "releases/v1.8.0"], &["main", "releases/v1.8.0"]))
                .unwrap();
            assert_eq!(local["merge_branches"], json!(["main"]));
            // A scope none of whose branches is enrolled publishes nothing, and the project still verifies.
            let (_dir, managed) = with_scope(&["releases/v1.8.0"]);
            let local = managed.local(&entry(&["main"], &["main"])).unwrap();
            assert_eq!(local["merge_branches"], json!([]));
            assert_eq!(local["merge_enabled"], json!(false));
            // A scope branch that is not a valid name is refused, enrolled or not.
            let (_dir, managed) = with_scope(&["main", "releases/../v1"]);
            assert!(managed.local(&entry(&["main"], &["main"])).is_err());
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

/// Candidate replays on this worker (P7-03, P7-04): the frozen eval runner (`kordlet_eval::replay::runner::replay`)
/// composed with the worker's sandboxed session (`kordlet_worker::replay_session`) and its verifier lane
/// (`kordlet_worker::verifier_lane`), installed as the `replay` stage's hook.
///
/// Each replicate's session runs under `SandboxProfile::replay` for its workspace, with its own temporary directory,
/// denying everything the runner's profile denies (the project mirror, its checkouts, the lane, the base copy and the
/// bundle scratch) and the worker's own places (its token file, its state directory, its worktrees and every project
/// root). Its model turns go to the controller under the attempt's lease. When the session has ended the worker says
/// so at once (the controller ends the attempt's custody session, so the replicate's cost is what the custody process
/// settled), and again once the runner has destroyed the workspace; only then does it ask for the replicate's oracle,
/// which the verifier lane runs in a fresh directory. A replay runs one at a time on a worker, each in its own
/// directory under `replay.work_root`, so no other replay's workspace exists while a session runs.
pub(crate) mod replay {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use kordlet_eval::replay::runner::{
        self, CheckOutcome, NodeFacts, ReplayCase, ReplayDeps, ReplayEnv, SessionOutcome, SessionSpec, VerifyInput,
    };
    use kordlet_exec::apiloop::transport::TurnRelay;
    use kordlet_proc::CancelToken;
    use kordlet_proc::run::Runner;
    use kordlet_proc::sandbox::profile::SandboxProfile;
    use kordlet_targets::worktree::checkout::Git;
    use kordlet_worker::config::ReplaySettings;
    use kordlet_worker::execute::model_call::{LoginOutcome, LoginReplay};
    use kordlet_worker::replay_session::{
        AttemptLink, EndReport, GitState, ReplayJob, ReplayOutcome, ReplaySpec, RunReplay, SessionCase,
    };
    use kordlet_worker::run_loop::JobCtx;

    /// The first wait before an unacknowledged end report is sent again; it doubles after each try.
    const END_FIRST_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
    use kordlet_worker::run_loop::ReplayAttester;
    use kordlet_worker::verifier_lane;
    use serde_json::{Value, json};

    /// Runs one candidate session: `replay_session::run` with the sandbox helper in production.
    pub type SessionFn = dyn Fn(&ReplaySpec, Arc<dyn TurnRelay>, &CancelToken) -> ReplayOutcome + Send + Sync;

    /// What the `replay` stage runs with on this worker.
    pub struct Composition {
        pub worker_id: String,
        pub settings: ReplaySettings,
        /// The worker's state directory: the eval runner's `eval_dir` (no eval material lives on a worker).
        pub state_dir: PathBuf,
        /// Each enrolled project's root: the mirror its replays' repositories are built from.
        pub roots: BTreeMap<String, PathBuf>,
        /// Where the worker clones its managed projects (`managed-sources/<worker id>`), when it manages any: a project
        /// with no configured root is replayed from its clone there. Every session's profile denies it.
        pub managed_root: Option<PathBuf>,
        /// The worker's own places every session's profile denies.
        pub must_deny: Vec<PathBuf>,
        pub session: Arc<SessionFn>,
        /// Runs one replicate's session of a replay on this worker's own harness login
        /// (`kordlet_worker::execute::model_call::run_replay_session` in production); `None` on a worker that has not
        /// opted in to model calls, which runs no such replay.
        pub login_session: Option<Arc<LoginSessionFn>>,
        /// Takes the patch of a session on the login, under the replay profile (`replay_session::take_patch` through
        /// the sandboxed runner in production).
        pub login_patch: Arc<PatchFn>,
        /// The verifier lane's trusted runner.
        pub lane_runner: Arc<dyn Runner>,
        pub attester: Arc<ReplayAttester>,
        pub one_at_a_time: Mutex<()>,
    }

    /// Runs one replicate's session on the worker's own login.
    pub type LoginSessionFn = dyn Fn(&LoginReplay, &JobCtx) -> LoginOutcome + Send + Sync;
    /// Takes a finished session's patch, given the repository's configuration as the session found it.
    pub type PatchFn = dyn Fn(&ReplaySpec, &GitState, &CancelToken) -> Result<String, String> + Send + Sync;

    /// The longest one replicate's session on the login may run.
    pub const LOGIN_SESSION: std::time::Duration =
        std::time::Duration::from_secs(kordlet_types::model_call::LOGIN_REPLAY_SESSION_S);

    fn now_us() -> i64 {
        kordlet_types::Clock::now(&kordlet_proc::clock::SystemClock).0
    }

    fn fresh_nonce() -> String {
        let mut bytes = [0u8; 16];
        kordlet_types::Entropy::fill(&mut kordlet_secrets::sign::OsEntropy, &mut bytes);
        hex::encode(bytes)
    }

    fn private_dir(path: &Path) -> Result<(), String> {
        std::fs::create_dir_all(path).map_err(|_| "a replay directory could not be made".to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| "a replay directory could not be made private".to_string())?;
        }
        Ok(())
    }

    /// The session profile of `spec`: the replay profile of its workspace with its own temporary directory, denying
    /// what the runner's profile denies and every place in `must_deny`.
    pub fn session_profile(spec: &SessionSpec, temp: &Path, must_deny: &[PathBuf]) -> SandboxProfile {
        let mut profile = SandboxProfile::replay(&spec.workspace).with_temp(temp);
        let mut seen: BTreeSet<PathBuf> = profile.deny_paths.iter().cloned().collect();
        for d in spec.profile.deny_paths.iter().chain(must_deny) {
            if seen.insert(d.clone()) {
                profile = profile.deny(d.clone());
            }
        }
        profile
    }

    /// The runner's dependencies for one replay job.
    struct Deps<'a> {
        job: &'a ReplayJob,
        link: &'a AttemptLink,
        comp: &'a Composition,
        lane: verifier_lane::Lane,
        cancel: &'a CancelToken,
        next: u32,
        /// Each replicate whose session ended, by its workspace, until that workspace's destruction is reported.
        ended: BTreeMap<PathBuf, u32>,
        /// The replicates whose destruction the controller took, by their workspace.
        destroyed: BTreeMap<PathBuf, u32>,
        /// The job's context, which sessions on the worker's own login run under.
        ctx: Option<&'a JobCtx>,
        /// On the login: why later replicates are not run (a usage limit), once one hit it.
        limited: Option<String>,
        /// On the login: each replicate's token usage, as the harness reported it.
        usage: Vec<Value>,
        /// The kit the arm's sessions run on (`AttemptLink::kit`).
        kit: &'a kordlet_kit::ResolvedKit,
        /// On the login: the harness version each replicate's session ran on, when it answered.
        versions: BTreeMap<u32, Option<String>>,
    }

    impl Deps<'_> {
        /// Reports every ended replicate whose workspace the runner has removed as destroyed. A report the controller
        /// refuses (it saw no turn of that replicate) is logged: that replicate gets no oracle.
        fn report_destroyed(&mut self) {
            let gone: Vec<PathBuf> = self
                .ended
                .keys()
                .filter(|w| std::fs::symlink_metadata(w).is_err())
                .cloned()
                .collect();
            for workspace in gone {
                let Some(replicate) = self.ended.remove(&workspace) else {
                    continue;
                };
                // Sent until the controller acknowledges it; a destruction report also ends a session whose end
                // report never got through.
                match self.link.report_end(replicate, true, self.cancel, END_FIRST_WAIT) {
                    Ok(()) => {
                        self.destroyed.insert(workspace, replicate);
                    }
                    Err(why) => {
                        tracing::warn!(target: "kordlet::replay", ?why, replicate,
                            "the destruction of a replay workspace could not be reported");
                    }
                }
            }
        }
    }

    impl Deps<'_> {
        /// One replicate's session on the worker's own harness login: its start journaled first (in order, one at a
        /// time, none once an oracle is out), the session run with the replay's kit and pinned model under the
        /// runner's denies and the worker's, then its patch taken under the replay profile. After a usage limit the
        /// later replicates are not run (each is a failed session, unscored).
        fn login_session(
            &mut self,
            spec: &SessionSpec,
            rspec: &ReplaySpec,
            login: &kordlet_worker::replay_session::LoginJob,
            slot: &Path,
            replicate: u32,
        ) -> Result<ReplayOutcome, String> {
            if let Some(why) = &self.limited {
                return Err(why.clone());
            }
            let run = self
                .comp
                .login_session
                .clone()
                .ok_or("this worker runs no replays on its login (it has not opted in to model calls)")?;
            let ctx = self.ctx.ok_or("the replay runs without its job's context")?;
            let git = GitState::take(&spec.workspace)?;
            self.link.started(replicate)?;
            let mut deny: Vec<PathBuf> = rspec.profile.deny_paths.clone();
            deny.extend(self.comp.must_deny.iter().cloned());
            let call = LoginReplay {
                workspace: spec.workspace.clone(),
                kit_dir: slot.join("kit"),
                brief: rspec.brief.clone(),
                harness: login.harness.clone(),
                model: spec.model.clone(),
                effort: login.effort.clone(),
                keep: rspec.profile.toolchain.clone(),
                session_kit: self.job.session_kit.clone(),
                deny,
                timeout: LOGIN_SESSION,
                title: format!("{}-r{replicate}", self.job.step_id),
            };
            let started = std::time::Instant::now();
            let outcome = run(&call, ctx);
            let _ = std::fs::remove_dir_all(&call.kit_dir);
            self.versions.insert(replicate, outcome.harness_version.clone());
            self.usage
                .push(json!({"replicate": replicate, "usage": Value::Object(outcome.usage.clone())}));
            if outcome.quota {
                self.limited = Some("a session on the login hit a usage limit: not run".into());
            }
            let mut out = ReplayOutcome {
                wall_s: started.elapsed().as_secs_f64(),
                failed: outcome.failed.clone(),
                ..ReplayOutcome::default()
            };
            if out.failed.is_none() {
                match (self.comp.login_patch)(rspec, &git, self.cancel) {
                    Ok(patch) => out.patch = patch,
                    Err(why) => out.failed = Some(why),
                }
            }
            Ok(out)
        }
    }

    impl ReplayDeps for Deps<'_> {
        fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
            // The previous replicates' workspaces are gone by now: the runner destroys each as its session ends.
            self.report_destroyed();
            let replicate = self.next;
            self.next += 1;
            let slot = spec.workspace.parent().ok_or("the workspace has no slot")?;
            let temp = slot.join("session-tmp");
            private_dir(&temp)?;
            // The arm's kit, rendered into the session's task as a card's implementation step gets it: the kit's
            // implement template (and, where no provider surface installs the kit, its always-on text).
            let brief = match &self.job.login {
                None => kordlet_worker::kit_surface::replay_brief(self.kit, &spec.brief)?,
                Some(_) => kordlet_worker::kit_surface::replay_task(self.kit, &spec.brief)?,
            };
            let rspec = ReplaySpec {
                workspace: spec.workspace.clone(),
                brief,
                base_commit: spec.base_commit.clone(),
                wire: self.job.wire,
                model: spec.model.clone(),
                max_tokens: self.job.max_tokens,
                turn_timeout: self.job.turn_timeout,
                profile: session_profile(spec, &temp, &self.comp.must_deny),
                must_deny: self.comp.must_deny.clone(),
            };
            let out = match &self.job.login {
                None => (self.comp.session)(&rspec, Arc::new(self.link.relay(replicate)), self.cancel),
                Some(login) => match self.login_session(spec, &rspec, login, slot, replicate) {
                    Ok(out) => out,
                    Err(why) => {
                        let _ = std::fs::remove_dir_all(&temp);
                        return Err(why);
                    }
                },
            };
            let _ = std::fs::remove_dir_all(&temp);
            // Said at once: the controller ends the custody session and refuses any further turn of this replicate. A
            // session that never took a turn is refused here, and gets no oracle.
            // Sent until the controller acknowledges it. A session the controller saw no turn of is refused: it gets
            // no oracle. One never acknowledged stays to be reported with its workspace's destruction, which ends it
            // too.
            match self.link.report_end(replicate, false, self.cancel, END_FIRST_WAIT) {
                Ok(()) | Err(EndReport::Unacknowledged) => {
                    self.ended.insert(spec.workspace.clone(), replicate);
                }
                Err(EndReport::Refused(why)) => {
                    tracing::warn!(target: "kordlet::replay", %why, replicate,
                        "the end of a replay session was refused");
                }
            }
            Ok(SessionOutcome {
                label: spec.label.clone(),
                patch: out.patch,
                // What the custody process reported with the last turn; the controller answers the settled cost.
                cost_usd: out.reported_cost_usd,
                wall_s: out.wall_s,
                violations: out.violations,
                failed: out.failed,
                model_version: None,
            })
        }

        fn verify(&mut self, _: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
            if std::fs::symlink_metadata(&input.candidate_sandbox).is_ok() {
                return Err("the candidate's workspace still exists".into());
            }
            // The runner verifies only once every session has ended: every destruction is reported first.
            self.report_destroyed();
            let replicate = *self
                .destroyed
                .get(&input.candidate_sandbox)
                .ok_or("the controller took no report of this replicate's end")?;
            let oracle = self.link.oracle(replicate)?;
            let results = verifier_lane::verify(
                &self.lane,
                &input.candidate_sandbox,
                &input.base_repo,
                &input.patch,
                &oracle,
                &fresh_nonce(),
            )
            .map_err(|e| e.to_string())?;
            Ok(results
                .into_iter()
                .map(|(id, o)| {
                    let o = match o {
                        verifier_lane::CheckOutcome::Pass => CheckOutcome::Pass,
                        verifier_lane::CheckOutcome::Fail => CheckOutcome::Fail,
                        verifier_lane::CheckOutcome::Unscored => CheckOutcome::Unscored,
                    };
                    (id, o)
                })
                .collect())
        }
    }

    impl RunReplay for Composition {
        fn run(
            &self,
            job: &ReplayJob,
            case: &SessionCase,
            link: &AttemptLink,
            cancel: &CancelToken,
        ) -> Result<Value, String> {
            self.replay(job, case, link, cancel, None)
        }

        fn run_in(
            &self,
            job: &ReplayJob,
            case: &SessionCase,
            link: &AttemptLink,
            cancel: &CancelToken,
            ctx: &JobCtx,
        ) -> Result<Value, String> {
            self.replay(job, case, link, cancel, Some(ctx))
        }
    }

    /// The repository a project's replays are built from: its configured root, or else the worker's clone of the
    /// managed project under `managed_root` (a plain project id naming a git checkout there).
    pub fn replay_root(
        roots: &BTreeMap<String, PathBuf>,
        managed_root: Option<&Path>,
        project: &str,
    ) -> Option<PathBuf> {
        if let Some(root) = roots.get(project) {
            return Some(root.clone());
        }
        // The worker's own identifier rule, and real folders only: neither the root nor the clone may be a link.
        let managed_root = managed_root?;
        let clone = managed_root.join(project);
        let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        (kordlet_worker::config::identifier_ok(project)
            && real_dir(managed_root)
            && real_dir(&clone)
            && real_dir(&clone.join(".git")))
        .then_some(clone)
    }

    impl Composition {
        /// The repository a project's replays are built from: its configured root, or else the worker's clone of the
        /// managed project (a plain project id naming a git checkout under the managed root).
        fn root_of(&self, project: &str) -> Option<PathBuf> {
            replay_root(&self.roots, self.managed_root.as_deref(), project)
        }

        fn replay(
            &self,
            job: &ReplayJob,
            case: &SessionCase,
            link: &AttemptLink,
            cancel: &CancelToken,
            ctx: Option<&JobCtx>,
        ) -> Result<Value, String> {
            let _one = self.one_at_a_time.lock().unwrap_or_else(|p| p.into_inner());
            let mirror = self
                .root_of(&job.project)
                .ok_or("the worker does not enroll the replay's project")?;
            let work_root = self.settings.work_root.join(&job.step_id);
            if std::fs::symlink_metadata(&work_root).is_ok() {
                return Err("the replay's directory is not fresh".into());
            }
            // The arm's kit, fetched for this lease and checked against the hash the controller named.
            let kit = link.kit(job.session_kit.as_deref())?;
            private_dir(&self.settings.work_root)?;
            private_dir(&work_root)?;
            private_dir(&self.settings.lane_dir)?;
            let env = ReplayEnv {
                mirror,
                checkouts: self.must_deny.clone(),
                lane_dir: self.settings.lane_dir.clone(),
                eval_dir: self.state_dir.clone(),
                work_root: work_root.clone(),
                provider_hosts: Vec::new(),
                judge: "oracle".into(),
                model: Some(job.model.clone()),
            };
            let node = NodeFacts {
                node_id: self.worker_id.clone(),
                os: std::env::consts::OS.to_string(),
                egress_enforced: self.attester.egress_enforced(),
                canary_fresh: kordlet_worker::canary::admits(self.attester.canary().as_ref(), now_us()).is_ok(),
            };
            let replay_case = ReplayCase {
                case_id: case.case_id.clone(),
                card_id: String::new(),
                project: job.project.clone(),
                base_commit: case.base_commit.clone(),
                accepted_commit: case.accepted_commit.clone(),
                brief: case.brief.clone(),
                base_time_us: case.base_time_us,
            };
            let mut deps = Deps {
                job,
                link,
                comp: self,
                lane: verifier_lane::Lane {
                    git: Git::new(&self.settings.lane_dir.join("git-state")),
                    runner: self.lane_runner.clone(),
                    work_root: self.settings.lane_dir.join("checks"),
                    canary: self.attester.canary(),
                },
                cancel,
                next: 0,
                ended: BTreeMap::new(),
                destroyed: BTreeMap::new(),
                ctx,
                limited: None,
                usage: Vec::new(),
                kit: &kit,
                versions: BTreeMap::new(),
            };
            let ran = runner::replay(&replay_case, &job.kit_hash, job.replicates, &node, &env, &mut deps);
            deps.report_destroyed();
            let _ = std::fs::remove_dir_all(&work_root);
            let (limited, usage) = (deps.limited.take(), std::mem::take(&mut deps.usage));
            let versions = std::mem::take(&mut deps.versions);
            let effort = job.login.as_ref().map(|l| l.effort.clone());
            let run = ran.map_err(|e| e.to_string())?;
            let records: Vec<Value> = run
                .records
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    // What the arms are compared under: this worker, the session kit, the model and effort, and the
                    // harness version the session ran on (the eval role refuses a case whose arms differ in any).
                    let version = versions.get(&(i as u32)).cloned().flatten();
                    json!({"case_id": r.case_id, "replicate": i, "oracle_passed": r.oracle_passed,
                        "findings": r.findings, "reported_cost_usd": r.cost_usd, "cost_usd": r.cost_usd,
                        "wall_s": r.wall_s, "violations": r.violations, "judge": r.judge,
                        "model_version": r.model_version, "worker_id": self.worker_id, "model": job.model,
                        "effort": effort, "harness_version": version})
                })
                .collect();
            let mut data =
                json!({"records": records, "skipped_sessions": run.skipped_sessions, "kit_hash": job.kit_hash});
            if job.login.is_some() {
                // On the login: what the subscription spent in tokens (never dollars), and a usage limit, which backs
                // every call and replay on the login off (`kordlet_domain::model_call::after_failure`).
                data["cost_basis"] = json!("subscription");
                data["login_usage"] = Value::Array(usage);
                if let Some(why) = limited {
                    data["failure"] = json!({"category": "quota", "message": why});
                }
            }
            Ok(data)
        }
    }
}
#[cfg(test)]
mod evidence_retry_tests {
    use super::*;
    use kordlet_worker::v1_client::ControllerError;
    use serde_json::json;

    // WORKTREE-CLEANUP-01: the cleanup asks about its runs in heartbeats of at most 200 runs each, carrying the usual
    // heartbeat fields; it reads only the states it asked about and knows. A failed heartbeat or an older controller's
    // reply (no `runs`) is no answer at all, and the pass then removes nothing.
    #[test]
    fn the_cleanup_asks_the_controller_about_its_runs_in_bounded_heartbeats() {
        use kordlet_targets::worktree::retention::RunState;
        let runs: Vec<String> = (0..250).map(|n| format!("run-{n:03}")).collect();
        let mut fields = serde_json::Map::new();
        fields.insert("project_enrollment".into(), json!({"demo": {}}));
        let asked = std::sync::Mutex::new(Vec::new());
        let states = ask_run_states(&runs, fields.clone(), |body| {
            let chunk: Vec<String> = serde_json::from_value(body["runs_asked"].clone()).unwrap();
            assert_eq!(body["project_enrollment"], json!({"demo": {}}));
            asked.lock().unwrap().push(chunk.len());
            if chunk[0] == "run-200" {
                return Err("controller unreachable".into());
            }
            Ok(json!({"ok": true, "runs": {
                "run-000": "ended", "run-001": "active", "run-002": "unknown", "run-003": "mystery", "run-999": "ended"
            }}))
        });
        assert_eq!(*asked.lock().unwrap(), [200, 50]);
        assert!(states.is_none(), "one heartbeat failed: no answer, nothing is removed");
        let answer = |_: &Value| -> Result<Value, String> {
            Ok(json!({"ok": true, "runs": {
                "run-000": "ended", "run-001": "active", "run-002": "unknown", "run-003": "mystery", "run-999": "ended"
            }}))
        };
        let states = ask_run_states(&runs, fields.clone(), answer).unwrap();
        assert_eq!(
            states.into_iter().collect::<Vec<_>>(),
            [
                ("run-000".to_string(), RunState::Ended),
                ("run-001".to_string(), RunState::Active),
                ("run-002".to_string(), RunState::Unknown),
            ]
        );
        let older = ask_run_states(&runs[..3], fields.clone(), |_| Ok(json!({"ok": true})));
        assert!(older.is_none(), "an older controller's reply is no answer");
        let nothing = ask_run_states(&[], fields, |_| -> Result<Value, String> { panic!("nothing to ask") });
        assert_eq!(nothing, Some(Default::default()));
    }

    // REVIEW-FIXES-02: the retention pass's report reached nothing the owner sees; a branch that cannot be published
    // kept its worktree under the floor with `capacity.disk_low` and no word why. Each part is now a logged line.
    #[test]
    fn a_retention_pass_names_unpublished_and_bundled_branches_and_why_the_disk_stays_low() {
        assert!(gc_notices(&GcReport::default()).is_empty());
        let report = GcReport {
            disk_low: Some("capacity.disk_low: 100 MiB free, floor 200 MiB".into()),
            unpublished: vec!["codex/swarm-w-a".into(), "codex/swarm-w-a".into()],
            bundled: vec![(
                "codex/swarm-w-b".into(),
                PathBuf::from("/s/unpublished-branches/p/b.bundle"),
            )],
            ..GcReport::default()
        };
        let notices = gc_notices(&report);
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(notices[0].starts_with("capacity.disk_low: 100 MiB free") && notices[0].contains("1 attempt branch"));
        assert!(notices[1].ends_with(": codex/swarm-w-a"), "{notices:?}");
        assert!(notices[2].contains("codex/swarm-w-b") && notices[2].contains("/s/unpublished-branches/p/b.bundle"));
    }

    // REVIEW-FIXES-03 (Medium 1): unpublished and bundled attempt branches reached only the log. The ten-minute pass
    // now leaves their counts and first names for every link beat (`worktrees`), and nothing when all is published.
    #[test]
    fn a_retention_pass_leaves_unpublished_and_bundled_branches_for_the_beat() {
        assert_eq!(worktree_telemetry(&GcReport::default()), None);
        let report = GcReport {
            unpublished: vec!["codex/swarm-w-a".into(), "codex/swarm-w-a".into()],
            bundled: (0..5)
                .map(|i| (format!("codex/swarm-w-b{i}"), PathBuf::from("/s/b.bundle")))
                .collect(),
            ..GcReport::default()
        };
        let t = worktree_telemetry(&report).unwrap();
        assert_eq!(t["unpublished"], 1);
        assert_eq!(t["bundled"], 5);
        assert_eq!(t["disk_low"], false);
        assert_eq!(t["unpublished_branches"], json!(["codex/swarm-w-a"]));
        assert_eq!(t["bundled_branches"].as_array().unwrap().len(), TELEMETRY_BRANCHES);
        assert!(!t.to_string().contains("/s/"), "paths stay in the log");
        assert!(t.to_string().len() <= kordlet_worker::governor::WORKTREES_BUDGET);
        let machine =
            kordlet_worker::governor::Machine::new(Box::new(kordlet_worker::governor::Gauges::calm), Box::new(|| None));
        machine.note_worktrees(Some(t.clone()));
        assert_eq!(machine.worktrees_report(), Some(t));
        // Over the budget, only the counts stay.
        machine.note_worktrees(Some(
            json!({"unpublished": 9, "unpublished_branches": ["x".repeat(600)]}),
        ));
        assert_eq!(machine.worktrees_report(), Some(json!({"unpublished": 9})));
    }

    // REVIEW-FIXES-03 (Medium 2): the route attester ends a route's refusals when its CLI's login file changes; the stamp
    // is the file's time and size, from the directory the CLI reads, and nothing for a CLI without such a file.
    #[test]
    fn a_login_file_stamp_follows_the_cli_directory_and_changes_with_the_file() {
        let home = tempfile::tempdir().unwrap();
        let codex = tempfile::tempdir().unwrap();
        let codex_home = codex.path().to_string_lossy().into_owned();
        let env = move |name: &str| (name == "CODEX_HOME").then(|| codex_home.clone());
        assert_eq!(credential_stamp("codex", &env, Some(home.path())), None);
        assert_eq!(credential_stamp("claude", &env, Some(home.path())), None);
        std::fs::write(codex.path().join("auth.json"), "{}").unwrap();
        let first = credential_stamp("codex", &env, Some(home.path())).unwrap();
        assert!(first.ends_with(":2"), "{first}");
        std::fs::write(codex.path().join("auth.json"), "{\"a\":1}").unwrap();
        assert_ne!(credential_stamp("codex", &env, Some(home.path())).unwrap(), first);
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude/.credentials.json"), "{}").unwrap();
        assert!(credential_stamp("claude", &env, Some(home.path())).is_some());
        assert_eq!(credential_stamp("paseo", &env, Some(home.path())), None);
        assert_eq!(credential_stamp("claude", &|_| Some("relative".into()), None), None);
    }

    // QUOTA-IDLE-01: an idle worker reads its accounts as v1's telemetry thread does, unless `usage.enabled` is off;
    // a Codex reader that cannot start is a fixed reason, and Claude without a configured reader says so.
    #[test]
    fn an_idle_worker_reads_its_enrolled_accounts_unless_usage_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let config = |usage: Value| -> WorkerConfig {
            serde_json::from_value(serde_json::json!({"id": "worker-1", "machine": "host-a",
                "controller": "http://127.0.0.1:1", "token_file": dir.path().join("token"),
                "state_dir": dir.path(), "usage": usage}))
            .unwrap()
        };
        assert!(account_telemetry_enabled(&config(Value::Null)));
        assert!(account_telemetry_enabled(&config(serde_json::json!({"enabled": true}))));
        assert!(!account_telemetry_enabled(&config(
            serde_json::json!({"enabled": false})
        )));
        let mut harnesses = std::collections::BTreeMap::new();
        let missing = dir.path().join("no-such-codex");
        harnesses.insert("codex".to_string(), serde_json::json!({"binary": missing}));
        harnesses.insert("claude".to_string(), serde_json::json!({}));
        let observations = read_accounts(&harnesses, dir.path());
        let reasons: Vec<(&str, &str)> = observations
            .iter()
            .map(|o| (o["provider"].as_str().unwrap(), o["reason"].as_str().unwrap()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("codex", "account_reader_unavailable"),
                ("claude", "no_supported_account_reader_configured")
            ]
        );
    }

    // LEASE-01: a job holds the hub link for as long as it runs on a project with a hub resource, and a running job's
    // lease heartbeat reads the hub's status through the heartbeat fields on the v1 path. The read answers with what it
    // last saw while the link is held, instead of waiting for the job to end (which lost every lease over 90 s).
    #[test]
    fn a_held_hub_link_is_read_from_what_was_last_seen_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let link = Arc::new(std::sync::Mutex::new(HubLink::new(
            serde_json::json!({}),
            dir.path(),
            "worker-1",
        )));
        let seen = Arc::new(std::sync::Mutex::new(None));
        let (status, ready) = live::read_hub(&link, &seen);
        assert_eq!(status["reason"], "not_registered");
        assert!(!ready);
        assert_eq!(
            seen.lock().unwrap().clone(),
            Some((status, ready)),
            "a free link's values are kept"
        );
        let last = (serde_json::json!({"availability": "available"}), true);
        *seen.lock().unwrap() = Some(last.clone());
        let held = link.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let (link, seen) = (link.clone(), seen.clone());
            std::thread::spawn(move || tx.send(live::read_hub(&link, &seen)).unwrap());
        }
        let answered = rx.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert_eq!(answered.expect("answered while the link was held"), last);
    }

    // A worker reports the models its own Codex cache lists, cut to what the controller keeps; nothing when neither
    // Codex nor Paseo runs there or the cache cannot be read safely.
    #[test]
    fn a_worker_reports_its_own_codex_models_only_when_it_can_read_them() {
        use std::collections::BTreeMap;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/models_cache.json"),
            serde_json::json!({"fetched_at": "2026-11-19T00:00:00Z", "client_version": "1.2.3", "models": [
                {"slug": "gpt-next", "display_name": "GPT Next", "base_instructions": "long text",
                    "supported_reasoning_levels": [{"effort": "high", "description": "x"}],
                    "default_reasoning_level": "high", "visibility": "list"},
                {"slug": "m".repeat(161), "display_name": 7}]})
            .to_string(),
        )
        .unwrap();
        let no_env = |_: &str| None;
        let mut harnesses: BTreeMap<String, Value> = BTreeMap::new();
        assert_eq!(live::codex_model_report(&harnesses, &no_env, Some(&home)), Value::Null);
        harnesses.insert("paseo".into(), serde_json::json!({"provider": "claude"}));
        let report = live::codex_model_report(&harnesses, &no_env, Some(&home));
        assert_eq!(
            report,
            serde_json::json!({"fetched_at": "2026-11-19T00:00:00Z", "models": [{"slug": "gpt-next",
                "display_name": "GPT Next", "supported_reasoning_levels": [{"effort": "high"}],
                "default_reasoning_level": "high", "visibility": "list"},
                {"slug": null, "display_name": null, "supported_reasoning_levels": [],
                "default_reasoning_level": null, "visibility": null}]}),
            "only short strings are sent"
        );
        assert!(
            kordlet_domain::exec_settings::clean_machine_catalog(Some(&report)).is_some(),
            "the controller keeps what the worker sends"
        );
        harnesses.insert("paseo".into(), serde_json::json!({"enabled": false}));
        assert_eq!(live::codex_model_report(&harnesses, &no_env, Some(&home)), Value::Null);
        harnesses.insert("codex".into(), serde_json::json!({}));
        let elsewhere = dir.path().join("codex-home");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let env_home = elsewhere.to_string_lossy().into_owned();
        let env = move |name: &str| (name == "CODEX_HOME").then(|| env_home.clone());
        assert_eq!(
            live::codex_model_report(&harnesses, &env, Some(&home)),
            Value::Null,
            "CODEX_HOME comes first, and has no cache"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                home.join(".codex/models_cache.json"),
                elsewhere.join("models_cache.json"),
            )
            .unwrap();
            assert_eq!(
                live::codex_model_report(&harnesses, &env, Some(&home)),
                Value::Null,
                "a symlinked cache is not read"
            );
        }
    }

    // The Paseo providers the owner may pick are the ones the Paseo driver knows.
    #[test]
    fn the_paseo_providers_the_owner_may_pick_are_the_drivers() {
        let ids: Vec<&str> = kordlet_exec::registry::PASEO_PROVIDERS.iter().map(|p| p.id).collect();
        assert_eq!(ids, kordlet_domain::exec_settings::PASEO_PROVIDER_IDS);
    }

    // Every later registration (a managed project's sync, a hub change) sends the capacity the run loop registered:
    // the link's slots, or 1 after a fallback. It sent capacity 1 before, so a link v2 worker with four slots was
    // held at one by the controller from its first project sync on (live, 2026-11-18).
    #[test]
    fn a_later_registration_keeps_the_capacity_the_run_loop_registered() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let registered = AtomicUsize::new(1);
        assert_eq!(live::sent_capacity(&registered), 1);
        registered.store(4, Ordering::SeqCst);
        assert_eq!(live::sent_capacity(&registered), 4);
        registered.store(0, Ordering::SeqCst);
        assert_eq!(live::sent_capacity(&registered), 1);
        registered.store(99, Ordering::SeqCst);
        assert_eq!(live::sent_capacity(&registered), kordlet_worker::run_loop::MAX_CAPACITY);
    }

    // A hub that came back through any call, or an advertisement the controller did not take, is advertised again
    // until the controller holds the worker's real readiness; a failed try waits a minute.
    #[test]
    fn a_hub_readiness_the_controller_does_not_hold_is_advertised_again() {
        use std::time::Duration;
        let due = live::hub_readvertise_due;
        assert!(due(true, Some(true), true, Some(Duration::ZERO)));
        assert!(due(false, Some(false), true, None));
        assert!(due(false, None, false, None));
        assert!(due(false, Some(false), true, Some(Duration::from_secs(61))));
        assert!(!due(false, Some(false), true, Some(Duration::from_secs(5))));
        assert!(!due(false, Some(true), true, None));
        assert!(!due(false, Some(false), false, Some(Duration::from_secs(600))));
        assert!(live::advertised_ready(
            &serde_json::json!({"capabilities": ["hub-ready"]})
        ));
        assert!(!live::advertised_ready(
            &serde_json::json!({"capabilities": ["hub-unavailable"]})
        ));
        assert!(!live::advertised_ready(&serde_json::json!({})));
    }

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

/// P7-03, P7-04: a candidate replay end to end against fakes, through the real controller, its API and the worker's
/// composition: the eval role queues it with its hidden case and oracle; an attested worker claims it, gets the case
/// the session needs, runs the session with its model turns relayed to a scripted custody process, reports the
/// session's end and its workspace's destruction, and only then gets the oracle, which the verifier lane runs in a
/// fresh directory; the records come back to the eval role. The session runs unsandboxed here (the sandbox has its
/// own tests): what is under test is the order and the routes.
#[cfg(all(test, unix))]
mod replay_e2e_tests {
    use std::net::SocketAddr;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
    use kordlet_api::state::{ApiConfig, AppState, ModelTurns, Services};
    use kordlet_domain::View as _;
    use kordlet_domain::entities::run::V1Entity as _;
    use kordlet_net::NetPolicy;
    use kordlet_secrets::Secret;
    use kordlet_types::link::AttemptRef;
    use kordlet_worker::link::{HttpLink, LinkTransport};
    use kordlet_worker::replay_session::{AttemptLink, ReplayJob, RunReplay};
    use serde_json::{Value, json};

    use super::replay::Composition;

    const TOKEN: &str = "worker-1-token-of-the-replay-test-0123456789";

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The custody process's answer to a turn calling `tool` with `args`.
    fn call(tool: &str, args: Value) -> Value {
        json!({"ok": true, "usage": {"requests": 1, "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.002},
            "response": {"choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": tool, "arguments": args.to_string()}}]}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}}})
    }

    type Turns = Arc<Mutex<Vec<(AttemptRef, Value)>>>;

    /// The guardrail and implementation prompt the test variant adds: what an arm on it must be given.
    const GUARDRAIL: &str = "- [G-7] Run the project's check before finishing.\n";
    const IMPLEMENT: &str = "{{task}}\n\nName the check that proves the change.\n";

    /// Puts an L3 variant of project `demo` with a guardrail and an implementation prompt into the controller's content
    /// store over the eval channel (as the eval role puts a candidate); answers its hash.
    fn put_variant(handle: &kordlet_controller::Handle, rt: &tokio::runtime::Runtime) -> String {
        use kordlet_kit::format::{KitFile, KitTree};
        let mut files = serde_json::Map::new();
        files.insert(
            "kit.toml".into(),
            json!(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = {}\n",
                "a".repeat(64),
                GUARDRAIL.chars().count()
            )),
        );
        files.insert("guardrails.md".into(), json!(GUARDRAIL));
        files.insert("prompts/code-change/implement.md".into(), json!(IMPLEMENT));
        let mut tree = KitTree::new();
        for (path, text) in &files {
            tree.insert(path.clone(), KitFile::text(text.as_str().unwrap()));
        }
        let variant = kordlet_kit::hash::tree_hash(&tree);
        let put = kordlet_controller::admin_sock::handle_eval_request(
            handle,
            rt.handle(),
            &json!({"op": "kit-put", "scope": "project:demo", "variant": variant, "files": files}),
        );
        assert_eq!(put["ok"], true, "{put}");
        variant
    }

    #[test]
    fn a_candidate_replay_runs_from_queue_to_result_with_the_oracle_only_after_the_workspace_is_gone() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // The project: the base commit, and the accepted one that fixed it and added its test.
        let project = tempfile::tempdir().unwrap();
        git(project.path(), &["init", "-q"]);
        std::fs::write(project.path().join("lib.txt"), "one\n").unwrap();
        git(project.path(), &["add", "-A"]);
        git(project.path(), &["commit", "-q", "-m", "base"]);
        let base = git(project.path(), &["rev-parse", "HEAD"]);
        std::fs::write(project.path().join("lib.txt"), "two\n").unwrap();
        std::fs::create_dir_all(project.path().join("tests")).unwrap();
        let check = "grep -q two lib.txt\n";
        std::fs::write(project.path().join("tests/check.sh"), check).unwrap();
        git(project.path(), &["add", "-A"]);
        git(project.path(), &["commit", "-q", "-m", "accepted"]);
        let accepted = git(project.path(), &["rev-parse", "HEAD"]);

        // The controller and its API, with a scripted custody process behind the model-turn relay.
        let data = tempfile::tempdir().unwrap();
        let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let mut opts = kordlet_journal::OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = kordlet_journal::Journal::open(data.path(), opts).unwrap();
        // The controller's record of the host owner's login uid: never the worker's.
        let owners = kordlet_domain::entities::settings::Setting::new(
            kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS,
            json!({"worker-1": kordlet_proc::peer::current_uid() + 1}),
        )
        .to_doc(kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS, 1);
        rt.block_on(journal.writer().submit(move |tx| tx.put_entity(&owners)))
            .unwrap();
        let mut flags = kordlet_types::Flags::none();
        flags.set(kordlet_types::Flag::LinkV2, true);
        let config = kordlet_controller::Config {
            flags,
            domain: kordlet_domain::config::Config::from_v1(
                &json!({"projects": {"demo": {"allowed_harnesses": ["codex"], "max_attempts": 2}}}),
            ),
            ..kordlet_controller::Config::default()
        };
        let turns: Turns = Arc::default();
        let answers = Arc::new(Mutex::new(vec![
            call("edit", json!({"path": "lib.txt", "old": "one", "new": "two"})),
            call("finish", json!({"summary": "fixed"})),
            call("edit", json!({"path": "lib.txt", "old": "one", "new": "two"})),
            call("finish", json!({"summary": "fixed again"})),
        ]));
        let (base_url, handle) = {
            let _in = rt.enter();
            let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
            let settings = AuthSettings::new(&AuthConfig {
                rp_id: "example.com".into(),
                origin: "https://app.example.com".into(),
                ..AuthConfig::default()
            })
            .unwrap();
            let tokens = Tokens {
                admin: None,
                workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
                brains: Vec::new(),
            };
            let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
            let (seen, answers) = (turns.clone(), answers.clone());
            let relay = ModelTurns::new(
                Arc::new(move |attempt: &AttemptRef, _: u32, body: &Value, _: Duration| {
                    seen.lock().unwrap().push((attempt.clone(), body.clone()));
                    let mut answers = answers.lock().unwrap();
                    if answers.is_empty() {
                        return Err("no more answers".into());
                    }
                    Ok(answers.remove(0))
                }),
                Duration::from_secs(30),
            );
            let state = AppState {
                controller: handle.clone(),
                journal: journal.clone(),
                auth,
                cfg: Arc::new(ApiConfig::default()),
                v1_classify: None,
                services: Arc::new(Services {
                    model_turns: Some(relay),
                    ..Default::default()
                }),
            };
            let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
            let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            let addr = public.local_addr().unwrap();
            let listeners = kordlet_api::server::Listeners { public, worker: None };
            rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
            (format!("http://{addr}"), handle)
        };
        let now = clock.now().0;
        let isolated = kordlet_secrets::custody::CustodyCheck {
            isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
            reason: None,
        };
        kordlet_controller::release::record_custody(&journal, isolated, kordlet_types::TsUs(now)).unwrap();

        // The eval role queues the replay with its hidden case and oracle, on a variant with a guardrail.
        let variant = put_variant(&handle, &rt);
        let replay = json!({"project": "demo", "kit_hash": variant, "kit_scope": "project:demo", "replicates": 2,
            "case": {"case_id": "case-hidden-7", "card_id": "card-7", "base_commit": base,
                "accepted_commit": accepted, "brief": "Change one to two in lib.txt.", "base_time_us": 5},
            "oracle": {"files": [{"path": "tests/check.sh", "hex": hex::encode(check)}],
                "checks": [{"name": "fixed", "argv": ["/bin/sh", "tests/check.sh"]}]},
            "model": {"wire": "openai", "model": "small", "max_tokens": 4096, "turn_timeout_s": 60},
            "terms": {"provider": "p", "models": ["small"], "spend_cap_usd": 1.0}});
        let queued = kordlet_controller::admin_sock::handle_eval_request(
            &handle,
            rt.handle(),
            &json!({"op": "queue-replay", "replay": replay}),
        );
        assert_eq!(queued["ok"], true, "{queued}");
        let job_id = queued["job_id"].as_str().unwrap().to_string();

        // An attested worker registers, beats and claims it.
        let grant = kordlet_testkit::sut::test_grant();
        let http: Arc<dyn LinkTransport> =
            Arc::new(HttpLink::new(grant, &base_url, TOKEN.into(), true, None, rt.handle().clone()).unwrap());
        let os = std::env::consts::OS;
        http.post(
            "/api/v1/workers/register",
            &json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
                "capacity": 1, "version": "release-a", "capabilities": [format!("os:{os}")]}),
        )
        .unwrap();
        let attester = kordlet_worker::run_loop::ReplayAttester::new(
            Box::new(|| true),
            Box::new(kordlet_worker::canary::run),
            Box::new(|| true),
        );
        attester.refresh(now);
        http.post(
            "/api/v2/workers/worker-1/beat",
            &json!({"boot": 1, "sequence": 1, "free_slots": 1, "telemetry": {"replay": attester.telemetry()},
                "held": []}),
        )
        .unwrap();
        let claimed = http.post("/api/v1/workers/worker-1/claim", &json!({})).unwrap();
        let spec = claimed["job"].clone();
        assert_eq!(spec["id"], job_id.as_str(), "{claimed}");
        assert!(
            !spec.to_string().contains("case-hidden-7"),
            "the step holds no case: {spec}"
        );
        let job = ReplayJob::from_spec(&spec).unwrap();
        let link = AttemptLink {
            transport: http.clone(),
            worker_id: "worker-1".into(),
            step_id: job.step_id.clone(),
            attempt: job.attempt,
            lease_token: spec["lease_token"].as_str().unwrap().to_string(),
        };
        // Before any session ended, the oracle is refused.
        assert!(link.oracle(0).is_err());
        let case = link.case().unwrap();
        assert_eq!(case.case_id, job_id, "named by the step");

        // The worker's composition runs it: the session, its end, the destruction, the oracle, the verifier.
        let state = tempfile::tempdir().unwrap();
        let replay_dirs = tempfile::tempdir().unwrap();
        let composition = Composition {
            worker_id: "worker-1".into(),
            settings: kordlet_worker::config::ReplaySettings {
                work_root: replay_dirs.path().join("work"),
                lane_dir: replay_dirs.path().join("lane"),
                host_enrollments: Vec::new(),
            },
            state_dir: state.path().to_path_buf(),
            roots: [("demo".to_string(), project.path().to_path_buf())].into(),
            managed_root: None,
            must_deny: vec![state.path().to_path_buf()],
            session: Arc::new(|spec, relay, cancel| {
                // The profile the production session would run under is the replay profile, confined.
                kordlet_worker::replay_session::confined(&spec.profile, &spec.workspace, &spec.must_deny)
                    .expect("the session's profile is confined");
                kordlet_worker::replay_session::run_with(spec, relay, Arc::new(kordlet_proc::run::SystemRunner), cancel)
            }),
            login_session: None,
            login_patch: Arc::new(|_, _, _| Err("no replay runs on the login here".into())),
            lane_runner: Arc::new(kordlet_proc::run::SystemRunner),
            attester: attester.clone(),
            one_at_a_time: Mutex::new(()),
        };
        let data = composition
            .run(&job, &case, &link, &kordlet_proc::CancelToken::new())
            .unwrap();
        let records = data["records"].as_array().unwrap();
        assert_eq!(records.len(), 2, "{data}");
        assert!(records.iter().all(|r| r["oracle_passed"] == true), "{data}");
        assert_eq!(
            (records[0]["replicate"].clone(), records[1]["replicate"].clone()),
            (json!(0), json!(1))
        );
        assert!(
            !replay_dirs.path().join("work").join(&job_id).exists(),
            "the replay's directory is gone"
        );
        // Every turn went to this attempt with no key; the oracle went out once.
        let seen = turns.lock().unwrap().clone();
        assert_eq!(seen.len(), 4);
        assert!(
            seen.iter()
                .all(|(a, b)| a.step_id == job_id && b["model"] == "small" && b.get("key").is_none())
        );
        // The arm's kit reached the session as a card's implementation step gets it: its implementation prompt and
        // its guardrail are in the task the session was given.
        let first = seen[0].1.to_string();
        assert!(
            first.contains("Name the check that proves the change") && first.contains("[G-7] Run the project"),
            "{first}"
        );
        assert!(
            link.oracle(0).is_err() && link.oracle(1).is_err(),
            "each oracle went out once"
        );
        // Both sessions ran before any oracle went out: the journaled marks say so, and no turn is taken now.
        let marks = kordlet_domain::command::system::GateMarks::of(
            &kordlet_domain::entities::run::V1Entity::to_v1(&handle.live().step(&job_id).unwrap()),
            job.attempt,
        );
        assert_eq!((marks.started.len(), marks.released.len()), (2, 2));
        assert!(marks.turn_allowed(1, 2).is_err());

        // The result goes back to the eval role.
        http.post(
            "/api/v1/workers/worker-1/complete",
            &json!({"job_id": job_id, "lease_token": link.lease_token, "result": {"ok": true,
                "summary": "Replayed 2 of 2 replicates.", "data": data}}),
        )
        .unwrap();
        let read = kordlet_controller::admin_sock::handle_eval_request(
            &handle,
            rt.handle(),
            &json!({"op": "replay-result", "job_id": job_id}),
        );
        assert_eq!(read["status"], "succeeded", "{read}");
        assert_eq!(read["records"][0]["oracle_passed"], true, "{read}");
        rt.block_on(handle.shutdown());
    }

    /// Every byte of the controller's journal files (the database and its write-ahead log), as text.
    fn journal_bytes(dir: &Path) -> String {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("journal") && entry.path().is_file() {
                all.extend(std::fs::read(entry.path()).unwrap());
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    }

    // MC-02: a candidate replay on an allowlisted worker's own Codex login, end to end through the real controller,
    // its API and the worker's composition, with a scripted login session: the eval role queues it with route
    // codex-login and no lease terms; the controller has no custody process at all, so nothing is leased; the worker
    // (a replay worker that is also a model-call worker) claims it, journals each replicate's start, runs the session
    // on its login with the pinned model and the replay's denies, takes the patch, reports the end and the
    // destruction, and only then gets the oracle. No model turn is relayed (the route refuses one), the result costs
    // nothing and is settled as subscription use, and the case's brief and id are nowhere in the journal in clear.
    #[test]
    fn a_replay_on_a_workers_login_runs_without_custody_and_keeps_its_case_out_of_the_journal() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let project = tempfile::tempdir().unwrap();
        git(project.path(), &["init", "-q"]);
        std::fs::write(project.path().join("lib.txt"), "one\n").unwrap();
        git(project.path(), &["add", "-A"]);
        git(project.path(), &["commit", "-q", "-m", "base"]);
        let base = git(project.path(), &["rev-parse", "HEAD"]);
        std::fs::write(project.path().join("lib.txt"), "two\n").unwrap();
        std::fs::create_dir_all(project.path().join("tests")).unwrap();
        let check = "grep -q two lib.txt\n";
        std::fs::write(project.path().join("tests/check.sh"), check).unwrap();
        git(project.path(), &["add", "-A"]);
        git(project.path(), &["commit", "-q", "-m", "accepted"]);
        let accepted = git(project.path(), &["rev-parse", "HEAD"]);

        let data = tempfile::tempdir().unwrap();
        let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let mut opts = kordlet_journal::OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = kordlet_journal::Journal::open(data.path(), opts).unwrap();
        let owners = kordlet_domain::entities::settings::Setting::new(
            kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS,
            json!({"worker-1": kordlet_proc::peer::current_uid() + 1}),
        )
        .to_doc(kordlet_domain::sched::eligible::REPLAY_OWNER_UIDS, 1);
        rt.block_on(journal.writer().submit(move |tx| tx.put_entity(&owners)))
            .unwrap();
        let mut flags = kordlet_types::Flags::none();
        flags.set(kordlet_types::Flag::LinkV2, true);
        let config = kordlet_controller::Config {
            flags,
            domain: kordlet_domain::config::Config::from_v1(&json!({
                "projects": {"demo": {"allowed_harnesses": ["codex"], "max_attempts": 2}},
                "model_calls": {"workers": ["worker-1"], "controller_machine": "ctl-host",
                    "replay_max_per_hour": 4}})),
            ..kordlet_controller::Config::default()
        };
        // A relay that records any turn: none may reach it.
        let turns: Turns = Arc::default();
        let (base_url, handle) = {
            let _in = rt.enter();
            let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
            let settings = AuthSettings::new(&AuthConfig {
                rp_id: "example.com".into(),
                origin: "https://app.example.com".into(),
                ..AuthConfig::default()
            })
            .unwrap();
            let tokens = Tokens {
                admin: None,
                workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
                brains: Vec::new(),
            };
            let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
            let seen = turns.clone();
            let relay = ModelTurns::new(
                Arc::new(move |attempt: &AttemptRef, _: u32, body: &Value, _: Duration| {
                    seen.lock().unwrap().push((attempt.clone(), body.clone()));
                    Err("no turn is relayed for a replay on the login".into())
                }),
                Duration::from_secs(30),
            );
            let state = AppState {
                controller: handle.clone(),
                journal: journal.clone(),
                auth,
                cfg: Arc::new(ApiConfig::default()),
                v1_classify: None,
                services: Arc::new(Services {
                    model_turns: Some(relay),
                    ..Default::default()
                }),
            };
            let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
            let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            let addr = public.local_addr().unwrap();
            let listeners = kordlet_api::server::Listeners { public, worker: None };
            rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
            (format!("http://{addr}"), handle)
        };
        assert!(
            handle.service_state("fx_sessions").is_none(),
            "no custody process: nothing could lease a key"
        );
        let now = clock.now().0;
        let isolated = kordlet_secrets::custody::CustodyCheck {
            isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
            reason: None,
        };
        kordlet_controller::release::record_custody(&journal, isolated, kordlet_types::TsUs(now)).unwrap();

        // The eval role queues the replay on the login: no terms; the builtin kit needs no session kit.
        let brief = "Change one to two in lib.txt, the hidden brief 41.";
        let variant = put_variant(&handle, &rt);
        let replay = json!({"project": "demo", "kit_hash": variant, "kit_scope": "project:demo", "replicates": 2,
            "route": "codex-login",
            "case": {"case_id": "case-hidden-7", "card_id": "card-7", "base_commit": base,
                "accepted_commit": accepted, "brief": brief, "base_time_us": 5},
            "oracle": {"files": [{"path": "tests/check.sh", "hex": hex::encode(check)}],
                "checks": [{"name": "fixed", "argv": ["/bin/sh", "tests/check.sh"]}]},
            "model": {"harness": "codex", "model": "gpt-test", "effort": "medium"},
            "idempotency_key": "replay:gate:login-1"});
        let mut with_terms = replay.clone();
        with_terms["terms"] = json!({"provider": "p", "models": ["gpt-test"], "spend_cap_usd": 1.0});
        with_terms["idempotency_key"] = json!("replay:gate:login-terms");
        let refused = kordlet_controller::admin_sock::handle_eval_request(
            &handle,
            rt.handle(),
            &json!({"op": "queue-replay", "replay": with_terms}),
        );
        assert_eq!(refused["ok"], false, "a login replay carries no lease terms: {refused}");
        let queued = kordlet_controller::admin_sock::handle_eval_request(
            &handle,
            rt.handle(),
            &json!({"op": "queue-replay", "replay": replay}),
        );
        assert_eq!(queued["ok"], true, "{queued}");
        let job_id = queued["job_id"].as_str().unwrap().to_string();
        let step = handle.live().step(&job_id).unwrap().to_v1();
        assert_eq!(step["replay_job"]["route"], "codex-login", "{step}");
        assert!(step.get("replay_terms").is_none(), "no lease terms: {step}");
        assert_eq!(
            step["replay_job"]["model"],
            json!({"harness": "codex", "model": "gpt-test", "effort": "medium"})
        );
        // The replays' own cap counts both replicate sessions.
        let status = kordlet_domain::model_call::status(&*handle.live(), &handle.config().domain, handle.now());
        assert_eq!(status["replays"]["used"]["hour"], 2, "{status}");

        // A worker that is both an attested replay worker and an allowlisted, opted-in model-call worker claims it.
        let grant = kordlet_testkit::sut::test_grant();
        let http: Arc<dyn LinkTransport> =
            Arc::new(HttpLink::new(grant, &base_url, TOKEN.into(), true, None, rt.handle().clone()).unwrap());
        let os = std::env::consts::OS;
        http.post(
            "/api/v1/workers/register",
            &json!({"id": "worker-1", "machine": "host-b", "harnesses": ["codex"], "projects": ["demo"],
                "capacity": 1, "version": "release-a",
                "capabilities": [format!("os:{os}"), kordlet_types::model_call::CAPABILITY]}),
        )
        .unwrap();
        let attester = kordlet_worker::run_loop::ReplayAttester::new(
            Box::new(|| true),
            Box::new(kordlet_worker::canary::run),
            Box::new(|| true),
        );
        attester.refresh(now);
        // Wait for the controller's record of its own user and host, which model-call workers are compared with.
        for _ in 0..200 {
            if handle
                .live()
                .volatile(
                    kordlet_domain::model_call::HOST_KIND,
                    kordlet_domain::model_call::HOST_ID,
                    kordlet_domain::model_call::HOST_FACT,
                )
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        http.post(
            "/api/v2/workers/worker-1/beat",
            &json!({"boot": 1, "sequence": 1, "free_slots": 1,
                "telemetry": {"replay": attester.telemetry(),
                    "model_calls": {"uid": 4_000_001u64, "boot": "another-host-boot"}},
                "held": []}),
        )
        .unwrap();
        let claimed = http.post("/api/v1/workers/worker-1/claim", &json!({})).unwrap();
        let spec = claimed["job"].clone();
        assert_eq!(spec["id"], job_id.as_str(), "{claimed}");
        assert!(!spec.to_string().contains(brief) && !spec.to_string().contains("case-hidden-7"));
        let job = ReplayJob::from_spec(&spec).unwrap();
        let login = job.login.clone().expect("a replay on the login");
        assert_eq!((login.harness.as_str(), login.effort.as_str()), ("codex", "medium"));
        let session_kit = job.session_kit.clone().expect("the arm's kit is named");
        assert_eq!(job.model, "gpt-test");
        let link = AttemptLink {
            transport: http.clone(),
            worker_id: "worker-1".into(),
            step_id: job.step_id.clone(),
            attempt: job.attempt,
            lease_token: spec["lease_token"].as_str().unwrap().to_string(),
        };
        // No model turn of a replay on the login is relayed.
        let turn = http.post(
            &format!("/api/v2/workers/worker-1/attempts/{job_id}/model-turn"),
            &json!({"attempt": job.attempt, "lease_token": link.lease_token, "replicate": 0,
                "body": {"model": "gpt-test"}}),
        );
        assert!(turn.is_err(), "the model-turn route refuses it");
        let case = link.case().unwrap();

        let state = tempfile::tempdir().unwrap();
        let replay_dirs = tempfile::tempdir().unwrap();
        let mirror = project.path().to_path_buf();
        let calls: Arc<Mutex<Vec<kordlet_worker::execute::model_call::LoginReplay>>> = Arc::default();
        let (seen_calls, seen_mirror, seen_state) = (calls.clone(), mirror.clone(), state.path().to_path_buf());
        let journal_dir = data.path().to_path_buf();
        let composition = Composition {
            worker_id: "worker-1".into(),
            settings: kordlet_worker::config::ReplaySettings {
                work_root: replay_dirs.path().join("work"),
                lane_dir: replay_dirs.path().join("lane"),
                host_enrollments: Vec::new(),
            },
            state_dir: state.path().to_path_buf(),
            roots: [("demo".to_string(), mirror.clone())].into(),
            managed_root: None,
            must_deny: vec![state.path().to_path_buf()],
            session: Arc::new(|_, _, _| panic!("no API-loop session runs for a replay on the login")),
            login_session: Some(Arc::new(move |call, _ctx| {
                // The scripted login session: the case's brief reaches the session (and only it), the model is the
                // replay's, the mirror and the worker's state are denied, and it changes the workspace.
                assert!(
                    call.deny.contains(&seen_mirror) && call.deny.contains(&seen_state),
                    "{call:?}"
                );
                assert!(!journal_bytes(&journal_dir).contains("hidden brief 41"));
                std::fs::write(call.workspace.join("lib.txt"), "two\n").unwrap();
                seen_calls.lock().unwrap().push(call.clone());
                let mut usage = serde_json::Map::new();
                usage.insert("input_tokens".into(), json!(120));
                kordlet_worker::execute::model_call::LoginOutcome {
                    usage,
                    ..Default::default()
                }
            })),
            login_patch: Arc::new(|spec, git, cancel| {
                kordlet_worker::replay_session::take_patch(spec, git, Arc::new(kordlet_proc::run::SystemRunner), cancel)
            }),
            lane_runner: Arc::new(kordlet_proc::run::SystemRunner),
            attester: attester.clone(),
            one_at_a_time: Mutex::new(()),
        };
        let ctx = kordlet_worker::run_loop::JobCtx::detached(rt.handle().clone());
        let out = composition
            .run_in(&job, &case, &link, &kordlet_proc::CancelToken::new(), &ctx)
            .unwrap();
        let records = out["records"].as_array().unwrap();
        assert_eq!(records.len(), 2, "{out}");
        assert!(records.iter().all(|r| r["oracle_passed"] == true), "{out}");
        assert_eq!(out["cost_basis"], "subscription");
        assert_eq!(out["login_usage"][1]["usage"]["input_tokens"], 120, "{out}");
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|c| c.brief.starts_with(brief) && c.model == "gpt-test" && c.effort == "medium")
        );
        // The session is given the arm's kit: the task rendered from its implementation prompt, and the kit itself
        // (fetched and checked for this lease) to install, whose surface adds the guardrail.
        assert!(
            calls
                .iter()
                .all(|c| c.brief.contains("Name the check that proves the change")
                    && c.session_kit.as_deref() == Some(session_kit.as_str())
                    && c.harness == "codex")
        );
        assert!(
            calls.iter().all(|c| !c.title.contains("case-hidden-7")),
            "the session is named by the step"
        );
        assert!(turns.lock().unwrap().is_empty(), "no turn reached a relay");
        let marks = kordlet_domain::command::system::GateMarks::of(
            &kordlet_domain::entities::run::V1Entity::to_v1(&handle.live().step(&job_id).unwrap()),
            job.attempt,
        );
        assert_eq!(
            (marks.started.len(), marks.ended.len(), marks.released.len()),
            (2, 2, 2)
        );
        // Once an oracle is out, no replicate starts again.
        assert!(link.started(1).is_err());

        http.post(
            "/api/v1/workers/worker-1/complete",
            &json!({"job_id": job_id, "lease_token": link.lease_token, "result": {"ok": true,
                "summary": "Replayed 2 of 2 replicates.", "data": out}}),
        )
        .unwrap();
        let read = kordlet_controller::admin_sock::handle_eval_request(
            &handle,
            rt.handle(),
            &json!({"op": "replay-result", "job_id": job_id}),
        );
        assert_eq!(read["status"], "succeeded", "{read}");
        assert_eq!(read["records"][0]["cost_usd"], 0.0, "{read}");
        assert_eq!(read["settled"]["cost_basis"], "subscription", "{read}");
        assert_eq!(read["settled"]["cost_usd"], 0.0, "{read}");
        // The hidden case never reached the journal in clear: neither the brief nor the case id.
        let bytes = journal_bytes(data.path());
        assert!(!bytes.contains("hidden brief 41") && !bytes.contains("case-hidden-7"));
        rt.block_on(handle.shutdown());
    }
}

/// #17: a session's kit end to end through the real controller and its API: the route serves the kit of this worker's
/// leased attempt over the worker channel, the worker fetches it with its own link and installs it for the session
/// (its settings and skill in place, outside the worktree, named by the kit's arguments), and dropping the install
/// removes it. A kit of no attempt the worker holds is not served. The driver's side (the session gets the arguments
/// while the kit is in place, and nothing is left after) is `kordlet_worker::execute::agent`'s
/// `a_session_runs_on_its_kit_installed_for_it_alone_and_removed_after`.
#[cfg(all(test, unix))]
mod kit_e2e_tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
    use kordlet_api::state::{ApiConfig, AppState, Services};
    use kordlet_kit::format::{KitFile, KitTree, Layer};
    use kordlet_net::NetPolicy;
    use kordlet_secrets::Secret;
    use kordlet_types::{EntityDoc, LeaseState, TsUs};
    use kordlet_worker::link::HttpLink;
    use serde_json::json;

    const TOKEN: &str = "worker-1-token-of-the-kit-test-0123456789ab";

    fn doc(kind: &'static str, id: &str, body: serde_json::Value) -> EntityDoc {
        EntityDoc {
            kind: kordlet_types::EntityKind::new(kind),
            id: id.into(),
            rev: 1,
            status: None,
            doc: body,
        }
    }

    #[test]
    fn a_leased_attempts_kit_is_served_fetched_installed_and_removed() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let mut opts = kordlet_journal::OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = kordlet_journal::Journal::open(data.path(), opts).unwrap();
        // A project-level (L3) variant with one skill, the project's champion, and an attempt leased to worker-1 on
        // the kit it makes.
        let mut tree = KitTree::new();
        tree.insert(
            "kit.toml",
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        tree.insert(
            "skills/fixture-notes/SKILL.md",
            KitFile::text("---\nname: fixture-notes\ndescription: Notes about the fixture\n---\nRead the notes.\n"),
        );
        let store = kordlet_kit::store::KitStore::new(journal.cas());
        let variant = store.put(&tree, &kordlet_kit::validate::Policy::default()).unwrap();
        let hash = kordlet_kit::layers::resolve_variants(&[(Layer::L3, variant.clone())], &store)
            .unwrap()
            .hash;
        let now = clock.now().0;
        let created = kordlet_types::rfc3339(TsUs(now - 60 * TsUs::SECOND));
        let docs = vec![
            doc(
                "kit",
                "project:demo",
                json!({"history": [{"variant": variant, "at_us": 0}]}),
            ),
            doc(
                "run",
                "run-1",
                json!({"id": "run-1", "project": "demo", "kind": "workspace", "status": "running",
                    "created_at": created}),
            ),
            doc(
                "step",
                "job-1",
                json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
                    "status": "running", "worker_id": "worker-1", "harness": "claude", "kit_executor": "claude",
                    "kit_hash": hash, "kit_layers": ["builtin", "L3"], "attempt": 1, "created_at": created}),
            ),
        ];
        let lease = LeaseState {
            step: "job-1".into(),
            attempt: 1,
            token_hash: vec![0; 32],
            lease_until_us: u64::try_from(now + 600 * TsUs::SECOND).unwrap(),
            last_beat_us: u64::try_from(now).unwrap(),
        };
        rt.block_on(journal.writer().submit(move |tx| {
            for d in &docs {
                tx.put_entity(d)?;
            }
            tx.lease_put(&lease)
        }))
        .unwrap();
        let mut flags = kordlet_types::Flags::none();
        flags.set(kordlet_types::Flag::LinkV2, true);
        let config = kordlet_controller::Config {
            flags,
            ..kordlet_controller::Config::default()
        };
        let (base_url, handle) = {
            let _in = rt.enter();
            let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
            let settings = AuthSettings::new(&AuthConfig {
                rp_id: "example.com".into(),
                origin: "https://app.example.com".into(),
                ..AuthConfig::default()
            })
            .unwrap();
            let tokens = Tokens {
                admin: None,
                workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
                brains: Vec::new(),
            };
            let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
            let state = AppState {
                controller: handle.clone(),
                journal: journal.clone(),
                auth,
                cfg: Arc::new(ApiConfig::default()),
                v1_classify: None,
                services: Arc::new(Services::default()),
            };
            let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
            let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            let addr = public.local_addr().unwrap();
            let listeners = kordlet_api::server::Listeners { public, worker: None };
            rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
            (format!("http://{addr}"), handle)
        };

        // The worker's own link fetches the kit, capped before it is parsed, and installs it for one session.
        let http = HttpLink::new(
            kordlet_testkit::sut::test_grant(),
            &base_url,
            TOKEN.into(),
            true,
            None,
            rt.handle().clone(),
        )
        .unwrap();
        let get = |path: &str| {
            http.get_bytes(
                path,
                kordlet_worker::kit_surface::MAX_KIT_ANSWER_BYTES,
                Duration::from_secs(30),
            )
        };
        let worktree = tempfile::tempdir().unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let session_dir = sessions.path().join("job-1-attempt-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let installed = kordlet_worker::kit_surface::for_job(
            &json!({"kit_hash": hash}),
            "claude",
            worktree.path(),
            &session_dir,
            "worker-1",
            &get,
        )
        .unwrap()
        .expect("the kit was installed");
        let flags = installed.receipt.flags.clone();
        let settings = flags.windows(2).find(|w| w[0] == "--settings").unwrap()[1].clone();
        assert!(std::path::Path::new(&settings).is_file(), "{flags:?}");
        assert!(
            std::path::Path::new(&settings).starts_with(&session_dir),
            "outside the worktree"
        );
        assert!(
            installed.receipt.written.iter().any(|p| p.ends_with("SKILL.md")),
            "{:?}",
            installed.receipt.written
        );
        assert!(installed.receipt.turn_hooks.is_empty());
        let written = installed.receipt.written.clone();
        drop(installed);
        assert!(written.iter().all(|p| !p.exists()), "removed with the install");
        // A kit no attempt of this worker runs on is not served.
        let other = kordlet_worker::kit_surface::for_job(
            &json!({"kit_hash": "b".repeat(64)}),
            "claude",
            worktree.path(),
            &session_dir,
            "worker-1",
            &get,
        );
        assert!(other.is_err());
        rt.block_on(handle.shutdown());
    }
}

/// P5-06 end to end: the worker's link posts a session's coalesced token deltas to the controller's real route over
/// loopback HTTP, and the controller fans them out to the live stream, redacted again, without writing anything.
#[cfg(test)]
mod deltas_e2e_tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use kordlet_api::auth::identity::{Auth, AuthConfig, AuthSettings, Tokens};
    use kordlet_api::state::{ApiConfig, AppState, Services};
    use kordlet_net::NetPolicy;
    use kordlet_secrets::Secret;
    use kordlet_types::{EntityDoc, LeaseState, TsUs};
    use kordlet_worker::link::{HttpLink, LinkClient};
    use kordlet_worker::run_loop::{DeltaFeed, deliver_deltas};
    use serde_json::json;

    const TOKEN: &str = "worker-1-token-of-the-deltas-test-0123456";
    const LEASE: &str = "lease-token-of-the-deltas-test-0123";

    /// A controller serving the v2 routes on loopback with `flags`, with job-1 running on worker-1; its base URL, its
    /// handle and its journal.
    fn controller(
        rt: &tokio::runtime::Runtime,
        data: &std::path::Path,
        flags: kordlet_types::Flags,
    ) -> (String, kordlet_controller::Handle, kordlet_journal::Journal) {
        let clock: Arc<dyn kordlet_types::Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let mut opts = kordlet_journal::OpenOpts::new(clock.clone());
        opts.reserve_bytes = 4096;
        opts.indexes = kordlet_domain::indexes();
        let journal = kordlet_journal::Journal::open(data, opts).unwrap();
        let now = clock.now().0;
        let created = kordlet_types::rfc3339(TsUs(now - 60 * TsUs::SECOND));
        let doc = |kind: &'static str, id: &str, body: serde_json::Value| EntityDoc {
            kind: kordlet_types::EntityKind::new(kind),
            id: id.into(),
            rev: 1,
            status: None,
            doc: body,
        };
        let docs = vec![
            doc(
                "run",
                "run-1",
                json!({"id": "run-1", "project": "demo", "kind": "workspace", "status": "running",
                    "created_at": created}),
            ),
            doc(
                "step",
                "job-1",
                json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
                    "status": "running", "worker_id": "worker-1", "harness": "claude", "attempt": 1,
                    "created_at": created}),
            ),
        ];
        let lease = LeaseState {
            step: "job-1".into(),
            attempt: 1,
            token_hash: kordlet_types::sha256(LEASE.as_bytes()).to_vec(),
            lease_until_us: u64::try_from(now + 600 * TsUs::SECOND).unwrap(),
            last_beat_us: u64::try_from(now).unwrap(),
        };
        rt.block_on(journal.writer().submit(move |tx| {
            for d in &docs {
                tx.put_entity(d)?;
            }
            tx.lease_put(&lease)
        }))
        .unwrap();
        let config = kordlet_controller::Config {
            flags,
            ..kordlet_controller::Config::default()
        };
        let _in = rt.enter();
        let handle = kordlet_testkit::sut::start_controller_with(config, journal.clone(), clock.clone());
        let settings = AuthSettings::new(&AuthConfig {
            rp_id: "example.com".into(),
            origin: "https://app.example.com".into(),
            ..AuthConfig::default()
        })
        .unwrap();
        let tokens = Tokens {
            admin: None,
            workers: vec![("worker-1".into(), Secret::from_string(TOKEN.into()))],
            brains: Vec::new(),
        };
        let auth = Auth::new(journal.clone(), clock.clone(), settings, tokens, Vec::new());
        let state = AppState {
            controller: handle.clone(),
            journal: journal.clone(),
            auth,
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: None,
            services: Arc::new(Services::default()),
        };
        let app = kordlet_api::server::app(state, vec![kordlet_compat_v1::api::routes()]);
        let public = kordlet_net::listen::tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let addr = public.local_addr().unwrap();
        let listeners = kordlet_api::server::Listeners { public, worker: None };
        rt.spawn(kordlet_api::server::serve(app, listeners, std::future::pending::<()>()));
        (format!("http://{addr}"), handle, journal)
    }

    fn link(rt: &tokio::runtime::Runtime, base: &str, spool: &std::path::Path) -> LinkClient {
        let http = HttpLink::new(
            kordlet_testkit::sut::test_grant(),
            base,
            TOKEN.into(),
            true,
            None,
            rt.handle().clone(),
        )
        .unwrap();
        LinkClient::new(
            "worker-1",
            Arc::new(http),
            kordlet_worker::spool::Spool::open(spool, 1).unwrap(),
        )
    }

    // A delta reaches a viewer of the live stream within 100 ms of the session writing it, redacted again by the
    // controller, and nothing of it is journaled: the journal's head does not move. Without `TokenDeltas` the route
    // refuses and the job's deltas stop.
    #[test]
    fn a_delta_reaches_the_live_stream_on_loopback_redacted_and_unjournaled() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut flags = kordlet_types::Flags::none();
        flags.set(kordlet_types::Flag::LinkV2, true);
        flags.set(kordlet_types::Flag::TokenDeltas, true);
        let (base, handle, journal) = controller(&rt, data.path(), flags);
        let client = link(&rt, &base, &data.path().join("spool"));
        let mut viewer = kordlet_api::v2::stream::hub().subscribe();
        let head = || journal.readers().head().unwrap().map_or(0, |c| c.seq);
        let feed = DeltaFeed::new("job-1", 1, LEASE);
        let closing = AtomicBool::new(false);
        let code_host = format!("ghp_{}", "b".repeat(36));
        // Ends the delivering thread however the scope ends: a failed check inside the scope must fail the test, not
        // leave the scope waiting for a thread that only stops when `closing` is set.
        struct Release<'a>(&'a AtomicBool, &'a DeltaFeed);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                self.1.wake();
            }
        }
        let seen = std::thread::scope(|scope| {
            scope.spawn(|| deliver_deltas(&feed, &client, &closing));
            let _release = Release(&closing, &feed);
            let mut next = |item: &str, within: Duration| {
                rt.block_on(async {
                    loop {
                        let d = tokio::time::timeout(within, viewer.recv())
                            .await
                            .expect("a delta in time")
                            .unwrap();
                        if d.worker == "worker-1" && d.item_id == item {
                            return d;
                        }
                    }
                })
            };
            // The first post opens the connection, which a loaded machine can be slow to accept; the latency is
            // measured on the open link, as a session streams.
            feed.push("msg-e2e:warm", "warming up ");
            next("msg-e2e:warm", Duration::from_secs(120));
            let before = head();
            let began = Instant::now();
            feed.push("msg-e2e:0", &format!("pushed with {code_host} then "));
            let seen = next("msg-e2e:0", Duration::from_secs(5));
            let mut latency = began.elapsed();
            // The bound holds for the best of these deliveries: a loaded machine can hold one past it, a delay in the
            // code holds every one.
            for n in 1..=20 {
                let began = Instant::now();
                feed.push(&format!("msg-e2e:{n}"), "more ");
                next(&format!("msg-e2e:{n}"), Duration::from_secs(5));
                latency = latency.min(began.elapsed());
            }
            closing.store(true, std::sync::atomic::Ordering::SeqCst);
            feed.wake();
            (seen, latency, before)
        });
        let (delta, latency, before) = seen;
        assert!(latency < Duration::from_millis(100), "{latency:?}");
        assert_eq!(delta.step_id, "job-1");
        assert!(!delta.text.contains(&code_host), "{}", delta.text);
        assert!(delta.text.starts_with("pushed with [redacted]"), "{}", delta.text);
        // Rows the controller writes on its own (a timer, a beat) may come; none of them carries a delta.
        let rows = journal.readers().events_after(before, 10_000).unwrap();
        let delta_rows = rows
            .iter()
            .filter(|e| {
                let text = e.payload.to_string();
                text.contains("msg-e2e") || text.contains("more ") || e.kind.contains("delta")
            })
            .count();
        assert_eq!(delta_rows, 0, "no row per delta");
        // Another lease token, or a former attempt, is refused, and that feed stops.
        for (attempt, lease) in [(1, "another-lease-token-of-the-test-0123"), (2, LEASE)] {
            let feed = DeltaFeed::new("job-1", attempt, lease);
            feed.push("msg-e2e:x", "refused ");
            deliver_deltas(&feed, &client, &AtomicBool::new(true));
            feed.push("msg-e2e:x", "again ");
            assert_eq!(feed.take(true), None, "attempt {attempt}: the refusal closed the feed");
        }
        rt.block_on(handle.shutdown());

        let off = tempfile::tempdir().unwrap();
        let mut flags = kordlet_types::Flags::none();
        flags.set(kordlet_types::Flag::LinkV2, true);
        let (base, handle, _journal) = controller(&rt, off.path(), flags);
        let client = link(&rt, &base, &off.path().join("spool"));
        let feed = DeltaFeed::new("job-1", 1, LEASE);
        feed.push("msg-e2e:1", "never shown ");
        deliver_deltas(&feed, &client, &AtomicBool::new(false));
        feed.push("msg-e2e:1", "again ");
        assert_eq!(feed.take(true), None, "the refusal closed the job's deltas");
        rt.block_on(handle.shutdown());
    }
}

#[cfg(test)]
mod replay_root_tests {
    use super::replay::replay_root;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    // A managed project has no configured root: its replays are built from the worker's clone of it, and only a plain
    // project id naming a git checkout there is looked up.
    #[test]
    fn a_managed_project_is_replayed_from_the_workers_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let managed = tmp.path().join("managed-sources").join("worker-1");
        std::fs::create_dir_all(managed.join("repo-owner-app-1234").join(".git")).unwrap();
        std::fs::create_dir_all(managed.join("not-a-checkout")).unwrap();
        let configured = tmp.path().join("configured");
        let roots: BTreeMap<String, PathBuf> = [("demo".to_string(), configured.clone())].into();
        let root = |project: &str, managed_root: Option<&std::path::Path>| replay_root(&roots, managed_root, project);
        assert_eq!(
            root("demo", Some(&managed)),
            Some(configured),
            "a configured root comes first"
        );
        assert_eq!(
            root("repo-owner-app-1234", Some(&managed)),
            Some(managed.join("repo-owner-app-1234"))
        );
        assert_eq!(root("repo-owner-app-1234", None), None, "no managed projects, no clone");
        for refused in [
            "not-a-checkout",
            "missing",
            "..",
            ".git",
            "../worker-1/repo-owner-app-1234",
            "",
        ] {
            assert_eq!(root(refused, Some(&managed)), None, "{refused}");
        }
    }
}

// Its one test is Unix-only (the helper is a Unix sandbox).
#[cfg(all(test, unix))]
mod confined_commands_tests {
    use super::*;
    use kordlet_targets::worktree::deps::{CommandRequest, ExecError};

    // SANDBOX-COMMANDS-01: a confined job's trusted command starts through this binary's `sandbox-exec` helper with the
    // job's profile, with v1's argv after `--`; a profile that confines nothing is refused, never run unconfined.
    #[cfg(unix)]
    #[test]
    fn a_confined_jobs_command_starts_through_the_helper_and_an_unconfined_profile_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("argv");
        let helper = dir.path().join("kordlet");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let make = confined_commands(&helper);
        let profile = SandboxProfile::workspace_write(dir.path(), Vec::new());
        if kordlet_proc::sandbox::exec::support(&profile).is_err() {
            eprintln!("skipped: no sandbox here");
            return;
        }
        let exec = make(profile);
        let req = CommandRequest::new(vec!["true".into()], dir.path(), Duration::from_secs(20));
        let outcome = exec.run(&req, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(outcome.returncode, Some(0), "{outcome:?}");
        let argv = std::fs::read_to_string(&record).unwrap();
        let argv: Vec<&str> = argv.lines().collect();
        assert_eq!(argv[..2], ["sandbox-exec", "--profile"], "{argv:?}");
        assert_eq!(argv[3..], ["--", "true"], "{argv:?}");
        let refused = make(SandboxProfile::bypass()).run(&req, &mut |_, _| {}, &|| false);
        assert!(matches!(refused, Err(ExecError::Unavailable(_))), "{refused:?}");
    }
}

#[cfg(test)]
mod drain_tests {
    use std::time::Instant;

    use super::*;
    use crate::launcher::slots::Slots;

    fn slots(pending: Option<&str>, failed: &[&str]) -> Slots {
        Slots {
            current: Some("a".into()),
            committed: Some("a".into()),
            pending: pending.map(Into::into),
            failed: failed.iter().map(|f| f.to_string()).collect(),
            ..Slots::default()
        }
    }

    fn until(what: &dyn Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < end, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // DRAIN-01: on 2026-12-05 the MacBook worker could take FD-LIMIT-01 only through a restart that would leave the two
    // card sessions it held running unowned, and with two cards taking turns it was never idle. A version an operator
    // stages for the launcher now drains it.
    #[test]
    fn only_another_never_failed_pending_version_waits_and_the_drain_stops_after_two_idle_looks() {
        assert!(!upgrade_waiting(&slots(None, &[]), "a"));
        assert!(!upgrade_waiting(&slots(Some("a"), &[]), "a"), "the running version");
        assert!(
            !upgrade_waiting(&slots(Some("b"), &["b"]), "a"),
            "a version that failed its trial"
        );
        assert!(upgrade_waiting(&slots(Some("b"), &[]), "a"));
        let on_trial = Slots {
            committed: Some("z".into()),
            ..slots(Some("b"), &[])
        };
        assert!(
            !upgrade_waiting(&on_trial, "a"),
            "a version on trial runs until it commits"
        );
        let mut idle = 0;
        assert!(!drain_look(false, 0, &mut idle), "nothing staged");
        assert!(!drain_look(true, 1, &mut idle), "a job held");
        assert!(!drain_look(true, 0, &mut idle), "the first idle look");
        assert!(
            !drain_look(true, 2, &mut idle),
            "a job claimed just before the drain began"
        );
        assert!(!drain_look(true, 0, &mut idle));
        assert!(drain_look(true, 0, &mut idle), "two idle looks in a row");
    }

    #[test]
    fn a_staged_version_drains_the_worker_until_its_jobs_end_and_a_withdrawn_one_ends_the_drain() {
        let install = tempfile::tempdir().unwrap();
        let save = |s: &Slots| s.save(install.path()).unwrap();
        save(&slots(None, &[]));
        let draining = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicUsize::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let every = Duration::from_millis(10);
        let watch = start_drain_watch(
            install.path().to_path_buf(),
            "a".into(),
            every,
            draining.clone(),
            busy.clone(),
            stop.clone(),
        )
        .unwrap();
        save(&slots(Some("b"), &[]));
        until(&|| draining.load(Ordering::SeqCst));
        std::thread::sleep(every * 10);
        assert!(!stop.load(Ordering::SeqCst), "a held job is never cut short");
        save(&slots(None, &[]));
        until(&|| !draining.load(Ordering::SeqCst));
        busy.store(0, Ordering::SeqCst);
        std::thread::sleep(every * 10);
        assert!(!stop.load(Ordering::SeqCst), "nothing staged: an idle worker goes on");
        save(&slots(Some("b"), &[]));
        until(&|| stop.load(Ordering::SeqCst));
        watch.join().unwrap();
        assert!(draining.load(Ordering::SeqCst), "it took no new work until it stopped");
    }
}

#[cfg(test)]
mod computer_use_tests {
    use super::*;
    use serde_json::json;

    // COMPUTER-USE-01: which agents the worker checks and reports is read from the registry's specs, not from a list of
    // agent names in the worker.
    #[test]
    fn the_agents_checked_are_the_enrolled_ones_whose_spec_has_computer_use_data() {
        let registry = kordlet_exec::registry::Registry::builtin();
        let enrolled: Vec<String> = ["claude", "codex", "omp", "paseo", "api-loop", "nobody"]
            .iter()
            .map(|h| (*h).to_string())
            .collect();
        assert_eq!(
            computer_use_harnesses(&registry, enrolled.iter()),
            ["claude", "codex", "paseo"]
        );
        assert!(computer_use_harnesses(&registry, std::iter::empty()).is_empty());
    }

    #[test]
    fn an_enrollment_the_hosts_driver_table_does_not_know_is_read_from_its_own_keys() {
        let registry = kordlet_exec::registry::Registry::from_toml(
            "[[provider]]\nid = \"newagent\"\nkind = \"agent_cli\"\ndriver = \"claude-cli\"\nusage_source = \"stream\"\n\
cost_basis = \"subscription\"\ntransport = \"https\"\nroles_allowed = [\"implementer\"]\n[provider.caps]\n\
steer = \"native\"\ndeltas = true\nresume = true\nsubagents = false\nper_turn_permission = false\n\
structured_output = \"post_hoc\"\nsandbox = [\"bypass\"]\ntools = \"native\"\nvision = true\nefforts = []\n\
[provider.cli]\nharness = \"newagent\"\nbinary = \"newagent\"\npersistence_off_flag = \"--x\"\n\
resume_argv = [\"newagent\", \"{id}\"]\nresume_hint = \"r\"\nevidence_flags = []\nbrainstorm_flags = []\n\
[provider.computer_use.browser]\nlive_prompt = \"save {path}\"\nlive_tools = [\"web\"]\n\
[[provider.computer_use.browser.checks]]\nkind = \"help_flag\"\nflag = \"--web\"\nreason = \"no web\"\n",
        )
        .unwrap();
        let spec = registry.by_harness("newagent").unwrap();
        let cfg = computer_use_config(spec, "newagent", &json!({"binary": "/opt/newagent", "provider": "p"}));
        assert_eq!(cfg.provider, "newagent");
        assert_eq!(cfg.binary.as_deref(), Some("/opt/newagent"));
        assert_eq!(cfg.driver_settings["provider"], "p");
        let enrolled = ["newagent".to_string()];
        assert_eq!(computer_use_harnesses(&registry, enrolled.iter()), ["newagent"]);
    }
}

#[cfg(test)]
mod branch_report_tests {
    use super::live::{branch_report, repo_ok};
    use serde_json::{Value, json};

    /// A scripted `gh api`.
    type Read = Box<dyn FnMut(&str) -> Option<Value>>;

    fn page(from: usize, count: usize) -> Value {
        Value::Array(
            (from..from + count)
                .map(|n| json!({"name": format!("b{n}"), "protected": n == 0, "commit": {"sha": "x"}}))
                .collect(),
        )
    }

    #[test]
    fn a_project_reports_its_default_branch_and_every_branch_over_its_pages() {
        let mut asked = Vec::new();
        let mut read = |path: &str| {
            asked.push(path.to_string());
            match path {
                "repos/o/r" => Some(json!({"default_branch": "main", "private": true})),
                "repos/o/r/branches?per_page=100&page=1" => Some(page(0, 100)),
                "repos/o/r/branches?per_page=100&page=2" => Some(page(100, 3)),
                _ => None,
            }
        };
        let report = branch_report("o/r", &mut read, "2026-12-16T07:00:00Z").expect("a report");
        assert_eq!(report["repo"], "o/r");
        assert_eq!(report["default_branch"], "main");
        assert_eq!(report["observed_at"], "2026-12-16T07:00:00Z");
        assert_eq!(report["truncated"], false);
        let branches = report["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 103);
        assert_eq!(branches[0], json!({"name": "b0", "protected": true}));
        assert_eq!(branches[102], json!({"name": "b102", "protected": false}));
        assert_eq!(asked.len(), 3, "no page after a short one: {asked:?}");
    }

    #[test]
    fn a_report_is_whole_or_absent_and_stops_at_five_pages() {
        let answer = |metadata: Value, first: Value| {
            move |path: &str| match path {
                "repos/o/r" => Some(metadata.clone()),
                "repos/o/r/branches?per_page=100&page=1" => Some(first.clone()),
                _ => None,
            }
        };
        let none = |mut read: Read| branch_report("o/r", &mut *read, "t").is_none();
        assert!(none(Box::new(answer(json!({}), page(0, 1)))), "no default branch");
        assert!(
            none(Box::new(answer(json!({"default_branch": ""}), page(0, 1)))),
            "an empty default"
        );
        assert!(
            none(Box::new(answer(
                json!({"default_branch": "main"}),
                json!([{"name": "a"}])
            ))),
            "no protected flag"
        );
        assert!(
            none(Box::new(answer(
                json!({"default_branch": "main"}),
                json!([{"name": "a\nb", "protected": false}])
            ))),
            "a control character"
        );
        assert!(
            none(Box::new(answer(
                json!({"default_branch": "main"}),
                json!({"message": "Not Found"})
            ))),
            "not a list"
        );
        assert!(
            none(Box::new(answer(json!({"default_branch": "main"}), page(0, 100)))),
            "a later page failed"
        );
        let mut pages = 0;
        let mut read = |path: &str| {
            if path == "repos/o/r" {
                return Some(json!({"default_branch": "main"}));
            }
            pages += 1;
            Some(page(pages * 100, 100))
        };
        let report = branch_report("o/r", &mut read, "t").expect("a report");
        assert_eq!(pages, 5);
        assert_eq!(report["truncated"], true);
        assert_eq!(report["branches"].as_array().unwrap().len(), 500);
    }

    #[test]
    fn only_a_plain_owner_and_name_is_read() {
        for good in ["o/r", "my-org/my.repo_1"] {
            assert!(repo_ok(good), "{good}");
        }
        for bad in [
            "", "o", "o/", "/r", "o/r/x", "../r", "o/..", "o/.", "o r/x", "o/r?x", "o/r\0",
        ] {
            assert!(!repo_ok(bad), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod push_access_tests {
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::live::{PUSH_EVERY, PushAccess};

    // IDEAS-01: a repository's scope is advertised only while GitHub says the login can push to it; the answer is read
    // again after ten minutes, and a failed read counts as no push access.
    #[test]
    fn a_scope_is_advertised_only_while_the_login_can_push() {
        let access = PushAccess::default();
        let repos = vec!["acme/demo".to_string(), "acme/docs".to_string()];
        let scopes = || vec![json!({"repo": "acme/demo"}), json!({"repo": "acme/docs"})];
        let mut asked = Vec::new();
        let mut push = true;
        let start = Instant::now();
        let mut read = |path: &str| -> Option<Value> {
            asked.push(path.to_string());
            match path {
                "repos/acme/demo" => Some(json!({"permissions": {"pull": true, "push": push}})),
                _ => None,
            }
        };
        assert!(access.refresh(&repos, start, &mut read));
        assert_eq!(access.pushable(scopes()), vec![json!({"repo": "acme/demo"})]);
        assert!(!access.refresh(&repos, start + Duration::from_secs(599), &mut read));
        assert_eq!(asked.len(), 2, "not read again within ten minutes");
        push = false;
        let mut read = |path: &str| -> Option<Value> {
            (path == "repos/acme/demo").then(|| json!({"permissions": {"push": push}}))
        };
        assert!(access.refresh(&repos, start + PUSH_EVERY, &mut read));
        assert!(access.pushable(scopes()).is_empty());
    }
}
