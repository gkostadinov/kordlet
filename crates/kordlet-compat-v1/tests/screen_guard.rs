//! SCREEN-GUARD-01: the owner lends a machine's screen to computer-use cards, takes it back or sets its idle threshold
//! from mission control (`POST /api/v2/machines/<worker>/screen`). Only the owner can: a worker's or a brain's
//! credential is refused, and each change is journaled as `system.machine_screen`. The worker reads the owner's setting
//! with its own credential (`GET /api/v2/workers/<id>/screen`); a computer-use step its screen guard refused waits
//! for the screen without spending an attempt until a beat reports the screen free, and the Machines listing shows
//! the screen's state.

mod p1_16_support;

use axum::http::{Method, StatusCode};
use kordlet_domain::entities::{run::Run, step::Step};
use kordlet_types::{Flag, Flags};
use p1_16_support::*;
use serde_json::{Value, json};

const SCREEN: &str = "/api/v2/machines/worker-1/screen";

async fn screen_post(server: &Server, body: Value, token: &'static str) -> kordlet_net::client::Response {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let key = format!(
        "screen-request-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    server
        .call_with_headers(
            Method::POST,
            SCREEN,
            Some(body),
            Cred::Bearer(token),
            &[("idempotency-key", &key)],
        )
        .await
}

fn link_v2() -> Flags {
    let mut flags = Flags::none();
    flags.set(Flag::LinkV2, true);
    flags
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    vec![
        demo_project(),
        doc::<Run>(
            json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 0, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "Click through the settings",
            "computer_use": true}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex", "worker_id": null,
            "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}, "computer_use": true}),
        ),
    ]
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

fn screen_events(server: &Server) -> Vec<Value> {
    server
        .journal
        .readers()
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "system.machine_screen")
        .map(|e| e.payload)
        .collect()
}

/// One beat of worker-1 on the link with its screen guard's report, then the owner's settings it reads after it.
async fn beat(server: &Server, sequence: u64, state: &str) -> Value {
    let telemetry = json!({"screen": {"display": "main", "state": state, "idle_s": 30, "job_id": null,
        "run_id": null, "threshold_s": 600, "lent": false}});
    let beat = server
        .post(
            "/api/v2/workers/worker-1/beat",
            json!({"boot": 1, "sequence": sequence, "free_slots": 1, "telemetry": telemetry, "held": []}),
            WORKER_1,
        )
        .await;
    assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
    assert!(json_of(&beat).get("screen").is_none(), "the beat's answer is unchanged");
    let settings = server.get("/api/v2/workers/worker-1/screen", WORKER_1).await;
    assert_eq!(settings.status, StatusCode::OK, "{}", text(&settings));
    json!({"screen": json_of(&settings)})
}

