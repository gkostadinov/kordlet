//! The virtual clock and the seeded randomness of the simulator.
//!
//! [`SimClock`] keeps the three clocks of `kordlet_types::Clock` apart, because the faults the simulator injects
//! move them differently: plain time passing moves all three, laptop sleep moves the wall clock and the continuous
//! clock but not the awake-only monotonic one, and a wall-clock step (NTP) moves the wall clock alone. Every lease
//! and grace deadline in the simulated world is measured on the continuous clock, as in production.
//!
//! [`SimRng`] is the only source of randomness in a simulation: one seed makes one schedule, so a failing seed is a
//! reproducible bug report. It is SplitMix64, which is small, fast, and good enough for choosing schedules; it is not
//! a cryptographic generator and nothing in the simulator needs one.

use std::sync::{Arc, Mutex, PoisonError};

use kordlet_types::{Clock, Entropy, TsUs};

/// The wall-clock time a simulation starts at unless a script says otherwise: 2026-01-01T00:00:00Z.
pub const DEFAULT_START: TsUs = TsUs(1_767_225_600_000_000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Readings {
    wall_us: i64,
    monotonic_us: u64,
    continuous_us: u64,
}

/// A virtual clock. Clones share one time, so the world, the scripted workers and anything handed an
/// `Arc<dyn Clock>` read the same instant.
#[derive(Debug, Clone)]
pub struct SimClock {
    inner: Arc<Mutex<Readings>>,
}

impl SimClock {
    /// A clock at `start`, with both counters at zero.
    pub fn new(start: TsUs) -> SimClock {
        SimClock {
            inner: Arc::new(Mutex::new(Readings {
                wall_us: start.0,
                monotonic_us: 0,
                continuous_us: 0,
            })),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Readings) -> R) -> R {
        // A panic while holding the lock cannot leave the readings half-written: every update is a few additions.
        let mut readings = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut readings)
    }

    /// Time passes while the machine is awake: all three clocks move by `us`.
    pub fn advance(&self, us: u64) {
        self.with(|r| {
            r.wall_us = r.wall_us.saturating_add(i64::try_from(us).unwrap_or(i64::MAX));
            r.monotonic_us = r.monotonic_us.saturating_add(us);
            r.continuous_us = r.continuous_us.saturating_add(us);
        });
    }

    /// The machine sleeps for `us`: the wall clock and the continuous clock move, the awake-only clock does not.
    pub fn sleep(&self, us: u64) {
        self.with(|r| {
            r.wall_us = r.wall_us.saturating_add(i64::try_from(us).unwrap_or(i64::MAX));
            r.continuous_us = r.continuous_us.saturating_add(us);
        });
    }

    /// The wall clock is stepped (an NTP correction, forwards or backwards); the counters do not move.
    pub fn step_wall(&self, us: i64) {
        self.with(|r| r.wall_us = r.wall_us.saturating_add(us));
    }
}

impl Clock for SimClock {
    fn now(&self) -> TsUs {
        TsUs(self.with(|r| r.wall_us))
    }
    fn monotonic_us(&self) -> u64 {
        self.with(|r| r.monotonic_us)
    }
    fn continuous_us(&self) -> u64 {
        self.with(|r| r.continuous_us)
    }
}

/// Seeded randomness: SplitMix64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRng {
    state: u64,
}

impl SimRng {
    /// A generator for one seed.
    pub fn new(seed: u64) -> SimRng {
        SimRng { state: seed }
    }

