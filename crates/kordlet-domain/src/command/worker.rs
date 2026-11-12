//! Command family `worker`: the v1 worker protocol (`swarmhub/server.py:378-401`).
//!
//! The facade checks the worker credential and that the path id is the caller's own; the commands carry the v1
//! request body verbatim so the deciders validate it with v1's exact rules and error texts.

use std::fmt;

use kordlet_types::NewEvent;
use serde_json::{Map, Value};

use crate::engine::{Ctx, Decision, Rejection, on_top};
use crate::reply::Reply as AnyReply;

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
            let first = crate::lease::heartbeat(ctx, &worker_id, &body)?;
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
