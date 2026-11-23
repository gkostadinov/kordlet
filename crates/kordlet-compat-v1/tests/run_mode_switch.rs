//! RUN-MODE-01: the owner switches a machine between bypass and system mode from mission control
//! (`POST /api/v2/machines/<worker>/run-mode`), and the worker's next claim carries the mode. Only the owner can: a
//! worker's or a brain's credential is refused, and the change is journaled as `system.machine_run_mode`. The
//! Machines listing shows the mode, where it comes from and the bypass badge.

mod p1_16_support;

use axum::http::{Method, StatusCode};
use kordlet_domain::entities::{run::Run, step::Step};
use p1_16_support::*;
use serde_json::{Value, json};

const RUN_MODE: &str = "/api/v2/machines/worker-1/run-mode";

fn registration(run_mode: &str) -> Value {
    json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
           "capacity": 1, "version": "release-a", "run_mode": run_mode})
}

fn run_doc(id: &str) -> kordlet_types::EntityDoc {
    doc::<Run>(
        json!({"id": id, "project": "demo", "status": "planning", "cycle": 0, "kind": "task",
        "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
    )
}

fn plan_step(id: &str, run: &str) -> kordlet_types::EntityDoc {
    doc::<Step>(
        json!({"id": id, "run_id": run, "project": "demo", "stage": "plan", "status": "queued",
        "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": null,
        "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
    )
}

async fn machine(server: &Server) -> Value {
    let listed = server.get("/api/v2/machines", ADMIN).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", text(&listed));
    json_of(&listed)["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "worker-1")
        .cloned()
        .expect("worker-1 is listed")
}

fn run_mode_events(server: &Server) -> Vec<Value> {
    server
        .journal
        .readers()
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "system.machine_run_mode")
        .map(|e| e.payload)
        .collect()
}

#[tokio::test]
async fn the_owner_switches_a_machines_run_mode_and_the_next_claim_carries_it() {
    let server = Server::start(vec![
        demo_project(),
        run_doc("run-1"),
        plan_step("job-1", "run-1"),
        run_doc("run-2"),
        plan_step("job-2", "run-2"),
    ])
    .await;
    let registered = server
        .post("/api/v1/workers/register", registration("system"), WORKER_1)
        .await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));

    // The worker's configuration is all the controller knows: system mode, no badge, no override.
    let m = machine(&server).await;
    assert_eq!(
        (
            &m["run_mode"],
            &m["run_mode_source"],
            &m["run_mode_override"],
            &m["bypass"]
        ),
        (&json!("system"), &json!("worker"), &Value::Null, &json!(false)),
        "{m}"
    );

    // Neither a worker nor a brain can change it, and an unknown mode is refused.
    for token in [WORKER_1, BRAIN, BRAIN_B] {
        let refused = server.post(RUN_MODE, json!({"mode": "bypass"}), token).await;
        assert!(
            matches!(refused.status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{}: {}",
            refused.status,
            text(&refused)
        );
    }
    let bad = server.post(RUN_MODE, json!({"mode": "everything"}), ADMIN).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", text(&bad));
    let unknown = server
        .post("/api/v2/machines/worker-9/run-mode", json!({"mode": "bypass"}), ADMIN)
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{}", text(&unknown));
    assert!(run_mode_events(&server).is_empty(), "nothing refused was journaled");

    // The owner switches the machine to bypass: journaled, listed with the badge, carried by the next claim.
    let set = server
        .call_with_headers(
            Method::POST,
            RUN_MODE,
            Some(json!({"mode": "bypass"})),
            Cred::Bearer(ADMIN),
            &[("idempotency-key", "run-mode-switch-1")],
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{}", text(&set));
    let answer = json_of(&set);
    assert_eq!(
        (&answer["run_mode"], &answer["override"]),
        (&json!("bypass"), &json!("bypass"))
    );
    assert_eq!(
        run_mode_events(&server),
        [json!({"worker_id": "worker-1", "mode": "bypass", "previous": null, "by": "owner"})]
    );
    let m = machine(&server).await;
    assert_eq!(
        (
            &m["run_mode"],
            &m["run_mode_source"],
            &m["bypass"],
            &m["configured_run_mode"]
        ),
        (&json!("bypass"), &json!("owner"), &json!(true), &json!("system")),
        "{m}"
    );
    let claimed = server.post("/api/v1/workers/worker-1/claim", json!({}), WORKER_1).await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", text(&claimed));
    let job = json_of(&claimed)["job"].clone();
    assert_eq!(job["stage"], "plan", "{job}");
    assert_eq!(job["machine_run_mode"], "bypass", "{job}");

    // Cleared, the machine is back on its configured mode, and a claim carries no mode at all.
    let cleared = server.post(RUN_MODE, json!({"mode": null}), ADMIN).await;
    assert_eq!(cleared.status, StatusCode::OK, "{}", text(&cleared));
    assert_eq!(json_of(&cleared)["run_mode"], "system");
    let m = machine(&server).await;
    assert_eq!((&m["run_mode"], &m["bypass"]), (&json!("system"), &json!(false)), "{m}");
    let events = run_mode_events(&server);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["previous"], "bypass");
    assert!(events[1]["mode"].is_null());
    let job_id = job["id"].as_str().unwrap();
    let token = job["lease_token"].as_str().unwrap();
    let done = server
        .post(
            "/api/v1/workers/worker-1/complete",
            json!({"job_id": job_id, "lease_token": token,
                   "result": {"ok": false, "error": "fixture", "summary": "Stopped by the test"}}),
            WORKER_1,
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", text(&done));
    let next = server.post("/api/v1/workers/worker-1/claim", json!({}), WORKER_1).await;
    let next = json_of(&next)["job"].clone();
    assert!(next.is_object(), "{next}");
    assert!(next.get("machine_run_mode").is_none(), "{next}");
    server.stop().await;
}
