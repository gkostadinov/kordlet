//! `kordlet eval`: role entry of the eval plane, and `kordlet eval report` for the owner.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use kordlet_net::LiveGrant;

/// The `eval` command.
pub fn command() -> Command {
    Command::new("eval")
        .about("Run the eval role, or report on it")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .value_parser(value_parser!(PathBuf))
                .help("Path of the eval configuration"),
        )
        .subcommand(
            Command::new("report")
                .about("Report what the eval plane decided")
                .arg(
                    Arg::new("eval-dir")
                        .long("eval-dir")
                        .value_name("PATH")
                        .value_parser(value_parser!(PathBuf))
                        .help("The eval directory (default: KORDLET_EVAL_DIR)"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .action(ArgAction::SetTrue)
                        .help("Print JSON instead of text"),
                ),
        )
}

/// Runs the eval role, or hands `report` to the owner command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    if let Some(report) = matches.subcommand_matches("report") {
        return crate::owner::eval::run(report);
    }
    match matches.get_one::<PathBuf>("config") {
        Some(config) => kordlet_eval::role::run(LiveGrant::issue("eval role entry"), config),
        None => {
            eprintln!("kordlet eval: --config is required to run the eval role");
            ExitCode::from(2)
        }
    }
}
