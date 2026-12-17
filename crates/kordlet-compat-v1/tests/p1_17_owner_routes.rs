//! The v1 owner and brain routes over HTTP against a real controller: the controller gate, brain scopes and
//! project filtering, the snapshot and run views, the event list, control, the execution defaults, nodes and usage
//! (`tests/test_brain_scope.py`, `test_execution_settings_api.py`, `test_project_enrollment_api.py` at the wire).

#[path = "p1_16_support/mod.rs"]
mod support;

use axum::http::{Method, StatusCode};
use kordlet_domain::entities::{message::Message, run::Run, step::Step, worker::Worker};
use serde_json::json;
use support::*;

fn run(id: &str, project: &str, created: &str) -> kordlet_types::EntityDoc {
    doc::<Run>(
        json!({"id": id, "project": project, "status": "implementing", "cycle": 0, "kind": "task",
        "created_at": created, "summary": "s", "idea": "do it"}),
    )
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    vec![
        demo_project(),
        run("run-1", "demo", "2027-01-15T07:00:00+00:00"),
        run("run-2", "other", "2027-01-15T07:30:00+00:00"),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {"artifacts": [{"id": "a1"}]},
            "harness": "codex", "worker_id": null, "lease_token": null, "lease_until": null, "limits": {}}),
        ),
        doc::<Message>(
            json!({"id": "msg-1", "run_id": "run-1", "role": "user", "text": "hello",
            "created_at": "2027-01-15T07:10:00+00:00"}),
        ),
        doc::<Worker>(
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
    ]
}

mod api {
    mod control {
        use super::super::*;

        #[tokio::test]
        async fn controller_routes_sit_behind_v1s_credential_gate_and_scopes() {
            let server = Server::start(seed()).await;
            let anon = server.call(Method::GET, "/api/v1/snapshot", None, Cred::None).await;
            assert_eq!(
                (anon.status, error_of(&anon).as_str()),
                (StatusCode::FORBIDDEN, "Authentication required")
            );
            for path in [
                "/api/v1/snapshot",
                "/api/v1/runs/run-1",
                "/api/v1/usage",
                "/api/v1/nodes",
            ] {
                let r = server.get(path, WORKER_1).await;
                assert_eq!(error_of(&r), "Controller credential required", "{path}");
            }
            for path in ["/api/v1/execution/defaults"] {
                assert_eq!(
                    error_of(&server.get(path, BRAIN).await),
                    "Execution defaults require owner access"
                );
                assert_eq!(
                    error_of(&server.get(path, WORKER_1).await),
                    "Execution defaults require owner access"
                );
            }
            assert_eq!(
                error_of(
                    &server
                        .post("/api/v1/nodes/worker-1/permissions", json!({}), BRAIN)
                        .await
                ),
                "Worker execution settings require owner access"
            );
            // A brain needs the scope for each thing it asks.
            assert_eq!(
                error_of(&server.get("/api/v1/usage", BRAIN).await),
                "Brain credential lacks scope: usage:read"
            );
            assert_eq!(
                error_of(&server.get("/api/v1/nodes", BRAIN).await),
                "Brain credential lacks scope: nodes:manage"
            );
            assert_eq!(
                error_of(&server.get("/api/v1/events", BRAIN).await),
                "Use scoped run details for events"
            );
            assert_eq!(
                error_of(
                    &server
                        .post(
                            "/api/v1/runs",
                            json!({"project": "other", "idea": "x", "idempotency_key": "k"}),
                            BRAIN
                        )
                        .await
                ),
                "Project is outside brain credential scope"
            );
            // Owner-only actions: the body is read first, then the role is refused with the action's own text.
            for (path, text) in [
                ("/api/v1/control", "Controller credential required"),
                ("/api/v1/runs/run-1/cancel", "Controller credential required"),
                (
                    "/api/v1/runs/run-1/retry",
                    "Administrator credential required for explicit retry",
                ),
                (
                    "/api/v1/runs/run-1/repair",
                    "Administrator credential required for explicit repair",
                ),
                (
                    "/api/v1/runs/run-1/update-destination",
                    "Administrator credential required to bring a task up to date",
                ),
                (
                    "/api/v1/runs/run-1/restart-step",
                    "Administrator credential required to restart a step",
                ),
                (
                    "/api/v1/runs/run-1/move-step",
                    "Administrator credential required to move a step",
                ),
                (
                    "/api/v1/runs/run-1/proposals/prop-1/apply",
                    "Only the owner can apply a proposal",
                ),
                (
                    "/api/v1/runs/run-1/proposals/prop-1/cancel",
                    "Only the owner can dismiss a proposal",
                ),
                (
                    "/api/v1/runs/run-1/reconcile-publication",
                    "Administrator credential required for publication reconciliation",
                ),
                (
                    "/api/v1/runs/run-1/approvals/a",
                    "Only the owner can approve deployments",
                ),
            ] {
                assert_eq!(error_of(&server.post(path, json!({}), BRAIN).await), text, "{path}");
            }
            let bad_body = server
                .call(
                    Method::POST,
                    "/api/v1/runs/run-1/retry",
                    Some(json!([1])),
                    Cred::Bearer(BRAIN),
                )
                .await;
            assert_eq!(error_of(&bad_body), "Body must be a JSON object");
            let unknown = server.get("/api/v1/nope", ADMIN).await;
            assert_eq!(
                (unknown.status, error_of(&unknown).as_str()),
                (StatusCode::NOT_FOUND, "Unknown route")
            );
            server.stop().await;
        }

