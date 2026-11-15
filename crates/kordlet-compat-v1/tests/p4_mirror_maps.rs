//! The mirror maps of `ActiveTimeBudget` (P4-02), `LinkV2` (P4-09), `QuotaDispatch` (P5-02), `PlanDedupe` (P4-12) and
//! `WorkflowTemplates` (P8-04), the exact `MemoryBriefs` (P6-02), and the steps `RoleRouting` (P5-07) routes: the
//! flagged state is built in a view, the map's handback events are applied, and v1's own controller code carries on
//! from the rows (`p4_mirror_maps_v1.py`).

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use kordlet_compat_v1::mirror::MirrorMap;
use kordlet_compat_v1::mirror_map::{budget, dedupe, link, quota, templates};
use kordlet_compat_v1::shadow::NoPrompts;
use kordlet_domain::config::Config;
use kordlet_domain::engine::Ctx;
use kordlet_domain::entities::run::Run;
use kordlet_domain::entities::step::Step;
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::view::MemView;
use kordlet_types::{EntityDoc, Flags, TsUs};
use serde_json::{Value, json};

const NOW: i64 = 1_767_225_600;

struct Zero;

impl kordlet_types::Entropy for Zero {
    fn fill(&mut self, buf: &mut [u8]) {
        buf.fill(0);
    }
}

/// Applies a map's handback events to the view and returns the v1 rows of runs, jobs and workers through its `to_v1`.
fn hand_back(view: &mut MemView, map: &dyn MirrorMap, now: TsUs) -> Value {
    let events = {
        let (config, flags) = (Config::default(), Flags::none());
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &*view,
            now,
            config: &config,
            flags: &flags,
            prompts: &NoPrompts,
            entropy: &mut entropy,
        };
        map.at_handback(&mut ctx)
    };
    view.apply_events(&events);
    rows(view, Some(map))
}

/// The v1 rows of the view, through a map's `to_v1` when one is given.
fn rows(view: &MemView, map: Option<&dyn MirrorMap>) -> Value {
    let mut out = json!({"runs": [], "jobs": [], "workers": []});
    let mut push = |table: &str, mut row: Value| {
        if let Some(map) = map {
            map.to_v1(view, &mut row);
        }
        out[table].as_array_mut().unwrap().push(row);
    };
    for kind in [
        kordlet_domain::entities::run::KIND,
        kordlet_domain::entities::step::KIND,
        kordlet_domain::entities::worker::KIND,
    ] {
        for doc in view.docs_of(&kind) {
            let table = match kind.as_str() {
                "run" => "runs",
                "step" => "jobs",
                _ => "workers",
            };
            push(table, doc.doc.clone());
        }
    }
    out
}

/// Runs v1's controller on the rows and answers the ops in order.
fn v1(config: Value, rows: &Value, now: i64, ops: Value) -> Vec<Value> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("p4_mirror_maps_v1.py");
    let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let mut child = Command::new(python)
        .arg(script)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run python3");
    let request = json!({"config": config, "rows": rows, "now": now, "ops": ops});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "v1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(out.stdout.trim_ascii()).expect("v1 prints JSON");
    answer["results"].as_array().cloned().unwrap()
}

fn projects() -> Value {
    json!({"projects": {"demo": {}}})
}

fn worker(id: &str, capacity: i64) -> Worker {
    Worker::from_v1(
        &json!({"id": id, "machine": id, "harnesses": ["claude"], "projects": ["demo"],
        "capacity": capacity, "last_seen": NOW as f64, "registered_at": "2026-01-01T00:00:00+00:00"}),
    )
    .unwrap()
}

fn job(id: &str, run_id: &str, status: &str, extra: Value) -> Step {
    let mut doc = json!({"id": id, "run_id": run_id, "project": "demo", "stage": "implement", "title": "Do it",
        "prompt": "p", "harness": "claude", "status": status, "depends_on": [], "attempt": 0, "max_attempts": 3,
        "created_at": "2026-01-01T00:00:00+00:00"});
    for (k, v) in extra.as_object().unwrap() {
        doc[k] = v.clone();
    }
    Step::from_v1(&doc).unwrap()
}

fn run(id: &str, status: &str, created_at: &str) -> Run {
    Run::from_v1(
        &json!({"id": id, "project": "demo", "idea": "Add a feature", "source": "owner", "status": status,
        "summary": "", "cycle": 1, "created_at": created_at, "updated_at": created_at}),
    )
    .unwrap()
}

