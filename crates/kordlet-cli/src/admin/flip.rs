//! `kordlet admin flip`: moves authority from the v1 controller to this one (`kordlet_compat_v1::flip`).
//!
//! The controller must be stopped: the command holds the data directory's lock. It pauses and resumes v1 through
//! `POST /api/v1/control` with the admin token, reads v1's running jobs from its database read-only, and runs the
//! disk preflight itself. It never stops or starts a service: for stopping v1, starting it again on an abort, and
//! starting the Rust controller on v1's addresses it prints what to do and waits for `done` on standard input, or
//! runs the argv named for that hook in `--exec-hooks <file>` (JSON: `{"stop_v1": [...], "start_v1": [...],
//! "bind_rust": [...]}`). A hook runs as a bounded command whose process tree ends with it, so `bind_rust` starts the
//! Rust controller through the service manager (`systemctl --user start ...`), never as its own child. `--dry-run`
//! runs steps 1 to 5 against copies of the journal and of the v1 database in a
//! scratch directory, which is removed afterwards.

use std::collections::BTreeMap;
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_compat_v1::flip::{self, FlipOpts, Hooks, RunningJob};
use kordlet_compat_v1::manifest::ImportOpts;
use kordlet_journal::db::Pragmas;
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use kordlet_types::Clock;
use serde_json::{Value, json};

use super::preflight;
use crate::config::{self, Failure};
use crate::controller;

/// The `flip` command.
pub fn command() -> Command {
    config::target_args(Command::new("flip"))
        .about("Move authority from the v1 controller to this controller")
        .arg(
            Arg::new("v1-url")
                .long("v1-url")
                .value_name("URL")
                .help("URL of the v1 controller")
                .required(true),
        )
        .arg(
            Arg::new("v1-db")
                .long("v1-db")
                .value_name("PATH")
                .help("The v1 database")
                .required(true),
        )
        .arg(
            Arg::new("wait-bound")
                .long("wait-bound")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u64))
                .help("How long to wait for running jobs (default 600)"),
        )
        .arg(
            Arg::new("swap-budget")
                .long("swap-budget")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u64))
                .help("How long the swap may take (default 45)"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Run the first steps against a copy"),
        )
        .arg(
            Arg::new("pin")
                .long("pin")
                .value_name("DIR")
                .help("Copy the v1 tree at DIR into v1-handback/source/ first (what a handback runs)"),
        )
        .arg(
            Arg::new("exec-hooks")
                .long("exec-hooks")
                .value_name("FILE")
                .help("Hooks to run instead of asking on stdin"),
        )
}

/// The real hooks.
struct Real {
    data_dir: PathBuf,
    v1_db: PathBuf,
    v1_url: String,
    token: String,
    grant: LiveGrant,
    runtime: tokio::runtime::Runtime,
    exec: BTreeMap<String, Vec<String>>,
    /// Wall time (ms) and the continuous clock (us) when this process started: [`flip::Hooks::now_ms`] counts from both.
    started: (u64, u64),
    pragmas: Pragmas,
    /// The data directory's lock, held until the Rust controller is started on it.
    lock: Option<kordlet_proc::StateLock>,
}

impl Real {
    fn control(&self, paused: bool) -> Result<(), String> {
        let mut policy = NetPolicy::new().with_timeout(Duration::from_secs(20));
        if let Some((host, port)) = kordlet_worker::v1_client::url_host_port(&self.v1_url) {
            policy = policy.allow_http(&host, port);
        }
        let client = Client::try_new(policy).map_err(|e| e.to_string())?;
        let url = format!("{}/api/v1/control", self.v1_url.trim_end_matches('/'));
        let req = Request::post(&url)
            .map(|r| r.json(&json!({"paused": paused})))
            .and_then(|r| r.bearer(&self.token))
            .map_err(|e| e.to_string())?;
        let resp = self
            .runtime
            .block_on(client.send(&self.grant, req))
            .map_err(|e| format!("v1 did not answer: {e}"))?;
        if resp.is_success() {
            Ok(())
        } else {
            Err(format!("v1 answered {}", resp.status.as_u16()))
        }
    }

