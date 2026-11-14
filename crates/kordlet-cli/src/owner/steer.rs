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
        "Steer {} ({}) {what} on step {}{reason}\n",
        s("id"),
        s("mode"),
        s("step_id")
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
    let body = json!({"text": text, "mode": mode(matches)});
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
}
