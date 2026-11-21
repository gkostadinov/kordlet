//! P4-03: the node-side health probe. A health read-back runs where the environment's `health_from` says: a probe
//! frame to the named node, answered only by that node, for the probe nonce it was sent and the address it asked. A
//! 403 or a refused connection is `unverifiable` with the allowlist cause; a node that cannot be asked, a node that
//! refuses and an origin that cannot be resolved are skipped reads until the schedule's last, then `node_unreachable`,
//! `probe_refused` or `origin_unresolved`; only the old revision answering 2xx is `absent`.

mod p1_14_support;

use std::time::{Duration, Instant};

use kordlet_controller::link_svc::LinkHub;
use kordlet_controller::probe_svc::{ANSWER_WAIT, Due, Origin, Probes, answer, origin_of, primary_action, sweep};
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
const NOWHERE: &str = "https://nowhere.example.com/health";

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

fn state_and_cause(h: &Handle, id: &str) -> (String, Option<String>) {
    let d = doc(h, id);
    (
        d["state"].as_str().unwrap_or_default().to_string(),
        d["cause"].as_str().map(str::to_string),
    )
}

/// The probe frames sent to `node`, by effect.
fn probe_for(hub: &LinkHub, node: &str, effect_id: &str) -> Option<Value> {
    hub.after(node, 0)
        .into_iter()
        .rev()
        .find(|d| d.kind == "probe" && d.data["effect_id"] == json!(effect_id))
        .map(|d| d.data)
}

