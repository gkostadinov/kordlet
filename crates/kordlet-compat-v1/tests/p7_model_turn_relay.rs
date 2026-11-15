//! P5-04, P7-03: a worker's candidate replay session sends its model turns to the controller over the worker channel
//! (`POST /api/v2/workers/<id>/attempts/<step>/model-turn`), and the controller relays each to the custody process,
//! which holds the key. Only the worker that holds the replay step's live lease, with its token, at its attempt and
//! before the lease's own deadline, is relayed; anything else is refused before the relay is called, one turn per
//! attempt is in flight at a time, a worker has only a few, and no answer carries a key.

mod p1_16_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use kordlet_api::state::{MAX_TURNS_PER_WORKER, ModelTurns, Services};
use kordlet_api::v2::link::MAX_TURN_BYTES;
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

type Seen = Arc<Mutex<Vec<(AttemptRef, Value, Duration)>>>;

/// Turns of the model `slow` wait until this gate opens.
type Gate = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// The custody process as the relay sees it: it records each turn with the wait it was given and answers a model
/// turn with the session's usage; a turn of the model `slow` waits for `gate`.
fn relay(seen: Seen, gate: Gate, wait: Duration) -> ModelTurns {
    ModelTurns::new(
        Arc::new(
            move |attempt: &AttemptRef, _replicate: u32, body: &Value, wait: Duration| {
                seen.lock().unwrap().push((attempt.clone(), body.clone(), wait));
                if body["model"] == "unreachable" {
                    return Err("the custody process could not be reached at /private/path".into());
                }
                if body["model"] == "slow" {
                    let (open, cv) = &*gate;
                    let mut open = open.lock().unwrap();
                    while !*open {
                        open = cv.wait(open).unwrap();
                    }
                }
                Ok(json!({"ok": true, "response": {"choices": []},
                "usage": {"requests": 1, "input_tokens": 7, "output_tokens": 3, "cost_usd": 0.001}}))
            },
        ),
        wait,
    )
}

/// The hidden material of the replay steps: the case and the oracle the controller keeps apart from them.
fn hidden() -> kordlet_controller::admin_sock::Hidden {
    kordlet_controller::admin_sock::Hidden {
        case: json!({"case_id": "case-secret-1", "card_id": "card-1", "base_commit": "a".repeat(40),
            "accepted_commit": "b".repeat(40), "brief": "Fix the parser", "base_time_us": 5}),
        oracle: kordlet_types::link::ReplayOracle {
            files: vec![("tests/p_test.rs".into(), b"hidden test".to_vec())],
            checks: vec![("parse".into(), vec!["true".into()])],
        },
    }
}

/// The salt the tests store [`hidden`] with (`put_hidden` draws a random one).
const SALT: &[u8] = b"a fixed test salt";

/// The content-store digest of [`hidden`] stored with [`SALT`].
fn hidden_digest() -> String {
    let bytes = kordlet_controller::admin_sock::hidden_bytes(&hidden(), SALT);
    kordlet_journal::cas::Sha256::of(&bytes).hex()
}

/// A replay step `id` held by worker-1 with [`TOKEN`] at attempt 1, live for `live_s` seconds after the clock, with a
/// partition grace when `grace_s` is given.
fn replay_step(
    id: &str,
    stage: &str,
    live_s: i64,
    grace_s: Option<i64>,
) -> (kordlet_types::EntityDoc, kordlet_types::LeaseState) {
    let (step, mut lease) = running_step(id, "worker-1", TOKEN);
    let mut value = step.doc.clone();
    value["stage"] = json!(stage);
    value["replay_job"] = json!({"replicates": 2, "hidden_sha256": hidden_digest()});
    value["lease_until"] = json!((NOW_S + live_s) as f64);
    if let Some(g) = grace_s {
        value["partition_grace_s"] = json!(g);
    }
    lease.lease_until_us = u64::try_from((NOW_S + live_s) * TsUs::SECOND).unwrap_or(0);
    (kordlet_types::EntityDoc { doc: value, ..step }, lease)
}

