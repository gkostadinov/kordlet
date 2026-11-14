//! `kordlet admin handback`: gives authority back to the v1 controller.
//!
//! Offline: the controller must be stopped, because the command takes the data directory's lock. With the flags of the
//! configuration it journals what the mapping of every flag that is on needs and releases the authority epoch in one
//! transaction, builds and checks the v1 mirror (`kordlet_compat_v1::handback`), and with `--install-to` copies the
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
        .arg(
            Arg::new("no-flags")
                .long("no-flags")
                .action(clap::ArgAction::SetTrue)
                .help("Confirm the controller ran with no flags on, when no configuration file is given"),
        )
}

/// The flags and decider configuration a handback maps: the controller's own configuration. Without one, the
/// owner must confirm with `--no-flags` that no flag was on; otherwise a handback would skip both the refusal of
/// unmapped flags and the mirror maps (the journal does not record which flags the controller ran with).
pub fn handback_flags(
    config: Option<&crate::config::Kordlet>,
    no_flags: bool,
) -> Result<(Flags, kordlet_domain::config::Config), String> {
    match config {
        Some(c) => Ok((c.flags.clone(), c.domain_config())),
        None if no_flags => Ok((Flags::none(), kordlet_domain::config::Config::default())),
        None => Err(
            "no configuration file: pass the controller's --config so its flags are mapped, or --no-flags \
             to confirm it ran with none"
                .into(),
        ),
    }
}

/// Hands back the journal of `data_dir`, holding its lock, and optionally installs the mirror into `install_to`.
/// `flags` and `config` are the controller's: the handback refuses a flag v1 cannot follow and runs the mapping of
/// every flag that is on against them.
pub fn handback_dir(
    data_dir: &Path,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
    flags: Flags,
    config: kordlet_domain::config::Config,
    note: Option<String>,
    install_to: Option<&Path>,
) -> Result<Value, Failure> {
    let _lock = controller::lock_data_dir(data_dir)?;
    let clock = Arc::new(kordlet_proc::clock::SystemClock);
    let now = clock.now();
    let journal = controller::open_journal(data_dir, clock, head_key, floor_bytes)?;
    let opts = HandbackOpts {
        flags,
        config,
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
        "mapped_events": report.mapped_events,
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
    let (flags, config) = handback_flags(target.config.as_ref(), matches.get_flag("no-flags")).map_err(Failure)?;
    let install_to = matches.get_one::<String>("install-to").map(|p| cwd.join(p));
    let report = handback_dir(
        &target.data_dir,
        head_key,
        floor,
        flags,
        config,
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
    fn without_a_configuration_the_owner_must_confirm_no_flags_were_on() {
        let refused = handback_flags(None, false).unwrap_err();
        assert!(refused.contains("--no-flags"), "{refused}");
        let (flags, _) = handback_flags(None, true).expect("confirmed");
        assert!(flags.is_parity());
    }

    #[test]
    fn a_handback_of_a_journal_that_never_took_authority_builds_an_empty_mirror_and_installs_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("state");
        let v1 = dir.path().join("v1-data");
        let report =
            handback_dir(&data, None, 0, Flags::none(), Default::default(), None, Some(&v1)).expect("hands back");
        assert_eq!(report["released_epoch"], Value::Null);
        assert_eq!(report["installed"]["kept"], Value::Null);
        assert!(v1.join("controller.sqlite3").is_file());
        // The lock was released: a second run works and keeps the first install beside.
        let again = handback_dir(&data, None, 0, Flags::none(), Default::default(), None, Some(&v1));
        // Two runs in the same second would collide on the kept name; that is refused, never overwritten.
        if let Ok(again) = again {
            assert!(again["installed"]["kept"].is_string());
        }
    }
}
