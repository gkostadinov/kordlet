//! `kordlet worker`: the worker role.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `worker` command.
pub fn command() -> Command {
    Command::new("worker")
        .about("Run the worker, or import a v1 worker configuration")
        .subcommand(
            Command::new("run")
                .about("Run the worker")
                .arg(
                    Arg::new("config")
                        .long("config")
                        .value_name("PATH")
                        .help("Path of the worker configuration"),
                )
                .arg(
                    Arg::new("handover-trial")
                        .long("handover-trial")
                        .action(ArgAction::SetTrue)
                        .help("Run as a trial under a v1 supervisor"),
                ),
        )
        .subcommand(
            Command::new("import-v1")
                .about("Translate a v1 worker configuration")
                .arg(
                    Arg::new("config")
                        .long("config")
                        .value_name("PATH")
                        .help("The v1 worker.json")
                        .required(true),
                )
                .arg(
                    Arg::new("check")
                        .long("check")
                        .action(ArgAction::SetTrue)
                        .help("Check only; write nothing"),
                ),
        )
}

/// Runs the `worker` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("worker")
}
