//! Prompt parity: whole runs through the real engine with the built-in L0 kit, against the same runs through v1.
//!
//! Each scenario is one project, one idea and the results a worker reports per stage. The oracle runs it through
//! v1's own `Controller` (submit, register, claim, complete, on a throwaway data directory) and captures every step's
//! prompt; the Rust side runs it through `kordlet_domain::decide` over an in-memory view, with the kit rendering
//! the prompts from the variables the domain builds. Every prompt must be byte-equal, step by step.
//!
//! The scenarios reach `PlanBrief` (single-step and parallel wording), `ImplementTask`, `ReviewBrief` (the first
//! round and a repair round that carries the earlier review), v1's repair-task prompt of the failure routing, and
//! the repair the recovery engine queues for a review rejection. The other keys (`EvidenceAnswer`,
//! `BrainstormRound`, `CombineParallel`, `DestinationUpdate`, `CiRepair`) build prompts from records that hold ids
//! and timestamps (question evidence, linked CI and destination tasks, brainstorm conversations), which differ
//! between two runs; their builders are pinned against v1's text by the tests of the packages that own them.
//!
//! The oracle's clock starts at the real time, because v1 stamps documents with `datetime.now()`, which a patched
//! `time.time` does not move, and its recovery budgets compare the two.

use std::io::Write;
use std::process::{Command as Process, Stdio};

use kordlet_domain::command::{run as run_cmd, worker as worker_cmd};
use kordlet_domain::config::Config;
use kordlet_domain::engine::{Decision, LeaseOp};
use kordlet_domain::view::MemView;
use kordlet_domain::{Actor, Command, Ctx, Rejection, Reply, Submission, View};
use kordlet_kit::Kit;
use kordlet_types::{Entropy, Flags, TsUs};
use serde_json::{Map, Value, json};

const BASE: &str = "1111111111111111111111111111111111111111";
const START_S: i64 = 1_800_000_000;
const STEP_S: i64 = 20;

/// The v1 side: one JSON spec on standard input, every scenario's `[{stage, prompt}]` on standard output.
const ORACLE: &str = r#"
import json, sys, tempfile, time
from pathlib import Path
sys.path.insert(0, str(Path(sys.argv[1]).resolve()))
from swarmhub import controller

spec = json.loads(sys.stdin.read())
out = []
real_time = time.time
for scenario in spec["scenarios"]:
    # v1 stamps documents with datetime.now(), which this clock does not move, so it starts at the real time.
    clock = [real_time()]
    time.time = lambda: clock[0]
    try:
        with tempfile.TemporaryDirectory() as directory:
            c = controller.Controller({"data_dir": directory, "projects": {"demo": scenario["project"]}}, router=object())
            try:
                c.register_worker({"id": "worker-1", "machine": "worker-1", "harnesses": ["codex", "claude"],
                                   "projects": ["demo"], "capacity": 1}, "worker-1")
                run = c.submit({"project": "demo", "idea": scenario["idea"], "idempotency_key": "parity"})
                seen = {}
                idle = 0
                while idle < 3:
                    clock[0] += spec["step"]
                    job = c.claim("worker-1")["job"]
                    if not job:
                        idle += 1
                        continue
                    idle = 0
                    stage = job["stage"]
                    index = seen.get(stage, 0)
                    seen[stage] = index + 1
                    results = scenario["results"][stage]
                    result = results[min(index, len(results) - 1)]
                    c.complete("worker-1", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})
                out.append([{"stage": j["stage"], "prompt": j["prompt"]} for j in c.store.all("jobs", run["id"])])
            finally:
                c.store.close()
    finally:
        time.time = real_time
print(json.dumps(out))
"#;

struct Counter(u64);

impl Entropy for Counter {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (self.0 >> 33) as u8;
        }
    }
}

/// The Rust side: the real engine over an in-memory view, committing as the writer does.
struct Driver {
    view: MemView,
    config: Config,
    now: TsUs,
    entropy: Counter,
    kit: Kit,
}

impl Driver {
    fn new(project: &Value) -> Driver {
        Driver {
            view: MemView::new(),
            config: Config::from_v1(&json!({"projects": {"demo": project}})),
            now: TsUs::from_secs(START_S),
            entropy: Counter(7),
            kit: Kit::load_embedded(),
        }
    }

