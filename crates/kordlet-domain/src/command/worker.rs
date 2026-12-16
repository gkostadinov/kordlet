//! Command family `worker`: the v1 worker protocol (`swarmhub/server.py:378-401`).
//!
//! The facade checks the worker credential and that the path id is the caller's own; the commands carry the v1
//! request body verbatim so the deciders validate it with v1's exact rules and error texts.

use std::fmt;

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection, on_top};
use crate::reply::Reply as AnyReply;
use crate::view::View;

/// Commands of the `worker` family.
///
/// `Debug` is written by hand: the bodies of heartbeat, complete, event and transcript carry the worker's
/// `lease_token`, so every body is shown through `reply::redact_map`.
#[derive(Clone, PartialEq)]
pub enum Cmd {
    /// `POST /api/v1/workers/register`.
    Register {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/heartbeat`.
    Heartbeat {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/claim`; `ticket` is set when the claim comes back after the external router answered.
    Claim {
        worker_id: String,
        interactive: bool,
        ticket: Option<String>,
    },
    /// The external router's answer to an `Outbound::RouteChoice`.
    RouteAnswered { ticket: String, answer: Value },
    /// `POST /api/v1/workers/<id>/complete`.
    Complete {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/events`.
    Event {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/artifacts`: the metadata; the bytes went to the content store first.
    UploadArtifactMeta {
        worker_id: String,
        body: Map<String, Value>,
    },
    /// `POST /api/v1/workers/<id>/transcript` (`swarmhub/live.py:108-137`, `live.record`): a transcript batch under
    /// the worker's lease; settles steering and answers the steering still pending.
    Transcript {
        worker_id: String,
        body: Map<String, Value>,
    },
}

impl fmt::Debug for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::reply::{redact_lease_tokens, redact_map};
        let with_body = |f: &mut fmt::Formatter<'_>, name: &str, worker_id: &str, body: &Map<String, Value>| {
            f.debug_struct(name)
                .field("worker_id", &worker_id)
                .field("body", &redact_map(body))
                .finish()
        };
        match self {
            Cmd::Register { worker_id, body } => with_body(f, "Register", worker_id, body),
            Cmd::Heartbeat { worker_id, body } => with_body(f, "Heartbeat", worker_id, body),
            Cmd::Claim {
                worker_id,
                interactive,
                ticket,
            } => f
                .debug_struct("Claim")
                .field("worker_id", worker_id)
                .field("interactive", interactive)
                .field("ticket", ticket)
                .finish(),
            Cmd::RouteAnswered { ticket, answer } => f
                .debug_struct("RouteAnswered")
                .field("ticket", ticket)
                .field("answer", &redact_lease_tokens(answer))
                .finish(),
            Cmd::Complete { worker_id, body } => with_body(f, "Complete", worker_id, body),
            Cmd::Event { worker_id, body } => with_body(f, "Event", worker_id, body),
            Cmd::UploadArtifactMeta { worker_id, body } => with_body(f, "UploadArtifactMeta", worker_id, body),
            Cmd::Transcript { worker_id, body } => with_body(f, "Transcript", worker_id, body),
        }
    }
}