/// A node's answer to `probe`, echoing what it was asked.
fn reply(probe: &Value, observation: Value) -> Value {
    json!({"probe_id": probe["probe_id"], "effect_id": probe["effect_id"], "url": probe["expect"]["url"],
        "revision_field": probe["revision_field"], "observation": observation})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_health_read_back_runs_on_the_named_node_and_only_the_old_revision_is_absent() {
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
                "edge": {"health_url": EDGE, "health_from": "node:edge-1", "health_commit_field": "revision"},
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
    let at = |s: u64| t0 + Duration::from_secs(s);
    // The controller's clock the schedule is kept in, moving with real time here.
    let ts = |s: u64| kordlet_types::TsUs(1_700_000_000_000_000 + i64::try_from(s).unwrap() * 1_000_000);
    hub.beat("edge-1", 1, t0);

    let forbidden = unknown_effect(&h, "k-403", EDGE, None).await;
    let refused = unknown_effect(&h, "k-refused", EDGE, None).await;
    let old = unknown_effect(&h, "k-old", EDGE, None).await;
    let declined = unknown_effect(&h, "k-declined", EDGE, None).await;
    let silent = unknown_effect(&h, "k-silent", EDGE, None).await;
    let legacy = unknown_effect(&h, "k-legacy", LEGACY, Some("run-9")).await;
    let nowhere = unknown_effect(&h, "k-nowhere", NOWHERE, None).await;
    let origin = |id: &str, url: &str| {
        let live = h.live();
        origin_of(&*live, &h.config().domain, &doc(&h, id), &health(url))
    };
    assert_eq!(origin(&forbidden, EDGE), Origin::Node("edge-1".into()));
    assert_eq!(
        origin(&legacy, LEGACY),
        Origin::Node("edge-2".into()),
        "the node that deployed"
    );
    assert!(matches!(origin(&nowhere, NOWHERE), Origin::Unresolved(_)));

    // The first read: one probe per effect down edge-1's link, with the enrolled revision field; edge-2 is not on
    // the link, so its read is skipped and the effect stays uncertain.
    sweep(&h, &grant, &mut due, &probes, Some(&hub), at(0), ts(0)).await;
    for id in [&forbidden, &refused, &old, &declined, &silent] {
        let probe = probe_for(&hub, "edge-1", id).expect("a probe down edge-1's link");
        assert_eq!(probe["from"], "node:edge-1");
        assert_eq!(probe["revision_field"], "revision");
    }
    assert!(
        hub.after("edge-2", 0).is_empty(),
        "never a node that is not on the link"
    );
    for id in [&legacy, &nowhere] {
        assert_eq!(state_and_cause(&h, id).0, "unknown", "a skipped read, not a verdict");
    }

    // Only edge-1 may answer, once, with the nonce it was sent and the address it was asked.
    let probe = probe_for(&hub, "edge-1", &forbidden).unwrap();
    let forbidden_reply = reply(&probe, json!({"kind": "health", "status": 403, "revision": null}));
    assert!(
        answer(&h, &probes, "edge-2", &forbidden_reply).await.is_err(),
        "another node"
    );
    let mut stale = forbidden_reply.clone();
    stale["probe_id"] = json!("probe-1");
    assert!(
        answer(&h, &probes, "edge-1", &stale).await.is_err(),
        "an id this controller never issued"
    );
    let mut elsewhere = forbidden_reply.clone();
    elsewhere["url"] = json!("https://elsewhere.example.com/health");
    assert!(
        answer(&h, &probes, "edge-1", &elsewhere).await.is_err(),
        "another address"
    );
    assert!(
        answer(&h, &Probes::new(), "edge-1", &forbidden_reply).await.is_err(),
        "a controller restarted since the probe was sent knows no such probe"
    );
    assert_eq!(state_and_cause(&h, &forbidden).0, "unknown");
    answer(&h, &probes, "edge-1", &forbidden_reply).await.unwrap();
    assert_eq!(
        state_and_cause(&h, &forbidden),
        ("unverifiable".into(), Some("address_not_allowlisted".into()))
    );
    let action = primary_action(&doc(&h, &forbidden), &Origin::Node("edge-1".into())).unwrap();
    assert_eq!(action["label"], "Check from node:edge-1");
    assert!(
        answer(&h, &probes, "edge-1", &forbidden_reply).await.is_err(),
        "answered once"
    );

    // A refused connection on the node: the same allowlist cause, never absent.
    let probe = probe_for(&hub, "edge-1", &refused).unwrap();
    answer(
        &h,
        &probes,
        "edge-1",
        &reply(
            &probe,
            json!({"kind": "unreachable", "detail": "the connection was refused"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        state_and_cause(&h, &refused),
        ("unverifiable".into(), Some("address_not_allowlisted".into()))
    );

    // The old revision answering 2xx is proof the deploy did not land: absent, which permits a new key.
    let probe = probe_for(&hub, "edge-1", &old).unwrap();
    answer(
        &h,
        &probes,
        "edge-1",
        &reply(
            &probe,
            json!({"kind": "health", "status": 200, "revision": "a".repeat(40)}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(state_and_cause(&h, &old).0, "absent");

    // The node refuses a probe it may not make: nothing is learned of the address, and its configuration may be
    // fixed before the next read, so the read is skipped.
    let refuse = |probe: &Value| {
        json!({"probe_id": probe["probe_id"], "effect_id": probe["effect_id"],
            "refused": "this node does not enroll that health address for its own probe"})
    };
    let probe = probe_for(&hub, "edge-1", &declined).unwrap();
    answer(&h, &probes, "edge-1", &refuse(&probe)).await.unwrap();
    assert_eq!(
        state_and_cause(&h, &declined).0,
        "unknown",
        "a refusal is a skipped read"
    );
    let mut refused_id = probe["probe_id"].clone();

    // An unanswered probe lapses as a skipped read; the schedule goes on, a new probe goes out, and an answer to the
    // lapsed one is refused. edge-2 is still off the link.
    let lapsed = probe_for(&hub, "edge-1", &silent).unwrap();
    hub.beat("edge-1", 1, at(ANSWER_WAIT.as_secs()));
    sweep(
        &h,
        &grant,
        &mut due,
        &probes,
        Some(&hub),
        at(ANSWER_WAIT.as_secs()),
        ts(ANSWER_WAIT.as_secs()),
    )
    .await;
    assert_eq!(state_and_cause(&h, &silent).0, "unknown", "a link blip ends nothing");
    assert_eq!(state_and_cause(&h, &legacy).0, "unknown");
    let renewed = probe_for(&hub, "edge-1", &silent).unwrap();
    assert_ne!(
        renewed["probe_id"], lapsed["probe_id"],
        "the next read sends a new probe"
    );
    assert!(
        answer(
            &h,
            &probes,
            "edge-1",
            &reply(
                &lapsed,
                json!({"kind": "health", "status": 200, "revision": "a".repeat(40)})
            )
        )
        .await
        .is_err(),
        "an answer after its probe lapsed"
    );
    // The service sweeps every ten seconds through the schedule: edge-1 answers none of the later probes either, and
    // edge-2 stays off the link, edge-1 refuses every probe of `declined`, and `nowhere` has no origin. At the last
    // read each ends with the cause that says what to fix.
    for s in (ANSWER_WAIT.as_secs() + 10..=600 + 2 * ANSWER_WAIT.as_secs()).step_by(10) {
        hub.beat("edge-1", 1, at(s));
        sweep(&h, &grant, &mut due, &probes, Some(&hub), at(s), ts(s)).await;
        let probe = probe_for(&hub, "edge-1", &declined).unwrap();
        if probe["probe_id"] != refused_id {
            answer(&h, &probes, "edge-1", &refuse(&probe)).await.unwrap();
            refused_id = probe["probe_id"].clone();
        }
        if s < 600 {
            for id in [&silent, &declined, &nowhere, &legacy] {
                assert_eq!(
                    state_and_cause(&h, id).0,
                    "unknown",
                    "skipped reads until the last ({s} s)"
                );
            }
        }
    }
    assert_eq!(
        state_and_cause(&h, &declined),
        ("unverifiable".into(), Some("probe_refused".into()))
    );
    let action = primary_action(&doc(&h, &declined), &Origin::Node("edge-1".into())).unwrap();
    assert_eq!(action["id"], "enroll_on_node");
    assert_eq!(
        state_and_cause(&h, &nowhere),
        ("unverifiable".into(), Some("origin_unresolved".into()))
    );
    let action = primary_action(&doc(&h, &nowhere), &origin(&nowhere, NOWHERE)).unwrap();
    assert_eq!(action["id"], "set_health_from");
    assert_eq!(action["why"], "no enrolled environment has this health address");
    for id in [&silent, &legacy] {
        assert_eq!(
            state_and_cause(&h, id),
            ("unverifiable".into(), Some("node_unreachable".into())),
            "{id}"
        );
    }
    let action = primary_action(&doc(&h, &legacy), &Origin::Node("edge-2".into())).unwrap();
    assert_eq!(action["id"], "reconnect_node");
    for id in [&forbidden, &refused, &legacy, &declined, &silent, &nowhere] {
        assert_ne!(
            state_and_cause(&h, id).0,
            "absent",
            "a refusal is never proof of absence"
        );
    }
    h.shutdown().await;
}
