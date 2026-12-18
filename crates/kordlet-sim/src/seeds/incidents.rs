//! Incident seeds: whole v1 flows through the real domain engine, and the incidents the live fleet has had.
//!
//! [`EngineFlow`] drives `kordlet_domain::decide` through the simulator's world with v1-shaped worker requests:
//! register, claim (answering the routing ticket the way the shell does), heartbeat and complete with v1's result
//! shape. Every flow checks the simulator's built-in invariants after each step and the journal replay at the end.
//!
//! The clock is the controller's in parity mode: `System::Tick` every 2 s of simulated time ([`EngineFlow::pass`]),
//! which is what v1's clock thread does. The domain's `react` emits nothing in parity
//! mode, so nothing else drives the controller.
//!
//! The incidents:
//!
//! - [`release_branch_race`]: two cards publish to the same release branch; the second merge finds the destination
//!   moved and reports it, and the controller brings that change up to date in one linked task instead of marking
//!   it done.
//! - [`worker_cancel_is_not_owner_cancel`]: a worker that stopped its own agent at the lease edge reports a cancelled
//!   timeout; the controller treats it as a failed attempt and retries it, and the run is never cancelled.
//! - [`expired_login`]: an agent's provider login expired; the failure is an availability failure, so no code repair
//!   is spent and the step is retried, not the run failed.
//! - [`full_disk_on_one_node`]: one node's disk is full and its step fails with a workspace failure; the step is
//!   retried on the other node, which completes it.
//! - [`restart_with_running_jobs`]: the controller restarts while a step is running; the lease survives the restart,
//!   the worker's heartbeats keep it, and its completion is accepted exactly once.

use kordlet_domain::command::{run as run_cmd, system, worker as worker_cmd};
use kordlet_domain::config::Config;
use kordlet_domain::entities::run;
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_types::Flags;
use serde_json::{Map, Value, json};

use crate::world::{Deciders, Sim, SimConfig, SubmitError};

/// The base commit every flow starts from.
pub const BASE: &str = "1111111111111111111111111111111111111111";
/// The test command every flow's project enrolls.
pub const TEST_ARGV: [&str; 3] = ["python3", "-m", "unittest"];
/// v1's tick period in parity mode.
pub const TICK_US: u64 = 2_000_000;

fn obj(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn text<'v>(value: &'v Value, key: &str) -> &'v str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The `demo` project every flow uses: one enrolled test command, no deployment.
pub fn demo_project() -> Value {
    json!({"authorization": "Simulated demo project", "allowed_harnesses": ["codex", "claude"],
        "test_commands": [TEST_ARGV], "max_attempts": 3, "max_repairs": 2})
}

/// The controller configuration of a flow with the `demo` project.
pub fn demo_config(project: Value) -> Config {
    Config::from_v1(&json!({"projects": {"demo": project}}))
}

/// What a step's worker reports.
pub fn ok_result(summary: &str, data: Value) -> Value {
    let mut data = obj(data);
    data.entry("git".to_string())
        .or_insert_with(|| json!({"base_commit": BASE, "head": BASE}));
    json!({"ok": true, "summary": summary, "data": data})
}

/// A failed result with v1's failure shape.
pub fn failed_result(summary: &str, error: &str, failure: Value) -> Value {
    json!({"ok": false, "error": error, "summary": summary, "data": {"failure": failure}})
}

