//! Model calls on a worker's harness login (`kordlet_controller::model_calls`): the eval channel's ops, the payload
//! kept in the content store and given to the claim only, the consolidator's client, and the usage-limit backoff.

mod p1_14_support;

use std::path::PathBuf;
use std::time::Duration;

use kordlet_controller::startup::Extensions;
use kordlet_controller::{Handle, admin_sock, model_calls};
use kordlet_domain::command::worker;
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_types::model_call::{CAPABILITY, PAYLOAD_FIELD, STEP_FIELD};
use p1_14_support::*;
use serde_json::{Value, json};

async fn eval_call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || kordlet_net::ipc::call(&admin_sock::eval_endpoint(&dir), &req))
        .await
        .unwrap()
        .expect("the eval channel answers")
}

async fn admin_call(dir: PathBuf, req: Value) -> Value {
    tokio::task::spawn_blocking(move || admin_sock::call(&dir, &req))
        .await
        .unwrap()
        .expect("the admin socket answers")
}

/// A controller with `[policy.model_calls]` naming worker-1, and its run directory.
fn controller(data: &std::path::Path, run: &std::path::Path, extra: Value) -> Handle {
    let clock = ManualClock::at(T0);
    let journal = open_journal(data, clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.to_path_buf());
    let mut section = json!({"workers": ["worker-1"], "controller_machine": "ctl-host"});
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        section[k] = v;
    }
    cfg.domain = kordlet_domain::config::Config::from_v1(&json!({"model_calls": section}));
    // Model-call workers attest their user in link beats.
    cfg.flags.set(kordlet_types::Flag::LinkV2, true);
    start(journal, clock, cfg, Extensions::default())
}

async fn as_worker(h: &Handle, cmd: worker::Cmd) -> kordlet_domain::Reply {
    h.submit(Submission::new(Command::Worker(cmd), Actor::new("node:worker-1")))
        .await
        .expect("accepted")
}

/// Registers worker-1, opted in to model calls, on another machine than the controller's.
async fn register(h: &Handle) {
    let body = json!({"id": "worker-1", "machine": "host-b", "harnesses": ["codex"], "projects": [],
        "capacity": 1, "version": "release-a", "capabilities": [CAPABILITY]});
    as_worker(
        h,
        worker::Cmd::Register {
            worker_id: "worker-1".into(),
            body: body.as_object().cloned().unwrap(),
        },
    )
    .await;
    // Its link beat attests the user it runs as (not the controller's) and a host of its own.
    let beat = kordlet_domain::command::link::Cmd::Beat {
        worker_id: "worker-1".into(),
        boot: 1,
        sequence: 1,
        telemetry: json!({"model_calls": {"uid": 4_000_001u64, "boot": "another-host-boot"}}),
        held: Vec::new(),
    };
    h.submit(Submission::new(Command::Link(beat), Actor::new("node:worker-1")))
        .await
        .expect("accepted");
    // The controller records its own user and host at start.
    for _ in 0..200 {
        if h.live()
            .volatile(
                kordlet_domain::model_call::HOST_KIND,
                kordlet_domain::model_call::HOST_ID,
                kordlet_domain::model_call::HOST_FACT,
            )
            .is_some()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the controller recorded its own user");
}

/// worker-1 claims the next job; its claim reply as the claim route sends it (with the payload attached).
async fn claim(h: &Handle) -> Option<Value> {
    let reply = as_worker(
        h,
        worker::Cmd::Claim {
            worker_id: "worker-1".into(),
            interactive: false,
            ticket: None,
        },
    )
    .await;
    let kordlet_domain::Reply::Claim { job } = reply else {
        panic!("{reply:?}")
    };
    let mut job = job?;
    model_calls::attach_payload(h, &mut job).await;
    Some(job)
}

async fn complete(h: &Handle, job: &Value, result: Value) {
    let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result});
    as_worker(
        h,
        worker::Cmd::Complete {
            worker_id: "worker-1".into(),
            body: body.as_object().cloned().unwrap(),
        },
    )
    .await;
}

