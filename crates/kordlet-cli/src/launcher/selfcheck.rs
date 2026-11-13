//! `kordlet self-check`: the health check a new version runs on itself before it is made `pending`.
//!
//! It validates the configuration, opens the role's state without taking it over, and checks that a release shares
//! a protocol version with this build. For the controller it copies the journal with SQLite's backup API (one read
//! transaction; the running controller is never locked) into a scratch directory, opens that copy with this binary's
//! journal and projections, which replays what they have not seen, and verifies the tail of the chain. The scratch
//! copy is removed on every exit path. Nothing the running version uses is written.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Arg, ArgMatches, Command};
use kordlet_journal::db::{JOURNAL_FILE, Pragmas};
use kordlet_types::events::release::SPOKEN_PROTOCOLS;
use serde_json::{Value, json};

use crate::config::Kordlet;

/// How many of the newest events the controller check verifies.
pub const TAIL: usize = 1024;

/// The `self-check` command.
pub fn command() -> Command {
    Command::new("self-check")
        .about("Check that this version can open its state and speak the protocol")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml (controller) or worker.toml (worker)")
                .required(true),
        )
        .arg(
            Arg::new("role")
                .long("role")
                .value_name("ROLE")
                .value_parser(["controller", "worker"])
                .default_value("worker")
                .help("The role whose state is checked"),
        )
        .arg(
            Arg::new("manifest")
                .long("manifest")
                .value_name("PATH")
                .help("A release manifest whose protocols must overlap this build's"),
        )
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The checks of one role; each entry is `{check, ok, detail}`.
pub fn checks(role: &str, config: &Path, manifest: Option<&Path>, scratch_root: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut push = |check: &str, result: Result<String, String>| {
        let (ok, detail) = match result {
            Ok(d) => (true, d),
            Err(d) => (false, d),
        };
        out.push(json!({"check": check, "ok": ok, "detail": detail}));
    };
    match role {
        "controller" => match Kordlet::load(config) {
            Ok(cfg) => {
                push("config", Ok(format!("{} is valid", config.display())));
                push("journal", replay(&cfg.server.data_dir, scratch_root));
            }
            Err(e) => push("config", Err(e.to_string())),
        },
        _ => match kordlet_worker::config::WorkerConfig::load(config) {
            Ok(cfg) => {
                push("config", Ok(format!("{} is valid", config.display())));
                push("state", state_readable(&cfg.state_dir));
            }
            Err(e) => push("config", Err(e.0)),
        },
    }
    if let Some(path) = manifest {
        push(
            "protocol",
            super::manifest::read(path).and_then(|signed| {
                if signed.manifest.speaks_any(SPOKEN_PROTOCOLS) {
                    Ok(format!("speaks {:?}", signed.manifest.protocols))
                } else {
                    Err(format!(
                        "the release speaks {:?}, this build {SPOKEN_PROTOCOLS:?}",
                        signed.manifest.protocols
                    ))
                }
            }),
        );
    }
    out
}

/// Whether the worker's state directory can be read (a missing one is a fresh worker, which is fine).
fn state_readable(dir: &Path) -> Result<String, String> {
    match std::fs::read_dir(dir) {
        Ok(_) => Ok(format!("{} is readable", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("no state yet".to_string()),
        Err(e) => Err(format!("cannot read {}: {}", dir.display(), e.kind())),
    }
}

/// Copies the journal into a scratch directory, opens it with this build and verifies the tail.
fn replay(data_dir: &Path, scratch_root: &Path) -> Result<String, String> {
    let live = data_dir.join(JOURNAL_FILE);
    if !live.is_file() {
        return Ok("no journal yet".to_string());
    }
    let dir = scratch_root.join(format!("kordlet-self-check-{}", std::process::id()));
    kordlet_proc::private_dir(&dir).map_err(|e| format!("cannot prepare a scratch directory: {e}"))?;
    let _scratch = Scratch(dir.clone());
    let pragmas = Pragmas::default();
    let copy = kordlet_compat_v1::manifest::snapshot(&live, &dir.join(JOURNAL_FILE), &pragmas)
        .map_err(|e| format!("cannot copy the journal: {e}"))?;
    drop(copy);
    let journal = crate::controller::open_journal(&dir, Arc::new(kordlet_proc::clock::SystemClock), None, 0)
        .map_err(|e| format!("this version cannot open the journal: {e}"))?;
    let result = kordlet_controller::startup::verify_tail(&journal.readers(), TAIL);
    let head = journal.readers().head().ok().flatten().map_or(0, |h| h.seq);
    journal.close();
    result.map(|()| format!("opened at seq {head} and verified the newest {TAIL} events"))
}

/// Runs the `self-check` command: prints the checks as JSON and fails when one failed.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_default();
    let config = cwd.join(matches.get_one::<String>("config").map_or("", String::as_str));
    let role = matches.get_one::<String>("role").map_or("worker", String::as_str);
    let manifest = matches.get_one::<String>("manifest").map(|p| cwd.join(p));
    let results = checks(role, &config, manifest.as_deref(), &std::env::temp_dir());
    let ok = results.iter().all(|c| c["ok"] == Value::Bool(true));
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"ok": ok, "role": role, "checks": results})).unwrap_or_default()
    );
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(results: &[Value]) -> bool {
        results.iter().all(|c| c["ok"] == Value::Bool(true))
    }

    #[test]
    fn a_controller_check_replays_a_copy_and_never_touches_the_live_journal() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let journal = crate::controller::open_journal(&data, Arc::new(kordlet_proc::clock::SystemClock), None, 0)
            .expect("a journal");
        journal.close();
        let before = std::fs::read(data.join(JOURNAL_FILE)).unwrap();
        let config = dir.path().join("kordlet.toml");
        // data_dir defaults to `data` beside the file.
        std::fs::write(&config, "[secrets]\nadmin_token_file = \"keys/admin.key\"\n").unwrap();
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let results = checks("controller", &config, None, &scratch);
        assert!(ok(&results), "{results:?}");
        assert_eq!(results[1]["check"], "journal");
        assert_eq!(std::fs::read(data.join(JOURNAL_FILE)).unwrap(), before);
        assert_eq!(
            std::fs::read_dir(&scratch).unwrap().count(),
            0,
            "the scratch copy is removed"
        );
    }

    #[test]
    fn a_bad_config_or_a_release_that_speaks_nothing_we_speak_fails() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("worker.toml");
        std::fs::write(&config, "not = [valid").unwrap();
        assert!(!ok(&checks("worker", &config, None, dir.path())));

        let manifest = dir.path().join("release.json");
        std::fs::write(
            &manifest,
            serde_json::to_vec(&json!({"manifest": {"version": "9.0.0", "sequence": 1, "targets": {},
                "min_launcher": "0.0.0", "protocols": [99]}, "signature": "00".repeat(64)}))
            .unwrap(),
        )
        .unwrap();
        let results = checks("worker", &config, Some(&manifest), dir.path());
        let protocol = results.iter().find(|c| c["check"] == "protocol").unwrap();
        assert_eq!(protocol["ok"], Value::Bool(false));
    }
}