struct Setup {
    stage: &'static str,
    live_s: i64,
    grace_s: Option<i64>,
    steps: &'static [&'static str],
    with_relay: bool,
    /// Whether worker-1's beat attests what a replay needs.
    attested: bool,
    /// The relay's turn time.
    wait: Duration,
}

const REPLAY: Setup = Setup {
    stage: "replay",
    live_s: 90,
    grace_s: None,
    steps: &["job-1"],
    with_relay: true,
    attested: true,
    wait: Duration::from_secs(20),
};

/// Records the controller's custody fact as its check does (`release::record_custody`).
async fn custody(s: &Server, isolation: kordlet_secrets::custody::CustodyIsolation) {
    let journal = s.journal.clone();
    tokio::task::spawn_blocking(move || {
        let check = kordlet_secrets::custody::CustodyCheck {
            isolation,
            reason: None,
        };
        kordlet_controller::release::record_custody(&journal, check, TsUs(NOW_S * TsUs::SECOND)).unwrap();
    })
    .await
    .unwrap();
}

/// Registers worker-1 (naming the system it runs on) and beats once, attesting a replay's needs when `attested`.
async fn attest(s: &Server, attested: bool) {
    custody(s, kordlet_secrets::custody::CustodyIsolation::Isolated).await;
    let r = s
        .post(
            "/api/v1/workers/register",
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
                "capacity": 3, "version": "release-a", "capabilities": ["os:linux"]}),
            WORKER_1,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let replay = json!({"os": "linux", "egress_enforced": true, "canary_at_us": NOW_S * TsUs::SECOND - 1,
        "dedicated_user": attested, "uid": 501});
    let beat = s
        .post(
            "/api/v2/workers/worker-1/beat",
            json!({"boot": 1, "sequence": 1, "free_slots": 1, "telemetry": {"replay": replay}, "held": []}),
            WORKER_1,
        )
        .await;
    assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
}

async fn server(setup: Setup, seen: &Seen, gate: &Gate) -> Server {
    let run = doc::<kordlet_domain::entities::run::Run>(
        json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1, "kind": "task",
        "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
    );
    let mut docs = vec![
        demo_project(),
        run,
        setting("replay_owner_uids", json!({"worker-1": 502})),
    ];
    let mut leases = Vec::new();
    for id in setup.steps {
        let (step, lease) = replay_step(id, setup.stage, setup.live_s, setup.grace_s);
        docs.push(step);
        leases.push(lease);
    }
    let services = Services {
        model_turns: setup.with_relay.then(|| relay(seen.clone(), gate.clone(), setup.wait)),
        ..Default::default()
    };
    let s = Server::start_with_services(docs, leases, link_v2(), |_| {}, services).await;
    attest(&s, setup.attested).await;
    s
}

fn turn(attempt: i64, token: &str, model: &str) -> Value {
    json!({"attempt": attempt, "lease_token": token,
        "body": {"model": model, "max_tokens": 100, "messages": [{"role": "user", "content": "change it"}]}})
}

fn path_of(step: &str) -> String {
    format!("/api/v2/workers/worker-1/attempts/{step}/model-turn")
}

// The worker holding the replay step's live lease is relayed: the custody process gets the turn for that attempt
// exactly as sent, with the wait it may take, and the worker gets the broker's answer with the session's usage.
#[tokio::test]
async fn the_holder_of_a_live_replay_lease_is_relayed() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(REPLAY, &seen, &gate).await;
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
    assert_eq!(
        seen[0].2,
        Duration::from_secs(20),
        "the relay gives up at the route's own deadline"
    );
    s.stop().await;
}

