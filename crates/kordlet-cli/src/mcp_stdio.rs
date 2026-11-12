//! `kordlet mcp`: the stdio bridge to the MCP server.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};

/// The `mcp` command.
pub fn command() -> Command {
    Command::new("mcp")
        .about("Bridge MCP over stdio to the controller")
        .arg(
            Arg::new("profile")
                .long("profile")
                .value_name("NAME")
                .help("MCP profile to expose"),
        )
}

/// Runs the `mcp` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let _ = matches;
    crate::not_built("mcp")
}
