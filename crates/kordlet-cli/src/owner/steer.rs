//! `kordlet steer`: sends a steering message into a running card.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};

/// The `steer` command.
pub fn command() -> Command {
    Command::new("steer")
        .about("Send a steering message into a running card")
        .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
        .arg(Arg::new("message").value_name("MESSAGE").help("The message"))
        .arg(
            Arg::new("interrupt")
                .long("interrupt")
                .action(ArgAction::SetTrue)
                .help("Interrupt the current turn"),
        )
        .arg(
            Arg::new("redirect")
                .long("redirect")
                .action(ArgAction::SetTrue)
                .help("Redirect the current turn"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print JSON instead of text"),
        )
}

/// Runs the `steer` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("steer")
}