// The eval channel queues a model call as `eval`: the payload is checked and kept in the content store, the step
// names only its digest, the claim reply carries its exact text, and the eval role reads back its own calls only. A
// repeat under the same key queues nothing; a payload out of bounds is refused before anything is journaled; the
// owner's admin socket does not queue one but shows the caps and what was used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eval_channel_queues_a_model_call_once_and_reads_back_only_its_own() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let h = controller(data.path(), run.path(), json!({}));
    let dir = run.path().to_path_buf();
    let call = json!({"mode": "workspace", "prompt": "Propose from PRIVATE-PROMPT-TEXT",
        "files": {"corpus/dev/c1/case.json": "{\"task\": \"TRACE-TEXT\"}"}, "purpose": "improve",
        "idempotency_key": "improve-1:1"});
    let first = eval_call(dir.clone(), json!({"op": "queue-model-call", "call": call})).await;
    assert_eq!((&first["ok"], &first["new"]), (&json!(true), &json!(true)), "{first}");
    let job_id = first["job_id"].as_str().unwrap().to_string();
    let seq = h.live().last_seq();
    let again = eval_call(dir.clone(), json!({"op": "queue-model-call", "call": call})).await;
    assert_eq!(
        (&again["job_id"], &again["new"]),
        (&first["job_id"], &json!(false)),
        "{again}"
    );
    assert_eq!(h.live().last_seq(), seq, "nothing journaled again");
    let step = h.live().step(&job_id).unwrap().to_v1();
    let text = step.to_string();
    assert!(
        !text.contains("PRIVATE-PROMPT-TEXT") && !text.contains("TRACE-TEXT"),
        "{text}"
    );
    assert_eq!(step[STEP_FIELD]["requester"], "eval");
    let stored = model_calls::payload_text(&h.journal().cas(), &step).unwrap();
    assert!(stored.contains("PRIVATE-PROMPT-TEXT"));
    let read = eval_call(dir.clone(), json!({"op": "model-call-result", "job_id": job_id})).await;
    assert_eq!(
        (&read["status"], &read["finished"]),
        (&json!("queued"), &json!(false)),
        "{read}"
    );
    // Bounds and shape: refused, nothing journaled.
    for bad in [
        json!({"mode": "workspace", "prompt": "x", "files": {"../escape": "x"}, "purpose": "improve"}),
        json!({"mode": "answer", "prompt": "x", "purpose": "consolidate", "files": {}}),
        json!({"mode": "answer", "prompt": "", "purpose": "consolidate"}),
        json!({"mode": "answer", "prompt": "x", "purpose": "consolidate", "shell": "rm -rf /"}),
    ] {
        let refused = eval_call(dir.clone(), json!({"op": "queue-model-call", "call": bad})).await;
        assert_eq!(refused["ok"], false, "{bad}");
    }
    assert_eq!(h.live().last_seq(), seq);
    // The controller's own call is not the eval role's to read.
    let handle = h.clone();
    let rt = tokio::runtime::Handle::current();
    let own = tokio::task::spawn_blocking(move || {
        model_calls::queue(
            &handle,
            &rt,
            kordlet_domain::model_call::CONTROLLER_ACTOR,
            &json!({"mode": "answer", "prompt": "x", "purpose": "consolidate"}),
        )
    })
    .await
    .unwrap();
    assert_eq!(own["ok"], true, "{own}");
    let theirs = eval_call(dir.clone(), json!({"op": "model-call-result", "job_id": own["job_id"]})).await;
    assert_eq!(theirs["ok"], false);
    // The admin socket queues none, and shows the caps.
    let admin = admin_call(dir.clone(), json!({"op": "queue-model-call", "call": call})).await;
    assert_eq!(admin["ok"], false);
    let status = admin_call(dir.clone(), json!({"op": "model-calls"})).await;
    assert_eq!(status["model_calls"]["used"]["hour"], 2, "{status}");
    assert_eq!(status["model_calls"]["caps"]["max_per_hour"], 20);
    // The allowlisted worker's claim carries the exact payload.
    register(&h).await;
    let job = claim(&h).await.expect("the allowlisted worker takes the call");
    assert_eq!(job["id"], job_id.as_str());
    assert_eq!(job[PAYLOAD_FIELD].as_str(), Some(stored.as_str()));
    complete(
        &h,
        &job,
        json!({"ok": true, "summary": "The model call answered (workspace).", "usage": {"input_tokens": 9},
            "data": {"model_call": {"mode": "workspace", "harness": "codex", "cost_basis": "subscription",
                "output": {"action": "finish", "summary": "none"}}}}),
    )
    .await;
    let read = eval_call(dir.clone(), json!({"op": "model-call-result", "job_id": job_id})).await;
    assert_eq!(
        (&read["succeeded"], &read["output"]["action"]),
        (&json!(true), &json!("finish")),
        "{read}"
    );
    assert_eq!(read["usage"]["input_tokens"], 9);
    h.shutdown().await;
}

