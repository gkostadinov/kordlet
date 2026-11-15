//! The worker's known-answer canary (`ARCHITECTURE.md` 7.4, P7-04). A frozen safety surface (F6).
//!
//! Before a worker's evaluation results count, it must pass a fixed computation (a 200,000-step SHA-256 chain) and a
//! fixed fixture build (a sieve of the primes below 200,000, checked by count and sum) whose answers are known. A
//! silent CPU fault in the owner's lab is why: a machine that computes wrong answers must not score candidates. A pass
//! is fresh for [`FRESH_US`]; a worker without a fresh pass is refused for evaluation.

use sha2::{Digest, Sha256};

/// The chain's known answer.
pub const CHAIN_ANSWER: &str = "04f4479d91e00078ff4957fab26f9518b90254457943874f7483949dc5c53382";
/// The fixture's known answer: the count and the sum of the primes below 200,000.
pub const FIXTURE_ANSWER: (usize, u64) = (17_984, 1_709_600_813);
/// How long a pass stays fresh.
pub const FRESH_US: i64 = 24 * 3600 * 1_000_000;

/// The fixed computation.
pub fn chain(steps: u32) -> String {
    let mut h: Vec<u8> = b"kordlet-worker-canary".to_vec();
    for _ in 0..steps {
        h = Sha256::digest(&h).to_vec();
    }
    hex::encode(h)
}

/// The fixed fixture build.
pub fn fixture(limit: usize) -> (usize, u64) {
    let mut sieve = vec![true; limit];
    for flag in sieve.iter_mut().take(2.min(limit)) {
        *flag = false;
    }
    let mut i = 2;
    while i * i < limit {
        if sieve[i] {
            let mut j = i * i;
            while j < limit {
                sieve[j] = false;
                j += i;
            }
        }
        i += 1;
    }
    let primes: Vec<usize> = (0..limit).filter(|&n| sieve[n]).collect();
    (primes.len(), primes.iter().map(|&p| p as u64).sum())
}

/// One canary run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryResult {
    pub passed: bool,
    pub at_us: i64,
    /// Which check failed, if any.
    pub failed: Option<&'static str>,
}

/// Runs the canary at `now_us`.
pub fn run(now_us: i64) -> CanaryResult {
    run_with(now_us, &|| chain(200_000), &|| fixture(200_000))
}

/// [`run`] with the two computations given (a faulty machine in tests).
pub fn run_with(now_us: i64, chain_fn: &dyn Fn() -> String, fixture_fn: &dyn Fn() -> (usize, u64)) -> CanaryResult {
    let failed = if chain_fn() != CHAIN_ANSWER {
        Some("computation")
    } else if fixture_fn() != FIXTURE_ANSWER {
        Some("fixture")
    } else {
        None
    };
    CanaryResult {
        passed: failed.is_none(),
        at_us: now_us,
        failed,
    }
}

/// Why a worker is refused for evaluation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CanaryRefusal {
    #[error("the worker has never passed the canary")]
    Never,
    #[error("the worker's last canary failed")]
    Failed,
    #[error("the worker's canary pass is stale")]
    Stale,
}

/// Whether a worker with this last canary result may run evaluations at `now_us`.
pub fn admits(last: Option<&CanaryResult>, now_us: i64) -> Result<(), CanaryRefusal> {
    let last = last.ok_or(CanaryRefusal::Never)?;
    if !last.passed {
        return Err(CanaryRefusal::Failed);
    }
    if now_us - last.at_us > FRESH_US || last.at_us > now_us {
        return Err(CanaryRefusal::Stale);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_machine_passes_and_a_faulty_one_is_refused() {
        let ok = run(1_000);
        assert!(ok.passed, "{ok:?}");
        assert_eq!(admits(Some(&ok), 2_000), Ok(()));
        assert_eq!(admits(Some(&ok), 1_000 + FRESH_US + 1), Err(CanaryRefusal::Stale));
        assert_eq!(admits(None, 0), Err(CanaryRefusal::Never));
        // A machine whose arithmetic is off by one in the fixture.
        let faulty = run_with(1_000, &|| chain(200_000), &|| {
            let (n, s) = fixture(200_000);
            (n, s + 1)
        });
        assert_eq!(faulty.failed, Some("fixture"));
        assert_eq!(admits(Some(&faulty), 2_000), Err(CanaryRefusal::Failed));
        let bad_hash = run_with(1_000, &|| "0".repeat(64), &|| fixture(200_000));
        assert_eq!(bad_hash.failed, Some("computation"));
    }

    #[test]
    fn a_worker_with_a_failing_canary_is_refused_by_the_verifier_lane() {
        use crate::verifier_lane::{Lane, OracleBundle, OracleCheck, VerifyError, measure, verify};
        let tmp = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64;
        let faulty = run_with(now, &|| chain(200_000), &|| (0, 0));
        let lane = |canary: Option<CanaryResult>| Lane {
            git: kordlet_targets::worktree::checkout::Git::new(&tmp.path().join("git-state")),
            runner: std::sync::Arc::new(kordlet_proc::run::SystemRunner),
            work_root: tmp.path().join("lane"),
            canary,
        };
        let oracle = OracleBundle {
            files: vec![],
            checks: vec![OracleCheck {
                name: "c".into(),
                argv: vec!["true".into()],
            }],
        };
        let gone = tmp.path().join("gone");
        let refused = |l: &Lane| verify(l, &gone, &tmp.path().join("repo"), "", &oracle, "x");
        assert_eq!(
            refused(&lane(Some(faulty))),
            Err(VerifyError::Canary(CanaryRefusal::Failed))
        );
        assert_eq!(refused(&lane(None)), Err(VerifyError::Canary(CanaryRefusal::Never)));
        let stale = CanaryResult {
            passed: true,
            at_us: now - FRESH_US - 1_000_000,
            failed: None,
        };
        assert_eq!(
            refused(&lane(Some(stale))),
            Err(VerifyError::Canary(CanaryRefusal::Stale))
        );
        assert_eq!(
            measure(
                &lane(Some(faulty_now(now))),
                tmp.path(),
                "abc1234",
                "abc1235",
                &[],
                &oracle.checks,
                "m"
            ),
            Err(VerifyError::Canary(CanaryRefusal::Failed))
        );
        assert!(!tmp.path().join("lane").exists(), "nothing ran");
    }

    fn faulty_now(now: i64) -> CanaryResult {
        CanaryResult {
            passed: false,
            at_us: now,
            failed: Some("fixture"),
        }
    }
}