    /// Runs the hook's argv from `--exec-hooks`, or asks on stdin.
    fn act(&self, hook: &str, what: &str) -> Result<(), String> {
        if let Some(argv) = self.exec.get(hook) {
            let cmd = kordlet_proc::BoundedCommand::new(argv, ".", Duration::from_secs(120));
            let mut sink = kordlet_proc::run::NullSink;
            return match kordlet_proc::run(&cmd, &mut sink, &kordlet_proc::CancelToken::new()) {
                Ok(r) if r.success() => Ok(()),
                Ok(r) => Err(format!("the {hook} hook exited {:?}", r.exit_code)),
                Err(e) => Err(format!("the {hook} hook: {e}")),
            };
        }
        eprintln!("\nkordlet admin flip: {what}\nType `done` when it is done, or `abort`.");
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.trim() == "done" {
            Ok(())
        } else {
            Err(format!("{hook} was not confirmed"))
        }
    }
}

impl Hooks for Real {
    fn preflight(&mut self) -> Result<String, String> {
        preflight::run(&self.data_dir, Some(&self.v1_db), true)
            .map(|r| format!("disk preflight passed: {} bytes free, {} required", r.free, r.required))
            .map_err(|e| e.to_string())
    }
    fn pause_v1(&mut self) -> Result<(), String> {
        self.control(true)
    }
    fn resume_v1(&mut self) -> Result<(), String> {
        self.control(false)
    }
    fn running_jobs(&mut self) -> Result<Vec<RunningJob>, String> {
        flip::v1_running_jobs(&self.v1_db, &self.pragmas)
    }
    fn stop_v1(&mut self) -> Result<(), String> {
        self.act("stop_v1", "Stop the Python controller now and confirm it exited.")
    }
    fn start_v1(&mut self) -> Result<(), String> {
        self.act(
            "start_v1",
            "The flip aborted. Start the Python controller again on its untouched database.",
        )
    }
    fn release(&mut self) {
        self.lock = None;
    }
    fn bind_rust(&mut self) -> Result<(), String> {
        self.act(
            "bind_rust",
            "Authority is taken. Start the Rust controller on v1's addresses and disable the old service.",
        )
    }
    fn now_ms(&mut self) -> u64 {
        // The wall time this process started at, so a resumed run measures the swap budget from the same start as the
        // run that stopped v1, advanced by a clock that never steps back and counts while the machine sleeps: a wall
        // clock stepped back during the flip neither stalls nor shortens the flip's elapsed time.
        let (wall_ms, continuous_us) = self.started;
        wall_ms + kordlet_proc::continuous_us().saturating_sub(continuous_us) / 1000
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

fn read_exec_hooks(path: Option<&Path>) -> Result<BTreeMap<String, Vec<String>>, Failure> {
    let Some(path) = path else {
        return Ok(BTreeMap::new());
    };
    let bytes = std::fs::read(path).map_err(|e| Failure(format!("cannot read {}: {}", path.display(), e.kind())))?;
    let hooks: BTreeMap<String, Vec<String>> =
        serde_json::from_slice(&bytes).map_err(|e| Failure(format!("{} is not a hooks file: {e}", path.display())))?;
    for (name, argv) in &hooks {
        if !["stop_v1", "start_v1", "bind_rust"].contains(&name.as_str()) || argv.is_empty() {
            return Err(Failure(format!("unknown or empty hook {name:?}")));
        }
    }
    Ok(hooks)
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_flip(matches: &ArgMatches) -> Result<Value, Failure> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let target = config::target(matches)?;
    let cfg = target
        .config
        .as_ref()
        .ok_or_else(|| Failure("the flip needs the controller's kordlet.toml (--config)".into()))?;
    let grant = LiveGrant::issue("admin flip");
    let token = kordlet_secrets::file::read_file(&grant, &cfg.secrets.admin_token_file)
        .map_err(|e| Failure(format!("cannot read the admin token: {e}")))?;
    let token = String::from_utf8_lossy(token.expose()).trim().to_string();
    let v1_db = cwd.join(matches.get_one::<String>("v1-db").map_or("", String::as_str));
    let dry = matches.get_flag("dry-run");
    let head_key = cfg.head_key(&grant)?;
    let floor = cfg.limits.disk_floor_mib * 1024 * 1024;
    let clock = Arc::new(kordlet_proc::clock::SystemClock);
    let now = clock.now();

    let lock = controller::lock_data_dir(&target.data_dir)?;
    if let Some(root) = matches.get_one::<String>("pin") {
        flip::pin_v1_tree(&cwd.join(root), &target.data_dir)
            .map_err(|e| Failure(format!("cannot pin the v1 tree: {e}")))?;
        // What the handover socket compares with before it builds a bridge from the pinned tree.
        kordlet_compat_v1::bridge::record_pinned_digest(&target.data_dir)
            .map_err(|e| Failure(format!("cannot record the pinned v1 tree's digest: {e}")))?;
    }
    let live = controller::open_journal(&target.data_dir, clock.clone(), head_key.clone(), floor)?;
    // A dry run works on a copy of the journal and of the v1 database, and keeps nothing.
    let (journal, v1_for_flip, _scratch) = if dry {
        let dir = std::env::temp_dir().join(format!("kordlet-flip-dry-{}", std::process::id()));
        kordlet_proc::private_dir(&dir).map_err(|e| Failure(e.to_string()))?;
        let scratch = Scratch(dir.clone());
        kordlet_journal::backup::backup(&live, &dir.join("journal")).map_err(|e| Failure(e.to_string()))?;
        live.close();
        let copy = dir.join("v1").join("controller.sqlite3");
        kordlet_proc::private_dir(copy.parent().unwrap_or(&dir)).map_err(|e| Failure(e.to_string()))?;
        drop(kordlet_compat_v1::manifest::snapshot(
            &v1_db,
            &copy,
            &Pragmas::default(),
        )?);
        let journal = controller::open_journal(&dir.join("journal"), clock, None, 0)?;
        // The pinned tree is checked where the real flip looks for it.
        let pinned = target.data_dir.join(flip::PINNED_SOURCE);
        if pinned.is_dir() {
            copy_tree(&pinned, &dir.join("journal").join(flip::PINNED_SOURCE)).map_err(|e| Failure(e.to_string()))?;
        }
        (journal, copy, Some(scratch))
    } else {
        (live, v1_db.clone(), None)
    };
    let opts = FlipOpts {
        v1_db: v1_for_flip,
        wait_bound: Duration::from_secs(matches.get_one::<u64>("wait-bound").copied().unwrap_or(600)),
        swap_budget: Duration::from_secs(matches.get_one::<u64>("swap-budget").copied().unwrap_or(45)),
        dry_run: dry,
        import: ImportOpts::default(),
        holder: format!("controller:{}", cfg.server.addr),
        now,
    };
    let mut hooks = Real {
        data_dir: target.data_dir.clone(),
        v1_db,
        v1_url: matches.get_one::<String>("v1-url").cloned().unwrap_or_default(),
        token,
        grant,
        runtime: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Failure(e.to_string()))?,
        exec: read_exec_hooks(matches.get_one::<String>("exec-hooks").map(|p| cwd.join(p)).as_deref())?,
        started: (
            (kordlet_proc::clock::wall_us().0 / 1000).max(0) as u64,
            kordlet_proc::continuous_us(),
        ),
        pragmas: Pragmas::default(),
        lock: Some(lock),
    };
    let result = flip::run(journal, &opts, &mut hooks);
    let report = result.map_err(|e| Failure(e.to_string()))?;
    Ok(serde_json::to_value(&report)?)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Runs the `flip` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish(
        "flip",
        run_flip(matches).map(|report| {
            println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exec_hooks_file_names_only_the_three_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        std::fs::write(&path, r#"{"stop_v1": ["true"], "bind_rust": ["true"]}"#).unwrap();
        assert_eq!(read_exec_hooks(Some(&path)).unwrap().len(), 2);
        std::fs::write(&path, r#"{"rm_everything": ["true"]}"#).unwrap();
        assert!(read_exec_hooks(Some(&path)).is_err());
        std::fs::write(&path, r#"{"stop_v1": []}"#).unwrap();
        assert!(read_exec_hooks(Some(&path)).is_err());
        assert!(read_exec_hooks(None).unwrap().is_empty());
    }
}
