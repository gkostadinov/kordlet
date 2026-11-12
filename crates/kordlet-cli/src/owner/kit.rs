//! `kordlet kit`: inspects and proposes kit changes.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `kit` command.
pub fn command() -> Command {
    Command::new("kit").about("Inspect and propose kit changes").arg(
        Arg::new("json")
            .long("json")
            .action(ArgAction::SetTrue)
            .help("Print JSON instead of text"),
    )
}

/// Runs the `kit` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("kit")
}
