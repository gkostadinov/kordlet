//! The bounded subprocess runner: argv only, no shell, stream caps and a deadline.
//!
//! A command runs as its own process tree (`tree`). Its stdin is null unless bytes are piped; stdout and stderr are
//! read separately, line by line, and handed to the sink. A line over the line cap, or more output in total than the
//! general cap (or the session cap, whichever is lower), kills the tree and marks the stream truncated. The deadline
//! is measured on the clock that keeps counting while the machine sleeps, never on `std::time::Instant`.
//!
//! When the caller reports a terminal result (`CancelToken::terminal`), the child gets `tree::TERMINAL_GRACE` to
//! exit on its own before its tree is stopped. When the leader exits while something it started still holds its
//! output open, that holder gets the same grace and is then stopped: a command never leaves orphans behind. A tree
//! whose stop cannot be confirmed is an error (`CleanupFailed`), so a failure never turns into success during
//! cleanup.
//!
//! Ported from v1's `adapters.run_process` (`swarmhub/adapters.py:527-657`).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use crate::clock::continuous_us;
use crate::env::EnvSpec;
use crate::tree::{self, Spawned};

/// A command to run under bounds.
#[derive(Debug, Clone)]
pub struct BoundedCommand {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: EnvSpec,
    pub stdin: StdinSpec,
    pub caps: StreamCaps,
    pub deadline: Duration,
    pub window: WindowMode,
}

impl BoundedCommand {
    /// A command with null stdin, the command caps, a hidden window and the inherited environment.
    pub fn new<I, S>(argv: I, cwd: impl Into<PathBuf>, deadline: Duration) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        BoundedCommand {
            argv: argv.into_iter().map(Into::into).collect(),
            cwd: cwd.into(),
            env: EnvSpec::InheritStripped,
            stdin: StdinSpec::Null,
            caps: StreamCaps::COMMAND,
            deadline,
            window: WindowMode::Hidden,
        }
    }
}

/// What the child reads from stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinSpec {
    Null,
    Bytes(Vec<u8>),
}

/// Limits on the child's output, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCaps {
    pub line: usize,
    pub general: usize,
    pub session: usize,
}

impl StreamCaps {
    /// v1's caps for a command: 1 MiB per line, 8 MiB in total.
    pub const COMMAND: StreamCaps = StreamCaps {
        line: 1 << 20,
        general: 8 << 20,
        session: 256 << 20,
    };
    /// The caps of an executor session: 1 MiB per line, 256 MiB in total.
    pub const SESSION: StreamCaps = StreamCaps {
        line: 1 << 20,
        general: 256 << 20,
        session: 256 << 20,
    };

    /// The total the run may produce across both streams.
    pub fn total(&self) -> usize {
        self.general.min(self.session)
    }
}

impl Default for StreamCaps {
    fn default() -> Self {
        StreamCaps::COMMAND
    }
}

/// Whether a child may show a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Hidden,
    Inherit,
}

/// Receives the child's output as it arrives: one complete line per call, with its terminator, or the last
/// unterminated fragment at the end of a stream.
pub trait OutputSink {
    fn stdout(&mut self, chunk: &[u8]);
    fn stderr(&mut self, chunk: &[u8]);
}

/// A sink that keeps everything (for tests and short commands).
#[derive(Debug, Default, Clone)]
pub struct CollectSink {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl OutputSink for CollectSink {
    fn stdout(&mut self, chunk: &[u8]) {
        self.stdout.extend_from_slice(chunk);
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.stderr.extend_from_slice(chunk);
    }
}

/// A sink that drops everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl OutputSink for NullSink {
    fn stdout(&mut self, _: &[u8]) {}
    fn stderr(&mut self, _: &[u8]) {}
}

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    terminal: AtomicBool,
}

/// Cancels a running command, or tells the runner that the child reported a terminal result. Clones share state.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    state: Arc<CancelState>,
}

