//! Statistics of the gate (P7-05). This file is a frozen safety surface (`frozen.d/`).
//!
//! [`paired_bootstrap`] resamples whole clusters (cards) with replacement, 10,000 times by default from a fixed
//! seed, and answers the one-sided lower bound of the mean paired difference. The generator is a small xorshift so
//! the answer is the same on every machine and release.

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
    let groups: Vec<&Vec<f64>> = clusters.values().collect();
    let mean = pairs.iter().map(|(_, d)| d).sum::<f64>() / pairs.len() as f64;
    let mut rng = Rng::new(seed);
    let mut means = Vec::with_capacity(resamples);
    for _ in 0..resamples.max(1) {
        let (mut sum, mut n) = (0.0, 0usize);
        for _ in 0..groups.len() {
            let g = groups[rng.below(groups.len())];
            sum += g.iter().sum::<f64>();
            n += g.len();
        }
        means.push(sum / n.max(1) as f64);
    }
    means.sort_by(f64::total_cmp);
    let idx = (((1.0 - confidence) * means.len() as f64).floor() as usize).min(means.len() - 1);
    Some((mean, means[idx]))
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
}
