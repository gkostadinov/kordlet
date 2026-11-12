//! Sleep and wall-clock jumps.
//!
//! Time asleep is the growth of the gap between the continuous clock and the awake clock, on every OS. A wall-clock
//! jump (an NTP step, a manual change) is the wall clock moving by a different amount than the continuous clock, and
//! is reported separately, so a jump is never mistaken for sleep and sleep never for a jump.

use kordlet_types::TsUs;

/// One reading of the three clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Readings {
    pub continuous_us: u64,
    pub awake_us: u64,
    pub wall: TsUs,
}

impl Readings {
    /// Reads the real clocks.
    pub fn now() -> Self {
        Readings {
            continuous_us: crate::clock::continuous_us(),
            awake_us: crate::clock::awake_us(),
            wall: crate::clock::wall_us(),
        }
    }

    /// Continuous minus awake: the total time slept since both clocks started.
    pub fn slept_total_us(&self) -> u64 {
        self.continuous_us.saturating_sub(self.awake_us)
    }
}

/// What happened between two readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Interval {
    /// Time the machine slept.
    pub slept_us: u64,
    /// Elapsed real time, sleep included.
    pub elapsed_us: u64,
    /// How far the wall clock moved beyond elapsed real time (negative: it was set back). Zero within tolerance.
    pub wall_jump_us: i64,
}

impl Interval {
    /// Whether the machine slept noticeably.
    pub fn slept(&self) -> bool {
        self.slept_us > 0
    }
}

/// Watches the clocks between calls.
#[derive(Debug, Clone)]
pub struct SleepWatch {
    last: Readings,
    /// Gaps below this are clock read skew, not sleep.
    pub sleep_tolerance_us: u64,
    /// Wall moves within this of real time are drift, not a jump.
    pub jump_tolerance_us: u64,
}

impl SleepWatch {
    /// Starts watching from a reading.
    pub fn new(start: Readings) -> Self {
        SleepWatch {
            last: start,
            sleep_tolerance_us: 50_000,
            jump_tolerance_us: 2_000_000,
        }
    }

    /// Starts watching from the real clocks.
    pub fn start() -> Self {
        Self::new(Readings::now())
    }

    /// Takes a new reading and reports what happened since the last one.
    pub fn observe(&mut self, now: Readings) -> Interval {
        let prev = self.last;
        self.last = now;
        let elapsed = now.continuous_us.saturating_sub(prev.continuous_us);
        let gap_growth = now.slept_total_us().saturating_sub(prev.slept_total_us());
        let slept = if gap_growth >= self.sleep_tolerance_us {
            gap_growth.min(elapsed)
        } else {
            0
        };
        let wall_delta = now.wall.0.saturating_sub(prev.wall.0);
        let jump = wall_delta.saturating_sub(elapsed.min(i64::MAX as u64) as i64);
        let wall_jump_us = if jump.unsigned_abs() > self.jump_tolerance_us {
            jump
        } else {
            0
        };
        Interval {
            slept_us: slept,
            elapsed_us: elapsed,
            wall_jump_us,
        }
    }

    /// Reads the real clocks and reports.
    pub fn poll(&mut self) -> Interval {
        self.observe(Readings::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(continuous: u64, awake: u64, wall: i64) -> Readings {
        Readings {
            continuous_us: continuous,
            awake_us: awake,
            wall: TsUs(wall),
        }
    }

    #[test]
    fn a_simulated_sleep_advances_continuous_and_not_awake() {
        let mut watch = SleepWatch::new(r(1_000_000, 1_000_000, 10_000_000));
        // One second awake.
        let i = watch.observe(r(2_000_000, 2_000_000, 11_000_000));
        assert_eq!(
            i,
            Interval {
                slept_us: 0,
                elapsed_us: 1_000_000,
                wall_jump_us: 0
            }
        );
        // An hour asleep: continuous and wall move, awake does not.
        let hour = 3_600_000_000;
        let i = watch.observe(r(2_000_000 + hour, 2_000_000, 11_000_000 + hour as i64));
        assert_eq!(i.slept_us, hour);
        assert_eq!(i.elapsed_us, hour);
        assert_eq!(i.wall_jump_us, 0);
        assert!(i.slept());
    }

    #[test]
    fn a_wall_clock_jump_is_reported_separately_from_sleep() {
        let mut watch = SleepWatch::new(r(0, 0, 0));
        // One awake second, but the wall clock was set forward by ten minutes.
        let i = watch.observe(r(1_000_000, 1_000_000, 601_000_000));
        assert_eq!(i.slept_us, 0);
        assert_eq!(i.wall_jump_us, 600_000_000);
        // And back again.
        let i = watch.observe(r(2_000_000, 2_000_000, 2_000_000));
        assert_eq!(i.wall_jump_us, -600_000_000);
        // Small drift is not a jump; small read skew is not sleep.
        let i = watch.observe(r(3_000_010, 3_000_000, 3_500_000));
        assert_eq!((i.slept_us, i.wall_jump_us), (0, 0));
    }

    #[test]
    fn the_real_clocks_report_no_jump_over_a_short_wait() {
        let mut watch = SleepWatch::start();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let i = watch.poll();
        assert!(i.elapsed_us >= 2_000);
        assert_eq!(i.wall_jump_us, 0);
    }
}
