//! The bounded subprocess runner: argv only, no shell, stream caps and a deadline.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use crate::env::EnvSpec;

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

/// Whether a child may show a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Hidden,
    Inherit,
}

/// Receives the child's output as it arrives.
pub trait OutputSink {
    fn stdout(&mut self, chunk: &[u8]);
    fn stderr(&mut self, chunk: &[u8]);
}

/// Cancels a running command.
#[derive(Debug, Clone, Default)]
pub struct CancelToken;

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Why a command could not be run.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The operation is a stub.
    #[error("not built yet")]
    NotBuilt,
    /// The child could not be started.
    #[error("cannot start the command: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Runs a command to completion, a deadline or a cancel.
#[allow(unused)]
pub fn run(cmd: &BoundedCommand, sink: &mut dyn OutputSink, cancel: &CancelToken) -> Result<RunResult, RunError> {
    todo!()
}
