//! `kordlet run-current`: the launcher that supervises the current version (`ARCHITECTURE.md` 10.3).
//!
//! # Layout
//!
//! `<install>/versions/<version>/kordlet[.exe]`, `<install>/current.json` ([`Slots`]) and the launcher itself. The
//! service definition runs `kordlet run-current <role>` and never changes.
//!
//! # Rules
//!
//! - A `pending` version is started once: the launcher records it as `current` before starting it, so a launcher that
//!   dies meanwhile never starts it a second time as a fresh trial.
//! - The new version must call [`commit`] within the deadline (after it registered and passed its probe). If it
//!   exits first or the deadline passes, the launcher stops it, marks it failed (never retried) and starts `previous`.
//! - A pre-migration backup recorded with the trial is restored together with `previous` only then, while nothing has
//!   committed since. After the first commit the backup is dropped and never restored: a later revert runs the old
//!   binary on the newer database (R13).
//! - A committed version that exits is restarted with a growing pause, unless it left a `pending` version to start.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgMatches, Command};
use serde::{Deserialize, Serialize};

use super::handoff::{self, StopFlag};

/// The state file.
pub const CURRENT_FILE: &str = "current.json";
/// The environment variable that names the file a supervised child writes its version to when it commits.
pub const COMMIT_ENV: &str = "KORDLET_LAUNCHER_COMMIT";
/// The environment variable that names the slot version the launcher started.
pub const VERSION_ENV: &str = "KORDLET_LAUNCHER_VERSION";
/// How long a new version has to commit.
pub const COMMIT_DEADLINE: Duration = Duration::from_secs(180);
/// The exit code that asks the service manager to start the launcher again.
pub const RESTART_EXIT: u8 = 75;
/// How often the launcher looks at its child.
const TICK: Duration = Duration::from_millis(200);
/// The longest pause before restarting a committed version that exited.
const MAX_RESTART_PAUSE: Duration = Duration::from_secs(60);

/// A pre-migration backup: `from` replaces `to` if the trial fails before it commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// `<install>/current.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slots {
    /// The version that runs.
    pub current: Option<String>,
    /// The last committed version before `current`, the revert target.
    pub previous: Option<String>,
    /// The version to try next.
    pub pending: Option<String>,
    /// The last version that committed. `current` is on trial while it differs.
    pub committed: Option<String>,
    /// Versions that failed their trial; never retried.
    #[serde(default)]
    pub failed: Vec<String>,
    /// The backup to restore if the trial of `current` fails.
    #[serde(default)]
    pub backup: Option<Backup>,
}

/// What to do after a trial failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revert {
    pub failed: String,
    pub to: Option<String>,
    pub restore: Option<Backup>,
}

impl Slots {
    /// Reads `current.json`; a missing file is an empty state.
    pub fn load(install: &Path) -> Result<Slots, String> {
        let path = install.join(CURRENT_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{} is not valid: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Slots::default()),
            Err(e) => Err(format!("cannot read {}: {}", path.display(), e.kind())),
        }
    }

    /// Writes `current.json` atomically.
    pub fn save(&self, install: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        kordlet_proc::atomic_write(&install.join(CURRENT_FILE), &bytes, false)
            .map_err(|e| format!("cannot write {}: {e}", install.join(CURRENT_FILE).display()))
    }

    /// Whether `current` has not committed yet.
    pub fn on_trial(&self) -> bool {
        self.current.is_some() && self.current != self.committed
    }

    /// Makes `pending` the current version, once; returns it. A pending version that failed before is dropped.
    pub fn promote(&mut self) -> Option<String> {
        let next = self.pending.take()?;
        if self.failed.contains(&next) || Some(&next) == self.current.as_ref() {
            return None;
        }
        if !self.on_trial() {
            self.previous = self.current.take();
        }
        self.current = Some(next.clone());
        Some(next)
    }

    /// Records that `version` committed. A commit of another version than `current` is ignored.
    pub fn commit(&mut self, version: &str) -> bool {
        if self.current.as_deref() != Some(version) {
            return false;
        }
        self.committed = Some(version.to_string());
        self.backup = None;
        true
    }

    /// The trial of `current` failed: marks it failed and goes back to `previous`, with the backup to restore.
    pub fn fail_trial(&mut self) -> Option<Revert> {
        if !self.on_trial() {
            return None;
        }
        let failed = self.current.take()?;
        if !self.failed.contains(&failed) {
            self.failed.push(failed.clone());
        }
        self.current = self.previous.clone();
        if self.current.is_some() {
            self.committed = self.current.clone();
        }
        Some(Revert {
            failed,
            to: self.current.clone(),
            restore: self.backup.take(),
        })
    }
}

