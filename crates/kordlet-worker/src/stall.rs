//! The stall watchdog inside a session (`ARCHITECTURE.md` 4.5, P4-14). Flag `StallWatchdog` (handback class exact;
//! with it off the worker behaves as v1: nothing is probed, interrupted or killed for silence).
//!
//! A progress watermark moves on any sign of work: token deltas where the driver streams partial messages, and
//! otherwise the CLI process's CPU time and network bytes; during a tool call, the child's CPU time and output. A
//! stream that carries only complete messages is therefore not a stall while the process works. Measured from the
//! watermark, with no tool running:
//!
//! | Silence | Action |
//! |---|---|
//! | [`Thresholds::probe`] (120 s) | probe the session |
//! | [`Thresholds::interrupt`] (300 s) | interrupt it and send "continue" in the same session |
//! | [`Thresholds::kill`] (600 s) | kill the process tree and report `transient.provider_stream_stalled` |
//!
//! A tool that runs past its declared timeout is `transient.tool_timeout`. The thresholds are configuration
//! (`stall_probe_s`, `stall_interrupt_s`, `stall_kill_s`); the defaults are checked against the silent gaps of the
//! imported transcripts before the flag is turned on. The watchdog is pure: the caller feeds it observations and the
//! time (`Clock::continuous_us`, so time asleep counts) and performs what [`Watchdog::tick`] answers.

use std::time::Duration;

use serde_json::Value;

/// The silences that trigger each action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    pub probe: Duration,
    pub interrupt: Duration,
    pub kill: Duration,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds {
            probe: Duration::from_secs(120),
            interrupt: Duration::from_secs(300),
            kill: Duration::from_secs(600),
        }
    }
}

impl Thresholds {
    /// The thresholds a worker configuration sets; missing or unusable values keep the defaults, and the three
    /// stay in order (a later threshold is never before an earlier one).
    pub fn from_config(config: &Value) -> Thresholds {
        let d = Thresholds::default();
        let secs = |key: &str, default: Duration| {
            config
                .get(key)
                .and_then(Value::as_u64)
                .filter(|s| *s > 0)
                .map_or(default, Duration::from_secs)
        };
        let probe = secs("stall_probe_s", d.probe);
        let interrupt = secs("stall_interrupt_s", d.interrupt).max(probe);
        let kill = secs("stall_kill_s", d.kill).max(interrupt);
        Thresholds { probe, interrupt, kill }
    }
}

/// A sign of life the session or its tool gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// A streamed token delta or any event of the session's stream.
    Stream,
    /// The CLI process's total CPU time and network bytes so far; progress when either grew.
    Process {
        cpu_ms: u64,
        net_bytes: u64,
    },
    /// A tool call started, with its declared timeout.
    ToolStarted {
        timeout: Option<Duration>,
    },
    /// The running tool printed something.
    ToolOutput,
    /// The running tool's child CPU time so far; progress when it grew.
    ToolCpu {
        cpu_ms: u64,
    },
    ToolEnded,
}

/// What the caller must do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallAction {
    Probe,
    /// Interrupt the turn and send "continue" in the same session.
    InterruptAndContinue,
    /// Kill the process tree and report this failure code (`class.code`).
    Kill {
        failure_code: &'static str,
    },
}

/// The failure a silent session ends with.
pub const STREAM_STALLED: &str = "transient.provider_stream_stalled";
/// The failure a tool past its declared timeout ends with.
pub const TOOL_TIMEOUT: &str = "transient.tool_timeout";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tool {
    started_us: u64,
    timeout: Option<Duration>,
    cpu_ms: u64,
}

/// The watchdog of one session.
#[derive(Debug, Clone)]
pub struct Watchdog {
    thresholds: Thresholds,
    enabled: bool,
    watermark_us: u64,
    cpu_ms: u64,
    net_bytes: u64,
    tool: Option<Tool>,
    /// 0: nothing done for this silence; 1: probed; 2: interrupted; 3: killed.
    stage: u8,
}

fn us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

impl Watchdog {
    /// A watchdog for a session that starts at `now_us`; `enabled` is the flag.
    pub fn new(thresholds: Thresholds, enabled: bool, now_us: u64) -> Watchdog {
        Watchdog {
            thresholds,
            enabled,
            watermark_us: now_us,
            cpu_ms: 0,
            net_bytes: 0,
            tool: None,
            stage: 0,
        }
    }

    fn progress(&mut self, now_us: u64) {
        self.watermark_us = self.watermark_us.max(now_us);
        // A new sign of life starts the ladder again.
        if self.stage < 3 {
            self.stage = 0;
        }
    }

    /// Feeds one observation made at `now_us`.
    pub fn observe(&mut self, p: Progress, now_us: u64) {
        match p {
            Progress::Stream | Progress::ToolOutput => self.progress(now_us),
            Progress::Process { cpu_ms, net_bytes } => {
                let grew = cpu_ms > self.cpu_ms || net_bytes > self.net_bytes;
                self.cpu_ms = self.cpu_ms.max(cpu_ms);
                self.net_bytes = self.net_bytes.max(net_bytes);
                if grew {
                    self.progress(now_us);
                }
            }
            Progress::ToolStarted { timeout } => {
                self.tool = Some(Tool {
                    started_us: now_us,
                    timeout,
                    cpu_ms: 0,
                });
                self.progress(now_us);
            }
            Progress::ToolCpu { cpu_ms } => {
                let grew = self.tool.as_ref().is_some_and(|t| cpu_ms > t.cpu_ms);
                if let Some(t) = self.tool.as_mut() {
                    t.cpu_ms = t.cpu_ms.max(cpu_ms);
                }
                if grew {
                    self.progress(now_us);
                }
            }
            Progress::ToolEnded => {
                self.tool = None;
                self.progress(now_us);
            }
        }
    }

