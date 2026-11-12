//! The run pipeline: submit, queue a step, advance, finish. Not built yet: P1-03 fills the bodies.

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{BlockCause, Run, RunStatus};
use crate::entities::step::Step;

/// v1 `submit` (`controller.py:216-306`).
pub fn submit(
    ctx: &mut Ctx<'_>,
    body: &Map<String, Value>,
    terminal_permissions: Option<&Map<String, Value>>,
    lane_context: Option<&Value>,
) -> Result<Decision, Rejection> {
    let _ = (ctx, body, terminal_permissions, lane_context);
    todo!("P1-03: pipeline::submit")
}

/// The keyword arguments of v1's `_job`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepOptions {
    pub title: Option<String>,
    pub harness: Option<String>,
    pub depends_on: Vec<String>,
    pub cycle: Option<i64>,
    pub job_id: Option<String>,
    pub requirements: Map<String, Value>,
    pub evidence_only: bool,
    pub workspace_source: Option<Value>,
}

/// v1 `_job` (`controller.py:181-214`): the new queued step and its events (`job.queued`, and the run's frozen
/// `source_context` when this is its first source).
pub fn queue_step(
    ctx: &mut Ctx<'_>,
    run: &Run,
    stage: &str,
    prompt: &str,
    opts: StepOptions,
) -> Result<(Step, Vec<NewEvent>), Rejection> {
    let _ = (ctx, run, stage, prompt, opts);
    todo!("P1-03: pipeline::queue_step")
}

/// v1 `_advance` (`controller.py:1477-1540`).
pub fn advance(ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
    let _ = (ctx, run, step);
    todo!("P1-03: pipeline::advance")
}

/// v1 `_finish_run` (`controller.py:888-893`). Every one of v1's 13 `blocked` sites passes its `BlockCause`.
pub fn finish_run(
    ctx: &mut Ctx<'_>,
    run: &Run,
    status: RunStatus,
    summary: &str,
    cause: Option<BlockCause>,
) -> Vec<NewEvent> {
    let _ = (ctx, run, status, summary, cause);
    todo!("P1-03: pipeline::finish_run")
}
