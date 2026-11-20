//! The lead session's workflow rules (`ARCHITECTURE.md` 4.6, P4-12). Flags `LeadSession`, `ParallelGates`.
//!
//! * One warm session per card across implement, repair and integration: repair and integration are turns in it
//!   (`command::session`).
//! * The plan shares the lead session only when the executor's attestation has `per_turn_permission`; otherwise it
//!   is a separate read-only session. Either way the plan's permission is read-only ([`plan_arrangement`]).
//! * Gates (tests and review) start in parallel, unless the project has review evidence globs: the review then reads
//!   the test evidence, so tests run first ([`gate_order`]).
//! * Test failures and review findings are merged into one repair turn ([`merged_repair`]), and the re-review covers
//!   only the delta since the reviewed checkpoint, with the earlier findings attached ([`rereview`]).
//! * At the claim (`LeadSession`), a repair or integration of a run whose lead session can be resumed prefers the
//!   worker the session lives on, for a bounded time ([`place`], [`LEAD_AFFINITY_S`]), and its claim reply carries the
//!   turn ([`claim_turn`], [`LEAD_SESSION_KEY`]): the resume point for that worker only, the handoff brief for a
//!   session started fresh, and the merged findings of both gates.

use kordlet_types::events::session::ResumePoint;
use kordlet_types::{Flags, TsUs};
use serde_json::{Map, Value, json};

use crate::command::session;
use crate::config::Config;
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::entities::worker::Worker;
use crate::sched::eligible::eligible_among;
use crate::sched::quota::{Admission, Ledger};
use crate::view::View;

/// Where the plan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanArrangement {
    /// A plan turn in the lead session, with the turn's permission set to read-only.
    SharedReadOnlyTurn,
    /// A separate read-only session.
    SeparateReadOnlySession,
}

impl PlanArrangement {
    /// The plan's permission, in both arrangements.
    pub fn permission(self) -> &'static str {
        "read_only"
    }
}

/// The arrangement for an executor's attestation.
pub fn plan_arrangement(attestation: &Value) -> PlanArrangement {
    if attestation.get("per_turn_permission").and_then(Value::as_bool) == Some(true) {
        PlanArrangement::SharedReadOnlyTurn
    } else {
        PlanArrangement::SeparateReadOnlySession
    }
}

/// How the gates start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateOrder {
    Parallel,
    TestsFirst,
}

/// The project keys that make a review read test-produced evidence: `review_evidence_globs`, and v1's
/// `evidence_globs` (`swarmhub/projects.py`, a managed project's default `["*.png", "*.json"]`), under which every
/// stage but a brainstorm uploads the files it wrote and the review downloads those of the test at its head
/// (`swarmhub/review_evidence.py`).
pub const EVIDENCE_KEYS: [&str; 2] = ["review_evidence_globs", "evidence_globs"];

/// The gate order of a project (its policy document): sequential when it has review evidence globs or when
/// `ParallelGates` is off, parallel otherwise.
pub fn gate_order(project: &Value, parallel_gates: bool) -> GateOrder {
    let globs = EVIDENCE_KEYS.iter().any(|key| {
        project
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|g| !g.is_empty())
    });
    if parallel_gates && !globs {
        GateOrder::Parallel
    } else {
        GateOrder::TestsFirst
    }
}

/// The step field of a review started beside its cycle's test (`ParallelGates`): `{"test_job_id", "head",
/// "bundle"}`, the test it joins and the implementation it reviews, and `"stale": true` once its test checked out
/// another head. The flag decides only whether such a review is started; the join (`pipeline::try_advance`), the
/// workspace and expected commit, and the v1 mirror read this field, so they hold for a review started while the flag
/// was on after it is turned off. The mirror's rendering (`kordlet_compat_v1::mirror_map::gates`) runs on every
/// mirror build and handback, whatever the flags. The field lives until the join: a review its test joined is
/// rewritten as the review v1 would have queued, without it.
pub const PARALLEL_GATE: &str = "parallel_gate";

/// The test step field naming the review its parallel join settled on (`ParallelGates`): a test that is advanced again
/// (a CI-recovery resume, a re-evaluation) after its join queues nothing more.
pub const PARALLEL_JOINED: &str = "parallel_joined";

/// Whether a parallel review was found stale: its test checked out another head than the one it reviewed. Its outcome
/// is dropped (a failure never counts against `max_repairs`) and a fresh review of the tested head runs instead.
pub fn is_stale(gate: &Map<String, Value>) -> bool {
    gate.get("stale") == Some(&Value::Bool(true))
}

/// Whether a v1 job dict is a review whose parallel gate is still open (not joined): v1 would run it on its own terms,
/// so a mirror shows it cancelled while it has not started (`kordlet_compat_v1::mirror_map::gates`).
pub fn open_parallel_review(job: &Map<String, Value>) -> bool {
    job.get("stage").and_then(Value::as_str) == Some("review") && parallel_gate(job).is_some()
}