/// Replies of the `worker` family. v1's answers are `Reply::V1`, `Reply::Claim` and `Reply::ClaimPending`.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
///
/// Register and heartbeat also record the worker's project enrollment and history paths, as the v1 route does after
/// the controller call (`server.py:383-385, 396-398`); each later part reads the state the earlier part left. v1 runs
/// the three parts in separate transactions, so a refused enrollment or history report still keeps the registration
/// or renewal (and a refused history report keeps the enrollment): the decision then carries the committed parts
/// and answers `Reply::RejectedAfterCommit`. A refusal of the first part refuses the whole command.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Register { worker_id, body } => {
            let first = crate::worker_reg::register(ctx, &worker_id, &body)?;
            Ok(record_status(ctx, first, &worker_id, &body))
        }
        Cmd::Heartbeat { worker_id, body } => {
            // WORKTREE-CLEANUP-01: a malformed question refuses the heartbeat before anything is decided.
            let asked = runs_asked(&body)?;
            let mut first = crate::lease::heartbeat(ctx, &worker_id, &body)?;
            if let (Some(asked), AnyReply::V1(Value::Object(reply))) = (asked, &mut first.reply) {
                reply.insert("runs".into(), run_states(ctx.view, &worker_id, &asked));
            }
            Ok(record_status(ctx, first, &worker_id, &body))
        }
        Cmd::Claim {
            worker_id,
            interactive,
            ticket,
        } => crate::claim::claim(ctx, &worker_id, interactive, ticket.as_deref()),
        Cmd::RouteAnswered { ticket, answer } => crate::claim::route_answered(ctx, &ticket, &answer),
        Cmd::Complete { worker_id, body } => crate::complete::complete(ctx, &worker_id, &body),
        Cmd::Event { worker_id, body } => crate::lease::worker_event(ctx, &worker_id, &body),
        Cmd::UploadArtifactMeta { worker_id, body } => crate::complete::upload_artifact(ctx, &worker_id, &body),
        Cmd::Transcript { worker_id, body } => crate::lease::transcript(ctx, &worker_id, &body),
    }
}

/// The most runs one heartbeat may ask about (`runs_asked`).
pub const MAX_RUNS_ASKED: usize = 200;

/// A run whose worktrees may still be needed: it runs, waits, or can be retried or resumed.
pub const RUN_ACTIVE: &str = "active";
/// A run that can no longer continue: its worktrees, their build output and its branches in the worker's mirror may go.
pub const RUN_ENDED: &str = "ended";
/// A run the controller does not know for this worker: none by that id, or one of a project the worker neither
/// serves nor ran a step of.
pub const RUN_UNKNOWN: &str = "unknown";

/// WORKTREE-CLEANUP-01: the runs a heartbeat asks about (`runs_asked`: at most [`MAX_RUNS_ASKED`] identifiers), or
/// `None` when it asks nothing. Any other shape is refused.
fn runs_asked(body: &Map<String, Value>) -> Result<Option<Vec<String>>, Rejection> {
    let Some(asked) = body.get("runs_asked") else {
        return Ok(None);
    };
    let bad = || Rejection::BadRequest("Invalid runs_asked".to_string());
    let list = asked.as_array().filter(|l| l.len() <= MAX_RUNS_ASKED).ok_or_else(bad)?;
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let id = crate::lease::identifier(Some(item), "run id").map_err(|_| bad())?;
        if !out.iter().any(|known: &String| known == id) {
            out.push(id.to_string());
        }
    }
    Ok(Some(out))
}

/// WORKTREE-CLEANUP-01: what the worker's cleanup may do with what it keeps of each asked run, as
/// `{"<run id>": "active" | "ended" | "unknown"}` ([`run_state`]).
pub fn run_states(view: &dyn View, worker_id: &str, asked: &[String]) -> Value {
    let projects: Vec<String> = view
        .worker(worker_id)
        .and_then(|w| w.projects.get().cloned())
        .unwrap_or_default();
    Value::Object(
        asked
            .iter()
            .map(|id| (id.clone(), Value::from(run_state(view, worker_id, &projects, id))))
            .collect(),
    )
}

