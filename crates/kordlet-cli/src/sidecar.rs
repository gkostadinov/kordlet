//! `kordlet controller --sidecar`: import and tail a v1 database read-only and serve read surfaces (milestone M0,
//! `ARCHITECTURE.md` 11.2).
//!
//! The sidecar never owns anything. It copies the live v1 database into a journal of its own through SQLite's backup
//! API, follows it by event id with short read transactions, and serves three read surfaces on a loopback port:
//! `GET /api/v2/ask` (the T0 answer), `/api/v2/stops` (one typed cause per blocked run) and `/api/v2/time` (the time
//! ledger). After each tail pass it runs the Rust deciders on what v1 decided and files the differences
//! (`kordlet_compat_v1::shadow`), and it counts the journal's rows per day and kind, so the retention numbers rest on
//! a measurement. The v1 database is opened read-only; no route of the sidecar writes; the controller it starts has no
//! clock driver, no admin socket and none of the compatibility services, and its decider refuses every command, so
//! the journal changes only by the importer (a test checks that no event in it has another origin).
//!
//! It first runs the disk preflight (`admin::preflight`) and refuses to start when it fails.
//!
//! # Where things live
//!
//! The data directory is `KORDLET_DATA_DIR`, else the platform's per-user data directory (`kordlet/sidecar`). It holds
//! the journal, `sidecar-token` (the bearer token of the read surfaces, created at first start, mode 0600),
//! `sidecar.json` (the address, for `kordlet status` and `kordlet ask`), `journal-rows.json` (rows per day by kind),
//! `shadow-report.json` (counts per day and the gate verdict), `shadow-diff.jsonl` (one redacted record per
//! difference) and optionally `sidecar.toml` (the shadow thresholds, see `ShadowConfig::from_toml`). The v1
//! `controller.json`, when named by `KORDLET_V1_CONFIG`, gives the shadow its project policies.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use clap::ArgMatches;
use kordlet_api::auth::identity::{Auth, AuthSettings, Identity, Tokens};
use kordlet_api::errors::ApiError;
use kordlet_api::state::{ApiConfig, AppState};
use kordlet_compat_v1::manifest::{ImportError, ImportOpts, ImportReport};
use kordlet_compat_v1::shadow::{Shadow, ShadowConfig, ShadowReport, StepOutcome, redacted};
use kordlet_compat_v1::tail::{TailOpts, Tailer};
use kordlet_controller::startup::StartOptions;
use kordlet_controller::{Extensions, Handle};
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::config::Config as DomainConfig;
use kordlet_domain::{Command, Ctx, Decision, Rejection, Submission, View};
use kordlet_journal::db::Pragmas;
use kordlet_journal::{Journal, JournalError, OpenOpts, ReadPool};
use kordlet_net::{LiveGrant, NetPolicy};
use kordlet_secrets::Secret;
use kordlet_types::{Clock, Entropy, Envelope, FailureCode, Flags, GateResult, TsUs, rfc3339};
use serde_json::{Value, json};

/// Where the sidecar listens when `--listen` is not given: loopback, any free port.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:0";
/// How often the sidecar tails the v1 database.
pub const DEFAULT_POLL: Duration = Duration::from_secs(5);

/// The file with the read surfaces' bearer token.
pub const TOKEN_FILE: &str = "sidecar-token";
/// The file with the sidecar's address.
pub const INFO_FILE: &str = "sidecar.json";
/// The file with the journal's rows per day and kind.
pub const ROWS_FILE: &str = "journal-rows.json";
/// The file with the shadow counts and the gate verdict.
pub const SHADOW_REPORT_FILE: &str = "shadow-report.json";
/// The file with one record per shadow difference.
pub const SHADOW_DIFF_FILE: &str = "shadow-diff.jsonl";
/// The optional shadow configuration.
pub const CONFIG_FILE: &str = "sidecar.toml";

