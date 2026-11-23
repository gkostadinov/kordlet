//! `kordlet controller`: runs the controller, or the read-only sidecar next to a v1 hub.
//!
//! `kordlet controller --config kordlet.toml` is the role entry point of the controller process. It reads the
//! configuration (`config.rs`), issues the `LiveGrant`, reads the credentials, takes the lock of the data directory,
//! opens the journal, starts the shell with the services and projections of every crate (`kordlet_controller::start`),
//! builds the HTTP application from the routes of the API and of the v1 facade, binds the listeners through
//! `kordlet_net::listen` and serves until it is told to stop. It stops on SIGINT or SIGTERM, and also when the
//! controller's recovery clock fails, because a controller that cannot run its recovery checks must not go on
//! accepting work: it exits non-zero and the supervisor restarts it (as v1's clock thread did,
//! `swarmhub/server.py:777-794`). One line on standard output, `Kordlet controller listening on <address>`, says
//! where it listens (with port 0 in the configuration, the port the system chose).
//!
//! A build with the `test-clock` feature reads the clock from the control file of the conformance runner and refuses
//! to start without `--test-clock`; a release build is made without the feature.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_api::auth::identity::Auth;
use kordlet_api::server::{self, Listeners};
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_controller::Extensions;
use kordlet_controller::startup::{StartOptions, try_start_with};
use kordlet_journal::{Journal, JournalError, OpenOpts};
use kordlet_net::{LiveGrant, NetPolicy, listen};
use kordlet_proc::{LockBusy, StateLock};
use kordlet_types::{Clock, FailureCode, GateResult};
use serde_json::Value;

use crate::config::{self, Failure, Kordlet};

/// The `controller` command.
pub fn command() -> Command {
    let cmd = Command::new("controller")
        .about("Run the controller, or the read-only sidecar next to a v1 hub")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml"),
        )
        .arg(
            Arg::new("sidecar")
                .long("sidecar")
                .action(ArgAction::SetTrue)
                .help("Import and tail a v1 database read-only"),
        )
        .arg(
            Arg::new("v1-db")
                .long("v1-db")
                .value_name("PATH")
                .help("The v1 database to import and tail"),
        )
        .arg(
            Arg::new("listen")
                .long("listen")
                .value_name("ADDR")
                .help("Address the sidecar serves on"),
        );
    #[cfg(feature = "test-clock")]
    let cmd = cmd.arg(
        Arg::new("test-clock")
            .long("test-clock")
            .action(ArgAction::SetTrue)
            .help("Read the clock from the test control file"),
    );
    cmd
}

/// The clock every part of the controller reads: the system clock, or in a test build the control file's.
fn clock(matches: &ArgMatches) -> Result<Arc<dyn Clock>, Failure> {
    #[cfg(feature = "test-clock")]
    {
        test_clock::from_args(matches)
    }
    #[cfg(not(feature = "test-clock"))]
    {
        let _ = matches;
        Ok(Arc::new(kordlet_proc::clock::SystemClock))
    }
}

/// The clock of the conformance runner (`ARCHITECTURE.md`/`BUILD_PLAN` 3.8): the real clocks plus the offset that a
/// control file holds, in microseconds. It exists only in a build with the `test-clock` feature.
#[cfg(feature = "test-clock")]
mod test_clock {
    use std::path::PathBuf;
    use std::sync::Arc;

    use clap::ArgMatches;
    use kordlet_types::{Clock, TsUs};

    use crate::config::Failure;

    /// The environment variable that names the control file.
    pub const ENV: &str = "KORDLET_TEST_CLOCK_FILE";
    /// The marker `xtask dist` looks for in a release binary.
    const MARKER: &str = "kordlet_test_clock";

    pub struct ControlClock {
        path: PathBuf,
    }

