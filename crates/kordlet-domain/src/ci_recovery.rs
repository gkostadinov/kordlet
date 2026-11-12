//! CI recovery. Not built yet: P1-08 fills the bodies.

use kordlet_types::NewEvent;

use crate::engine::Ctx;
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `ci_recovery.tick` (`swarmhub/ci_recovery.py:498-655`), run by `_recover`.
pub fn tick(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let _ = ctx;
    todo!("P1-08: ci_recovery::tick")
}

/// v1 `ci_recovery.hold`: park a CI-repair run at its checkpoint while its work is blocked or the controller paused.
pub fn hold(ctx: &mut Ctx<'_>, run: &Run, reason: &str, resume: Option<&Step>) -> Vec<NewEvent> {
    let _ = (ctx, run, reason, resume);
    todo!("P1-08: ci_recovery::hold")
}