fn git_of<'v>(job: &'v Map<String, Value>, key: &str) -> &'v Value {
    job.get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("git"))
        .and_then(|g| g.get(key))
        .unwrap_or(&Value::Null)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The head and bundle a review started beside the test checks out, or `None` when the gates run in sequence: a
/// cycle whose succeeded implementations (`implementations`, v1 job dicts) end in more than one leaf is integrated by
/// the test (the worker applies every leaf bundle and the test's head is new), so its review must wait for the test's
/// head, as v1's does. A single leaf's head is what the test checks out and tests.
pub fn parallel_source(implementations: &[&Map<String, Value>]) -> Option<(Value, Value)> {
    let depended: Vec<&Value> = implementations
        .iter()
        .flat_map(|j| j.get("depends_on").and_then(Value::as_array).into_iter().flatten())
        .collect();
    let leaves: Vec<&&Map<String, Value>> = implementations
        .iter()
        .filter(|j| !depended.contains(&j.get("id").unwrap_or(&Value::Null)))
        .collect();
    let [leaf] = leaves.as_slice() else {
        return None;
    };
    let head = git_of(leaf, "head");
    if !matches!(head, Value::String(h) if !h.is_empty()) {
        return None;
    }
    let bundle = git_of(leaf, "bundle");
    Some((head.clone(), if truthy(bundle) { bundle.clone() } else { Value::Null }))
}

/// The [`PARALLEL_GATE`] record of a review step (a v1 job dict), when it was started beside its test.
pub fn parallel_gate(job: &Map<String, Value>) -> Option<&Map<String, Value>> {
    job.get(PARALLEL_GATE).and_then(Value::as_object).filter(|g| {
        g.get("test_job_id")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty())
    })
}

/// The test step a parallel review joins.
pub fn joined_test(gate: &Map<String, Value>) -> &str {
    gate.get("test_job_id").and_then(Value::as_str).unwrap_or_default()
}

/// Whether a test result tested exactly the head the parallel review reviewed; a test that integrated something else
/// leaves the review to be done again on the tested head, as v1's sequence does.
pub fn same_head(gate: &Map<String, Value>, test: &Map<String, Value>) -> bool {
    let reviewed = gate.get("head").unwrap_or(&Value::Null);
    truthy(reviewed) && git_of(test, "head") == reviewed
}

/// How far a gate's sibling is, for the join of two parallel gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sibling {
    /// Queued, running, blocked or parked: its outcome is still to come.
    Pending,
    Succeeded,
    Failed,
    /// Cancelled or superseded: it has no outcome to join.
    Gone,
}

impl Sibling {
    /// The state of a step status (v1 text).
    pub fn of(status: &str) -> Sibling {
        match status {
            "succeeded" => Sibling::Succeeded,
            "failed" => Sibling::Failed,
            "cancelled" | "superseded" => Sibling::Gone,
            _ => Sibling::Pending,
        }
    }
}

/// One repair turn for everything the gates found.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairTurn {
    /// Failing test names, from the test gate's result.
    pub failures: Vec<String>,
    /// Review findings, as the review gate reported them.
    pub findings: Vec<Value>,
}

impl RepairTurn {
    pub fn is_empty(&self) -> bool {
        self.failures.is_empty() && self.findings.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({"failures": self.failures, "findings": self.findings})
    }
}

fn list<'v>(v: &'v Value, path: &[&str]) -> Vec<&'v Value> {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(next) => cur = next,
            None => return Vec::new(),
        }
    }
    cur.as_array().map(|a| a.iter().collect()).unwrap_or_default()
}

/// Merges a test gate's and a review gate's results (v1 result shapes) into one repair turn.
pub fn merged_repair(test_result: &Value, review_result: &Value) -> RepairTurn {
    let failures = list(test_result, &["data", "failures"])
        .into_iter()
        .filter_map(|f| f.get("test").or(Some(f)).and_then(Value::as_str).map(str::to_string))
        .collect();
    let findings = list(review_result, &["data", "findings"])
        .into_iter()
        .cloned()
        .collect();
    RepairTurn { failures, findings }
}

/// What a re-review covers: the delta since the reviewed checkpoint, with the earlier findings attached.
pub fn rereview(reviewed_checkpoint: &str, head: &str, earlier: &[Value]) -> Value {
    json!({"diff_base": reviewed_checkpoint, "diff_head": head, "earlier_findings": earlier})
}

// ------------------------------------------------------------------------------------------- lead turns at the claim