    fn decide(&mut self, command: Command, actor: &str) -> Result<Reply, Rejection> {
        let flags = Flags::none();
        let decision: Decision = {
            let mut ctx = Ctx {
                view: &self.view,
                now: self.now,
                config: &self.config,
                flags: &flags,
                prompts: &self.kit,
                entropy: &mut self.entropy,
            };
            kordlet_domain::decide(&mut ctx, Submission::new(command, Actor::new(actor)))?
        };
        self.view.apply_events(&decision.events);
        for op in decision.leases {
            match op {
                LeaseOp::Put(lease) => {
                    self.view.leases.insert(lease.step.clone(), lease);
                }
                LeaseOp::Renew {
                    step,
                    lease_until_us,
                    last_beat_us,
                    ..
                } => {
                    if let Some(lease) = self.view.leases.get_mut(&step) {
                        lease.lease_until_us = lease_until_us;
                        lease.last_beat_us = last_beat_us;
                    }
                }
                LeaseOp::Drop { step, .. } => {
                    self.view.leases.remove(&step);
                }
                LeaseOp::Seen { worker, at, .. } => {
                    self.view.seen.insert(worker, at);
                }
            }
        }
        for op in decision.volatile {
            let key = (op.kind.as_str().to_string(), op.id.clone(), op.key.clone());
            match op.value {
                Some(value) => {
                    self.view.volatile.insert(key, value);
                }
                None => {
                    self.view.volatile.remove(&key);
                }
            }
        }
        if let Some(idem) = decision.idem {
            self.view.idem.insert((idem.scope, idem.key), idem.receipt);
        }
        Ok(decision.reply)
    }

    fn worker(&mut self, command: worker_cmd::Cmd) -> Result<Reply, Rejection> {
        self.decide(Command::Worker(command), "node:worker-1")
    }

    fn claim(&mut self) -> Option<Value> {
        let mut ticket = None;
        for _ in 0..3 {
            let reply = self.worker(worker_cmd::Cmd::Claim {
                worker_id: "worker-1".into(),
                interactive: false,
                ticket: ticket.clone(),
            });
            match reply {
                Ok(Reply::Claim { job }) => return job,
                Ok(Reply::ClaimPending { ticket: pending }) => {
                    // As v1 with a router that cannot answer: the deterministic first candidate.
                    let answered = self.worker(worker_cmd::Cmd::RouteAnswered {
                        ticket: pending.clone(),
                        answer: Value::Null,
                    });
                    assert!(answered.is_ok(), "{answered:?}");
                    ticket = Some(pending);
                }
                other => panic!("claim: {other:?}"),
            }
        }
        None
    }

    /// The scenario through the engine: every step's `{stage, prompt}` in creation order.
    fn run(scenario: &Value) -> Vec<Value> {
        let mut driver = Driver::new(&scenario["project"]);
        let register = obj(
            json!({"id": "worker-1", "machine": "worker-1", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1}),
        );
        let registered = driver.worker(worker_cmd::Cmd::Register {
            worker_id: "worker-1".into(),
            body: register,
        });
        assert!(registered.is_ok(), "{registered:?}");
        let body = obj(json!({"project": "demo", "idea": scenario["idea"], "idempotency_key": "parity"}));
        let run_id = match driver.decide(
            Command::Run(run_cmd::Cmd::Submit {
                body,
                terminal_permissions: None,
                lane_context: None,
            }),
            "operator",
        ) {
            Ok(Reply::V1(run)) => run["id"].as_str().unwrap_or_default().to_string(),
            other => panic!("submit: {other:?}"),
        };
        let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        let mut idle = 0;
        while idle < 3 {
            driver.now = driver.now.add_us(STEP_S * TsUs::SECOND);
            let Some(job) = driver.claim() else {
                idle += 1;
                continue;
            };
            idle = 0;
            let stage = job["stage"].as_str().unwrap_or_default().to_string();
            let index = seen.entry(stage.clone()).or_default();
            let results = scenario["results"][&stage].as_array().cloned().unwrap_or_default();
            let result = results[(*index).min(results.len() - 1)].clone();
            *index += 1;
            let body = obj(json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result}));
            let done = driver.worker(worker_cmd::Cmd::Complete {
                worker_id: "worker-1".into(),
                body,
            });
            assert!(done.is_ok(), "{stage}: {done:?}");
        }
        driver
            .view
            .steps_of_run(&run_id)
            .iter()
            .map(|s| {
                let doc = s.to_v1();
                json!({"stage": doc["stage"], "prompt": doc["prompt"]})
            })
            .collect()
    }
}

