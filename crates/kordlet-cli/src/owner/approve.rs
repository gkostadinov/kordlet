//! `kordlet approve`: approves a pending approval.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `approve` command.
pub fn command() -> Command {
    Command::new("approve")
        .about("Approve a pending approval")
        .arg(Arg::new("id").value_name("ID").help("The approval id").required(true))
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `approve` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("approve")
}