/// The result a worker reports for a step of `stage` that went well.
pub fn success_for(stage: &str) -> Value {
    match stage {
        "plan" => ok_result(
            &json!({"summary": "Plan ready", "tasks": [{"id": "feature", "title": "Feature",
                "prompt": "Implement the requested feature", "harness": "codex", "depends_on": []}]})
            .to_string(),
            json!({}),
        ),
        "test" => ok_result(
            "Tests passed",
            json!({"commands": [{"argv": TEST_ARGV, "returncode": 0}]}),
        ),
        "review" => ok_result(r#"{"approved": true, "summary": "Meets the request"}"#, json!({})),
        _ => ok_result("Implemented", json!({})),
    }
}

/// AUTO-TITLE-01: [`success_for`]'s plan with the name it gives its card's work, which renames a card made without
/// a title.
pub fn named_plan() -> Value {
    ok_result(
        &json!({"summary": "Plan ready", "title": "CSV export", "tasks": [{"id": "feature", "title": "Feature",
            "prompt": "Implement the requested feature", "harness": "codex", "depends_on": []}]})
        .to_string(),
        json!({}),
    )
}

thread_local! {
    /// The flags a flow made on this thread starts with: none, except inside [`with_flags`].
    static FLOW_FLAGS: std::cell::RefCell<Flags> = std::cell::RefCell::new(Flags::none());
}

/// Runs `f` with every flow it makes on this thread deciding with `flags`, so a seed written for parity mode runs
/// unchanged with a flag on (the time ledger's property runs every seed with `TimeLedger`).
pub fn with_flags<R>(flags: Flags, f: impl FnOnce() -> R) -> R {
    let before = FLOW_FLAGS.with(|cell| cell.replace(flags));
    let out = f();
    FLOW_FLAGS.with(|cell| cell.replace(before));
    out
}

thread_local! {
    /// Before which submissions a flow made on this thread hands authority over: none, except inside
    /// [`with_handovers_at`].
    static HANDOVERS_AT: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` with every flow it makes on this thread handing authority to another controller
/// ([`crate::world::Sim::hand_over`]) just before each of its submissions numbered in `at` (counted from 0), so a
/// seed runs unchanged with a flip, a handback, or both, at those step boundaries (`seeds::handback`).
pub fn with_handovers_at<R>(at: &[usize], f: impl FnOnce() -> R) -> R {
    let before = HANDOVERS_AT.with(|cell| cell.replace(at.to_vec()));
    let out = f();
    HANDOVERS_AT.with(|cell| cell.replace(before));
    out
}

/// A whole flow through the real engine.
pub struct EngineFlow {
    pub sim: Sim,
    keys: u64,
    /// How many commands the flow submitted so far.
    pub submissions: usize,
    handovers_at: Vec<usize>,
    /// How many times authority was handed over during the flow.
    pub handovers: usize,
    /// How many leases were live at each handover, in order.
    pub leases_at_handover: Vec<usize>,
}

impl EngineFlow {
    /// A flow for one seed with this controller configuration.
    pub fn new(seed: u64, domain: Config) -> EngineFlow {
        let config = SimConfig {
            workers: 0,
            fault_per_mille: 0,
            deciders: Deciders::Engine,
            domain,
            flags: FLOW_FLAGS.with(|cell| cell.borrow().clone()),
            ..SimConfig::default()
        };
        EngineFlow {
            sim: Sim::new(seed, config),
            keys: 0,
            submissions: 0,
            handovers_at: HANDOVERS_AT.with(|cell| cell.borrow().clone()),
            handovers: 0,
            leases_at_handover: Vec::new(),
        }
    }

    /// Submits one command and checks the cheap invariants. Authority is handed over first when this is a
    /// submission [`with_handovers_at`] named.
    pub fn submit(&mut self, command: Command, actor: &str) -> Result<Reply, SubmitError> {
        if self.handovers_at.contains(&self.submissions) {
            self.leases_at_handover.push(self.sim.world().leases.len());
            if let Err(violation) = self.sim.hand_over() {
                panic!("handover before submission {}: {violation}", self.submissions);
            }
            self.handovers += 1;
        }
        self.submissions += 1;
        let reply = self.sim.submit(Submission::new(command, Actor::new(actor)));
        if let Err(violation) = self.sim.check(false) {
            panic!("invariant broken: {violation}");
        }
        reply
    }

    /// Simulated time passes, with one clock pass every 2 s as v1's clock thread makes.
    pub fn pass(&mut self, us: u64) {
        let mut left = us;
        while left > 0 {
            let step = left.min(TICK_US);
            self.sim.world().clock().advance(step);
            left -= step;
            if step == TICK_US {
                self.tick();
            }
        }
    }

    /// One clock pass.
    pub fn tick(&mut self) {
        let _ = self.submit(Command::System(system::Cmd::Tick), "system");
    }

    /// A worker registers with both harnesses for the `demo` project.
    pub fn register(&mut self, worker: &str) {
        let body = obj(
            json!({"id": worker, "machine": worker, "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1}),
        );
        let reply = self.submit(
            Command::Worker(worker_cmd::Cmd::Register {
                worker_id: worker.to_string(),
                body,
            }),
            &format!("node:{worker}"),
        );
        assert!(reply.is_ok(), "register {worker}: {reply:?}");
    }

    /// The owner submits a run for the `demo` project; answers its id.
    pub fn submit_run(&mut self, idea: &str) -> String {
        self.keys += 1;
        let body = obj(json!({"project": "demo", "idea": idea, "idempotency_key": format!("idea-{}", self.keys)}));
        let reply = self.submit(
            Command::Run(run_cmd::Cmd::Submit {
                body,
                terminal_permissions: None,
                lane_context: None,
            }),
            "operator",
        );
        match reply {
            Ok(Reply::V1(run)) => text(&run, "id").to_string(),
            other => panic!("submit: {other:?}"),
        }
    }

    /// A worker asks for work, answering the routing ticket as the shell does when no router is configured
    /// (deterministic first candidate). Answers the claimed job.
    pub fn claim(&mut self, worker: &str) -> Option<Value> {
        let mut ticket = None;
        for _ in 0..3 {
            let reply = self.submit(
                Command::Worker(worker_cmd::Cmd::Claim {
                    worker_id: worker.to_string(),
                    interactive: false,
                    ticket: ticket.clone(),
                }),
                &format!("node:{worker}"),
            );
            match reply {
                Ok(Reply::Claim { job }) => return job,
                Ok(Reply::ClaimPending { ticket: pending }) => {
                    let answered = self.submit(
                        Command::Worker(worker_cmd::Cmd::RouteAnswered {
                            ticket: pending.clone(),
                            answer: Value::Null,
                        }),
                        "system",
                    );
                    assert!(answered.is_ok(), "route answer: {answered:?}");
                    ticket = Some(pending);
                }
                other => panic!("claim by {worker}: {other:?}"),
            }
        }
        None
    }

    fn lease_body(job: &Value) -> Map<String, Value> {
        obj(json!({"job_id": job["id"], "lease_token": job["lease_token"], "attempt": job["attempt"]}))
    }

    /// The worker holding `job` renews its lease.
    pub fn heartbeat(&mut self, worker: &str, job: &Value) -> Result<Reply, SubmitError> {
        self.submit(
            Command::Worker(worker_cmd::Cmd::Heartbeat {
                worker_id: worker.to_string(),
                body: Self::lease_body(job),
            }),
            &format!("node:{worker}"),
        )
    }

    /// The worker holding `job` completes it with `result`.
    pub fn complete(&mut self, worker: &str, job: &Value, result: Value) -> Result<Reply, SubmitError> {
        let mut body = Self::lease_body(job);
        body.insert("result".into(), result);
        self.submit(
            Command::Worker(worker_cmd::Cmd::Complete {
                worker_id: worker.to_string(),
                body,
            }),
            &format!("node:{worker}"),
        )
    }

    /// Claims the next step and completes it as `result_for` says; answers the step's stage.
    pub fn work(&mut self, worker: &str, result_for: impl Fn(&Value) -> Value) -> Option<String> {
        let job = self.claim(worker)?;
        let stage = text(&job, "stage").to_string();
        let reply = self.complete(worker, &job, result_for(&job));
        assert!(reply.is_ok(), "complete {stage}: {reply:?}");
        Some(stage)
    }

    /// The run's document as it is now.
    pub fn run(&self, id: &str) -> Value {
        self.sim
            .world()
            .run(id)
            .map(|r| run::V1Entity::to_v1(&r))
            .unwrap_or(Value::Null)
    }

    /// The run's steps as they are now.
    pub fn steps(&self, run_id: &str) -> Vec<Value> {
        self.sim
            .world()
            .steps_of_run(run_id)
            .iter()
            .map(run::V1Entity::to_v1)
            .collect()
    }

    /// The `(stage, status)` of every step of the run, in creation order.
    pub fn stages(&self, run_id: &str) -> Vec<(String, String)> {
        self.steps(run_id)
            .iter()
            .map(|s| (text(s, "stage").to_string(), text(s, "status").to_string()))
            .collect()
    }

    /// Every invariant, the replay included.
    pub fn check_all(&self) {
        if let Err(violation) = self.sim.check(true) {
            panic!("invariant broken: {violation}");
        }
    }
}

/// How many clock passes without work end [`drain`]: one minute, twice the board's per-card throttle.
pub const IDLE_PASSES: usize = 30;

/// Runs a flow until no worker has had anything to do for a minute; answers the stages worked, in order.
pub fn drain(flow: &mut EngineFlow, workers: &[&str], result_for: impl Fn(&Value) -> Value) -> Vec<String> {
    let mut stages = Vec::new();
    let mut idle = 0;
    while idle < IDLE_PASSES {
        let mut any = false;
        for worker in workers {
            if let Some(stage) = flow.work(worker, &result_for) {
                stages.push(stage);
                any = true;
            }
        }
        flow.pass(TICK_US);
        idle = if any { 0 } else { idle + 1 };
    }
    stages
}

/// The happy path: plan, implement, test and review finish and the run completes.
pub fn happy_path(seed: u64) -> (EngineFlow, String, Vec<String>) {
    let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
    flow.register("worker-1");
    let run_id = flow.submit_run("Add a CSV export");
    let stages = drain(&mut flow, &["worker-1"], |job| success_for(text(job, "stage")));
    (flow, run_id, stages)
}

/// A repair round: the first review asks for changes, the implementation is repaired, and the second review
/// approves.
pub fn repair_round(seed: u64) -> (EngineFlow, String, Vec<String>) {
    let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
    flow.register("worker-1");
    let run_id = flow.submit_run("Add a CSV export");
    let reviews = std::cell::Cell::new(0);
    let stages = drain(&mut flow, &["worker-1"], |job| {
        let stage = text(job, "stage");
        if stage == "review" {
            reviews.set(reviews.get() + 1);
            if reviews.get() == 1 {
                return ok_result(
                    r#"{"approved": false, "summary": "The export drops the header row"}"#,
                    json!({}),
                );
            }
        }
        success_for(stage)
    });
    (flow, run_id, stages)
}

/// A lease expiry: the first worker claims the implementation and goes silent; after 90 s the lease expires, the
/// step is queued again and the second worker completes the run.
pub fn lease_expiry(seed: u64) -> (EngineFlow, String, Value) {
    let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
    flow.register("worker-1");
    let run_id = flow.submit_run("Add a CSV export");
    assert_eq!(
        flow.work("worker-1", |job| success_for(text(job, "stage"))).as_deref(),
        Some("plan")
    );
    let silent = flow.claim("worker-1").expect("the implementation is claimed");
    flow.register("worker-2");
    // Worker 2 keeps contact; worker 1 never comes back.
    for _ in 0..50 {
        flow.pass(TICK_US);
        let _ = flow.claim("worker-2").map(|job| {
            let _ = flow.complete("worker-2", &job, success_for(text(&job, "stage")));
        });
    }
    drain(&mut flow, &["worker-2"], |job| success_for(text(job, "stage")));
    (flow, run_id, silent)
}

/// The repository and merge command of a publishing `demo` project.
pub const REPO: &str = "acme/demo";
/// The enrolled publisher command.
pub const MERGE_ARGV: [&str; 1] = ["/trusted/merge-helper"];

/// The `demo` project with pull-request publication into `main`.
pub fn publishing_project() -> Value {
    let mut project = demo_project();
    if let Value::Object(map) = &mut project {
        for (key, value) in [
            ("merge_enabled", json!(true)),
            ("auto_merge", json!(true)),
            ("merge_worker", json!("worker-1")),
            ("source_sync", json!({"branches": ["main"]})),
            ("merge_policy", json!("pull_request")),
            ("merge_commands", json!([MERGE_ARGV])),
            ("merge_branches", json!(["main"])),
            ("default_branch", json!("main")),
            ("github_repo", json!(REPO)),
            ("completion_action", json!("merge")),
        ] {
            map.insert(key.to_string(), value);
        }
    }
    project
}

impl EngineFlow {
    /// A worker that may also publish to `main` of the demo repository.
    pub fn register_publisher(&mut self, worker: &str) {
        let body = obj(
            json!({"id": worker, "machine": worker, "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "capabilities": ["github-pr-merge-v1"],
            "publication_scopes": [{"repo": REPO, "branches": ["main"], "policy": "pull_request"}]}),
        );
        let reply = self.submit(
            Command::Worker(worker_cmd::Cmd::Register {
                worker_id: worker.to_string(),
                body,
            }),
            &format!("node:{worker}"),
        );
        assert!(reply.is_ok(), "register {worker}: {reply:?}");
    }

    /// The owner creates a card on autopilot that publishes into `main`; answers the card's id.
    pub fn create_card(&mut self, description: &str) -> String {
        let body = obj(
            json!({"project": "demo", "description": description, "lane": "plan", "autopilot": true,
            "target_branch": "main"}),
        );
        let reply = self.submit(
            Command::Card(kordlet_domain::command::card::Cmd::Create {
                body,
                actor: "operator".into(),
                terminal_permissions: obj(json!({"merge": true, "deploy": true})),
            }),
            "operator",
        );
        match reply {
            Ok(Reply::V1(card)) => text(&card, "id").to_string(),
            other => panic!("create card: {other:?}"),
        }
    }

    /// The card's document as it is now.
    pub fn card(&self, id: &str) -> Value {
        self.sim
            .world()
            .card(id)
            .map(|c| run::V1Entity::to_v1(&c))
            .unwrap_or(Value::Null)
    }

    /// A worker's GitHub read of the demo repository's branches, as its heartbeat leaves it (`github:demo`).
    pub fn observe_branches(&mut self) {
        let observed = kordlet_types::rfc3339(self.sim.world().now());
        let value = json!({"repo": REPO, "default_branch": "main", "branches": [{"name": "main", "protected": true}],
            "observed_at": observed});
        let committed = self
            .sim
            .world_mut()
            .commit_events(vec![kordlet_domain::entities::settings::put("github:demo", value)]);
        assert!(committed.is_ok(), "{committed:?}");
    }
}

/// What a publisher reports for a merged pull request of `head` into `main`.
pub fn merged_result(head: &str, number: u64) -> Value {
    ok_result(
        "Merged",
        json!({"commands": [{"argv": MERGE_ARGV, "returncode": 0}],
            "merge": {"merged": true, "target_branch": "main", "head": head, "pr_number": number,
                "pr_url": format!("https://github.com/{REPO}/pull/{number}"), "verified_via": "github_api"}}),
    )
}

/// A card on autopilot goes through plan, implement, test, review and merge, and is done.
pub fn card_to_merge(seed: u64) -> (EngineFlow, String, Vec<String>) {
    let mut flow = EngineFlow::new(seed, demo_config(publishing_project()));
    flow.register_publisher("worker-1");
    flow.observe_branches();
    let card = flow.create_card("Add a CSV export");
    let stages = drain(&mut flow, &["worker-1"], |job| match text(job, "stage") {
        "merge" => merged_result(BASE, 7),
        "plan" => named_plan(),
        stage => success_for(stage),
    });
    (flow, card, stages)
}

// ---- the incidents ------------------------------------------------------------------------------------------------

/// What one incident seed left: the flow, the run it watched, and the stages worked after the incident.
pub struct Incident {
    pub flow: EngineFlow,
    pub run_id: String,
    pub stages: Vec<String>,
}

/// The implementation step of a two-worker run fails on `worker-1` with `failure`; everything else goes well.
/// Answers the incident with the stages worked after the failure.
fn failed_implementation(seed: u64, failure: Value, error: &str) -> Incident {
    let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
    flow.register("worker-1");
    let run_id = flow.submit_run("Add a CSV export");
    assert_eq!(
        flow.work("worker-1", |job| success_for(text(job, "stage"))).as_deref(),
        Some("plan")
    );
    let job = flow.claim("worker-1").expect("the implementation");
    assert_eq!(text(&job, "stage"), "implement");
    let reply = flow.complete("worker-1", &job, failed_result("The agent stopped", error, failure));
    assert!(reply.is_ok(), "{reply:?}");
    flow.register("worker-2");
    let stages = drain(&mut flow, &["worker-2", "worker-1"], |job| {
        success_for(text(job, "stage"))
    });
    Incident { flow, run_id, stages }
}

/// A worker cancelled its own agent at the lease edge and reported `cancelled`, which v1 once read as the owner's
/// cancel and stopped the run. A failed step whose reason is `cancelled` is a worker that
/// went away (`recovery.classify_failure`): the attempt is retried and the run goes on.
pub fn worker_cancel_is_not_owner_cancel(seed: u64) -> Incident {
    failed_implementation(seed, json!({"category": "runtime", "reason": "cancelled"}), "cancelled")
}

/// A provider login expired mid-run. It is an availability failure: no code repair is spent and the step is retried
/// on a worker that can run it.
pub fn expired_login(seed: u64) -> Incident {
    failed_implementation(
        seed,
        json!({"category": "authentication", "reason": "authentication", "provider_code": "authentication_error"}),
        "agent_failed",
    )
}

/// One node's disk is full. Its step fails with an infrastructure failure and runs again; the other node finishes
/// it.
pub fn full_disk_on_one_node(seed: u64) -> Incident {
    failed_implementation(
        seed,
        json!({"category": "runtime", "reason": "disk_full"}),
        "agent_failed",
    )
}

/// The controller restarts while a step is running. The lease row survives the restart, the worker's heartbeat
/// keeps it, and its one completion is accepted; a replayed completion changes nothing.
pub fn restart_with_running_jobs(seed: u64) -> Incident {
    let mut flow = EngineFlow::new(seed, demo_config(demo_project()));
    flow.register("worker-1");
    let run_id = flow.submit_run("Add a CSV export");
    assert_eq!(
        flow.work("worker-1", |job| success_for(text(job, "stage"))).as_deref(),
        Some("plan")
    );
    let job = flow.claim("worker-1").expect("the implementation");
    flow.pass(20_000_000);
    if let Err(violation) = flow.sim.restart_controller() {
        panic!("restart: {violation}");
    }
    flow.pass(10_000_000);
    let beat = flow.heartbeat("worker-1", &job);
    assert!(beat.is_ok(), "the lease survives the restart: {beat:?}");
    flow.pass(10_000_000);
    let result = success_for("implement");
    let done = flow.complete("worker-1", &job, result.clone());
    assert!(done.is_ok(), "{done:?}");
    let before = (flow.sim.world().log().len(), flow.handovers);
    let again = flow.complete("worker-1", &job, result);
    assert!(again.is_ok(), "a replayed completion is idempotent: {again:?}");
    // A handover just before the replay starts a new journal (`seeds::handback`), so the log lengths do not
    // compare; the receipt moved with it and still answers the replay (asserted above), and the handback seeds check
    // that the step completed once and the flow ended as it does without the handover.
    if flow.handovers == before.1 {
        assert_eq!(
            flow.sim.world().log().len(),
            before.0,
            "a replayed completion journals nothing"
        );
    }
    let stages = drain(&mut flow, &["worker-1"], |job| success_for(text(job, "stage")));
    Incident { flow, run_id, stages }
}

/// Two cards publish into the same release branch. The first merges; when the second merges, the destination has
/// moved, and its publisher reports the newer head instead of merging. The controller brings the change up to date
/// in one linked task instead of marking the card done.
pub fn release_branch_race(seed: u64) -> (EngineFlow, String, String) {
    let mut flow = EngineFlow::new(seed, demo_config(publishing_project()));
    flow.register_publisher("worker-1");
    flow.observe_branches();
    let first = flow.create_card("Add a CSV export");
    let second = flow.create_card("Add a JSON export");
    let moved = "2222222222222222222222222222222222222222";
    let merges = std::cell::Cell::new(0);
    let now_s = |flow: &EngineFlow| flow.sim.world().now().0 as f64 / 1e6;
    let mut stages = Vec::new();
    let mut idle = 0;
    while idle < IDLE_PASSES {
        let observed = now_s(&flow);
        let worked = flow.work("worker-1", |job| match text(job, "stage") {
            "merge" => {
                merges.set(merges.get() + 1);
                if merges.get() == 1 {
                    merged_result(BASE, 7)
                } else {
                    json!({"ok": false, "error": "destination_changed",
                        "summary": "The destination branch moved before the merge",
                        "data": {"git": {"base_commit": BASE, "head": BASE},
                            "commands": [{"argv": MERGE_ARGV, "returncode": 1}],
                            "destination": {"target_branch": "main", "target_head": moved,
                                "observed_at": observed, "verified_via": "github_api"}}})
                }
            }
            stage => success_for(stage),
        });
        let any = worked.is_some();
        if let Some(stage) = worked {
            stages.push(stage);
        }
        flow.pass(TICK_US);
        idle = if any { 0 } else { idle + 1 };
        if merges.get() >= 2 {
            break;
        }
    }
    assert_eq!(merges.get(), 2, "{stages:?}");
    (flow, first, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time ledger's property (`ARCHITECTURE.md` 4.13, 4.14): with `TimeLedger` on, every seed's flows end
    /// with gapless spans for every card ([`crate::invariant::GaplessSpans`], checked by `check_all`), every card
    /// has a span document, and a step's first queued span starts at the instant the step became ready.
    #[test]
    fn every_seed_keeps_gapless_spans_with_the_time_ledger_on() {
        use kordlet_domain::ledger;
        use kordlet_types::Flag;
        use kordlet_types::events::span::SpanEvent;

        let flags = Flags::from_iter([Flag::TimeLedger]);
        for seed in 0..4 {
            let flows: Vec<EngineFlow> = with_flags(flags.clone(), || {
                vec![
                    happy_path(seed).0,
                    repair_round(seed).0,
                    lease_expiry(seed).0,
                    card_to_merge(seed).0,
                    release_branch_race(seed).0,
                    worker_cancel_is_not_owner_cancel(seed).flow,
                    expired_login(seed).flow,
                    full_disk_on_one_node(seed).flow,
                    restart_with_running_jobs(seed).flow,
                ]
            });
            let mut spans = 0;
            for flow in &flows {
                flow.check_all();
                let world = flow.sim.world();
                let card_kind = kordlet_domain::entities::card::KIND;
                let cards: Vec<&str> = world.docs_of(&card_kind).map(|d| d.id.as_str()).collect();
                for card in &cards {
                    assert!(
                        world.doc(&ledger::KIND, card).is_some(),
                        "seed {seed}: card {card} has no spans"
                    );
                }
                let mut first_queued: Vec<String> = Vec::new();
                for e in world.log().iter().filter(|e| e.kind == "span.opened") {
                    spans += 1;
                    let Ok(kordlet_types::Event::Span(SpanEvent::Opened(o))) =
                        kordlet_types::Event::decode(&e.kind, e.ver, &e.payload)
                    else {
                        panic!("seed {seed}: a span event does not decode");
                    };
                    let Some(step) = o.step_id.filter(|_| o.kind == "queued") else {
                        continue;
                    };
                    if first_queued.contains(&step) {
                        continue;
                    }
                    first_queued.push(step.clone());
                    // The decision that queued the step is the one that opened the span: the queue wait is
                    // measured from `ready_at`, the step's creation for a step created queued.
                    let created = world
                        .doc(&kordlet_domain::entities::step::KIND, &step)
                        .and_then(|d| d.doc.get("created_at").and_then(Value::as_str).map(str::to_string))
                        .and_then(|t| kordlet_types::parse_rfc3339(&t));
                    if let Some(created) = created {
                        assert!(
                            (o.start.0 - created.0).abs() < kordlet_types::TsUs::SECOND,
                            "seed {seed}: step {step} queued at {} but its span opened at {}",
                            created.0,
                            o.start.0
                        );
                    }
                }
            }
            assert!(spans > 0, "seed {seed}: the flows journaled no spans");
        }
    }

    fn implement_attempts(flow: &EngineFlow, run_id: &str) -> Vec<(String, String)> {
        flow.steps(run_id)
            .iter()
            .filter(|s| text(s, "stage") == "implement")
            .map(|s| (text(s, "status").to_string(), text(s, "worker_id").to_string()))
            .collect()
    }

    #[test]
    fn a_worker_cancel_is_retried_and_never_cancels_the_run() {
        let incident = worker_cancel_is_not_owner_cancel(5);
        let run = incident.flow.run(&incident.run_id);
        assert_ne!(text(&run, "status"), "cancelled", "{run:?}");
        assert_eq!(
            text(&run, "status"),
            "completed",
            "{:?}",
            incident.flow.stages(&incident.run_id)
        );
        assert_eq!(run["cycle"], json!(0), "no code repair was spent");
        assert_eq!(
            incident.stages,
            ["implement", "test", "review"],
            "{:?}",
            implement_attempts(&incident.flow, &incident.run_id)
        );
        incident.flow.check_all();
    }

    #[test]
    fn an_expired_login_spends_no_code_repair() {
        let incident = expired_login(6);
        let run = incident.flow.run(&incident.run_id);
        assert_eq!(
            text(&run, "status"),
            "completed",
            "{:?}",
            incident.flow.stages(&incident.run_id)
        );
        assert_eq!(run["cycle"], json!(0), "no code repair was spent");
        assert_eq!(incident.stages, ["implement", "test", "review"]);
        incident.flow.check_all();
    }

    #[test]
    fn a_full_disk_on_one_node_is_retried_and_finished() {
        let incident = full_disk_on_one_node(7);
        let run = incident.flow.run(&incident.run_id);
        assert_eq!(
            text(&run, "status"),
            "completed",
            "{:?}",
            incident.flow.stages(&incident.run_id)
        );
        assert_eq!(run["cycle"], json!(0));
        assert_eq!(incident.stages, ["implement", "test", "review"]);
        incident.flow.check_all();
    }

    #[test]
    fn a_controller_restart_keeps_running_leases() {
        let incident = restart_with_running_jobs(8);
        let run = incident.flow.run(&incident.run_id);
        assert_eq!(
            text(&run, "status"),
            "completed",
            "{:?}",
            incident.flow.stages(&incident.run_id)
        );
        assert_eq!(incident.stages, ["test", "review"]);
        let attempts: Vec<_> = implement_attempts(&incident.flow, &incident.run_id);
        assert_eq!(attempts, [("succeeded".to_string(), "worker-1".to_string())]);
        incident.flow.check_all();
    }

    #[test]
    fn a_moved_release_branch_gets_one_update_instead_of_done() {
        let (flow, first, second) = release_branch_race(9);
        assert_eq!(text(&flow.card(&first), "lane"), "done", "{:?}", flow.card(&first));
        let card = flow.card(&second);
        assert_ne!(text(&card, "lane"), "done", "{card:?}");
        let run_id = text(&card, "run_id").to_string();
        let updates: Vec<Value> = flow
            .sim
            .world()
            .nonterminal_runs()
            .iter()
            .map(run::V1Entity::to_v1)
            .filter(|r| r.get("ci_recovery_root_run_id").and_then(Value::as_str) == Some(run_id.as_str()))
            .collect();
        assert_eq!(
            updates.len(),
            1,
            "one linked destination update: {:?}",
            flow.run(&run_id)
        );
        assert_eq!(
            text(&updates[0], "recovery_kind"),
            "destination_update",
            "{:?}",
            updates[0]
        );
        flow.check_all();
    }

    #[test]
    fn a_card_completes_plan_implement_test_review_and_merge() {
        let (flow, card_id, stages) = card_to_merge(4);
        let card = flow.card(&card_id);
        let run_id = text(&card, "run_id").to_string();
        assert_eq!(
            stages,
            ["plan", "implement", "test", "review", "merge"],
            "{:?} {card:?}",
            flow.stages(&run_id)
        );
        assert_eq!(text(&card, "lane"), "done", "{card:?}");
        assert_eq!(card["merge"]["pr_number"], json!(7), "{card:?}");
        // AUTO-TITLE-01: made without a title, the card is named by its plan.
        assert_eq!(
            (text(&card, "title"), text(&card, "title_source")),
            ("CSV export", "plan"),
            "{card:?}"
        );
        let run = flow.run(&run_id);
        assert_eq!(text(&run, "status"), "completed", "{run:?}");
        assert_eq!(run["completion"]["action"], json!("merge"), "{run:?}");
        flow.check_all();
    }

    #[test]
    fn a_run_completes_plan_implement_test_and_review() {
        let (flow, run_id, stages) = happy_path(1);
        assert_eq!(stages, ["plan", "implement", "test", "review"]);
        assert_eq!(
            text(&flow.run(&run_id), "status"),
            "completed",
            "{:?}",
            flow.run(&run_id)
        );
        flow.check_all();
    }

    #[test]
    fn a_review_that_asks_for_changes_gets_one_repair_round() {
        let (flow, run_id, stages) = repair_round(2);
        assert_eq!(
            stages,
            ["plan", "implement", "test", "review", "implement", "test", "review"],
            "{:?}",
            flow.stages(&run_id)
        );
        let run = flow.run(&run_id);
        assert_eq!(text(&run, "status"), "completed", "{run:?}");
        assert_eq!(run["cycle"], json!(1));
        flow.check_all();
    }

    #[test]
    fn an_expired_lease_is_dispatched_again_and_the_run_completes() {
        let (mut flow, run_id, silent) = lease_expiry(3);
        let stale = flow
            .steps(&run_id)
            .into_iter()
            .find(|s| s["id"] == silent["id"])
            .expect("the step");
        assert_ne!(stale["worker_id"], json!("worker-1"), "{stale:?}");
        assert_eq!(
            text(&flow.run(&run_id), "status"),
            "completed",
            "{:?}",
            flow.stages(&run_id)
        );
        // The silent worker comes back with its old lease: fenced, and nothing changes.
        let before = flow.sim.world().log().len();
        let late = flow.complete("worker-1", &silent, success_for("implement"));
        assert!(late.is_err(), "a stale lease is fenced: {late:?}");
        assert_eq!(flow.sim.world().log().len(), before);
        flow.check_all();
    }

    #[test]
    fn every_incident_seed_passes_for_many_seeds() {
        for seed in 0..16 {
            for incident in [
                worker_cancel_is_not_owner_cancel(seed),
                expired_login(seed),
                full_disk_on_one_node(seed),
                restart_with_running_jobs(seed),
            ] {
                let run = incident.flow.run(&incident.run_id);
                assert_eq!(text(&run, "status"), "completed", "seed {seed}: {run:?}");
                incident.flow.check_all();
            }
            let (flow, _, second) = release_branch_race(seed);
            assert_ne!(text(&flow.card(&second), "lane"), "done", "seed {seed}");
            flow.check_all();
            let (flow, card, _) = card_to_merge(seed);
            assert_eq!(text(&flow.card(&card), "lane"), "done", "seed {seed}");
        }
    }
}
