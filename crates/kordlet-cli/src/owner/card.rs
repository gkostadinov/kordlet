//! `kordlet card`: creates, shows and moves cards.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `card` command.
pub fn command() -> Command {
    Command::new("card")
        .about("Create, show and move cards")
        .subcommand(
            Command::new("new")
                .about("Create a card")
                .arg(
                    Arg::new("title")
                        .value_name("TITLE")
                        .help("The card title")
                        .required(true),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        )
        .subcommand(
            Command::new("show")
                .about("Show a card")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        )
        .subcommand(
            Command::new("move")
                .about("Move a card to another lane")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(Arg::new("lane").value_name("LANE").help("The lane").required(true))
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        )
}

/// Runs the `card` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("card")
}
