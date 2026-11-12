//! `kordlet admin rebuild`: rebuilds entity documents from the journal.

use std::process::ExitCode;

use clap::{ArgMatches, Command};

/// The `rebuild` command.
pub fn command() -> Command {
    Command::new("rebuild").about("Rebuild entity documents from the journal")
}

/// Runs the `rebuild` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("rebuild")
}
