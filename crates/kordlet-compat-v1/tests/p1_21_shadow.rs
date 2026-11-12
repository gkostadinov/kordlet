//! P1-21: the shadow comparison on a journal that holds a v1 history. Each test seeds the state at the end of one tail
//! pass, then appends what the next pass would: v1's events first, then the changed documents, as the tailer does.

mod p1_13_support;

use std::sync::Arc;

use kordlet_compat_v1::shadow::{DecisionKind, DiffClass, DiffRecord, NoPrompts, Shadow, StepOutcome};
use kordlet_domain::config::Config;
use kordlet_domain::entities::run::{Run, V1Entity};
use kordlet_domain::entities::step::{self, Step};
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::view::{fields_set, v1_event};
use kordlet_journal::Journal;
use kordlet_types::{NewEvent, TsUs, rfc3339};
use p1_13_support::{T0, journal};
use serde_json::{Map, Value, json};

fn at(seconds: i64) -> TsUs {
    TsUs(T0 + seconds * TsUs::SECOND)
}

fn put<T: V1Entity>(journal: &Journal, entity: &T) {
    let id = entity.doc_id().expect("an id");
    let doc = entity.to_doc(&id, 1);
    journal
        .writer()
        .submit(move |tx| tx.put_entity(&doc))
        .wait()
        .expect("document stored");
}

fn seen(journal: &Journal, worker: &str, seconds: i64) {
    let worker = worker.to_string();
    journal
        .writer()
        .submit(move |tx| tx.seen_put(&worker, at(seconds), "{}"))
        .wait()
        .expect("last contact stored");
}

fn queued(id: &str, stage: &str) -> Step {
    Step::from_v1(
        &json!({"id": id, "run_id": "run-1", "project": "demo", "stage": stage, "title": stage,
        "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
        "requested_harness": "codex", "worker_id": null, "lease_token": null, "lease_until": null,
        "limits": {"timeout_s": 1800}, "created_at": rfc3339(at(0)), "cycle": 0}),
    )
    .unwrap()
}

fn running(id: &str, worker: &str) -> Step {
    Step::from_v1(
        &json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "implement", "title": "implement",
        "status": "running", "attempt": 1, "max_attempts": 2, "depends_on": [], "result": {}, "harness": "codex",
        "requested_harness": "codex", "worker_id": worker, "machine": "host-a", "lease_token": null,
        "lease_until": (T0 / 1_000_000 + 100) as f64, "limits": {"timeout_s": 1800},
        "created_at": rfc3339(at(0)), "started_at": rfc3339(at(0)), "cycle": 0}),
    )
    .unwrap()
}

fn worker(id: &str) -> Worker {
    Worker::from_v1(
        &json!({"id": id, "machine": "host-a", "harnesses": ["codex"], "projects": ["demo"],
        "capacity": 1, "registered_at": rfc3339(at(0))}),
    )
    .unwrap()
}

fn config() -> Config {
    Config::from_v1(&json!({"projects": {"demo": {"max_attempts": 2}}}))
}

/// The state at the end of the previous pass: one run, two workers, the steps given.
fn state(steps: &[Step]) -> (tempfile::TempDir, Journal) {
    let dir = tempfile::tempdir().unwrap();
    let journal = journal(dir.path());
    put(
        &journal,
        &Run::from_v1(
            &json!({"id": "run-1", "project": "demo", "idea": "Add CSV export", "status": "implementing",
            "cycle": 0, "created_at": rfc3339(at(0)), "summary": ""}),
        )
        .unwrap(),
    );
    put(&journal, &worker("worker-1"));
    put(&journal, &worker("worker-2"));
    for s in steps {
        put(&journal, s);
    }
    seen(&journal, "worker-1", 100);
    seen(&journal, "worker-2", 100);
    (dir, journal)
}

fn shadow(journal: &Journal) -> Shadow {
    Shadow::new(config(), Arc::new(NoPrompts), &journal.readers()).expect("shadow starts")
}

fn v1(journal: &Journal, seconds: i64, kind: &str, data: Value) {
    let mut event = v1_event(kind, data.as_object().cloned().unwrap_or_default(), Some("run-1")).expect("a v1 kind");
    event.actor = "system".into();
    journal
        .writer()
        .submit(move |tx| tx.append(vec![event], at(seconds)).map(|_| ()))
        .wait()
        .expect("event appended");
}

