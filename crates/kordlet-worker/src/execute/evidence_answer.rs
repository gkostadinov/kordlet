//! Evidence answer. Not built yet.

use crate::run_loop::{Job, JobCtx, JobResult};

/// Registration point: runs a job of this stage kind.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let _ = (job, ctx);
    JobResult::not_built("evidence_answer")
}