/// Why the sidecar did not start or stopped.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("{0}")]
    Usage(String),
    #[error("the disk preflight failed: {0}")]
    Preflight(String),
    #[error("journal: {0}")]
    Journal(#[from] JournalError),
    #[error("import: {0}")]
    Import(#[from] ImportError),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Config(String),
}

/// What the sidecar was asked to do.
#[derive(Clone)]
pub struct SidecarOpts {
    pub v1_db: PathBuf,
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    /// The v1 `controller.json`, for the shadow's project policies.
    pub v1_config: Option<PathBuf>,
    pub poll: Duration,
    /// SQLite settings of every connection the sidecar opens.
    pub pragmas: Pragmas,
}

/// The default data directory of the platform, given an environment lookup.
pub fn default_data_dir(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(dir) = env("KORDLET_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library").join("Application Support"))
    } else {
        env("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".local").join("share")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("kordlet").join("sidecar")
}

impl SidecarOpts {
    /// Reads the options of `kordlet controller --sidecar` and the environment.
    pub fn from_matches(
        matches: &ArgMatches,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<SidecarOpts, SidecarError> {
        let v1_db = matches
            .get_one::<String>("v1-db")
            .map(PathBuf::from)
            .ok_or_else(|| SidecarError::Usage("--sidecar needs --v1-db <path> of the v1 database".to_string()))?;
        let listen_text = matches
            .get_one::<String>("listen")
            .cloned()
            .unwrap_or_else(|| DEFAULT_LISTEN.to_string());
        let listen: SocketAddr = listen_text.parse().map_err(|_| {
            SidecarError::Usage(format!(
                "--listen wants an address like 127.0.0.1:8790, not `{listen_text}`"
            ))
        })?;
        if !listen.ip().is_loopback() {
            return Err(SidecarError::Usage(
                "the sidecar serves private work and listens on a loopback address only".to_string(),
            ));
        }
        let poll = match env("KORDLET_SIDECAR_POLL_SECS") {
            Some(text) => text
                .parse::<u64>()
                .ok()
                .filter(|s| (1..=3600).contains(s))
                .map(Duration::from_secs)
                .ok_or_else(|| SidecarError::Usage("KORDLET_SIDECAR_POLL_SECS must be 1 to 3600".to_string()))?,
            None => DEFAULT_POLL,
        };
        Ok(SidecarOpts {
            v1_db,
            listen,
            data_dir: default_data_dir(env),
            v1_config: env("KORDLET_V1_CONFIG").filter(|p| !p.is_empty()).map(PathBuf::from),
            poll,
            pragmas: Pragmas::default(),
        })
    }
}

/// The disk preflight, as the sidecar calls it: `(data dir, v1 database, flip)`.
pub type PreflightFn = Box<dyn Fn(&Path, Option<&Path>, bool) -> Result<(), String> + Send + Sync>;

/// What the sidecar is wired to.
pub struct Deps {
    pub preflight: PreflightFn,
    pub clock: Arc<dyn Clock>,
}

impl Deps {
    /// The production wiring: `admin::preflight` and the system clock. A preflight that panics (it is stubbed until
    /// P1-23 fills it) refuses the start instead of crashing it.
    pub fn production() -> Deps {
        Deps {
            preflight: Box::new(|data_dir, v1_db, flip| {
                let data_dir = data_dir.to_path_buf();
                let v1_db = v1_db.map(Path::to_path_buf);
                let ran =
                    std::panic::catch_unwind(move || crate::admin::preflight::run(&data_dir, v1_db.as_deref(), flip));
                match ran {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(failure)) => Err(format!("{failure:?}")),
                    Err(_) => Err("the preflight is not built in this binary".to_string()),
                }
            }),
            clock: Arc::new(kordlet_proc::clock::SystemClock),
        }
    }
}

/// Where the bearer token is kept; reused when it exists, created (mode 0600) when not.
pub fn ensure_token(data_dir: &Path) -> std::io::Result<String> {
    let path = data_dir.join(TOKEN_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let token = existing.trim().to_string();
        if token.len() >= 32 {
            return Ok(token);
        }
    }
    let mut bytes = [0u8; 32];
    kordlet_secrets::sign::OsEntropy.fill(&mut bytes);
    let token = hex::encode(bytes);
    kordlet_proc::atomic_write(&path, token.as_bytes(), true)?;
    Ok(token)
}

/// The sidecar's controller decides nothing: `System::Started` (which would journal `controller.started` and
/// rehydrate the project settings, a write v1 never made) is answered with no events, and every other command is
/// refused. The journal is a copy of v1, changed only by the importer.
fn read_only_decider(_ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    match sub.command {
        Command::System(SystemCmd::Started { .. }) => Ok(Decision::empty()),
        _ => Err(Rejection::Forbidden("The sidecar is read-only".to_string())),
    }
}

/// Nothing reacts to anything in the sidecar.
fn no_reaction(
    _view: &dyn View,
    _applied: &[Envelope],
    _now: TsUs,
    _flags: &Flags,
    _config: &DomainConfig,
) -> Vec<Submission> {
    Vec::new()
}

/// The v1 result classifier in the shape the API takes (`AppState::v1_classify`).
fn classify(result: &Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
    let classified = kordlet_compat_v1::classify::classify_v1(result, stage);
    (classified.failure, classified.gate)
}

/// What an unrouted request gets: authentication first, then 404, as everywhere else.
async fn unrouted(_caller: Identity) -> ApiError {
    ApiError::UnknownRoute
}

/// The sidecar's whole application: the three read surfaces and nothing else, so no write route of any later
/// package can be reached through it.
pub fn read_only_router(state: AppState) -> Router {
    Router::new()
        .merge(kordlet_api::v2::ask::routes())
        .merge(kordlet_api::v2::stops::routes())
        .merge(kordlet_api::v2::time::routes())
        .fallback(unrouted)
        .method_not_allowed_fallback(unrouted)
        .layer(axum::middleware::map_response(kordlet_api::headers::secure))
        .with_state(state)
}

/// Journal rows per UTC day and kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowCounts {
    pub by_day: BTreeMap<String, BTreeMap<String, u64>>,
    pub last_seq: i64,
}

