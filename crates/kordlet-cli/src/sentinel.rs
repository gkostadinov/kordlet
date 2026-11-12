//! `kordlet sentinel`: the watcher that notices a silent controller.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `sentinel` command.
pub fn command() -> Command {
    Command::new("sentinel").about("Run the sentinel").arg(
        Arg::new("config")
            .long("config")
            .value_name("PATH")
            .help("Path of the sentinel configuration"),
    )
}

/// Runs the `sentinel` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("sentinel")
}