/// The key of the claim reply that makes an implement step a turn of its run's lead session (`LeadSession`;
/// `kordlet_worker::execute::agent::LEAD_SESSION_KEY` holds the same literal). Only in the reply, never on the step:
/// a handback leaves v1 the step it would have queued.
///
/// `{"turn": "repair" | "integrate", "resume": {harness, session_id, worker_id, machine, cwd} | null, "brief":
/// HandoffBrief, "findings": {...} | null}`. `resume` is given only to the worker the session lives on, for the CLI
/// the step runs; the worker resumes it in the same working directory or not at all. Whatever it does, a session it
/// starts fresh gets the `brief` (facts of the journal, no agent prose), and the turn gets the `findings` of both gates
/// when both failed in the cycle being repaired.
pub const LEAD_SESSION_KEY: &str = "lead_session";

/// How long a lead turn waits for the lead's worker, from when it became claimable: while that worker is online and
/// could take it (busy, say), no other worker gets it. After this, or at once when the worker is offline, the step
/// goes to whoever may take it, and starts a fresh session there with the brief. Two minutes is short beside what a
/// cold session spends reading the codebase again, and never starves the step.
pub const LEAD_AFFINITY_S: f64 = 120.0;

fn text<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn contains(list: &Value, item: &str) -> bool {
    list.as_array()
        .is_some_and(|l| l.iter().any(|x| x.as_str() == Some(item)))
}

/// Seconds since the epoch at which a queued step became claimable: its creation, or the time recovery held it back
/// to, whichever is later.
fn claimable_since(job: &Value) -> f64 {
    let created = job
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(|t| kordlet_types::parse_rfc3339(&t.replace('Z', "+00:00")))
        .map_or(0.0, |t| t.0 as f64 / 1e6);
    let held = job.get("recovery_not_before").and_then(Value::as_f64).unwrap_or(0.0);
    created.max(held)
}

/// The run's lead and where it resumes, for a lead turn of the CLI that session ran: `None` for any other step, for a
/// run without an open lead, for a lead whose CLI saved nothing, or one of another CLI than the step's. A task repaired
/// in place by recovery (cycle 0) is a turn of the lead only when the lead's latest turn was that task.
fn lead_point(view: &dyn View, step: &Step) -> Option<ResumePoint> {
    let job = step.to_v1();
    if !session::is_lead_turn(&job) {
        return None;
    }
    let run = view.run(step.run_id())?.to_v1();
    let lead = session::lead_of_run(view, &run)?;
    let point = session::resume_of(&lead)?;
    let same_task =
        job.get("cycle").and_then(Value::as_i64).unwrap_or(0) > 0 || session::last_turn_step(&lead) == Some(step.id());
    (same_task && point.harness == text(&job, "harness")).then_some(point)
}

/// `LeadSession`: the workers that may take `step` now, of the eligible `found`. A lead turn goes to the worker its
/// lead session lives on when that worker is eligible. When it is not, the turn waits for it only when capacity alone
/// keeps it out: v1's eligibility of the step on that worker with no job counted (online, enrolled for the project and
/// the CLI, not pinned elsewhere, every gate; `controller.py:574`'s capacity-free check), the step not failed there
/// before, and its quota ledger admitting it. It waits less than [`LEAD_AFFINITY_S`] since the step became
/// claimable; otherwise, or when anything but capacity refuses the lead's worker, every eligible worker may take it.
/// Any other step's candidates are unchanged.
pub fn place(
    view: &dyn View,
    config: &Config,
    flags: &Flags,
    step: &Step,
    found: Vec<Worker>,
    now: TsUs,
) -> Vec<Worker> {
    let Some(point) = lead_point(view, step) else {
        return found;
    };
    if let Some(lead) = found.iter().find(|w| w.id() == point.worker_id) {
        return vec![lead.clone()];
    }
    let job = step.to_v1();
    let waited = now.0 as f64 / 1e6 - claimable_since(&job);
    if waited >= LEAD_AFFINITY_S || contains(&job["failed_workers"], &point.worker_id) {
        return found;
    }
    let (Some(lead), Some(run)) = (view.worker(&point.worker_id), view.run(step.run_id())) else {
        return found;
    };
    let busy_only = eligible_among(view, config, now, step, &run, std::slice::from_ref(&lead), &[])
        .is_ok_and(|w| w.iter().any(|w| w.id() == lead.id()))
        && Ledger::new(view, config, flags).admit(step, &lead, now) == Admission::Admit;
    if busy_only { Vec::new() } else { found }
}

