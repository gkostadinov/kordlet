//! `kordlet tail <card>`: follows one card live, from `GET /api/v2/stream` (BUILD_PLAN P10-06).
//!
//! It loads the card's runs and steps first, then prints what concerns the card as it happens: its lane and run
//! state, its runs, its steps' progress and the agent's streamed text. A dropped stream reconnects after the last
//! sequence seen; a `resync` continues from the sequence the server names. `--json` prints each relevant frame as one
//! JSON line. It runs until interrupted.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::{Value, json};

use super::ask::{encode, fetch, with_endpoint_args};
use super::card::resolve;

/// The `tail` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("tail")
            .about("Follow a card live")
            .arg(Arg::new("card").value_name("CARD").help("The card id").required(true))
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON lines instead of text"),
            ),
    )
}

/// What the tail knows belongs to the card.
#[derive(Debug, Default)]
pub struct Known {
    pub card: String,
    pub runs: BTreeSet<String>,
    pub steps: BTreeSet<String>,
}

impl Known {
    /// Learns the runs and steps of a `GET /api/v2/cards/<id>/runs` page.
    pub fn learn(&mut self, page: &Value) {
        for run in page.get("items").and_then(Value::as_array).into_iter().flatten() {
            if let Some(id) = run.get("id").and_then(Value::as_str) {
                self.runs.insert(id.to_string());
            }
            for step in run.get("steps").and_then(Value::as_array).into_iter().flatten() {
                if let Some(id) = step.get("id").and_then(Value::as_str) {
                    self.steps.insert(id.to_string());
                }
            }
        }
    }

    /// The text of a frame that concerns the card, learning new runs and steps as they appear; `None` otherwise.
    pub fn line(&mut self, event: &str, data: &Value) -> Option<String> {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        match event {
            "card.patched" if s(data, "id") == self.card => {
                let run = data
                    .get("run_status")
                    .and_then(Value::as_str)
                    .map(|r| format!(", run {r}"))
                    .unwrap_or_default();
                Some(format!("[card] lane {}{run}\n", s(data, "lane")))
            }
            "run.patched" if s(data, "card_id") == self.card => {
                self.runs.insert(s(data, "id"));
                Some(format!("[run {}] {}\n", s(data, "id"), s(data, "status")))
            }
            "step.progress" if self.runs.contains(&s(data, "run_id")) => {
                let step = data.get("step").cloned().unwrap_or(Value::Null);
                self.steps.insert(s(&step, "id"));
                let summary = step
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(|t| format!(": {t}"))
                    .unwrap_or_default();
                Some(format!("[{}] {}{summary}\n", s(&step, "stage"), s(&step, "status")))
            }
            "delta" if self.steps.contains(&s(data, "step_id")) => Some(s(data, "text")),
            _ => None,
        }
    }
}

/// Runs the `tail` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let ep = match resolve(matches) {
        Ok(ep) => ep,
        Err(code) => return code,
    };
    let card = matches.get_one::<String>("card").cloned().unwrap_or_default();
    let as_json = matches.get_flag("json");
    let mut known = Known {
        card: card.clone(),
        ..Known::default()
    };
    match fetch(&ep, &format!("/api/v2/cards/{}/runs", encode(&card))) {
        Ok((200, page)) => known.learn(&page),
        Ok((status, body)) => {
            eprintln!("kordlet: {}", super::ask::failure(status, &body));
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("kordlet: {e}");
            return ExitCode::FAILURE;
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("kordlet: no runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let mut last: Option<String> = None;
        let mut first = true;
        loop {
            // After a drop or a resync, runs and steps may have started in the gap: learn them again.
            if !first && let Ok((200, page)) = fetch(&ep, &format!("/api/v2/cards/{}/runs", encode(&known.card))) {
                known.learn(&page);
            }
            first = false;
            let request = Request::get(&format!("{}/api/v2/stream", ep.url)).and_then(|r| r.bearer(&ep.token));
            let mut request = match request {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("kordlet: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(id) = &last {
                request = request.last_event_id(id);
            }
            match client.sse(&grant, request).await {
                Ok(mut stream) => {
                    while let Some(item) = stream.next().await {
                        let Ok(ev) = item else { break };
                        if !ev.id.is_empty() {
                            last = Some(ev.id.clone());
                        }
                        let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                        if ev.event == "resync" {
                            if let Some(seq) = data.get("last_seq").and_then(Value::as_i64) {
                                last = Some(seq.to_string());
                            }
                            break;
                        }
                        if let Some(text) = known.line(&ev.event, &data) {
                            if as_json {
                                println!("{}", json!({"event": ev.event, "id": ev.id, "data": data}));
                            } else {
                                print!("{text}");
                                use std::io::Write as _;
                                let _ = std::io::stdout().flush();
                            }
                        }
                    }
                }
                Err(kordlet_net::NetError::Status {
                    status: status @ (401 | 403),
                }) => {
                    eprintln!("kordlet: the controller refused the stream ({status}); check the token");
                    return ExitCode::FAILURE;
                }
                Err(e) => eprintln!("kordlet: the stream is down ({e}); retrying"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_cards_frames_are_shown_and_new_runs_and_steps_are_learned() {
        let mut k = Known {
            card: "card-1".into(),
            ..Known::default()
        };
        k.learn(&json!({"items": [{"id": "run-1", "steps": [{"id": "job-1"}]}]}));
        assert_eq!(
            k.line(
                "card.patched",
                &json!({"id": "card-1", "lane": "test", "run_status": "running"})
            ),
            Some("[card] lane test, run running\n".into())
        );
        assert_eq!(k.line("card.patched", &json!({"id": "card-2", "lane": "plan"})), None);
        assert_eq!(
            k.line("delta", &json!({"step_id": "job-1", "text": "Writing"})),
            Some("Writing".into())
        );
        assert_eq!(k.line("delta", &json!({"step_id": "job-9", "text": "other"})), None);
        // A new run of the card, then a new step of it.
        assert!(
            k.line(
                "run.patched",
                &json!({"id": "run-2", "card_id": "card-1", "status": "planning"})
            )
            .is_some()
        );
        let step = json!({"run_id": "run-2", "step": {"id": "job-2", "stage": "plan", "status": "running"}});
        assert_eq!(k.line("step.progress", &step), Some("[plan] running\n".into()));
        assert_eq!(
            k.line("delta", &json!({"step_id": "job-2", "text": "Planning"})),
            Some("Planning".into())
        );
    }
}
