//! `kordlet admin replay`: replays the journal with a different policy (`ARCHITECTURE.md` 4.14).
//!
//! `--policy` is a ladder table in the format of `kits/builtin/recovery.toml`, or `builtin` (the compiled-in
//! ladders) or `recorded` (what happened, which reproduces history exactly). `--from` and `--to` bound the journal
//! sequences read. The report (`kordlet_sim::replay::ReplayReport`) is printed as JSON: owner actions, budget use and
//! flow efficiency, history against the candidate, any invariant violations, and where the candidate first diverged.
//! A policy whose budgets pass a frozen ceiling is refused before anything is read.
//!
//! Offline like the other admin commands: it takes the data directory's lock, so run it on a stopped controller or on
//! a restored backup. It writes nothing.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Arg, ArgMatches, Command};
use kordlet_sim::replay::{Policy, Range, ReplayReport, replay};
use kordlet_types::Envelope;

use crate::config::{self, Failure};
use crate::controller;

/// The `replay` command.
pub fn command() -> Command {
    config::target_args(Command::new("replay"))
        .about("Replay the journal against a candidate policy and report the difference")
        .arg(
            Arg::new("policy")
                .long("policy")
                .value_name("FILE|builtin|recorded")
                .required(true)
                .help("A recovery ladder table, or builtin, or recorded"),
        )
        .arg(
            Arg::new("from")
                .long("from")
                .value_name("SEQ")
                .value_parser(clap::value_parser!(i64))
                .help("The first journal sequence to read"),
        )
        .arg(
            Arg::new("to")
                .long("to")
                .value_name("SEQ")
                .value_parser(clap::value_parser!(i64))
                .help("The last journal sequence to read"),
        )
}

/// The policy `--policy` names.
pub fn policy_of(spec: &str, cwd: &Path) -> Result<Policy, Failure> {
    match spec {
        "builtin" => Ok(Policy::builtin()),
        "recorded" => Ok(Policy::Recorded),
        path => {
            let text = std::fs::read_to_string(cwd.join(path))
                .map_err(|e| Failure(format!("cannot read the policy {path}: {e}")))?;
            Policy::parse(&text).map_err(|e| Failure(e.to_string()))
        }
    }
}

/// Replays the journal of `data_dir`, holding its lock.
pub fn replay_dir(
    data_dir: &Path,
    head_key: Option<Vec<u8>>,
    floor_bytes: u64,
    range: Range,
    policy: &Policy,
) -> Result<ReplayReport, Failure> {
    let _lock = controller::lock_data_dir(data_dir)?;
    let clock = Arc::new(kordlet_proc::clock::SystemClock);
    let journal = controller::open_journal(data_dir, clock, head_key, floor_bytes)?;
    let mut events: Vec<Envelope> = Vec::new();
    let mut after = range.from.map_or(0, |f| f - 1);
    let read = loop {
        match journal.readers().events_after(after, 2000) {
            Ok(batch) => {
                let Some(last) = batch.last() else { break Ok(()) };
                after = last.seq;
                let done = batch.len() < 2000 || range.to.is_some_and(|t| after >= t);
                events.extend(batch);
                if done {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
    };
    journal.close();
    read?;
    Ok(replay(&events, range, policy))
}

fn run_replay(matches: &ArgMatches) -> Result<(), Failure> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let policy = policy_of(
        matches.get_one::<String>("policy").map_or("builtin", String::as_str),
        &cwd,
    )?;
    let target = config::target(matches)?;
    let grant = kordlet_net::LiveGrant::issue("admin replay");
    let (head_key, floor) = match &target.config {
        Some(c) => (c.head_key(&grant)?, c.limits.disk_floor_mib * 1024 * 1024),
        None => (None, kordlet_journal::reserve::MIN_FREE_BYTES),
    };
    let range = Range {
        from: matches.get_one::<i64>("from").copied(),
        to: matches.get_one::<i64>("to").copied(),
    };
    let report = replay_dir(&target.data_dir, head_key, floor, range, &policy)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Runs the `replay` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("replay", run_replay(matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_journal_replays_to_an_empty_report_and_a_bad_policy_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data = dir.path().join("state");
        let report = replay_dir(&data, None, 0, Range::default(), &Policy::builtin()).expect("replays");
        assert_eq!(report.decisions, 0);
        assert_eq!(report.diverged_at, None);
        std::fs::write(dir.path().join("loose.toml"), "[budgets]\nquick = 13\n").unwrap();
        let refused = policy_of("loose.toml", dir.path()).unwrap_err();
        assert!(refused.0.contains("ceiling"), "{}", refused.0);
        assert!(matches!(policy_of("recorded", dir.path()), Ok(Policy::Recorded)));
    }
}