/// Whether a run can still continue, for the worker that asks ([`RUN_ACTIVE`], [`RUN_ENDED`], [`RUN_UNKNOWN`]).
///
/// A run with a step queued or running is active, whatever else is true. Otherwise it has ended when its card is in
/// Trash, done or now has a newer run (the run was superseded), when the run was deleted with its task, or when it
/// completed or was cancelled. A failed, blocked or parked run is active: it can be retried or resumed. A run the
/// worker has no business with (its project is not one the worker serves, and no step of it ran there) is unknown,
/// as is one the controller does not hold.
pub fn run_state(view: &dyn View, worker_id: &str, projects: &[String], run_id: &str) -> &'static str {
    use crate::entities::run::RunStatus;
    use crate::entities::step::StepStatus;
    let Some(run) = view.run(run_id) else {
        return RUN_UNKNOWN;
    };
    let steps = view.steps_of_run(run_id);
    let ran_here = steps.iter().any(|s| s.worker_id.as_deref() == Some(worker_id));
    if !ran_here && !projects.iter().any(|p| p == run.project()) {
        return RUN_UNKNOWN;
    }
    if steps
        .iter()
        .any(|s| matches!(s.status(), Some(StepStatus::Queued | StepStatus::Running)))
    {
        return RUN_ACTIVE;
    }
    if run.task_deleted.get() == Some(&true) {
        return RUN_ENDED;
    }
    let card_id = run.card_id.as_deref().filter(|c| !c.is_empty());
    if let Some(card) = card_id.and_then(|c| view.card(c)) {
        let trashed = card.deleted_at.as_deref().is_some_and(|at| !at.is_empty());
        let superseded = card.run_id.as_deref().is_some_and(|r| !r.is_empty() && r != run_id);
        if trashed || superseded || card.lane.as_deref() == Some("done") {
            return RUN_ENDED;
        }
    }
    match run.status() {
        Some(RunStatus::Completed | RunStatus::Cancelled) => RUN_ENDED,
        _ => RUN_ACTIVE,
    }
}

/// The enrollment and history parts of register and heartbeat, after `first` (see [`handle`]).
fn record_status(ctx: &mut Ctx<'_>, first: Decision, worker_id: &str, body: &Map<String, Value>) -> Decision {
    record_status_with(
        ctx,
        first,
        body,
        |ctx, enrollment| crate::projects::record_worker_status(ctx, worker_id, enrollment),
        |ctx, paths| crate::session_history::record_paths_partial(ctx, worker_id, paths),
    )
}

/// The history part: the bindings made before a refusal stay (v1 keeps them), and the refusal, if any, follows.
type PathsOutcome = (Vec<NewEvent>, Option<Rejection>);

