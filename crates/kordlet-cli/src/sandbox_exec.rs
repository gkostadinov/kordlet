//! `kordlet sandbox-exec`: applies an OS sandbox profile and runs a command.
//!
//! The worker starts `kordlet sandbox-exec --profile <file> -- <argv>` so that the sandbox is applied by a fresh,
//! single-threaded process rather than inside the multi-threaded worker (`kordlet_proc::sandbox::exec`). This entry
//! point starts no runtime and no thread before it hands over. `kordlet sandbox-exec --probe <url>` (no profile) is the
//! canary's network check: it tries one request through `kordlet-net` and prints `open` when any answer came back,
//! `closed` otherwise.

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_proc::sandbox::exec::run_helper;
use kordlet_proc::sandbox::profile::SandboxProfile;

/// The exit code when the profile could not be applied (nothing was run).
const SANDBOX_FAILED: u8 = 125;

/// The `sandbox-exec` command.
pub fn command() -> Command {
    Command::new("sandbox-exec")
        .about("Run a command under an OS sandbox profile")
        .arg(
            Arg::new("probe")
                .long("probe")
                .action(ArgAction::SetTrue)
                .help("Try to connect out and report whether the sandbox stopped it"),
        )
        .arg(
            Arg::new("profile")
                .long("profile")
                .value_name("PATH")
                .help("Sandbox profile to apply"),
        )
        .arg(
            Arg::new("command")
                .value_name("COMMAND")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .value_parser(clap::value_parser!(OsString))
                .help("The command to run"),
        )
}

/// Runs the `sandbox-exec` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let argv: Vec<OsString> = matches
        .get_many::<OsString>("command")
        .map(|v| v.cloned().collect())
        .unwrap_or_default();
    if matches.get_flag("probe") {
        let Some(target) = argv.first().and_then(|t| t.to_str()) else {
            eprintln!("kordlet sandbox-exec --probe: give the URL to try");
            return ExitCode::from(2);
        };
        println!("{}", if probe(target) { "open" } else { "closed" });
        return ExitCode::SUCCESS;
    }
    let Some(path) = matches.get_one::<String>("profile") else {
        eprintln!("kordlet sandbox-exec: --profile is required");
        return ExitCode::from(2);
    };
    let profile = match std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|b| SandboxProfile::from_json(&b).map_err(|e| e.to_string()))
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kordlet sandbox-exec: {e}");
            return ExitCode::from(SANDBOX_FAILED);
        }
    };
    match run_helper(&profile, &argv) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("kordlet sandbox-exec: {e}");
            ExitCode::from(SANDBOX_FAILED)
        }
    }
}

/// One request to `target`; true when any answer came back (a status, a redirect, anything past the connection).
fn probe(target: &str) -> bool {
    use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return false;
    };
    let Ok(request) = Request::get(target) else {
        return false;
    };
    let grant = LiveGrant::issue("sandbox canary probe");
    let client = Client::new(NetPolicy::new().with_connect_timeout(Duration::from_secs(3)));
    let result = runtime.block_on(client.send(&grant, request.timeout(Duration::from_secs(5))));
    match result {
        Ok(_) => true,
        // Past the connection: something answered.
        Err(
            NetError::Status { .. }
            | NetError::Redirect { .. }
            | NetError::ContentType { .. }
            | NetError::BodyTooLarge { .. }
            | NetError::Decode
            | NetError::Transport
            | NetError::Sse(_),
        ) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_takes_a_profile_and_a_trailing_command() {
        let m = command()
            .try_get_matches_from(["sandbox-exec", "--profile", "p.json", "--", "git", "--version"])
            .unwrap();
        assert_eq!(m.get_one::<String>("profile").map(String::as_str), Some("p.json"));
        let argv: Vec<OsString> = m.get_many::<OsString>("command").unwrap().cloned().collect();
        assert_eq!(argv, [OsString::from("git"), OsString::from("--version")]);
    }

    #[test]
    fn a_probe_of_an_invalid_target_reports_closed() {
        assert!(!probe("not a url"));
    }
}
