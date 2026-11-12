//! `kordlet admin redact-event`: replaces one event payload with a tombstone.
//!
//! The controller does it over its admin socket, in the same transaction as the `system.event_redacted` event that
//! names the sequence number and the kept hash, so the chain still verifies and the redaction is itself audited
//! (`ARCHITECTURE.md` 3.4). It is for a secret that slipped past redaction and for an owner purge.

use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use serde_json::json;

use crate::config::{self, Failure};

/// The `redact-event` command.
pub fn command() -> Command {
    config::target_args(Command::new("redact-event"))
        .about("Redact one event: its payload becomes a tombstone and the chain still verifies")
        .arg(
            Arg::new("seq")
                .value_name("SEQ")
                .help("Sequence number of the event")
                .required(true),
        )
        .arg(
            Arg::new("reason")
                .long("reason")
                .value_name("TEXT")
                .help("Why the event is redacted")
                .required(true),
        )
}

/// The sequence number and the reason a command line names.
fn request(matches: &ArgMatches) -> Result<(i64, String), Failure> {
    let seq = matches.get_one::<String>("seq").map(String::as_str).unwrap_or_default();
    let seq: i64 = seq
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Failure("SEQ must be a positive integer".to_string()))?;
    let reason = matches
        .get_one::<String>("reason")
        .map(|r| r.trim().to_string())
        .unwrap_or_default();
    if reason.is_empty() {
        return Err(Failure("--reason must say why the event is redacted".to_string()));
    }
    Ok((seq, reason))
}

fn redact(matches: &ArgMatches) -> Result<(), Failure> {
    let (seq, reason) = request(matches)?;
    let target = config::target(matches)?;
    let answer = super::pause::call(
        &target.run_dir,
        &json!({"op": "redact-event", "seq": seq, "reason": reason, "by": "admin"}),
    )?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// Runs the `redact-event` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("redact-event", redact(matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::test_support;

    fn parse(args: &[&str]) -> Result<(i64, String), Failure> {
        let mut argv = vec!["redact-event"];
        argv.extend_from_slice(args);
        request(&command().get_matches_from(argv))
    }

    #[test]
    fn the_sequence_number_and_the_reason_are_checked_before_anything_is_sent() {
        assert_eq!(
            parse(&["12", "--reason", "  a leaked key "]).expect("valid"),
            (12, "a leaked key".to_string())
        );
        for seq in ["0", "abc", "1.5", "99999999999999999999"] {
            assert!(parse(&[seq, "--reason", "x"]).is_err(), "{seq:?}");
        }
        let error = parse(&["5", "--reason", "   "]).unwrap_err();
        assert!(error.0.contains("--reason"), "{}", error.0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_redaction_leaves_a_tombstone_an_audit_event_and_a_chain_that_verifies() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = dir.path().join("run");
        let handle = test_support::start(&dir.path().join("data"), &run_dir);
        let ask = |request: serde_json::Value| {
            let run = run_dir.clone();
            async move {
                tokio::task::spawn_blocking(move || super::super::pause::call(&run, &request))
                    .await
                    .expect("joined")
            }
        };
        ask(json!({"op": "pause"})).await.expect("pause");
        let status = ask(json!({"op": "status"})).await.expect("status");
        let last = status["last_seq"].as_i64().expect("a sequence number");
        assert!(last >= 1, "the pause was journaled: {status}");
        let answer = ask(json!({"op": "redact-event", "seq": 1, "reason": "a secret slipped through", "by": "admin"}))
            .await
            .expect("redacted");
        assert_eq!(answer["ok"], json!(true));
        let readers = handle.journal().readers();
        let tombstone = readers.event(1).expect("read").expect("the event is still there");
        assert!(
            kordlet_types::event::is_tombstone(&tombstone.payload),
            "{}",
            tombstone.payload
        );
        let audit_seq = answer["seq"].as_i64().expect("the audit event");
        let audit = readers.event(audit_seq).expect("read").expect("event");
        assert_eq!(audit.kind, "system.event_redacted");
        handle.journal().verify_chain(None).expect("the chain still verifies");
        let refused = ask(json!({"op": "redact-event", "seq": 99999, "reason": "x"})).await;
        assert!(refused.is_err(), "an event that does not exist is refused");
        handle.shutdown().await;
    }
}
