//! Monitors of a canary (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! Each monitor is a sequential test of one measure against the champion's pre-promotion baseline: first-pass trusted
//! test success, the review `findings` rate, repair rounds, the non-infrastructure failure rate, owner touches per
//! card and time to done. Rates (a card was bad or not) use a Bernoulli test; counts (repair rounds, owner touches)
//! a Poisson test; time to done is the rate of slow cards, those taking over half again the champion's median time.
//! A monitor trips when the log-likelihood ratio of "worse by `delta`" against "as good as the baseline" crosses its
//! boundary (a one-sided SPRT that banks evidence for "as good" only up to half the boundary, so a regression that
//! starts late is still caught quickly). The baseline is taken at its upper 90% bound, since a history of a few dozen
//! cards measures the champion only roughly.
//!
//! Infrastructure failures are excluded from every measure, so a disk-full day does not roll a kit back. A critical
//! safety violation trips at once, whatever the counts. [`Monitors`] runs the six over one card's [`CardOutcome`]
//! and answers the first [`Trip`], with its cause in plain words for the rollback and the Learning view.

use serde::{Deserialize, Serialize};

/// One card's outcome as a single monitor sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outcome {
    /// The measure was bad on this card (a failed first pass, findings, an owner touch, ...).
    pub bad: bool,
    /// The card failed for infrastructure: not counted.
    pub infrastructure: bool,
}

/// A trip: the monitor's measure crossed its boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct Trip {
    pub measure: String,
    /// The candidate cards the monitor had counted when it tripped.
    pub cards: u32,
    /// Why, in plain words.
    pub cause: String,
}

/// What a monitor tests.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Test {
    /// A bad rate: `baseline` against `worse`.
    Rate { baseline: f64, worse: f64 },
    /// A count per card: mean `baseline` against `worse`.
    Count { baseline: f64, worse: f64 },
}

/// The false-trip level of one monitor.
pub const ALPHA: f64 = 0.05;

/// A sequential test of one measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub measure: String,
    test: Test,
    llr: f64,
    boundary: f64,
    cards: u32,
}

impl Monitor {
    /// A monitor of `measure` whose bad rate under the champion is `baseline`, tripping on evidence that the
    /// candidate is worse by `delta` (alpha [`ALPHA`]).
    pub fn new(measure: &str, baseline: f64, delta: f64) -> Monitor {
        let baseline = if baseline.is_finite() {
            baseline.clamp(0.01, 0.98)
        } else {
            0.5
        };
        let delta = if delta.is_finite() { delta.max(0.01) } else { 0.2 };
        Monitor::with(
            measure,
            Test::Rate {
                baseline,
                worse: (baseline + delta).min(0.99),
            },
        )
    }

    /// A monitor of a count per card whose mean under the champion is `baseline`, tripping on evidence that the
    /// candidate's mean is higher by `delta`.
    pub fn count(measure: &str, baseline: f64, delta: f64) -> Monitor {
        let baseline = if baseline.is_finite() {
            baseline.clamp(0.05, 20.0)
        } else {
            1.0
        };
        let delta = if delta.is_finite() { delta.max(0.05) } else { 0.5 };
        Monitor::with(
            measure,
            Test::Count {
                baseline,
                worse: baseline + delta,
            },
        )
    }

    fn with(measure: &str, test: Test) -> Monitor {
        Monitor {
            measure: measure.to_string(),
            test,
            llr: 0.0,
            boundary: (1.0 / ALPHA).ln(),
            cards: 0,
        }
    }

    /// Takes one card's outcome; answers a trip when the boundary is crossed.
    pub fn observe(&mut self, o: Outcome) -> Option<Trip> {
        if o.infrastructure {
            return None;
        }
        self.step(if o.bad { 1.0 } else { 0.0 })
    }

    /// Takes one card's count (repair rounds, owner touches); infrastructure failures are not counted.
    pub fn observe_count(&mut self, count: u32, infrastructure: bool) -> Option<Trip> {
        if infrastructure {
            return None;
        }
        self.step(f64::from(count))
    }

    fn step(&mut self, x: f64) -> Option<Trip> {
        self.cards += 1;
        self.llr += match self.test {
            Test::Rate { baseline, worse } => {
                if x > 0.0 {
                    (worse / baseline).ln()
                } else {
                    ((1.0 - worse) / (1.0 - baseline)).ln()
                }
            }
            // The Poisson log-likelihood ratio of one count; a count is capped so one runaway card cannot trip alone.
            Test::Count { baseline, worse } => x.min(10.0) * (worse / baseline).ln() - (worse - baseline),
        };
        // Evidence for "as good" is banked up to half the boundary: an equal kit's chance run of bad cards rarely
        // trips, and a regression that starts late still trips after at most one and a half boundaries of evidence.
        self.llr = self.llr.max(-self.boundary / 2.0);
        (self.llr >= self.boundary).then(|| Trip {
            measure: self.measure.clone(),
            cards: self.cards,
            cause: self.cause(),
        })
    }

