//! `kordlet admin flip`: moves authority from the v1 controller to this one.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `flip` command.
pub fn command() -> Command {
    Command::new("flip")
        .about("Move authority from the v1 controller to this controller")
        .arg(
            Arg::new("v1-url")
                .long("v1-url")
                .value_name("URL")
                .help("URL of the v1 controller")
                .required(true),
        )
        .arg(
            Arg::new("v1-db")
                .long("v1-db")
                .value_name("PATH")
                .help("The v1 database")
                .required(true),
        )
        .arg(
            Arg::new("wait-bound")
                .long("wait-bound")
                .value_name("DURATION")
                .help("How long to wait for running jobs"),
        )
        .arg(
            Arg::new("swap-budget")
                .long("swap-budget")
                .value_name("DURATION")
                .help("How long the swap may take"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Run the first steps against a copy"),
        )
        .arg(
            Arg::new("exec-hooks")
                .long("exec-hooks")
                .value_name("FILE")
                .help("Hooks to run instead of asking on stdin"),
        )
}

/// Runs the `flip` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("flip")
}
