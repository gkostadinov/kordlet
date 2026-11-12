//! `kordlet time`: shows where the time went.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `time` command.
pub fn command() -> Command {
    Command::new("time")
        .about("Show where the time went")
        .arg(Arg::new("card").long("card").value_name("CARD").help("A card id"))
        .arg(
            Arg::new("week")
                .long("week")
                .action(ArgAction::SetTrue)
                .help("The last week"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `time` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("time")
}
