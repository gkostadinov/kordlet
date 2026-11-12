//! The run loop and the job types it hands to the stage modules.

/// A job leased from the controller.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub stage: String,
    pub spec: serde_json::Value,
}

/// What a stage module may use while it runs a job.
pub struct JobCtx {
    pub runtime: tokio::runtime::Handle,
}

/// The outcome of a job.
#[derive(Debug, Clone, PartialEq)]
pub struct JobResult {
    pub ok: bool,
    pub summary: String,
}

impl JobResult {
    /// The result of a stage that is not built yet.
    pub fn not_built(stage: &str) -> JobResult {
        JobResult {
            ok: false,
            summary: format!("the {stage} stage is not built yet"),
        }
    }
}

/// Runs jobs one at a time.
pub trait JobRunner {
    fn execute(&mut self, job: Job, ctx: JobCtx) -> JobResult;
}
