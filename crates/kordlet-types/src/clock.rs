//! The clock and entropy traits. Time and randomness arrive as arguments, never from the environment.
//!
//! The implementations live elsewhere: the system clock in `kordlet-proc`, the manual clock and seeded entropy in
//! the test kit.

use std::sync::Arc;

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

impl<C: Clock + ?Sized> Clock for &C {
    fn now(&self) -> TsUs {
        (**self).now()
    }
    fn monotonic_us(&self) -> u64 {
        (**self).monotonic_us()
    }
    fn continuous_us(&self) -> u64 {
        (**self).continuous_us()
    }
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now(&self) -> TsUs {
        (**self).now()
    }
    fn monotonic_us(&self) -> u64 {
        (**self).monotonic_us()
    }
    fn continuous_us(&self) -> u64 {
        (**self).continuous_us()
    }
}

impl<E: Entropy + ?Sized> Entropy for &mut E {
    fn fill(&mut self, buf: &mut [u8]) {
        (**self).fill(buf)
    }
}

impl<E: Entropy + ?Sized> Entropy for Box<E> {
    fn fill(&mut self, buf: &mut [u8]) {
        (**self).fill(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl Clock for Fixed {
        fn now(&self) -> TsUs {
            TsUs(7)
        }
        fn monotonic_us(&self) -> u64 {
            8
        }
        fn continuous_us(&self) -> u64 {
            9
        }
    }

    struct Ones;
    impl Entropy for Ones {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(1);
        }
    }

    #[test]
    fn forwarding_impls() {
        fn awake<C: Clock>(clock: C) -> u64 {
            clock.monotonic_us()
        }
        fn fill<E: Entropy>(mut entropy: E, buf: &mut [u8]) {
            entropy.fill(buf)
        }
        let shared: Arc<dyn Clock> = Arc::new(Fixed);
        assert_eq!(shared.now(), TsUs(7));
        assert_eq!(awake(&Fixed), 8);
        assert_eq!(awake(shared.clone()), 8);
        assert_eq!(shared.continuous_us(), 9);
        let mut boxed: Box<dyn Entropy> = Box::new(Ones);
        let mut buf = [0u8; 3];
        fill(&mut boxed, &mut buf);
        assert_eq!(buf, [1, 1, 1]);
    }
}
