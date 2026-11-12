//! `kordlet admin handback`: gives authority back to the v1 controller.

use std::process::ExitCode;

use clap::{ArgMatches, Command};

/// The `handback` command.
pub fn command() -> Command {
    Command::new("handback").about("Give authority back to the v1 controller")
}

/// Runs the `handback` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("handback")
}