    impl std::fmt::Debug for ControlClock {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(MARKER)
        }
    }

    impl ControlClock {
        fn offset_us(&self) -> i64 {
            std::fs::read_to_string(&self.path)
                .ok()
                .and_then(|t| t.trim().parse().ok())
                .unwrap_or(0)
        }

        fn shifted(&self, base: u64) -> u64 {
            let offset = self.offset_us();
            if offset >= 0 {
                base.saturating_add(offset as u64)
            } else {
                base.saturating_sub(offset.unsigned_abs())
            }
        }
    }

    impl Clock for ControlClock {
        fn now(&self) -> TsUs {
            TsUs(kordlet_proc::clock::wall_us().0.saturating_add(self.offset_us()))
        }
        fn monotonic_us(&self) -> u64 {
            self.shifted(kordlet_proc::awake_us())
        }
        fn continuous_us(&self) -> u64 {
            self.shifted(kordlet_proc::continuous_us())
        }
    }

    pub fn from_args(matches: &ArgMatches) -> Result<Arc<dyn Clock>, Failure> {
        if !matches.get_flag("test-clock") {
            return Err(Failure(
                "this build reads a test clock and refuses to start without --test-clock".to_string(),
            ));
        }
        let path = std::env::var_os(ENV).ok_or_else(|| Failure(format!("--test-clock needs {ENV}")))?;
        Ok(Arc::new(ControlClock { path: path.into() }))
    }

    // These run with `cargo test -p kordlet-cli --features test-clock`; the default build has no test clock.
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_clock_adds_the_offset_the_control_file_holds() {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("clock");
            let clock = ControlClock { path: path.clone() };
            std::fs::write(&path, "0\n").expect("write");
            let before = clock.now().0;
            std::fs::write(&path, "5000000\n").expect("write");
            let after = clock.now().0;
            assert!(after - before >= 4_900_000, "{before} -> {after}");
            std::fs::write(&path, "not a number").expect("write");
            assert!(clock.continuous_us() > 0, "an unreadable file means offset zero");
            assert_eq!(format!("{clock:?}"), MARKER);
        }

        #[test]
        fn a_test_build_refuses_to_start_without_the_flag() {
            let command = crate::controller::command();
            let without = command.clone().get_matches_from(["controller", "--config", "x"]);
            assert!(from_args(&without).is_err());
        }
    }
}

/// Options of the journal as the controller and the admin commands open it: the domain's indexes, the chain-head
/// key, the free-space probe and floor, and the reserve file.
pub fn journal_opts(
    clock: Arc<dyn Clock>,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
    reserve_bytes: u64,
) -> OpenOpts {
    let mut opts = OpenOpts::new(clock);
    opts.head_key = head_key;
    opts.indexes = kordlet_domain::indexes();
    opts.min_free_bytes = floor_bytes;
    opts.reserve_bytes = reserve_bytes;
    opts.free_bytes = Some(kordlet_proc::sysfacts::free_disk);
    opts
}

/// Opens the journal of a data directory with the production options.
pub fn open_journal(
    dir: &Path,
    clock: Arc<dyn Clock>,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
) -> Result<Journal, JournalError> {
    Journal::open(
        dir,
        journal_opts(clock, head_key, floor_bytes, kordlet_journal::reserve::RESERVE_BYTES),
    )
}

/// Takes the lock of a data directory, so one controller or one offline admin command works on it at a time.
pub fn lock_data_dir(dir: &Path) -> Result<StateLock, Failure> {
    kordlet_proc::private_dir(dir).map_err(|e| Failure(format!("cannot prepare {}: {e}", dir.display())))?;
    StateLock::acquire(dir).map_err(|e| match e {
        LockBusy::Held => Failure(format!(
            "another controller or admin command is using {}; stop it first",
            dir.display()
        )),
        other => Failure(format!("cannot lock {}: {other}", dir.display())),
    })
}

/// The services, projections and projections with their own database of every crate except the controller's own,
/// which `start` adds.
fn extensions() -> Extensions {
    let mut projections = Vec::new();
    projections.extend(kordlet_api::projections());
    projections.extend(kordlet_memory::projections());
    projections.extend(kordlet_eval::projections());
    projections.extend(kordlet_hub::projections());
    projections.extend(kordlet_compat_v1::projections());
    let mut async_projections = Vec::new();
    async_projections.extend(kordlet_api::async_projections());
    async_projections.extend(kordlet_memory::async_projections());
    async_projections.extend(kordlet_eval::async_projections());
    async_projections.extend(kordlet_hub::async_projections());
    async_projections.extend(kordlet_compat_v1::async_projections());
    Extensions {
        services: kordlet_compat_v1::services(),
        projections,
        async_projections,
    }
}

