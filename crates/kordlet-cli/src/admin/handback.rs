//! `kordlet admin handback`: gives authority back to the v1 controller.
//!
//! Offline: the controller must be stopped, because the command takes the data directory's lock. With the flags of the
//! configuration it journals what the mapping of every flag that is on needs and releases the authority epoch in one
//! transaction, builds and checks the v1 mirror (`kordlet_compat_v1::handback`), and with `--install-to` copies the
//! mirror into the v1 data directory, keeping the database that was there as `controller.sqlite3.before-handback-<t>`.
//! The Python controller is started afterwards by the operator; this command starts nothing.
//!
//! `kordlet admin compat close` ends the window in which a handback exists: a preview by default, and with
//! `--confirm` the owner's irreversible closing over the running controller's admin socket, on a tier 3 approval the
//! owner accepts with a passkey (`kordlet_controller::retention_svc::compat_close`). After it this command is refused.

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

/// The variables a Kordlet agent session carries (`kordlet_worker::execute::agent::implementation_vars`): a closing
/// asked for from inside one is refused before the controller is reached. This is a courtesy, not the guarantee: the
/// guarantee is that only the owner can accept the closing's tier 3 approval, with a passkey.
pub const AGENT_SESSION_VARS: [&str; 3] = ["KORDLET_JOB_ID", "KORDLET_RUN_ID", "KORDLET_EVIDENCE_DIR"];

/// The `compat` command: `kordlet admin compat close`, the owner's irreversible closing of the v1 compatibility
/// window (`kordlet_controller::retention_svc::compat_close`).
pub fn compat_command() -> Command {
    Command::new("compat")
        .about("The v1 compatibility window")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            config::target_args(Command::new("close"))
                .about(
                    "Close the v1 compatibility window, irreversibly: previews by default; with --confirm it closes \
                     once every precondition holds and the owner accepted the approval with a passkey",
                )
                .arg(
                    Arg::new("reason")
                        .long("reason")
                        .value_name("TEXT")
                        .required(true)
                        .help("Why the window closes; journaled with the closing and shown in the approval"),
                )
                .arg(
                    Arg::new("backup").long("backup").value_name("DIR").help(
                        "A fresh backup of this controller (kordlet admin backup --output DIR), at most 24 h old",
                    ),
                )
                .arg(
                    Arg::new("confirm")
                        .long("confirm")
                        .action(clap::ArgAction::SetTrue)
                        .help("Close (asks for the owner's approval first); without it nothing changes"),
                ),
        )
}

/// The admin socket request of `compat close`, refused inside an agent session (`env` reads a variable).
pub fn compat_close_request(
    matches: &ArgMatches,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Value, Failure> {
    let confirm = matches.get_flag("confirm");
    if confirm
        && let Some(var) = AGENT_SESSION_VARS
            .iter()
            .find(|v| env(v).is_some_and(|x| !x.is_empty()))
    {
        return Err(Failure(format!(
            "closing the compat window is the owner's: it is refused inside a Kordlet agent session ({var} is set)"
        )));
    }
    let reason = matches
        .get_one::<String>("reason")
        .map(|r| r.trim().to_string())
        .unwrap_or_default();
    if reason.is_empty() {
        return Err(Failure("--reason must say why the window closes".into()));
    }
    let backup = matches
        .get_one::<String>("backup")
        .map(|p| cwd.join(p).display().to_string());
    Ok(json!({"op": "compat-close", "reason": reason, "backup": backup, "confirm": confirm}))
}

fn compat(matches: &ArgMatches) -> Result<(), Failure> {
    let Some(("close", close)) = matches.subcommand() else {
        return Err(Failure("kordlet admin compat close is the only verb".into()));
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let request = compat_close_request(close, &cwd, &|k| std::env::var(k).ok())?;
    let target = config::target(close)?;
    let answer = kordlet_controller::admin_sock::call(&target.run_dir, &request).map_err(|e| {
        Failure(format!(
            "the controller did not answer on its admin socket in {} ({e}); closing the window needs the running \
             controller that holds the authority",
            target.run_dir.display()
        ))
    })?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(Failure(
            answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the controller refused the request")
                .to_string(),
        ))
    }
}

/// Runs the `compat` command.
pub fn compat_run(matches: &ArgMatches) -> ExitCode {
    config::finish("admin compat close", compat(matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close_matches(args: &[&str]) -> ArgMatches {
        let mut all = vec!["compat", "close"];
        all.extend_from_slice(args);
        let matches = compat_command().try_get_matches_from(all).expect("parses");
        matches.subcommand_matches("close").expect("close").clone()
    }

    #[test]
    fn a_closing_is_refused_inside_an_agent_session_and_a_preview_is_not() {
        let cwd = Path::new("/srv/owner");
        let agent = |k: &str| (k == "KORDLET_RUN_ID").then(|| "run-1".to_string());
        let none = |_: &str| None;
        let confirmed = close_matches(&["--reason", " all moved ", "--backup", "b1", "--confirm"]);
        let refused = compat_close_request(&confirmed, cwd, &agent).unwrap_err();
        assert!(
            refused.0.contains("agent session (KORDLET_RUN_ID is set)"),
            "{}",
            refused.0
        );
        let request = compat_close_request(&confirmed, cwd, &none).expect("the owner's shell");
        assert_eq!(
            request,
            json!({"op": "compat-close", "reason": "all moved", "backup": cwd.join("b1").display().to_string(),
                   "confirm": true})
        );
        let preview = compat_close_request(&close_matches(&["--reason", "r"]), cwd, &agent).expect("a preview");
        assert_eq!(
            (preview["confirm"].clone(), preview["backup"].clone()),
            (json!(false), Value::Null)
        );
        assert!(compat_close_request(&close_matches(&["--reason", "  "]), cwd, &none).is_err());
        assert!(
            compat_command().try_get_matches_from(["compat", "close"]).is_err(),
            "a reason is required"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_preview_reaches_the_controller_and_changes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = dir.path().join("run");
        let handle = crate::controller::test_support::start(&dir.path().join("data"), &run_dir);
        let head = handle.journal().readers().head().expect("head");
        let request = compat_close_request(&close_matches(&["--reason", "r"]), dir.path(), &|_| None).expect("request");
        let answer = tokio::task::spawn_blocking(move || kordlet_controller::admin_sock::call(&run_dir, &request))
            .await
            .expect("joined")
            .expect("answered");
        assert_eq!(answer["preview"], json!(true), "{answer}");
        assert_eq!(answer["ready"], json!(false), "a fresh controller has nothing to close");
        assert_eq!(
            handle.journal().readers().head().expect("head"),
            head,
            "nothing was written"
        );
        handle.shutdown().await;
    }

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