impl RowCounts {
    /// Counts the rows after the last one counted. Reads the journal in batches, so a large journal costs one pass
    /// the first time and only the new rows afterwards.
    pub fn update(&mut self, readers: &ReadPool) -> Result<u64, JournalError> {
        let mut added = 0;
        loop {
            let batch = readers.events_after(self.last_seq, 5000)?;
            let Some(last) = batch.last() else { break };
            self.last_seq = last.seq;
            for event in &batch {
                let day: String = rfc3339(event.ts).chars().take(10).collect();
                *self
                    .by_day
                    .entry(day)
                    .or_default()
                    .entry(event.kind.clone())
                    .or_insert(0) += 1;
                added += 1;
            }
            if batch.len() < 5000 {
                break;
            }
        }
        Ok(added)
    }

    /// The figure the retention decision rests on.
    pub fn summary(&self) -> Value {
        let totals: Vec<u64> = self.by_day.values().map(|kinds| kinds.values().sum()).collect();
        let total: u64 = totals.iter().sum();
        let days = totals.len() as u64;
        let mut by_kind: BTreeMap<&str, u64> = BTreeMap::new();
        for kinds in self.by_day.values() {
            for (kind, n) in kinds {
                *by_kind.entry(kind.as_str()).or_insert(0) += n;
            }
        }
        let mut top: Vec<(&str, u64)> = by_kind.into_iter().collect();
        top.sort_by_key(|(kind, n)| (std::cmp::Reverse(*n), *kind));
        json!({
            "rows": total, "days": days,
            "mean_rows_per_day": if days > 0 { json!(total as f64 / days as f64) } else { Value::Null },
            "max_rows_per_day": totals.iter().max().copied().unwrap_or(0),
            "top_kinds": top.iter().take(10).map(|(kind, n)| json!({"kind": kind, "rows": n})).collect::<Vec<_>>(),
            "by_day": self.by_day,
        })
    }
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq)]
pub struct PassSummary {
    pub appended: usize,
    pub paused: Option<String>,
    pub compared: usize,
    pub skipped: usize,
    pub differences: usize,
    pub unexplained: usize,
}

/// A running sidecar.
pub struct Sidecar {
    pub addr: SocketAddr,
    handle: Handle,
    journal: Journal,
    opts: SidecarOpts,
    clock: Arc<dyn Clock>,
    tailer: Tailer,
    shadow: Shadow,
    shadow_config: ShadowConfig,
    report: ShadowReport,
    rows: RowCounts,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    stop: Arc<tokio::sync::Notify>,
    /// What the import found, for the start-up summary.
    pub imported: ImportReport,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let text = serde_json::to_vec_pretty(value).unwrap_or_default();
    kordlet_proc::atomic_write(path, &text, true)
}

