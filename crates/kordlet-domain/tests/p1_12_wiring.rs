//! P1-12: the seams wired across the domain packages, end to end through `decide` over an in-memory view.
//!
//! A run is driven to completion through the worker protocol; then the follow-up actions (`followups.execute` and
//! `followups.refresh_actions`, ported here) start a linked task from its verified source, replay idempotently,
//! refuse a reused key, record a merge they cannot prepare as blocked, and follow the child to its end. The
//! brainstorm host's scheduler binding answers v1's three probe scopes.

use kordlet_domain::answers::{self, EligibleScope};
use kordlet_domain::brainstorm::Host;
use kordlet_domain::command::run::{self as run_cmd, ActionContext};
use kordlet_domain::command::worker as worker_cmd;
use kordlet_domain::config::Config;
use kordlet_domain::engine::{Decision, LeaseOp};
use kordlet_domain::entities::message;
use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
use kordlet_domain::view::MemView;
use kordlet_domain::{Actor, Command, Ctx, Rejection, Reply, Submission, View};
use kordlet_types::{Entropy, Envelope, Flags, TsUs};
use serde_json::{Map, Value, json};

const BASE: &str = "1111111111111111111111111111111111111111";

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

struct NoKit;

impl Prompts for NoKit {
    fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
        Rendered {
            text: key.name().to_string(),
            kit_hash: "test".into(),
        }
    }
    fn data(&self, _: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _: &str) -> Vec<&str> {
        Vec::new()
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

fn result_for(stage: &str) -> Value {
    match stage {
        "plan" => ok(
            &json!({"summary": "Plan ready", "tasks": [{"id": "a", "title": "A", "prompt": "Do it", "harness": "codex",
                "depends_on": []}]})
            .to_string(),
            json!({}),
        ),
        "test" => ok(
            "Tests",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        ),
        "review" => ok(r#"{"approved": true, "summary": "Good"}"#, json!({})),
        _ => ok("Implemented", json!({})),
    }
}

struct Driver {
    view: MemView,
    config: Config,
    now: TsUs,
    entropy: Counter,
    /// Submissions `react` asked for after commits; parity mode asks for none (the clock drives every pass).
    reacted: usize,
}

impl Driver {
    fn new() -> Driver {
        let project = json!({"authorization": "Test project", "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["python3", "-m", "unittest"]], "max_attempts": 3});
        Driver {
            view: MemView::new(),
            config: Config::from_v1(&json!({"projects": {"demo": project}})),
            now: TsUs::from_secs(1_800_000_000),
            entropy: Counter(3),
            reacted: 0,
        }
    }

    fn commit(&mut self, decision: Decision) -> Reply {
        self.view.apply_events(&decision.events);
        let applied: Vec<Envelope> = decision
            .events
            .iter()
            .enumerate()
            .map(|(i, e)| Envelope {
                seq: i as i64 + 1,
                v1_cursor: None,
                id: format!("e{i}"),
                ts: self.now,
                stream: e.stream.clone(),
                stream_rev: 0,
                kind: e.event.kind_name().to_string(),
                ver: 1,
                actor: e.actor.clone(),
                cause: e.cause.clone(),
                corr: e.corr.clone(),
                epoch: 0,
                payload: e.event.payload(),
                payload_sha256: [0; 32],
                prev_hash: [0; 32],
                hash: [0; 32],
            })
            .collect();
        self.reacted += kordlet_domain::react(&self.view, &applied, self.now, &Flags::none(), &self.config).len();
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
                Some(value) => self.view.volatile.insert(key, value),
                None => self.view.volatile.remove(&key),
            };
        }
        if let Some(idem) = decision.idem {
            self.view.idem.insert((idem.scope, idem.key), idem.receipt);
        }
        decision.reply
    }

    fn decide(&mut self, command: Command, actor: &str) -> Result<Reply, Rejection> {
        let flags = Flags::none();
        let decision = {
            let mut ctx = Ctx {
                view: &self.view,
                now: self.now,
                config: &self.config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            kordlet_domain::decide(&mut ctx, Submission::new(command, Actor::new(actor)))?
        };
        Ok(self.commit(decision))
    }

    fn with_ctx<R>(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
        let flags = Flags::none();
        let mut ctx = Ctx {
            view: &self.view,
            now: self.now,
            config: &self.config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut self.entropy,
        };
        f(&mut ctx)
    }

    fn worker(&mut self, command: worker_cmd::Cmd) -> Result<Reply, Rejection> {
        self.decide(Command::Worker(command), "node:worker-1")
    }

    fn register(&mut self) {
        let body = obj(
            json!({"id": "worker-1", "machine": "worker-1", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1}),
        );
        self.worker(worker_cmd::Cmd::Register {
            worker_id: "worker-1".into(),
            body,
        })
        .expect("register");
    }

    /// Claims and completes steps until none is left; answers the stages worked.
    fn drain(&mut self) -> Vec<String> {
        let mut stages = Vec::new();
        let mut idle = 0;
        while idle < 20 {
            self.now = self.now.add_us(2 * TsUs::SECOND);
            let _ = self.decide(Command::System(kordlet_domain::command::system::Cmd::Tick), "system");
            let mut ticket = None;
            let mut job = None;
            for _ in 0..3 {
                match self.worker(worker_cmd::Cmd::Claim {
                    worker_id: "worker-1".into(),
                    interactive: false,
                    ticket: ticket.clone(),
                }) {
                    Ok(Reply::Claim { job: found }) => {
                        job = found;
                        break;
                    }
                    Ok(Reply::ClaimPending { ticket: pending }) => {
                        self.worker(worker_cmd::Cmd::RouteAnswered {
                            ticket: pending.clone(),
                            answer: Value::Null,
                        })
                        .expect("route answer");
                        ticket = Some(pending);
                    }
                    other => panic!("claim: {other:?}"),
                }
            }
            let Some(job) = job else {
                idle += 1;
                continue;
            };
            idle = 0;
            let stage = job["stage"].as_str().unwrap_or_default().to_string();
            let body =
                obj(json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result_for(&stage)}));
            self.worker(worker_cmd::Cmd::Complete {
                worker_id: "worker-1".into(),
                body,
            })
            .expect("complete");
            stages.push(stage);
        }
        stages
    }

    fn submit_run(&mut self) -> String {
        let body = obj(json!({"project": "demo", "idea": "Add a CSV export", "idempotency_key": "idea-1"}));
        match self.decide(
            Command::Run(run_cmd::Cmd::Submit {
                body,
                terminal_permissions: None,
                lane_context: None,
            }),
            "operator",
        ) {
            Ok(Reply::V1(run)) => run["id"].as_str().unwrap_or_default().to_string(),
            other => panic!("submit: {other:?}"),
        }
    }

    fn message(&mut self, run_id: &str, body: Value) -> Result<Value, Rejection> {
        let reply = self.decide(
            Command::Run(run_cmd::Cmd::Message {
                run_id: run_id.to_string(),
                body: obj(body),
                context: ActionContext::owner(),
            }),
            "operator",
        )?;
        match reply {
            Reply::V1(value) => Ok(value),
            other => panic!("message: {other:?}"),
        }
    }

    fn run_doc(&self, id: &str) -> Value {
        self.view.run(id).map(|r| r.to_v1()).unwrap_or(Value::Null)
    }
}

/// A completed parent run with one registered worker.
fn completed_parent() -> (Driver, String) {
    let mut d = Driver::new();
    d.register();
    let run_id = d.submit_run();
    assert_eq!(d.drain(), ["plan", "implement", "test", "review"]);
    assert_eq!(d.run_doc(&run_id)["status"], json!("completed"));
    (d, run_id)
}

/// Parity mode: `react` submits nothing after any commit of a whole run, so v1's clock thread duties all come from
/// the clock's `System::Tick` every 2 s, which `drain` submits.
#[test]
fn parity_mode_react_submits_nothing_over_a_whole_run() {
    let (d, _) = completed_parent();
    assert_eq!(d.reacted, 0);
}

#[test]
fn a_task_follow_up_starts_one_linked_child_from_the_verified_source() {
    let (mut d, parent) = completed_parent();
    let body = json!({"kind": "task", "text": "Also export JSON", "idempotency_key": "follow-1"});
    let reply = d.message(&parent, body.clone()).expect("a task follow-up");
    let action = &reply["message"]["action"];
    assert_eq!(action["status"], json!("queued"), "{reply}");
    assert_eq!(action["source_head"], json!(BASE));
    let child_id = action["run_id"].as_str().expect("a child run").to_string();
    let child = d.run_doc(&child_id);
    assert_eq!(child["continuation"]["source_run_id"], json!(parent));
    assert_eq!(child["continuation"]["seed_mode"], json!("snapshot"));
    assert_eq!(child["completion_action"], json!("verify"));
    assert!(d.view.steps_of_run(&child_id).iter().any(|s| s.stage() == "plan"));
    // The same key and text answer the recorded message and start nothing.
    let runs = d.view.nonterminal_runs().len();
    let again = d.message(&parent, body).expect("a replay");
    assert_eq!(again["message"]["id"], reply["message"]["id"]);
    assert_eq!(d.view.nonterminal_runs().len(), runs);
    // The same key with another action is refused.
    let other = d.message(
        &parent,
        json!({"kind": "task", "text": "Something else", "idempotency_key": "follow-1"}),
    );
    assert!(matches!(other, Err(Rejection::Conflict(_))), "{other:?}");
}

// AUTO-TITLE-01: the card of a new task the chat asked for has no title of the owner's: it starts with the
// placeholder from the task's text, and its planner is asked to name it.
#[test]
fn a_task_follow_up_card_starts_with_a_placeholder_its_plan_may_rename() {
    let (mut d, parent) = completed_parent();
    let body = json!({"kind": "task", "text": "Also export **JSON**. Keep the CSV as it is.",
        "idempotency_key": "follow-title"});
    let reply = d.message(&parent, body).expect("a task follow-up");
    let child_id = reply["message"]["action"]["run_id"]
        .as_str()
        .expect("a child run")
        .to_string();
    let card_id = d.run_doc(&child_id)["card_id"].as_str().expect("a card").to_string();
    let card = d.view.card(&card_id).expect("the card").to_v1();
    assert_eq!(
        (&card["title"], &card["title_source"]),
        (&json!("Also export JSON"), &json!("derived"))
    );
    let planner = d
        .view
        .steps_of_run(&child_id)
        .into_iter()
        .find(|s| s.stage() == "plan")
        .expect("a planner")
        .to_v1();
    let prompt = planner["prompt"].as_str().unwrap_or_default();
    assert!(prompt.contains(kordlet_domain::pipeline::PLAN_TITLE_NOTE), "{prompt}");
}

#[test]
fn a_merge_follow_up_without_publication_enrollment_is_recorded_blocked() {
    let (mut d, parent) = completed_parent();
    let reply = d
        .message(
            &parent,
            json!({"kind": "merge", "text": "merge", "idempotency_key": "merge-1"}),
        )
        .expect("an answer");
    let action = &reply["message"]["action"];
    assert_eq!(action["status"], json!("blocked"), "{reply}");
    assert!(action["run_id"].is_null());
    assert!(reply["message"]["text"].as_str().is_some_and(|t| !t.is_empty()));
}

#[test]
fn refresh_actions_follows_the_child_to_its_end() {
    let (mut d, parent) = completed_parent();
    let reply = d
        .message(
            &parent,
            json!({"kind": "task", "text": "Also export JSON", "idempotency_key": "follow-2"}),
        )
        .expect("a task follow-up");
    let message_id = reply["message"]["id"].as_str().unwrap_or_default().to_string();
    let stages = d.drain();
    assert!(stages.contains(&"review".to_string()), "{stages:?}");
    let events = answers::refresh_actions(&d.view, &parent);
    assert!(!events.is_empty(), "the action moves on");
    d.view.apply_events(&events);
    let stored = d.view.entity(message::KIND, &message_id).expect("the reply message");
    assert_eq!(stored["action"]["status"], json!("completed"), "{stored}");
    assert_eq!(stored["status"], json!("completed"));
    // Nothing changed since: nothing to write.
    assert!(answers::refresh_actions(&d.view, &parent).is_empty());
}

#[test]
fn the_answer_hosts_eligible_workers_answer_v1s_three_scopes() {
    let (mut d, parent) = completed_parent();
    let run = d.view.run(&parent).expect("run");
    let probe = json!({"stage": "answer", "status": "queued", "harness": null, "project": "demo", "requirements": {},
        "failed_workers": []});
    let host = kordlet_domain::evidence_q::Live;
    // The worker is fresh now: every scope sees it.
    for scope in [
        EligibleScope::Structural,
        EligibleScope::Fresh,
        EligibleScope::Loaded(vec!["worker-1".into()]),
    ] {
        let found = d.with_ctx(|ctx| host.eligible_workers(ctx, &probe, &run, &scope));
        assert_eq!(found, ["worker-1"], "{scope:?}");
    }
    // A scope that names no worker finds none.
    let none = d.with_ctx(|ctx| host.eligible_workers(ctx, &probe, &run, &EligibleScope::Loaded(Vec::new())));
    assert!(none.is_empty());
    // Ten minutes later the worker is stale: only the structural check, which takes every worker as just seen,
    // still finds it.
    d.now = d.now.add_us(600 * TsUs::SECOND);
    let structural = d.with_ctx(|ctx| host.eligible_workers(ctx, &probe, &run, &EligibleScope::Structural));
    let fresh = d.with_ctx(|ctx| host.eligible_workers(ctx, &probe, &run, &EligibleScope::Fresh));
    assert_eq!(structural, ["worker-1"]);
    assert!(fresh.is_empty(), "{fresh:?}");
}

#[test]
fn the_brainstorm_host_classifies_with_the_recovery_engine() {
    let (d, parent) = completed_parent();
    let host = kordlet_domain::evidence_q::Live;
    let review = d
        .view
        .steps_of_run(&parent)
        .into_iter()
        .find(|s| s.stage() == "review")
        .expect("review");
    let found = host.classify_failure(&review);
    assert_eq!(found.category, "success");
    assert_eq!(found.reason, "stage_succeeded");
}
