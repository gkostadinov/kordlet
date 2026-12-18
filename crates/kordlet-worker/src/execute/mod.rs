//! Execute modules.

pub mod agent;
pub mod agent_kordlet;
pub mod archive;
pub mod brainstorm;
pub mod capture;
pub mod command_stage;
pub mod deploy;
pub mod evidence_answer;
pub mod external;
pub mod landing;
pub mod merge;
pub mod model_call;
pub mod modes;

use crate::run_loop::{Job, JobCtx, JobResult};

/// Registration point: runs one job by dispatching on its stage kind to the stage module.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    match job.stage.as_str() {
        "plan" | "implement" | "review" | "answer" => agent::run(job, ctx),
        "test" => command_stage::run(job, ctx),
        "evidence_answer" => evidence_answer::run(job, ctx),
        "brainstorm" => brainstorm::run(job, ctx),
        "merge" => merge::run(job, ctx),
        "deploy" => deploy::run(job, ctx),
        "landing" => landing::run(job, ctx),
        "external" => external::run(job, ctx),
        "capture" => capture::run(job, ctx),
        "archive" => archive::run(job, ctx),
        "replay" => crate::replay_session::run_job(job, ctx),
        "model_call" => model_call::run(job, ctx),
        _ => modes::run(job, ctx),
    }
}
