//! `kordlet admin pause` and `resume`: stop and restart the writer over the admin socket.

use std::process::ExitCode;

use clap::{ArgMatches, Command};

/// The `pause` command.
pub fn command() -> Command {
    Command::new("pause").about("Pause the writer")
}

/// Runs the `pause` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("pause")
}

/// The `resume` command.
pub fn resume_command() -> Command {
    Command::new("resume").about("Resume the writer")
}

/// Runs the `resume` command.
pub fn resume_run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("resume")
}
