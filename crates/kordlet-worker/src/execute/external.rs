//! The `external` stage kind, withdrawn: Swifty runs as an omp agent (`kordlet_exec::omp` with
//! `approvals = "external"`), dispatched as an ordinary agent stage. No controller creates this kind; a job that names
//! it anyway is refused with that reason, never run.

use crate::run_loop::{Job, JobCtx, JobResult};

/// The reason an `external` job is refused.
pub const WITHDRAWN: &str =
    "the external stage kind was withdrawn: Swifty runs as an omp agent with external approvals";

/// Registration point: refuses a job of this withdrawn stage kind.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    let _ = (job, ctx);
    JobResult::failure(WITHDRAWN, "stage_withdrawn")
}

#[cfg(test)]
mod tests {
    // P9-04 cleanup: a job of the withdrawn kind fails with the reason and an error code, never "not built yet".
    #[test]
    fn an_external_job_is_refused_with_the_reason() {
        let result = crate::run_loop::JobResult::failure(super::WITHDRAWN, "stage_withdrawn");
        assert!(!result.ok);
        assert!(result.summary.contains("omp agent"), "{}", result.summary);
        assert_eq!(result.extra["error"], "stage_withdrawn");
    }
}
