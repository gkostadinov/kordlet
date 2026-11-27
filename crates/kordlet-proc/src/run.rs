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
    /// These bytes, then end of input.
    Bytes(Vec<u8>),
    /// A long-lived stdin (stream-json user messages, control requests, JSON-RPC): the feed's first bytes, then
    /// whatever its `StdinWriter` sends, until the writer closes it or the run ends. Made by `StdinSpec::feed`.
    Feed(StdinFeed),
}

impl StdinSpec {
    /// A stdin that stays open after `initial` and receives what the returned writer sends.
    pub fn feed(initial: Vec<u8>) -> (StdinSpec, StdinWriter) {
        let (tx, rx) = mpsc::channel();
        let feed = StdinFeed {
            initial,
            rx: Arc::new(std::sync::Mutex::new(Some(rx))),
        };
        (StdinSpec::Feed(feed), StdinWriter { tx })
    }
}

/// The reading side of a stdin feed. A feed is used by one run; a second run of the same command is refused.
#[derive(Clone)]
pub struct StdinFeed {
    initial: Vec<u8>,
    rx: Arc<std::sync::Mutex<Option<FeedReceiver>>>,
}

/// Messages to a fed stdin: bytes, or `None` for end of input.
type FeedReceiver = Receiver<Option<Vec<u8>>>;

impl std::fmt::Debug for StdinFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdinFeed")
            .field("initial", &self.initial.len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for StdinFeed {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.rx, &other.rx)
    }
}

impl Eq for StdinFeed {}

impl StdinFeed {
    fn take(&self) -> Option<FeedReceiver> {
        self.rx.lock().ok().and_then(|mut r| r.take())
    }
}

/// Writes to a running child's stdin. Clones write to the same stdin; `close` (from any clone), or dropping every
/// clone, ends the child's input.
#[derive(Debug, Clone)]
pub struct StdinWriter {
    tx: mpsc::Sender<Option<Vec<u8>>>,
}

/// The feed is closed or its run has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the child's stdin is closed")]
pub struct FeedClosed;

impl StdinWriter {
    /// Sends bytes as they are.
    pub fn write(&self, bytes: impl Into<Vec<u8>>) -> Result<(), FeedClosed> {
        self.tx.send(Some(bytes.into())).map_err(|_| FeedClosed)
    }
    /// Sends one line, adding the newline when it is missing.
    pub fn write_line(&self, line: &str) -> Result<(), FeedClosed> {
        let mut bytes = line.as_bytes().to_vec();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        self.write(bytes)
    }
    /// Ends the child's input (end of file).
    pub fn close(&self) {
        let _ = self.tx.send(None);
    }
}

/// What happens to a line longer than the line cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongLines {
    /// Stop the tree and mark the stream truncated (v1's default).
    Kill,
    /// Drop the line, count it (`OutputSink::skipped_line`) and go on; its bytes still count toward the general and
    /// session caps. v1's `skip_long_lines`, which harness sessions use: a stream-json line over the cap (a large
    /// tool result) is routine there.
    Skip,
}

/// Limits on the child's output, in bytes. `line` includes the line's terminator, as v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCaps {
    pub line: usize,
    pub general: usize,
    pub session: usize,
    pub long_lines: LongLines,
}

