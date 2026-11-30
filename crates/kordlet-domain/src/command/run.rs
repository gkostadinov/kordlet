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
/// quiet still holds its lease and is not stalled work to redo) and its latest step (by parsed creation time, then id)
/// succeeded. The repair advances the run from that step once and records the step in [`REEVALUATED_FROM`] in the
/// same decision. With `WaitsStops`, a run the repair leaves stalled, or that is stalled again from the step a repair
/// already evaluated from, is parked behind an owner stop ([`stalled_stop`]): it is never left stalled silently.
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
        // The same completion is never advanced twice; a run still stalled from it waits for the owner.
        return Ok(Decision::events(stalled_stop(ctx, run_id, &latest, Vec::new())));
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
    Ok(Decision::events(stalled_stop(ctx, run_id, &latest, events)))
}

/// `events`, and with `WaitsStops`, when run `run_id` is still stalled on top of them, the owner stop that parks it
/// (`wait::park_with_stop`: Retry the step, or Cancel the run), so a run nothing can move on shows under Needs you
/// instead of staying in its lane with no next step.
fn stalled_stop(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    latest: &crate::entities::step::Step,
    mut events: Vec<kordlet_types::NewEvent>,
) -> Vec<kordlet_types::NewEvent> {
    if !ctx.flags.on(kordlet_types::Flag::WaitsStops) {
        return events;
    }
    let stalled = crate::engine::on_top(ctx, &events, |ctx| {
        crate::liveness::check_liveness(ctx.view, ctx.now)
            .iter()
            .any(|v| v.run_id == run_id)
    });
    if !stalled {
        return events;
    }
    let stage = latest
        .to_v1()
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .to_string();
    // A merge or deploy is never published again from a stop: there the owner cancels, or moves the card back.
    let publishing = matches!(stage.as_str(), "merge" | "deploy");
    let summary = if publishing {
        format!(
            "This run is stuck: its {stage} step finished, but no next step started, and checking it again did not \
             start one. Cancel the run, or move the card back to Plan; Retry does not publish again."
        )
    } else {
        format!(
            "This run is stuck: its {stage} step finished, but no next step started, and checking it again did not \
             start one. Retry runs the {stage} step again; or cancel the run."
        )
    };
    let mut stop = crate::engine::on_top(ctx, &events, |ctx| crate::wait::park_with_stop(ctx, run_id, &summary));
    // Retry reruns the step the run stalled after, not an older failed step the stall has nothing to do with (a
    // stop's wait names the step its Retry reruns). After a merge or deploy it names none, so Retry never publishes.
    for event in &mut stop {
        if let kordlet_types::Event::Wait(kordlet_types::events::wait::WaitEvent::Opened(opened)) = &mut event.event {
            opened.step_id = (!publishing).then(|| latest.id().to_string());
        }
    }
    events.extend(stop);
    events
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
        // Never advanced twice from one completion: still stalled from it, the run is parked for the owner instead.
        let again = reevaluate(&mut world);
        assert!(!again.events.is_empty());
        assert!(
            again
                .events
                .iter()
                .all(|e| !matches!(&e.event, kordlet_types::Event::Fields(f) if f.set.contains_key(REEVALUATED_FROM))),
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

    // The shape of the silent stall seen live before a replan superseded the replaced plan: an old implementation
    // failed in the cycle the new plan's implementation succeeded in, so advancing from the success creates nothing. The repair cannot move the run, so
    // it parks it behind an owner stop (Retry or Cancel) that shows under Needs you and holds the liveness invariant
    // (L3); without `WaitsStops` nothing is parked.
    #[test]
    fn a_stalled_run_the_repair_cannot_move_waits_for_the_owner() {
        let build = |stops: bool| {
            let mut world = World::new();
            world.flags.set(kordlet_types::Flag::WaitsStops, stops);
            let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
            world.plan(&run_id, one_task());
            let implement = world.step_of(&run_id, "implement");
            world.view.put(
                &Step::from_v1(
                    &json!({"id": "job-replaced", "run_id": run_id, "status": "failed", "stage": "implement",
                    "cycle": 0, "attempt": 3, "created_at": "2000-01-01T00:00:00Z"}),
                )
                .unwrap(),
            );
            world.record(implement.id(), json!({"ok": true, "summary": "done"}));
            (world, run_id, implement.id().to_string())
        };
        let decide = |world: &mut World, run_id: &str| {
            crate::engine::decide(
                &mut world.ctx(),
                crate::engine::Submission::new(
                    Command::Run(Cmd::Reevaluate {
                        run_id: run_id.to_string(),
                    }),
                    crate::Actor::new("system"),
                ),
            )
            .unwrap()
        };
        let (mut world, run_id, implement_id) = build(true);
        let before = world.steps(&run_id).len();
        let repair = decide(&mut world, &run_id);
        let opened = |events: &[kordlet_types::NewEvent]| {
            events
                .iter()
                .filter(|e| {
                    matches!(
                        &e.event,
                        kordlet_types::Event::Wait(kordlet_types::events::wait::WaitEvent::Opened(_))
                    )
                })
                .count()
        };
        assert_eq!(opened(&repair.events), 1, "{:?}", repair.events);
        let retries = repair.events.iter().find_map(|e| match &e.event {
            kordlet_types::Event::Wait(kordlet_types::events::wait::WaitEvent::Opened(o)) => o.step_id.clone(),
            _ => None,
        });
        assert_eq!(
            retries.as_deref(),
            Some(implement_id.as_str()),
            "Retry reruns the step the run stalled after"
        );
        world.apply(&repair.events);
        assert_eq!(world.steps(&run_id).len(), before, "nothing new was started");
        assert_eq!(world.view.run(&run_id).unwrap().to_v1()["status"], json!("parked"));
        assert!(
            !crate::liveness::check_liveness(&world.view, world.now)
                .iter()
                .any(|v| v.run_id == run_id),
            "the owner stop holds the run"
        );
        let (mut parity, run_id, _) = build(false);
        assert_eq!(opened(&decide(&mut parity, &run_id).events), 0);
    }
}