impl CancelToken {
    /// A fresh token.
    pub fn new() -> Self {
        Self::default()
    }
    /// Stops the command; the run ends with `RunError::Cancelled`, even if the child has already finished.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
    }
    /// Whether `cancel` was called.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }
    /// The child reported a terminal result: it gets `tree::TERMINAL_GRACE` to exit before its tree is stopped.
    pub fn terminal(&self) {
        self.state.terminal.store(true, Ordering::SeqCst);
    }
    /// Whether `terminal` was called.
    pub fn is_terminal(&self) -> bool {
        self.state.terminal.load(Ordering::SeqCst)
    }
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl RunResult {
    /// Exit code 0, within the deadline and with nothing cut.
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.stdout_truncated && !self.stderr_truncated
    }
}

/// Why a command could not be run, or did not end in a result the caller may trust.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The command itself is not acceptable (empty argv, NUL in an argument, a shell shim).
    #[error("refused command: {0}")]
    Refused(String),
    /// The child could not be started.
    #[error("cannot start the command: {0}")]
    Spawn(#[from] std::io::Error),
    /// The caller cancelled the run. `clean` says whether the tree was confirmed gone.
    #[error("cancelled")]
    Cancelled { clean: bool },
    /// The tree could not be confirmed stopped. The result is what was known; it is never a success.
    #[error("the process tree could not be confirmed stopped")]
    CleanupFailed { result: RunResult },
}

/// Something that runs bounded commands; the system runner in production, a scripted one in tests.
pub trait Runner: Send + Sync {
    fn run(&self, cmd: &BoundedCommand, sink: &mut dyn OutputSink, cancel: &CancelToken)
    -> Result<RunResult, RunError>;
}

/// Runs commands for real.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        run(cmd, sink, cancel)
    }
}

/// One scripted answer of `ScriptedRunner`.
#[derive(Debug, Clone)]
pub struct Scripted {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub result: RunResult,
}

/// A runner that answers from a script and records the argv of every call.
#[derive(Debug, Default)]
pub struct ScriptedRunner {
    script: std::sync::Mutex<std::collections::VecDeque<Scripted>>,
    calls: std::sync::Mutex<Vec<Vec<OsString>>>,
}

impl ScriptedRunner {
    /// A runner that returns these answers in order.
    pub fn new(script: impl IntoIterator<Item = Scripted>) -> Self {
        ScriptedRunner {
            script: std::sync::Mutex::new(script.into_iter().collect()),
            calls: Default::default(),
        }
    }
    /// The argv of every call so far.
    pub fn calls(&self) -> Vec<Vec<OsString>> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Runner for ScriptedRunner {
    fn run(
        &self,
        cmd: &BoundedCommand,
        sink: &mut dyn OutputSink,
        cancel: &CancelToken,
    ) -> Result<RunResult, RunError> {
        validate(cmd)?;
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(cmd.argv.clone());
        }
        if cancel.is_cancelled() {
            return Err(RunError::Cancelled { clean: true });
        }
        let next = self.script.lock().ok().and_then(|mut s| s.pop_front());
        let Some(answer) = next else {
            return Err(RunError::Refused("the script has no answer left".into()));
        };
        if !answer.stdout.is_empty() {
            sink.stdout(&answer.stdout);
        }
        if !answer.stderr.is_empty() {
            sink.stderr(&answer.stderr);
        }
        Ok(answer.result)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Out,
    Err,
}

enum Msg {
    Line(Stream, Vec<u8>),
    TooLong(Stream),
    Eof(Stream),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The leader exited and both streams closed.
    Finished,
    /// The leader exited but something still held its output after the grace.
    OrphanHolders,
    Timeout,
    Cancelled,
    Overflow,
    /// A terminal result was reported and the child did not exit within the grace.
    TerminalGrace,
}

fn validate(cmd: &BoundedCommand) -> Result<(), RunError> {
    let Some(program) = cmd.argv.first() else {
        return Err(RunError::Refused("the command has no program".into()));
    };
    if program.is_empty() {
        return Err(RunError::Refused("the program name is empty".into()));
    }
    if cmd.argv.iter().any(|a| a.as_encoded_bytes().contains(&0)) {
        return Err(RunError::Refused("an argument contains NUL".into()));
    }
    if crate::windows::is_shell_shim(std::path::Path::new(program)) && cfg!(windows) {
        return Err(RunError::Refused(
            "a .cmd or .bat program would run through cmd.exe; resolve the native executable".into(),
        ));
    }
    Ok(())
}

/// Reads one stream line by line, under the line cap.
fn reader(stream: Stream, mut source: impl Read, line_cap: usize, tx: SyncSender<Msg>) {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if line.len() > line_cap + 1 {
                let _ = tx.send(Msg::TooLong(stream));
                return;
            }
            if tx.send(Msg::Line(stream, line)).is_err() {
                return;
            }
        }
        if buf.len() > line_cap {
            let _ = tx.send(Msg::TooLong(stream));
            return;
        }
    }
    if !buf.is_empty() {
        let _ = tx.send(Msg::Line(stream, buf));
    }
    let _ = tx.send(Msg::Eof(stream));
}

