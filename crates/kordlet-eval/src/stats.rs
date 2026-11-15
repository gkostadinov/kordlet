//! Statistics of the gate (P7-05). This file is a frozen safety surface (`frozen.d/`).
//!
//! [`paired_bootstrap`] resamples whole clusters (cards) with replacement, 10,000 times by default from a fixed
//! seed, and answers the one-sided lower bound of the mean paired difference. The generator is a small xorshift so
//! the answer is the same on every machine and release.
//!
//! The confidence rule of the acceptance rule (G2a) is that one-sided 90% lower bound above zero with a point
//! estimate of at least +3 points. [`power`] is the probability that rule detects a real improvement of a given size
//! with `n` paired cases, by the normal approximation of the bootstrap: with `se = sd / sqrt(n)` it is
//! `Phi((effect - max(z * se, margin)) / se)`, and [`cases_needed`] inverts it,
//! `n = ceil(((z_confidence + z_target) * sd / effect)^2)`. `sd` is the spread of one case's paired difference,
//! [`paired_sd`] for pass/fail cases averaged over replicates.

/// A deterministic generator (xorshift64*).
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

/// The mean paired difference and its one-sided lower bound at `confidence` (0.9 for 90%), resampling the clusters.
/// `pairs` are (cluster, difference) for each scored case pair.
pub fn paired_bootstrap(pairs: &[(String, f64)], resamples: usize, confidence: f64, seed: u64) -> Option<(f64, f64)> {
    if pairs.is_empty() {
        return None;
    }
    let mut clusters: std::collections::BTreeMap<&str, Vec<f64>> = std::collections::BTreeMap::new();
    for (c, d) in pairs {
        clusters.entry(c.as_str()).or_default().push(*d);
    }
    // Each cluster's sum and size, summed once: a resample only adds them up.
    let groups: Vec<(f64, usize)> = clusters.values().map(|g| (g.iter().sum::<f64>(), g.len())).collect();
    let mean = pairs.iter().map(|(_, d)| d).sum::<f64>() / pairs.len() as f64;
    let mut rng = Rng::new(seed);
    let mut means = Vec::with_capacity(resamples);
    for _ in 0..resamples.max(1) {
        let (mut sum, mut n) = (0.0, 0usize);
        for _ in 0..groups.len() {
            let (s, len) = groups[rng.below(groups.len())];
            sum += s;
            n += len;
        }
        means.push(sum / n.max(1) as f64);
    }
    means.sort_by(f64::total_cmp);
    let idx = (((1.0 - confidence) * means.len() as f64).floor() as usize).min(means.len() - 1);
    Some((mean, means[idx]))
}

/// The complementary error function (Numerical Recipes' Chebyshev fit, relative error below 1.2e-7).
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06
                        + t * (0.278_868_07
                            + t * (-1.135_203_98 + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    let r = t * poly.exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

/// The standard normal distribution function.
pub fn normal_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}

/// The standard normal quantile of `p` (0 < p < 1), by bisection on [`normal_cdf`].
pub fn normal_quantile(p: f64) -> f64 {
    let (mut lo, mut hi) = (-12.0_f64, 12.0_f64);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if normal_cdf(mid) < p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// The standard deviation of one case's paired difference when the champion passes with probability `base`, the
/// candidate with `base + effect`, each case's success is the mean of `replicates` independent pass/fail runs.
pub fn paired_sd(base: f64, effect: f64, replicates: u32) -> f64 {
    let (p, q) = (base.clamp(0.0, 1.0), (base + effect).clamp(0.0, 1.0));
    ((p * (1.0 - p) + q * (1.0 - q)) / f64::from(replicates.max(1))).sqrt()
}

/// The probability that the confidence rule (lower bound at `confidence` above zero, point estimate at least
/// `margin`) detects a true mean improvement of `effect` with `n` paired cases of spread `sd`.
pub fn power(n: u64, sd: f64, effect: f64, confidence: f64, margin: f64) -> f64 {
    if n == 0 || sd <= 0.0 {
        return if n > 0 && effect > margin.max(0.0) { 1.0 } else { 0.0 };
    }
    let se = sd / (n as f64).sqrt();
    let threshold = (normal_quantile(confidence) * se).max(margin);
    normal_cdf((effect - threshold) / se)
}

/// The fewest paired cases at which [`power`] reaches `target` (the formula, where the margin does not bind).
pub fn cases_needed(sd: f64, effect: f64, confidence: f64, target: f64) -> u64 {
    if effect <= 0.0 {
        return u64::MAX;
    }
    let z = normal_quantile(confidence) + normal_quantile(target);
    ((z * sd / effect).powi(2)).ceil().max(1.0) as u64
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
    fn the_bound_is_below_the_mean_reproducible_and_clustered() {
        let pairs: Vec<(String, f64)> = (0..40)
            .map(|n| (format!("card-{}", n / 2), if n % 4 == 0 { 0.0 } else { 0.3 }))
            .collect();
        let a = paired_bootstrap(&pairs, 2000, 0.9, 7).unwrap();
        let b = paired_bootstrap(&pairs, 2000, 0.9, 7).unwrap();
        assert_eq!(a, b, "same seed, same answer");
        assert!(a.1 <= a.0 && a.1 > 0.0, "{a:?}");
        assert!(paired_bootstrap(&[], 10, 0.9, 1).is_none());
    }

    #[test]
    fn the_normal_helpers_and_the_power_formula_agree() {
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-7);
        assert!((normal_cdf(1.959_964) - 0.975).abs() < 1e-6);
        assert!((normal_quantile(0.9) - 1.281_551_6).abs() < 1e-5);
        assert!((normal_quantile(0.8) - 0.841_621_2).abs() < 1e-5);
        // No effect: the rule promotes at most 1 - confidence of the time, the configured level.
        let sd = paired_sd(0.5, 0.0, 2);
        assert!(power(40, sd, 0.0, 0.9, 0.0) <= 0.100_001);
        assert!(
            power(4000, sd, 0.0, 0.9, 0.03) < 0.01,
            "where the margin binds it lowers the rate"
        );
        // A real effect: the power rises with n and reaches the target exactly where the formula says.
        let sd = paired_sd(0.425, 0.15, 2);
        let n = cases_needed(sd, 0.15, 0.9, 0.8);
        assert!(power(n, sd, 0.15, 0.9, 0.03) >= 0.8, "{n}");
        assert!(power(n - 1, sd, 0.15, 0.9, 0.03) < 0.8, "{n}");
        let curve: Vec<f64> = (1..=200).map(|k| power(k, sd, 0.15, 0.9, 0.03)).collect();
        assert!(curve.windows(2).all(|w| w[1] >= w[0] - 1e-12), "monotone in n");
        assert!(curve[199] > 0.99);
        // Replicates narrow the spread, so fewer cases are needed.
        assert!(cases_needed(paired_sd(0.425, 0.15, 4), 0.15, 0.9, 0.8) < n);
    }
}
