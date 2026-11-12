//! P1-20: the route scorer service against a real controller, the test kit's fake scorer and a trap listener.
//!
//! A planted decider stands in for the claim: a test command emits `Outbound::RouteChoice` for a ticket, and
//! `Cmd::RouteAnswered` is recorded as the setting `routed:<ticket>`. Everything else is the production decider.

mod p1_20_support;

use std::time::Instant;

use kordlet_controller::router_choice::SERVICE;
use kordlet_controller::startup::StartOptions;
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::command::worker::Cmd as WorkerCmd;
use kordlet_domain::engine::Outbound;
use kordlet_domain::entities::settings;
use kordlet_domain::{Actor, Command, Ctx, Decision, Rejection, Submission, View};
use kordlet_testkit::fake_router::{RouterScript, RouterServer};
use kordlet_testkit::trap::Trap;
use p1_20_support::*;
use serde_json::{Value, json};

fn planted(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    match &sub.command {
        Command::System(SystemCmd::PollerSetting { key, data }) if key == "test:route" => {
            let mut decision = Decision::empty();
            decision.outbox.push(Outbound::RouteChoice {
                ticket: data["ticket"].as_str().unwrap_or_default().to_string(),
                step_id: "step-1".to_string(),
                request: data["request"].clone(),
            });
            Ok(decision)
        }
        Command::Worker(WorkerCmd::RouteAnswered { ticket, answer }) => Ok(Decision::events(vec![settings::put(
            &format!("routed:{ticket}"),
            answer.clone(),
        )])),
        _ => kordlet_domain::decide(ctx, sub),
    }
}

struct World {
    _dir: tempfile::TempDir,
    handle: kordlet_controller::Handle,
}

fn world(router: Value) -> World {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = kordlet_controller::Config::new(kordlet_domain::config::Config::from_v1(&json!({"router": router})));
    cfg.limits.clock_driver = false;
    cfg.limits.disk_check_interval = std::time::Duration::ZERO;
    cfg.limits.free_bytes = |_| Ok(u64::MAX / 2);
    let handle = kordlet_controller::startup::try_start_with(
        cfg,
        journal,
        kordlet_kit::Kit::load_embedded(),
        clock,
        kordlet_testkit::sut::test_grant(),
        kordlet_controller::Extensions::default(),
        StartOptions {
            decider: planted,
            ..StartOptions::default()
        },
    )
    .expect("the controller starts");
    World { _dir: dir, handle }
}

fn workers() -> Value {
    json!([
        {"id": "b", "machine": "linux", "harnesses": ["codex"]},
        {"id": "a", "machine": "mac", "harnesses": ["codex", "claude"]},
    ])
}

fn job() -> Value {
    json!({"stage": "implement", "title": "Add feature", "prompt": "Implement scope", "harness": "codex", "project": "demo"})
}

async fn ask(world: &World, ticket: &str, candidates: Value) -> Value {
    let sub = Submission::new(
        Command::System(SystemCmd::PollerSetting {
            key: "test:route".to_string(),
            data: json!({"ticket": ticket, "request": {"job": job(), "candidates": candidates}}),
        }),
        Actor::new("owner"),
    );
    world.handle.submit(sub).await.expect("the request is accepted");
    let live = world.handle.live();
    let key = format!("routed:{ticket}");
    eventually(&format!("the answer of {ticket}"), || live.setting(&key).is_some()).await;
    live.setting(&key).unwrap()
}

