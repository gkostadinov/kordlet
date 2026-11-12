//! `POST /api/v1/ask`: a question about the whole workspace (`swarmhub/live.py:ask`, `swarmhub/server.py:238-247`).
//!
//! A progress question ("how is it going?") is answered at once from what the controller knows
//! (`source: controller_live`). Anything else goes to a context-only agent in the project's durable workspace
//! conversation (`run-workspace-<hash of the project>`) and answers `source: agent_pending` with the message and
//! job the follow-up machinery created. A brain credential asks about one of its own projects: the single one it has
//! when none is named, and only with the `runs:read` scope.
//!
//! The workspace conversation is a run of kind `workspace`. v1 creates it here, right before the question
//! (`live.workspace_run`); the domain has no command that creates a run outside a submission, so the message goes
//! with `project` in its body and the domain creates the run when it does not exist (recorded as a deviation of
//! this package).

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use kordlet_api::auth::identity::{Identity, Role};
use kordlet_api::errors::{ApiError, json_reply};
use kordlet_api::server::read_v1_json;
use kordlet_api::state::AppState;
use kordlet_domain::command::run::{ActionContext, Cmd as RunCmd};
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::hash::{sha256, to_hex};
use serde_json::{Map, Value, json};

use crate::api::live::{self, blocking, brain_projects, brain_scope, owner_or_brain, submit_error};
use crate::import::events::python_isoformat;
use crate::render::live::{self as render, LiveSource};

/// The id of a project's workspace conversation: `run-workspace-` and the first 20 hex digits of the SHA-256 of the
/// project id.
pub fn workspace_run_id(project: &str) -> String {
    format!("run-workspace-{}", &to_hex(&sha256(project.as_bytes()))[..20])
}

/// The question's text, validated as v1 does: a string of 1 to 4000 characters once stripped. Returned as given.
pub fn question(body: &Map<String, Value>) -> Result<&str, ApiError> {
    match body.get("text") {
        Some(Value::String(t)) if (1..=4000).contains(&t.trim().chars().count()) => Ok(t),
        _ => Err(ApiError::BadRequest(
            "Question must contain 1–4000 characters".to_string(),
        )),
    }
}

/// The question as a follow-up message to the workspace conversation. v1 passes `text` and, when it is a string,
/// `idempotency_key`, and no action context (nothing the caller may deploy or merge): the context here is empty.
pub fn message_submission(identity: &Identity, project: &str, body: &Map<String, Value>, text: &str) -> Submission {
    let mut message = Map::new();
    message.insert("text".into(), json!(text));
    if let Some(Value::String(key)) = body.get("idempotency_key") {
        message.insert("idempotency_key".into(), json!(key));
    }
    message.insert("project".into(), json!(project));
    let actor = match (&identity.role, &identity.name) {
        (Role::Brain, Some(name)) => format!("brain:{name}"),
        _ => "owner".to_string(),
    };
    let context = ActionContext {
        actor: "operator".to_string(),
        ..ActionContext::default()
    };
    Submission::new(
        Command::Run(RunCmd::Message {
            run_id: workspace_run_id(project),
            body: message,
            context,
        }),
        Actor::new(&actor),
    )
}

/// The instant answer of a progress question, or when there is no project to ask.
fn instant(status: &str, now: &str) -> Value {
    json!({"answer": status, "source": "controller_live", "created_at": now, "progress_question": true})
}

/// `live.ask(c, body)`.
async fn ask(state: &AppState, identity: &Identity, body: &Map<String, Value>) -> Result<Value, ApiError> {
    let text = question(body)?.to_string();
    let project = body
        .get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let snapshot = live::snapshot(state);
    let (status, target, enrolled, exists, now) = {
        let (project, text) = (project.clone(), text.clone());
        blocking(move || {
            let status = render::workspace_status_text(&snapshot, project.as_deref(), &snapshot.archived());
            let target = project.or_else(|| snapshot.default_project());
            let progress = render::is_progress_question(&text);
            let target = if progress { None } else { target };
            let (enrolled, exists) = match &target {
                Some(p) => (
                    snapshot.project_ids().contains(p),
                    snapshot.run(&workspace_run_id(p)).is_some(),
                ),
                None => (false, false),
            };
            let now = python_isoformat(kordlet_types::TsUs((snapshot.now() * 1e6) as i64));
            Ok((status, target, enrolled, exists, now))
        })
        .await?
    };
    let Some(project) = target else {
        return Ok(instant(&status, &now));
    };
    if !exists && !enrolled {
        // v1's `workspace_run` asks the controller for the project's settings, which refuses an unknown one.
        return Err(ApiError::BadRequest("Project is not enrolled".to_string()));
    }
    let mut submission = message_submission(identity, &project, body, &text);
    let existing = {
        use kordlet_domain::View;
        state
            .controller
            .live()
            .run(&workspace_run_id(&project))
            .map(|run| run.to_v1())
    };
    if let Some(live) = live::live_slot(state, existing.as_ref(), &project, &text).await
        && let Command::Run(RunCmd::Message { body, .. }) = &mut submission.command
    {
        body.insert(kordlet_domain::answers::LIVE_STATUS_KEY.to_string(), live);
    }
    let reply = state
        .controller
        .submit_detailed(submission)
        .await
        .map_err(submit_error)?;
    let result = match reply {
        Reply::V1(value) => value,
        _ => Value::Null,
    };
    Ok(json!({
        "answer": null,
        "status_answer": status,
        "source": "agent_pending",
        "created_at": now,
        "progress_question": false,
        "run_id": workspace_run_id(&project),
        "message": result.get("message").cloned().unwrap_or(Value::Null),
        "job": result.get("job").cloned().unwrap_or(Value::Null),
    }))
}

