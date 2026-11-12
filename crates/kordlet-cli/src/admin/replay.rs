//! `kordlet admin replay`: replays the journal with a different policy.

use std::process::ExitCode;

use clap::{ArgMatches, Command};

/// The `replay` command.
pub fn command() -> Command {
    Command::new("replay").about("Replay the journal against a candidate policy and report the difference")
}

/// Runs the `replay` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("replay")
}