fn record_status_with(
    ctx: &mut Ctx<'_>,
    mut decision: Decision,
    body: &Map<String, Value>,
    enrollment_part: impl FnOnce(&mut Ctx<'_>, &Value) -> Result<Vec<NewEvent>, Rejection>,
    paths_part: impl FnOnce(&mut Ctx<'_>, &Value) -> PathsOutcome,
) -> Decision {
    // v1 passes `body.get(key, default)`: an explicit `null` reaches the part as `None` and is refused there.
    let enrollment = body
        .get("project_enrollment")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let paths = body.get("history_paths").cloned().unwrap_or(Value::Array(Vec::new()));
    match on_top(ctx, &decision.events, |ctx| enrollment_part(ctx, &enrollment)) {
        Ok(events) => decision.events.extend(events),
        Err(rejection) => {
            decision.reply = AnyReply::RejectedAfterCommit(rejection);
            return decision;
        }
    }
    let (events, refusal) = on_top(ctx, &decision.events, |ctx| paths_part(ctx, &paths));
    decision.events.extend(events);
    if let Some(rejection) = refusal {
        decision.reply = AnyReply::RejectedAfterCommit(rejection);
    }
    decision
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags, TsUs};
    use serde_json::json;

    use super::*;
    use crate::config::Config;
    use crate::entities::settings;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn run(
        body: Value,
        enrollment: Result<(), Rejection>,
        paths: Result<(), Rejection>,
    ) -> (Decision, Vec<Value>, Vec<Value>) {
        let view = MemView::new();
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(0),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let first = Decision {
            reply: AnyReply::V1(json!({"ok": true})),
            ..Decision::events(vec![settings::put("first", json!(1))])
        };
        let mut seen_enrollment = Vec::new();
        let mut seen_paths = Vec::new();
        let decision = record_status_with(
            &mut ctx,
            first,
            body.as_object().unwrap_or(&Map::new()),
            |ctx, input| {
                // The later part reads what the earlier part wrote.
                assert_eq!(ctx.view.setting("first"), Some(json!(1)));
                seen_enrollment.push(input.clone());
                enrollment.map(|()| vec![settings::put("enrollment", json!(2))])
            },
            |ctx, input| {
                assert_eq!(ctx.view.setting("enrollment"), Some(json!(2)));
                seen_paths.push(input.clone());
                match paths {
                    Ok(()) => (vec![settings::put("paths", json!(3))], None),
                    Err(rejection) => (Vec::new(), Some(rejection)),
                }
            },
        );
        (decision, seen_enrollment, seen_paths)
    }

    #[test]
    fn debug_of_worker_commands_never_shows_the_token() {
        let canary = "lease-canary-91ab7e";
        let body = json!({"job_id": "job-1", "lease_token": canary, "result": {"ok": true}});
        let body = body.as_object().cloned().unwrap_or_default();
        let commands = [
            Cmd::Heartbeat {
                worker_id: "worker-1".into(),
                body: body.clone(),
            },
            Cmd::Complete {
                worker_id: "worker-1".into(),
                body: body.clone(),
            },
            Cmd::Event {
                worker_id: "worker-1".into(),
                body: body.clone(),
            },
            Cmd::Transcript {
                worker_id: "worker-1".into(),
                body: body.clone(),
            },
        ];
        for cmd in commands {
            let wrapped = crate::engine::Command::Worker(cmd.clone());
            for shown in [format!("{cmd:?}"), format!("{wrapped:?}")] {
                assert!(!shown.contains(canary), "{shown}");
                assert!(shown.contains("job-1") && shown.contains(crate::reply::REDACTED));
            }
        }
        let mut decision = Decision::reply(AnyReply::Claim {
            job: Some(json!({"id": "job-1", "lease_token": canary})),
        });
        decision.outbox.push(crate::engine::Outbound::Worker {
            worker_id: "worker-1".into(),
            message: json!({"lease_token": canary}),
        });
        decision
            .events
            .push(settings::put("held", json!({"lease_token": canary})));
        let shown = format!("{decision:?}");
        assert!(!shown.contains(canary), "{shown}");
        assert!(
            shown.contains("settings.fields_set") || shown.contains("fields_set"),
            "{shown}"
        );
    }

    #[test]
    fn register_and_heartbeat_record_enrollment_then_paths() {
        let (decision, enrollment, paths) = run(json!({}), Ok(()), Ok(()));
        assert_eq!(decision.events.len(), 3);
        assert_eq!(decision.reply, AnyReply::V1(json!({"ok": true})));
        // v1's defaults: an empty enrollment object and an empty path list.
        assert_eq!(enrollment, [json!({})]);
        assert_eq!(paths, [json!([])]);
        // An explicit null reaches the part, which refuses it as v1 does.
        let (_, enrollment, _) = run(json!({"project_enrollment": null}), Ok(()), Ok(()));
        assert_eq!(enrollment, [Value::Null]);
    }

    #[test]
    fn a_refused_history_report_keeps_the_bindings_made_before_the_refusal() {
        let mut entropy = Zero;
        let view = MemView::new();
        let config = Config::default();
        let flags = Flags::none();
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(0),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let first = Decision {
            reply: AnyReply::V1(json!({"ok": true})),
            ..Decision::events(vec![settings::put("first", json!(1))])
        };
        let bad = Rejection::BadRequest("Invalid history path".into());
        let decision = record_status_with(
            &mut ctx,
            first,
            &Map::new(),
            |_, _| Ok(Vec::new()),
            |_, _| (vec![settings::put("bound", json!(4))], Some(bad.clone())),
        );
        assert_eq!(
            decision.events.len(),
            2,
            "the binding made before the refusal still commits"
        );
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(bad));
    }

    /// A view with worker `worker-1` serving `demo`, and the runs, cards and steps given as v1 documents.
    fn run_world(runs: &[Value], cards: &[Value], steps: &[Value]) -> MemView {
        use crate::entities::card::Card;
        use crate::entities::run::Run;
        use crate::entities::step::Step;
        use crate::entities::worker::Worker;
        let mut view = MemView::new();
        view.put(&Worker::from_v1(&json!({"id": "worker-1", "projects": ["demo"]})).unwrap());
        for run in runs {
            view.put(&Run::from_v1(run).unwrap());
        }
        for card in cards {
            view.put(&Card::from_v1(card).unwrap());
        }
        for step in steps {
            view.put(&Step::from_v1(step).unwrap());
        }
        view
    }

    // WORKTREE-CLEANUP-01: a run has ended when its card is done, in Trash or has a newer run, when it was deleted with
    // its task, or when it completed or was cancelled; a failed, blocked or parked run can be retried and stays active,
    // and any step still queued or running keeps any run active. A run of a project the worker does not serve, with no
    // step that ran there, is unknown, as is one the controller does not hold.
    #[test]
    fn a_run_has_ended_only_when_it_can_no_longer_continue() {
        let mk = |id: &str, status: &str, card: &str| json!({"id": id, "project": "demo", "status": status, "card_id": card});
        let view = run_world(
            &[
                mk("run-done", "completed", "card-done"),
                mk("run-trash", "failed", "card-trash"),
                mk("run-old", "failed", "card-new"),
                mk("run-new", "implementing", "card-new"),
                mk("run-failed", "failed", "card-failed"),
                mk("run-blocked", "blocked", "card-blocked"),
                mk("run-cancelled", "cancelled", ""),
                json!({"id": "run-merging", "project": "demo", "status": "completed", "card_id": "card-merging"}),
                json!({"id": "run-request", "project": "demo", "status": "failed"}),
                json!({"id": "run-elsewhere", "project": "other", "status": "completed"}),
                json!({"id": "run-ran-here", "project": "other", "status": "completed"}),
                json!({"id": "run-gone-card", "project": "demo", "status": "completed", "card_id": "card-missing"}),
                json!({"id": "run-deleted", "project": "demo", "status": "failed", "task_deleted": true}),
            ],
            &[
                json!({"id": "card-done", "lane": "done", "run_id": "run-done"}),
                json!({"id": "card-trash", "lane": "implement", "run_id": "run-trash", "deleted_at": "2026-12-01T00:00:00Z"}),
                json!({"id": "card-new", "lane": "implement", "run_id": "run-new"}),
                json!({"id": "card-failed", "lane": "implement", "run_id": "run-failed"}),
                json!({"id": "card-blocked", "lane": "test", "run_id": "run-blocked"}),
                json!({"id": "card-merging", "lane": "done", "run_id": "run-merging"}),
            ],
            &[
                json!({"id": "job-merge", "run_id": "run-merging", "stage": "merge", "status": "running"}),
                json!({"id": "job-here", "run_id": "run-ran-here", "stage": "implement", "status": "succeeded",
                       "worker_id": "worker-1"}),
            ],
        );
        let asked: Vec<String> = [
            "run-done",
            "run-trash",
            "run-old",
            "run-new",
            "run-failed",
            "run-blocked",
            "run-cancelled",
            "run-deleted",
            "run-merging",
            "run-request",
            "run-elsewhere",
            "run-ran-here",
            "run-gone-card",
            "run-never",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            run_states(&view, "worker-1", &asked),
            json!({
                "run-done": "ended", "run-trash": "ended", "run-old": "ended", "run-new": "active",
                "run-failed": "active", "run-blocked": "active", "run-cancelled": "ended", "run-deleted": "ended",
                "run-merging": "active", "run-request": "active", "run-elsewhere": "unknown",
                "run-ran-here": "ended", "run-gone-card": "ended", "run-never": "unknown",
            })
        );
        // A worker the controller does not know serves nothing.
        assert_eq!(
            run_states(&view, "worker-9", &["run-done".to_string()]),
            json!({"run-done": "unknown"})
        );
    }

    // WORKTREE-CLEANUP-01: `runs_asked` is a list of at most 200 identifiers (repeats asked once); anything else refuses
    // the heartbeat, and a heartbeat that asks nothing gets no `runs`.
    #[test]
    fn runs_asked_is_a_bounded_list_of_run_ids() {
        let body = |v: Value| json!({"runs_asked": v}).as_object().cloned().unwrap();
        assert_eq!(runs_asked(&Map::new()), Ok(None));
        assert_eq!(
            runs_asked(&body(json!(["run-1", "run-2", "run-1"]))),
            Ok(Some(vec!["run-1".to_string(), "run-2".to_string()]))
        );
        let bad = Err(Rejection::BadRequest("Invalid runs_asked".into()));
        assert_eq!(runs_asked(&body(json!("run-1"))), bad);
        assert_eq!(runs_asked(&body(json!(["../etc"]))), bad);
        assert_eq!(runs_asked(&body(json!([1]))), bad);
        let many: Vec<String> = (0..=MAX_RUNS_ASKED).map(|n| format!("run-{n}")).collect();
        assert_eq!(runs_asked(&body(json!(many))), bad);
    }

    // WORKTREE-CLEANUP-01: the heartbeat answers `runs` only when it asked, beside v1's own answer.
    #[test]
    fn a_heartbeat_that_asks_about_runs_is_answered_with_their_states() {
        let mut view = run_world(
            &[json!({"id": "run-done", "project": "demo", "status": "completed"})],
            &[],
            &[],
        );
        // The worker is registered with the fields `heartbeat` needs.
        let worker = crate::entities::worker::Worker::from_v1(&json!({"id": "worker-1", "projects": ["demo"],
            "machine": "host-a", "capacity": 1}))
        .unwrap();
        view.put(&worker);
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(1_700_000_000_000_000),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let asked = json!({"runs_asked": ["run-done", "run-never"]});
        let decision = handle(
            &mut ctx,
            Cmd::Heartbeat {
                worker_id: "worker-1".into(),
                body: asked.as_object().cloned().unwrap(),
            },
        )
        .unwrap();
        let AnyReply::V1(reply) = &decision.reply else {
            panic!("{:?}", decision.reply);
        };
        assert_eq!(reply["ok"], json!(true));
        assert_eq!(reply["runs"], json!({"run-done": "ended", "run-never": "unknown"}));
        let plain = handle(
            &mut ctx,
            Cmd::Heartbeat {
                worker_id: "worker-1".into(),
                body: Map::new(),
            },
        )
        .unwrap();
        let AnyReply::V1(reply) = &plain.reply else {
            panic!("{:?}", plain.reply);
        };
        assert!(reply.get("runs").is_none(), "{reply}");
        let refused = handle(
            &mut ctx,
            Cmd::Heartbeat {
                worker_id: "worker-1".into(),
                body: json!({"runs_asked": "run-done"}).as_object().cloned().unwrap(),
            },
        );
        assert!(matches!(refused, Err(Rejection::BadRequest(_))));
    }

    #[test]
    fn a_refused_enrollment_keeps_the_first_part_and_answers_the_rejection() {
        let bad = Rejection::BadRequest("Invalid managed project enrollment status".into());
        let body = json!({"project_enrollment": {"demo": {"status": "broken"}}});
        let (decision, _, paths) = run(body, Err(bad.clone()), Ok(()));
        assert_eq!(decision.events.len(), 1, "the registration or renewal still commits");
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(bad));
        assert!(paths.is_empty(), "v1 never reaches the history part");
        let revoked = Rejection::Forbidden("Node is revoked".into());
        let (decision, _, _) = run(json!({}), Ok(()), Err(revoked.clone()));
        assert_eq!(decision.events.len(), 2, "the enrollment still commits");
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(revoked));
    }
}
