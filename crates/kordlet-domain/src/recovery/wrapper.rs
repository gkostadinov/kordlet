//! The controller side of recovery. Not built yet: P1-04 fills the bodies.

use kordlet_types::NewEvent;

use crate::engine::Ctx;
use crate::entities::run::Run;
use crate::entities::step::Step;

/// v1 `_recover_failure` (`controller.py:1782-2007`): `None` when recovery does not handle this failure.
pub fn recover_failure(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
    let _ = (ctx, run, step);
    todo!("P1-04: recovery::wrapper::recover_failure")
}

/// v1 `_refresh_recovery_queue` (`controller.py:1707-1780`).
pub fn refresh_queue(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let _ = ctx;
    todo!("P1-04: recovery::wrapper::refresh_queue")
}
