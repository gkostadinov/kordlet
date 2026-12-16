//! `kordlet card`: creates, shows and moves cards through `/api/v2/cards` (BUILD_PLAN P10-06).
//!
//! `card new <title> --project <p> --description <text> [--lane backlog|plan]`, `card show <card>`,
//! `card move <card> <lane>`, and the card's files: `card attach <card> <file> [--key K]`, `card attachments <card>`,
//! `card pin|unpin|detach <card> <attachment>`. Human text on a terminal, the API's JSON with `--json`. Each mutation sends one fresh
//! idempotency key, so a command that is retried by hand makes a new card, while the API's own retries do not.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use super::ask::{Endpoint, encode, endpoint, failure, fetch, new_key, send, send_raw, with_endpoint_args};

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
        .subcommand(with_endpoint_args(
            Command::new("attach")
                .about("Attach an image or PDF file to a card")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(
                    Arg::new("file")
                        .value_name("FILE")
                        .help("A PNG, JPEG, WebP, GIF or PDF file, at most 10 MB")
                        .required(true),
                )
                .arg(
                    Arg::new("key").long("key").value_name("KEY").help(
                        "An idempotency key (8-128 characters): sending the same file again with it adds it once",
                    ),
                )
                .arg(json_flag()),
        ))
        .subcommand(with_endpoint_args(
            Command::new("attachments")
                .about("List the files a card holds")
                .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
                .arg(json_flag()),
        ))
        .subcommand(attachment_command("pin", "Give a file to the card's steps"))
        .subcommand(attachment_command(
            "unpin",
            "Keep a file on the card without giving it to its steps",
        ))
        .subcommand(attachment_command("detach", "Remove a file from the card"))
}

fn attachment_command(name: &'static str, about: &'static str) -> Command {
    with_endpoint_args(
        Command::new(name)
            .about(about)
            .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
            .arg(
                Arg::new("attachment")
                    .value_name("ATTACHMENT")
                    .help("The file's id (see `card attachments`)")
                    .required(true),
            )
            .arg(json_flag()),
    )
}

/// The `Content-Type` of a file about to be attached: what its first bytes show, else what its name says; the API
/// reads the type from the bytes and refuses a file whose declared type differs, so the bytes win.
pub fn media_type_of(name: &str, bytes: &[u8]) -> String {
    use kordlet_types::api::common::attachment::Kind;
    if let Some(kind) = Kind::sniff(bytes) {
        return kind.mime().to_string();
    }
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "png" => Kind::Png,
        "jpg" | "jpeg" => Kind::Jpeg,
        "webp" => Kind::Webp,
        "gif" => Kind::Gif,
        "pdf" => Kind::Pdf,
        _ => return "application/octet-stream".to_string(),
    }
    .mime()
    .to_string()
}

/// The path of `card attach`: the card and the file's name.
pub fn attach_path(card: &str, file_name: &str) -> String {
    format!("/api/v2/cards/{}/attachments?name={}", encode(card), encode(file_name))
}

/// The text of the files a card holds.
pub fn render_attachments(page: &Value) -> String {
    let items = page.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "No files.\n".to_string();
    }
    items
        .iter()
        .map(|a| {
            let s = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or_default();
            let pinned = if a.get("pinned").and_then(Value::as_bool).unwrap_or(false) {
                "pinned"
            } else {
                "unpinned"
            };
            format!(
                "{}  {}  {}  {} bytes  {}  {}\n",
                s("id"),
                s("name"),
                s("type"),
                a.get("size").and_then(Value::as_u64).unwrap_or(0),
                pinned,
                s("source")
            )
        })
        .collect()
}

/// The text of one attached file.
pub fn render_attachment(a: &Value) -> String {
    render_attachments(&json!({"items": [a]}))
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
        "attach" => {
            let file = m.get_one::<String>("file").cloned().unwrap_or_default();
            let bytes = match std::fs::read(&file) {
                Ok(bytes) => bytes,
                Err(e) => {
                    eprintln!("kordlet: cannot read {file}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let file_name = std::path::Path::new(&file)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let content_type = media_type_of(&file_name, &bytes);
            let key = m.get_one::<String>("key").cloned().unwrap_or_else(new_key);
            print(
                send_raw(
                    &ep,
                    "POST",
                    &attach_path(&card(), &file_name),
                    Some((&content_type, bytes)),
                    &key,
                ),
                &[200, 201],
                as_json,
                render_attachment,
            )
        }
        "attachments" => print(
            fetch(&ep, &format!("/api/v2/cards/{}/attachments", encode(&card()))),
            &[200],
            as_json,
            render_attachments,
        ),
        "pin" | "unpin" => {
            let path = format!(
                "/api/v2/cards/{}/attachments/{}/pin",
                encode(&card()),
                encode(m.get_one::<String>("attachment").map_or("", String::as_str))
            );
            print(
                send(&ep, &path, &json!({"pinned": name == "pin"}), &new_key()),
                &[200],
                as_json,
                render_card,
            )
        }
        "detach" => {
            let path = format!(
                "/api/v2/cards/{}/attachments/{}",
                encode(&card()),
                encode(m.get_one::<String>("attachment").map_or("", String::as_str))
            );
            print(
                send_raw(&ep, "DELETE", &path, None, &new_key()),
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

    #[test]
    fn card_attach_takes_a_card_and_a_file_and_an_optional_key() {
        let m = command()
            .try_get_matches_from(["card", "attach", "card-1", "shot.png", "--key", "retry-0001"])
            .unwrap();
        let (name, sub) = m.subcommand().unwrap();
        assert_eq!(name, "attach");
        assert_eq!(sub.get_one::<String>("file").map(String::as_str), Some("shot.png"));
        assert_eq!(sub.get_one::<String>("key").map(String::as_str), Some("retry-0001"));
        assert!(command().try_get_matches_from(["card", "attach", "card-1"]).is_err());
        assert_eq!(
            attach_path("card 1", "my shot.png"),
            "/api/v2/cards/card%201/attachments?name=my%20shot.png"
        );
    }

    #[test]
    fn pin_unpin_and_detach_take_a_card_and_an_attachment() {
        for name in ["pin", "unpin", "detach"] {
            let m = command()
                .try_get_matches_from(["card", name, "card-1", "attachment-ab"])
                .unwrap();
            let (got, sub) = m.subcommand().unwrap();
            assert_eq!(got, name);
            assert_eq!(
                sub.get_one::<String>("attachment").map(String::as_str),
                Some("attachment-ab")
            );
            assert!(command().try_get_matches_from(["card", name, "card-1"]).is_err());
        }
        assert!(command().try_get_matches_from(["card", "attachments"]).is_err());
    }

    #[test]
    fn the_media_type_comes_from_the_bytes_then_the_name_and_files_are_listed() {
        assert_eq!(media_type_of("x.bin", b"\x89PNG\r\n\x1a\nxx"), "image/png");
        assert_eq!(media_type_of("x.PDF", b"nothing"), "application/pdf");
        assert_eq!(media_type_of("x.jpeg", b""), "image/jpeg");
        assert_eq!(media_type_of("x.txt", b"hi"), "application/octet-stream");
        let text = render_attachments(
            &json!({"items": [{"id": "attachment-1", "name": "a.png", "type": "image/png",
            "size": 12, "pinned": false, "source": "card"}]}),
        );
        assert_eq!(text, "attachment-1  a.png  image/png  12 bytes  unpinned  card\n");
        assert_eq!(render_attachments(&json!({"items": []})), "No files.\n");
    }
}