fn script(answers: Vec<(&str, f64)>) -> Vec<RouterScript> {
    answers
        .into_iter()
        .map(|(answer, probability)| RouterScript {
            answer: answer.to_string(),
            choice: 1,
            probability: Some(probability),
            model: Some("model-1".to_string()),
            status: None,
            delay_ms: None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scorer_that_is_off_opens_no_socket_whatever_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let Ok(trap) = Trap::start(dir.path()) else {
        eprintln!("python is not available; skipping");
        return;
    };
    let world = world(json!({"enabled": false, "endpoint": trap.url("/v1/choose"), "name": "fixture-router"}));
    assert!(world.handle.service_state(SERVICE).is_some(), "the service always runs");
    for n in 0..3 {
        let route = ask(&world, &format!("t{n}"), workers()).await;
        assert_eq!(route["reason"], json!("fixture-router_disabled"), "{route}");
        assert_eq!(route["worker_id"], json!("a"));
    }
    let single = ask(&world, "single", json!([workers()[0].clone()])).await;
    assert_eq!(single["reason"], json!("single_eligible_worker"));
    assert_eq!(trap.hits(), 0, "not one connection was made");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enabled_scorer_is_asked_with_a_bounded_request_and_can_only_choose_an_offered_worker() {
    let dir = tempfile::tempdir().unwrap();
    let Ok(router) = RouterServer::start(dir.path(), &script(vec![("choice", 0.9)])) else {
        eprintln!("python is not available; skipping");
        return;
    };
    let world = world(json!({"enabled": true, "endpoint": router.url(), "name": "fixture-router", "model": "model-1"}));
    let mut long = job();
    long["prompt"] = json!(format!("password=unsafe Bearer abc {}", "x".repeat(20_000)));
    long["private_transcript"] = json!("NEVER_SEND");
    let sub = Submission::new(
        Command::System(SystemCmd::PollerSetting {
            key: "test:route".to_string(),
            data: json!({"ticket": "chosen", "request": {"job": long, "candidates": workers()}}),
        }),
        Actor::new("owner"),
    );
    world.handle.submit(sub).await.unwrap();
    let live = world.handle.live();
    eventually("the answer", || live.setting("routed:chosen").is_some()).await;
    let route = live.setting("routed:chosen").unwrap();
    assert_eq!(route["worker_id"], json!("b"));
    assert_eq!(route["source"], json!("fixture-router"));
    assert_eq!(route["returned_model"], json!("model-1"));
    assert_eq!(
        route["candidates"]["w001"],
        json!({"worker_id": "b", "harness": "codex"})
    );
    let requests = router.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0]["body"].as_str().unwrap();
    for leaked in ["unsafe", "abc", "NEVER_SEND"] {
        assert!(!body.contains(leaked), "{leaked}");
    }
    assert!(body.len() < 12_000);
    assert_eq!(
        requests[0]["authorization"],
        json!(false),
        "a loopback scorer needs no credential"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_file_is_sent_as_a_header_and_never_in_the_body_or_the_route() {
    let dir = tempfile::tempdir().unwrap();
    let Ok(router) = RouterServer::start(dir.path(), &script(vec![("choice", 0.9)])) else {
        eprintln!("python is not available; skipping");
        return;
    };
    let key = secret_file(dir.path(), "router.key", "private-router-fixture-credential-123456");
    let world = world(
        json!({"enabled": true, "endpoint": router.url(), "name": "fixture-router",
        "key_file": key.to_string_lossy()}),
    );
    let route = ask(&world, "keyed", workers()).await;
    assert_eq!(route["source"], json!("fixture-router"));
    let requests = router.requests();
    assert_eq!(requests[0]["authorization"], json!(true));
    assert!(!requests[0]["body"].as_str().unwrap().contains("private-router-fixture"));
    assert!(!route.to_string().contains("private-router-fixture"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_doubtful_answer_is_the_deterministic_route_with_a_fixed_reason() {
    let dir = tempfile::tempdir().unwrap();
    let mut broken = script(vec![("error", 0.0)]);
    broken[0].status = Some(500);
    let mut answers = script(vec![("low_confidence", 0.0)]);
    answers.extend(broken);
    answers.extend(script(vec![("malformed", 0.0)]));
    let Ok(router) = RouterServer::start(dir.path(), &answers) else {
        eprintln!("python is not available; skipping");
        return;
    };
    // The default timeout: none of these answers is late, so a loaded machine cannot turn one into a timeout.
    let world = world(json!({"enabled": true, "endpoint": router.url(), "name": "fixture-router"}));
    let low = ask(&world, "low", workers()).await;
    assert_eq!(
        low["reason"],
        json!("escalation_required:fixture-router_low_confidence")
    );
    assert_eq!(low["source"], json!("deterministic"));
    let failed = ask(&world, "failed", workers()).await;
    assert_eq!(
        failed["reason"],
        json!("escalation_required:fixture-router_unavailable_or_invalid")
    );
    let malformed = ask(&world, "malformed", workers()).await;
    assert_eq!(
        malformed["reason"],
        json!("escalation_required:fixture-router_unavailable_or_invalid")
    );
    for route in [&low, &failed, &malformed] {
        assert_eq!(route["worker_id"], json!("a"), "the first worker by id");
        assert!(
            !route.to_string().contains("scripted failure"),
            "no provider text is kept"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scorer_that_answers_late_is_given_up_on_at_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut slow = script(vec![("delay", 0.9)]);
    slow[0].delay_ms = Some(12_000);
    let Ok(router) = RouterServer::start(dir.path(), &slow) else {
        eprintln!("python is not available; skipping");
        return;
    };
    let world = world(json!({"enabled": true, "endpoint": router.url(), "name": "fixture-router", "timeout_s": 1}));
    let started = Instant::now();
    let late = ask(&world, "late", workers()).await;
    assert_eq!(
        late["reason"],
        json!("escalation_required:fixture-router_unavailable_or_invalid")
    );
    assert_eq!(late["worker_id"], json!("a"));
    // Whether the machine is busy or not, the answer cannot have waited for the scorer's delay.
    assert!(
        started.elapsed().as_secs() < 10,
        "the call was given up at its timeout, not after the scorer's delay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_nobody_can_read_still_gets_an_answer_and_a_misconfigured_scorer_falls_back() {
    let world =
        world(json!({"enabled": true, "endpoint": "http://scorer.example.com/v1/choose", "name": "fixture-router"}));
    let live = world.handle.live();
    let sub = Submission::new(
        Command::System(SystemCmd::PollerSetting {
            key: "test:route".to_string(),
            data: json!({"ticket": "garbage", "request": "not a request"}),
        }),
        Actor::new("owner"),
    );
    world.handle.submit(sub).await.unwrap();
    eventually("the answer", || live.setting("routed:garbage").is_some()).await;
    assert_eq!(
        live.setting("routed:garbage"),
        Some(Value::Null),
        "the domain turns this into the first eligible worker"
    );
    let route = ask(&world, "misconfigured", workers()).await;
    assert_eq!(route, Value::Null, "an invalid endpoint is never called");
}
