//! The v1 worker protocol over HTTP against a real controller: the order of v1's checks, the register, heartbeat
//! and claim flow, the lease token kept in the vault while the journal holds only its hash, artifacts, and a
//! claim that waits for the external router's answer (`tests/test_controller.py` and `test_worker.py` behaviours
//! at the wire).

mod p1_16_support;

use axum::http::{Method, StatusCode};
use kordlet_compat_v1::tokens::TokenVault;
use kordlet_domain::command::worker::Cmd;
use kordlet_domain::entities::{run::Run, step::Step};
use kordlet_domain::{Actor, Command, Submission};
use p1_16_support::*;
use serde_json::{Value, json};

fn registration() -> Value {
    json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
           "capacity": 1, "version": "release-a"})
}

fn run_doc() -> kordlet_types::EntityDoc {
    doc::<Run>(
        json!({"id": "run-1", "project": "demo", "status": "planning", "cycle": 0, "kind": "task",
        "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
    )
}

fn step(stage: &str, harness: Value) -> kordlet_types::EntityDoc {
    doc::<Step>(
        json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": stage, "status": "queued",
        "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": harness,
        "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
    )
}

mod api {
    mod worker {
        use super::super::*;

        #[tokio::test]
        async fn v1_checks_run_in_v1s_order_and_health_needs_no_credential() {
            let server = Server::start(vec![demo_project()]).await;
            let health = server.call(Method::GET, "/health", None, Cred::None).await;
            assert_eq!(health.status, StatusCode::OK);
            assert_eq!(text(&health), r#"{"ok": true, "release": "", "version": "0.1.0"}"#);
            let anon = server
                .call(
                    Method::POST,
                    "/api/v1/workers/worker-1/claim",
                    Some(json!({})),
                    Cred::None,
                )
                .await;
            assert_eq!(
                (anon.status, error_of(&anon).as_str()),
                (StatusCode::FORBIDDEN, "Authentication required")
            );
            // The body is read before the role is checked: a body that is not an object is a 400 for anyone.
            let bad = server
                .call(
                    Method::POST,
                    "/api/v1/workers/worker-1/claim",
                    Some(json!([1])),
                    Cred::Bearer(ADMIN),
                )
                .await;
            assert_eq!(
                (bad.status, error_of(&bad).as_str()),
                (StatusCode::BAD_REQUEST, "Body must be a JSON object")
            );
            let owner = server.post("/api/v1/workers/worker-1/claim", json!({}), ADMIN).await;
            assert_eq!(error_of(&owner), "Worker-scoped credential required");
            let foreign = server.post("/api/v1/workers/worker-2/claim", json!({}), WORKER_1).await;
            assert_eq!(error_of(&foreign), "Worker credential does not match path");
            let unknown_id = server
                .post("/api/v1/workers/worker-2/nothing", json!({}), WORKER_1)
                .await;
            assert_eq!(error_of(&unknown_id), "Worker credential does not match path");
            let unknown = server
                .post("/api/v1/workers/worker-1/nothing", json!({}), WORKER_1)
                .await;
            assert_eq!(
                (unknown.status, error_of(&unknown).as_str()),
                (StatusCode::NOT_FOUND, "Unknown worker route")
            );
            let registered = server.post("/api/v1/workers/register", registration(), WORKER_1).await;
            assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
            for what in ["history-grants", "projects"] {
                let r = server.get(&format!("/api/v1/workers/worker-1/{what}"), ADMIN).await;
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}");
                let own = server.get(&format!("/api/v1/workers/worker-1/{what}"), WORKER_1).await;
                assert_eq!(own.status, StatusCode::OK, "{what}: {}", text(&own));
            }
            let other = server.get("/api/v1/workers/worker-1/claim", WORKER_1).await;
            assert_eq!(error_of(&other), "Controller credential required");
            let release = server.get("/api/v1/release", BRAIN).await;
            assert_eq!(
                error_of(&release),
                "Release downloads require a worker or owner credential"
            );
            server.stop().await;
        }

        #[tokio::test]
        async fn a_grant_leaves_the_token_in_the_vault_and_only_its_hash_in_the_journal() {
            let server = Server::start(vec![demo_project(), run_doc(), step("plan", Value::Null)]).await;
            let registered = server.post("/api/v1/workers/register", registration(), WORKER_1).await;
            assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
            let claimed = server.post("/api/v1/workers/worker-1/claim", json!({}), WORKER_1).await;
            assert_eq!(claimed.status, StatusCode::OK, "{}", text(&claimed));
            let job = json_of(&claimed)["job"].clone();
            assert_eq!(job["id"], "job-1", "{job}");
            let token = job["lease_token"].as_str().unwrap().to_string();
            let attempt = job["attempt"].as_i64().unwrap();
            let vault = TokenVault::open(&TokenVault::default_path(server.journal.dir()), Default::default()).unwrap();
            assert_eq!(vault.get("job-1", attempt).unwrap(), Some(token.clone()));
            // The journal's copy of the step and every event carry the hash, never the token.
            let all = serde_json::to_string(
                &server
                    .journal
                    .readers()
                    .all_entities()
                    .unwrap()
                    .iter()
                    .map(|d| d.doc.clone())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            assert!(!all.contains(&token), "the step document holds the token");
            let events = server.journal.readers().events_after(0, 10_000).unwrap();
            assert!(
                !serde_json::to_string(&events.iter().map(|e| e.payload.clone()).collect::<Vec<_>>())
                    .unwrap()
                    .contains(&token)
            );
            // The worker keeps its lease with the plaintext.
            let beat = server
                .post(
                    "/api/v1/workers/worker-1/heartbeat",
                    json!({"job_id": "job-1", "lease_token": token}),
                    WORKER_1,
                )
                .await;
            assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
            let wrong = server
                .post(
                    "/api/v1/workers/worker-1/heartbeat",
                    json!({"job_id": "job-1", "lease_token": "nope"}),
                    WORKER_1,
                )
                .await;
            assert_eq!(error_of(&wrong), "Job lease does not belong to worker");
            server.stop().await;
        }

        #[tokio::test]
        async fn artifacts_are_stored_by_content_and_served_to_enrolled_callers_only() {
            use base64::Engine as _;
            let (running, lease) = running_step("job-1", "worker-1", "lease-token-1");
            let server = Server::start_with(vec![demo_project(), run_doc(), running], vec![lease]).await;
            let registered = server.post("/api/v1/workers/register", registration(), WORKER_1).await;
            assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
            let token = "lease-token-1".to_string();
            let upload = |name: &str, data: &[u8], token: &str| {
                json!({"job_id": "job-1", "lease_token": token, "name": name,
               "data": base64::engine::general_purpose::STANDARD.encode(data)})
            };
            // A caller without the lease stores nothing, as in v1.
            let blobs = server.journal.cas().list().unwrap().len();
            let refused = server
                .post(
                    "/api/v1/workers/worker-1/artifacts",
                    upload("note.txt", b"hello", "wrong"),
                    WORKER_1,
                )
                .await;
            assert_eq!(error_of(&refused), "Job lease does not belong to worker");
            assert_eq!(server.journal.cas().list().unwrap().len(), blobs);
            let bad_name = server
                .post(
                    "/api/v1/workers/worker-1/artifacts",
                    upload("a/b.txt", b"x", &token),
                    WORKER_1,
                )
                .await;
            assert_eq!(error_of(&bad_name), "Invalid artifact name");
            let bad_data = server
                .post(
                    "/api/v1/workers/worker-1/artifacts",
                    json!({"job_id": "job-1", "lease_token": token, "data": "***"}),
                    WORKER_1,
                )
                .await;
            assert_eq!(error_of(&bad_data), "Invalid artifact encoding");
            let fake_png = server
                .post(
                    "/api/v1/workers/worker-1/artifacts",
                    upload("x.png", b"not a png", &token),
                    WORKER_1,
                )
                .await;
            assert_eq!(error_of(&fake_png), "Image artifact signature mismatch");
            // The facts come from the bytes: a worker cannot state its own.
            let mut forged = upload("note.txt", b"hello", &token);
            forged["data_facts"] =
                json!({"decoded": true, "size": 1, "sha256": "00", "head": "", "nul": false, "utf8_error": null});
            let stored = server
                .post("/api/v1/workers/worker-1/artifacts", forged, WORKER_1)
                .await;
            assert_eq!(stored.status, StatusCode::OK, "{}", text(&stored));
            let meta = json_of(&stored);
            let id = meta["id"].as_str().unwrap().to_string();
            assert_eq!((meta["size"].as_u64(), meta["kind"].as_str()), (Some(5), Some("text")));
            assert_eq!(meta["sha256"], hex::encode(kordlet_types::sha256(b"hello")));

            let as_json = server.get(&format!("/api/v1/artifacts/{id}"), ADMIN).await;
            assert_eq!(as_json.status, StatusCode::OK, "{}", text(&as_json));
            let body = json_of(&as_json);
            assert_eq!(body["data"], base64::engine::general_purpose::STANDARD.encode(b"hello"));
            assert_eq!(body["name"], "note.txt");
            let file = server.get(&format!("/api/v1/artifacts/{id}/file"), WORKER_1).await;
            assert_eq!((file.status, file.body.to_vec()), (StatusCode::OK, b"hello".to_vec()));
            assert_eq!(file.headers["content-type"], "text/plain; charset=utf-8");
            // worker-2 is not enrolled in the project; a brain with runs:read for it is served; an unknown id is a 404.
            let outsider = server.get(&format!("/api/v1/artifacts/{id}"), WORKER_2).await;
            assert_eq!(error_of(&outsider), "Artifact is outside worker projects");
            assert_eq!(
                server.get(&format!("/api/v1/artifacts/{id}"), BRAIN).await.status,
                StatusCode::OK
            );
            let missing = server.get("/api/v1/artifacts/artifact-nope", ADMIN).await;
            assert_eq!(
                (missing.status, error_of(&missing).as_str()),
                (StatusCode::NOT_FOUND, "Not found")
            );
            let invalid = server.get("/api/v1/artifacts/.hidden/file", ADMIN).await;
            assert_eq!(error_of(&invalid), "Invalid artifact id");
            // A byte changed in the store is refused on download.
            let digest = kordlet_journal::cas::Sha256::of(b"hello");
            std::fs::write(server.journal.cas().path_of(&digest), b"HELLO").unwrap();
            let corrupt = server.get(&format!("/api/v1/artifacts/{id}"), ADMIN).await;
            assert_eq!(
                (corrupt.status, error_of(&corrupt).as_str()),
                (StatusCode::CONFLICT, "Stored artifact checksum mismatch")
            );
            server.stop().await;
        }

        #[tokio::test]
        async fn a_claim_waits_for_the_routers_answer_and_then_grants() {
            let server = Server::start(vec![demo_project(), run_doc(), step("implement", json!("codex"))]).await;
            let registered = server.post("/api/v1/workers/register", registration(), WORKER_1).await;
            assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
            let claim = {
                let (base, token) = (server.base.clone(), WORKER_1);
                let _ = base;
                let request = server.post("/api/v1/workers/worker-1/claim", json!({}), token);
                tokio::pin!(request);
                // Answer as the router would, as soon as the step names its ticket.
                let live = server.handle.live();
                let answer = async {
                    loop {
                        use kordlet_domain::View;
                        let ticket = live
                            .step("job-1")
                            .and_then(|s| s.to_v1()["routing_pending"]["id"].as_str().map(str::to_string));
                        if let Some(ticket) = ticket {
                            let answer =
                                json!({"worker_id": "worker-1", "harness": "codex", "source": "router", "usage": {}});
                            let cmd = Command::Worker(Cmd::RouteAnswered { ticket, answer });
                            server
                                .handle
                                .submit(Submission::new(cmd, Actor::system()))
                                .await
                                .unwrap();
                            return;
                        }
                        tokio::task::yield_now().await;
                    }
                };
                let (response, ()) = tokio::join!(&mut request, answer);
                response
            };
            assert_eq!(claim.status, StatusCode::OK, "{}", text(&claim));
            assert_eq!(json_of(&claim)["job"]["id"], "job-1");
            server.stop().await;
        }
    }
}