#[test]
fn a_run_on_the_active_time_budget_is_retryable_in_v1_after_the_handback() {
    // Created 100 hours ago and active for less than 72: v2 retries its failures, v1 counting wall-clock would stop.
    let mut view = MemView::new();
    view.put(&run("run-1", "implementing", "2025-12-27T20:00:00+00:00"));
    view.put(&job(
        "job-1",
        "run-1",
        "failed",
        json!({"attempt": 1, "cycle": 1, "result": {"ok": false, "error": "agent_failed",
            "data": {"failure": {"category": "network", "reason": "network", "message": "stream disconnected"}}}}),
    ));
    let ops = json!([{"op": "recovery", "run": "run-1", "job": "job-1"}]);
    let before = v1(projects(), &rows(&view, None), NOW, ops.clone());
    assert_eq!(before[0]["reason"], "elapsed_budget_exhausted", "{before:?}");

    let rows = hand_back(&mut view, &budget::Map, TsUs::from_secs(NOW));
    assert_eq!(rows["runs"][0]["recovery_clock_at"], json!(NOW as f64));
    let after = v1(projects(), &rows, NOW + 3600, ops);
    assert_ne!(after[0]["action"], "stop", "{after:?}");
    assert_ne!(after[0]["reason"], "elapsed_budget_exhausted");
}

#[test]
fn a_worker_holding_three_attempts_keeps_each_lease_over_v1_heartbeats_and_drains_to_one() {
    let mut view = MemView::new();
    view.put(&worker("rust-1", 4));
    view.volatile.insert(
        (
            kordlet_domain::command::link::LINK.as_str().into(),
            "rust-1".into(),
            "beat".into(),
        ),
        json!({"boot": 3, "sequence": 41, "at": NOW * 1_000_000}),
    );
    // The mirror restores each live lease's plaintext token and deadline (`mirror::build`); here they are in place.
    for i in 1..=3 {
        let id = format!("run-{i}");
        view.put(&run(&id, "implementing", "2026-01-01T00:00:00+00:00"));
        view.put(&job(
            &format!("job-{i}"),
            &id,
            "running",
            json!({"attempt": 1, "worker_id": "rust-1", "machine": "rust-1", "lease_token": format!("token-{i}-0123456789abcdef"),
                "lease_until": (NOW + 30) as f64, "started_at": "2026-01-01T00:00:00+00:00"}),
        ));
    }
    view.put(&run("run-q", "implementing", "2026-01-01T00:00:00+00:00"));
    view.put(&job("job-q", "run-q", "queued", json!({})));

    // Without the mapping v1 would hand the draining worker a fourth job.
    let unmapped = v1(
        projects(),
        &rows(&view, None),
        NOW,
        json!([{"op": "eligible", "job": "job-q"}]),
    );
    assert_eq!(unmapped[0], json!(["rust-1"]));

    let rows = hand_back(&mut view, &link::Map, TsUs::from_secs(NOW));
    assert_eq!(rows["workers"][0]["capacity"], json!(1));
    let beat = |i: u32| json!({"op": "heartbeat", "worker": "rust-1", "job": format!("job-{i}"), "token": format!("token-{i}-0123456789abcdef")});
    let mut ops = vec![beat(1), beat(2), beat(3), json!({"op": "advance", "to": NOW + 60})];
    // Past every lease's original deadline, the heartbeats of each attempt keep it alive.
    ops.extend([beat(1), beat(2), beat(3), json!({"op": "eligible", "job": "job-q"})]);
    ops.extend([
        json!({"op": "finish", "job": "job-1"}),
        json!({"op": "finish", "job": "job-2"}),
        json!({"op": "eligible", "job": "job-q"}),
        beat(3),
        json!({"op": "finish", "job": "job-3"}),
        json!({"op": "eligible", "job": "job-q"}),
    ]);
    let r = v1(projects(), &rows, NOW, Value::Array(ops));
    for (i, at) in [
        (0, NOW),
        (1, NOW),
        (2, NOW),
        (4, NOW + 60),
        (5, NOW + 60),
        (6, NOW + 60),
    ] {
        assert_eq!(r[i]["ok"], json!(true), "heartbeat {i}: {:?}", r[i]);
        assert_eq!(r[i]["lease_until"], json!((at + 90) as f64), "heartbeat {i}");
        assert_eq!(r[i]["cancelled"], json!(false));
    }
    assert_eq!(r[7], json!([]), "no new work while it holds three");
    assert_eq!(r[10], json!([]), "none while it holds one");
    assert_eq!(
        r[11]["lease_until"],
        json!((NOW + 60 + 90) as f64),
        "the last attempt is still alive"
    );
    assert_eq!(r[13], json!(["rust-1"]), "capacity 1 from there");
}

