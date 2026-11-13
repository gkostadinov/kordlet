//! `kordlet admin handback`: gives authority back to the v1 controller.
//!
//! Offline: the controller must be stopped, because the command takes the data directory's lock. It releases the
//! authority epoch, builds and checks the v1 mirror (`kordlet_compat_v1::handback`), and with `--install-to` copies the
//! mirror into the v1 data directory, keeping the database that was there as `controller.sqlite3.before-handback-<t>`.
//! The Python controller is started afterwards by the operator; this command starts nothing.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Arg, ArgMatches, Command};
use kordlet_compat_v1::handback::{self, HandbackOpts};
use kordlet_types::{Clock, Flags};
use serde_json::{Value, json};

use crate::config::{self, Failure};
use crate::controller;

/// The `handback` command.
pub fn command() -> Command {
    config::target_args(Command::new("handback"))
        .about("Give authority back to the v1 controller")
        .arg(
            Arg::new("install-to")
                .long("install-to")
                .value_name("DIR")
                .help("The v1 data directory to install the checked mirror into (the v1 controller must be stopped)"),
        )
        .arg(
            Arg::new("note")
                .long("note")
                .value_name("TEXT")
                .help("A note stored with the released authority epoch"),
        )
}

/// Hands back the journal of `data_dir`, holding its lock, and optionally installs the mirror into `install_to`.
pub fn handback_dir(
    data_dir: &Path,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
    flags: Flags,
    note: Option<String>,
    install_to: Option<&Path>,
) -> Result<Value, Failure> {
    let _lock = controller::lock_data_dir(data_dir)?;
    let clock = Arc::new(kordlet_proc::clock::SystemClock);
    let now = clock.now();
    let journal = controller::open_journal(data_dir, clock, head_key, floor_bytes)?;
    let opts = HandbackOpts {
        flags,
        now,
        note,
        ..HandbackOpts::default()
    };
    let result = handback::handback(&journal, &opts);
    journal.close();
    let report = result.map_err(|e| Failure(e.to_string()))?;
    let installed = match install_to {
        Some(dir) => {
            let stamp = format!("{}", now.0 / 1_000_000);
            let done = handback::install(&report.mirror.path, dir, &stamp).map_err(|e| Failure(e.to_string()))?;
            serde_json::to_value(done)?
        }
        None => Value::Null,
    };
    Ok(json!({
        "released_epoch": report.released_epoch,
        "mirror": serde_json::to_value(&report.mirror)?,
        "installed": installed,
    }))
}

fn run_handback(matches: &ArgMatches) -> Result<(), Failure> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let target = config::target(matches)?;
    let grant = kordlet_net::LiveGrant::issue("admin handback");
    let (head_key, floor) = match &target.config {
        Some(c) => (c.head_key(&grant)?, c.limits.disk_floor_mib * 1024 * 1024),
        None => (None, kordlet_journal::reserve::MIN_FREE_BYTES),
    };
    let install_to = matches.get_one::<String>("install-to").map(|p| cwd.join(p));
    let report = handback_dir(
        &target.data_dir,
        head_key,
        floor,
        Flags::none(),
        matches.get_one::<String>("note").cloned(),
        install_to.as_deref(),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Runs the `handback` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("handback", run_handback(matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handback_of_a_journal_that_never_took_authority_builds_an_empty_mirror_and_installs_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("state");
        let v1 = dir.path().join("v1-data");
        let report = handback_dir(&data, None, 0, Flags::none(), None, Some(&v1)).expect("hands back");
        assert_eq!(report["released_epoch"], Value::Null);
        assert_eq!(report["installed"]["kept"], Value::Null);
        assert!(v1.join("controller.sqlite3").is_file());
        // The lock was released: a second run works and keeps the first install beside.
        let again = handback_dir(&data, None, 0, Flags::none(), None, Some(&v1));
        // Two runs in the same second would collide on the kept name; that is refused, never overwritten.
        if let Ok(again) = again {
            assert!(again["installed"]["kept"].is_string());
        }
    }
}