/// The findings of both gates of the cycle a lead turn repairs, merged into one turn ([`merged_repair`]), when both
/// the cycle's test and its review failed: the structured failures and findings their results carry, and each gate's
/// summary (the test's is trusted command output, the review's the reviewer's words: both are data to the agent).
/// `None` when only one gate failed: the step's own prompt carries that one's evidence, as v1's does.
pub fn findings(view: &dyn View, run_id: &str, cycle: i64) -> Option<Value> {
    let steps: Vec<Value> = view.steps_of_run(run_id).iter().map(Step::to_v1).collect();
    let failed = |stage: &str| {
        steps
            .iter()
            .rev()
            .find(|s| {
                text(s, "stage") == stage
                    && s.get("cycle").and_then(Value::as_i64).unwrap_or(0) == cycle
                    && text(s, "status") == "failed"
            })
            .cloned()
    };
    let (test, review) = (failed("test")?, failed("review")?);
    let (test_result, review_result) = (&test["result"], &review["result"]);
    let merged = merged_repair(test_result, review_result);
    let clip = |v: &Value| -> String { text(v, "summary").chars().take(4000).collect() };
    let mut out = merged.to_json();
    out["test_summary"] = Value::from(clip(test_result));
    out["review_summary"] = Value::from(clip(review_result));
    Some(out)
}

