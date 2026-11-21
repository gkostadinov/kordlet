//! `kordlet approve <id> accept|decline`: decides a pending approval from the command line (`ARCHITECTURE.md` 8.5).
//!
//! The CLI decides up to T2 and declines at any tier. A T3 acceptance needs a passkey, so it is made on web or mobile;
//! the command says so instead of trying. `--always` with `accept` then asks for "always allow this on this target":
//! a standing tier 2 grant for the approval's effect type on its targets, which the controller offers only from the
//! second identical tier 2 acceptance (`POST /api/v2/approvals/<id>/always`).

use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::{Value, json};

use super::ask::{Endpoint, endpoint, failure, with_endpoint_args};

/// The `approve` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("approve")
            .about("Accept or decline a pending approval")
            .arg(Arg::new("id").value_name("ID").help("The approval id").required(true))
            .arg(
                Arg::new("decision")
                    .value_name("DECISION")
                    .value_parser(["accept", "decline"])
                    .help("accept or decline")
                    .required(true),
            )
            .arg(
                Arg::new("always")
                    .long("always")
                    .action(ArgAction::SetTrue)
                    .help("With accept: always allow this effect on this target (a standing tier 2 grant)"),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

fn quote(id: &str) -> String {
    id.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn post(endpoint: &Endpoint, path: &str, body: &Value) -> Result<(u16, Value), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let request = Request::post(&format!("{}{}", endpoint.url, path))
            .and_then(|r| r.bearer(&endpoint.token))
            .map_err(|e| e.to_string())?
            .json(body)
            .timeout(Duration::from_secs(15));
        let response = client.send(&grant, request).await.map_err(|e| e.to_string())?;
        Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
    })
}

/// The request body of a decision.
pub fn body(decision: &str) -> Value {
    json!({"accepted": decision == "accept", "channel": "cli"})
}

/// Runs the `approve` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    let id = matches.get_one::<String>("id").cloned().unwrap_or_default();
    let decision = matches.get_one::<String>("decision").cloned().unwrap_or_default();
    let always = matches.get_flag("always");
    if always && decision != "accept" {
        eprintln!("kordlet approve: --always goes with accept");
        return ExitCode::from(2);
    }
    let ep = match endpoint(matches, &env) {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("kordlet: {e}");
            return ExitCode::from(2);
        }
    };
    match post(
        &ep,
        &format!("/api/v2/approvals/{}/decide", quote(&id)),
        &body(&decision),
    ) {
        Ok((200, reply)) if always => {
            let path = format!("/api/v2/approvals/{}/always", quote(&id));
            match post(&ep, &path, &json!({"channel": "cli"})) {
                Ok((200, grant)) => {
                    if matches.get_flag("json") {
                        let both = json!({"decision": reply, "grant": grant});
                        println!("{}", serde_json::to_string_pretty(&both).unwrap_or_default());
                    } else {
                        println!(
                            "{id} is accepted; always allowed by grant {}",
                            grant.get("id").and_then(Value::as_str).unwrap_or("-")
                        );
                    }
                    ExitCode::SUCCESS
                }
                Ok((status, body)) => {
                    eprintln!("kordlet approve: accepted, but no grant: {}", failure(status, &body));
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("kordlet approve: accepted, but no grant: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Ok((200, reply)) => {
            if matches.get_flag("json") {
                println!("{}", serde_json::to_string_pretty(&reply).unwrap_or_default());
            } else {
                println!(
                    "{} is {}",
                    reply.get("id").and_then(Value::as_str).unwrap_or(&id),
                    reply.get("status").and_then(Value::as_str).unwrap_or("decided")
                );
            }
            ExitCode::SUCCESS
        }
        Ok((status, reply)) => {
            eprintln!("kordlet approve: {}", failure(status, &reply));
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("kordlet approve: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cli_sends_its_channel_and_takes_only_accept_or_decline() {
        assert_eq!(body("accept"), json!({"accepted": true, "channel": "cli"}));
        assert_eq!(body("decline")["accepted"], false);
        let ok = command().try_get_matches_from(["approve", "ap-1", "accept"]);
        assert!(ok.is_ok());
        assert!(command().try_get_matches_from(["approve", "ap-1", "maybe"]).is_err());
        let always = command()
            .try_get_matches_from(["approve", "ap-1", "accept", "--always"])
            .unwrap();
        assert!(always.get_flag("always"));
        assert_eq!(quote("ap-1"), "ap-1");
    }
}