impl Sidecar {
    /// Runs the preflight, opens the journal, imports the v1 database, starts a read-only controller on it and binds
    /// the read surfaces. Tailing happens in [`Sidecar::pass`].
    pub async fn start(opts: SidecarOpts, deps: Deps) -> Result<Sidecar, SidecarError> {
        if !opts.v1_db.is_file() {
            return Err(SidecarError::Usage(format!(
                "no v1 database at {}",
                opts.v1_db.display()
            )));
        }
        if let Err(reason) = (deps.preflight)(&opts.data_dir, Some(&opts.v1_db), false) {
            return Err(SidecarError::Preflight(reason));
        }
        let shadow_config = match std::fs::read_to_string(opts.data_dir.join(CONFIG_FILE)) {
            Ok(text) => ShadowConfig::from_toml(&text).map_err(|e| SidecarError::Config(e.to_string()))?,
            Err(_) => ShadowConfig::default(),
        };
        let domain = match &opts.v1_config {
            Some(path) => {
                let text = std::fs::read_to_string(path)?;
                let json: Value = serde_json::from_str(&text)
                    .map_err(|e| SidecarError::Config(format!("{} is not valid JSON: {e}", path.display())))?;
                DomainConfig::from_v1(&json)
            }
            None => DomainConfig::default(),
        };
        let mut open = OpenOpts::new(deps.clock.clone());
        open.indexes = kordlet_domain::indexes();
        open.pragmas = opts.pragmas.clone();
        open.free_bytes = Some(kordlet_proc::sysfacts::free_disk);
        let journal = Journal::open(&opts.data_dir.join("journal"), open)?;
        let imported = {
            let (v1_db, journal, pragmas, clock) = (
                opts.v1_db.clone(),
                journal.clone(),
                opts.pragmas.clone(),
                deps.clock.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let import = ImportOpts {
                    pragmas,
                    now: Some(clock.now()),
                    ..ImportOpts::default()
                };
                kordlet_compat_v1::manifest::import(&v1_db, &journal, &import)
            })
            .await
            .map_err(|e| SidecarError::Io(std::io::Error::other(e.to_string())))??
        };
        // A controller on the journal gives the read surfaces their live state. It is the shell and nothing more:
        // no clock driver, no admin socket, no compatibility service.
        let mut config = kordlet_controller::Config::new(domain.clone());
        config.limits.clock_driver = false;
        config.run_dir = None;
        let kit = Arc::new(kordlet_kit::Kit::load_embedded());
        let handle = kordlet_controller::startup::try_start_with(
            config,
            journal.clone(),
            kordlet_kit::Kit::load_embedded(),
            deps.clock.clone(),
            LiveGrant::issue("sidecar"),
            Extensions::default(),
            StartOptions {
                decider: read_only_decider,
                reactor: no_reaction,
                ..StartOptions::default()
            },
        )
        .map_err(|e| SidecarError::Io(std::io::Error::other(e.to_string())))?;
        let token = ensure_token(&opts.data_dir)?;
        let tokens = Tokens {
            admin: Some(Secret::from_string(token.clone())),
            ..Tokens::default()
        };
        let auth = Auth::new(
            journal.clone(),
            deps.clock.clone(),
            AuthSettings::disabled(),
            tokens,
            Vec::new(),
        );
        let state = AppState {
            controller: handle.clone(),
            journal: journal.clone(),
            auth,
            cfg: Arc::new(ApiConfig::default()),
            v1_classify: Some(classify),
            services: Default::default(),
        };
        let listener = kordlet_net::listen::tcp(opts.listen, NetPolicy::new())?;
        let addr = listener
            .local_addr()
            .ok_or_else(|| SidecarError::Io(std::io::Error::other("the listener has no address")))?;
        let stop = Arc::new(tokio::sync::Notify::new());
        let stopped = stop.clone();
        let server = tokio::spawn(listener.serve_with_shutdown(read_only_router(state), async move {
            stopped.notified().await;
        }));
        let readers = journal.readers();
        let shadow = Shadow::new(domain, kit, &readers)?;
        let mut rows = RowCounts::default();
        rows.update(&readers)?;
        let report: ShadowReport = read_json::<Value>(&opts.data_dir.join(SHADOW_REPORT_FILE))
            .and_then(|v| serde_json::from_value(v.get("report")?.clone()).ok())
            .unwrap_or_default();
        let tailer = Tailer::new(
            &opts.v1_db,
            TailOpts {
                pragmas: opts.pragmas.clone(),
                ..TailOpts::default()
            },
        );
        let info = json!({"url": format!("http://{addr}"), "pid": std::process::id(), "v1_db": opts.v1_db.display().to_string(),
            "started_at": rfc3339(deps.clock.now())});
        write_json(&opts.data_dir.join(INFO_FILE), &info)?;
        write_json(&opts.data_dir.join(ROWS_FILE), &rows.summary())?;
        Ok(Sidecar {
            addr,
            handle,
            journal,
            clock: deps.clock,
            tailer,
            shadow,
            shadow_config,
            report,
            rows,
            server: Some(server),
            stop,
            imported,
            opts,
        })
    }

    /// The base URL of the read surfaces.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The journal rows per day and kind counted so far.
    pub fn rows(&self) -> &RowCounts {
        &self.rows
    }

    /// The shadow counts and the gate verdict as of now.
    pub fn shadow_report(&self) -> (&ShadowReport, kordlet_compat_v1::shadow::GateVerdict) {
        (&self.report, self.report.gate(&self.shadow_config, self.clock.now()))
    }

    /// One pass: tails the v1 database, brings the live state up to the journal, compares the v1 decisions among the
    /// new events with the Rust deciders, counts the rows and writes the reports. Blocks.
    pub fn pass(&mut self) -> Result<PassSummary, SidecarError> {
        let now = self.clock.now();
        let tail = self.tailer.pass(&self.journal, now)?;
        let readers = self.journal.readers();
        let live = self.handle.live();
        loop {
            let batch = readers.events_after(live.last_seq(), 2000)?;
            if batch.is_empty() {
                break;
            }
            live.apply_envelopes(&batch);
        }
        let outcome = self.shadow.step(&readers)?;
        self.rows.update(&readers)?;
        let summary = self.record(&outcome, tail.appended, tail.paused.clone())?;
        write_json(&self.opts.data_dir.join(ROWS_FILE), &self.rows.summary())?;
        Ok(summary)
    }

    fn record(
        &mut self,
        outcome: &StepOutcome,
        appended: usize,
        paused: Option<String>,
    ) -> Result<PassSummary, SidecarError> {
        self.report.add(outcome);
        let differences: Vec<String> = outcome
            .differences()
            .map(|r| serde_json::to_string(&redacted(r.clone())).unwrap_or_default())
            .collect();
        if !differences.is_empty() {
            use std::io::Write;
            let path = self.opts.data_dir.join(SHADOW_DIFF_FILE);
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            for line in &differences {
                writeln!(file, "{line}")?;
            }
        }
        let verdict = self.report.gate(&self.shadow_config, self.clock.now());
        write_json(
            &self.opts.data_dir.join(SHADOW_REPORT_FILE),
            &json!({"report": self.report, "gate": verdict, "window_days": self.shadow_config.window_days}),
        )?;
        let unexplained = outcome
            .differences()
            .filter(|r| r.class == Some(kordlet_compat_v1::shadow::DiffClass::Unexplained))
            .count();
        Ok(PassSummary {
            appended,
            paused,
            compared: outcome.records.len(),
            skipped: outcome.skipped.len(),
            differences: differences.len(),
            unexplained,
        })
    }

    /// Stops serving and shuts the controller down. The journal stays.
    pub async fn stop(mut self) {
        self.stop.notify_one();
        if let Some(server) = self.server.take() {
            let _ = server.await;
        }
        self.handle.shutdown().await;
    }
}