/// The adapter over `kordlet_compat_v1::classify::classify_v1` that the API takes (`AppState::v1_classify`): the API
/// crate cannot depend on the compatibility crate.
fn v1_classify(result: &Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
    let classified = kordlet_compat_v1::classify::classify_v1(result, stage);
    (classified.failure, classified.gate)
}

/// The relay of a worker's brokered model turns to the custody process on this host (`[custody] fx_socket`): each
/// turn of an attempt goes to the session the custody process holds for that attempt (`broker::session_for`), opened
/// first by the controller's custody sessions (`fx_sessions::FxSessions::ensure`) when the sweep has not yet, the call
/// giving up at the route's wait, and only while the controller's journaled custody fact is `isolated`; otherwise the
/// route answers that it is unavailable. `None` without a socket.
fn model_turns(
    custody: &config::Custody,
    journal: &Journal,
    controller: &kordlet_controller::Handle,
) -> Option<kordlet_api::state::ModelTurns> {
    let socket = custody.fx_socket.clone()?;
    let controller = controller.clone();
    let relay = Arc::new(
        move |attempt: &kordlet_types::link::AttemptRef, replicate: u32, body: &Value, wait: std::time::Duration| {
            use kordlet_exec::apiloop::transport::TurnRelay as _;
            if let Some(sessions) = controller
                .service_state("fx_sessions")
                .and_then(|s| s.downcast::<kordlet_controller::fx_sessions::FxSessions>().ok())
            {
                sessions.ensure_for(attempt, Some(replicate))?;
            }
            kordlet_exec::apiloop::transport::FxTurns {
                endpoint: kordlet_net::ipc::Endpoint::Unix(socket.clone()),
                session: kordlet_exec::broker::session_for(attempt),
                attempt: attempt.clone(),
            }
            .turn(body, wait)
        },
    );
    let ready = kordlet_api::state::ModelTurns::custody_ready(journal.clone());
    Some(kordlet_api::state::ModelTurns::new(relay, custody.turn_timeout).when(ready))
}

