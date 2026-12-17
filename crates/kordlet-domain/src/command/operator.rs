//! Command family `operator`: owner actions on runs and controller settings (routes at `server.py:340-351, 690-745`).

use kordlet_types::IndexSpec;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection};

/// Commands of the `operator` family. Every one but `Steer` is owner only, as in v1. `Steer` is also open to a brain
/// credential with the `runs:message` scope (`server.py:249-251`, `owned("jobs", ..., "runs:message")`): the facade
/// checks that scope, and the decider needs no actor check.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/runs/<id>/cancel`.
    Cancel { run_id: String },
    /// `POST /api/v1/runs/<id>/restart-step` (RESTART-STEP-01): restart a running agent step on the current execution
    /// settings, keeping its work.
    RestartStep { run_id: String, body: Map<String, Value> },
    /// `POST /api/v1/runs/<id>/move-step` (CHAT-PROPOSALS-01): run a queued agent step on another machine, or restart a
    /// running one there keeping its work.
    MoveStep { run_id: String, body: Map<String, Value> },
    /// `POST /api/v1/runs/<id>/proposals/<proposal_id>/apply` (CHAT-PROPOSALS-01): apply a task change an answer
    /// proposed. `actor` is the facade's owner actor; the decider refuses any other.
    ApplyProposal {
        run_id: String,
        proposal_id: String,
        actor: String,
    },
    /// `POST /api/v1/runs/<id>/proposals/<proposal_id>/cancel` (CHAT-PROPOSALS-01): dismiss a pending proposal.
    CancelProposal {
        run_id: String,
        proposal_id: String,
        actor: String,
    },
    /// `POST /api/v1/runs/<id>/retry`.
    Retry { run_id: String, body: Map<String, Value> },
    /// `POST /api/v1/runs/<id>/repair`.
    Repair { run_id: String, body: Map<String, Value> },
    /// `POST /api/v1/control` (pause and resume).
    Control { body: Map<String, Value> },
    /// `POST /api/v1/runs/<id>/update-destination`.
    UpdateDestination { run_id: String, body: Map<String, Value> },
    /// `POST /api/v1/runs/<id>/reconcile-publication`. `observation` is the controller's own GitHub read, set only
    /// by the facade after its trusted call and never taken from a client body.
    ReconcilePublication {
        run_id: String,
        body: Map<String, Value>,
        observation: Option<Map<String, Value>>,
    },
    /// `POST /api/v1/runs/<id>/approvals/<approval_id>`.
    DecideApproval {
        run_id: String,
        approval_id: String,
        body: Map<String, Value>,
        actor: String,
    },
    /// `POST /api/v1/execution/defaults`.
    SetExecutionDefaults { body: Map<String, Value> },
    /// `POST /api/v1/nodes/<id>/permissions`.
    SetNodeProfile { node_id: String, body: Map<String, Value> },
    /// `POST /api/v1/jobs/<id>/steer`: a steering message to a running step.
    Steer { job_id: String, body: Map<String, Value> },
}

/// Replies of the `operator` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Cancel { run_id } => {
            // v1 reads the run before anything else and answers 404 for an unknown one (`controller.py:2544-2546`).
            let run = ctx.view.run(&run_id).ok_or(Rejection::NotFound)?;
            crate::operator::cancel(ctx, &run)
        }
        Cmd::RestartStep { run_id, body } => crate::operator::restart_step(ctx, &run_id, &body),
        Cmd::MoveStep { run_id, body } => crate::proposals::move_step(ctx, &run_id, &body),
        Cmd::ApplyProposal {
            run_id,
            proposal_id,
            actor,
        } => crate::proposals::apply(ctx, &run_id, &proposal_id, &actor),
        Cmd::CancelProposal {
            run_id,
            proposal_id,
            actor,
        } => crate::proposals::cancel(ctx, &run_id, &proposal_id, &actor),
        Cmd::Retry { run_id, body } => crate::operator::retry(ctx, &run_id, &body),
        Cmd::Repair { run_id, body } => crate::operator::repair(ctx, &run_id, &body),
        Cmd::Control { body } => crate::operator::control(ctx, &body),
        Cmd::UpdateDestination { run_id, body } => crate::destination::start_update(ctx, &run_id, &body),
        Cmd::ReconcilePublication {
            run_id,
            body,
            observation,
        } => crate::publication::reconcile::reconcile_observed(ctx, &run_id, &body, observation.as_ref()),
        Cmd::DecideApproval {
            run_id,
            approval_id,
            body,
            actor,
        } => crate::environments::decide(ctx, &run_id, &approval_id, &body, &actor),
        Cmd::SetExecutionDefaults { body } => crate::exec_settings::set_defaults(ctx, &body),
        Cmd::SetNodeProfile { node_id, body } => crate::exec_settings::set_node_profile(ctx, &node_id, &body),
        Cmd::Steer { job_id, body } => crate::lease::steer(ctx, &job_id, &body),
    }
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}
