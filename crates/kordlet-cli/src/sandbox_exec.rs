//! `kordlet sandbox-exec`: applies an OS sandbox profile and runs a command.
//!
//! The worker starts `kordlet sandbox-exec --profile <file> -- <argv>` so that the sandbox is applied by a fresh,
//! single-threaded process rather than inside the multi-threaded worker (`kordlet_proc::sandbox::exec`). This entry
//! point starts no runtime and no thread before it hands over. `kordlet sandbox-exec --probe <url>` (no profile) is the
//! canary's network check: it tries one request through `kordlet-net` and prints `open` when any answer came back,
//! `closed` otherwise. A `tcp://<ip>:<port>` target is tried as a bare TCP connection, a `udp://<ip>:<port>` one as a
//! datagram that must be echoed back. `kordlet sandbox-exec --netns-check` says whether this node can give a confined
//! session a network namespace of its own (`available`, or `unavailable: <why>`), making only a throwaway one.
//!
//! On Linux the helper runs a loopback-only session with ports in a user and network namespace of its own whose
//! loopback ports are forwarded to the worker's ([`netns_hooks`]): the listeners are bound and the forwarder connects
//! through `kordlet-net`, the only crate that binds or connects a socket.

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_proc::sandbox::exec::run_helper_with;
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
            Arg::new("netns-check")
                .long("netns-check")
                .action(ArgAction::SetTrue)
                .help("Say whether a session can get a network namespace of its own here"),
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
    if matches.get_flag("netns-check") {
        return match netns_check() {
            Ok(()) => {
                println!("available");
                ExitCode::SUCCESS
            }
            Err(why) => {
                println!("unavailable: {why}");
                ExitCode::from(1)
            }
        };
    }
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
    match run_helper_with(&profile, &argv, netns_hooks().as_ref()) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("kordlet sandbox-exec: {e}");
            ExitCode::from(SANDBOX_FAILED)
        }
    }
}

/// Whether a session can get a network namespace of its own on this node (Linux only).
fn netns_check() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        kordlet_proc::sandbox::linux::netns_check()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("only Linux sessions get a network namespace of their own".into())
    }
}

/// What a session's own network namespace needs from `kordlet-net`: its loopback listeners, and the forwarder that
/// relays them to the worker's loopback. `None` off Unix.
fn netns_hooks() -> Option<kordlet_proc::sandbox::linux::NetnsHooks> {
    #[cfg(unix)]
    {
        Some(kordlet_proc::sandbox::linux::NetnsHooks {
            listen: kordlet_net::listen::session_loopback,
            relay: forward,
        })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The forwarder of a session's own network namespace, in its own process below the helper.
#[cfg(unix)]
fn forward(listeners: Vec<(std::os::fd::OwnedFd, u16)>) -> std::io::Result<()> {
    let grant = kordlet_net::LiveGrant::issue("session loopback forwarder");
    kordlet_net::listen::forward_loopback(&grant, listeners)
}

/// One request to `target`; true when any answer came back (a status, a redirect, anything past the connection). A
/// `tcp://` target: whether the connection is accepted; a `udp://` one: whether a datagram is echoed back.
fn probe(target: &str) -> bool {
    use kordlet_net::{Client, LiveGrant, NetError, NetPolicy, Request};
    for (scheme, udp) in [("tcp://", false), ("udp://", true)] {
        if let Some(addr) = target.strip_prefix(scheme) {
            let Ok(addr) = addr.parse::<std::net::SocketAddr>() else {
                return false;
            };
            let grant = LiveGrant::issue("sandbox canary probe");
            let wait = Duration::from_secs(3);
            return if udp {
                kordlet_net::client::udp_round_trip(&grant, addr, wait)
            } else {
                kordlet_net::client::tcp_reaches(&grant, addr, wait)
            };
        }
    }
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

    // SANDBOX-REVIEW-02: the canary's stream and datagram probes answer only where something listens, and a target
    // that is no address reports closed.
    #[test]
    fn a_stream_or_datagram_probe_answers_only_where_something_listens() {
        let echo = kordlet_net::listen::udp_echo(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            kordlet_net::NetPolicy::new(),
        )
        .unwrap();
        assert!(probe(&format!("udp://{}", echo.addr())));
        let listener = kordlet_net::listen::tcp(
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            kordlet_net::NetPolicy::new(),
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(probe(&format!("tcp://{addr}")));
        drop(listener);
        // A loopback port just freed can be taken at once by another test's listener, or a connect can pick it as its
        // own source port and meet itself: one closed port that answers is that race, a probe that answers on each of
        // three is the bug.
        let closed_somewhere = std::iter::once(addr)
            .chain((0..2).map(|_| {
                let l = kordlet_net::listen::tcp(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                    kordlet_net::NetPolicy::new(),
                )
                .unwrap();
                l.local_addr().unwrap()
            }))
            .any(|freed| !probe(&format!("tcp://{freed}")));
        assert!(closed_somewhere, "a stream probe reports closed where nothing listens");
        assert!(!probe("udp://not-an-address"));
        assert!(!probe("tcp://host.example:80"));
    }

    // SANDBOX-NETNS-01: the namespace check is a flag of its own; off Linux it says why there is none. The helper is
    // given the namespace's hooks wherever it runs a Unix sandbox.
    #[test]
    fn the_namespace_check_is_a_flag_and_says_why_not() {
        let m = command()
            .try_get_matches_from(["sandbox-exec", "--netns-check"])
            .unwrap();
        assert!(m.get_flag("netns-check"));
        if !cfg!(target_os = "linux") {
            assert!(netns_check().unwrap_err().contains("Linux"));
        }
        assert_eq!(netns_hooks().is_some(), cfg!(unix));
    }

    #[test]
    fn a_probe_of_an_invalid_target_reports_closed() {
        assert!(!probe("not a url"));
    }
}