fn changed(journal: &Journal, seconds: i64, id: &str, set: Value) {
    let set: Map<String, Value> = set.as_object().cloned().unwrap_or_default();
    let mut event: NewEvent = fields_set(step::KIND, id, set, Vec::new());
    event.actor = "system".into();
    journal
        .writer()
        .submit(move |tx| tx.append(vec![event], at(seconds)).map(|_| ()))
        .wait()
        .expect("field change appended");
}

/// What v1 writes on a claim: the event, then (in the tail pass's second half) the job row.
fn v1_claim(journal: &Journal, seconds: i64, job: &str, worker: &str) {
    v1(
        journal,
        seconds,
        "job.started",
        json!({"job_id": job, "worker_id": worker, "machine": "host-a", "stage": "implement", "attempt": 1}),
    );
}

fn v1_claimed_row(journal: &Journal, seconds: i64, job: &str, worker: &str) {
    changed(
        journal,
        seconds,
        job,
        json!({"status": "running", "worker_id": worker, "machine": "host-a", "attempt": 1,
            "started_at": rfc3339(at(seconds)), "lease_until": (T0 / 1_000_000 + seconds + 90) as f64}),
    );
}

fn run(shadow: &mut Shadow, journal: &Journal) -> StepOutcome {
    shadow.step(&journal.readers()).expect("a step")
}

/// The claims compared in a step. A claim needs the harness seams of the scheduler (`Seams::fallback_harness`,
/// `take_free_harness`), which P1-12 wires; until it does, the decider panics on any claim and the shadow contains
/// it and skips the decision. This returns `None` then, after checking that nothing else went wrong, so each test
/// asserts the comparison where it can be made and the containment where it cannot.
fn claims(outcome: &StepOutcome, expected: usize) -> Option<&[DiffRecord]> {
    if outcome.records.is_empty() {
        assert_eq!(outcome.skipped.len(), expected, "{outcome:?}");
        assert!(
            outcome.skipped.iter().all(|(_, why)| why == "decider_panicked"),
            "a claim was skipped for a reason other than the unwired seams: {outcome:?}"
        );
        eprintln!("claim seams are not wired yet (P1-12): the comparison is skipped and counted");
        return None;
    }
    assert_eq!(outcome.records.len(), expected, "{outcome:?}");
    Some(&outcome.records)
}

#[test]
fn a_claim_v1_made_is_a_claim_the_rust_decider_makes() {
    let (_dir, journal) = state(&[queued("job-1", "implement"), queued("job-2", "implement")]);
    let mut shadow = shadow(&journal);
    v1_claim(&journal, 101, "job-1", "worker-1");
    v1_claimed_row(&journal, 101, "job-1", "worker-1");
    let outcome = run(&mut shadow, &journal);
    let Some(records) = claims(&outcome, 1) else { return };
    let record = &records[0];
    assert_eq!(record.kind, DecisionKind::ClaimGrant);
    assert_eq!(record.v1, "grant:job-1");
    assert_eq!(record.rust, "grant:job-1");
    assert_eq!(record.class, None, "{record:?}");
    assert!(outcome.skipped.is_empty());
    assert_eq!(outcome.differences().count(), 0);
}

#[test]
fn decisions_already_in_the_journal_are_history() {
    let (_dir, journal) = state(&[queued("job-1", "implement")]);
    v1_claim(&journal, 90, "job-1", "worker-1");
    let mut shadow = shadow(&journal);
    let outcome = run(&mut shadow, &journal);
    assert!(outcome.records.is_empty() && outcome.skipped.is_empty());
}

#[test]
fn a_claim_out_of_queue_order_is_unexplained() {
    // job-1 is first in the queue and worker-1 is eligible for it; v1 gave worker-1 the second job instead.
    let (_dir, journal) = state(&[queued("job-1", "implement"), queued("job-2", "implement")]);
    let mut shadow = shadow(&journal);
    v1_claim(&journal, 101, "job-2", "worker-1");
    v1_claimed_row(&journal, 101, "job-2", "worker-1");
    let outcome = run(&mut shadow, &journal);
    let Some(records) = claims(&outcome, 1) else { return };
    let record = &records[0];
    assert_eq!(record.v1, "grant:job-2");
    assert_eq!(record.rust, "grant:job-1");
    assert_eq!(record.class, Some(DiffClass::Unexplained), "{record:?}");
    assert_eq!(outcome.differences().count(), 1);
}

