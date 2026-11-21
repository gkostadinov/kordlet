//! P4-03 over the wire: a health read-back whose environment names `node:worker-1` goes down worker-1's link as a
//! `probe` frame; worker-1's `probe_result` frame (a 403) comes back over the frames route and ends the effect
//! `unverifiable` with the allowlist cause; another worker's answer is refused; the effect's view offers "check from
//! node:worker-1".

mod p1_16_support;

use std::time::Instant;

use axum::http::StatusCode;
use kordlet_controller::link_svc::LinkHub;
use kordlet_controller::probe_svc::{Due, Probes, sweep};
use kordlet_domain::command::effect::{Cmd, Intent, Reply as EffectReply};
use kordlet_domain::effect::EffectState;
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::events::effect::Expect;
use kordlet_types::{Flag, Flags};
use serde_json::{Value, json};

use p1_16_support::*;

const EDGE: &str = "https://edge.example.com/health";

fn flags() -> Flags {
    let mut flags = Flags::none();
    flags.set(Flag::LinkV2, true);
    flags.set(Flag::EffectReconcile, true);
    flags
}

async fn effect(server: &Server, cmd: Cmd) -> Reply {
    server
        .handle
        .submit(Submission::new(Command::Effect(cmd), Actor::new("system")))
        .await
        .unwrap()
}

fn frame(sequence: u64, body: Value) -> Value {
    let hash = hex::encode(kordlet_types::sha256(
        json!({"kind": "probe_result", "body": body}).to_string().as_bytes(),
    ));
    json!({"boot": 1, "sequence": sequence, "payload_sha256": hash, "kind": "probe_result", "body": body})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_probe_goes_down_the_named_nodes_link_and_its_403_comes_back_as_unverifiable() {
    let projects = setting(
        "managed_projects",
        json!({"demo": {"managed": true, "name": "Demo", "github_repo": "acme/demo", "max_attempts": 2,
            "allowed_harnesses": ["codex"], "planner_harness": "codex", "authorization": "Local test fixture only",
            "environments": {"edge": {"health_url": EDGE, "health_from": "node:worker-1"}}}}),
    );
    let server = Server::start_flagged(vec![projects], Vec::new(), flags()).await;
    let Reply::Effect(EffectReply::Intended { effect_id }) = effect(
        &server,
        Cmd::Intend(Box::new(Intent {
            kind: "deploy".into(),
            target: "edge".into(),
            payload_sha256: "00".repeat(32),
            idem_key: "deploy-edge-1".into(),
            expect: Expect::Health {
                url: EDGE.into(),
                revision: "b".repeat(40),
                previous: Some("a".repeat(40)),
            },
            run_id: None,
        })),
    )
    .await
    else {
        panic!("not intended")
    };
    for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
        effect(
            &server,
            Cmd::Mark {
                effect_id: effect_id.clone(),
                to,
                reason: "the deploy's answer was lost".into(),
            },
        )
        .await;
    }
    // worker-1 is registered and on the link.
    let registered = server
        .post(
            "/api/v1/workers/register",
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
                   "capacity": 1, "version": "release-a"}),
            WORKER_1,
        )
        .await;
    assert_eq!(registered.status, StatusCode::OK, "{}", text(&registered));
    let beat = server
        .post(
            "/api/v2/workers/worker-1/beat",
            json!({"boot": 1, "sequence": 1, "free_slots": 0, "telemetry": null, "held": []}),
            WORKER_1,
        )
        .await;
    assert_eq!(beat.status, StatusCode::OK, "{}", text(&beat));
    let hub = server
        .handle
        .service_state("link")
        .and_then(|s| s.downcast::<LinkHub>().ok())
        .unwrap();
    let probes = server
        .handle
        .service_state("probe")
        .and_then(|s| s.downcast::<Probes>().ok())
        .expect("the probe service runs with EffectReconcile");
    sweep(
        &server.handle,
        &kordlet_testkit::sut::test_grant(),
        &mut Due::default(),
        &probes,
        Some(&hub),
        Instant::now(),
        server.handle.now(),
    )
    .await;
    let polled = server
        .get("/api/v2/workers/worker-1/link?after=0&wait=1", WORKER_1)
        .await;
    let frames = json_of(&polled)["frames"].as_array().cloned().unwrap_or_default();
    let probe = frames
        .iter()
        .find(|f| f["kind"] == "probe")
        .map(|f| f["data"].clone())
        .expect("a probe frame down worker-1's link");
    assert_eq!(probe["from"], "node:worker-1");
    assert_eq!(probe["expect"]["url"], EDGE);
    let polled = server
        .get("/api/v2/workers/worker-2/link?after=0&wait=1", WORKER_2)
        .await;
    assert!(
        json_of(&polled)["frames"]
            .as_array()
            .is_none_or(|f| f.iter().all(|f| f["kind"] != "probe")),
        "never another worker's link"
    );
    let result = json!({"probe_id": probe["probe_id"], "effect_id": effect_id, "url": EDGE,
        "revision_field": probe["revision_field"], "observation": {"kind": "health", "status": 403, "revision": null}});
    // Another worker cannot answer it.
    let other = server
        .post(
            "/api/v2/workers/worker-2/frames",
            json!({"frames": [frame(1, result.clone())]}),
            WORKER_2,
        )
        .await;
    assert_eq!(other.status, StatusCode::OK, "{}", text(&other));
    assert_eq!(json_of(&other)["acks"][0]["ok"], false);
    // worker-1's answer: unverifiable with the allowlist cause.
    let answered = server
        .post(
            "/api/v2/workers/worker-1/frames",
            json!({"frames": [frame(1, result)]}),
            WORKER_1,
        )
        .await;
    assert_eq!(json_of(&answered)["acks"][0]["ok"], true, "{}", text(&answered));
    let view = server.get(&format!("/api/v2/effects/{effect_id}"), ADMIN).await;
    assert_eq!(view.status, StatusCode::OK, "{}", text(&view));
    let view = json_of(&view);
    assert_eq!(view["effect"]["state"], "unverifiable");
    assert_eq!(view["effect"]["cause"], "address_not_allowlisted");
    assert_eq!(view["origin"], "node:worker-1");
    assert_eq!(view["primary_action"]["label"], "Check from node:worker-1");
    server.stop().await;
}
