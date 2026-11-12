//! `kordlet admin pause` and `resume`: stop and restart the writer over the admin socket.
//!
//! The controller serves the socket itself (`kordlet_controller::admin_sock`), independent of its HTTP stack, and
//! submits each command to the one writer, so these commands never open `journal.db` a second time and work while the
//! HTTP listener is down. `pause` and `resume` are v1's `POST /api/v1/control`: paused, no new work starts and what is
//! running goes on.

use std::path::Path;
use std::process::ExitCode;

use clap::{ArgMatches, Command};
use serde_json::{Value, json};

use crate::config::{self, Failure};

/// Sends one request to the controller's admin socket in `run_dir` and answers its reply. An answer that says
/// `ok: false` is an error that carries the controller's reason.
pub fn call(run_dir: &Path, request: &Value) -> Result<Value, Failure> {
    let answer = kordlet_controller::admin_sock::call(run_dir, request).map_err(|e| {
        Failure(format!(
            "the controller did not answer on its admin socket in {} ({e}); is it running with this run directory?",
            run_dir.display()
        ))
    })?;
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(answer)
    } else {
        let reason = answer
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the controller refused the request");
        Err(Failure(reason.to_string()))
    }
}

fn control(matches: &ArgMatches, op: &str) -> Result<(), Failure> {
    let target = config::target(matches)?;
    let answer = call(&target.run_dir, &json!({"op": op}))?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// The `pause` command.
pub fn command() -> Command {
    config::target_args(Command::new("pause")).about("Pause the writer: no new work starts, running work goes on")
}

/// Runs the `pause` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("pause", control(matches, "pause"))
}

/// The `resume` command.
pub fn resume_command() -> Command {
    config::target_args(Command::new("resume")).about("Resume the writer")
}

/// Runs the `resume` command.
pub fn resume_run(matches: &ArgMatches) -> ExitCode {
    config::finish("resume", control(matches, "resume"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::controller::test_support;

    /// Sends a request from a blocking thread, as the command does, while the controller runs on the runtime.
    async fn ask(run_dir: &Path, request: Value) -> Result<Value, Failure> {
        let run_dir: PathBuf = run_dir.to_path_buf();
        tokio::task::spawn_blocking(move || call(&run_dir, &request))
            .await
            .expect("joined")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_and_resume_reach_the_one_writer_over_the_socket() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = dir.path().join("run");
        let handle = test_support::start(&dir.path().join("data"), &run_dir);
        let status = ask(&run_dir, json!({"op": "status"})).await.expect("status");
        assert_eq!(status["paused"], json!(false));
        let paused = ask(&run_dir, json!({"op": "pause"})).await.expect("pause");
        assert_eq!(paused["ok"], json!(true));
        assert_eq!(
            ask(&run_dir, json!({"op": "status"})).await.expect("status")["paused"],
            json!(true),
            "the writer applied it"
        );
        ask(&run_dir, json!({"op": "resume"})).await.expect("resume");
        assert_eq!(
            ask(&run_dir, json!({"op": "status"})).await.expect("status")["paused"],
            json!(false)
        );
        handle.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_carries_the_controllers_reason() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run_dir = dir.path().join("run");
        let handle = test_support::start(&dir.path().join("data"), &run_dir);
        let error = ask(&run_dir, json!({"op": "nope"})).await.unwrap_err();
        assert!(error.0.contains("unknown admin op"), "{}", error.0);
        handle.shutdown().await;
    }

    #[test]
    fn a_controller_that_is_not_there_is_named_by_its_run_directory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = call(dir.path(), &json!({"op": "pause"})).unwrap_err();
        assert!(error.0.contains("admin socket"), "{}", error.0);
        assert!(error.0.contains("is it running"), "{}", error.0);
    }

    #[test]
    fn the_commands_take_the_target_of_every_admin_command() {
        for command in [command(), resume_command()] {
            let matches = command.try_get_matches_from(["x", "--run-dir", "/tmp/r", "--config", "k.toml"]);
            assert!(matches.is_ok());
        }
    }
}