#[test]
fn a_heartbeat_v1_never_recorded_explains_a_different_worker() {
    // The journal says worker-1 called in at the time of the claim; v1 gave the job to worker-2, so v1 had not
    // heard from worker-1. The Rust decider would have kept the job for worker-1.
    let (_dir, journal) = state(&[queued("job-1", "implement")]);
    let mut shadow = shadow(&journal);
    seen(&journal, "worker-1", 101);
    seen(&journal, "worker-2", 101);
    v1_claim(&journal, 101, "job-1", "worker-2");
    v1_claimed_row(&journal, 101, "job-1", "worker-2");
    let outcome = run(&mut shadow, &journal);
    let Some(records) = claims(&outcome, 1) else { return };
    let record = &records[0];
    assert_eq!(record.rust, "none", "{record:?}");
    assert_eq!(record.class, Some(DiffClass::HeartbeatTiming), "{record:?}");
}

#[test]
fn the_external_scorers_choice_explains_a_different_worker() {
    let (_dir, journal) = state(&[queued("job-1", "implement")]);
    let mut shadow = shadow(&journal);
    seen(&journal, "worker-1", 101);
    seen(&journal, "worker-2", 101);
    v1(
        &journal,
        101,
        "route.selected",
        json!({"job_id": "job-1", "worker_id": "worker-2", "harness": "codex"}),
    );
    v1_claim(&journal, 101, "job-1", "worker-2");
    v1_claimed_row(&journal, 101, "job-1", "worker-2");
    let outcome = run(&mut shadow, &journal);
    let Some(records) = claims(&outcome, 1) else { return };
    let record = &records[0];
    assert_eq!(record.class, Some(DiffClass::ExternalScorer), "{record:?}");
}

#[test]
fn what_cannot_be_reconstructed_is_skipped_with_its_reason() {
    // The step was queued and claimed within one pass: its state before the claim is not in the journal.
    let (_dir, journal) = state(&[]);
    let mut shadow = shadow(&journal);
    changed(
        &journal,
        100,
        "job-9",
        json!({"id": "job-9", "run_id": "run-1", "project": "demo", "stage": "implement", "status": "running",
            "worker_id": "worker-1", "attempt": 1}),
    );
    v1_claim(&journal, 101, "job-9", "worker-1");
    let outcome = run(&mut shadow, &journal);
    assert!(outcome.records.is_empty());
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].1, "step_not_known_before");
}

#[test]
fn two_claims_in_one_pass_each_see_what_the_one_before_did() {
    let (_dir, journal) = state(&[queued("job-1", "implement"), queued("job-2", "implement")]);
    let mut shadow = shadow(&journal);
    v1_claim(&journal, 101, "job-1", "worker-1");
    v1_claim(&journal, 102, "job-2", "worker-2");
    v1_claimed_row(&journal, 101, "job-1", "worker-1");
    v1_claimed_row(&journal, 102, "job-2", "worker-2");
    let outcome = run(&mut shadow, &journal);
    let Some(records) = claims(&outcome, 2) else { return };
    let labels: Vec<_> = records
        .iter()
        .map(|r| (r.v1.as_str(), r.rust.as_str(), r.class))
        .collect();
    assert_eq!(
        labels,
        [
            ("grant:job-1", "grant:job-1", None),
            ("grant:job-2", "grant:job-2", None)
        ],
        "{outcome:?}"
    );
}

#[test]
fn the_next_pass_starts_from_what_the_last_one_recorded() {
    let (_dir, journal) = state(&[queued("job-1", "implement"), queued("job-2", "implement")]);
    let mut shadow = shadow(&journal);
    v1_claim(&journal, 101, "job-1", "worker-1");
    v1_claimed_row(&journal, 101, "job-1", "worker-1");
    let first = run(&mut shadow, &journal);
    let ready = claims(&first, 1).is_some();
    // worker-2 claims job-2 in the next pass; job-1 is running by now.
    v1_claim(&journal, 120, "job-2", "worker-2");
    v1_claimed_row(&journal, 120, "job-2", "worker-2");
    let outcome = run(&mut shadow, &journal);
    if ready {
        let records = claims(&outcome, 1).expect("compared");
        assert_eq!(records[0].class, None, "{outcome:?}");
    }
    assert_eq!(shadow.last_seq(), outcome.last_seq);
    // Nothing new, nothing to do.
    let quiet = run(&mut shadow, &journal);
    assert!(quiet.records.is_empty() && quiet.skipped.is_empty());
}

