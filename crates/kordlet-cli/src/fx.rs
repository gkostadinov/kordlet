//! `kordlet fx`: role entry of the process that keeps signing keys and credentials away from agent sessions.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command, value_parser};
use kordlet_net::LiveGrant;

/// The `fx` command.
pub fn command() -> Command {
    Command::new("fx")
        .about("Run the fx process: custody of signing keys and credentials")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .value_parser(value_parser!(PathBuf))
                .required(true)
                .help("Path of the fx configuration"),
        )
}

/// Issues the grant and runs the `fx` process.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let config = matches.get_one::<PathBuf>("config").expect("clap requires --config");
    kordlet_worker::fx::run(LiveGrant::issue("fx role entry"), config)
}
