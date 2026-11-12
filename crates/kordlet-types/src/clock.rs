//! The clock and entropy traits. Time and randomness arrive as arguments, never from the environment.

use crate::time::TsUs;

/// A source of time.
pub trait Clock: Send + Sync {
    /// Wall-clock time.
    fn now(&self) -> TsUs;
    /// Monotonic microseconds that count awake time only.
    fn monotonic_us(&self) -> u64;
    /// Microseconds that keep counting while the machine sleeps; every lease and grace deadline uses it.
    fn continuous_us(&self) -> u64;
}

/// A source of random bytes.
pub trait Entropy: Send {
    /// Fills the buffer with random bytes.
    fn fill(&mut self, buf: &mut [u8]);
}
