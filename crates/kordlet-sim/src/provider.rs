//! Scripted providers: who serves the model a simulated session runs on.
//!
//! A provider decides, from the seed, how long a session works, what it costs, and how it ends: a result, a
//! failure, or the provider's quota running out. The quota can also run out in the middle of a session
//! ([`crate::fault::Fault::QuotaExhausted`]); the session then ends with a quota failure at the worker's next
//! contact. Costs are metered per contact so a card's spend grows while its step runs, as real usage does.

use kordlet_types::TsUs;

use crate::clock::SimRng;

/// How a provider behaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProfile {
    /// The shortest session, in microseconds of work.
    pub min_work_us: u64,
    /// The longest session, in microseconds of work.
    pub max_work_us: u64,
    /// Chance a session ends in a failure, per mille.
    pub fail_per_mille: u32,
    /// Cost of one second of work, in micro-USD.
    pub micro_usd_per_second: u64,
}

impl Default for ProviderProfile {
    fn default() -> ProviderProfile {
        ProviderProfile {
            min_work_us: 5_000_000,
            max_work_us: 60_000_000,
            fail_per_mille: 100,
            micro_usd_per_second: 2_000,
        }
    }
}

/// How a session ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    /// A result to publish.
    Success,
    /// A failure with a code (`command_failed`, `model_error`, ...).
    Failure { code: String },
    /// The provider's quota ran out.
    Quota,
}

/// A session as the provider will serve it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPlan {
    /// Microseconds of work before it ends.
    pub work_us: u64,
    /// How it ends.
    pub end: SessionEnd,
}

/// One scripted provider.
#[derive(Debug, Clone)]
pub struct ScriptedProvider {
    id: String,
    profile: ProviderProfile,
    rng: SimRng,
    exhausted_until: Option<TsUs>,
    sessions: u64,
}

/// The failure codes a scripted session draws from.
pub const FAILURE_CODES: [&str; 3] = ["command_failed", "model_error", "tests_failed"];

impl ScriptedProvider {
    /// A provider with its own seeded randomness.
    pub fn new(id: &str, profile: ProviderProfile, rng: SimRng) -> ScriptedProvider {
        ScriptedProvider {
            id: id.to_string(),
            profile,
            rng,
            exhausted_until: None,
            sessions: 0,
        }
    }

    /// The provider's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Sessions started so far.
    pub fn sessions(&self) -> u64 {
        self.sessions
    }

    /// The quota runs out until `until`.
    pub fn exhaust(&mut self, until: TsUs) {
        self.exhausted_until = Some(until);
    }

    /// Whether the provider serves at `now`.
    pub fn available(&self, now: TsUs) -> bool {
        self.exhausted_until.is_none_or(|until| now >= until)
    }

    /// Plans a session started at `now`.
    pub fn start_session(&mut self, now: TsUs) -> SessionPlan {
        self.sessions += 1;
        if !self.available(now) {
            return SessionPlan {
                work_us: 0,
                end: SessionEnd::Quota,
            };
        }
        let work_us = self.rng.between(self.profile.min_work_us, self.profile.max_work_us);
        let end = if self.rng.chance(self.profile.fail_per_mille) {
            let i = self.rng.below(FAILURE_CODES.len() as u64) as usize;
            SessionEnd::Failure {
                code: FAILURE_CODES[i].to_string(),
            }
        } else {
            SessionEnd::Success
        };
        SessionPlan { work_us, end }
    }

    /// The cost of `active_us` of work, in micro-USD (rounded down).
    pub fn cost(&self, active_us: u64) -> u64 {
        let micro = u128::from(active_us) * u128::from(self.profile.micro_usd_per_second) / 1_000_000;
        u64::try_from(micro).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(profile: ProviderProfile) -> ScriptedProvider {
        ScriptedProvider::new("provider-1", profile, SimRng::new(9))
    }

    #[test]
    fn sessions_stay_in_the_profile_and_repeat_per_seed() {
        let mut a = provider(ProviderProfile::default());
        let mut b = provider(ProviderProfile::default());
        let mut failures = 0;
        for _ in 0..200 {
            let plan = a.start_session(TsUs(0));
            assert_eq!(plan, b.start_session(TsUs(0)));
            assert!((5_000_000..=60_000_000).contains(&plan.work_us));
            if let SessionEnd::Failure { code } = &plan.end {
                assert!(FAILURE_CODES.contains(&code.as_str()));
                failures += 1;
            }
        }
        assert!(failures > 0 && failures < 100, "about one in ten fails: {failures}");
        assert_eq!(a.sessions(), 200);
        assert_eq!(a.id(), "provider-1");
    }

    #[test]
    fn an_exhausted_quota_ends_sessions_until_it_resets() {
        let mut p = provider(ProviderProfile::default());
        p.exhaust(TsUs(100));
        assert!(!p.available(TsUs(99)));
        assert_eq!(
            p.start_session(TsUs(50)),
            SessionPlan {
                work_us: 0,
                end: SessionEnd::Quota
            }
        );
        assert!(p.available(TsUs(100)));
        assert_ne!(p.start_session(TsUs(100)).end, SessionEnd::Quota);
    }

    #[test]
    fn cost_is_metered_per_second_of_work() {
        let p = provider(ProviderProfile {
            micro_usd_per_second: 2_000,
            ..ProviderProfile::default()
        });
        assert_eq!(p.cost(1_000_000), 2_000);
        assert_eq!(p.cost(1_500_000), 3_000);
        assert_eq!(p.cost(0), 0);
        let never_fails = ProviderProfile {
            fail_per_mille: 0,
            ..ProviderProfile::default()
        };
        let mut p = provider(never_fails);
        assert!((0..50).all(|_| p.start_session(TsUs(0)).end == SessionEnd::Success));
    }
}
