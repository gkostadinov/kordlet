//! `kordlet landing`: shows the landing train of a target.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `landing` command.
pub fn command() -> Command {
    Command::new("landing")
        .about("Show the landing train")
        .arg(Arg::new("target").value_name("TARGET").help("The target"))
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `landing` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("landing")
}
