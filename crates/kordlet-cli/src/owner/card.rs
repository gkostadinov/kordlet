//! `kordlet card`: creates, shows and moves cards through `/api/v2/cards` (BUILD_PLAN P10-06).
//!
//! `card new <title> --project <p> --description <text> [--lane backlog|plan]`, `card show <card>`,
//! `card move <card> <lane>`. Human text on a terminal, the API's JSON with `--json`. Each mutation sends one fresh
//! idempotency key, so a command that is retried by hand makes a new card, while the API's own retries do not.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use super::ask::{Endpoint, encode, endpoint, failure, fetch, new_key, send, with_endpoint_args};

fn json_flag() -> Arg {
    Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .help("Print JSON instead of text")
}

/// The `card` command.
pub fn command() -> Command {
    Command::new("card")
        .about("Create, show and move cards")
        .subcommand_required(true)
        .subcommand(with_endpoint_args(
            Command::new("new")
                .about("Create a card")
                .arg(
                    Arg::new("title")
                        .value_name("TITLE")
                        .help("The card title")
                        .required(true),
                )
                .arg(
                    Arg::new("project")
                        .long("project")
                        .value_name("PROJECT")
                        .required(true)
                        .help("The project"),
                )
                .arg(
                    Arg::new("description")
                        .long("description")
                        .value_name("TEXT")
                        .required(true)
                        .help("What the card asks for"),
                )
                .arg(
                    Arg::new("lane")
                        .long("lane")
                        .value_name("LANE")
                        .value_parser(["backlog", "plan"])
                        .help("Start at once (plan, the default) or wait in the backlog"),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("show")
                .about("Show a card")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("move")
                .about("Move a card to another lane")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(Arg::new("lane").value_name("LANE").help("The lane").required(true))
                .arg(json_flag()),
        ))
}

/// The text of a card for a terminal.
pub fn render_card(card: &Value) -> String {
    let s = |k: &str| card.get(k).and_then(Value::as_str).unwrap_or_default();
    let mut out = format!("{}  {}\n", s("id"), s("title"));
    out.push_str(&format!("  project {}  lane {}", s("project"), s("lane")));
    if let Some(status) = card.get("run_status").and_then(Value::as_str) {
        out.push_str(&format!("  run {} ({status})", s("run_id")));
    }
    out.push('\n');
    let description = s("description").trim();
    if !description.is_empty() {
        out.push_str(&format!("\n{description}\n"));
    }
    out
}

/// The body of `card new`.
pub fn new_body(m: &ArgMatches) -> Value {
    let get = |k: &str| m.get_one::<String>(k).cloned();
    let mut body = json!({
        "project": get("project").unwrap_or_default(),
        "title": get("title").unwrap_or_default(),
        "description": get("description").unwrap_or_default(),
    });
    if let Some(lane) = get("lane") {
        body["lane"] = json!(lane);
    }
    body
}

/// Prints an answer: JSON, or the rendered card; a failure goes to stderr.
pub(crate) fn print(
    result: Result<(u16, Value), String>,
    ok: &[u16],
    as_json: bool,
    render: fn(&Value) -> String,
) -> ExitCode {
    match result {
        Ok((status, body)) if ok.contains(&status) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
            } else {
                print!("{}", render(&body));
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("kordlet: {}", failure(status, &body));
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("kordlet: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn resolve(m: &ArgMatches) -> Result<Endpoint, ExitCode> {
    let env = |key: &str| std::env::var(key).ok();
    endpoint(m, &env).map_err(|e| {
        eprintln!("kordlet: {e}");
        ExitCode::from(2)
    })
}

/// Runs the `card` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let Some((name, m)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    let ep = match resolve(m) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let as_json = m.get_flag("json");
    let card = || m.get_one::<String>("card").cloned().unwrap_or_default();
    match name {
        "new" => print(
            send(&ep, "/api/v2/cards", &new_body(m), &new_key()),
            &[200, 201],
            as_json,
            render_card,
        ),
        "show" => print(
            fetch(&ep, &format!("/api/v2/cards/{}", encode(&card()))),
            &[200],
            as_json,
            render_card,
        ),
        "move" => {
            let lane = m.get_one::<String>("lane").cloned().unwrap_or_default();
            let path = format!("/api/v2/cards/{}/move", encode(&card()));
            print(
                send(&ep, &path, &json!({"lane": lane}), &new_key()),
                &[200],
                as_json,
                render_card,
            )
        }
        _ => ExitCode::from(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_new_needs_a_project_and_a_description_and_builds_the_v2_body() {
        let m = command()
            .try_get_matches_from([
                "card",
                "new",
                "Ship it",
                "--project",
                "demo",
                "--description",
                "Do the thing",
            ])
            .unwrap();
        let (_, sub) = m.subcommand().unwrap();
        assert_eq!(
            new_body(sub),
            json!({"project": "demo", "title": "Ship it", "description": "Do the thing"})
        );
        assert!(command().try_get_matches_from(["card", "new", "No project"]).is_err());
        assert!(
            command()
                .try_get_matches_from([
                    "card",
                    "new",
                    "T",
                    "--project",
                    "p",
                    "--description",
                    "d",
                    "--lane",
                    "done"
                ])
                .is_err(),
            "a new card starts in plan or waits in the backlog"
        );
    }

    #[test]
    fn a_card_renders_its_state_and_description() {
        let text = render_card(&json!({"id": "card-1", "title": "Add CSV export", "project": "demo",
            "lane": "implement", "run_id": "run-1", "run_status": "running", "description": "Export the board."}));
        assert!(text.starts_with("card-1  Add CSV export\n"));
        assert!(text.contains("lane implement  run run-1 (running)"));
        assert!(text.ends_with("Export the board.\n"));
    }
}