/// The longest pause before the custody process is started again after it ended.
const FX_RESTART_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts the custody process (`kordlet fx --config <fx_config>`) as this controller's child, naming this process as
/// its parent (pid and start time: `fx` refuses to start for another), and starts it again whenever it ends, waiting
/// longer after each quick end (at most [`FX_RESTART_MAX`]). The custody process serves its parent only and ends when
/// its parent has gone, so it never outlives this controller; the thread that starts it lives as long as the
/// controller (on Linux the kernel signals `fx` when that thread exits). Before each start a socket at `fx_socket` that
/// a gone custody process left is removed ([`clear_stale_fx_socket`]). Its live sessions end with it; their lease
/// frames stay spent, and the controller's custody sessions notice the restart by its boot id.
fn supervise_fx(fx_config: std::path::PathBuf, fx_socket: Option<std::path::PathBuf>) {
    let Some(me) = kordlet_proc::tree::current() else {
        tracing::warn!(target: "kordlet::custody", "the custody process cannot be started: this process cannot be read");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("kordlet-fx-supervisor".into())
        .spawn(move || {
            let mut pause = std::time::Duration::from_secs(1);
            loop {
                let started = std::time::Instant::now();
                let exe = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(e) => {
                        tracing::warn!(target: "kordlet::custody", error = %e, "the custody process cannot be started");
                        return;
                    }
                };
                if let Some(socket) = &fx_socket {
                    clear_stale_fx_socket(socket);
                }
                match std::process::Command::new(exe)
                    .arg("fx")
                    .arg("--config")
                    .arg(&fx_config)
                    .arg("--parent-pid")
                    .arg(me.pid.to_string())
                    .arg("--parent-start")
                    .arg(me.start.to_string())
                    .stdin(std::process::Stdio::null())
                    .status()
                {
                    Ok(status) => tracing::warn!(target: "kordlet::custody", %status, "the custody process ended"),
                    Err(e) => {
                        tracing::warn!(target: "kordlet::custody", error = %e, "the custody process cannot be started")
                    }
                }
                if started.elapsed() > FX_RESTART_MAX {
                    pause = std::time::Duration::from_secs(1);
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(FX_RESTART_MAX);
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(target: "kordlet::custody", error = %e, "the custody process cannot be supervised");
    }
}

/// Removes the socket a gone custody process left at `socket`: only a socket (never another file or a link) of this
/// process's user that nothing answers on. A live one stays (`fx` then refuses to bind it and is started again later).
fn clear_stale_fx_socket(socket: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
        let Ok(meta) = std::fs::symlink_metadata(socket) else {
            return;
        };
        if !meta.file_type().is_socket() || meta.uid() != kordlet_proc::posix::euid() {
            return;
        }
        let endpoint = kordlet_net::ipc::Endpoint::Unix(socket.to_path_buf());
        if let Err(kordlet_net::ipc::IpcError::Connect(_)) =
            kordlet_net::ipc::call(&endpoint, &serde_json::json!({"op": "boot"}))
        {
            let _ = std::fs::remove_file(socket);
        }
    }
    #[cfg(not(unix))]
    let _ = socket;
}

/// The memory store beside the journal (`memory.db`). A store that does not open leaves the controller running
/// without memory, and says so.
fn open_memory(data_dir: &Path) -> Option<kordlet_api::state::MemoryStore> {
    match kordlet_api::state::MemoryStore::open(&data_dir.join("memory.db")) {
        Ok(store) => Some(store),
        Err(e) => {
            tracing::warn!(target: "kordlet::memory", error = %e, "memory is off");
            None
        }
    }
}

/// Resolves when the process is asked to stop.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// How long open connections may take to finish after a stop request.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Everything the controller needs once the configuration is read and the credentials are in hand.
struct Boot {
    config: Kordlet,
    grant: LiveGrant,
    tokens: kordlet_api::auth::identity::Tokens,
    head_key: Option<Vec<u8>>,
    clock: Arc<dyn Clock>,
}

async fn run_controller(boot: Boot) -> Result<(), Failure> {
    let Boot {
        config,
        grant,
        tokens,
        head_key,
        clock,
    } = boot;
    let settings = config.auth_settings()?;
    // Bind first, so a taken port fails before anything starts.
    let mut policy = NetPolicy::new();
    if config.server.listen_beyond_loopback {
        policy = policy.allow_listen_beyond_loopback();
    }
    let public = listen::tcp(config.server.addr, policy)
        .map_err(|e| Failure(format!("cannot listen on {}: {e}", config.server.addr)))?;
    let worker = match &config.server.worker_listener {
        None => None,
        Some(l) => {
            let tls = listen::TlsConfig::from_files(&l.cert_file, &l.key_file)
                .map_err(|e| Failure(format!("cannot read the worker listener's TLS files: {e}")))?;
            Some(listen::tls(l.addr, tls).map_err(|e| Failure(format!("cannot listen on {} with TLS: {e}", l.addr)))?)
        }
    };
    let bound = public.local_addr().unwrap_or(config.server.addr);
    let floor = config.limits.disk_floor_mib * 1024 * 1024;
    let journal = open_journal(&config.server.data_dir, clock.clone(), head_key, floor)?;
    // Web Push (the service sends only once this controller holds authority).
    let subject = std::env::var("KORDLET_PUSH_SUBJECT").unwrap_or_else(|_| "mailto:owner@localhost".to_string());
    // Browsers through Web Push, the phone app through Expo's push service.
    let web: Option<Arc<dyn kordlet_controller::push::Sender>> = match kordlet_api::v2::push::WebPush::new(
        grant.clone(),
        &config.server.data_dir,
        &subject,
        tokio::runtime::Handle::current(),
    ) {
        Ok(sender) => Some(Arc::new(sender)),
        Err(e) => {
            tracing::warn!(target: "kordlet::push", error = %e, "Web Push is off");
            None
        }
    };
    let expo = match kordlet_api::v2::push_native::ExpoSender::new(grant.clone(), tokio::runtime::Handle::current()) {
        Ok(sender) => Some(sender),
        Err(e) => {
            tracing::warn!(target: "kordlet::push", error = %e, "push to phones is off");
            None
        }
    };
    kordlet_controller::push::install(Arc::new(kordlet_api::v2::push_native::Routed { web, expo }));
    // The flip kept v1's passkeys and sessions verbatim; move the ones not yet in the identity store into it, so the
    // owner's v1 passkey and signed-in browsers keep working on this controller.
    carry_v1_sign_in(&journal, clock.now());
    // The owner's declaration of the users agents run as here, before the first custody check at start.
    if let Some(uids) = config.custody.host_agent_uids.clone() {
        kordlet_controller::release::set_host_agent_uids(uids);
    }
    let mut controller_config = config.controller_config();
    controller_config.eval_refs = eval_refs(std::env::var_os("KORDLET_EVAL_DIR").map(std::path::PathBuf::from));
    let controller = try_start_with(
        controller_config,
        journal.clone(),
        kordlet_kit::Kit::load_embedded(),
        clock.clone(),
        grant,
        extensions(),
        StartOptions::default(),
    )
    .map_err(|e| Failure(e.to_string()))?;
    let auth = Auth::new(
        journal.clone(),
        clock,
        settings,
        tokens,
        config.server.trusted_proxies.clone(),
    );
    let state = AppState {
        controller: controller.clone(),
        journal: journal.clone(),
        auth,
        cfg: Arc::new(ApiConfig::default()),
        v1_classify: Some(v1_classify),
        services: Arc::new(kordlet_api::state::Services {
            memory: open_memory(&config.server.data_dir),
            // The same setting `kordlet eval report` reads.
            eval_dir: std::env::var_os("KORDLET_EVAL_DIR").map(std::path::PathBuf::from),
            model_turns: model_turns(&config.custody, &journal, &controller),
            ..Default::default()
        }),
    };
    let app = server::app(state, vec![kordlet_compat_v1::routes()]);
    if let Some(fx_config) = config.custody.fx_config.clone() {
        supervise_fx(fx_config, config.custody.fx_socket.clone());
    }
    println!("Kordlet controller listening on {bound}");
    // Under the launcher, a new version commits once it opened its journal and listens.
    let _ = crate::launcher::slots::commit();
    {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }
    // The stop request: a signal, or the recovery clock failing. After it, open connections get a grace period; a
    // long-lived stream (a viewer's live feed) must not keep a restart from happening.
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let watching = controller.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = stop_signal() => {}
            () = watching.clock_failed_signal() => {}
        }
        let _ = stop.send(true);
    });
    let mut asked = stopped.clone();
    let shutdown = async move {
        let _ = asked.wait_for(|stop| *stop).await;
    };
    let served = server::serve(app, Listeners { public, worker }, shutdown);
    tokio::pin!(served);
    let served = tokio::select! {
        done = &mut served => done,
        () = async {
            let _ = stopped.wait_for(|stop| *stop).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => Ok(()),
    };
    let clock_failed = controller.clock_failed();
    controller.shutdown().await;
    journal.close();
    served.map_err(|e| Failure(format!("the listener stopped: {e}")))?;
    if clock_failed {
        return Err(Failure(
            "the recovery clock failed; a supervisor must restart the controller".to_string(),
        ));
    }
    Ok(())
}

