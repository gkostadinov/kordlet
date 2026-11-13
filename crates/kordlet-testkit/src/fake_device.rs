//! A fake attached device for target tests (P8-09): answers `devtool id|fw|flash|print` calls, records every argv,
//! remembers the last image flashed (as its sha256), and can lose the answer to a flash after applying it.

use std::sync::Mutex;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, OutputSink, RunError, RunResult, Runner};

/// The fake device.
pub struct FakeDevice {
    serial: String,
    lose_flash: bool,
    firmware: Mutex<String>,
    runs: Mutex<Vec<Vec<String>>>,
}

impl FakeDevice {
    pub fn new(serial: &str) -> FakeDevice {
        FakeDevice {
            serial: serial.into(),
            lose_flash: false,
            firmware: Mutex::new(String::new()),
            runs: Mutex::new(Vec::new()),
        }
    }

    /// The device applies a flash and then the answer is lost (the run times out).
    pub fn losing_flash(mut self) -> FakeDevice {
        self.lose_flash = true;
        self
    }

    /// Every argv run so far.
    pub fn runs(&self) -> Vec<Vec<String>> {
        self.runs.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

impl Runner for FakeDevice {
    fn run(&self, cmd: &BoundedCommand, sink: &mut dyn OutputSink, _c: &CancelToken) -> Result<RunResult, RunError> {
        let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().to_string()).collect();
        if let Ok(mut r) = self.runs.lock() {
            r.push(argv.clone());
        }
        let done = |code: Option<i32>, timed_out: bool| RunResult {
            exit_code: code,
            signal: None,
            timed_out,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        match argv.get(1).map(String::as_str) {
            Some("id") => {
                sink.stdout(self.serial.as_bytes());
                Ok(done(Some(0), false))
            }
            Some("fw") => {
                let fw = self.firmware.lock().map(|f| f.clone()).unwrap_or_default();
                sink.stdout(fw.as_bytes());
                Ok(done(Some(0), false))
            }
            Some("flash") => {
                let file = argv.get(3).cloned().unwrap_or_default();
                let bytes = std::fs::read(&file).unwrap_or_default();
                if let Ok(mut f) = self.firmware.lock() {
                    *f = kordlet_types::hash::sha256_hex(&bytes);
                }
                Ok(if self.lose_flash {
                    done(None, true)
                } else {
                    done(Some(0), false)
                })
            }
            Some("print") => Ok(done(Some(0), false)),
            _ => Err(RunError::Refused("the fake device has no such tool".into())),
        }
    }
}
