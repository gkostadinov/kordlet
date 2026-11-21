//! `kordlet campaign`: the owner's campaigns (BUILD_PLAN P8-07, P10-06).
//!
//! - `campaign new <id> --objective <text> [--predicate <text>] [--invariant <text>]...` creates one through
//!   `POST /api/v2/campaigns`.
//! - `campaign brief <id>` shows what a session of a campaign is told at its start, through
//!   `GET /api/v2/campaigns/<id>/brief`.
//! - `campaign close <action> --evidence <text>` closes a human action with what the owner observed, through
//!   `POST /api/v2/human-actions/<id>/close`.
//!
//! Every mutation carries a fresh idempotency key and the endpoint's origin, as the other owner commands do.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use super::ask::{encode, fetch, new_key, send, with_endpoint_args};
use super::card::{print, resolve};

fn json_flag() -> Arg {
    Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .help("Print JSON instead of text")
}

/// The `campaign` command.
pub fn command() -> Command {
    Command::new("campaign")
        .about("Create and show campaigns, and close their human actions")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("new")
                .about("Create a campaign")
                .arg(Arg::new("id").value_name("ID").help("The campaign id").required(true))
                .arg(
                    Arg::new("objective")
                        .long("objective")
                        .value_name("TEXT")
                        .required(true)
                        .help("What the campaign is for"),
                )
                .arg(
                    Arg::new("predicate")
                        .long("predicate")
                        .value_name("TEXT")
                        .help("How to tell it is reached"),
                )
                .arg(
                    Arg::new("invariant")
                        .long("invariant")
                        .value_name("TEXT")
                        .action(ArgAction::Append)
                        .help("Something that must stay true (repeatable)"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("brief")
                .about("Show the derived brief of a campaign")
                .arg(Arg::new("id").value_name("ID").help("The campaign id").required(true))
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("close")
                .about("Close a human action with what you observed")
                .arg(
                    Arg::new("action")
                        .value_name("ACTION")
                        .help("The human action id")
                        .required(true),
                )
                .arg(
                    Arg::new("evidence")
                        .long("evidence")
                        .value_name("TEXT")
                        .required(true)
                        .help("What you observed"),
                )
                .arg(json_flag()),
        ))
}

/// The body of `campaign new`.
pub fn new_body(m: &ArgMatches) -> Value {
    let get = |k: &str| m.get_one::<String>(k).cloned().unwrap_or_default();
    let invariants: Vec<String> = m
        .get_many::<String>("invariant")
        .map(|v| v.cloned().collect())
        .unwrap_or_default();
    json!({
        "id": get("id"),
        "objective": get("objective"),
        "predicate": get("predicate"),
        "invariants": invariants,
    })
}

/// The brief for a terminal.
pub fn render_brief(b: &Value) -> String {
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default();
    let list = |k: &str| -> Vec<String> {
        b.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let mut out = format!("{} ({})\n", s("objective"), s("status"));
    let trials = b
        .get("open_trials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !trials.is_empty() {
        out.push_str("Open trials:\n");
        for t in trials {
            let f = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
            out.push_str(&format!("  {} {} -> {}\n", f("id"), f("state"), f("next_state")));
        }
    }
    for (title, key) in [("Waiting on you", "open_human_actions"), ("Invariants", "invariants")] {
        let items = list(key);
        if !items.is_empty() {
            out.push_str(&format!("{title}:\n"));
            for i in items {
                out.push_str(&format!("  - {i}\n"));
            }
        }
    }
    out
}

fn render_done(reply: &Value) -> String {
    format!("{}\n", reply.get("id").and_then(Value::as_str).unwrap_or("done"))
}

/// Runs the `campaign` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let Some((name, m)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    let ep = match resolve(m) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let as_json = m.get_flag("json");
    match name {
        "new" => print(
            send(&ep, "/api/v2/campaigns", &new_body(m), &new_key()),
            &[200, 201],
            as_json,
            render_done,
        ),
        "brief" => {
            let id = m.get_one::<String>("id").cloned().unwrap_or_default();
            let path = format!("/api/v2/campaigns/{}/brief", encode(&id));
            print(fetch(&ep, &path), &[200], as_json, render_brief)
        }
        "close" => {
            let action = m.get_one::<String>("action").cloned().unwrap_or_default();
            let evidence = m.get_one::<String>("evidence").cloned().unwrap_or_default();
            let path = format!("/api/v2/human-actions/{}/close", encode(&action));
            print(
                send(&ep, &path, &json!({"evidence": evidence}), &new_key()),
                &[200],
                as_json,
                render_done,
            )
        }
        _ => ExitCode::from(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brief_renders_its_objective_trials_and_lists() {
        let text = render_brief(&json!({"objective": "Halve build time", "status": "running",
            "open_trials": [{"id": "t1", "state": "running", "next_state": "measured"}],
            "open_human_actions": ["Plug in the bench phone"], "invariants": ["Tests stay green"]}));
        assert_eq!(
            text,
            "Halve build time (running)\nOpen trials:\n  t1 running -> measured\nWaiting on you:\n  - Plug in the bench phone\nInvariants:\n  - Tests stay green\n"
        );
    }

    #[test]
    fn campaign_new_builds_the_v2_body_and_close_needs_evidence() {
        let m = command()
            .try_get_matches_from([
                "campaign",
                "new",
                "faster-builds",
                "--objective",
                "Halve build time",
                "--invariant",
                "Tests stay green",
                "--invariant",
                "No new dependency",
            ])
            .unwrap();
        let (_, sub) = m.subcommand().unwrap();
        assert_eq!(
            new_body(sub),
            json!({"id": "faster-builds", "objective": "Halve build time", "predicate": "",
                "invariants": ["Tests stay green", "No new dependency"]})
        );
        assert!(
            command().try_get_matches_from(["campaign", "new", "x"]).is_err(),
            "an objective is required"
        );
        assert!(command().try_get_matches_from(["campaign", "close", "act-1"]).is_err());
        assert!(
            command()
                .try_get_matches_from(["campaign", "close", "act-1", "--evidence", "Photo attached"])
                .is_ok()
        );
    }
}
