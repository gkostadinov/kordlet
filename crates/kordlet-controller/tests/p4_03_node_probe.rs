//! P4-03: the node-side health probe. A health read-back runs where the environment's `health_from` says: a probe
//! frame to the named node, answered only by that node; a node not on the link, a probe it does not answer, a 403
//! and a refused connection all end `unverifiable` with the allowlist cause, never `absent`, and the primary action
//! names the node to check from.

mod p1_14_support;

use std::time::{Duration, Instant};

use kordlet_controller::link_svc::LinkHub;
use kordlet_controller::probe_svc::{ANSWER_WAIT, Due, Origin, Probes, origin_of, primary_action, sweep};
use kordlet_controller::startup::{Extensions, Handle};
use kordlet_domain::command::effect::{Cmd, Intent, Reply as EffectReply};
use kordlet_domain::effect::EffectState;
use kordlet_domain::{Actor, Command, Reply, Submission};
use kordlet_types::events::effect::Expect;
use kordlet_types::{Flag, Flags};
use p1_14_support::*;
use serde_json::{Value, json};

const EDGE: &str = "https://edge.example.com/health";
const LEGACY: &str = "https://legacy.example.com/health";

fn health(url: &str) -> Expect {
    Expect::Health {
        url: url.into(),
        revision: "b".repeat(40),
        previous: Some("a".repeat(40)),
    }
}

async fn effect_cmd(h: &Handle, cmd: Cmd) -> Reply {
    ok(h, Submission::new(Command::Effect(cmd), Actor::new("system"))).await
}

/// An effect of `url` whose outcome was lost: intended, permitted, executing, then unknown.
async fn unknown_effect(h: &Handle, key: &str, url: &str, run_id: Option<&str>) -> String {
    let Reply::Effect(EffectReply::Intended { effect_id }) = effect_cmd(
        h,
        Cmd::Intend(Box::new(Intent {
            kind: "deploy".into(),
            target: "staging".into(),
            payload_sha256: "00".repeat(32),
            idem_key: key.into(),
            expect: health(url),
            run_id: run_id.map(str::to_string),
        })),
    )
    .await
    else {
        panic!("not intended")
    };
    for to in [EffectState::Permitted, EffectState::Executing, EffectState::Unknown] {
        effect_cmd(
            h,
            Cmd::Mark {
                effect_id: effect_id.clone(),
                to,
                reason: "test".into(),
            },
        )
        .await;
    }
    effect_id
}

fn doc(h: &Handle, id: &str) -> Value {
    h.live()
        .doc(&kordlet_domain::entities::effect::KIND, id)
        .map(|d| d.doc)
        .unwrap()
}