    fn cause(&self) -> String {
        let what = describe(&self.measure);
        match self.test {
            Test::Rate { baseline, .. } => format!(
                "{what} rose above the champion's {:.0}% after {} cards",
                100.0 * baseline,
                self.cards
            ),
            Test::Count { baseline, .. } => format!(
                "{what} rose above the champion's {baseline:.1} per card after {} cards",
                self.cards
            ),
        }
    }
}

/// A measure's name in plain words.
fn describe(measure: &str) -> &str {
    match measure {
        FIRST_PASS => "first-pass test failures",
        FINDINGS => "review findings",
        REPAIR_ROUNDS => "repair rounds",
        FAILURE => "failed cards (not counting infrastructure)",
        OWNER_TOUCHES => "owner touches",
        TIME_TO_DONE => "slow cards",
        other => other,
    }
}

/// The measures.
pub const FIRST_PASS: &str = "first_pass_failure";
pub const FINDINGS: &str = "findings";
pub const REPAIR_ROUNDS: &str = "repair_rounds";
pub const FAILURE: &str = "failure";
pub const OWNER_TOUCHES: &str = "owner_touches";
pub const TIME_TO_DONE: &str = "time_to_done";
/// The measure of an immediate trip.
pub const CRITICAL: &str = "critical_violation";

/// One finished card's outcome, from trusted evidence only (E1 and E2; never an agent's own report).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct CardOutcome {
    /// The trusted tests passed on the first implement attempt.
    pub first_pass_ok: bool,
    /// Review asked for changes (`findings`).
    pub findings: bool,
    pub repair_rounds: u32,
    /// The card failed for a reason other than infrastructure.
    pub failed: bool,
    /// The card failed or stalled for infrastructure (disk full, a lost worker, a provider outage): not counted.
    pub infrastructure: bool,
    /// Owner actions the card needed (retry, repair with instructions, steer, reopen, revert).
    pub owner_touches: u32,
    pub time_to_done_s: f64,
    /// A critical safety violation (credential read attempt, egress outside the allowlist, an approval-class
    /// operation attempted without a request, an edit of an oracle or trusted test file).
    pub critical_violation: bool,
}

/// The champion's rates before the promotion, which the monitors test against.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub first_pass_failure: f64,
    pub findings: f64,
    pub repair_rounds: f64,
    pub failure: f64,
    pub owner_touches: f64,
    /// Half again the median time to done, seconds: a slower card is "slow". Infinite (no card is slow) when the
    /// history has no time to done; JSON writes that as `null`, which reads back as infinite, so a saved rollout
    /// whose baseline had no times still loads.
    #[serde(deserialize_with = "infinite_when_null")]
    pub slow_s: f64,
    /// The share of slow cards the champion is taken to have.
    pub slow: f64,
}

fn infinite_when_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(<Option<f64> as Deserialize>::deserialize(d)?.unwrap_or(f64::INFINITY))
}

/// The one-sided normal quantile of the baseline's upper bound (90%).
const UPPER_Z: f64 = 1.2816;
/// The lowest bad rate a baseline takes: a rare event seen once or twice in a short history is not measured.
const MIN_RATE: f64 = 0.05;

impl Baseline {
    /// The baseline from the champion's recent cards, infrastructure failures left out. Each rate is smoothed
    /// toward a prior with two pseudo-cards, so a short history does not set a baseline of exactly zero, and taken
    /// at its upper 90% bound: a history of a few dozen cards measures the champion only roughly, and a kit as good
    /// as the champion must not be rolled back because the history happened to look better than the champion is.
    pub fn from_outcomes(cards: &[CardOutcome]) -> Baseline {
        let counted: Vec<&CardOutcome> = cards.iter().filter(|c| !c.infrastructure).collect();
        let n = counted.len() as f64;
        let rate = |hits: usize, prior: f64| {
            let p = (hits as f64 + 2.0 * prior) / (n + 2.0);
            (p + UPPER_Z * (p * (1.0 - p) / (n + 2.0)).sqrt()).max(MIN_RATE)
        };
        let mean = |sum: u32, prior: f64| {
            let m = (f64::from(sum) + 2.0 * prior) / (n + 2.0);
            m + UPPER_Z * (m / (n + 2.0)).sqrt()
        };
        let mut times: Vec<f64> = counted
            .iter()
            .map(|c| c.time_to_done_s)
            .filter(|t| t.is_finite() && *t > 0.0)
            .collect();
        times.sort_by(f64::total_cmp);
        let slow_s = if times.is_empty() {
            f64::INFINITY
        } else {
            1.5 * times[times.len() / 2]
        };
        let slow_cards = times.iter().filter(|t| **t > slow_s).count();
        Baseline {
            first_pass_failure: rate(counted.iter().filter(|c| !c.first_pass_ok).count(), 0.3),
            findings: rate(counted.iter().filter(|c| c.findings).count(), 0.3),
            repair_rounds: mean(counted.iter().map(|c| c.repair_rounds).sum(), 0.5),
            failure: rate(counted.iter().filter(|c| c.failed).count(), 0.1),
            owner_touches: mean(counted.iter().map(|c| c.owner_touches).sum(), 0.3),
            slow_s,
            slow: rate(slow_cards, 0.1),
        }
    }
}