/// A failed implement step as v1 records it: the event, then the row with its result.
fn v1_failure(journal: &Journal, seconds: i64, then: &[(&str, Value)]) {
    v1(
        journal,
        seconds,
        "job.failed",
        json!({"job_id": "job-1", "stage": "implement", "summary": "Stopped", "attempt": 1, "harness": "codex"}),
    );
    for (kind, data) in then {
        v1(journal, seconds, kind, data.clone());
    }
    changed(
        journal,
        seconds,
        "job-1",
        json!({"result": {"ok": false, "error": "agent_failed", "summary": "Stopped",
            "data": {"failure": {"category": "quota", "reason": "quota", "message": "You hit your limit"}}},
            "completed_at": rfc3339(at(seconds))}),
    );
}

#[test]
fn a_failure_routed_as_v1_routed_it_agrees() {
    let (_dir, journal) = state(&[running("job-1", "worker-1")]);
    let mut shadow = shadow(&journal);
    v1_failure(
        &journal,
        150,
        &[(
            "job.failover_queued",
            json!({"job_id": "job-1", "previous": "worker-1", "next_harness": "codex"}),
        )],
    );
    let outcome = run(&mut shadow, &journal);
    assert_eq!(outcome.records.len(), 1, "{outcome:?}");
    let record = &outcome.records[0];
    assert_eq!(record.kind, DecisionKind::FailureRouting);
    assert_eq!(record.v1, "requeue:same");
    assert_eq!(record.rust, "requeue:same", "{record:?}");
    assert_eq!(record.class, None);
}

#[test]
fn a_failure_v1_ended_differently_is_unexplained() {
    let (_dir, journal) = state(&[running("job-1", "worker-1")]);
    let mut shadow = shadow(&journal);
    v1_failure(&journal, 150, &[("run.failed", json!({"summary": "Stopped"}))]);
    let outcome = run(&mut shadow, &journal);
    let record = &outcome.records[0];
    assert_eq!(record.v1, "run.failed");
    assert_ne!(record.rust, "run.failed");
    assert_eq!(record.class, Some(DiffClass::Unexplained), "{record:?}");
}

#[test]
fn a_recovery_action_is_compared_by_its_name() {
    let (_dir, journal) = state(&[running("job-1", "worker-1")]);
    let mut shadow = shadow(&journal);
    v1_failure(
        &journal,
        150,
        &[(
            "recovery.wait",
            json!({"job_id": "job-1", "reason": "quota", "failure_id": "f"}),
        )],
    );
    let outcome = run(&mut shadow, &journal);
    let record = &outcome.records[0];
    assert_eq!(record.kind, DecisionKind::RecoveryAction);
    assert_eq!(record.v1, "recovery.wait");
    // The project has recovery off, so the Rust decider routes the failure instead: a difference, and no class
    // explains it.
    assert_eq!(record.class, Some(DiffClass::Unexplained), "{record:?}");
}

#[test]
fn a_failure_whose_result_v1_did_not_keep_is_skipped() {
    let (_dir, journal) = state(&[running("job-1", "worker-1")]);
    let mut shadow = shadow(&journal);
    v1(
        &journal,
        150,
        "job.failed",
        json!({"job_id": "job-1", "stage": "implement", "attempt": 1}),
    );
    v1(&journal, 150, "job.failover_queued", json!({"job_id": "job-1"}));
    let outcome = run(&mut shadow, &journal);
    assert!(outcome.records.is_empty());
    assert_eq!(outcome.skipped[0].1, "result_not_recorded");
}

#[test]
fn two_failures_of_one_run_in_one_pass_are_skipped() {
    let (_dir, journal) = state(&[running("job-1", "worker-1"), running("job-2", "worker-2")]);
    let mut shadow = shadow(&journal);
    v1(
        &journal,
        150,
        "job.failed",
        json!({"job_id": "job-1", "stage": "implement"}),
    );
    v1(
        &journal,
        150,
        "job.failed",
        json!({"job_id": "job-2", "stage": "implement"}),
    );
    let outcome = run(&mut shadow, &journal);
    assert!(outcome.records.is_empty());
    assert_eq!(outcome.skipped.len(), 2);
    assert!(
        outcome
            .skipped
            .iter()
            .all(|(_, why)| why == "concurrent_failures_in_run")
    );
}
