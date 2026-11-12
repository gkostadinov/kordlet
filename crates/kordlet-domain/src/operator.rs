//! Operator actions: retry, repair, cancel, pause. Not built yet: P1-03 fills the bodies.

use kordlet_types::{NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::view::View;

/// v1 `_retry` (`controller.py:2450-2504`).
pub fn retry_step(ctx: &mut Ctx<'_>, run: &Run, step: &Step, reason: &str) -> Vec<NewEvent> {
    let _ = (ctx, run, step, reason);
    todo!("P1-03: operator::retry_step")
}

/// v1 `retry` (`controller.py:2350-2448`).
pub fn retry(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, body);
    todo!("P1-03: operator::retry")
}

/// v1 `repair` (`controller.py:2204-2348`).
pub fn repair(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, run_id, body);
    todo!("P1-03: operator::repair")
}

/// v1 `cancel` (`controller.py:2542-2553`); the run was read first.
pub fn cancel(ctx: &mut Ctx<'_>, run: &Run) -> Result<Decision, Rejection> {
    let _ = (ctx, run);
    todo!("P1-03: operator::cancel")
}

/// v1 `control` (`controller.py:2534-2540`).
pub fn control(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = (ctx, body);
    todo!("P1-03: operator::control")
}

/// v1 `retry_advice` (`controller.py:2125-2190`), which the v1 run and job shapes carry as `retry`.
pub fn retry_advice(view: &dyn View, config: &Config, run: &Run, step: Option<&Step>, now: TsUs) -> Value {
    let _ = (view, config, run, step, now);
    todo!("P1-03: operator::retry_advice")
}
