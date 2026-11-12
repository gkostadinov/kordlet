//! `kordlet self-check`: the health check a new version runs on itself.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `self-check` command.
pub fn command() -> Command {
    Command::new("self-check")
        .about("Check that this version can open its state and speak the protocol")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml"),
        )
}

/// Runs the `self-check` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("self-check")
}