/// Writes the commit of a supervised child: called by a role once it is healthy. Does nothing when not supervised.
pub fn commit() -> std::io::Result<bool> {
    match (std::env::var_os(COMMIT_ENV), std::env::var(VERSION_ENV)) {
        (Some(path), Ok(version)) => {
            kordlet_proc::atomic_write(Path::new(&path), version.as_bytes(), false)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The binary of a version.
pub use kordlet_worker::update::binary;

/// A running child, as the supervisor sees it.
pub trait Child {
    /// `Some(success)` once it exited.
    fn exited(&mut self) -> Option<bool>;
    /// Stops it: the polite signal, `grace`, then the kill.
    fn stop(&mut self, grace: Duration);
}

/// Starts children and passes time; the production one spawns processes and sleeps.
pub trait Host {
    fn start(
        &mut self,
        binary: &Path,
        version: &str,
        role: &str,
        args: &[String],
        commit_file: &Path,
    ) -> std::io::Result<Box<dyn Child>>;
    /// Waits `d` (a test moves its clock instead).
    fn sleep(&mut self, d: Duration);
    /// Restores a backup; the production one moves `to` aside and copies `from` in its place.
    fn restore(&mut self, backup: &Backup) -> std::io::Result<()>;
    /// Reports a revert (the production one logs it).
    fn report(&mut self, line: &str);
}

/// How one supervised run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// The launcher was told to stop.
    Stopped,
    /// There is no version to run.
    Nothing,
}

/// Supervises `role` until told to stop or nothing is left to run.
pub fn supervise(
    install: &Path,
    role: &str,
    args: &[String],
    deadline: Duration,
    host: &mut dyn Host,
    stop: &StopFlag,
) -> Result<Ended, String> {
    let commit_file = install.join("run").join(format!("{role}.commit"));
    let mut pause = Duration::from_secs(1);
    loop {
        if stop.requested() {
            return Ok(Ended::Stopped);
        }
        let mut slots = Slots::load(install)?;
        let before = slots.clone();
        slots.promote();
        // Saved also when a pending version that failed before was dropped, so it is not seen again.
        if slots != before {
            slots.save(install)?;
        }
        let Some(version) = slots.current.clone() else {
            return Ok(Ended::Nothing);
        };
        let trial = slots.on_trial();
        if let Some(dir) = commit_file.parent() {
            kordlet_proc::private_dir(dir).map_err(|e| e.to_string())?;
        }
        let _ = std::fs::remove_file(&commit_file);
        let started = host.start(&binary(install, &version), &version, role, args, &commit_file);
        let outcome = match started {
            Ok(mut child) => watch(
                &mut *child,
                Watching {
                    install,
                    commit_file: &commit_file,
                    version: &version,
                    trial,
                    deadline,
                },
                host,
                stop,
            ),
            Err(e) => {
                host.report(&format!("cannot start {version}: {e}"));
                Watched::Failed
            }
        };
        let mut slots = Slots::load(install)?;
        match outcome {
            Watched::Stopped => return Ok(Ended::Stopped),
            Watched::Committed => {
                slots.commit(&version);
                slots.save(install)?;
                pause = Duration::from_secs(1);
                continue_after_exit(&slots, host, &mut pause);
            }
            Watched::Failed if trial => {
                if let Some(revert) = slots.fail_trial() {
                    slots.save(install)?;
                    host.report(&format!(
                        "version {} failed its trial; going back to {}",
                        revert.failed,
                        revert.to.as_deref().unwrap_or("nothing")
                    ));
                    if let Some(backup) = &revert.restore
                        && let Err(e) = host.restore(backup)
                    {
                        host.report(&format!("cannot restore the pre-migration backup: {e}"));
                    }
                }
            }
            Watched::Failed => continue_after_exit(&slots, host, &mut pause),
        }
    }
}

/// After a committed version exited: start a pending version at once, otherwise pause before the restart.
fn continue_after_exit(slots: &Slots, host: &mut dyn Host, pause: &mut Duration) {
    if slots.pending.is_none() {
        host.sleep(*pause);
        *pause = (*pause * 2).min(MAX_RESTART_PAUSE);
    }
}

enum Watched {
    /// It committed (on trial) and later exited, or it was committed already and exited.
    Committed,
    /// It exited or missed its deadline before committing.
    Failed,
    Stopped,
}

/// What [`watch`] looks at.
struct Watching<'a> {
    install: &'a Path,
    commit_file: &'a Path,
    version: &'a str,
    trial: bool,
    deadline: Duration,
}

/// Records a commit in `current.json` at once, so a launcher stopped or restarted afterwards never treats the
/// committed version as on trial again (and never restores its backup).
fn persist_commit(install: &Path, version: &str, host: &mut dyn Host) {
    let saved = Slots::load(install).and_then(|mut slots| {
        if slots.commit(version) {
            slots.save(install)
        } else {
            Ok(())
        }
    });
    if let Err(e) = saved {
        host.report(&format!("cannot record the commit of {version}: {e}"));
    }
}

fn watch(child: &mut dyn Child, w: Watching<'_>, host: &mut dyn Host, stop: &StopFlag) -> Watched {
    let Watching {
        install,
        commit_file,
        version,
        trial,
        deadline,
    } = w;
    let mut waited = Duration::ZERO;
    let mut committed = !trial;
    let seen = |file: &Path| std::fs::read_to_string(file).is_ok_and(|v| v.trim() == version);
    loop {
        if !committed && seen(commit_file) {
            committed = true;
            persist_commit(install, version, host);
        }
        if stop.requested() {
            child.stop(handoff::GRACE);
            return Watched::Stopped;
        }
        if let Some(_success) = child.exited() {
            // A last look: a child that committed and exited at once still counts as committed.
            if !committed && seen(commit_file) {
                committed = true;
                persist_commit(install, version, host);
            }
            return if committed { Watched::Committed } else { Watched::Failed };
        }
        if !committed && waited >= deadline {
            child.stop(handoff::GRACE);
            return Watched::Failed;
        }
        host.sleep(TICK);
        waited += TICK;
    }
}

/// The production host: real processes.
struct System;

struct Proc(kordlet_proc::tree::Spawned);

impl Child for Proc {
    fn exited(&mut self) -> Option<bool> {
        // Reaped through the tree, so neither `stop` nor dropping it signals the pid afterwards.
        match self.0.reap_if_exited() {
            Ok(Some(status)) => Some(status.success()),
            Ok(None) => None,
            Err(_) => Some(false),
        }
    }

    fn stop(&mut self, grace: Duration) {
        let _ = self.0.stop(grace);
        let _ = self.0.child_mut().wait();
    }
}

impl Host for System {
    fn start(
        &mut self,
        binary: &Path,
        version: &str,
        role: &str,
        args: &[String],
        commit_file: &Path,
    ) -> std::io::Result<Box<dyn Child>> {
        let mut cmd = std::process::Command::new(binary);
        cmd.arg(role);
        // The worker role's entry is `kordlet worker run`; the others take their arguments directly.
        if role == "worker" {
            cmd.arg("run");
        }
        cmd.args(args).env(COMMIT_ENV, commit_file).env(VERSION_ENV, version);
        let spawned = kordlet_proc::tree::Spawned::start(cmd, kordlet_proc::WindowMode::Inherit)?;
        Ok(Box::new(Proc(spawned)))
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn restore(&mut self, backup: &Backup) -> std::io::Result<()> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let aside = PathBuf::from(format!("{}.reverted-{stamp}", backup.to.display()));
        if backup.to.exists() {
            std::fs::rename(&backup.to, &aside)?;
        }
        copy_tree(&backup.from, &backup.to)
    }

    fn report(&mut self, line: &str) {
        eprintln!("kordlet run-current: {line}");
        tracing::warn!(target: "kordlet::launcher", "{line}");
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    kordlet_proc::private_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// The `run-current` command.
pub fn command() -> Command {
    Command::new("run-current")
        .about("Supervise the current version of a role")
        .arg(
            Arg::new("role")
                .value_name("ROLE")
                .help("The role to run: controller, worker or eval")
                .required(true),
        )
        .arg(
            Arg::new("install")
                .long("install")
                .value_name("DIR")
                .help("The install directory (default: the launcher's own directory)"),
        )
        .arg(
            Arg::new("commit-deadline")
                .long("commit-deadline")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u64))
                .help("How long a new version has to commit"),
        )
        .arg(
            Arg::new("args")
                .value_name("ARGS")
                .num_args(0..)
                .last(true)
                .help("Arguments passed to the role, after --"),
        )
}

/// The launcher's own update (`selfupdate`): counts this start of a launcher on trial and reverts one that never
/// reported healthy; installs a newer launcher when the pending release needs one. `Some` is the exit code when the
/// launcher must exit so the service manager starts the other launcher.
fn launcher_update(install: &Path) -> Option<ExitCode> {
    use super::selfupdate::{self, OnStart, Platform, RealFs};
    let launcher = std::env::current_exe().ok()?;
    let platform = Platform::this();
    match selfupdate::on_start(&mut RealFs, platform, &launcher) {
        Ok(OnStart::Run) => {}
        Ok(OnStart::Reverted { failed }) => {
            eprintln!("kordlet run-current: launcher {failed} never reported healthy; the previous launcher is back");
            return Some(ExitCode::FAILURE);
        }
        Err(e) => eprintln!("kordlet run-current: cannot read the launcher's trial marker: {e}"),
    }
    let slots = match Slots::load(install) {
        Ok(slots) => slots,
        Err(e) => {
            eprintln!("kordlet run-current: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    // Reading the state file is as far as a launcher must get to be healthy; the child has its own trial.
    let _ = selfupdate::healthy(&mut RealFs, &launcher);
    let pending = slots
        .pending
        .as_deref()
        .filter(|p| !slots.failed.iter().any(|f| f == p))?;
    let manifest = kordlet_worker::update::installed_manifest(install, pending)?;
    if !selfupdate::needed(&manifest.min_launcher) {
        return None;
    }
    // The same bytes again would only restart this launcher forever.
    let candidate = binary(install, pending);
    if std::fs::read(&candidate).ok() == std::fs::read(&launcher).ok() {
        return None;
    }
    match selfupdate::replace(&mut RealFs, platform, &launcher, &candidate, pending) {
        Ok(()) => {
            eprintln!("kordlet run-current: installed launcher {pending}; restarting");
            // Not a clean exit: a scheduled task restarts only a failed one.
            Some(ExitCode::from(RESTART_EXIT))
        }
        Err(e) => {
            eprintln!("kordlet run-current: cannot install launcher {pending}: {e}; keeping this one");
            None
        }
    }
}

/// Runs the `run-current` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let role = matches.get_one::<String>("role").cloned().unwrap_or_default();
    if !["controller", "worker", "eval", "fx"].contains(&role.as_str()) {
        eprintln!("kordlet run-current: unknown role {role}");
        return ExitCode::FAILURE;
    }
    let install = match matches.get_one::<String>("install") {
        Some(dir) => PathBuf::from(dir),
        None => match std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            Some(dir) => dir,
            None => {
                eprintln!("kordlet run-current: cannot find the install directory; pass --install");
                return ExitCode::FAILURE;
            }
        },
    };
    let deadline = matches
        .get_one::<u64>("commit-deadline")
        .map_or(COMMIT_DEADLINE, |s| Duration::from_secs(*s));
    let args: Vec<String> = matches
        .get_many::<String>("args")
        .map(|a| a.cloned().collect())
        .unwrap_or_default();
    if let Some(code) = launcher_update(&install) {
        return code;
    }
    let stop = StopFlag::new();
    handoff::on_termination(stop.clone());
    match supervise(&install, &role, &args, deadline, &mut System, &stop) {
        Ok(Ended::Stopped) => ExitCode::SUCCESS,
        Ok(Ended::Nothing) => {
            eprintln!("kordlet run-current: no version is installed in {}", install.display());
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("kordlet run-current: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// What a scripted child does.
    #[derive(Clone, Copy)]
    enum Script {
        /// Commits after `ticks` ticks and then runs until stopped (or exits after `exit_after` ticks).
        Commit { ticks: u32, exit_after: Option<u32> },
        /// Exits after `ticks` ticks without committing.
        Crash { ticks: u32 },
        /// Never commits, never exits.
        Hang,
    }

    struct Fake {
        script: Script,
        ticks: Rc<std::cell::Cell<u32>>,
        commit_file: PathBuf,
        version: String,
        stopped: Rc<std::cell::Cell<bool>>,
    }

    use std::rc::Rc;

    impl Child for Fake {
        fn exited(&mut self) -> Option<bool> {
            let t = self.ticks.get();
            match self.script {
                Script::Commit { ticks, exit_after } => {
                    if t >= ticks {
                        std::fs::write(&self.commit_file, &self.version).unwrap();
                    }
                    exit_after.filter(|e| t >= *e).map(|_| true)
                }
                Script::Crash { ticks } => (t >= ticks).then_some(false),
                Script::Hang => None,
            }
        }
        fn stop(&mut self, _grace: Duration) {
            self.stopped.set(true);
        }
    }

    struct FakeHost {
        scripts: VecDeque<(String, Script)>,
        started: Vec<String>,
        ticks: Rc<std::cell::Cell<u32>>,
        slept: Duration,
        restored: Vec<Backup>,
        reports: Vec<String>,
        stop: StopFlag,
        stop_after_starts: usize,
        stopped: Rc<std::cell::Cell<bool>>,
    }

    impl FakeHost {
        fn new(scripts: Vec<(&str, Script)>, stop: &StopFlag, stop_after_starts: usize) -> Self {
            FakeHost {
                scripts: scripts.into_iter().map(|(v, s)| (v.to_string(), s)).collect(),
                started: Vec::new(),
                ticks: Rc::new(std::cell::Cell::new(0)),
                slept: Duration::ZERO,
                restored: Vec::new(),
                reports: Vec::new(),
                stop: stop.clone(),
                stop_after_starts,
                stopped: Rc::new(std::cell::Cell::new(false)),
            }
        }
    }

    impl Host for FakeHost {
        fn start(
            &mut self,
            _binary: &Path,
            version: &str,
            _role: &str,
            _a: &[String],
            commit: &Path,
        ) -> std::io::Result<Box<dyn Child>> {
            let version = version.to_string();
            self.started.push(version.clone());
            if self.started.len() > self.stop_after_starts {
                self.stop.request();
            }
            let script = match self.scripts.iter().position(|(v, _)| *v == version) {
                Some(i) => self.scripts.remove(i).unwrap().1,
                None => Script::Hang,
            };
            self.ticks.set(0);
            Ok(Box::new(Fake {
                script,
                ticks: self.ticks.clone(),
                commit_file: commit.to_path_buf(),
                version,
                stopped: self.stopped.clone(),
            }))
        }
        fn sleep(&mut self, d: Duration) {
            self.slept += d;
            self.ticks.set(self.ticks.get() + 1);
        }
        fn restore(&mut self, backup: &Backup) -> std::io::Result<()> {
            self.restored.push(backup.clone());
            Ok(())
        }
        fn report(&mut self, line: &str) {
            self.reports.push(line.to_string());
        }
    }

    fn install(slots: &Slots) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        slots.save(dir.path()).unwrap();
        dir
    }

    fn committed(v: &str) -> Slots {
        Slots {
            current: Some(v.into()),
            committed: Some(v.into()),
            ..Slots::default()
        }
    }

    const DEADLINE: Duration = Duration::from_secs(2);

    #[test]
    fn a_pending_version_that_commits_becomes_current_and_drops_the_backup() {
        let backup = Backup {
            from: "b".into(),
            to: "d".into(),
        };
        let dir = install(&Slots {
            pending: Some("2".into()),
            backup: Some(backup),
            ..committed("1")
        });
        let stop = StopFlag::new();
        let mut slots = Slots::load(dir.path()).unwrap();
        assert_eq!(slots.promote(), Some("2".into()));
        assert!(slots.on_trial());
        assert_eq!(slots.previous.as_deref(), Some("1"));
        assert!(slots.commit("2"));
        assert_eq!(slots.backup, None);
        assert!(!slots.on_trial());
        // And through the supervisor: the child commits, then the launcher is stopped.
        let mut host2 = FakeHost::new(
            vec![(
                "2",
                Script::Commit {
                    ticks: 3,
                    exit_after: Some(5),
                },
            )],
            &stop,
            1,
        );
        let ended = supervise(dir.path(), "worker", &[], DEADLINE, &mut host2, &stop).unwrap();
        assert_eq!(ended, Ended::Stopped);
        let after = Slots::load(dir.path()).unwrap();
        assert_eq!(after.current.as_deref(), Some("2"));
        assert_eq!(after.committed.as_deref(), Some("2"));
        assert_eq!(after.previous.as_deref(), Some("1"));
        assert_eq!(after.backup, None);
        assert!(host2.restored.is_empty());
    }

    #[test]
    fn a_crash_before_commit_reverts_restores_the_backup_and_is_never_retried() {
        let backup = Backup {
            from: "backup".into(),
            to: "data".into(),
        };
        let dir = install(&Slots {
            pending: Some("2".into()),
            backup: Some(backup.clone()),
            ..committed("1")
        });
        let stop = StopFlag::new();
        let mut host = FakeHost::new(vec![("2", Script::Crash { ticks: 2 })], &stop, 1);
        let ended = supervise(dir.path(), "controller", &[], DEADLINE, &mut host, &stop).unwrap();
        assert_eq!(ended, Ended::Stopped);
        assert_eq!(host.started, ["2", "1"]);
        assert_eq!(host.restored, [backup]);
        let after = Slots::load(dir.path()).unwrap();
        assert_eq!(after.current.as_deref(), Some("1"));
        assert_eq!(after.failed, ["2"]);
        assert!(host.reports.iter().any(|r| r.contains("failed its trial")));

        // Offered again, the failed version is dropped and 1 keeps running.
        let mut again = after.clone();
        again.pending = Some("2".into());
        assert_eq!(again.promote(), None);
        assert_eq!(again.current.as_deref(), Some("1"));
    }

    #[test]
    fn a_version_that_misses_its_deadline_is_stopped_and_reverted() {
        let dir = install(&Slots {
            pending: Some("2".into()),
            ..committed("1")
        });
        let stop = StopFlag::new();
        let mut host = FakeHost::new(vec![("2", Script::Hang)], &stop, 1);
        supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap();
        assert!(host.stopped.get());
        assert_eq!(host.started, ["2", "1"]);
        assert_eq!(Slots::load(dir.path()).unwrap().failed, ["2"]);
        assert!(host.slept >= DEADLINE);
    }

    #[test]
    fn a_committed_version_that_exits_is_restarted_after_a_pause_and_its_backup_is_never_restored() {
        let dir = install(&committed("1"));
        let stop = StopFlag::new();
        let mut host = FakeHost::new(vec![("1", Script::Crash { ticks: 1 })], &stop, 1);
        supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap();
        assert_eq!(host.started, ["1", "1"]);
        assert!(host.restored.is_empty());
        assert!(Slots::load(dir.path()).unwrap().failed.is_empty());
    }

    #[test]
    fn a_child_that_sets_pending_and_exits_hands_over_without_a_pause() {
        let dir = install(&committed("1"));
        let stop = StopFlag::new();
        struct Updater<'a>(&'a Path, FakeHost);
        impl Host for Updater<'_> {
            fn start(&mut self, b: &Path, v: &str, r: &str, a: &[String], c: &Path) -> std::io::Result<Box<dyn Child>> {
                if self.1.started.is_empty() {
                    let mut s = Slots::load(self.0).unwrap();
                    s.pending = Some("2".into());
                    s.save(self.0).unwrap();
                }
                self.1.start(b, v, r, a, c)
            }
            fn sleep(&mut self, d: Duration) {
                self.1.sleep(d)
            }
            fn restore(&mut self, b: &Backup) -> std::io::Result<()> {
                self.1.restore(b)
            }
            fn report(&mut self, l: &str) {
                self.1.report(l)
            }
        }
        let fake = FakeHost::new(
            vec![
                ("1", Script::Crash { ticks: 0 }),
                (
                    "2",
                    Script::Commit {
                        ticks: 1,
                        exit_after: None,
                    },
                ),
            ],
            &stop,
            1,
        );
        let mut host = Updater(dir.path(), fake);
        supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap();
        assert_eq!(host.1.started, ["1", "2"]);
        let after = Slots::load(dir.path()).unwrap();
        assert_eq!(after.current.as_deref(), Some("2"));
        assert_eq!(after.previous.as_deref(), Some("1"));
    }

    #[test]
    fn a_commit_is_recorded_at_once_so_a_stop_never_puts_the_version_back_on_trial() {
        let backup = Backup {
            from: "backup".into(),
            to: "data".into(),
        };
        let dir = install(&Slots {
            pending: Some("2".into()),
            backup: Some(backup),
            ..committed("1")
        });
        let stop = StopFlag::new();
        // The child commits and keeps running; the launcher is then stopped (a reboot, a switch).
        let mut host = FakeHost::new(
            vec![(
                "2",
                Script::Commit {
                    ticks: 1,
                    exit_after: None,
                },
            )],
            &stop,
            usize::MAX,
        );
        struct StopAfter<'a>(FakeHost, &'a StopFlag, u32);
        impl Host for StopAfter<'_> {
            fn start(&mut self, b: &Path, v: &str, r: &str, a: &[String], c: &Path) -> std::io::Result<Box<dyn Child>> {
                self.0.start(b, v, r, a, c)
            }
            fn sleep(&mut self, d: Duration) {
                self.0.sleep(d);
                self.2 += 1;
                if self.2 >= 5 {
                    self.1.request();
                }
            }
            fn restore(&mut self, b: &Backup) -> std::io::Result<()> {
                self.0.restore(b)
            }
            fn report(&mut self, l: &str) {
                self.0.report(l)
            }
        }
        host.stop_after_starts = usize::MAX;
        let mut host = StopAfter(host, &stop, 0);
        assert_eq!(
            supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap(),
            Ended::Stopped
        );
        let after = Slots::load(dir.path()).unwrap();
        assert_eq!(after.committed.as_deref(), Some("2"));
        assert!(!after.on_trial());
        assert_eq!(after.backup, None, "a committed version's backup is never restored");
    }

    #[test]
    fn a_pending_version_that_failed_before_is_dropped_for_good() {
        let dir = install(&Slots {
            pending: Some("2".into()),
            failed: vec!["2".into()],
            ..committed("1")
        });
        let stop = StopFlag::new();
        let mut host = FakeHost::new(vec![("1", Script::Crash { ticks: 1 })], &stop, 1);
        supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap();
        assert_eq!(Slots::load(dir.path()).unwrap().pending, None);
        assert!(
            host.slept > Duration::ZERO,
            "the crashing committed version waited before its restart"
        );
    }

    #[test]
    fn nothing_installed_is_reported() {
        let dir = install(&Slots::default());
        let stop = StopFlag::new();
        let mut host = FakeHost::new(vec![], &stop, usize::MAX);
        assert_eq!(
            supervise(dir.path(), "worker", &[], DEADLINE, &mut host, &stop).unwrap(),
            Ended::Nothing
        );
    }
}