fn obj(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn ok(summary: &str, data: Value) -> Value {
    let mut data = obj(data);
    data.insert("git".into(), json!({"base_commit": BASE, "head": BASE}));
    json!({"ok": true, "summary": summary, "data": data})
}

fn project(extra: Value) -> Value {
    let mut project = json!({"authorization": "Simulated demo project: source and its tests only.",
        "allowed_harnesses": ["codex", "claude"], "test_commands": [["python3", "-m", "unittest"]],
        "max_attempts": 3, "max_repairs": 2});
    if let (Value::Object(p), Value::Object(e)) = (&mut project, extra) {
        p.extend(e);
    }
    project
}

fn plan(tasks: Value) -> Value {
    ok(&json!({"summary": "Plan ready", "tasks": tasks}).to_string(), json!({}))
}

fn scenarios() -> Vec<Value> {
    let tested = ok(
        "Tests passed",
        json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
    );
    let approved = ok(r#"{"approved": true, "summary": "Meets the request"}"#, json!({}));
    let rejected = ok(
        r#"{"approved": false, "summary": "[P1] The export drops the header row; [P2] add a test for empty files"}"#,
        json!({}),
    );
    let one_task = plan(json!([{"id": "export", "title": "CSV export",
        "prompt": "Add a CSV export of the report table, with a header row.", "harness": "codex", "depends_on": []}]));
    let two_tasks = plan(json!([
        {"id": "api", "title": "Export endpoint", "prompt": "Add GET /export.csv returning the table.", "harness": "codex",
         "depends_on": []},
        {"id": "ui", "title": "Export button", "prompt": "Add an Export button that calls /export.csv.",
         "harness": "claude", "depends_on": ["api"]}]));
    vec![
        json!({"name": "single step", "project": project(json!({})), "idea": "Add a CSV export of the report table.",
            "results": {"plan": [one_task], "implement": [ok("Implemented", json!({}))], "test": [tested],
                        "review": [approved]}}),
        json!({"name": "parallel steps, non-ASCII idea",
            "project": project(json!({"parallel_steps": true, "planner_harness": "claude"})),
            "idea": "Exporter le tableau en CSV — avec en-têtes «nom» et «total».\n\nKeep the API stable.",
            "results": {"plan": [two_tasks], "implement": [ok("Implemented", json!({}))],
                        "test": [tested.clone()], "review": [approved.clone()]}}),
        json!({"name": "a repair round", "project": project(json!({})), "idea": "Add a CSV export of the report table.",
            "results": {"plan": [one_task.clone()], "implement": [ok("Implemented", json!({}))], "test": [tested.clone()],
                        "review": [rejected.clone(), approved.clone()]}}),
        json!({"name": "a repair under the recovery engine",
            "project": project(json!({"recovery": {"enabled": true}})), "idea": "Add a CSV export of the report table.",
            "results": {"plan": [one_task], "implement": [ok("Implemented", json!({}))], "test": [tested],
                        "review": [rejected, approved]}}),
    ]
}

fn oracle(scenarios: &[Value]) -> Vec<Value> {
    let root = kordlet_testkit::pyfunc::repo_root();
    let mut child = Process::new(kordlet_testkit::scenario::python_executable())
        .arg("-c")
        .arg(ORACLE)
        .arg(&root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("python3 runs the v1 oracle");
    let spec = json!({"scenarios": scenarios, "step": STEP_S});
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(spec.to_string().as_bytes())
        .expect("the spec is written");
    let output = child.wait_with_output().expect("the oracle finishes");
    assert!(output.status.success(), "the v1 oracle failed");
    let answer: Value = serde_json::from_slice(&output.stdout).expect("the oracle answers JSON");
    answer.as_array().cloned().unwrap_or_default()
}

#[test]
fn every_prompt_of_a_whole_run_is_byte_equal_to_v1() {
    let scenarios = scenarios();
    let expected = oracle(&scenarios);
    assert_eq!(expected.len(), scenarios.len());
    for (scenario, v1) in scenarios.iter().zip(&expected) {
        let name = scenario["name"].as_str().unwrap_or_default();
        let ours = Driver::run(scenario);
        let v1 = v1.as_array().cloned().unwrap_or_default();
        let stages = |steps: &[Value]| -> Vec<String> {
            steps
                .iter()
                .map(|s| s["stage"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        assert_eq!(stages(&ours), stages(&v1), "{name}: the same steps");
        for (i, (mine, theirs)) in ours.iter().zip(&v1).enumerate() {
            assert_eq!(
                mine["prompt"], theirs["prompt"],
                "{name}: step {i} ({}) renders v1's prompt byte for byte",
                mine["stage"]
            );
        }
    }
}

#[test]
fn the_scenarios_reach_the_flow_keys() {
    let scenarios = scenarios();
    let expected = oracle(&scenarios);
    let stages: Vec<Vec<String>> = expected
        .iter()
        .map(|run| {
            run.as_array()
                .into_iter()
                .flatten()
                .filter_map(|step| step["stage"].as_str().map(str::to_string))
                .collect()
        })
        .collect();
    let once = ["plan", "implement", "test", "review"];
    let repaired = ["plan", "implement", "test", "review", "implement", "test", "review"];
    assert_eq!(stages[0], once);
    assert_eq!(stages[1][..2], ["plan", "implement"]);
    assert_eq!(
        stages[1].iter().filter(|s| *s == "implement").count(),
        2,
        "two parallel tasks"
    );
    assert_eq!(stages[2], repaired, "the failure routing's repair round");
    assert_eq!(stages[3], repaired, "the recovery engine's repair round");
    // The second review of a repair round carries what the first one asked for (`_review_brief`).
    let second_review = expected[2][6]["prompt"].as_str().unwrap_or_default();
    assert!(second_review.contains("This is repair round 1."), "{second_review}");
    assert!(
        second_review.contains("The export drops the header row"),
        "{second_review}"
    );
}
