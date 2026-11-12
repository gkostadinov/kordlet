//! The clocks: one that counts time asleep and one that does not.
//!
//! `continuous_us` keeps counting while the machine sleeps (`CLOCK_BOOTTIME` on Linux, `mach_continuous_time` via
//! `CLOCK_MONOTONIC` on macOS, `QueryInterruptTime` on Windows); every lease and grace deadline uses it.
//! `awake_us` counts awake time only (`CLOCK_MONOTONIC` on Linux, `mach_absolute_time` via `CLOCK_UPTIME_RAW` on
//! macOS, `QueryUnbiasedInterruptTime` on Windows). `std::time::Instant` is not used for deadlines: it excludes sleep
//! on macOS and Linux and includes it on Windows.

use kordlet_types::{Clock, TsUs};

/// Microseconds that keep counting while the machine sleeps.
pub fn continuous_us() -> u64 {
    #[cfg(unix)]
    {
        crate::posix::clock_us(crate::posix::CONTINUOUS)
    }
    #[cfg(windows)]
    {
        crate::windows::interrupt_times_us().0
    }
}

/// Microseconds that count awake time only.
pub fn awake_us() -> u64 {
    #[cfg(unix)]
    {
        crate::posix::clock_us(crate::posix::AWAKE)
    }
    #[cfg(windows)]
    {
        crate::windows::interrupt_times_us().1
    }
}

/// Wall-clock time in unix microseconds.
pub fn wall_us() -> TsUs {
    let now = std::time::SystemTime::now();
    let us = match now.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_micros().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_micros().min(i64::MAX as u128) as i64),
    };
    TsUs(us)
}

/// The system clock: wall time plus the two OS clocks.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> TsUs {
        wall_us()
    }
    fn monotonic_us(&self) -> u64 {
        awake_us()
    }
    fn continuous_us(&self) -> u64 {
        continuous_us()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_clocks_are_monotonic_and_ordered() {
        let (c1, a1) = (continuous_us(), awake_us());
        std::thread::sleep(std::time::Duration::from_millis(5));
        let (c2, a2) = (continuous_us(), awake_us());
        assert!(c1 > 0 && a1 > 0, "a clock reads 0");
        assert!(c2 > c1 && a2 > a1, "a clock did not advance: {c1}->{c2}, {a1}->{a2}");
        // Both advanced by about the same awake interval.
        assert!(c2 - c1 >= 4_000 && a2 - a1 >= 4_000);
        // Time asleep can only add to the continuous clock, never to the awake one. The two may start from different
        // origins on some systems, so compare growth rather than values; allow a little skew between the two reads.
        assert!((c2 - c1) + 2_000 >= (a2 - a1));
    }

    #[test]
    fn the_system_clock_reads_wall_time_after_2020() {
        let clock = SystemClock;
        assert!(clock.now().0 > 1_577_836_800_000_000);
        assert!(clock.continuous_us() > 0);
        assert!(clock.monotonic_us() > 0);
    }
}