    /// How long the session has given no sign of life at `now_us`.
    pub fn silence(&self, now_us: u64) -> Duration {
        Duration::from_micros(now_us.saturating_sub(self.watermark_us))
    }

    /// What to do at `now_us`, at most once per threshold for one silence. Nothing while the flag is off.
    pub fn tick(&mut self, now_us: u64) -> Option<StallAction> {
        if !self.enabled || self.stage >= 3 {
            return None;
        }
        if let Some(tool) = self.tool {
            // A running tool is judged by its own timeout; its CPU and output already move the watermark.
            if let Some(timeout) = tool.timeout
                && now_us.saturating_sub(tool.started_us) > us(timeout)
            {
                self.stage = 3;
                return Some(StallAction::Kill {
                    failure_code: TOOL_TIMEOUT,
                });
            }
            return None;
        }
        let silence = now_us.saturating_sub(self.watermark_us);
        let t = self.thresholds;
        if silence >= us(t.kill) {
            self.stage = 3;
            return Some(StallAction::Kill {
                failure_code: STREAM_STALLED,
            });
        }
        if silence >= us(t.interrupt) && self.stage < 2 {
            self.stage = 2;
            return Some(StallAction::InterruptAndContinue);
        }
        if silence >= us(t.probe) && self.stage < 1 {
            self.stage = 1;
            return Some(StallAction::Probe);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const S: u64 = 1_000_000;

    /// Ticks every second from `from` to `to` seconds; answers each action with its second.
    fn run(w: &mut Watchdog, from: u64, to: u64, mut each: impl FnMut(&mut Watchdog, u64)) -> Vec<(u64, StallAction)> {
        let mut out = Vec::new();
        for s in from..=to {
            each(w, s);
            if let Some(a) = w.tick(s * S) {
                out.push((s, a));
            }
        }
        out
    }

    #[test]
    fn a_silent_session_is_probed_then_interrupted_then_killed() {
        let mut w = Watchdog::new(Thresholds::default(), true, 0);
        let actions = run(&mut w, 0, 900, |_, _| {});
        assert_eq!(
            actions,
            [
                (120, StallAction::Probe),
                (300, StallAction::InterruptAndContinue),
                (
                    600,
                    StallAction::Kill {
                        failure_code: STREAM_STALLED
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_long_build_that_prints_is_never_a_stall() {
        let mut w = Watchdog::new(Thresholds::default(), true, 0);
        w.observe(Progress::ToolStarted { timeout: None }, 0);
        let actions = run(&mut w, 0, 20 * 60, |w, s| {
            if s % 30 == 0 {
                w.observe(Progress::ToolOutput, s * S);
            }
        });
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn a_session_that_burns_cpu_without_events_is_not_interrupted() {
        let mut w = Watchdog::new(Thresholds::default(), true, 0);
        let actions = run(&mut w, 0, 10 * 60, |w, s| {
            w.observe(
                Progress::Process {
                    cpu_ms: s * 900,
                    net_bytes: 0,
                },
                s * S,
            );
        });
        assert!(actions.is_empty(), "{actions:?}");
        // Once the CPU stops, the silence counts from there.
        let actions = run(&mut w, 601, 1300, |w, _| {
            w.observe(
                Progress::Process {
                    cpu_ms: 540_000,
                    net_bytes: 0,
                },
                0,
            );
        });
        assert_eq!(actions.first(), Some(&(720, StallAction::Probe)));
    }

    #[test]
    fn a_tool_past_its_timeout_is_a_tool_timeout_and_progress_restarts_the_ladder() {
        let mut w = Watchdog::new(Thresholds::default(), true, 0);
        assert_eq!(run(&mut w, 0, 130, |_, _| {}), [(120, StallAction::Probe)]);
        w.observe(Progress::Stream, 130 * S);
        assert_eq!(
            run(&mut w, 131, 260, |_, _| {}),
            [(250, StallAction::Probe)],
            "probed again after progress"
        );
        w.observe(
            Progress::ToolStarted {
                timeout: Some(Duration::from_secs(60)),
            },
            260 * S,
        );
        let actions = run(&mut w, 261, 400, |_, _| {});
        assert_eq!(
            actions,
            [(
                321,
                StallAction::Kill {
                    failure_code: TOOL_TIMEOUT
                }
            )]
        );
    }

    #[test]
    fn with_the_flag_off_nothing_is_probed_or_interrupted() {
        let mut w = Watchdog::new(Thresholds::default(), false, 0);
        assert!(run(&mut w, 0, 3600, |_, _| {}).is_empty());
    }

    #[test]
    fn thresholds_come_from_configuration_and_stay_in_order() {
        let t = Thresholds::from_config(&json!({"stall_probe_s": 60, "stall_interrupt_s": 30, "stall_kill_s": 0}));
        assert_eq!(t.probe, Duration::from_secs(60));
        assert_eq!(t.interrupt, Duration::from_secs(60), "never before the probe");
        assert_eq!(t.kill, Duration::from_secs(600), "zero keeps the default");
        assert_eq!(Thresholds::from_config(&json!({})), Thresholds::default());
    }
}
