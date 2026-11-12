//! `kordlet status` and `kordlet stops`: what the controller is doing and what is stopped.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `status` command.
pub fn command() -> Command {
    Command::new("status").about("Show what the controller is doing").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print JSON instead of text"),
    )
}

/// Runs the `status` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("status")
}

/// The `stops` command.
pub fn stops_command() -> Command {
    Command::new("stops").about("List what is stopped, one cause each").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print JSON instead of text"),
    )
}

/// Runs the `stops` command.
pub fn run_stops(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("stops")
}
