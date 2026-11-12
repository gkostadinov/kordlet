//! `kordlet ask`: asks a question that is answered from live state.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `ask` command.
pub fn command() -> Command {
    Command::new("ask")
        .about("Ask a question about the work")
        .arg(
            Arg::new("question")
                .value_name("QUESTION")
                .help("The question")
                .required(true),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `ask` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("ask")
}