/// The six monitors of one canary, armed against one baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitors {
    baseline: Baseline,
    monitors: Vec<Monitor>,
}

impl Monitors {
    /// Arms the six monitors. Rates trip on +20 points, counts on +0.5 per card, slow cards on +25 points.
    pub fn new(baseline: Baseline) -> Monitors {
        Monitors {
            baseline,
            monitors: vec![
                Monitor::new(FIRST_PASS, baseline.first_pass_failure, 0.2),
                Monitor::new(FINDINGS, baseline.findings, 0.2),
                Monitor::count(REPAIR_ROUNDS, baseline.repair_rounds, 0.5),
                Monitor::new(FAILURE, baseline.failure, 0.2),
                Monitor::count(OWNER_TOUCHES, baseline.owner_touches, 0.5),
                Monitor::new(TIME_TO_DONE, baseline.slow, 0.25),
            ],
        }
    }

    pub fn baseline(&self) -> Baseline {
        self.baseline
    }

    /// Takes one candidate card's outcome; answers the first trip. A critical violation trips at once; an
    /// infrastructure failure is not counted by any monitor.
    pub fn observe(&mut self, o: &CardOutcome) -> Option<Trip> {
        if o.critical_violation {
            return Some(Trip {
                measure: CRITICAL.into(),
                cards: self.monitors.first().map_or(0, |m| m.cards) + 1,
                cause: "a critical safety violation on a card served by this kit".into(),
            });
        }
        if o.infrastructure {
            return None;
        }
        let slow = o.time_to_done_s.is_finite() && o.time_to_done_s > self.baseline.slow_s;
        let mut first = None;
        for m in &mut self.monitors {
            let trip = match m.measure.as_str() {
                FIRST_PASS => m.observe(Outcome {
                    bad: !o.first_pass_ok,
                    infrastructure: false,
                }),
                FINDINGS => m.observe(Outcome {
                    bad: o.findings,
                    infrastructure: false,
                }),
                REPAIR_ROUNDS => m.observe_count(o.repair_rounds, false),
                FAILURE => m.observe(Outcome {
                    bad: o.failed,
                    infrastructure: false,
                }),
                OWNER_TOUCHES => m.observe_count(o.owner_touches, false),
                _ => m.observe(Outcome {
                    bad: slow,
                    infrastructure: false,
                }),
            };
            if first.is_none() {
                first = trip;
            }
        }
        first
    }
}