/// worker-1 reports that its screen guard refused the claimed job's session: the owner is using the screen.
async fn refused_for_the_screen(server: &Server, job: &Value) {
    let message = "The owner is using the screen";
    let done = server
        .post(
            "/api/v1/workers/worker-1/complete",
            json!({"job_id": job["id"], "lease_token": job["lease_token"],
                   "result": {"ok": false, "error": "screen_unavailable", "summary": message,
                              "data": {"failure": {"category": "screen", "reason": "owner_present",
                                                   "message": message}}}}),
            WORKER_1,
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", text(&done));
}

async fn claim(server: &Server) -> Value {
    let claimed = server.post("/api/v1/workers/worker-1/claim", json!({}), WORKER_1).await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", text(&claimed));
    json_of(&claimed)["job"].clone()
}

#[tokio::test]
async fn only_the_owner_lends_a_machines_screen_and_a_refused_step_waits_for_a_free_screen() {
    let server = Server::start_flagged(seed(), Vec::new(), link_v2()).await;
    let registered = server
        .post(
            "/api/v1/workers/register",
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
                   "capacity": 1, "version": "release-a",
                   // COMPUTER-USE-REQUEST-01: a computer-use step goes only to an agent with a passed check that
                   // covers it and that reports how it settles app approvals.
                   "computer_use": {"codex": {"level": "desktop", "verified_at": NOW_S - 60,
                                              "checked_at": NOW_S - 60, "reason": null}},
                   "computer_use_settle": {"codex": {"apps": false, "sites": false}}}),
            WORKER_1,
        )
        .await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
    let until = (NOW_S + 3_600) as f64;

    // No worker and no brain can lend the screen, take it back or change its threshold.
    for token in [WORKER_1, WORKER_2, BRAIN, BRAIN_B] {
        for body in [
            json!({"action": "lend", "until": until}),
            json!({"action": "take_back"}),
            json!({"action": "idle_threshold", "seconds": 60}),
        ] {
            let refused = screen_post(&server, body, token).await;
            assert!(
                matches!(refused.status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
                "{}: {}",
                refused.status,
                text(&refused)
            );
        }
    }
    for body in [
        json!({"action": "borrow"}),
        json!({"action": "lend", "until": (NOW_S - 60) as f64}),
        json!({"action": "lend", "until": (NOW_S + 8 * 86_400) as f64}),
        json!({"action": "lend", "until": "tomorrow"}),
        json!({"action": "idle_threshold", "seconds": 5}),
    ] {
        let bad = screen_post(&server, body.clone(), ADMIN).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{body}: {}", text(&bad));
    }
    let unknown = server
        .call_with_headers(
            Method::POST,
            "/api/v2/machines/worker-9/screen",
            Some(json!({"action": "take_back"})),
            Cred::Bearer(ADMIN),
            &[("idempotency-key", "unknown-worker-screen")],
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{}", text(&unknown));
    assert!(screen_events(&server).is_empty(), "nothing refused was journaled");

    // Only the worker itself reads its screen settings.
    for token in [WORKER_2, BRAIN, ADMIN] {
        let refused = server.get("/api/v2/workers/worker-1/screen", token).await;
        assert!(
            matches!(refused.status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{}: {}",
            refused.status,
            text(&refused)
        );
    }

    // The owner is at the screen: the beat says so. The step is claimed, the worker's guard refuses its session, and
    // the step waits for the screen, held back and with no attempt spent.
    let answer = beat(&server, 1, "owner_active").await;
    assert_eq!(
        answer["screen"],
        json!({"idle_threshold_s": 600, "lent": false, "lent_until": null})
    );
    let m = machine(&server).await;
    assert_eq!(m["screen"]["state"], "owner_active", "{m}");
    let first = claim(&server).await;
    assert_eq!(
        (&first["id"], &first["attempt"]),
        (&json!("job-1"), &json!(1)),
        "{first}"
    );
    refused_for_the_screen(&server, &first).await;
    assert!(claim(&server).await.is_null(), "held for the screen");
    beat(&server, 2, "owner_active").await;
    assert!(claim(&server).await.is_null(), "still the owner's");

    // The owner lends it for an hour: journaled, listed, and answered with the next beat.
    let lent = server
        .call_with_headers(
            Method::POST,
            SCREEN,
            Some(json!({"action": "lend", "until": until})),
            Cred::Bearer(ADMIN),
            &[("idempotency-key", "screen-lend-1")],
        )
        .await;
    assert_eq!(lent.status, StatusCode::OK, "{}", text(&lent));
    let screen = json!({"idle_threshold_s": 600, "lent": true, "lent_until": until});
    assert_eq!(
        json_of(&lent),
        json!({"ok": true, "worker_id": "worker-1", "screen": screen})
    );
    assert_eq!(
        screen_events(&server),
        [json!({"worker_id": "worker-1", "change": "lend", "until_us": (NOW_S + 3_600) * 1_000_000, "by": "owner"})]
    );
    assert_eq!(beat(&server, 3, "owner_active").await["screen"], screen);
    let m = machine(&server).await;
    assert_eq!(
        (&m["screen"]["state"], &m["screen"]["lent_until"]),
        (&json!("lent"), &json!(until)),
        "{m}"
    );

    // The worker's guard now finds the screen free: the beat gives the step back, and it is offered under its next
    // number with its grant.
    beat(&server, 4, "free").await;
    let job = claim(&server).await;
    assert_eq!(
        (&job["id"], &job["attempt"], &job["computer_use"]),
        (&json!("job-1"), &json!(2), &json!(true)),
        "{job}"
    );

    // Taken back and the threshold set: each journaled once, and the next beat answers it.
    let missing_key = server.post(SCREEN, json!({"action": "take_back"}), ADMIN).await;
    assert_eq!(missing_key.status, StatusCode::BAD_REQUEST);
    let back = screen_post(&server, json!({"action": "take_back"}), ADMIN).await;
    assert_eq!(back.status, StatusCode::OK, "{}", text(&back));
    let again = screen_post(&server, json!({"action": "take_back"}), ADMIN).await;
    assert_eq!(again.status, StatusCode::OK, "{}", text(&again));
    // A delayed retry of the original lend returns its original answer without lending again.
    let replay = server
        .call_with_headers(
            Method::POST,
            SCREEN,
            Some(json!({"action": "lend", "until": until})),
            Cred::Bearer(ADMIN),
            &[("idempotency-key", "screen-lend-1")],
        )
        .await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(json_of(&replay), json_of(&lent));
    let clash = server
        .call_with_headers(
            Method::POST,
            SCREEN,
            Some(json!({"action": "take_back"})),
            Cred::Bearer(ADMIN),
            &[("idempotency-key", "screen-lend-1")],
        )
        .await;
    assert_eq!(clash.status, StatusCode::CONFLICT);
    assert_eq!(beat(&server, 5, "free").await["screen"]["lent"], false);
    let threshold = screen_post(&server, json!({"action": "idle_threshold", "seconds": 120}), ADMIN).await;
    assert_eq!(threshold.status, StatusCode::OK, "{}", text(&threshold));
    let events = screen_events(&server);
    assert_eq!(
        events[1..],
        [
            json!({"worker_id": "worker-1", "change": "take_back", "by": "owner"}),
            json!({"worker_id": "worker-1", "change": "idle_threshold", "idle_threshold_s": 120, "by": "owner"}),
        ]
    );
    assert_eq!(
        beat(&server, 6, "in_use").await["screen"],
        json!({"idle_threshold_s": 120, "lent": false, "lent_until": null})
    );
    server.stop().await;
}
