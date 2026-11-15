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
    /// evaluated again from its latest succeeded step, as that step's completion evaluated it (`pipeline::advance`),
    /// at most once per step ([`REEVALUATED_FROM`]). See [`reevaluate`] for when it does nothing.
    Reevaluate { run_id: String },
}

/// Replies of the `run` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// The run field that names the step a watchdog repair last evaluated the run from, so the same completion is never
/// advanced twice (`pipeline::advance` is not idempotent: it mints the next steps).
pub const REEVALUATED_FROM: &str = "watchdog_reevaluated_from";

/// A v1 time (seconds, or RFC 3339 text in either `+00:00` or `Z` form) in microseconds.
fn time_us(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_f64().map(|s| (s * 1_000_000.0) as i64),
        Value::String(text) => kordlet_types::parse_rfc3339(text).map(|t| t.0),
        _ => None,
    }
}

/// [`Cmd::Reevaluate`]. Nothing happens (no events) unless the run is stalled now (`liveness::check_liveness`), the
/// controller is not paused, no step of the run is running or holds a live lease (a running attempt whose worker went
/// quiet still holds its lease and is not stalled work to redo), its latest step (by parsed creation time, then id)
/// succeeded, and that step is not the one a repair already evaluated from. The repair records that step in
/// [`REEVALUATED_FROM`] in the same decision.
fn reevaluate(ctx: &mut Ctx<'_>, run_id: &str) -> Result<Decision, Rejection> {
    let nothing = || Ok(Decision::events(Vec::new()));
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    if ctx
        .view
        .setting("paused")
        .is_some_and(|v| crate::recovery::classify::py::truthy(Some(&v)))
    {
        return nothing();
    }
    if !crate::liveness::check_liveness(ctx.view, ctx.now)
        .iter()
        .any(|v| v.run_id == run_id)
    {
        return nothing();
    }
    let steps = ctx.view.steps_of_run(run_id);
    let busy = steps.iter().any(|s| {
        s.status() == Some(crate::entities::step::StepStatus::Running)
            || ctx
                .view
                .lease(s.id())
                .is_some_and(|l| l.lease_until_us as i64 > ctx.now.0)
    });
    if busy {
        return nothing();
    }
    let key = |s: &crate::entities::step::Step| {
        let row = s.to_v1();
        (time_us(row.get("created_at")).unwrap_or(i64::MIN), s.id().to_string())
    };
    let Some(latest) = steps
        .iter()
        .max_by_key(|s| key(s))
        .filter(|s| s.status() == Some(crate::entities::step::StepStatus::Succeeded))
        .cloned()
    else {
        return nothing();
    };
    if run.to_v1().get(REEVALUATED_FROM).and_then(Value::as_str) == Some(latest.id()) {
        return nothing();
    }
    let mut events = crate::pipeline::advance(ctx, &run, &latest);
    let mut set = Map::new();
    set.insert(REEVALUATED_FROM.to_string(), Value::String(latest.id().to_string()));
    events.push(crate::view::fields_set(
        crate::entities::run::KIND,
        run_id,
        set,
        Vec::new(),
    ));
    Ok(Decision::events(events))
}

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
        Cmd::Reevaluate { run_id } => reevaluate(ctx, &run_id),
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
    use crate::pipeline::testing::{World, one_task};

    fn reevaluate_cmd(world: &mut World) -> Result<Decision, Rejection> {
        world.decide(Command::Run(Cmd::Reevaluate { run_id: "run-1".into() }))
    }

    // The repair moves only a stalled run, and only from a succeeded latest step: a run that holds a running step
    // (whatever its worker's liveness), or whose latest step failed, is left alone; an unknown run is refused.
    #[test]
    fn reevaluation_touches_only_a_stalled_run_with_a_succeeded_latest_step() {
        let mut world = World::new();
        world.flags.set(kordlet_types::Flag::WaitsStops, true);
        assert_eq!(reevaluate_cmd(&mut world).unwrap_err(), Rejection::NotFound);
        let run = Run::from_v1(&json!({"id": "run-1", "status": "implementing", "project": "demo"})).unwrap();
        world.view.put(&run);
        assert!(reevaluate_cmd(&mut world).unwrap().events.is_empty(), "no step at all");
        let failed = Step::from_v1(
            &json!({"id": "job-1", "run_id": "run-1", "status": "failed", "stage": "implement",
            "created_at": "2026-01-01T00:00:00+00:00"}),
        )
        .unwrap();
        world.view.put(&failed);
        assert!(
            reevaluate_cmd(&mut world).unwrap().events.is_empty(),
            "a failed step is recovery's"
        );
        let queued = Step::from_v1(
            &json!({"id": "job-2", "run_id": "run-1", "status": "queued", "stage": "implement",
            "created_at": "2026-01-01T00:01:00Z"}),
        )
        .unwrap();
        world.view.put(&queued);
        assert!(
            reevaluate_cmd(&mut world).unwrap().events.is_empty(),
            "a queued step holds L4"
        );
    }

    // The real repair: an implementation that succeeded but whose completion never advanced the run is advanced once
    // (the next stage is created); the same completion is never advanced again, a running sibling (even one whose
    // worker went quiet) blocks it, and a paused controller repairs nothing.
    #[test]
    fn a_stalled_run_is_advanced_once_from_its_latest_success() {
        let mut world = World::new();
        world.flags.set(kordlet_types::Flag::WaitsStops, true);
        let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
        world.plan(&run_id, one_task());
        let implement = world.step_of(&run_id, "implement");
        // The completion is recorded, but nothing advanced the run: it is stalled.
        world.record(implement.id(), json!({"ok": true, "summary": "done"}));
        assert!(
            crate::liveness::check_liveness(&world.view, world.now)
                .iter()
                .any(|v| v.run_id == run_id)
        );
        let before = world.steps(&run_id).len();
        let reevaluate = |world: &mut World| {
            crate::engine::decide(
                &mut world.ctx(),
                crate::engine::Submission::new(
                    Command::Run(Cmd::Reevaluate { run_id: run_id.clone() }),
                    crate::Actor::new("system"),
                ),
            )
            .unwrap()
        };
        world.view.put_setting("paused", json!(true));
        assert!(reevaluate(&mut world).events.is_empty(), "paused");
        world.view.put_setting("paused", json!(false));
        let repair = reevaluate(&mut world);
        assert!(repair.events.len() > 1, "the run advanced");
        // Only the marker is applied: the run is still stalled from the same completion, and is not advanced twice.
        let marker: Vec<_> = repair
            .events
            .iter()
            .filter(|e| matches!(&e.event, kordlet_types::Event::Fields(f) if f.set.contains_key(REEVALUATED_FROM)))
            .cloned()
            .collect();
        assert_eq!(marker.len(), 1);
        world.apply(&marker);
        assert!(
            reevaluate(&mut world).events.is_empty(),
            "never twice from one completion"
        );
        assert_eq!(world.steps(&run_id).len(), before);
        // Applied in full, the run moved on.
        world.apply(&repair.events);
        assert!(world.steps(&run_id).len() > before);
        // A running step holds the run, whatever its worker's liveness.
        let mut other = World::new();
        other.flags.set(kordlet_types::Flag::WaitsStops, true);
        let run = Run::from_v1(&json!({"id": "run-1", "status": "implementing", "project": "demo"})).unwrap();
        other.view.put(&run);
        for (id, status, at) in [
            ("job-1", "succeeded", "2026-01-01T00:02:00Z"),
            ("job-2", "running", "2026-01-01T00:01:00+00:00"),
        ] {
            other.view.put(
                &Step::from_v1(
                    &json!({"id": id, "run_id": "run-1", "status": status, "stage": "implement",
                    "created_at": at, "worker_id": "gone"}),
                )
                .unwrap(),
            );
        }
        assert!(
            reevaluate_cmd(&mut other).unwrap().events.is_empty(),
            "a running sibling"
        );
    }
}