/// Runs the sidecar until `shutdown` completes: start, then a pass every `opts.poll`.
pub async fn serve<F>(opts: SidecarOpts, deps: Deps, shutdown: F) -> Result<(), SidecarError>
where
    F: Future<Output = ()>,
{
    let poll = opts.poll;
    let mut sidecar = Sidecar::start(opts, deps).await?;
    println!("kordlet sidecar: read surfaces on {}", sidecar.url());
    let rows = sidecar.rows().summary();
    println!(
        "kordlet sidecar: imported {} v1 events ({} journal events appended)",
        sidecar.imported.v1_events, sidecar.imported.events_appended
    );
    println!(
        "kordlet sidecar: journal rows: {} over {} day(s), {} a day on average, {} on the busiest day (kinds and days in {})",
        rows["rows"],
        rows["days"],
        rows["mean_rows_per_day"]
            .as_f64()
            .map_or_else(|| "0".to_string(), |m| format!("{m:.0}")),
        rows["max_rows_per_day"],
        ROWS_FILE
    );
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            () = tokio::time::sleep(poll) => {
                let ran = tokio::task::spawn_blocking(move || {
                    let summary = sidecar.pass();
                    (sidecar, summary)
                })
                .await;
                let Ok((back, summary)) = ran else {
                    return Err(SidecarError::Io(std::io::Error::other("a sidecar pass panicked")));
                };
                sidecar = back;
                match summary {
                    Ok(s) if s.unexplained > 0 => eprintln!(
                        "kordlet sidecar: {} unexplained difference(s) between v1 and the Rust deciders; see {}",
                        s.unexplained, SHADOW_DIFF_FILE
                    ),
                    Ok(_) => {}
                    Err(error) => eprintln!("kordlet sidecar: a pass failed and will be retried: {error}"),
                }
            }
        }
    }
    let (report, verdict) = sidecar.shadow_report();
    println!(
        "kordlet sidecar: shadow gate over {} day(s): {} ({} decision(s) compared, {} unexplained)",
        report.days.len(),
        if verdict.passed { "passing" } else { "not passing" },
        verdict.counts.evaluated,
        verdict
            .counts
            .differences
            .get(&kordlet_compat_v1::shadow::DiffClass::Unexplained)
            .copied()
            .unwrap_or(0)
    );
    sidecar.stop().await;
    Ok(())
}