impl StreamCaps {
    /// v1's caps for a command: 1 MiB per line, 8 MiB in total; a longer line kills.
    pub const COMMAND: StreamCaps = StreamCaps {
        line: 1 << 20,
        general: 8 << 20,
        session: 256 << 20,
        long_lines: LongLines::Kill,
    };
    /// The caps of an executor session: 1 MiB per line, 256 MiB in total; a longer line is skipped and counted.
    pub const SESSION: StreamCaps = StreamCaps {
        line: 1 << 20,
        general: 256 << 20,
        session: 256 << 20,
        long_lines: LongLines::Skip,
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
    /// A line over the line cap was dropped (`LongLines::Skip`); `bytes` is its whole length.
    fn skipped_line(&mut self, stream: Stream, bytes: u64) {
        let _ = (stream, bytes);
    }
    /// The command's process started: `leader` leads its tree (its own process group on POSIX), by pid and birth
    /// time. Called once, before any output, by the system runner; a scripted runner starts no process.
    fn spawned(&mut self, leader: crate::tree::ProcIdentity) {
        let _ = leader;
    }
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
///
/// A leader that Kordlet stopped has `exit_code: None` and a signal: the signal it died of on POSIX, and
/// `Some(9)` on Windows, where the job is terminated with the reserved `windows::STOPPED_EXIT_CODE`. A caller tells
/// "the runner stopped it after its terminal result" (v1's `completion_cleanup = terminal_result`) from
/// `CancelToken::is_terminal()` together with `exit_code: None`. A leader that exited by itself keeps its exit code
/// even when the runner then stopped an orphan that held its output; that cleanup is not visible here.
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

/// A runner that answers from a script and records the argv and environment spec of every call.
#[derive(Debug, Default)]
pub struct ScriptedRunner {
    script: std::sync::Mutex<std::collections::VecDeque<Scripted>>,
    calls: std::sync::Mutex<Vec<Vec<OsString>>>,
    envs: std::sync::Mutex<Vec<EnvSpec>>,
}

impl ScriptedRunner {
    /// A runner that returns these answers in order.
    pub fn new(script: impl IntoIterator<Item = Scripted>) -> Self {
        ScriptedRunner {
            script: std::sync::Mutex::new(script.into_iter().collect()),
            calls: Default::default(),
            envs: Default::default(),
        }
    }
    /// The argv of every call so far.
    pub fn calls(&self) -> Vec<Vec<OsString>> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
    /// The environment spec of every call so far.
    pub fn envs(&self) -> Vec<EnvSpec> {
        self.envs.lock().map(|c| c.clone()).unwrap_or_default()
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
        if let Ok(mut envs) = self.envs.lock() {
            envs.push(cmd.env.clone());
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

/// One of the child's output streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

enum Msg {
    Line(Stream, Vec<u8>),
    TooLong(Stream),
    Skipped(Stream, u64),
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

/// Reads one stream line by line, under the line cap (terminator included). With `skip`, a longer line is dropped
/// and reported as `Skipped`; without, the reader reports `TooLong` and stops.
fn reader(stream: Stream, mut source: impl Read, line_cap: usize, skip: bool, tx: SyncSender<Msg>) {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = vec![0u8; 64 * 1024];
    // Bytes dropped so far of an over-long line whose end has not arrived yet.
    let mut skipping: Option<u64> = None;
    loop {
        let n = match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let data = &chunk[..n];
        let mut start = 0;
        while start < n {
            let newline = data[start..].iter().position(|&b| b == b'\n');
            if let Some(dropped) = skipping.as_mut() {
                match newline {
                    Some(pos) => {
                        *dropped += (pos + 1) as u64;
                        if tx.send(Msg::Skipped(stream, *dropped)).is_err() {
                            return;
                        }
                        skipping = None;
                        start += pos + 1;
                    }
                    None => {
                        *dropped += (n - start) as u64;
                        start = n;
                    }
                }
                continue;
            }
            let end = newline.map_or(n, |pos| start + pos + 1);
            let len = buf.len() + (end - start);
            if len > line_cap {
                if !skip {
                    let _ = tx.send(Msg::TooLong(stream));
                    return;
                }
                buf.clear();
                if newline.is_some() {
                    if tx.send(Msg::Skipped(stream, len as u64)).is_err() {
                        return;
                    }
                } else {
                    skipping = Some(len as u64);
                }
            } else if newline.is_some() {
                let line = if buf.is_empty() {
                    data[start..end].to_vec()
                } else {
                    buf.extend_from_slice(&data[start..end]);
                    std::mem::take(&mut buf)
                };
                if tx.send(Msg::Line(stream, line)).is_err() {
                    return;
                }
            } else {
                buf.extend_from_slice(&data[start..end]);
            }
            start = end;
        }
    }
    if let Some(dropped) = skipping {
        let _ = tx.send(Msg::Skipped(stream, dropped));
    } else if !buf.is_empty() {
        let _ = tx.send(Msg::Line(stream, buf));
    }
    let _ = tx.send(Msg::Eof(stream));
}

/// Feeds a child's stdin: the initial bytes, then each message until the feed is closed or the run is done.
fn feed_stdin(mut stdin: std::process::ChildStdin, initial: Vec<u8>, rx: Option<FeedReceiver>, done: Arc<AtomicBool>) {
    if !initial.is_empty() && (stdin.write_all(&initial).is_err() || stdin.flush().is_err()) {
        return;
    }
    let Some(rx) = rx else { return };
    while !done.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(bytes)) => {
                if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
                    return;
                }
            }
            Ok(None) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    // Dropping stdin closes it: the child sees end of input.
}

/// Runs a command to completion, a deadline or a cancel.
pub fn run(cmd: &BoundedCommand, sink: &mut dyn OutputSink, cancel: &CancelToken) -> Result<RunResult, RunError> {
    run_with_table(cmd, sink, cancel, tree::processes)
}

/// `run` with the process table read from `table` (tests: an unreadable table must end in `CleanupFailed`).
pub fn run_with_table(
    cmd: &BoundedCommand,
    sink: &mut dyn OutputSink,
    cancel: &CancelToken,
    table: tree::ProcessTable,
) -> Result<RunResult, RunError> {
    validate(cmd)?;
    if cancel.is_cancelled() {
        return Err(RunError::Cancelled { clean: true });
    }
    let feed = match &cmd.stdin {
        StdinSpec::Null => None,
        StdinSpec::Bytes(bytes) => Some((bytes.clone(), None)),
        StdinSpec::Feed(feed) => match feed.take() {
            Some(rx) => Some((feed.initial.clone(), Some(rx))),
            None => {
                return Err(RunError::Refused(
                    "this stdin feed was already used by another run".into(),
                ));
            }
        },
    };
    let mut command = tree::command(cmd, false)?;
    command
        .stdin(if feed.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = continuous_us();
    let deadline = started.saturating_add(cmd.deadline.as_micros().min(u64::MAX as u128) as u64);
    let mut spawned = Spawned::start(command, cmd.window)?.with_table(table);
    if let Some(leader) = crate::tree::identity(spawned.pid()) {
        sink.spawned(leader);
    }

    let feed_done = Arc::new(AtomicBool::new(false));
    if let Some((initial, rx)) = feed
        && let Some(stdin) = spawned.child_mut().stdin.take()
    {
        let done = feed_done.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stdin".into())
            .spawn(move || feed_stdin(stdin, initial, rx, done))
            .map_err(std::io::Error::other)?;
    }
    let (tx, rx) = mpsc::sync_channel::<Msg>(128);
    let line_cap = cmd.caps.line.max(1);
    let skip = cmd.caps.long_lines == LongLines::Skip;
    if let Some(out) = spawned.child_mut().stdout.take() {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stdout".into())
            .spawn(move || reader(Stream::Out, out, line_cap, skip, tx))
            .map_err(std::io::Error::other)?;
    }
    if let Some(err) = spawned.child_mut().stderr.take() {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("kordlet-run-stderr".into())
            .spawn(move || reader(Stream::Err, err, line_cap, skip, tx))
            .map_err(std::io::Error::other)?;
    }
    drop(tx);

    let outcome = watch(&mut spawned, &rx, cmd, deadline, sink, cancel);
    feed_done.store(true, Ordering::SeqCst);
    let grace = match outcome.ending {
        Ending::Finished | Ending::OrphanHolders => Duration::ZERO,
        _ => tree::STOP_GRACE,
    };
    let report = spawned.stop(grace);
    let cancelled = outcome.ending == Ending::Cancelled || cancel.is_cancelled();
    if !report.clean && !spawned.has_exited().unwrap_or(false) {
        // The leader would not die: never block on it. The handle's drop reaps it in the background.
        if cancelled {
            return Err(RunError::Cancelled { clean: false });
        }
        return Err(RunError::CleanupFailed {
            result: RunResult {
                exit_code: None,
                signal: None,
                timed_out: outcome.ending == Ending::Timeout,
                stdout_truncated: outcome.truncated[0],
                stderr_truncated: outcome.truncated[1],
            },
        });
    }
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
    if cancelled {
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
            Ok(Msg::Skipped(stream, bytes)) => {
                total += bytes;
                if total > total_cap {
                    truncated[idx(stream)] = true;
                    break Ending::Overflow;
                }
                sink.skipped_line(stream, bytes);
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
        match status.code() {
            Some(code) if code as u32 == crate::windows::STOPPED_EXIT_CODE => (None, Some(9)),
            code => (code, None),
        }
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
        reader(Stream::Out, &b"one\ntwo\nthree"[..], 8, false, tx);
        let got: Vec<Vec<u8>> = rx
            .iter()
            .filter_map(|m| match m {
                Msg::Line(_, l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(got, vec![b"one\n".to_vec(), b"two\n".to_vec(), b"three".to_vec()]);
        let (tx, rx) = mpsc::sync_channel(16);
        reader(Stream::Err, &b"0123456789abcdef\n"[..], 8, false, tx);
        assert!(matches!(rx.recv().unwrap(), Msg::TooLong(Stream::Err)));
        // The cap includes the terminator, as v1: 7 bytes and a newline fit in 8, 8 and a newline do not.
        let (tx, rx) = mpsc::sync_channel(16);
        reader(Stream::Out, &b"1234567\n12345678\n"[..], 8, false, tx);
        assert!(matches!(rx.recv().unwrap(), Msg::Line(_, l) if l == b"1234567\n"));
        assert!(matches!(rx.recv().unwrap(), Msg::TooLong(Stream::Out)));
    }

    /// A source that hands out its bytes a few at a time, so lines span reads.
    struct Trickle<'a>(&'a [u8], usize);

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.1.min(self.0.len()).min(out.len());
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn a_skipped_long_line_is_counted_and_the_lines_around_it_survive_across_reads() {
        let input = b"keep\n0123456789abcdefghij\nafter\nzzzzzzzzzzzz";
        for step in [1, 3, 7, 64] {
            let (tx, rx) = mpsc::sync_channel(64);
            reader(Stream::Out, Trickle(input, step), 8, true, tx);
            let got: Vec<String> = rx
                .iter()
                .map(|m| match m {
                    Msg::Line(_, l) => String::from_utf8(l).unwrap(),
                    Msg::Skipped(_, n) => format!("<skipped {n}>"),
                    Msg::TooLong(_) => "<too long>".into(),
                    Msg::Eof(_) => "<eof>".into(),
                })
                .collect();
            assert_eq!(
                got,
                ["keep\n", "<skipped 21>", "after\n", "<skipped 12>", "<eof>"],
                "step {step}"
            );
        }
    }

    #[test]
    fn many_tiny_lines_in_one_chunk_are_split_in_linear_time() {
        let input = b"a\n".repeat(64 * 1024);
        let (tx, rx) = mpsc::sync_channel(200_000);
        let started = continuous_us();
        reader(Stream::Out, &input[..], 1 << 20, false, tx);
        assert!(continuous_us() - started < 2_000_000);
        assert_eq!(rx.iter().filter(|m| matches!(m, Msg::Line(..))).count(), 64 * 1024);
    }

    #[test]
    fn a_feed_writer_sends_lines_and_closes() {
        let (spec, writer) = StdinSpec::feed(b"first\n".to_vec());
        let StdinSpec::Feed(feed) = &spec else { unreachable!() };
        assert_eq!(spec.clone(), spec);
        writer.write_line("second").unwrap();
        writer.close();
        let rx = feed.take().unwrap();
        assert!(feed.take().is_none(), "a feed is used once");
        assert_eq!(rx.recv().unwrap(), Some(b"second\n".to_vec()));
        assert_eq!(rx.recv().unwrap(), None);
        drop(rx);
        assert_eq!(writer.write("late"), Err(FeedClosed));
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