async fn ask_route(state: &AppState, identity: &Identity, request: Request) -> Result<Response, ApiError> {
    owner_or_brain(identity)?;
    if request.method() != Method::POST || request.uri().path().trim_end_matches('/') != "/api/v1/ask" {
        return Err(ApiError::UnknownRoute);
    }
    let (parts, body) = request.into_parts();
    let mut body = read_v1_json(&parts.headers, body, state.cfg.max_json).await?;
    if identity.role == Role::Brain {
        let allowed = brain_projects(&state.auth, identity);
        let named = body.get("project").filter(|p| render::truthy(p)).cloned();
        let project = named.or_else(|| (allowed.len() == 1).then(|| json!(allowed[0])));
        let Some(project) = project else {
            return Err(ApiError::BadRequest("Name one of your permitted projects".to_string()));
        };
        match project.as_str() {
            Some(p) => brain_scope(&state.auth, identity, "runs:read", Some(p))?,
            None => {
                return Err(ApiError::Forbidden(
                    "Project is outside brain credential scope".to_string(),
                ));
            }
        }
        body.insert("project".into(), project);
    }
    let answer = ask(state, identity, &body).await?;
    Ok(json_reply(StatusCode::OK, &answer))
}

async fn handle(State(state): State<AppState>, identity: Identity, request: Request) -> Response {
    match ask_route(&state, &identity, request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/ask", any(handle))
        .route("/api/v1/ask/", any(handle))
        .route("/api/v1/ask/{*rest}", any(handle))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::live::testing::*;

    fn body(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    async fn harness() -> Harness {
        Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await
    }

    async fn ask_as(h: &Harness, token: &str, value: Value) -> (u16, Value) {
        let reply = h.post("/api/v1/ask", Some(token), value).await;
        (reply.status.as_u16(), json_of(&reply))
    }

    #[test]
    fn the_workspace_conversation_id_is_a_hash_of_the_project() {
        // As `hashlib.sha256(project.encode()).hexdigest()[:20]` writes it.
        assert_eq!(workspace_run_id("demo"), "run-workspace-2a97516c354b68848cdb");
        assert_eq!(workspace_run_id("acme/demo"), "run-workspace-51b27da18999bff38e61");
        assert_ne!(workspace_run_id("demo"), workspace_run_id("other"));
    }

    #[test]
    fn a_question_is_one_to_four_thousand_characters_once_stripped() {
        assert_eq!(question(&body(json!({"text": "  hi  "}))).unwrap(), "  hi  ");
        assert!(question(&body(json!({"text": "x".repeat(4000)}))).is_ok());
        assert!(
            question(&body(json!({"text": format!("  {}  ", "é".repeat(4000))}))).is_ok(),
            "characters, not bytes"
        );
        for bad in [
            json!({}),
            json!({"text": ""}),
            json!({"text": "   "}),
            json!({"text": 4}),
            json!({"text": "x".repeat(4001)}),
        ] {
            assert_eq!(
                question(&body(bad.clone())).unwrap_err(),
                ApiError::BadRequest("Question must contain 1–4000 characters".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_workspace_question_is_a_follow_up_message_to_the_workspace_conversation() {
        let owner = message_submission(
            &Harness::owner(),
            "demo",
            &body(json!({"text": "ignored", "idempotency_key": "w1", "project": "other"})),
            "Which task first?",
        );
        assert_eq!(owner.actor, Actor::new("owner"));
        let Command::Run(RunCmd::Message { run_id, body, context }) = owner.command else {
            panic!("not a message");
        };
        assert_eq!(run_id, workspace_run_id("demo"));
        assert_eq!(
            Value::Object(body),
            json!({"text": "Which task first?", "idempotency_key": "w1", "project": "demo"})
        );
        assert!(
            !context.owner && !context.deploy && !context.merge && !context.task,
            "v1 passes no action context"
        );
        assert_eq!(context.actor, "operator");
        let brain = Identity {
            role: Role::Brain,
            name: Some("brain".into()),
        };
        let keyless = message_submission(&brain, "demo", &body_of(json!({"idempotency_key": 5})), "q");
        assert_eq!(keyless.actor, Actor::new("brain:brain"));
        let Command::Run(RunCmd::Message { body, .. }) = keyless.command else {
            panic!("not a message");
        };
        assert!(!body.contains_key("idempotency_key"), "only a string key is passed on");
    }

    fn body_of(v: Value) -> Map<String, Value> {
        body(v)
    }

    #[tokio::test]
    async fn a_progress_question_is_answered_at_once_from_what_the_controller_knows() {
        let h = harness().await;
        let (status, reply) = ask_as(&h, ADMIN, json!({"text": "how is it going?"})).await;
        assert_eq!(status, 200);
        assert_eq!(reply["source"], json!("controller_live"));
        assert_eq!(reply["progress_question"], json!(true));
        assert!(reply["created_at"].as_str().unwrap().starts_with("2027-01-15T08:00:00"));
        let answer = reply["answer"].as_str().unwrap();
        assert!(
            answer.starts_with("**2 tasks in flight**, 2 agents working, 1 of 2 machines online."),
            "{answer}"
        );
        assert!(answer.contains("Working right now:"));
        let (_, one) = ask_as(&h, ADMIN, json!({"text": "status", "project": "demo"})).await;
        assert!(
            one["answer"]
                .as_str()
                .unwrap()
                .starts_with("**1 task in flight**, 1 agent working"),
            "{one}"
        );
        let (_, hello) = ask_as(&h, ADMIN, json!({"text": "Hi, any updates?"})).await;
        assert_eq!(hello["source"], json!("controller_live"));
        h.stop().await;
    }

    #[tokio::test]
    async fn with_no_project_to_ask_every_question_gets_the_instant_answer() {
        let h = harness().await;
        let (status, reply) = ask_as(&h, ADMIN, json!({"text": "Which task should I look at first and why?"})).await;
        assert_eq!(status, 200);
        assert_eq!(
            reply["source"],
            json!("controller_live"),
            "no project is enrolled, as v1 with none configured"
        );
        assert_eq!(reply["progress_question"], json!(true));
        h.stop().await;
    }

    #[tokio::test]
    async fn a_question_for_an_unknown_project_is_refused_before_anything_is_written() {
        let h = harness().await;
        let (status, reply) = ask_as(&h, ADMIN, json!({"text": "Why did it fail?", "project": "ghost"})).await;
        assert_eq!((status, reply), (400, json!({"error": "Project is not enrolled"})));
        for (value, text) in [
            (json!({}), "Question must contain 1–4000 characters"),
            (json!({"text": ""}), "Question must contain 1–4000 characters"),
            (json!({"text": 3}), "Question must contain 1–4000 characters"),
        ] {
            assert_eq!(ask_as(&h, ADMIN, value).await, (400, json!({"error": text})));
        }
        h.stop().await;
    }

    #[tokio::test]
    async fn a_brain_asks_about_its_own_project_only() {
        let h = harness().await;
        // One permitted project: it is the default, and the answer is about it.
        let (status, reply) = ask_as(&h, BRAIN, json!({"text": "how is it going"})).await;
        assert_eq!(status, 200);
        assert!(reply["answer"].as_str().unwrap().contains("1 agent working"), "{reply}");
        // Two permitted projects: it must say which.
        assert_eq!(
            ask_as(&h, READER, json!({"text": "status"})).await,
            (400, json!({"error": "Name one of your permitted projects"}))
        );
        assert_eq!(
            ask_as(&h, READER, json!({"text": "status", "project": "other"}))
                .await
                .0,
            200
        );
        assert_eq!(
            ask_as(&h, BRAIN, json!({"text": "status", "project": "other"})).await,
            (403, json!({"error": "Project is outside brain credential scope"}))
        );
        assert_eq!(
            ask_as(&h, BRAIN, json!({"text": "status", "project": 7})).await,
            (403, json!({"error": "Project is outside brain credential scope"}))
        );
        assert_eq!(
            ask_as(&h, MUTE, json!({"text": "status"})).await,
            (403, json!({"error": "Brain credential lacks scope: runs:read"}))
        );
        h.stop().await;
    }

    #[tokio::test]
    async fn workers_and_strangers_cannot_ask_and_only_post_is_a_route() {
        let h = harness().await;
        assert_eq!(
            ask_as(&h, WORKER, json!({"text": "status"})).await,
            (403, json!({"error": "Live agent feeds require owner access"}))
        );
        assert_eq!(
            h.post("/api/v1/ask", None, json!({"text": "status"}))
                .await
                .status
                .as_u16(),
            403
        );
        for (method, path) in [
            (Method::GET, "/api/v1/ask"),
            (Method::PUT, "/api/v1/ask/"),
            (Method::POST, "/api/v1/ask/x"),
        ] {
            let reply = h
                .call(method.clone(), path, Some(ADMIN), Some(json!({"text": "status"})))
                .await;
            assert_eq!(reply.status.as_u16(), 404, "{method} {path}");
            assert_eq!(json_of(&reply), json!({"error": "Unknown route"}));
        }
        assert_eq!(
            h.post("/api/v1/ask/", Some(ADMIN), json!({"text": "status"}))
                .await
                .status
                .as_u16(),
            200
        );
        h.stop().await;
    }
}
