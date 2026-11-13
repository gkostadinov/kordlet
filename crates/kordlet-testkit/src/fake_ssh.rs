//! A fake SSH host for target tests (P8-05): a `Runner` that answers `ssh ... sh -s` from a table of scripts and
//! records every script it was sent. Nothing is executed; a script with no answer is a refused run, a configured
//! "lost answer" times out (the outcome is unknown).

use std::collections::BTreeMap;
use std::sync::Mutex;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, OutputSink, RunError, RunResult, Runner, StdinSpec};

/// One scripted answer.
#[derive(Debug, Clone)]
pub enum Answer {
    Exit(i32, String),
    /// The command ran past its deadline: the step's outcome is unknown.
    Lost,
}

/// The fake host.
#[derive(Default)]
pub struct FakeSsh {
    /// The answer to a script containing this needle (first match wins, in key order).
    pub answers: BTreeMap<String, Answer>,
    sent: Mutex<Vec<String>>,
}

impl FakeSsh {
    pub fn new(answers: impl IntoIterator<Item = (&'static str, Answer)>) -> FakeSsh {
        FakeSsh {
            answers: answers.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            sent: Mutex::new(Vec::new()),
        }
    }

    /// Every script sent so far.
    pub fn sent(&self) -> Vec<String> {
        self.sent.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Runner for FakeSsh {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        _cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        let script = match &cmd.stdin {
            StdinSpec::Bytes(b) => String::from_utf8_lossy(b).to_string(),
            _ => String::new(),
        };
        if let Ok(mut s) = self.sent.lock() {
            s.push(script.clone());
        }
        let answer = self
            .answers
            .iter()
            .find(|(needle, _)| script.contains(needle.as_str()))
            .map(|(_, a)| a.clone())
            .ok_or_else(|| RunError::Refused("the fake host has no answer".into()))?;
        let result = |code: Option<i32>, timed_out: bool| RunResult {
            exit_code: code,
            signal: None,
            timed_out,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        Ok(match answer {
            Answer::Exit(code, out) => {
                sink.stdout(out.as_bytes());
                result(Some(code), false)
            }
            Answer::Lost => result(None, true),
        })
    }
}
