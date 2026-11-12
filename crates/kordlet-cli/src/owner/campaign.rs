//! `kordlet campaign`: shows the brief of a campaign.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `campaign` command.
pub fn command() -> Command {
    Command::new("campaign").about("Show campaigns").subcommand(
        Command::new("brief")
            .about("Show the derived brief of a campaign")
            .arg(Arg::new("id").value_name("ID").help("The campaign id").required(true))
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

/// Runs the `campaign` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("campaign")
}