        // RESTART-STEP-01: the owner's restart reaches the step decider, which restarts only a running agent step.
        #[tokio::test]
        async fn the_owners_restart_route_restarts_only_a_running_agent_step() {
            let server = Server::start(seed()).await;
            let refused = |path: &'static str, body: serde_json::Value| {
                let server = &server;
                async move {
                    let r = server.post(path, body, ADMIN).await;
                    (r.status, error_of(&r))
                }
            };
            assert_eq!(
                refused("/api/v1/runs/run-1/restart-step", json!({})).await,
                (
                    StatusCode::CONFLICT,
                    "No plan, implementation or review of this run is running".to_string()
                )
            );
            assert_eq!(
                refused("/api/v1/runs/run-1/restart-step", json!({"job_id": "job-1"})).await,
                (StatusCode::CONFLICT, "Only a running step can restart".to_string())
            );
            assert_eq!(
                refused("/api/v1/runs/run-1/restart-step", json!({"job_id": 7})).await,
                (StatusCode::BAD_REQUEST, "job_id must name a step".to_string())
            );
            assert_eq!(
                server
                    .post("/api/v1/runs/run-9/restart-step", json!({}), ADMIN)
                    .await
                    .status,
                StatusCode::NOT_FOUND
            );
            server.stop().await;
        }