/// `LeadSession`: the [`LEAD_SESSION_KEY`] value of a claim of `step` by `worker_id`, for a lead turn; `None` for any
/// other step. `resume` is set only when the lead session lives on `worker_id` ([`lead_point`]).
pub fn claim_turn(view: &dyn View, run: &Run, step: &Step, worker_id: &str) -> Option<Value> {
    let job = step.to_v1();
    if !session::is_lead_turn(&job) {
        return None;
    }
    let run_doc = run.to_v1();
    let brief = crate::handoff::brief_of_run(view, run.id(), &session::card_key(&run_doc));
    let cycle = job.get("cycle").and_then(Value::as_i64).unwrap_or(0);
    let findings = if cycle > 0 {
        findings(view, run.id(), cycle - 1)
    } else {
        None
    };
    let resume = lead_point(view, step)
        .filter(|p| p.worker_id == worker_id)
        .and_then(|p| serde_json::to_value(p).ok());
    Some(
        json!({"turn": session::turn_of(&job), "resume": resume, "brief": brief.to_json(),
        "findings": findings}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_stays_read_only_in_both_arrangements() {
        let shared = plan_arrangement(&json!({"per_turn_permission": true}));
        let separate = plan_arrangement(&json!({}));
        assert_eq!(shared, PlanArrangement::SharedReadOnlyTurn);
        assert_eq!(separate, PlanArrangement::SeparateReadOnlySession);
        assert_eq!((shared.permission(), separate.permission()), ("read_only", "read_only"));
    }

    #[test]
    fn evidence_globs_make_the_gates_sequential() {
        assert_eq!(gate_order(&json!({}), true), GateOrder::Parallel);
        assert_eq!(
            gate_order(&json!({"review_evidence_globs": ["coverage/*.xml"]}), true),
            GateOrder::TestsFirst
        );
        assert_eq!(
            gate_order(&json!({}), false),
            GateOrder::TestsFirst,
            "parity: sequential"
        );
    }

    #[test]
    fn failures_and_findings_merge_into_one_repair_turn_and_the_rereview_covers_the_delta() {
        let repair = merged_repair(
            &json!({"data": {"failures": [{"test": "test_export"}, "test_import"]}}),
            &json!({"data": {"findings": [{"file": "a.py", "line": 3, "severity": "high"}]}}),
        );
        assert_eq!(repair.failures, ["test_export", "test_import"]);
        assert_eq!(repair.findings.len(), 1);
        assert!(merged_repair(&json!({}), &json!({})).is_empty());
        let scope = rereview("abc", "def", &repair.findings);
        assert_eq!(scope["diff_base"], "abc");
        assert_eq!(scope["earlier_findings"][0]["file"], "a.py");
    }

    /// `LeadSession` through the real claim and completion: the lead is recorded when the implementation completes,
    /// and a repair's claim prefers its worker for a bounded time and carries the turn.
    mod lead_turns {
        use kordlet_types::{Event, Flag, Flags, NewEvent};
        use serde_json::{Value, json};

        use super::super::*;
        use crate::command::session::{self as sessions, lead_of_run};
        use crate::command::worker::Cmd as WorkerCmd;
        use crate::engine::Command;
        use crate::entities::worker::Worker;
        use crate::pipeline::testing::*;
        use crate::reply::Reply;

        fn session_id() -> String {
            ["0a1b2c3d", "0000", "4000", "8000", "00000000abcd"].join("-")
        }

        fn worker(world: &mut World, id: &str) {
            let doc = json!({"id": id, "machine": format!("host-{id}"), "harnesses": ["codex", "claude"],
                "projects": ["demo"], "capacity": 1, "registered_at": "2023-11-14T22:00:00+00:00"});
            world.view.put(&Worker::from_v1(&doc).unwrap());
            world.view.seen.insert(id.to_string(), world.now);
        }

        /// The worker is busy: its one slot runs a step of another run (leased for hours), and it stays online.
        fn busy(world: &mut World, id: &str) {
            let created = "2027-01-15T08:00:00+00:00";
            let run = json!({"id": "run-busy", "project": "demo", "status": "implementing", "idea": "other",
                "created_at": created});
            world.view.put(&crate::entities::run::Run::from_v1(&run).unwrap());
            let step_id = format!("job-busy-{id}");
            let step = json!({"id": step_id, "run_id": "run-busy", "project": "demo", "stage": "implement",
                "status": "running", "worker_id": id, "attempt": 1, "created_at": created});
            world.view.put(&crate::entities::step::Step::from_v1(&step).unwrap());
            let now = u64::try_from(world.now.0).unwrap();
            world.view.leases.insert(
                step_id.clone(),
                kordlet_types::LeaseState {
                    step: step_id,
                    attempt: 1,
                    token_hash: vec![0; 32],
                    lease_until_us: now + 36_000_000_000,
                    last_beat_us: now,
                },
            );
        }

        /// The worker no longer offers this project: refused for a reason other than capacity.
        fn unenrolled(world: &mut World, id: &str) {
            let mut doc = world.view.worker(id).unwrap().to_v1();
            doc["projects"] = json!([]);
            world.view.put(&Worker::from_v1(&doc).unwrap());
        }

        /// Both workers are seen now (the clock moved).
        fn beat(world: &mut World, ids: &[&str]) {
            for id in ids {
                world.view.seen.insert(id.to_string(), world.now);
            }
        }

        /// The claim of `worker`, through the router's ticket when the step names a harness: the router answers the
        /// claiming worker when it is offered, else the first candidate.
        fn claim(world: &mut World, worker: &str) -> Option<Value> {
            let cmd = |ticket: Option<String>| {
                Command::Worker(WorkerCmd::Claim {
                    worker_id: worker.to_string(),
                    interactive: false,
                    ticket,
                })
            };
            let decision = world.decide(cmd(None)).expect("claim");
            match decision.reply {
                Reply::Claim { job } => job,
                Reply::ClaimPending { ticket } => {
                    let request = decision
                        .outbox
                        .iter()
                        .find_map(|o| match o {
                            crate::engine::Outbound::RouteChoice { request, .. } => Some(request.clone()),
                            _ => None,
                        })
                        .expect("a routing request");
                    let offered = request["candidates"].as_array().cloned().unwrap_or_default();
                    let first = offered
                        .iter()
                        .find(|c| c["id"] == worker)
                        .or(offered.first())
                        .map_or(Value::Null, |c| c["id"].clone());
                    let harness = request["job"]["harness"].clone();
                    world
                        .decide(Command::Worker(WorkerCmd::RouteAnswered {
                            ticket: ticket.clone(),
                            answer: json!({"worker_id": first, "harness": harness}),
                        }))
                        .expect("answered");
                    match world.decide(cmd(Some(ticket))).expect("claim again").reply {
                        Reply::Claim { job } => job,
                        other => panic!("{other:?}"),
                    }
                }
                other => panic!("{other:?}"),
            }
        }

        fn complete(world: &mut World, worker: &str, job: &Value, result: Value) -> Vec<NewEvent> {
            let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result});
            world
                .decide(Command::Worker(WorkerCmd::Complete {
                    worker_id: worker.to_string(),
                    body: body.as_object().cloned().unwrap(),
                }))
                .expect("complete")
                .events
        }

        /// What the worker reports of a saved CLI session.
        fn saved(worker: &str, job: &Value, resumable: bool) -> Value {
            json!({"harness": job["harness"], "id": session_id(), "session_id": session_id(),
                "cwd": format!("/work/demo/{}/{}-attempt-1", job["run_id"].as_str().unwrap(), job["id"].as_str().unwrap()),
                "machine": format!("host-{worker}"), "worker_id": worker, "stage": "implement", "persistent": resumable,
                "resumable": resumable})
        }

        fn implemented(worker: &str, job: &Value, resumable: bool) -> Value {
            json!({"ok": true, "summary": "Implemented", "session_id": session_id(),
                "data": {"git": {"base_commit": A40, "head": A40}, "session": saved(worker, job, resumable)}})
        }

        fn failed_tests() -> Value {
            json!({"ok": false, "summary": "1 test failed: test_csv",
                "data": {"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 1}],
                         "git": {"base_commit": A40, "head": A40}}})
        }

        fn session_events(events: &[NewEvent]) -> usize {
            events.iter().filter(|e| matches!(e.event, Event::Session(_))).count()
        }

        /// A run whose implementation `alpha` completed with a saved session, and whose test then failed: its repair
        /// is queued. Answers the run id and the implementation's claim.
        fn at_repair(flags: Flags, resumable: bool) -> (World, String, Value) {
            let mut world = World::new();
            world.flags = flags;
            worker(&mut world, "alpha");
            worker(&mut world, "beta");
            let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
            world.plan(&run_id, one_task());
            let job = claim(&mut world, "alpha").expect("the implementation");
            assert_eq!(job["stage"], "implement");
            assert!(
                job.get(LEAD_SESSION_KEY).is_none(),
                "a plan's implementation is no lead turn"
            );
            let done = complete(&mut world, "alpha", &job, implemented("alpha", &job, resumable));
            let recorded = session_events(&done);
            assert_eq!(recorded, if world.flags.on(Flag::LeadSession) { 2 } else { 0 });
            let test = claim(&mut world, "alpha").expect("the test");
            assert_eq!(test["stage"], "test");
            complete(&mut world, "alpha", &test, failed_tests());
            let repair = world.step_of(&run_id, "implement");
            assert_eq!(repair.to_v1()["cycle"], 1, "the repair is queued");
            (world, run_id, job)
        }

        #[test]
        fn the_lead_session_is_recorded_when_the_implementation_completes() {
            let (world, run_id, job) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            let run = world.run(&run_id).to_v1();
            let lead = lead_of_run(&world.view, &run).expect("an open lead session");
            assert_eq!(lead.id, format!("lead-{}", job["id"].as_str().unwrap()));
            assert_eq!(
                lead.doc["card_id"],
                json!(run_id),
                "a run without a card is its own card"
            );
            assert_eq!(lead.doc["start"]["role"], "lead");
            assert_eq!(lead.doc["start"]["executor"], "codex");
            let point = sessions::resume_of(&lead).expect("a resume point");
            assert_eq!(
                (
                    point.worker_id.as_str(),
                    point.harness.as_str(),
                    point.session_id.clone()
                ),
                ("alpha", "codex", session_id())
            );
            assert!(point.cwd.ends_with("-attempt-1"));
            assert_eq!(lead.doc["turns"][0]["turn"], "implement");
            // The run's completion ends it.
            let mut world = world;
            let run = world.run(&run_id);
            let done = crate::pipeline::finish_run(
                &mut world.ctx(),
                &run,
                crate::entities::run::RunStatus::Completed,
                "Done",
                None,
            );
            assert_eq!(session_events(&done), 1);
            world.apply(&done);
            assert!(lead_of_run(&world.view, &world.run(&run_id).to_v1()).is_none());
            let ended = world.view.entity(crate::entities::session::KIND, &lead.id).unwrap();
            assert_eq!(ended["ended_reason"], sessions::CARD_DONE);
        }

        #[test]
        fn a_repair_waits_for_the_leads_worker_and_its_claim_carries_the_resume_and_the_brief() {
            let (mut world, run_id, job) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            let repair = world.step_of(&run_id, "implement");
            assert_eq!(
                repair.harness.as_deref(),
                Some("codex"),
                "the repair runs on the lead's CLI"
            );
            assert!(
                claim(&mut world, "beta").is_none(),
                "the lead's worker is online: beta waits"
            );
            let granted = claim(&mut world, "alpha").expect("the lead's worker takes the repair");
            assert_eq!(granted["id"].as_str(), Some(repair.id()));
            let turn = &granted[LEAD_SESSION_KEY];
            assert_eq!(turn["turn"], "repair");
            assert_eq!(turn["resume"]["session_id"], json!(session_id()));
            assert_eq!(turn["resume"]["worker_id"], "alpha");
            assert_eq!(
                turn["resume"]["cwd"],
                saved("alpha", &job, true)["cwd"],
                "the same directory the session ran in"
            );
            assert_eq!(turn["brief"]["card_id"], json!(run_id));
            assert!(turn["brief"]["steps"].as_array().is_some_and(|s| s.len() >= 3));
            assert!(turn["findings"].is_null(), "only the test failed");
            assert_eq!(granted["prompt"], repair.to_v1()["prompt"], "the step's prompt is v1's");
            let stored = world.view.step(repair.id()).unwrap().to_v1();
            assert!(stored.get(LEAD_SESSION_KEY).is_none(), "only in the reply");
            // The repair's own session becomes the next resume point.
            let mut done = implemented("alpha", &granted, true);
            done["data"]["session"]["session_id"] =
                json!(["0a1b2c3d", "0000", "4000", "8000", "0000000000ff"].join("-"));
            let events = complete(&mut world, "alpha", &granted, done);
            assert_eq!(session_events(&events), 1, "one turn, no new session");
            let lead = lead_of_run(&world.view, &world.run(&run_id).to_v1()).unwrap();
            assert_eq!(lead.doc["turns"][1]["turn"], "repair");
            assert_eq!(
                sessions::resume_of(&lead).unwrap().session_id,
                ["0a1b2c3d", "0000", "4000", "8000", "0000000000ff"].join("-")
            );
        }

        #[test]
        fn the_affinity_ends_after_its_bound_and_the_repair_starts_elsewhere_with_the_brief() {
            let (mut world, run_id, _) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            busy(&mut world, "alpha");
            assert!(
                claim(&mut world, "beta").is_none(),
                "the lead's worker is busy but online: the repair waits"
            );
            world.now = kordlet_types::TsUs(world.now.0 + (LEAD_AFFINITY_S as i64 - 5) * 1_000_000);
            beat(&mut world, &["alpha", "beta"]);
            assert!(claim(&mut world, "beta").is_none(), "still inside the bound");
            world.now = kordlet_types::TsUs(world.now.0 + (LEAD_AFFINITY_S as i64 + 1) * 1_000_000);
            beat(&mut world, &["alpha", "beta"]);
            let granted = claim(&mut world, "beta").expect("after the bound any worker takes it");
            let turn = &granted[LEAD_SESSION_KEY];
            assert!(
                turn["resume"].is_null(),
                "the session lives on alpha: beta starts fresh"
            );
            assert_eq!(turn["brief"]["card_id"], json!(run_id));
            assert!(
                turn["brief"]["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s[0] == "test" && s[1] == "failed")
            );
        }

        #[test]
        fn a_task_repaired_in_place_is_a_turn_per_attempt_and_moves_the_resume_point() {
            let (mut world, run_id, job) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            let id = job["id"].as_str().unwrap().to_string();
            let run = world.run(&run_id);
            let again = |world: &mut World, step: &crate::entities::step::Step| {
                let mut out = Vec::new();
                sessions::record_turn(&mut world.ctx(), &run, step, &mut out);
                world.apply(&out);
                session_events(&out)
            };
            let first = world.view.step(&id).unwrap();
            assert_eq!(again(&mut world, &first), 0, "the same attempt is recorded once");
            // Recovery repaired the task in place: the same step, its next attempt, a fresh session of its own.
            let fresh = ["0a1b2c3d", "0000", "4000", "8000", "0000000000ff"].join("-");
            let mut result = first.to_v1()["result"].clone();
            result["data"]["session"]["session_id"] = json!(fresh);
            let mut row = crate::pipeline::Row::of_step(&first);
            row.set("attempt", json!(first.attempt() + 1));
            row.set("recovery_action", json!("repair"));
            row.set("result", result);
            let mut out = Vec::new();
            row.put(&mut out);
            world.apply(&out);
            let repaired = world.view.step(&id).unwrap();
            assert_eq!(again(&mut world, &repaired), 1, "its own turn");
            assert_eq!(again(&mut world, &repaired), 0, "and only once");
            let lead = lead_of_run(&world.view, &world.run(&run_id).to_v1()).unwrap();
            assert_eq!(sessions::resume_of(&lead).unwrap().session_id, fresh);
            let turns = lead.doc["turns"].as_array().unwrap();
            assert_eq!(turns.last().unwrap()["turn"], "repair");
            assert_eq!(turns.last().unwrap()["attempt"], json!(first.attempt() + 1));
        }

        #[test]
        fn only_a_lead_kept_out_by_capacity_holds_the_repair() {
            let (mut world, _, _) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            world.view.seen.remove("alpha");
            let granted = claim(&mut world, "beta").expect("the lead's worker is offline");
            assert!(granted[LEAD_SESSION_KEY]["resume"].is_null());
            let (mut world, run_id, _) = at_repair(Flags::from_iter([Flag::LeadSession]), false);
            let lead = lead_of_run(&world.view, &world.run(&run_id).to_v1()).unwrap();
            assert_eq!(sessions::resume_of(&lead), None, "nothing to resume");
            let granted = claim(&mut world, "beta").expect("no affinity without a resume point");
            assert!(granted[LEAD_SESSION_KEY]["resume"].is_null());
            assert!(granted[LEAD_SESSION_KEY]["brief"].is_object());
            // A repair pinned to another worker does not wait for the lead's, busy as it is.
            let (mut world, run_id, _) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            busy(&mut world, "alpha");
            let mut row = crate::pipeline::Row::of_step(&world.step_of(&run_id, "implement"));
            row.set("requirements", json!({"worker_id": "beta"}));
            let mut out = Vec::new();
            row.put(&mut out);
            world.apply(&out);
            assert!(
                claim(&mut world, "beta").is_some(),
                "pinned to beta: no wait for the lead"
            );
            // The lead's worker refused for anything but capacity (here: no longer enrolled) is never waited for.
            let (mut world, _, _) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            unenrolled(&mut world, "alpha");
            assert!(claim(&mut world, "beta").is_some(), "never eligible: no wait");
        }

        #[test]
        fn with_the_flag_off_nothing_is_recorded_and_the_repair_claim_is_v1s() {
            let (mut off, run_id, _) = at_repair(Flags::none(), true);
            assert!(lead_of_run(&off.view, &off.run(&run_id).to_v1()).is_none());
            let granted = claim(&mut off, "beta").expect("any worker takes the repair at once");
            assert!(granted.get(LEAD_SESSION_KEY).is_none());
            // The same timeline in both worlds, the lead's worker busy until the bound passed: the claims differ only by
            // the turn (the session ids are the step's, so the two worlds drew the same ids).
            let (mut off, _, _) = at_repair(Flags::none(), true);
            let (mut on, _, _) = at_repair(Flags::from_iter([Flag::LeadSession]), true);
            for world in [&mut on, &mut off] {
                busy(world, "alpha");
                world.now = kordlet_types::TsUs(world.now.0 + (LEAD_AFFINITY_S as i64 + 1) * 1_000_000);
                beat(world, &["alpha", "beta"]);
            }
            let mut without = claim(&mut off, "beta").expect("granted");
            assert!(without.get(LEAD_SESSION_KEY).is_none());
            let mut with = claim(&mut on, "beta").expect("granted");
            assert!(with.as_object_mut().unwrap().remove(LEAD_SESSION_KEY).is_some());
            for job in [&mut with, &mut without] {
                for key in ["lease_token", "started_at", "lease_until"] {
                    job.as_object_mut().unwrap().remove(key);
                }
            }
            assert_eq!(with, without);
        }

        #[test]
        fn a_merged_turn_carries_both_gates_findings_and_an_integration_is_its_own_turn() {
            let mut world = World::new();
            let run_id = world.submit(json!({})).unwrap()["id"].as_str().unwrap().to_string();
            world.plan(&run_id, one_task());
            let code = world.step_of(&run_id, "implement");
            world.finish(code.id(), json!({"ok": true, "summary": "Implemented"}));
            let test = world.step_of(&run_id, "test");
            world.record(
                test.id(),
                json!({"ok": false, "summary": "1 failed", "data": {"failures": [{"test": "test_csv"}]}}),
            );
            assert_eq!(
                findings(&world.view, &run_id, 0),
                None,
                "one gate failed: no merged turn"
            );
            let run = world.run(&run_id);
            let (review, out) = crate::pipeline::queue_step(
                &mut world.ctx(),
                &run,
                "review",
                "Review",
                crate::pipeline::StepOptions::default(),
            )
            .unwrap();
            world.apply(&out);
            world.record(
                review.id(),
                json!({"ok": false, "summary": "Blocking: CSV escaping",
                    "data": {"findings": [{"file": "src/export.py", "line": 4, "severity": "P1"}]}}),
            );
            let merged = findings(&world.view, &run_id, 0).expect("both gates failed");
            assert_eq!(merged["failures"], json!(["test_csv"]));
            assert_eq!(merged["findings"][0]["file"], "src/export.py");
            assert_eq!(merged["test_summary"], "1 failed");
            assert_eq!(merged["review_summary"], "Blocking: CSV escaping");
            let integrate = json!({"stage": "implement", "cycle": 1, "title": sessions::COMBINE_TITLE});
            assert_eq!(sessions::turn_of(&integrate), "integrate");
            assert_eq!(sessions::turn_of(&json!({"stage": "implement", "cycle": 2})), "repair");
            assert_eq!(
                sessions::turn_of(&json!({"stage": "implement", "cycle": 0, "recovery_action": "repair"})),
                "repair"
            );
            assert_eq!(
                sessions::turn_of(&json!({"stage": "implement", "cycle": 0})),
                "implement"
            );
        }

        #[test]
        fn a_resume_point_comes_only_from_the_lease_holders_saved_session_record() {
            let job = json!({"id": "job-1", "run_id": "run-1", "harness": "codex"});
            let step = |session: Value| json!({"worker_id": "alpha", "harness": "codex", "result": {"data": {"session": session}}});
            assert!(sessions::resume_point(&step(saved("alpha", &job, true))).is_some());
            assert_eq!(sessions::resume_point(&step(saved("alpha", &job, false))), None);
            assert_eq!(
                sessions::resume_point(&step(saved("beta", &job, true))),
                None,
                "another worker's record"
            );
            for (key, bad) in [
                ("cwd", json!("relative/dir")),
                ("cwd", json!("/work/\u{7}bell")),
                ("session_id", json!("-starts-with-a-dash")),
                ("session_id", json!("has space")),
                ("harness", json!("claude")),
            ] {
                let mut s = saved("alpha", &job, true);
                s[key] = bad.clone();
                assert_eq!(sessions::resume_point(&step(s)), None, "{key}: {bad}");
            }
        }
    }
}