#[test]
fn a_quota_wait_reaches_v1_as_a_queued_job_it_dispatches_only_after_the_reset() {
    let mut view = MemView::new();
    view.put(&worker("w1", 1));
    view.put_doc(EntityDoc {
        kind: kordlet_domain::entities::account::KIND,
        id: "max".into(),
        rev: 1,
        status: None,
        doc: json!({"id": "max", "harness": "claude", "owner_reserve_pct": 15.0, "bindings": ["w1"],
            "windows": {"five_hour": {"utilization_pct": 97.0, "reset_at": NOW + 1800, "reservations": {}}}}),
    });
    view.put(&run("run-1", "implementing", "2026-01-01T00:00:00+00:00"));
    view.put(&job("job-1", "run-1", "queued", json!({})));

    let rows = hand_back(&mut view, &quota::Map, TsUs::from_secs(NOW));
    let job = &rows["jobs"][0];
    assert_eq!(job["status"], "queued");
    assert_eq!(job[quota::NOT_BEFORE], json!((NOW + 1800) as f64));
    let r = v1(
        projects(),
        &rows,
        NOW,
        json!([
            {"op": "claim", "worker": "w1"},
            {"op": "advance", "to": NOW + 1801},
            {"op": "claim", "worker": "w1"},
            {"op": "claim", "worker": "w1"},
            {"op": "job", "job": "job-1"},
        ]),
    );
    assert_eq!(r[0], Value::Null, "v1 holds the job until the reset: {r:?}");
    // v1 routes once (the router answers on the next claim) and then dispatches the job, spending no retry.
    assert!(r[2] == json!("job-1") || r[3] == json!("job-1"), "{r:?}");
    assert_eq!(r[4]["status"], "running");
    assert_eq!(r[4]["attempt"], json!(1));
}

fn card(id: &str, lane: &str, autopilot: bool) -> Value {
    json!({"id": id, "project": "demo", "title": "Add CSV export to reports", "description": "Add CSV export to reports",
        "lane": lane, "assignee": {"harness": "claude"}, "target_branch": null, "assignment_explicit": false,
        "completion_action": "merge", "autopilot": autopilot, "ci_autofix": true, "run_id": null, "revision": 0,
        "created_at": "2026-01-01T00:00:00+00:00", "updated_at": "2026-01-01T00:00:00+00:00",
        "dedupe": {"kind": "plan.dedupe", "checked_head": "abc1234", "overlaps": [{"card_id": "card-0"}],
            "verdict": "hold", "owner_actions": ["start_anyway", "discard"]}})
}

#[test]
fn a_card_held_as_a_likely_duplicate_reaches_v1_as_a_backlog_card_that_waits_for_the_owner() {
    let held = card("card-1", dedupe::HELD, true);
    let ops = json!([{"op": "card", "card": "card-1"}]);
    // Unmapped, v1 draws the autopilot card without a run as queued, and its board tick would start the duplicate.
    let before = v1(projects(), &json!({"board_cards": [held.clone()]}), NOW, ops.clone());
    assert_eq!(before[0]["queued_for_auto"], json!(true), "{before:?}");

    let mut row = json!({"id": "card-1", "project": "demo", "data": held});
    dedupe::Map.to_v1(&MemView::new(), &mut row);
    assert_eq!(
        row["data"]["dedupe"]["verdict"], "hold",
        "the evidence stays on the card"
    );
    let after = v1(projects(), &json!({"board_cards": [row["data"].clone()]}), NOW, ops);
    assert_eq!(after[0]["lane"], "backlog", "{after:?}");
    assert_eq!(after[0]["status"], "idle");
    assert_eq!(
        after[0]["queued_for_auto"],
        json!(false),
        "v1 does not start it on its own"
    );
    assert_eq!(
        after[0]["available_transitions"],
        json!(["plan"]),
        "the owner can start it anyway"
    );
}

