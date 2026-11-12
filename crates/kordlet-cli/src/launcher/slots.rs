//! `kordlet run-current`: the launcher that supervises the current version.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `run-current` command.
pub fn command() -> Command {
    Command::new("run-current")
        .about("Supervise the current version of a role")
        .arg(
            Arg::new("role")
                .value_name("ROLE")
                .help("The role to run: controller, worker or eval")
                .required(true),
        )
}

/// Runs the `run-current` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("run-current")
}