// Refused before anything is relayed: another token, another worker's credential, a worker that does not hold the
// lease, an old attempt replayed after its step moved on, a body that is not an object, a missing token, and a turn
// larger than the route's own bound (checked by the handler, below the body limit). A failed relay is answered without
// its detail.
#[tokio::test]
async fn only_the_lease_holder_at_its_attempt_is_relayed() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(REPLAY, &seen, &gate).await;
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
        (PATH, turn(0, TOKEN, "small"), WORKER_1, StatusCode::CONFLICT),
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
    // One byte over the route's bound and still within the body limit: the handler's own check refuses it.
    let mut big = turn(1, TOKEN, "small");
    big["body"]["messages"][0]["content"] = json!("");
    let base = big.to_string().len();
    big["body"]["messages"][0]["content"] = json!("x".repeat(MAX_TURN_BYTES + 1 - base));
    assert_eq!(big.to_string().len(), MAX_TURN_BYTES + 1);
    let r = s.post(PATH, big, WORKER_1).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", text(&r));
    assert!(error_of(&r).contains("at most"), "{}", text(&r));
    assert!(seen.lock().unwrap().is_empty(), "nothing was relayed");
    let failed = s.post(PATH, turn(1, TOKEN, "unreachable"), WORKER_1).await;
    assert_eq!(failed.status, StatusCode::CONFLICT);
    assert!(!text(&failed).contains("/private/path"), "{}", text(&failed));
    s.stop().await;
}

