//! `kordlet service`: install, revert, inspect and switch services.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `service` command.
pub fn command() -> Command {
    Command::new("service")
        .about("Install, revert, inspect and switch services")
        .subcommand(
            Command::new("install")
                .about("Install a service definition")
                .arg(
                    Arg::new("role")
                        .long("role")
                        .value_name("ROLE")
                        .help("The role to install")
                        .required(true),
                )
                .arg(
                    Arg::new("system")
                        .long("system")
                        .action(ArgAction::SetTrue)
                        .help("Install system-wide with dedicated users"),
                )
                .arg(
                    Arg::new("adopt-from")
                        .long("adopt-from")
                        .value_name("NAME")
                        .help("Copy the environment of a v1 service definition"),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .action(ArgAction::SetTrue)
                        .help("Show what would be written"),
                ),
        )
        .subcommand(Command::new("revert").about("Revert to the service definition that was installed before"))
        .subcommand(Command::new("status").about("Show the installed services"))
        .subcommand(
            Command::new("switch")
                .about("Move work from one service to another")
                .arg(
                    Arg::new("from")
                        .long("from")
                        .value_name("NAME")
                        .help("The service to stop")
                        .required(true),
                )
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("NAME")
                        .help("The service to start")
                        .required(true),
                ),
        )
}

/// Runs the `service` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("service")
}
