//! P5-04, P7-03: a worker's candidate replay session sends its model turns to the controller over the worker channel
//! (`POST /api/v2/workers/<id>/attempts/<step>/model-turn`), and the controller relays each to the custody process,
//! which holds the key. Only the worker that holds the replay step's live lease, with its token and at its attempt,
//! is relayed; anything else is refused before the relay is called, and no answer carries a key.

mod p1_16_support;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use kordlet_api::state::{ModelTurns, Services};
use kordlet_types::link::AttemptRef;
use kordlet_types::{Flag, Flags, TsUs};
use serde_json::{Value, json};

use p1_16_support::*;

const TOKEN: &str = "lease-token-of-the-replay-attempt-0123456789";
const PATH: &str = "/api/v2/workers/worker-1/attempts/job-1/model-turn";

fn link_v2() -> Flags {
    let mut flags = Flags::none();
    flags.set(Flag::LinkV2, true);
    flags
}

type Seen = Arc<Mutex<Vec<(AttemptRef, Value)>>>;

/// The custody process as the relay sees it: it records each turn and answers a model turn with the session's usage.
fn relay(seen: Seen) -> ModelTurns {
    ModelTurns {
        relay: Arc::new(move |attempt: &AttemptRef, body: &Value| {
            seen.lock().unwrap().push((attempt.clone(), body.clone()));
            if body["model"] == "unreachable" {
                return Err("the custody process could not be reached at /private/path".into());
            }
            Ok(json!({"ok": true, "response": {"choices": []},
                "usage": {"requests": 1, "input_tokens": 7, "output_tokens": 3, "cost_usd": 0.001}}))
        }),
        wait: std::time::Duration::from_secs(5),
    }
}

/// A replay step `job-1` held by worker-1 with [`TOKEN`] at attempt 1, live for `live_s` seconds after the clock.
fn replay_step(stage: &str, live_s: i64) -> (kordlet_types::EntityDoc, kordlet_types::LeaseState) {
    let (step, mut lease) = running_step("job-1", "worker-1", TOKEN);
    let mut value = step.doc.clone();
    value["stage"] = json!(stage);
    value["lease_until"] = json!((NOW_S + live_s) as f64);
    lease.lease_until_us = u64::try_from((NOW_S + live_s) * TsUs::SECOND).unwrap_or(0);
    (kordlet_types::EntityDoc { doc: value, ..step }, lease)
}

async fn server(stage: &str, live_s: i64, seen: &Seen, with_relay: bool) -> Server {
    let (step, lease) = replay_step(stage, live_s);
    let run = doc::<kordlet_domain::entities::run::Run>(
        json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1, "kind": "task",
        "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
    );
    let services = Services {
        model_turns: with_relay.then(|| relay(seen.clone())),
        ..Default::default()
    };
    Server::start_with_services(
        vec![demo_project(), run, step],
        vec![lease],
        link_v2(),
        |_| {},
        services,
    )
    .await
}

fn turn(attempt: i64, token: &str, model: &str) -> Value {
    json!({"attempt": attempt, "lease_token": token,
        "body": {"model": model, "max_tokens": 100, "messages": [{"role": "user", "content": "change it"}]}})
}

// The worker holding the replay step's live lease is relayed: the custody process gets the turn for that attempt
// exactly as sent, and the worker gets the broker's answer with the session's usage.
#[tokio::test]
async fn the_holder_of_a_live_replay_lease_is_relayed() {
    let seen: Seen = Default::default();
    let s = server("replay", 90, &seen, true).await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let answer = json_of(&r);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["usage"]["requests"], 1);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].0,
        AttemptRef {
            step_id: "job-1".into(),
            attempt: 1
        }
    );
    assert_eq!(seen[0].1["model"], "small");
    s.stop().await;
}

// Refused before anything is relayed: another token, another worker's credential, a worker that does not hold the
// lease, another attempt, a body that is not an object, and a turn larger than the bound. A failed relay is answered
// without its detail.
#[tokio::test]
async fn only_the_lease_holder_at_its_attempt_is_relayed() {
    let seen: Seen = Default::default();
    let s = server("replay", 90, &seen, true).await;
    let cases = [
        (
            PATH,
            turn(1, "another-token-0123456789abcdef0123456", "small"),
            WORKER_1,
            StatusCode::FORBIDDEN,
        ),
        (PATH, turn(1, TOKEN, "small"), WORKER_2, StatusCode::FORBIDDEN),
        (
            "/api/v2/workers/worker-2/attempts/job-1/model-turn",
            turn(1, TOKEN, "small"),
            WORKER_2,
            StatusCode::FORBIDDEN,
        ),
        (PATH, turn(2, TOKEN, "small"), WORKER_1, StatusCode::CONFLICT),
        (
            PATH,
            json!({"attempt": 1, "lease_token": TOKEN, "body": "text"}),
            WORKER_1,
            StatusCode::BAD_REQUEST,
        ),
        (PATH, json!({"attempt": 1, "body": {}}), WORKER_1, StatusCode::FORBIDDEN),
    ];
    for (path, body, cred, status) in cases {
        let r = s.post(path, body.clone(), cred).await;
        assert_eq!(r.status, status, "{body}: {}", text(&r));
    }
    let mut big = turn(1, TOKEN, "small");
    big["body"]["messages"][0]["content"] = json!("x".repeat(5 * 1024 * 1024));
    let r = s.post(PATH, big, WORKER_1).await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert!(seen.lock().unwrap().is_empty(), "nothing was relayed");
    let failed = s.post(PATH, turn(1, TOKEN, "unreachable"), WORKER_1).await;
    assert_eq!(failed.status, StatusCode::CONFLICT);
    assert!(!text(&failed).contains("/private/path"), "{}", text(&failed));
    s.stop().await;
}

// A step that is not a replay attempt, a lease that has expired past its grace, and a controller without a relay
// to a custody process are refused.
#[tokio::test]
async fn a_non_replay_step_an_expired_lease_and_no_relay_are_refused() {
    let seen: Seen = Default::default();
    let s = server("implement", 90, &seen, true).await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    assert!(error_of(&r).contains("not a replay"), "{}", text(&r));
    s.stop().await;
    let s = server("replay", -3_600, &seen, true).await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    s.stop().await;
    let s = server("replay", 90, &seen, false).await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", text(&r));
    s.stop().await;
    assert!(seen.lock().unwrap().is_empty(), "nothing was relayed");
}
