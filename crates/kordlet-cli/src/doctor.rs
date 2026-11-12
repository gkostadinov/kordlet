//! `kordlet doctor`: checks the installation and the configuration.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `doctor` command.
pub fn command() -> Command {
    Command::new("doctor")
        .about("Check the installation and the configuration")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml"),
        )
}

/// Runs the `doctor` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("doctor")
}