/// Runs a command to completion, a deadline or a cancel.
pub fn run(cmd: &BoundedCommand, sink: &mut dyn OutputSink, cancel: &CancelToken) -> Result<RunResult, RunError> {
    validate(cmd)?;
    let mut command = tree::command(cmd, false)?;
    command
        .stdin(match cmd.stdin {
            StdinSpec::Null => Stdio::null(),
            StdinSpec::Bytes(_) => Stdio::piped(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = continuous_us();
    let deadline = started.saturating_add(cmd.deadline.as_micros().min(u64::MAX as u128) as u64);
    let mut spawned = Spawned::start(command, cmd.window)?;

    if let StdinSpec::Bytes(bytes) = &cmd.stdin
        && let Some(mut stdin) = spawned.child_mut().stdin.take()
    {
        let bytes = bytes.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stdin".into())
            .spawn(move || {
                let _ = stdin.write_all(&bytes);
                // Dropping stdin closes it: the child sees end of input.
            })
            .map_err(std::io::Error::other)?;
    }
    let (tx, rx) = mpsc::sync_channel::<Msg>(128);
    let line_cap = cmd.caps.line.max(1);
    if let Some(out) = spawned.child_mut().stdout.take() {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stdout".into())
            .spawn(move || reader(Stream::Out, out, line_cap, tx))
            .map_err(std::io::Error::other)?;
    }
    if let Some(err) = spawned.child_mut().stderr.take() {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stderr".into())
            .spawn(move || reader(Stream::Err, err, line_cap, tx))
            .map_err(std::io::Error::other)?;
    }
    drop(tx);

    let outcome = watch(&mut spawned, &rx, cmd, deadline, sink, cancel);
    let grace = match outcome.ending {
        Ending::Finished | Ending::OrphanHolders => Duration::ZERO,
        _ => tree::STOP_GRACE,
    };
    let report = spawned.stop(grace);
    let status = spawned.finish()?;
    let (exit_code, signal) = decode(status);
    let result = RunResult {
        exit_code,
        signal,
        timed_out: outcome.ending == Ending::Timeout,
        stdout_truncated: outcome.truncated[0],
        stderr_truncated: outcome.truncated[1],
    };
    // Cancellation wins even when exit and end of output happened together.
    if outcome.ending == Ending::Cancelled || cancel.is_cancelled() {
        return Err(RunError::Cancelled { clean: report.clean });
    }
    if !report.clean {
        return Err(RunError::CleanupFailed { result });
    }
    Ok(result)
}

struct Outcome {
    ending: Ending,
    truncated: [bool; 2],
}

fn watch(
    spawned: &mut Spawned,
    rx: &Receiver<Msg>,
    cmd: &BoundedCommand,
    deadline: u64,
    sink: &mut dyn OutputSink,
    cancel: &CancelToken,
) -> Outcome {
    let total_cap = cmd.caps.total() as u64;
    let grace_us = tree::TERMINAL_GRACE.as_micros() as u64;
    let mut total: u64 = 0;
    let mut eof = [false; 2];
    let mut truncated = [false; 2];
    let mut terminal_at: Option<u64> = None;
    let mut exited_at: Option<u64> = None;
    let mut last_track = 0u64;
    let idx = |s: Stream| if s == Stream::Out { 0 } else { 1 };
    let ending = loop {
        if cancel.is_cancelled() {
            break Ending::Cancelled;
        }
        let now = continuous_us();
        if now >= deadline {
            break Ending::Timeout;
        }
        if now.saturating_sub(last_track) >= 250_000 {
            spawned.track();
            last_track = now;
        }
        if cancel.is_terminal() {
            let at = *terminal_at.get_or_insert_with(|| {
                spawned.track();
                now
            });
            if now.saturating_sub(at) >= grace_us && !spawned.has_exited().unwrap_or(false) {
                break Ending::TerminalGrace;
            }
        }
        if spawned.has_exited().unwrap_or(false) {
            if eof[0] && eof[1] {
                break Ending::Finished;
            }
            let at = *exited_at.get_or_insert(now);
            if now.saturating_sub(at) >= grace_us {
                break Ending::OrphanHolders;
            }
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Msg::Line(stream, line)) => {
                total += line.len() as u64;
                if total > total_cap {
                    truncated[idx(stream)] = true;
                    break Ending::Overflow;
                }
                match stream {
                    Stream::Out => sink.stdout(&line),
                    Stream::Err => sink.stderr(&line),
                }
            }
            Ok(Msg::TooLong(stream)) => {
                truncated[idx(stream)] = true;
                break Ending::Overflow;
            }
            Ok(Msg::Eof(stream)) => eof[idx(stream)] = true,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                eof = [true, true];
                if spawned.has_exited().unwrap_or(false) {
                    break Ending::Finished;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    Outcome { ending, truncated }
}

fn decode(status: std::process::ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_default_to_v1_command_limits() {
        let caps = StreamCaps::default();
        assert_eq!(caps.line, 1024 * 1024);
        assert_eq!(caps.total(), 8 * 1024 * 1024);
        assert_eq!(StreamCaps::SESSION.total(), 256 * 1024 * 1024);
    }

    #[test]
    fn empty_and_nul_argv_are_refused_before_anything_starts() {
        let mut sink = NullSink;
        let empty = BoundedCommand::new(Vec::<OsString>::new(), ".", Duration::from_secs(1));
        assert!(matches!(
            run(&empty, &mut sink, &CancelToken::new()),
            Err(RunError::Refused(_))
        ));
        let nul = BoundedCommand::new(["a\0b"], ".", Duration::from_secs(1));
        assert!(matches!(
            run(&nul, &mut sink, &CancelToken::new()),
            Err(RunError::Refused(_))
        ));
    }

    #[test]
    fn the_reader_splits_lines_and_stops_at_the_line_cap() {
        let (tx, rx) = mpsc::sync_channel(16);
        reader(Stream::Out, &b"one\ntwo\nthree"[..], 8, tx);
        let got: Vec<Vec<u8>> = rx
            .iter()
            .filter_map(|m| match m {
                Msg::Line(_, l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(got, vec![b"one\n".to_vec(), b"two\n".to_vec(), b"three".to_vec()]);
        let (tx, rx) = mpsc::sync_channel(16);
        reader(Stream::Err, &b"0123456789abcdef\n"[..], 8, tx);
        assert!(matches!(rx.recv().unwrap(), Msg::TooLong(Stream::Err)));
    }

    #[test]
    fn the_scripted_runner_answers_in_order_and_records_calls() {
        let ok = RunResult {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let runner = ScriptedRunner::new([Scripted {
            stdout: b"hi\n".to_vec(),
            stderr: vec![],
            result: ok.clone(),
        }]);
        let mut sink = CollectSink::default();
        let cmd = BoundedCommand::new(["git", "status"], ".", Duration::from_secs(1));
        assert_eq!(runner.run(&cmd, &mut sink, &CancelToken::new()).unwrap(), ok);
        assert_eq!(sink.stdout, b"hi\n");
        assert_eq!(
            runner.calls(),
            vec![vec![OsString::from("git"), OsString::from("status")]]
        );
        assert!(matches!(
            runner.run(&cmd, &mut sink, &CancelToken::new()),
            Err(RunError::Refused(_))
        ));
    }
}