        // CHAT-PROPOSALS-01: a task change an answer proposed is applied or dismissed by the owner alone, through the
        // decider, and the run view shows what became of it; the owner's own move of a step is checked the same way.
        #[tokio::test]
        async fn only_the_owner_applies_or_dismisses_a_proposal_and_moves_a_step() {
            let mut seeded = seed();
            seeded.push(doc::<Message>(
                json!({"id": "msg-2", "run_id": "run-1", "role": "assistant", "text": "I propose a move.",
                "created_at": "2027-01-15T07:11:00+00:00", "status": "answered", "source": "agent",
                "proposal": {"id": "prop-1", "status": "pending", "run_id": "run-1",
                    "changes": [{"type": "move_step", "job_id": "job-1", "machine": "host-a"}],
                    "effects": [{"text": "Move the queued Implement to host-a", "stops": false}],
                    "stops_running": false, "basis": {"card_lane": null, "card_run_id": null, "steps": {}}}}),
            ));
            let server = Server::start(seeded).await;
            for path in [
                "/api/v1/runs/run-1/proposals/prop-1/apply",
                "/api/v1/runs/run-1/proposals/prop-1/cancel",
                "/api/v1/runs/run-1/move-step",
            ] {
                let r = server.post(path, json!({}), WORKER_1).await;
                assert_eq!(
                    (r.status, error_of(&r).as_str()),
                    (StatusCode::FORBIDDEN, "Controller credential required"),
                    "{path}"
                );
                assert_eq!(
                    server.post(path, json!({}), BRAIN).await.status,
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
            let unknown = server
                .post("/api/v1/runs/run-1/proposals/prop-9/apply", json!({}), ADMIN)
                .await;
            assert_eq!(unknown.status, StatusCode::NOT_FOUND);
            let dismissed = server
                .post("/api/v1/runs/run-1/proposals/prop-1/cancel", json!({}), ADMIN)
                .await;
            assert_eq!(dismissed.status, StatusCode::OK, "{}", text(&dismissed));
            assert_eq!(json_of(&dismissed)["proposal"]["status"], "cancelled");
            let late = server
                .post("/api/v1/runs/run-1/proposals/prop-1/apply", json!({}), ADMIN)
                .await;
            assert_eq!(
                (late.status, error_of(&late).as_str()),
                (StatusCode::CONFLICT, "This proposal was dismissed")
            );
            let view = json_of(&server.get("/api/v1/runs/run-1", ADMIN).await);
            let shown = view["messages"]
                .as_array()
                .and_then(|m| m.iter().find(|m| m["id"] == "msg-2"))
                .cloned()
                .unwrap_or_default();
            assert_eq!(shown["proposal"]["status"], "cancelled");
            let ghost = server
                .post(
                    "/api/v1/runs/run-1/move-step",
                    json!({"job_id": "job-1", "machine": "ghost"}),
                    ADMIN,
                )
                .await;
            assert_eq!(
                (ghost.status, error_of(&ghost).as_str()),
                (StatusCode::CONFLICT, "No enrolled machine is named ghost")
            );
            let bad = server
                .post(
                    "/api/v1/runs/run-1/move-step",
                    json!({"job_id": "job-1", "machine": "a b"}),
                    ADMIN,
                )
                .await;
            assert_eq!(bad.status, StatusCode::BAD_REQUEST);
            server.stop().await;
        }

        #[tokio::test]
        async fn control_events_and_usage_follow_v1() {
            let server = Server::start(seed()).await;
            let paused = server.post("/api/v1/control", json!({"paused": true}), ADMIN).await;
            assert_eq!(text(&paused), r#"{"ok": true, "paused": true}"#);
            assert_eq!(
                error_of(&server.post("/api/v1/control", json!({"paused": "yes"}), ADMIN).await),
                "paused must be boolean"
            );
            assert_eq!(json_of(&server.get("/api/v1/snapshot", ADMIN).await)["paused"], true);
            let events = json_of(&server.get("/api/v1/events?after=0", ADMIN).await);
            let kinds: Vec<&str> = events["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, ["controller.started", "controller.paused"]);
            let first = &events["events"][1];
            assert!(first["id"].as_i64().unwrap() > 0 && first["run_id"].is_null());
            let after = json_of(
                &server
                    .get(&format!("/api/v1/events?after={}", first["id"]), ADMIN)
                    .await,
            );
            assert_eq!(after["events"], json!([]));
            let by_run = json_of(&server.get("/api/v1/events?run_id=run-1", ADMIN).await);
            assert_eq!(by_run["events"], json!([]));
            let bad = server.get("/api/v1/events?after=x", ADMIN).await;
            assert_eq!(
                (bad.status, error_of(&bad).as_str()),
                (StatusCode::BAD_REQUEST, "invalid literal for int() with base 10: 'x'")
            );
            let usage = server.get("/api/v1/usage", ADMIN).await;
            assert_eq!(usage.status, StatusCode::OK, "{}", text(&usage));
            assert_eq!(server.get("/api/v1/usage", BRAIN_B).await.status, StatusCode::OK);
            server.stop().await;
        }

        #[tokio::test]
        async fn execution_defaults_are_owner_only_and_carry_the_catalog() {
            let server = Server::start(seed()).await;
            let defaults = json_of(&server.get("/api/v1/execution/defaults", ADMIN).await);
            assert!(defaults["defaults"]["codex"].is_object() && defaults["options"]["claude"].is_object());
            assert!(defaults["model_catalog"]["models"].is_array());
            assert!(defaults["defaults"]["paseo"].is_object() && defaults["options"]["paseo"]["providers"].is_array());
            let set = server
                .post(
                    "/api/v1/execution/defaults",
                    json!({"defaults": {"claude": {"reasoning_effort": "high"}}}),
                    ADMIN,
                )
                .await;
            assert_eq!(set.status, StatusCode::OK, "{}", text(&set));
            assert_eq!(json_of(&set)["defaults"]["claude"]["reasoning_effort"], "high");
            assert!(json_of(&set)["model_catalog"].is_object());
            assert_eq!(
                json_of(&server.get("/api/v1/execution/defaults", ADMIN).await)["defaults"]["claude"]["reasoning_effort"],
                "high"
            );
            let refused = server
                .post("/api/v1/execution/defaults", json!({"defaults": {"other": {}}}), ADMIN)
                .await;
            assert_eq!(error_of(&refused), "Select Codex, Claude or Paseo execution defaults");
            assert_eq!(
                error_of(&server.post("/api/v1/execution/defaults", json!({}), BRAIN).await),
                "Execution defaults require owner access"
            );
            let profile = server
                .post(
                    "/api/v1/nodes/worker-1/permissions",
                    json!({"profiles": {"codex": {"reasoning_effort": "high"}}}),
                    ADMIN,
                )
                .await;
            assert_eq!(profile.status, StatusCode::OK, "{}", text(&profile));
            server.stop().await;
        }
    }

    mod runs {
        use super::super::*;

        #[tokio::test]
        async fn the_snapshot_and_a_run_are_rendered_for_the_owner_and_scoped_for_a_brain() {
            let server = Server::start(seed()).await;
            let snapshot = json_of(&server.get("/api/v1/snapshot", ADMIN).await);
            let ids: Vec<&str> = snapshot["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect();
            // run-1 has a message at 07:10, run-2 was created at 07:30: the newest activity comes first.
            assert_eq!(ids, ["run-2", "run-1"]);
            assert_eq!(snapshot["queue"], json!({"queued": 1, "running": 0, "blocked": 0}));
            assert_eq!(snapshot["paused"], false);
            assert_eq!(snapshot["history"], json!({"availability": "disabled"}));
            assert_eq!(snapshot["workers"][0]["id"], "worker-1");
            assert_eq!(snapshot["workers"][0]["status"], "enabled");
            assert_eq!(snapshot["projects"][0]["id"], "demo");

            let scoped = json_of(&server.get("/api/v1/snapshot", BRAIN).await);
            let ids: Vec<&str> = scoped["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["run-1"]);
            assert!(scoped.get("history").is_none(), "the importer status is the owner's");

            let view = server.get("/api/v1/runs/run-1", ADMIN).await;
            assert_eq!(view.status, StatusCode::OK, "{}", text(&view));
            let value = json_of(&view);
            assert_eq!(value["jobs"][0]["id"], "job-1");
            assert!(value["jobs"][0].get("lease_token").is_none());
            assert_eq!(value["messages"][0]["text"], "hello");
            assert_eq!(
                (
                    value["events"].as_array().unwrap().len(),
                    value["events_truncated"].clone()
                ),
                (0, json!(false))
            );
            assert_eq!(value["artifacts"], json!([{"id": "a1"}]));
            // A brain sees the run without the owner's destructive actions, and only inside its projects.
            let brain_view = json_of(&server.get("/api/v1/runs/run-1", BRAIN).await);
            assert_eq!(
                (brain_view["can_delete"].clone(), brain_view["can_restore"].clone()),
                (json!(false), json!(false))
            );
            let outside = server.get("/api/v1/runs/run-2", BRAIN).await;
            assert_eq!(error_of(&outside), "Project is outside brain credential scope");
            let missing = server.get("/api/v1/runs/run-9", ADMIN).await;
            assert_eq!(
                (missing.status, error_of(&missing).as_str()),
                (StatusCode::NOT_FOUND, "Not found")
            );
            assert_eq!(
                server.get("/api/v1/runs/run-9", BRAIN).await.status,
                StatusCode::NOT_FOUND
            );
            server.stop().await;
        }

        #[tokio::test]
        async fn a_brain_submits_runs_with_its_own_source_and_trusted_permissions() {
            let server = Server::start(seed()).await;
            let body = json!({"project": "demo", "idea": "Add a page", "idempotency_key": "key-1", "source": "spoofed",
        "_terminal_permissions": {"merge": true, "deploy": true}});
            let created = server.post("/api/v1/runs", body.clone(), BRAIN).await;
            assert_eq!(created.status, StatusCode::OK, "{}", text(&created));
            let run = json_of(&created);
            assert_eq!(run["source"], "brain:brain-a", "the source comes from the credential");
            assert_eq!(run["status"], "planning");
            // The same key answers the same run; another body under it is a conflict.
            let again = json_of(&server.post("/api/v1/runs", body.clone(), BRAIN).await);
            assert_eq!(again["id"], run["id"]);
            let mut other = body.clone();
            other["idea"] = json!("Something else");
            assert_eq!(
                server.post("/api/v1/runs", other, BRAIN).await.status,
                StatusCode::CONFLICT
            );
            // The run is visible and a follow-up question goes through the message route with the brain's scope.
            let id = run["id"].as_str().unwrap();
            let seen = server.get(&format!("/api/v1/runs/{id}"), BRAIN).await;
            assert_eq!(seen.status, StatusCode::OK, "{}", text(&seen));
            // A brain without runs:message is refused before the decider runs.
            let refused = server
                .post(
                    &format!("/api/v1/runs/{id}/messages"),
                    json!({"text": "merge", "kind": "merge"}),
                    BRAIN,
                )
                .await;
            assert_eq!(error_of(&refused), "Brain credential lacks scope: cards:merge");
            let junk = server
                .post(&format!("/api/v1/runs/{id}/messages"), json!({"kind": "other"}), ADMIN)
                .await;
            assert_eq!(error_of(&junk), "Follow-up kind must be auto, question, task or merge");
            server.stop().await;
        }

        #[tokio::test]
        async fn a_follow_up_question_goes_through_the_message_route_with_the_brains_scope() {
            let server = Server::start(seed()).await;
            let asked = server
                .post(
                    "/api/v1/runs/run-1/messages",
                    json!({"text": "what happened?", "kind": "question"}),
                    BRAIN,
                )
                .await;
            assert_eq!(asked.status, StatusCode::OK, "{}", text(&asked));
            server.stop().await;
        }

        // A model call's run belongs to no project: only the owner reads it; a brain with `runs:read` gets nothing, as for a
        // run it does not know.
        #[tokio::test]
        async fn a_model_call_run_is_the_owners_alone() {
            let mut docs = seed();
            docs.push(doc::<Run>(
                json!({"id": "run-mc", "project": "", "status": "running", "cycle": 0,
            "kind": kordlet_domain::model_call::RUN_KIND, "created_at": "2027-01-15T07:40:00+00:00",
            "summary": "Model call queued", "idea": "Model call job-mc"}),
            ));
            let server = Server::start(docs).await;
            assert_eq!(server.get("/api/v1/runs/run-mc", ADMIN).await.status, StatusCode::OK);
            assert_eq!(
                server.get("/api/v1/runs/run-mc", BRAIN).await.status,
                StatusCode::NOT_FOUND
            );
            let scoped = json_of(&server.get("/api/v1/snapshot", BRAIN).await);
            assert!(!scoped.to_string().contains("run-mc"));
            server.stop().await;
        }
    }

    mod nodes {
        use super::super::*;

        #[tokio::test]
        async fn nodes_are_enrolled_with_a_private_credential_file_and_scoped_for_a_brain() {
            let server = Server::start(seed()).await;
            let enrolled = server
                .post(
                    "/api/v1/nodes",
                    json!({"id": "node-1", "machine": "host-b", "projects": ["demo"]}),
                    ADMIN,
                )
                .await;
            assert_eq!(enrolled.status, StatusCode::OK, "{}", text(&enrolled));
            let body = json_of(&enrolled);
            assert_eq!(body["node"]["id"], "node-1");
            assert!(body["node"].get("credential_hash").is_none());
            let path = std::path::PathBuf::from(body["credential_path"].as_str().unwrap());
            let token = std::fs::read_to_string(&path).unwrap();
            assert!(
                token.trim().len() >= 60 && !text(&enrolled).contains(token.trim()),
                "the token never crosses the API"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            }
            let nodes = json_of(&server.get("/api/v1/nodes", ADMIN).await);
            assert!(nodes["nodes"].as_array().unwrap().iter().any(|n| n["id"] == "node-1"));
            // A refused enrolment leaves no credential file behind.
            let again = server
                .post(
                    "/api/v1/nodes",
                    json!({"id": "node-1", "machine": "host-b", "projects": ["demo"]}),
                    ADMIN,
                )
                .await;
            assert_eq!(
                (again.status, error_of(&again).as_str()),
                (
                    StatusCode::CONFLICT,
                    "Node already exists; use a new id for a new enrollment"
                )
            );
            let bad = server
                .post(
                    "/api/v1/nodes",
                    json!({"id": "../x", "machine": "host-b", "projects": ["demo"]}),
                    ADMIN,
                )
                .await;
            assert_eq!(error_of(&bad), "Invalid node id");
            let no_project = server
                .post(
                    "/api/v1/nodes",
                    json!({"id": "node-2", "machine": "host-b", "projects": ["nope"]}),
                    ADMIN,
                )
                .await;
            assert_eq!(error_of(&no_project), "Select enrolled projects for the node");
            assert!(!path.with_file_name("node-2.key").exists() && !path.with_file_name("node-2.key.new").exists());
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                token,
                "the first credential is untouched"
            );
            // A brain with nodes:manage sees and manages only nodes inside its projects.
            let listed = json_of(&server.get("/api/v1/nodes", BRAIN_B).await);
            assert!(
                listed["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|n| n["projects"] == json!(["demo"]))
            );
            let outside = server
                .post(
                    "/api/v1/nodes",
                    json!({"id": "node-3", "machine": "host-b", "projects": ["other"]}),
                    BRAIN_B,
                )
                .await;
            assert_eq!(error_of(&outside), "Project is outside brain credential scope");
            let unknown = server
                .post("/api/v1/nodes/ghost", json!({"enabled": false}), BRAIN_B)
                .await;
            assert_eq!(
                (unknown.status, error_of(&unknown).as_str()),
                (StatusCode::NOT_FOUND, "Not found")
            );
            let disable = server
                .post("/api/v1/nodes/node-1", json!({"enabled": false}), BRAIN_B)
                .await;
            assert_eq!(disable.status, StatusCode::OK, "{}", text(&disable));
            assert_eq!(text(&disable), r#"{"enabled": false, "ok": true}"#);
            let removed = server
                .call(Method::DELETE, "/api/v1/nodes/node-1", None, Cred::Bearer(ADMIN))
                .await;
            assert_eq!(text(&removed), r#"{"ok": true, "revoked": true}"#);
            server.stop().await;
        }
    }
}
