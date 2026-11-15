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
        .arg(
            Arg::new("parent-pid")
                .long("parent-pid")
                .value_name("PID")
                .value_parser(value_parser!(u32))
                .requires("parent-start")
                .help("The process that starts fx (custody is served only for it)"),
        )
        .arg(
            Arg::new("parent-start")
                .long("parent-start")
                .value_name("START")
                .value_parser(value_parser!(u64))
                .requires("parent-pid")
                .help("That process's start time, as kordlet reads it"),
        )
}

/// Issues the grant and runs the `fx` process.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let config = matches.get_one::<PathBuf>("config").expect("clap requires --config");
    let parent = matches
        .get_one::<u32>("parent-pid")
        .zip(matches.get_one::<u64>("parent-start"))
        .map(|(pid, start)| kordlet_proc::tree::ProcIdentity {
            pid: *pid,
            start: *start,
        });
    kordlet_worker::fx::run(LiveGrant::issue("fx role entry"), config, parent)
}