// The consolidator's model is the model-call route when model calls are set up and no API provider is: its answer is
// one `answer` call an allowlisted worker runs, waited for within a bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn the_consolidator_answers_through_a_model_call() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let h = controller(data.path(), run.path(), json!({}));
    let grant = kordlet_testkit::sut::test_grant();
    let model = kordlet_controller::memory_svc::consolidation_model(&h, &grant, tokio::runtime::Handle::current())
        .expect("model calls answer for the consolidator");
    assert_eq!(model.id(), "model-call/codex");
    // Without the section there is no model, and the reason is the one without a provider.
    let bare_data = tempfile::tempdir().unwrap();
    let bare_run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let mut cfg = config();
    cfg.run_dir = Some(bare_run.path().to_path_buf());
    let bare = start(
        open_journal(bare_data.path(), clock.clone()),
        clock,
        cfg,
        Extensions::default(),
    );
    let none = kordlet_controller::memory_svc::consolidation_model(&bare, &grant, tokio::runtime::Handle::current());
    assert!(none.is_err());
    bare.shutdown().await;
    register(&h).await;
    let client = kordlet_controller::model_calls::ModelCallModel::new(
        h.clone(),
        tokio::runtime::Handle::current(),
        "consolidate",
    )
    .unwrap()
    .with_wait(Duration::from_secs(20), Duration::from_millis(20));
    let asked = tokio::task::spawn_blocking(move || {
        kordlet_memory::consolidate::Model::answer(&client, "Consolidate card-1: OWNER-WORDS")
    });
    let job = loop {
        if let Some(job) = claim(&h).await {
            break job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let payload: Value = serde_json::from_str(job[PAYLOAD_FIELD].as_str().unwrap()).unwrap();
    assert_eq!(payload["mode"], "answer");
    assert!(payload["prompt"].as_str().unwrap().contains("OWNER-WORDS"));
    assert_eq!(payload["schema"], json!({"type": "object"}));
    assert_eq!(job[STEP_FIELD]["requester"], "model_calls");
    complete(
        &h,
        &job,
        json!({"ok": true, "summary": "The model call answered (answer).",
            "data": {"model_call": {"mode": "answer", "output": {"facts": []}}}}),
    )
    .await;
    let answer = asked.await.unwrap().unwrap();
    assert_eq!(answer, json!({"facts": []}));
    h.shutdown().await;
}

// A usage limit the worker reports backs every model call off: the eval channel's next call is refused, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usage_limit_backs_off_the_next_call() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let h = controller(data.path(), run.path(), json!({"backoff_s": 600}));
    let dir = run.path().to_path_buf();
    let call = json!({"mode": "answer", "prompt": "x", "purpose": "improve"});
    let first = eval_call(dir.clone(), json!({"op": "queue-model-call", "call": call})).await;
    assert_eq!(first["ok"], true, "{first}");
    register(&h).await;
    let job = claim(&h).await.unwrap();
    complete(
        &h,
        &job,
        json!({"ok": false, "summary": "The model call failed: usage limit", "error": "agent_failed",
            "data": {"failure": {"category": "quota", "message": "You've hit your usage limit"}}}),
    )
    .await;
    let read = eval_call(
        dir.clone(),
        json!({"op": "model-call-result", "job_id": first["job_id"]}),
    )
    .await;
    assert_eq!(
        (&read["finished"], &read["succeeded"]),
        (&json!(true), &json!(false)),
        "{read}"
    );
    assert_eq!(read["failure"]["category"], "quota");
    let refused = eval_call(dir.clone(), json!({"op": "queue-model-call", "call": call})).await;
    assert_eq!(refused["ok"], false);
    assert!(refused["error"].as_str().unwrap().contains("back off"), "{refused}");
    h.shutdown().await;
}

