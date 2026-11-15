//! Command family `run`: submitting requests and follow-up messages. Also the fold of the reserved `step` and `run`
//! event families, which stay empty in parity mode (run and step changes are v1 events plus field changes).

use kordlet_types::events::run::RunEvent;
use kordlet_types::events::step::StepEvent;
use kordlet_types::{EntityDoc, Envelope, Flags, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::view::View;

/// What the caller's role may do, as the v1 route computes it from the credential (`server.py:715-719`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionContext {
    /// May start a new task (`runs:create`).
    pub task: bool,
    /// May merge (`cards:merge`).
    pub merge: bool,
    /// May deploy (`runs:deploy`).
    pub deploy: bool,
    /// Is the owner.
    pub owner: bool,
    /// `operator` or `brain:<id>`.
    pub actor: String,
}

impl ActionContext {
    /// The owner's context: everything allowed.
    pub fn owner() -> ActionContext {
        ActionContext {
            task: true,
            merge: true,
            deploy: true,
            owner: true,
            actor: "operator".to_string(),
        }
    }
}

/// Commands of the `run` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/runs` (`controller.submit`, 216-306). `terminal_permissions` is v1's `_terminal_permissions`,
    /// injected from the role and never taken from the client; `lane_context` is set by the board.
    Submit {
        body: Map<String, Value>,
        terminal_permissions: Option<Map<String, Value>>,
        lane_context: Option<Value>,
    },
    /// `POST /api/v1/runs/<id>/messages` (`controller.message`, 2754-2920).
    Message {
        run_id: String,
        body: Map<String, Value>,
        context: ActionContext,
    },
    /// The refresh of a run's linked actions that `GET /api/v1/runs/<id>` makes before it answers
    /// (`followups.refresh_actions`, `swarmhub/controller.py:349-352`): each action follows its child run, and a
    /// child that published the source records the publication on the parent.
    Refresh { run_id: String },
    /// A deploy asked for by someone other than the owner (an MCP participant's `effect_request`): always a pending
    /// approval bound to the run's verified head, never a deploy until the owner decides
    /// (`environments::request_approval`). `actor` is the requester, as the approval records it.
    RequestDeploy {
        run_id: String,
        environment: String,
        actor: String,
    },
    /// The watchdog's repair of a run that holds none of L1 to L4 (`crate::liveness`, BUILD_PLAN P4-01): the run is
    /// evaluated again from its latest completed step, as the completion of that step evaluated it
    /// (`pipeline::advance`). A run that is not stalled now, or whose latest step did not complete, is left as it is
    /// (no events): a failed step is recovery's, and the violation stays recorded for the owner.
    Reevaluate { run_id: String },
}

/// Replies of the `run` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Submit {
            body,
            terminal_permissions,
            lane_context,
        } => crate::pipeline::submit(ctx, &body, terminal_permissions.as_ref(), lane_context.as_ref()),
        Cmd::Message { run_id, body, context } => crate::answers::message(ctx, &run_id, &body, &context),
        Cmd::Refresh { run_id } => Ok(Decision::events(crate::answers::refresh_actions(ctx.view, &run_id))),
        Cmd::Reevaluate { run_id } => {
            let run = ctx.view.run(&run_id).ok_or(Rejection::NotFound)?;
            let stalled = crate::liveness::check_liveness(ctx.view, ctx.now)
                .iter()
                .any(|v| v.run_id == run_id);
            if !stalled {
                return Ok(Decision::events(Vec::new()));
            }
            let status = |s: &crate::entities::step::Step| {
                s.to_v1()
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            // The latest step by creation time (then id), whatever order the index lists them in.
            let created = |s: &crate::entities::step::Step| {
                let row = s.to_v1();
                (
                    row.get("created_at")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    row.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                )
            };
            let steps = ctx.view.steps_of_run(&run_id);
            let latest = steps.iter().max_by_key(|s| created(s));
            let Some(latest) = latest.filter(|s| status(s) == "completed") else {
                return Ok(Decision::events(Vec::new()));
            };
            let latest = latest.clone();
            Ok(Decision::events(crate::pipeline::advance(ctx, &run, &latest)))
        }
        Cmd::RequestDeploy {
            run_id,
            environment,
            actor,
        } => {
            let run = ctx.view.run(&run_id).ok_or(Rejection::NotFound)?;
            let (events, answer) = crate::environments::request_approval(ctx, &run, &environment, &actor)?;
            let mut decision = Decision::events(events);
            decision.reply = crate::reply::Reply::V1(answer);
            Ok(decision)
        }
    }
}

/// Registration point: folds one event of the `StepEvent` family into an entity document.
pub(crate) fn apply_step(doc: &mut EntityDoc, event: &StepEvent) {
    let _ = doc;
    match *event {}
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react_step(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: folds one event of the `RunEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &RunEvent) {
    let _ = doc;
    match *event {}
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Command;
    use crate::entities::run::Run;
    use crate::entities::step::Step;
    use crate::pipeline::testing::World;

    fn reevaluate(world: &mut World) -> Result<Decision, Rejection> {
        world.decide(Command::Run(Cmd::Reevaluate { run_id: "run-1".into() }))
    }

    // The watchdog's repair moves only a stalled run, and only from a completed latest step: a run that holds a queued
    // step, or whose latest step failed, is left alone; an unknown run is refused.
    #[test]
    fn reevaluation_touches_only_a_stalled_run_with_a_completed_latest_step() {
        let mut world = World::new();
        world.flags.set(kordlet_types::Flag::WaitsStops, true);
        assert_eq!(reevaluate(&mut world).unwrap_err(), Rejection::NotFound);
        let run = Run::from_v1(&json!({"id": "run-1", "status": "implementing", "project": "demo"})).unwrap();
        world.view.put(&run);
        // Stalled, no step at all: nothing to evaluate from.
        assert!(reevaluate(&mut world).unwrap().events.is_empty());
        // Its latest step failed: recovery's, not the watchdog's.
        let failed = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "status": "failed", "stage": "implement",
            "created_at": "2026-01-01T00:00:00+00:00"}),
        )
        .unwrap();
        world.view.put(&failed);
        assert!(reevaluate(&mut world).unwrap().events.is_empty());
        // A queued step holds L4: the run is not stalled.
        let queued = Step::from_v1(
            &json!({"id": "job-2", "run_id": "run-1", "status": "queued", "stage": "implement",
            "created_at": "2026-01-01T00:01:00+00:00"}),
        )
        .unwrap();
        world.view.put(&queued);
        assert!(reevaluate(&mut world).unwrap().events.is_empty());
    }
}