/// Runs the sidecar.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    let opts = match SidecarOpts::from_matches(matches, &env) {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("kordlet controller --sidecar: {error}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("kordlet controller --sidecar: no runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let served = runtime.block_on(serve(opts, Deps::production(), async {
        let _ = tokio::signal::ctrl_c().await;
    }));
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kordlet controller --sidecar: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(args: &[&str]) -> ArgMatches {
        let mut all = vec!["controller"];
        all.extend_from_slice(args);
        crate::controller::command().get_matches_from(all)
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    #[test]
    fn the_options_need_a_v1_database_and_a_loopback_address() {
        let env = env_of(&[("KORDLET_DATA_DIR", "/data/kordlet")]);
        let opts =
            SidecarOpts::from_matches(&matches(&["--sidecar", "--v1-db", "/v1/controller.sqlite3"]), &env).unwrap();
        assert_eq!(opts.v1_db, PathBuf::from("/v1/controller.sqlite3"));
        assert_eq!(opts.listen, "127.0.0.1:0".parse().unwrap());
        assert_eq!(opts.data_dir, PathBuf::from("/data/kordlet"));
        assert_eq!(opts.poll, DEFAULT_POLL);
        let given = SidecarOpts::from_matches(&matches(&["--sidecar", "--v1-db", "x", "--listen", "[::1]:8790"]), &env)
            .unwrap();
        assert_eq!(given.listen.port(), 8790);
        for (args, text) in [
            (vec!["--sidecar"], "--v1-db"),
            (vec!["--sidecar", "--v1-db", "x", "--listen", "0.0.0.0:80"], "loopback"),
            (vec!["--sidecar", "--v1-db", "x", "--listen", "nonsense"], "address"),
        ] {
            let error = SidecarOpts::from_matches(&matches(&args), &env)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(text), "{error}");
        }
    }

    #[test]
    fn the_poll_interval_is_bounded() {
        let args = matches(&["--sidecar", "--v1-db", "x"]);
        for bad in ["0", "7200", "soon"] {
            let env = move |key: &str| (key == "KORDLET_SIDECAR_POLL_SECS").then(|| bad.to_string());
            assert!(SidecarOpts::from_matches(&args, &env).is_err(), "{bad}");
        }
        let env = |key: &str| (key == "KORDLET_SIDECAR_POLL_SECS").then(|| "30".to_string());
        assert_eq!(
            SidecarOpts::from_matches(&args, &env).unwrap().poll,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn the_data_directory_follows_the_environment_then_the_platform() {
        let set = env_of(&[("KORDLET_DATA_DIR", "/elsewhere")]);
        assert_eq!(default_data_dir(&set), PathBuf::from("/elsewhere"));
        let home = env_of(&[
            ("HOME", "/home/user"),
            ("XDG_DATA_HOME", "/xdg"),
            ("LOCALAPPDATA", "/local"),
        ]);
        let dir = default_data_dir(&home);
        assert!(
            dir.ends_with("kordlet/sidecar") || dir.ends_with("kordlet\\sidecar"),
            "{dir:?}"
        );
        assert!(!dir.starts_with("/elsewhere"));
    }

    #[test]
    fn the_token_is_created_private_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let first = ensure_token(dir.path()).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(ensure_token(dir.path()).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A short or empty file is not a token: a new one is made.
        std::fs::write(dir.path().join(TOKEN_FILE), "short").unwrap();
        assert_ne!(ensure_token(dir.path()).unwrap(), "short");
    }

    #[test]
    fn row_counts_summarise_rows_per_day_by_kind() {
        let mut counts = RowCounts::default();
        counts.by_day.insert(
            "2026-01-01".into(),
            BTreeMap::from([("job.queued".to_string(), 3), ("run.created".to_string(), 1)]),
        );
        counts
            .by_day
            .insert("2026-01-02".into(), BTreeMap::from([("job.queued".to_string(), 8)]));
        let summary = counts.summary();
        assert_eq!(summary["rows"], 12);
        assert_eq!(summary["days"], 2);
        assert_eq!(summary["mean_rows_per_day"], 6.0);
        assert_eq!(summary["max_rows_per_day"], 8);
        assert_eq!(summary["top_kinds"][0], json!({"kind": "job.queued", "rows": 11}));
        assert_eq!(RowCounts::default().summary()["mean_rows_per_day"], Value::Null);
    }

    #[tokio::test]
    async fn a_failing_preflight_refuses_the_start_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = dir.path().join("controller.sqlite3");
        std::fs::write(&v1, b"not a database").unwrap();
        let data = dir.path().join("data");
        let opts = SidecarOpts {
            v1_db: v1,
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: data.clone(),
            v1_config: None,
            poll: DEFAULT_POLL,
            pragmas: Pragmas::default(),
        };
        let deps = Deps {
            preflight: Box::new(|_, _, _| Err("free space is 1 byte short".to_string())),
            clock: Arc::new(kordlet_proc::clock::SystemClock),
        };
        let error = Sidecar::start(opts, deps).await.err().expect("refused");
        assert!(
            matches!(&error, SidecarError::Preflight(text) if text.contains("1 byte")),
            "{error}"
        );
        assert!(!data.exists(), "a refused start must not create the data directory");
    }

    #[tokio::test]
    async fn a_missing_v1_database_is_a_usage_error() {
        let dir = tempfile::tempdir().unwrap();
        let opts = SidecarOpts {
            v1_db: dir.path().join("nope.sqlite3"),
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: dir.path().join("data"),
            v1_config: None,
            poll: DEFAULT_POLL,
            pragmas: Pragmas::default(),
        };
        let deps = Deps {
            preflight: Box::new(|_, _, _| Ok(())),
            clock: Arc::new(kordlet_proc::clock::SystemClock),
        };
        assert!(matches!(Sidecar::start(opts, deps).await, Err(SidecarError::Usage(_))));
    }

    #[tokio::test]
    async fn a_bad_configuration_is_refused_before_the_journal_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = dir.path().join("controller.sqlite3");
        std::fs::write(&v1, b"not a database").unwrap();
        let data = dir.path().join("data");
        let options = |v1_config: Option<PathBuf>| SidecarOpts {
            v1_db: v1.clone(),
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: data.clone(),
            v1_config,
            poll: DEFAULT_POLL,
            pragmas: Pragmas::default(),
        };
        let deps = || Deps {
            preflight: Box::new(|_, _, _| Ok(())),
            clock: Arc::new(kordlet_proc::clock::SystemClock),
        };
        // A v1 controller.json that is not JSON.
        let config = dir.path().join("controller.json");
        std::fs::write(&config, "{not json").unwrap();
        let error = Sidecar::start(options(Some(config)), deps())
            .await
            .err()
            .expect("refused");
        assert!(
            matches!(&error, SidecarError::Config(text) if text.contains("not valid JSON")),
            "{error}"
        );
        // A sidecar.toml with a threshold for the class that has none.
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(CONFIG_FILE), "[thresholds]\nunexplained = 1\n").unwrap();
        let error = Sidecar::start(options(None), deps()).await.err().expect("refused");
        assert!(
            matches!(&error, SidecarError::Config(text) if text.contains("unexplained")),
            "{error}"
        );
        assert!(
            !data.join("journal").exists(),
            "a refused start must not create the journal"
        );
    }

    #[test]
    fn the_production_preflight_is_contained_while_it_is_not_built() {
        // P1-23 fills `admin::preflight::run`; until then it panics, and the sidecar must refuse, not crash.
        let deps = Deps::production();
        let dir = tempfile::tempdir().unwrap();
        let verdict = (deps.preflight)(dir.path(), None, false);
        // Either the stub's message or a real verdict; never a panic out of the closure.
        assert!(verdict.is_ok() || verdict.is_err());
    }

    // ---- the whole sidecar, on a v1 database built by v1's own tables -------------------------------------------

    fn local(_: &Path) -> std::io::Result<kordlet_proc::FsKind> {
        Ok(kordlet_proc::FsKind::Local)
    }

    fn history(args: &[&str]) -> Value {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("p1_21_v1_history.py");
        let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
        let out = std::process::Command::new(python)
            .arg(script)
            .args(args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run python3");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(out.stdout.trim_ascii()).expect("the builder prints JSON")
    }

    async fn get(url: &str, token: Option<&str>) -> (u16, Value) {
        let client = kordlet_net::Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("test");
        let mut request = kordlet_net::Request::get(url).unwrap();
        if let Some(token) = token {
            request = request.bearer(token).unwrap();
        }
        let response = client.send(&grant, request).await.unwrap();
        (response.status.as_u16(), response.json().unwrap_or(Value::Null))
    }

    async fn pass(sidecar: Sidecar) -> (Sidecar, PassSummary) {
        tokio::task::spawn_blocking(move || {
            let mut sidecar = sidecar;
            let summary = sidecar.pass().expect("a pass");
            (sidecar, summary)
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_sidecar_imports_serves_the_read_surfaces_and_follows_v1() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("v1");
        history(&["build", data.to_str().unwrap()]);
        let side = dir.path().join("sidecar");
        let opts = SidecarOpts {
            v1_db: data.join("controller.sqlite3"),
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: side.clone(),
            v1_config: None,
            poll: DEFAULT_POLL,
            pragmas: Pragmas {
                fs_check: local,
                ..Pragmas::default()
            },
        };
        let deps = Deps {
            preflight: Box::new(|_, _, _| Ok(())),
            clock: Arc::new(kordlet_proc::clock::SystemClock),
        };
        let sidecar = Sidecar::start(opts, deps).await.expect("starts");
        assert!(sidecar.addr.ip().is_loopback());
        let token = ensure_token(&side).unwrap();
        let url = sidecar.url();

        // Every blocked run has a typed cause.
        let (status, stops) = get(&format!("{url}/api/v2/stops"), Some(&token)).await;
        assert_eq!(status, 200, "{stops}");
        assert_eq!(stops["count"], 3, "{stops}");
        for stop in stops["stops"].as_array().unwrap() {
            assert!(stop["cause"].is_object() || stop["gate"].is_string(), "{stop}");
        }
        let quota = stops["stops"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["run_id"] == "run-2")
            .unwrap();
        assert_eq!(quota["cause"]["class"], "quota", "{quota}");

        // The T0 answer reads live state.
        let (status, card) = get(&format!("{url}/api/v2/ask?q=how%20is%20it%20going"), Some(&token)).await;
        assert_eq!(status, 200, "{card}");
        assert_eq!(card["summary"]["tasks_in_flight"], 1, "{card}");
        assert_eq!(card["summary"]["agents_working"], 1);
        assert_eq!(card["summary"]["machines_total"], 2);
        assert_eq!(card["summary"]["needs_you"], 3);
        assert_eq!(card["running"][0]["task"], "Add CSV export");

        // The time ledger sums to the card's wall-clock.
        let (status, time) = get(&format!("{url}/api/v2/time?card=card-1"), Some(&token)).await;
        assert_eq!(status, 200, "{time}");
        let sum: f64 = time["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["seconds"].as_f64().unwrap())
            .sum();
        assert!((sum - time["wall_clock_s"].as_f64().unwrap()).abs() < 1e-6, "{time}");
        assert!(time["totals"]["queued"].as_f64().unwrap() > 0.0);
        assert!(time["totals"]["executing.agent"].as_f64().unwrap() >= 90.0, "{time}");
        assert_eq!(time["unattributed_s"], 0.0);

        // `kordlet ask` and `kordlet stops` find the sidecar through its own files and read what it serves.
        let side_dir = side.display().to_string();
        let env = move |key: &str| (key == "KORDLET_DATA_DIR").then(|| side_dir.clone());
        let asked = crate::owner::ask::command().get_matches_from(["ask", "status"]);
        let found = crate::owner::ask::endpoint(&asked, &env).expect("the sidecar's files name its address and token");
        assert_eq!(found.url, url);
        assert_eq!(found.token, token);
        let (stops_reply, ask_reply) = std::thread::spawn(move || {
            (
                crate::owner::ask::fetch(&found, "/api/v2/stops"),
                crate::owner::ask::fetch(
                    &found,
                    &format!("/api/v2/ask?q={}", crate::owner::ask::encode("what is stuck?")),
                ),
            )
        })
        .join()
        .unwrap();
        let (status, body) = stops_reply.unwrap();
        assert_eq!(status, 200);
        let listing = crate::owner::status::render_stops(&body);
        assert!(listing.starts_with("3 blocked runs"), "{listing}");
        assert!(listing.contains("quota."), "{listing}");
        let (status, body) = ask_reply.unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["intent"], "stops");
        assert!(crate::owner::ask::render_answer(&body).contains("Needs you:"));

        // Nothing without the token, and nothing that writes.
        assert_ne!(get(&format!("{url}/api/v2/stops"), None).await.0, 200);
        assert_ne!(get(&format!("{url}/api/v2/stops"), Some("wrong")).await.0, 200);
        let client = kordlet_net::Client::new(NetPolicy::new());
        let post = kordlet_net::Request::post(&format!("{url}/api/v2/stops"))
            .unwrap()
            .bearer(&token)
            .unwrap()
            .json(&json!({}));
        let refused = client.send(&LiveGrant::issue("test"), post).await.unwrap();
        assert_eq!(refused.status.as_u16(), 404);
        // The sidecar's own files exist and say what they should.
        let info: Value = serde_json::from_slice(&std::fs::read(side.join(INFO_FILE)).unwrap()).unwrap();
        assert_eq!(info["url"], url);
        let rows: Value = serde_json::from_slice(&std::fs::read(side.join(ROWS_FILE)).unwrap()).unwrap();
        assert!(rows["rows"].as_u64().unwrap() >= 22, "{rows}");
        assert!(rows["days"].as_u64().unwrap() >= 1);

        // v1 moves on: a step finishes, another is claimed, one more run blocks.
        history(&["step", data.to_str().unwrap()]);
        let (sidecar, summary) = pass(sidecar).await;
        assert!(summary.appended > 0, "{summary:?}");
        assert!(
            summary.compared + summary.skipped >= 1,
            "the claim was not looked at: {summary:?}"
        );
        let (_, stops) = get(&format!("{url}/api/v2/stops"), Some(&token)).await;
        assert_eq!(stops["count"], 4, "{stops}");
        let (_, card) = get(&format!("{url}/api/v2/ask?q=status"), Some(&token)).await;
        assert_eq!(card["running"][0]["stage"], "test", "{card}");
        let report: Value = serde_json::from_slice(&std::fs::read(side.join(SHADOW_REPORT_FILE)).unwrap()).unwrap();
        assert!(report["gate"].is_object(), "{report}");
        // A quiet pass appends nothing.
        let (sidecar, quiet) = pass(sidecar).await;
        assert_eq!(quiet.appended, 0, "{quiet:?}");
        // The controller on the journal cannot write: it refuses commands, and starting it journaled nothing of its own.
        let refused = sidecar
            .handle
            .submit(Submission::new(
                Command::System(SystemCmd::Tick),
                kordlet_domain::Actor::system(),
            ))
            .await;
        assert!(refused.is_err(), "the sidecar's controller accepted a command");
        let own: Vec<String> = sidecar
            .journal
            .readers()
            .events_after(0, 100_000)
            .unwrap()
            .into_iter()
            .filter(|e| e.cause.as_deref() != Some("v1-import"))
            .map(|e| e.kind)
            .collect();
        assert!(own.is_empty(), "the controller journaled events of its own: {own:?}");
        // The journal is a copy: the v1 database was only read.
        assert!(side.join("journal").join("journal.db").is_file());
        sidecar.stop().await;
    }
}