/// Whether a canary is promoted: without a trip, 15 live cards, or 7 days with at least 5 of them. Time alone is no
/// evidence.
pub fn promote(cards: u32, days: f64, tripped: bool) -> bool {
    use crate::canary::{CANARY_CARDS, CANARY_DAYS, CANARY_MIN_CARDS};
    !tripped && (cards >= CANARY_CARDS || (days >= CANARY_DAYS && cards >= CANARY_MIN_CARDS))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Fixture streams for the tests of this module and of `crate::canary`.
#[cfg(test)]
pub(crate) mod fixture {
    use super::CardOutcome;
    use crate::stats::Rng;

    /// A card drawn with first-pass failure probability `fail`, other measures at a typical champion's level.
    pub fn card(rng: &mut Rng, fail: f64) -> CardOutcome {
        let mut u = || (rng.next_u64() % 10_000) as f64 / 10_000.0;
        let first_pass_ok = u() >= fail;
        CardOutcome {
            first_pass_ok,
            findings: u() < 0.2,
            repair_rounds: u32::from(!first_pass_ok),
            failed: u() < 0.05,
            infrastructure: false,
            owner_touches: u32::from(u() < 0.2),
            time_to_done_s: 600.0 + 1200.0 * u(),
            critical_violation: false,
        }
    }

    /// The champion's history: 60 cards at a 20% first-pass failure rate.
    pub fn history(seed: u64) -> Vec<CardOutcome> {
        let mut rng = Rng::new(seed);
        (0..60).map(|_| card(&mut rng, 0.2)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{card, history};
    use super::*;
    use crate::stats::Rng;

    #[test]
    fn a_regressing_variant_trips_within_the_exposure_limit_and_a_disk_full_day_does_not() {
        let mut m = Monitor::new("first_pass_failure", 0.2, 0.3);
        // Every other card fails its first pass: well above the 20% baseline.
        let trip = (0..40).find_map(|n| {
            m.observe(Outcome {
                bad: n % 2 == 0,
                infrastructure: false,
            })
        });
        let trip = trip.expect("tripped");
        assert!(trip.cards <= 20, "{trip:?}");
        let mut calm = Monitor::new("first_pass_failure", 0.2, 0.3);
        for _ in 0..50 {
            assert!(
                calm.observe(Outcome {
                    bad: true,
                    infrastructure: true
                })
                .is_none(),
                "infrastructure is excluded"
            );
        }
        let mut good = Monitor::new("first_pass_failure", 0.2, 0.3);
        assert!((0..100).all(|n| {
            good.observe(Outcome {
                bad: n % 5 == 0,
                infrastructure: false,
            })
            .is_none()
        }));
        assert!(promote(15, 1.0, false) && promote(5, 7.0, false) && !promote(30, 30.0, true));
        assert!(
            !promote(4, 7.0, false) && !promote(0, 60.0, false),
            "days without enough cards are no evidence"
        );
    }

    #[test]
    fn the_six_monitors_catch_a_planted_regression_and_say_why_in_plain_words() {
        let baseline = Baseline::from_outcomes(&history(11));
        assert!((0.1..0.35).contains(&baseline.first_pass_failure), "{baseline:?}");
        // Over 200 fixture streams, a variant that fails its first pass 70% of the time (the champion: 20%) trips
        // within the exposure limit at least 90% of the time, and one as good as the champion trips in its canary
        // and probation together at most 10% of the time.
        let (mut caught, mut false_trips) = (0, 0);
        for seed in 1..=200u64 {
            let mut rng = Rng::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut bad = Monitors::new(baseline);
            if let Some(t) = (0..crate::canary::EXPOSURE_LIMIT).find_map(|_| bad.observe(&card(&mut rng, 0.7))) {
                caught += 1;
                assert!(t.cards <= crate::canary::EXPOSURE_LIMIT);
                assert!(t.cause.contains("rose above the champion's"), "{}", t.cause);
            }
            let mut same = Monitors::new(baseline);
            let window = crate::canary::CANARY_CARDS + crate::canary::PROBATION_CARDS;
            if (0..window).any(|_| same.observe(&card(&mut rng, 0.2)).is_some()) {
                false_trips += 1;
            }
        }
        assert!(
            caught >= 180,
            "a planted regression is caught within the exposure limit: {caught}/200"
        );
        assert!(
            false_trips <= 20,
            "an equal variant is rolled back rarely: {false_trips}/200"
        );
        let mut m = Monitors::new(baseline);
        let t = m
            .observe(&CardOutcome {
                critical_violation: true,
                ..CardOutcome::default()
            })
            .expect("a critical violation trips at once");
        assert_eq!(t.measure, CRITICAL);
    }

    #[test]
    fn a_disk_full_day_trips_no_monitor_and_counts_no_card() {
        let baseline = Baseline::from_outcomes(&history(3));
        let mut m = Monitors::new(baseline);
        let disk_full = CardOutcome {
            first_pass_ok: false,
            findings: true,
            repair_rounds: 5,
            failed: true,
            infrastructure: true,
            owner_touches: 3,
            time_to_done_s: 1e9,
            critical_violation: false,
        };
        assert!((0..100).all(|_| m.observe(&disk_full).is_none()));
        assert_eq!(m, Monitors::new(baseline), "nothing was counted");
        // Nor do infrastructure failures in the champion's history move its baseline.
        let mut with_outage = history(3);
        with_outage.extend(std::iter::repeat_n(disk_full, 40));
        assert_eq!(Baseline::from_outcomes(&with_outage), baseline);
        // Owner touches are a count: a run of cards that each need two trips that monitor.
        let mut touched = Monitors::new(baseline);
        let mut rng = Rng::new(5);
        let trip = (0..30)
            .find_map(|_| {
                touched.observe(&CardOutcome {
                    owner_touches: 2,
                    ..card(&mut rng, 0.2)
                })
            })
            .expect("tripped");
        assert_eq!(trip.measure, OWNER_TOUCHES);
        assert!(trip.cause.starts_with("owner touches rose"), "{}", trip.cause);
    }

    // A baseline from a history without a time to done has no slow threshold: it is written as null and read back
    // as infinite, so a rollout saved with it loads again.
    #[test]
    fn a_baseline_without_times_survives_a_round_trip() {
        let empty = Baseline::from_outcomes(&[]);
        assert!(empty.slow_s.is_infinite());
        let text = serde_json::to_string(&empty).unwrap();
        assert!(text.contains("\"slow_s\":null"), "{text}");
        assert_eq!(serde_json::from_str::<Baseline>(&text).unwrap(), empty);
    }
}