fn probe_frames(hub: &LinkHub, node: &str) -> Vec<Value> {
    hub.after(node, 0)
        .into_iter()
        .filter(|d| d.kind == "probe")
        .map(|d| d.data)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_health_read_back_runs_on_the_named_node_and_a_refusal_is_never_absent() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let mut cfg = config();
    cfg.flags = Flags::from_iter([Flag::EffectReconcile]);
    let h = start(journal, clock, cfg, Extensions::default());
    ok(
        &h,
        cmd(
            "test:set:managed_projects",
            json!({"demo": {"managed": true, "name": "Demo", "environments": {
                "edge": {"health_url": EDGE, "health_from": "node:edge-1"},
                "legacy": {"health_url": LEGACY}}}}),
        ),
    )
    .await;
    // The legacy environment names no origin: v1's, the worker that deployed.
    ok(
        &h,
        cmd(
            "test:step:deploy-9",
            json!({"run_id": "run-9", "stage": "deploy", "status": "completed", "worker_id": "edge-2"}),
        ),
    )
    .await;
    let grant = kordlet_testkit::sut::test_grant();
    let hub = LinkHub::new();
    let probes = Probes::new();
    let mut due = Due::default();
    let t0 = Instant::now();
    hub.beat("edge-1", 1, t0);

    // Where each read runs.
    let forbidden = unknown_effect(&h, "k-403", EDGE, None).await;
    let origin = {
        let live = h.live();
        origin_of(&*live, &h.config().domain, &doc(&h, &forbidden), &health(EDGE))
    };
    assert_eq!(origin, Origin::Node("edge-1".into()));
    let legacy = unknown_effect(&h, "k-legacy", LEGACY, Some("run-9")).await;
    let legacy_origin = {
        let live = h.live();
        origin_of(&*live, &h.config().domain, &doc(&h, &legacy), &health(LEGACY))
    };
    assert_eq!(legacy_origin, Origin::Node("edge-2".into()), "the node that deployed");

    // The first sweep: a probe frame to edge-1 only; edge-2 is not on the link, so its read names it to check from.
    sweep(&h, &grant, &mut due, &probes, Some(&hub), t0).await;
    let sent = probe_frames(&hub, "edge-1");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["effect_id"], json!(forbidden));
    assert_eq!(sent[0]["from"], "node:edge-1");
    assert!(
        probe_frames(&hub, "edge-2").is_empty(),
        "never a node that is not on the link"
    );
    assert_eq!(doc(&h, &forbidden)["state"], "unknown", "waiting for the node");
    let legacy_doc = doc(&h, &legacy);
    assert_eq!(legacy_doc["state"], "unverifiable");
    assert_eq!(legacy_doc["cause"], "address_not_allowlisted");
    assert!(
        legacy_doc["last_observation"]["detail"]
            .as_str()
            .unwrap()
            .contains("check from node:edge-2"),
        "{legacy_doc}"
    );

    // Only edge-1 may answer, once. A 403 is unverifiable with the allowlist cause, never absent.
    let answer = |probe: &Value, observation: Value| json!({"probe_id": probe["probe_id"], "effect_id": probe["effect_id"], "observation": observation});
    let forbidden_answer = answer(&sent[0], json!({"kind": "health", "status": 403, "revision": null}));
    assert!(
        kordlet_controller::probe_svc::answer(&h, &probes, "edge-2", &forbidden_answer)
            .await
            .is_err(),
        "another node's answer is refused"
    );
    assert_eq!(doc(&h, &forbidden)["state"], "unknown");
    kordlet_controller::probe_svc::answer(&h, &probes, "edge-1", &forbidden_answer)
        .await
        .unwrap();
    let d = doc(&h, &forbidden);
    assert_eq!(
        (d["state"].as_str(), d["cause"].as_str()),
        (Some("unverifiable"), Some("address_not_allowlisted"))
    );
    let action = primary_action(&d, &origin).unwrap();
    assert_eq!(action["label"], "Check from node:edge-1");
    assert!(
        kordlet_controller::probe_svc::answer(&h, &probes, "edge-1", &forbidden_answer)
            .await
            .is_err(),
        "answered once"
    );

    // A refused connection on the node: the same, never absent.
    let refused = unknown_effect(&h, "k-refused", EDGE, None).await;
    sweep(&h, &grant, &mut due, &probes, Some(&hub), t0 + Duration::from_secs(1)).await;
    let sent = probe_frames(&hub, "edge-1");
    let probe = sent.iter().find(|p| p["effect_id"] == json!(refused)).unwrap();
    kordlet_controller::probe_svc::answer(
        &h,
        &probes,
        "edge-1",
        &answer(
            probe,
            json!({"kind": "unreachable", "detail": "the connection was refused"}),
        ),
    )
    .await
    .unwrap();
    let d = doc(&h, &refused);
    assert_eq!(
        (d["state"].as_str(), d["cause"].as_str()),
        (Some("unverifiable"), Some("address_not_allowlisted"))
    );

    // A node's refusal of a probe it may not make, and a probe never answered, both end unverifiable naming the node.
    let declined = unknown_effect(&h, "k-declined", EDGE, None).await;
    let silent = unknown_effect(&h, "k-silent", EDGE, None).await;
    let t1 = t0 + Duration::from_secs(2);
    sweep(&h, &grant, &mut due, &probes, Some(&hub), t1).await;
    let sent = probe_frames(&hub, "edge-1");
    let probe = sent.iter().find(|p| p["effect_id"] == json!(declined)).unwrap();
    kordlet_controller::probe_svc::answer(
        &h,
        &probes,
        "edge-1",
        &json!({"probe_id": probe["probe_id"], "effect_id": declined,
            "refused": "this node does not enroll that health address for its own probe"}),
    )
    .await
    .unwrap();
    let d = doc(&h, &declined);
    assert_eq!(d["state"], "unverifiable");
    assert!(
        d["last_observation"]["detail"]
            .as_str()
            .unwrap()
            .contains("node:edge-1 refused the probe")
    );
    hub.beat("edge-1", 1, t1 + ANSWER_WAIT);
    sweep(&h, &grant, &mut due, &probes, Some(&hub), t1 + ANSWER_WAIT).await;
    let d = doc(&h, &silent);
    assert_eq!(d["state"], "unverifiable", "{d}");
    assert!(
        d["last_observation"]["detail"]
            .as_str()
            .unwrap()
            .contains("did not answer")
    );
    for id in [&forbidden, &refused, &legacy, &declined, &silent] {
        assert_ne!(doc(&h, id)["state"], "absent", "a refusal is never proof of absence");
    }
    h.shutdown().await;
}
