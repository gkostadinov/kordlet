//! `kordlet tail`: streams the transcript of a card.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `tail` command.
pub fn command() -> Command {
    Command::new("tail")
        .about("Stream a card's transcript")
        .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `tail` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("tail")
}