fn serve(matches: &ArgMatches, path: &Path) -> Result<(), Failure> {
    let config = Kordlet::load(path)?;
    let grant = LiveGrant::issue("controller");
    let tokens = config.read_tokens(&grant)?;
    config.check_project_tokens(&grant)?;
    let head_key = config.head_key(&grant)?;
    let clock = clock(matches)?;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let _lock = lock_data_dir(&config.server.data_dir)?;
    kordlet_proc::private_dir(&config.server.run_dir)
        .map_err(|e| Failure(format!("cannot prepare {}: {e}", config.server.run_dir.display())))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Failure(format!("cannot start the async runtime: {e}")))?;
    let outcome = runtime.block_on(run_controller(Boot {
        config,
        grant,
        tokens,
        head_key,
        clock,
    }));
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    outcome
}

/// Runs the `controller` command; `--sidecar` is handed to the sidecar.
pub fn run(matches: &ArgMatches) -> ExitCode {
    if matches.get_flag("sidecar") {
        return crate::sidecar::run(matches);
    }
    let Some(path) = matches.get_one::<String>("config") else {
        eprintln!("kordlet controller: --config is required");
        return ExitCode::from(2);
    };
    config::finish("controller", serve(matches, Path::new(path)))
}

/// Where transcript compaction reads the runs eval cases reference: the eval plane's `eval.db` in `dir` (the
/// `KORDLET_EVAL_DIR` that `kordlet eval report` reads), opened read-only at each pass. Without a directory this
/// controller knows of no eval plane.
fn eval_refs(dir: Option<std::path::PathBuf>) -> Option<kordlet_controller::retention_svc::EvalRefs> {
    let dir = dir?;
    Some(kordlet_controller::retention_svc::EvalRefs(Arc::new(move || {
        eval_pins(&dir)
    })))
}