// One turn of an attempt is in flight at a time: a second one is refused with 409 while the first waits on the
// custody process, and goes through once it has answered. A worker has at most a few turns in flight across its
// attempts: one more is refused with 429.
#[tokio::test]
async fn concurrent_turns_of_an_attempt_and_of_a_worker_are_bounded() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let steps: &'static [&'static str] = &["job-1", "job-2", "job-3"];
    let s = Arc::new(server(Setup { steps, ..REPLAY }, &seen, &gate).await);
    let mut slow = Vec::new();
    for step in &steps[..MAX_TURNS_PER_WORKER] {
        let (s, path) = (s.clone(), path_of(step));
        slow.push(tokio::spawn(async move {
            s.post(&path, turn(1, TOKEN, "slow"), WORKER_1).await.status
        }));
    }
    for _ in 0..200 {
        if seen.lock().unwrap().len() == MAX_TURNS_PER_WORKER {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        MAX_TURNS_PER_WORKER,
        "both slow turns reached the relay"
    );
    let again = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", text(&again));
    assert!(error_of(&again).contains("in flight"));
    let third = s.post(&path_of("job-3"), turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS, "{}", text(&third));
    {
        let (open, cv) = &*gate;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }
    for t in slow {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    let after = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(after.status, StatusCode::OK, "{}", text(&after));
    assert_eq!(seen.lock().unwrap().len(), MAX_TURNS_PER_WORKER + 1);
    Arc::try_unwrap(s).ok().unwrap().stop().await;
}

// A step that is not a replay attempt, a lease past its own deadline (also within its partition grace, where it may
// still reconnect), a lease that has expired past its grace, and a controller without a relay to a custody process,
// or whose custody is not isolated, are refused.
#[tokio::test]
async fn a_non_replay_step_a_past_deadline_and_no_relay_are_refused() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(
        Setup {
            stage: "implement",
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    assert!(error_of(&r).contains("not a replay"), "{}", text(&r));
    s.stop().await;
    let s = server(
        Setup {
            live_s: -5,
            grace_s: Some(300),
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    assert!(error_of(&r).contains("deadline"), "{}", text(&r));
    s.stop().await;
    let s = server(
        Setup {
            live_s: -3_600,
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    s.stop().await;
    let s = server(
        Setup {
            with_relay: false,
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", text(&r));
    s.stop().await;
    assert!(seen.lock().unwrap().is_empty(), "nothing was relayed");
    let not_ready = relay(seen.clone(), gate.clone(), Duration::from_secs(20)).when(Arc::new(|| false));
    let services = Services {
        model_turns: Some(not_ready),
        ..Default::default()
    };
    let (step, lease) = replay_step("job-1", "replay", 90, None);
    let run = doc::<kordlet_domain::entities::run::Run>(
        json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 1, "kind": "task",
        "created_at": "2027-01-15T07:59:00+00:00", "summary": "s", "idea": "do it"}),
    );
    let s = Server::start_with_services(
        vec![demo_project(), run, step],
        vec![lease],
        link_v2(),
        |_| {},
        services,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "custody not isolated: {}", text(&r));
    s.stop().await;
    assert!(seen.lock().unwrap().is_empty());
}

// The production readiness check reads the controller's journaled custody fact: not ready before the fact is known
// or while it is shared_user, ready once it is isolated.
#[tokio::test]
async fn the_production_readiness_follows_the_journaled_custody_fact() {
    let s = Server::start_flagged(vec![demo_project()], Vec::new(), link_v2()).await;
    let ready = ModelTurns::custody_ready(s.journal.clone());
    let check = |ready: Arc<kordlet_api::state::RelayReady>| tokio::task::spawn_blocking(move || ready());
    assert!(!check(ready.clone()).await.unwrap(), "no fact yet");
    use kordlet_secrets::custody::CustodyIsolation;
    for (fact, want) in [
        (CustodyIsolation::SharedUser, false),
        (CustodyIsolation::Isolated, true),
    ] {
        custody(&s, fact).await;
        assert_eq!(check(ready.clone()).await.unwrap(), want, "{fact:?}");
    }
    s.stop().await;
}

// The owner records their login uid for an enrolled worker over the owner API (a worker's credential cannot, and an
// unknown worker is refused); a worker attesting that uid runs no replay turn.
#[tokio::test]
async fn the_owner_records_their_uid_and_a_worker_running_as_it_gets_no_turn() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(REPLAY, &seen, &gate).await;
    assert_eq!(
        s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await.status,
        StatusCode::OK
    );
    let path = "/api/v2/machines/worker-1/replay-owner";
    let worker = s.post(path, json!({"uid": 501}), WORKER_1).await;
    assert_eq!(worker.status, StatusCode::FORBIDDEN, "{}", text(&worker));
    let unknown = s
        .post("/api/v2/machines/worker-9/replay-owner", json!({"uid": 501}), ADMIN)
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{}", text(&unknown));
    let set = s.post(path, json!({"uid": 501}), ADMIN).await;
    assert_eq!(set.status, StatusCode::OK, "{}", text(&set));
    let refused = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", text(&refused));
    assert!(error_of(&refused).contains("owner's login user"), "{}", text(&refused));
    s.stop().await;
}

// A worker that does not attest what a replay needs (here, a dedicated user) is refused at the route for every turn,
// not only at dispatch, before anything is relayed.
#[tokio::test]
async fn the_attestation_is_checked_again_for_every_turn() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(
        Setup {
            attested: false,
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    assert!(error_of(&r).contains("dedicated user"), "{}", text(&r));
    assert!(seen.lock().unwrap().is_empty());
    s.stop().await;
}

// A turn the route stopped waiting for keeps its attempt's slot until the relay itself answers: a second turn of
// the attempt is refused meanwhile, and goes through once the first has answered.
#[tokio::test]
async fn a_slot_is_held_past_the_routes_timeout_until_the_relay_answers() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(
        Setup {
            wait: Duration::from_millis(100),
            ..REPLAY
        },
        &seen,
        &gate,
    )
    .await;
    let r = s.post(PATH, turn(1, TOKEN, "slow"), WORKER_1).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    assert!(error_of(&r).contains("longer than its timeout"), "{}", text(&r));
    let again = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", text(&again));
    assert!(error_of(&again).contains("in flight"), "{}", text(&again));
    {
        let (open, cv) = &*gate;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }
    let mut after = None;
    for _ in 0..100 {
        let r = s.post(PATH, turn(1, TOKEN, "small"), WORKER_1).await;
        if r.status == StatusCode::OK {
            after = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(after.is_some(), "the slot came back once the relay answered");
    s.stop().await;
}

fn attempt_req(token: &str, replicate: u32) -> Value {
    json!({"attempt": 1, "lease_token": token, "replicate": replicate})
}

fn turn_of(replicate: u32) -> Value {
    let mut t = turn(1, TOKEN, "small");
    t["replicate"] = json!(replicate);
    t
}

// P7-03, P7-04: the worker holding the replay attempt gets what the session needs of the hidden case (never its id
// or card). Replicates run in order, one at a time, and every session runs before any oracle goes out: a replicate's
// oracle is given once, only after its session ended and its workspace was reported destroyed and while no session
// runs, and from then on no session of the attempt takes a turn. An end is refused for a replicate whose turns the
// controller never saw. Another token gets nothing. The marks are journaled on the step.
#[tokio::test]
async fn the_case_and_each_oracle_go_only_to_the_lease_holder_after_every_session_ran() {
    let (seen, gate): (Seen, Gate) = Default::default();
    let s = server(REPLAY, &seen, &gate).await;
    let stored = s
        .journal
        .cas()
        .put(&kordlet_controller::admin_sock::hidden_bytes(&hidden(), SALT))
        .unwrap();
    assert_eq!(stored.hex(), hidden_digest());
    let base = "/api/v2/workers/worker-1/attempts/job-1";
    let case = s
        .post(&format!("{base}/replay-case"), attempt_req(TOKEN, 0), WORKER_1)
        .await;
    assert_eq!(case.status, StatusCode::OK, "{}", text(&case));
    let case = json_of(&case)["case"].clone();
    assert_eq!(case["brief"], "Fix the parser");
    assert_eq!(case["case_id"], "job-1", "named by the step, never by the case");
    assert!(!case.to_string().contains("case-secret-1") && !case.to_string().contains("card-1"));
    let other = "another-token-0123456789abcdef0123456";
    for route in ["replay-case", "session-ended", "oracle"] {
        let r = s
            .post(&format!("{base}/{route}"), attempt_req(other, 0), WORKER_1)
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{route}: {}", text(&r));
    }
    let oracle_path = format!("{base}/oracle");
    let ended_path = format!("{base}/session-ended");
    let oracle = |replicate: u32| s.post(&oracle_path, attempt_req(TOKEN, replicate), WORKER_1);
    let end = |replicate: u32, destroyed: bool| {
        s.post(
            &ended_path,
            json!({"attempt": 1, "lease_token": TOKEN, "replicate": replicate, "workspace_destroyed": destroyed}),
            WORKER_1,
        )
    };
    assert_eq!(oracle(0).await.status, StatusCode::CONFLICT, "not reported");
    assert_eq!(
        end(0, false).await.status,
        StatusCode::CONFLICT,
        "no turn of it was seen"
    );
    assert_eq!(s.post(PATH, turn_of(0), WORKER_1).await.status, StatusCode::OK);
    assert_eq!(
        s.post(PATH, turn_of(1), WORKER_1).await.status,
        StatusCode::CONFLICT,
        "one session at a time"
    );
    assert_eq!(end(0, false).await.status, StatusCode::OK);
    assert_eq!(
        s.post(PATH, turn_of(0), WORKER_1).await.status,
        StatusCode::CONFLICT,
        "an ended replicate takes no turn"
    );
    assert_eq!(oracle(0).await.status, StatusCode::CONFLICT, "not destroyed yet");
    assert_eq!(end(0, true).await.status, StatusCode::OK);
    assert_eq!(
        s.post(PATH, turn_of(1), WORKER_1).await.status,
        StatusCode::OK,
        "the next replicate"
    );
    assert_eq!(oracle(0).await.status, StatusCode::CONFLICT, "a session still runs");
    assert_eq!(end(1, true).await.status, StatusCode::OK);
    let given = oracle(0).await;
    assert_eq!(given.status, StatusCode::OK, "{}", text(&given));
    let wire = json_of(&given)["oracle"].clone();
    assert_eq!(
        kordlet_types::link::ReplayOracle::from_json(&wire).unwrap(),
        hidden().oracle
    );
    assert_eq!(oracle(0).await.status, StatusCode::CONFLICT, "once");
    assert_eq!(oracle(1).await.status, StatusCode::OK);
    assert_eq!(
        s.post(PATH, turn_of(1), WORKER_1).await.status,
        StatusCode::CONFLICT,
        "no turn once an oracle is out"
    );
    assert_eq!(
        oracle(2).await.status,
        StatusCode::BAD_REQUEST,
        "not one of the replay's"
    );
    // The marks are journaled on the step, which a restarted controller reads back: it releases no oracle twice.
    let journaled = s
        .journal
        .readers()
        .entity(kordlet_domain::entities::step::KIND, "job-1")
        .unwrap()
        .unwrap();
    let marks = kordlet_domain::command::system::GateMarks::of(&journaled.doc, 1);
    assert_eq!(
        (
            marks.started.len(),
            marks.ended.len(),
            marks.destroyed.len(),
            marks.released.len()
        ),
        (2, 2, 2, 2),
        "{}",
        journaled.doc
    );
    s.stop().await;
}
