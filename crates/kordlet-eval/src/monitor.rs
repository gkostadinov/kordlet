//! Monitors of a canary (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! Each monitor is a sequential test of one measure against the champion's baseline rate: first-pass trusted test
//! success, the review `findings` rate, repair rounds, the non-infrastructure failure rate, owner touches per card and
//! time to done. Infrastructure failures are excluded, so a disk-full day does not roll a kit back. A monitor trips
//! when the log-likelihood ratio of "worse by `delta`" against "as good as the baseline" crosses its boundary (an SPRT).

/// One card's outcome as the monitors see it.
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
    pub cards: u32,
}

/// A sequential test of one measure.
#[derive(Debug, Clone)]
pub struct Monitor {
    pub measure: String,
    baseline: f64,
    worse: f64,
    llr: f64,
    boundary: f64,
    cards: u32,
}

impl Monitor {
    /// A monitor of `measure` whose bad rate under the champion is `baseline`, tripping on evidence that the
    /// candidate is worse by `delta` (alpha about 0.05).
    pub fn new(measure: &str, baseline: f64, delta: f64) -> Monitor {
        let baseline = baseline.clamp(0.01, 0.98);
        Monitor {
            measure: measure.to_string(),
            baseline,
            worse: (baseline + delta).min(0.99),
            llr: 0.0,
            boundary: (1.0f64 / 0.05).ln(),
            cards: 0,
        }
    }

    /// Takes one card's outcome; answers a trip when the boundary is crossed.
    pub fn observe(&mut self, o: Outcome) -> Option<Trip> {
        if o.infrastructure {
            return None;
        }
        self.cards += 1;
        self.llr += if o.bad {
            (self.worse / self.baseline).ln()
        } else {
            ((1.0 - self.worse) / (1.0 - self.baseline)).ln()
        };
        // The test is one-sided: evidence for "as good" is not banked against a later run of bad cards.
        self.llr = self.llr.max(0.0);
        (self.llr >= self.boundary).then(|| Trip {
            measure: self.measure.clone(),
            cards: self.cards,
        })
    }
}

/// Whether a canary is promoted: 15 live cards or 7 days without a trip.
pub fn promote(cards: u32, days: f64, tripped: bool) -> bool {
    !tripped && (cards >= 15 || days >= 7.0)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(promote(15, 1.0, false) && promote(3, 7.0, false) && !promote(30, 30.0, true));
    }
}