    /// An independent generator derived from this one and a label, so adding draws in one part of a simulation does
    /// not shift the draws of another.
    pub fn fork(&mut self, label: &str) -> SimRng {
        let mut mixed = self.next_u64();
        for byte in label.bytes() {
            mixed = mix(mixed ^ u64::from(byte));
        }
        SimRng::new(mixed)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.state)
    }

    /// A number in `0..n`; `0` when `n` is zero.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        // Lemire's multiply-shift: unbiased enough for schedules, and never a modulo of a small range.
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    /// A number in `lo..=hi`.
    pub fn between(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.below(hi - lo + 1)
    }

    /// True with probability `per_mille / 1000`.
    pub fn chance(&mut self, per_mille: u32) -> bool {
        self.below(1000) < u64::from(per_mille)
    }

    /// An index into a slice of `len` items, or `None` when it is empty.
    pub fn index(&mut self, len: usize) -> Option<usize> {
        (len > 0).then(|| self.below(len as u64) as usize)
    }

    /// Lower-case hex of `bytes` random bytes.
    pub fn hex(&mut self, bytes: usize) -> String {
        let mut buf = vec![0u8; bytes];
        self.fill(&mut buf);
        hex::encode(buf)
    }
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Entropy for SimRng {
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advance_moves_every_clock_and_sleep_skips_the_awake_one() {
        let clock = SimClock::new(DEFAULT_START);
        clock.advance(5_000_000);
        assert_eq!(clock.now(), DEFAULT_START.add_us(5_000_000));
        assert_eq!((clock.monotonic_us(), clock.continuous_us()), (5_000_000, 5_000_000));
        clock.sleep(60_000_000);
        assert_eq!(clock.now(), DEFAULT_START.add_us(65_000_000));
        assert_eq!(
            clock.monotonic_us(),
            5_000_000,
            "the awake-only clock stops while asleep"
        );
        assert_eq!(
            clock.continuous_us(),
            65_000_000,
            "deadlines keep counting while asleep"
        );
        clock.step_wall(-10_000_000);
        assert_eq!(clock.now(), DEFAULT_START.add_us(55_000_000));
        assert_eq!(clock.continuous_us(), 65_000_000, "a wall step moves no counter");
    }

    #[test]
    fn clones_share_one_time() {
        let clock = SimClock::new(TsUs(0));
        let other = clock.clone();
        other.advance(7);
        assert_eq!(clock.now(), TsUs(7));
        let shared: Arc<dyn Clock> = Arc::new(clock);
        assert_eq!(shared.continuous_us(), 7);
    }

    #[test]
    fn one_seed_makes_one_sequence() {
        let mut a = SimRng::new(42);
        let mut b = SimRng::new(42);
        let draws: Vec<u64> = (0..16).map(|_| a.next_u64()).collect();
        assert_eq!(draws, (0..16).map(|_| b.next_u64()).collect::<Vec<_>>());
        let mut c = SimRng::new(43);
        assert_ne!(draws[0], c.next_u64());
    }

    #[test]
    fn bounded_draws_stay_in_range_and_cover_it() {
        let mut rng = SimRng::new(7);
        let mut seen = [false; 6];
        for _ in 0..1000 {
            let n = rng.below(6);
            assert!(n < 6);
            seen[n as usize] = true;
            let m = rng.between(3, 5);
            assert!((3..=5).contains(&m));
        }
        assert!(seen.iter().all(|s| *s));
        assert_eq!(rng.below(0), 0);
        assert_eq!(rng.between(9, 9), 9);
        assert_eq!(rng.index(0), None);
        assert!(!rng.chance(0));
        assert!(rng.chance(1000));
    }

    #[test]
    fn forks_are_independent_and_reproducible() {
        let mut a = SimRng::new(1);
        let mut b = SimRng::new(1);
        let mut fa = a.fork("workers");
        let mut fb = b.fork("workers");
        assert_eq!(fa.next_u64(), fb.next_u64());
        let mut other = SimRng::new(1).fork("faults");
        assert_ne!(SimRng::new(1).fork("workers").next_u64(), other.next_u64());
    }

    #[test]
    fn entropy_fills_odd_lengths() {
        let mut rng = SimRng::new(3);
        let mut buf = [0u8; 13];
        rng.fill(&mut buf);
        assert!(buf.iter().any(|b| *b != 0));
        assert_eq!(rng.hex(4).len(), 8);
    }
}
