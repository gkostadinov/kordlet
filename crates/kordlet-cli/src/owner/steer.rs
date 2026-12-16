//! `kordlet steer <card> <message> [--interrupt|--redirect]`: the owner's guidance into a running card, through
//! `POST /api/v2/cards/<id>/steers` (BUILD_PLAN P10-06). The controller delivers it to the step that runs now.

use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};

use super::ask::{encode, new_key, send, with_endpoint_args};
use super::card::{print, resolve};

/// The `steer` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("steer")
            .about("Send a steering message into a running card")
            .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
            .arg(
                Arg::new("message")
                    .value_name("MESSAGE")
                    .help("The message")
                    .required(true),
            )
            .arg(
                Arg::new("interrupt")
                    .long("interrupt")
                    .action(ArgAction::SetTrue)
                    .conflicts_with("redirect")
                    .help("Interrupt the current turn"),
            )
            .arg(
                Arg::new("redirect")
                    .long("redirect")
                    .action(ArgAction::SetTrue)
                    .help("Interrupt and drop the current approach"),
            )
            .arg(
                Arg::new("attach")
                    .long("attach")
                    .value_name("ATTACHMENT_ID")
                    .action(ArgAction::Append)
                    .help("Carry a file of the card (its attachment id, uploaded unpinned first); at most 4"),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

/// The steer's mode from the flags.
pub fn mode(m: &ArgMatches) -> &'static str {
    if m.get_flag("redirect") {
        "redirect"
    } else if m.get_flag("interrupt") {
        "interrupt"
    } else {
        "queue"
    }
}

/// The attachment ids the flags name, in order; more than the limit is refused here, before anything is sent.
pub fn attachments(m: &ArgMatches) -> Result<Vec<String>, String> {
    let ids: Vec<String> = m.get_many::<String>("attach").into_iter().flatten().cloned().collect();
    let max = kordlet_types::api::common::attachment::MAX_PER_STEER;
    if ids.len() > max {
        return Err(format!("A steer can carry at most {max} attachments"));
    }
    Ok(ids)
}

/// The request body: the text and mode, and the files only when there are some.
pub fn body(text: &str, mode: &str, attachments: &[String]) -> Value {
    let mut body = json!({"text": text, "mode": mode});
    if !attachments.is_empty() {
        body["attachments"] = json!(attachments);
    }
    body
}

/// The files a steer carries, as a line; empty when it carries none.
fn files_line(steer: &Value) -> String {
    let files: Vec<String> = steer
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| {
            let s = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or_default();
            let (name, kind) = (s("name"), s("type"));
            match (name.is_empty(), kind.is_empty()) {
                (false, false) => format!("{name} ({kind})"),
                (false, true) => name.to_string(),
                _ => s("id").to_string(),
            }
        })
        .collect();
    if files.is_empty() {
        String::new()
    } else {
        format!("Files: {}\n", files.join(", "))
    }
}

/// Where the steer stands, in words.
pub fn render_steer(steer: &Value) -> String {
    let s = |k: &str| steer.get(k).and_then(Value::as_str).unwrap_or_default();
    let what = match s("delivery") {
        "applied" => "applied",
        "delivered" => "delivered to the agent",
        "rejected" => "rejected",
        _ => "queued",
    };
    let reason = steer
        .get("reason")
        .and_then(Value::as_str)
        .map(|r| format!(": {r}"))
        .unwrap_or_default();
    format!(
        "Steer {} ({}) {what} on step {}{reason}\n{}",
        s("id"),
        s("mode"),
        s("step_id"),
        files_line(steer)
    )
}

/// Runs the `steer` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let ep = match resolve(matches) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let card = matches.get_one::<String>("card").cloned().unwrap_or_default();
    let text = matches.get_one::<String>("message").cloned().unwrap_or_default();
    let attached = match attachments(matches) {
        Ok(ids) => ids,
        Err(e) => {
            eprintln!("kordlet: {e}");
            return ExitCode::from(2);
        }
    };
    let body = body(&text, mode(matches), &attached);
    let path = format!("/api/v2/cards/{}/steers", encode(&card));
    print(
        send(&ep, &path, &body, &new_key()),
        &[202],
        matches.get_flag("json"),
        render_steer,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_comes_from_the_flags_and_interrupt_and_redirect_exclude_each_other() {
        let m = |args: &[&str]| command().try_get_matches_from(args.to_vec());
        assert_eq!(mode(&m(&["steer", "c", "hi"]).unwrap()), "queue");
        assert_eq!(mode(&m(&["steer", "c", "hi", "--interrupt"]).unwrap()), "interrupt");
        assert_eq!(mode(&m(&["steer", "c", "hi", "--redirect"]).unwrap()), "redirect");
        assert!(m(&["steer", "c", "hi", "--interrupt", "--redirect"]).is_err());
        assert!(m(&["steer", "c"]).is_err(), "a message is required");
        let text = render_steer(&json!({"id": "s1", "mode": "interrupt", "step_id": "job-1", "delivery": "queued"}));
        assert_eq!(text, "Steer s1 (interrupt) queued on step job-1\n");
    }

    #[test]
    fn attachments_are_repeatable_limited_to_four_and_sent_only_when_given() {
        let m = |args: &[&str]| command().try_get_matches_from(args.to_vec()).unwrap();
        let none = m(&["steer", "c", "hi"]);
        assert_eq!(attachments(&none).unwrap(), Vec::<String>::new());
        assert_eq!(
            body("hi", "queue", &[]),
            json!({"text": "hi", "mode": "queue"}),
            "no attachments key without files"
        );
        let two = m(&[
            "steer",
            "c",
            "hi",
            "--attach",
            "attachment-a",
            "--attach",
            "attachment-b",
        ]);
        let ids = attachments(&two).unwrap();
        assert_eq!(ids, ["attachment-a", "attachment-b"]);
        assert_eq!(
            body("hi", "queue", &ids)["attachments"],
            json!(["attachment-a", "attachment-b"])
        );
        let mut five = vec!["steer", "c", "hi"];
        for _ in 0..5 {
            five.extend(["--attach", "attachment-x"]);
        }
        assert_eq!(
            attachments(&m(&five)).unwrap_err(),
            "A steer can carry at most 4 attachments"
        );
    }

    #[test]
    fn a_steer_with_files_lists_them_by_name_or_else_by_id() {
        let text = render_steer(
            &json!({"id": "s1", "mode": "queue", "step_id": "job-1", "delivery": "queued",
            "attachments": [
                {"id": "attachment-1", "name": "button.png", "type": "image/png"},
                {"id": "attachment-2", "name": "spec.pdf", "type": "application/pdf"},
                {"id": "attachment-3"}]}),
        );
        assert_eq!(
            text,
            "Steer s1 (queue) queued on step job-1\nFiles: button.png (image/png), spec.pdf (application/pdf), attachment-3\n"
        );
    }
}
