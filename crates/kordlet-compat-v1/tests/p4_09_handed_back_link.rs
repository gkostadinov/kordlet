//! P4-09 with P3-01: a Rust controller started on a journal that was already handed back holds no authority, so with
//! `LinkV2` on it serves no link v2. The link route answers one `use_v1` frame, as a long poll and as an event stream
//! that then ends; beat, accept and frames refuse with 404 and the reason; nothing is offered. A Rust worker pointed
//! at it therefore goes back to the v1 protocol with capacity 1 instead of renewing leases or taking work on a
//! journal v1 now owns (its beats being refused, no offer can reach it). The same journal with its authority still held
//! serves link v2 as before.

mod p1_16_support;

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use kordlet_domain::entities::run::Run;
use kordlet_domain::entities::step::Step;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_net::client::Request;
use kordlet_net::{Client, NetPolicy};
use kordlet_types::{Clock, Flag, Flags, TsUs};
use serde_json::json;

use p1_16_support::*;

struct At(i64);

impl Clock for At {
    fn now(&self) -> TsUs {
        TsUs(self.0)
    }
    fn monotonic_us(&self) -> u64 {
        u64::try_from(self.0).unwrap_or(0)
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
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
            json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1, "kind": "task",
            "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
        ),
        doc::<Step>(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "implement",
            "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
            "worker_id": null, "lease_token": null, "lease_until": null, "limits": {"timeout_s": 1800}}),
        ),
    ]
}

/// Takes authority on the journal in `dir` and, with `release`, hands it back, before the controller starts.
fn authority(dir: &std::path::Path, release: bool) {
    let journal = Journal::open(dir, OpenOpts::new(Arc::new(At(NOW_S * TsUs::SECOND)))).unwrap();
    journal
        .writer()
        .submit(move |tx| {
            let epoch = tx.authority_acquire("rust-controller", TsUs((NOW_S - 60) * TsUs::SECOND))?;
            if release {
                tx.authority_release(epoch, "handback", TsUs((NOW_S - 30) * TsUs::SECOND))?;
            }
            Ok(())
        })
        .wait()
        .unwrap();
}

async fn start(release: bool) -> Server {
    Server::start_prepared(seed(), Vec::new(), link_v2(), move |dir| authority(dir, release)).await
}

async fn register(server: &Server) {
    let registered = server
        .post(
            "/api/v1/workers/register",
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
                   "capacity": 3, "version": "release-a"}),
            WORKER_1,
        )
        .await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
}

async fn beat(server: &Server, sequence: u64) -> kordlet_net::client::Response {
    server
        .post(
            "/api/v2/workers/worker-1/beat",
            json!({"boot": 1, "sequence": sequence, "free_slots": 1, "telemetry": null, "held": []}),
            WORKER_1,
        )
        .await
}

/// The link read as an event stream: the whole answer, which a handed-back controller ends after its frame.
async fn stream(server: &Server) -> (StatusCode, String) {
    let port = server.base.rsplit(':').next().unwrap().parse::<u16>().unwrap();
    let client = Client::new(NetPolicy::new().allow_http("127.0.0.1", Some(port)));
    let request = Request::new(Method::GET, &format!("{}/api/v2/workers/worker-1/link", server.base))
        .unwrap()
        .header("authorization", &format!("Bearer {WORKER_1}"))
        .unwrap()
        .header("accept", "text/event-stream")
        .unwrap()
        .header("last-event-id", "7")
        .unwrap();
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        client.send(&kordlet_testkit::sut::test_grant(), request),
    )
    .await
    .expect("a handed-back controller ends the stream after its frame")
    .unwrap();
    (answer.status, String::from_utf8_lossy(&answer.body).into_owned())
}

#[tokio::test]
async fn a_controller_started_on_a_handed_back_journal_tells_link_v2_workers_to_use_v1() {
    let server = start(true).await;
    register(&server).await;

    // The long poll answers at once with one `use_v1` frame, after the id the worker last saw.
    let polled = server
        .get("/api/v2/workers/worker-1/link?after=3&wait=20", WORKER_1)
        .await;
    assert_eq!(polled.status, StatusCode::OK, "{}", text(&polled));
    let frames = json_of(&polled)["frames"].as_array().cloned().unwrap_or_default();
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0]["kind"], "use_v1");
    assert_eq!(frames[0]["id"], 4);
    assert!(
        frames[0]["data"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("handed back")),
        "{frames:?}"
    );
    // Whatever id the worker names.
    let polled = server
        .get(&format!("/api/v2/workers/worker-1/link?after={}", u64::MAX), WORKER_1)
        .await;
    assert_eq!(polled.status, StatusCode::OK, "{}", text(&polled));
    assert_eq!(json_of(&polled)["frames"][0]["kind"], "use_v1");

    // The event stream carries the same frame and ends.
    let (status, body) = stream(&server).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("id: 8\nevent: use_v1\n"), "{body}");
    assert_eq!(body.matches("event:").count(), 1, "{body}");

    // Every route that does link v2 work refuses with 404, which a worker reads as `use_v1`, and says why.
    for sequence in 1..=3 {
        let beaten = beat(&server, sequence).await;
        assert_eq!(beaten.status, StatusCode::NOT_FOUND, "{}", text(&beaten));
        assert!(error_of(&beaten).contains("v1 protocol"), "{}", text(&beaten));
    }
    let accepted = server
        .post(
            "/api/v2/workers/worker-1/accept",
            json!({"offer_id": "offer-1"}),
            WORKER_1,
        )
        .await;
    assert_eq!(accepted.status, StatusCode::NOT_FOUND, "{}", text(&accepted));
    let framed = server
        .post("/api/v2/workers/worker-1/frames", json!({"frames": []}), WORKER_1)
        .await;
    assert_eq!(framed.status, StatusCode::NOT_FOUND, "{}", text(&framed));

    server.stop().await;
}

#[tokio::test]
async fn a_controller_that_still_holds_authority_serves_link_v2() {
    let server = start(false).await;
    register(&server).await;
    let beaten = beat(&server, 1).await;
    assert_eq!(beaten.status, StatusCode::OK, "{}", text(&beaten));
    let polled = server
        .get("/api/v2/workers/worker-1/link?after=0&wait=1", WORKER_1)
        .await;
    assert_eq!(polled.status, StatusCode::OK, "{}", text(&polled));
    assert!(
        json_of(&polled)["frames"]
            .as_array()
            .is_some_and(|f| f.iter().all(|f| f["kind"] != "use_v1")),
        "{}",
        text(&polled)
    );
    server.stop().await;
}