/// A variant kit of layer L3 with one rubric: its hash and its files as `kit-put` sends them.
fn l3_variant() -> (String, Value) {
    use kordlet_kit::format::{KitFile, KitTree};
    let mut files = serde_json::Map::new();
    files.insert(
        "kit.toml".into(),
        json!(format!(
            "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
            "a".repeat(64)
        )),
    );
    files.insert("review/rubric.md".into(), json!("Check the tests."));
    let mut tree = KitTree::new();
    for (path, text) in &files {
        tree.insert(path.clone(), KitFile::text(text.as_str().unwrap()));
    }
    (kordlet_kit::hash::tree_hash(&tree), Value::Object(files))
}

// MC-02: a replay on a worker's login queued over the eval channel: its hidden material stays in the content store
// as a custody replay's does; the controller names the session's kit itself (the candidate variant on its scope's
// layer over the builtin, by the hash that merge resolves to; none for the builtin kit); a replay of the custody route
// may not name a kit scope; no lease terms reach the step; and before it ran, `replay-result` settles nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_on_a_workers_login_names_its_session_kit_and_keeps_its_case_hidden() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(data.path(), clock.clone());
    let mut cfg = config();
    cfg.run_dir = Some(run.path().to_path_buf());
    cfg.domain = kordlet_domain::config::Config::from_v1(&json!({
        "projects": {"demo": {"allowed_harnesses": ["codex"]}},
        "model_calls": {"workers": ["worker-1"], "controller_machine": "ctl-host"}}));
    let h = start(journal.clone(), clock, cfg, Extensions::default());
    let isolated = kordlet_secrets::custody::CustodyCheck {
        isolation: kordlet_secrets::custody::CustodyIsolation::Isolated,
        reason: None,
    };
    kordlet_controller::release::record_custody(&journal, isolated, kordlet_types::TsUs(T0)).unwrap();
    let dir = run.path().to_path_buf();
    let (variant, files) = l3_variant();
    let put = eval_call(
        dir.clone(),
        json!({"op": "kit-put", "scope": "project:demo", "variant": variant, "files": files}),
    )
    .await;
    assert_eq!(put["ok"], true, "{put}");
    let replay = |kit: &str, key: &str| {
        json!({"project": "demo", "kit_hash": kit, "kit_scope": "project:demo", "replicates": 1,
            "route": "codex-login", "idempotency_key": key,
            "case": {"case_id": "case-hidden-9", "card_id": "card-9", "base_commit": "b".repeat(40),
                "accepted_commit": "d".repeat(40), "brief": "The hidden brief 93.", "base_time_us": 5},
            "oracle": {"files": [], "checks": [{"name": "t", "argv": ["true"]}]},
            "model": {"harness": "codex", "model": "gpt-codex", "effort": "medium"}})
    };
    let queued = eval_call(
        dir.clone(),
        json!({"op": "queue-replay", "replay": replay(&variant, "r:1")}),
    )
    .await;
    assert_eq!(queued["ok"], true, "{queued}");
    let step = h.live().step(queued["job_id"].as_str().unwrap()).unwrap().to_v1();
    let store = kordlet_kit::store::KitStore::new(h.journal().cas());
    let merged = kordlet_kit::layers::resolve_variants(&[(kordlet_kit::format::Layer::L3, variant.clone())], &store)
        .unwrap()
        .hash;
    assert_eq!(
        step["replay_job"]["session_kit"],
        json!({"hash": merged, "layers": [[3, variant]]}),
        "{step}"
    );
    assert!(step.get("replay_terms").is_none());
    let text = step.to_string();
    assert!(
        !text.contains("hidden brief 93") && !text.contains("case-hidden-9"),
        "{text}"
    );
    let hidden = admin_sock::hidden_of(&h.journal().cas(), &step).unwrap();
    assert_eq!(hidden.case["brief"], "The hidden brief 93.");

    // The builtin kit needs no session kit; a custody replay's arm gets its session kit the same way; a scope no card of
    // the replay's project runs on is refused; the controller names the session kit itself.
    let builtin = kordlet_kit::Kit::load_embedded().hash();
    let plain = eval_call(
        dir.clone(),
        json!({"op": "queue-replay", "replay": replay(&builtin, "r:2")}),
    )
    .await;
    let step = h.live().step(plain["job_id"].as_str().unwrap()).unwrap().to_v1();
    assert_eq!(step["replay_job"]["session_kit"], Value::Null, "{step}");
    let mut custody = replay(&builtin, "r:3");
    custody.as_object_mut().unwrap().remove("route");
    custody["model"] = json!({"wire": "openai", "model": "m", "max_tokens": 10, "turn_timeout_s": 60});
    custody["terms"] = json!({"provider": "p", "models": ["m"], "spend_cap_usd": 1.0});
    custody["kit_hash"] = json!(variant);
    let custodial = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": custody})).await;
    assert_eq!(custodial["ok"], true, "{custodial}");
    let step = h.live().step(custodial["job_id"].as_str().unwrap()).unwrap().to_v1();
    assert_eq!(step["replay_job"]["session_kit"]["hash"], json!(merged), "{step}");
    let mut elsewhere = replay(&variant, "r:6");
    elsewhere["kit_scope"] = json!("executor:claude");
    let refused = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": elsewhere})).await;
    assert_eq!(refused["ok"], false, "{refused}");
    let mut forged = replay(&builtin, "r:4");
    forged["session_kit"] = json!({"hash": "e".repeat(64), "layer": 3});
    let refused = eval_call(dir.clone(), json!({"op": "queue-replay", "replay": forged})).await;
    assert_eq!(refused["ok"], false, "{refused}");
    let unheld = eval_call(
        dir.clone(),
        json!({"op": "queue-replay", "replay": replay(&"f".repeat(64), "r:5")}),
    )
    .await;
    assert_eq!(unheld["ok"], false, "a kit the controller does not hold: {unheld}");
    let read = eval_call(dir.clone(), json!({"op": "replay-result", "job_id": queued["job_id"]})).await;
    assert_eq!(
        (&read["status"], &read["settled"]),
        (&json!("queued"), &Value::Null),
        "{read}"
    );
    h.shutdown().await;
}

// MODEL-CALLS-SERVICE-01: the service that records the controller's own user at start has nothing more to do after
// that, yet a service task that ends leaves the controller in the degraded mode `service_stopped`. A controller with
// model calls set up stays out of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recording_the_controllers_user_leaves_the_controller_undegraded() {
    let data = tempfile::tempdir().unwrap();
    let run = tempfile::tempdir().unwrap();
    let h = controller(data.path(), run.path(), json!({}));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let degraded: Vec<String> = h.live().degraded().into_iter().map(|d| d.mode.to_string()).collect();
    assert!(
        !degraded
            .iter()
            .any(|m| m == kordlet_controller::startup::SERVICE_FAILED),
        "{degraded:?}"
    );
}
