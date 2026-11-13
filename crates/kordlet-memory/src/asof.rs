//! The as-of rule (`ARCHITECTURE.md` 6.2, P6-01): a fact is visible at `(system, world)` when Kordlet believed it at
//! `system` (`system_from <= system < system_to`) and it held at `world` (`world_from <= world < world_to`); an open
//! end is forever. A superseded fact is visible exactly in its window on both axes.

/// A point on both axes, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsOf {
    pub system: i64,
    pub world: i64,
}

impl AsOf {
    /// Now on both axes.
    pub fn now(now_us: i64) -> AsOf {
        AsOf {
            system: now_us,
            world: now_us,
        }
    }
}

/// The half-open window `[from, to)`, `to` open when `None`.
pub fn within(at: i64, from: i64, to: Option<i64>) -> bool {
    from <= at && to.is_none_or(|t| at < t)
}

/// Whether a fact with these windows is visible at `as_of`.
pub fn visible(as_of: AsOf, system: (i64, Option<i64>), world: (i64, Option<i64>)) -> bool {
    within(as_of.system, system.0, system.1) && within(as_of.world, world.0, world.1)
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
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// A fact is visible exactly in its window on both axes.
        #[test]
        fn visibility_is_the_product_of_the_two_windows(
            sf in 0i64..100, sl in 1i64..100, wf in 0i64..100, wl in 1i64..100,
            s in -10i64..250, w in -10i64..250, open_s: bool, open_w: bool,
        ) {
            let st = (!open_s).then_some(sf + sl);
            let wt = (!open_w).then_some(wf + wl);
            let v = visible(AsOf { system: s, world: w }, (sf, st), (wf, wt));
            let in_s = s >= sf && (open_s || s < sf + sl);
            let in_w = w >= wf && (open_w || w < wf + wl);
            prop_assert_eq!(v, in_s && in_w);
        }
    }
}