/// The cards (of every case) and runs (a dev case's origin) the eval plane's cases reference. A directory without
/// `eval.db` holds no case yet; an `eval.db` that cannot be read is an error, so nothing is compacted.
fn eval_pins(dir: &Path) -> Result<kordlet_controller::retention_svc::EvalPins, String> {
    use kordlet_eval::store::{ALL_SPLITS, DB_FILE, EvalStore};
    let mut pins = kordlet_controller::retention_svc::EvalPins::default();
    if !dir.join(DB_FILE).exists() {
        return Ok(pins);
    }
    let store = EvalStore::open_read_only(dir).map_err(|e| e.to_string())?;
    for scope in store.case_scopes().map_err(|e| e.to_string())? {
        for case in store.cases(&scope, ALL_SPLITS).map_err(|e| e.to_string())? {
            if let Some(run) = case.doc.pointer("/origin/run").and_then(Value::as_str) {
                pins.runs.insert(run.to_string());
            }
            pins.cards.insert(case.card);
        }
    }
    Ok(pins)
}

/// A running controller for the tests of the admin commands.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use kordlet_controller::{Config, Extensions, Handle};
    use kordlet_journal::Journal;
    use kordlet_types::Clock;

    use super::*;

    /// Opens a journal in `dir` with a small reserve.
    pub fn journal(dir: &Path, clock: Arc<dyn Clock>) -> Journal {
        Journal::open(dir, journal_opts(clock, None, 0, 4096)).expect("the journal opens")
    }

    /// A controller on a journal of `dir` that serves its admin socket in `run_dir`. Call it inside a runtime.
    pub fn start(dir: &Path, run_dir: &Path) -> Handle {
        let clock: Arc<dyn Clock> = Arc::new(kordlet_proc::clock::SystemClock);
        let journal = journal(dir, clock.clone());
        kordlet_proc::private_dir(run_dir).expect("the run directory");
        let mut config = Config::new(kordlet_domain::config::Config::default());
        config.run_dir = Some(run_dir.to_path_buf());
        config.limits.disk_check_interval = std::time::Duration::ZERO;
        config.limits.disk_floor_bytes = 0;
        config.limits.free_bytes = |_| Ok(u64::MAX / 2);
        kordlet_controller::start(
            config,
            journal,
            kordlet_kit::Kit::load_embedded(),
            clock,
            kordlet_testkit::sut::test_grant(),
            Extensions::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // Transcript compaction learns from the eval plane's own store which cards and runs its cases reference: every
    // case's card, whatever its split, and a dev case's origin run; no eval directory means no eval plane, a
    // directory without a store no case yet, and a store that cannot be read an error.
    #[test]
    fn the_eval_cases_references_come_from_the_eval_store() {
        use kordlet_eval::store::{CaseRow, EvalStore};
        assert!(eval_refs(None).is_none());
        let dir = tempfile::tempdir().unwrap();
        let refs = eval_refs(Some(dir.path().to_path_buf())).unwrap();
        assert_eq!(
            (refs.0)().unwrap(),
            kordlet_controller::retention_svc::EvalPins::default()
        );
        let store = EvalStore::open(
            dir.path(),
            kordlet_eval::modes::Custody::SharedUser,
            kordlet_eval::isolation::IsolationLevel::SandboxOnly,
        )
        .unwrap();
        let case = |id: &str, card: &str, split: &str, doc: Value| CaseRow {
            id: id.into(),
            scope: "global".into(),
            card: card.into(),
            kind: "replay.implement".into(),
            split: split.into(),
            state: "admitted".into(),
            reason: None,
            kit: "builtin".into(),
            closed_us: 1,
            doc,
        };
        store
            .record_case(
                &case(
                    "c1",
                    "card-1",
                    "dev",
                    json!({"origin": {"card": "card-1", "run": "run-1"}}),
                ),
                2,
            )
            .unwrap();
        store
            .record_case(
                &case(
                    "c2",
                    "card-2",
                    "gate",
                    json!({"origin": {"card": "card-2", "run": "run-2"}}),
                ),
                2,
            )
            .unwrap();
        drop(store);
        let pins = (refs.0)().unwrap();
        assert_eq!(
            pins.cards.iter().map(String::as_str).collect::<Vec<_>>(),
            ["card-1", "card-2"]
        );
        // A gate case keeps no origin in eval.db: its card protects its runs.
        assert_eq!(pins.runs.iter().map(String::as_str).collect::<Vec<_>>(), ["run-1"]);
        assert!(pins.holds("run-2", Some("card-2")) && !pins.holds("run-3", Some("card-3")));
        std::fs::write(dir.path().join(kordlet_eval::store::DB_FILE), b"not a database").unwrap();
        assert!((refs.0)().is_err());
    }

    #[test]
    fn the_journal_opens_with_the_domains_indexes_and_the_configured_floor() {
        let opts = journal_opts(Arc::new(kordlet_proc::clock::SystemClock), Some(vec![1; 32]), 7, 4096);
        assert_eq!(opts.min_free_bytes, 7);
        assert_eq!(opts.reserve_bytes, 4096);
        assert_eq!(opts.head_key.as_deref(), Some(&[1u8; 32][..]));
        assert_eq!(opts.indexes.len(), kordlet_domain::indexes().len());
        assert!(opts.free_bytes.is_some());
    }

    #[test]
    fn every_crate_contributes_to_the_extensions_and_the_controller_adds_its_own() {
        let ext = extensions();
        assert_eq!(ext.services.len(), kordlet_compat_v1::services().len());
        let own = kordlet_controller::projections().len();
        let all = ext.projections.len();
        assert!(all >= kordlet_compat_v1::projections().len());
        // The controller's own projections are not passed twice.
        assert_eq!(
            all,
            kordlet_api::projections().len()
                + kordlet_memory::projections().len()
                + kordlet_eval::projections().len()
                + kordlet_hub::projections().len()
                + kordlet_compat_v1::projections().len()
        );
        let _ = own;
    }

    #[test]
    fn the_classifier_adapter_is_the_compatibility_crates() {
        let result = json!({"ok": false, "error": "timeout", "summary": "Timed out"});
        let (failure, gate) = v1_classify(&result, "implement");
        let expected = kordlet_compat_v1::classify::classify_v1(&result, "implement");
        assert_eq!((failure, gate), (expected.failure, expected.gate));
    }

    #[test]
    fn a_data_directory_has_one_user_at_a_time() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("data");
        let first = lock_data_dir(&data).expect("the first lock");
        let second = lock_data_dir(&data).unwrap_err();
        assert!(second.0.contains("another controller or admin command"), "{}", second.0);
        drop(first);
        lock_data_dir(&data).expect("free again after the first is gone");
    }

    #[test]
    fn a_controller_needs_a_configuration() {
        let matches = command().get_matches_from(["controller"]);
        assert_eq!(run(&matches), ExitCode::from(2));
        let matches = command().get_matches_from(["controller", "--config", "/nonexistent/kordlet.toml"]);
        assert_eq!(run(&matches), ExitCode::FAILURE);
    }
}

/// Moves v1's sign-in rows (passkeys, the owner's user handle, live sessions) from the import's passthrough table
/// into the identity store, adding only what is not there yet. A failure is logged, never fatal: the owner can still
/// enrol a passkey with the operator key.
fn carry_v1_sign_in(journal: &kordlet_journal::Journal, now: kordlet_types::TsUs) {
    let rows: Vec<(String, serde_json::Value)> =
        match kordlet_compat_v1::import::settings::passthrough_rows(&journal.readers()) {
            Ok(all) => all
                .into_iter()
                .filter(|(t, _, _)| t.starts_with("auth_"))
                .map(|(t, _, row)| (t, row))
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "v1 sign-in rows could not be read");
                return;
            }
        };
    if rows.is_empty() {
        return;
    }
    match journal
        .writer()
        .submit(move |tx| kordlet_api::auth::passkey::import_v1_passthrough(tx, &rows, now))
        .wait()
    {
        Ok(c) if c.value == 0 => {}
        Ok(c) => tracing::info!(passkeys = c.value, "carried v1 passkeys into the identity store"),
        Err(e) => tracing::warn!(error = %e, "v1 passkeys were not carried over"),
    }
}