#[test]
fn a_run_on_another_workflow_template_is_parked_in_v1_and_its_queued_job_is_not_dispatched() {
    let mut view = MemView::new();
    view.put(&worker("w1", 1));
    let mut doc = run("run-1", "running", "2026-01-01T00:00:00+00:00").to_v1();
    doc[templates::TEMPLATE] = json!("ops-change");
    view.put(&Run::from_v1(&doc).unwrap());
    view.put(&job("job-1", "run-1", "queued", json!({})));
    view.put(&run("run-2", "implementing", "2026-01-01T00:00:00+00:00"));
    let ops = json!([{"op": "claim", "worker": "w1"}, {"op": "claim", "worker": "w1"}, {"op": "run", "run": "run-1"}]);
    // Unmapped, v1 hands the template's phase to a worker as if it were a code-change stage.
    let before = v1(projects(), &rows(&view, None), NOW, ops.clone());
    assert!(before[0] == json!("job-1") || before[1] == json!("job-1"), "{before:?}");

    let rows = hand_back(&mut view, &templates::Map, TsUs::from_secs(NOW));
    let after = v1(projects(), &rows, NOW, ops);
    assert_eq!((&after[0], &after[1]), (&Value::Null, &Value::Null), "{after:?}");
    assert_eq!(after[2]["status"], "blocked");
    assert_eq!(
        after[2]["template"], "ops-change",
        "the template stays for the next flip"
    );
    assert!(after[2]["summary"].as_str().unwrap().contains("ops-change"));
    let parity = rows["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "run-2")
        .unwrap();
    assert_eq!(parity["status"], "implementing", "a code-change run is a v1 run");
}

#[test]
fn a_job_carrying_a_memory_brief_is_one_v1_claims_like_any_other() {
    // `MemoryBriefs` is exact: the brief rides on the claim reply only, and even a row that carried one would not
    // change what v1 does with it.
    let mut view = MemView::new();
    view.put(&worker("w1", 1));
    view.put(&run("run-1", "implementing", "2026-01-01T00:00:00+00:00"));
    let brief = json!({"retrieval_id": "R-0123456789ab", "text": "Kordlet memory R-0123456789ab: the demo builds."});
    view.put(&job("job-1", "run-1", "queued", json!({"memory": brief})));
    let ops = json!([{"op": "claim", "worker": "w1"}, {"op": "claim", "worker": "w1"}, {"op": "job", "job": "job-1"}]);
    let r = v1(projects(), &rows(&view, None), NOW, ops);
    assert!(r[0] == json!("job-1") || r[1] == json!("job-1"), "{r:?}");
    assert_eq!(r[2]["status"], "running");
    assert_eq!(r[2]["attempt"], json!(1));
}

#[test]
fn a_job_routed_by_role_routing_is_one_v1_claims_like_any_other() {
    // A step `RoleRouting` routed carries a harness v1 allows and a `role_route` record v1 never reads (the card's
    // assignee is what the handback maps, `mirror_map::routing`).
    let mut view = MemView::new();
    view.put(&worker("w1", 1));
    view.put(&run("run-1", "implementing", "2026-01-01T00:00:00+00:00"));
    let record = json!({"role": "lead", "pinned": false, "explored": false, "draw": 0.5, "v1_harness": "codex",
        "harness": "claude", "decision": {"candidates": [
            {"id": "claude", "executor": "claude", "provider": "claude-code", "model": "unknown", "account": "unknown",
             "node": "unknown"},
            {"id": "codex", "executor": "codex", "provider": "codex", "model": "unknown", "account": "unknown",
             "node": "unknown"}],
        "propensities": [0.975, 0.025], "chosen": 0, "policy_version": "builtin-1"}});
    view.put(&job("job-1", "run-1", "queued", json!({ "role_route": record })));
    let ops = json!([{"op": "claim", "worker": "w1"}, {"op": "claim", "worker": "w1"}, {"op": "job", "job": "job-1"}]);
    let r = v1(projects(), &rows(&view, None), NOW, ops);
    assert!(r[0] == json!("job-1") || r[1] == json!("job-1"), "{r:?}");
    assert_eq!(
        (r[2]["status"].as_str(), r[2]["harness"].as_str()),
        (Some("running"), Some("claude"))
    );
}
