//! Package P0-02: golden vectors and round trips for the shared vocabulary.

use kordlet_types::canonical::canonical_string;
use kordlet_types::event::{GENESIS_PREV_HASH, is_tombstone, payload_sha256, tombstone};
use kordlet_types::events::opaque::OpaqueEvent;
use kordlet_types::events::v1::{V1Event, V1Kind};
use kordlet_types::failure::{
    CODES, V1_GATE_REASONS, V1_PROVIDER_CODES, V1_REASONS, V1Outcome, classify_v1_reason, from_v1_provider_code,
    from_v1_reason,
};
use kordlet_types::hash::{sha256_hex, to_hex};
use kordlet_types::ids::{id_time, is_new_id};
use kordlet_types::session::Known;
use kordlet_types::{Entropy, Envelope, Event, FailureClass, TsUs, canonical_json, new_id};
use proptest::prelude::*;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------------------------
// Canonical JSON golden vectors.

#[test]
fn canonical_json_golden_vectors() {
    let cases: &[(Value, &str)] = &[
        (json!(null), "null"),
        (json!(true), "true"),
        (json!(0), "0"),
        (json!(-17), "-17"),
        (json!(""), "\"\""),
        (json!([]), "[]"),
        (json!({}), "{}"),
        (json!({"b": 2, "a": 1}), r#"{"a":1,"b":2}"#),
        (
            json!({"a": {"d": [3, 2, {"f": 1, "e": 0}], "c": null}}),
            r#"{"a":{"c":null,"d":[3,2,{"e":0,"f":1}]}}"#,
        ),
        (
            json!({"aa": 1, "a": 2, "a\u{0}": 3, "B": 4}),
            "{\"B\":4,\"a\":2,\"a\\u0000\":3,\"aa\":1}",
        ),
        (
            json!("line\nbreak\ttab \"quote\" back\\slash \u{1f}"),
            r#""line\nbreak\ttab \"quote\" back\\slash \u001f""#,
        ),
        (json!("é ☃ 😀 /"), "\"é ☃ 😀 /\""),
        (
            json!({"ts_us": 1_794_472_200_123_456_i64, "seq": 1}),
            r#"{"seq":1,"ts_us":1794472200123456}"#,
        ),
    ];
    for (value, expected) in cases {
        assert_eq!(canonical_string(value), *expected, "{value}");
        assert_eq!(canonical_json(value), expected.as_bytes());
    }
}

#[test]
fn canonical_json_digest_golden_vector() {
    let value = json!({"kind": "run.created", "data": {"project": "demo", "source": "web"}, "n": [1, 2, 3]});
    assert_eq!(
        canonical_string(&value),
        r#"{"data":{"project":"demo","source":"web"},"kind":"run.created","n":[1,2,3]}"#
    );
    assert_eq!(
        sha256_hex(&canonical_json(&value)),
        sha256_hex(br#"{"data":{"project":"demo","source":"web"},"kind":"run.created","n":[1,2,3]}"#)
    );
    assert_eq!(
        sha256_hex(&canonical_json(&value)),
        "37deb5f281c27f7d6be6d60a12966e12d4d59719ebbf371bc105708e9bebd15b"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The envelope hash.

fn sample_envelope() -> Envelope {
    let mut e = Envelope {
        seq: 42,
        v1_cursor: Some(41_000),
        id: "evt-01a1cee0c7bb00000000000000000001".to_string(),
        ts: TsUs(1_794_472_200_123_456),
        stream: "run:run-1".to_string(),
        stream_rev: 3,
        kind: "run.created".to_string(),
        ver: 1,
        actor: "owner".to_string(),
        cause: Some("cmd-1".to_string()),
        corr: None,
        epoch: 2,
        payload: json!({"data": {"project": "demo", "source": "web"}, "run_id": "run-1"}),
        payload_sha256: [0; 32],
        prev_hash: GENESIS_PREV_HASH,
        hash: [0; 32],
    };
    e.seal();
    e
}

#[test]
fn envelope_hash_golden_vector() {
    let e = sample_envelope();
    assert_eq!(
        canonical_string(&e.header()),
        concat!(
            r#"{"actor":"owner","cause":"cmd-1","corr":null,"epoch":2,"#,
            r#""id":"evt-01a1cee0c7bb00000000000000000001","kind":"run.created","#,
            r#""payload_sha256":"PAYLOAD","#,
            r#""prev_hash":"0000000000000000000000000000000000000000000000000000000000000000","#,
            r#""seq":42,"stream":"run:run-1","stream_rev":3,"ts_us":1794472200123456,"v1_cursor":41000,"ver":1}"#
        )
        .replace("PAYLOAD", &to_hex(&e.payload_sha256))
    );
    assert_eq!(
        to_hex(&e.payload_sha256),
        sha256_hex(br#"{"data":{"project":"demo","source":"web"},"run_id":"run-1"}"#)
    );
    assert_eq!(
        to_hex(&e.payload_sha256),
        "e42c40292c83b821255c53b24261998bb0fb5e3aa2e830ac53ab0b90c4a386b2"
    );
    assert_eq!(
        to_hex(&e.hash),
        "73eaeb2087d98da5337dca03c97dbd179d462eb089a9c7f0ecb624c620edeaf7"
    );
    assert!(e.hash_ok() && e.payload_ok());
}

#[test]
fn envelope_hash_covers_every_header_field_and_the_payload_digest() {
    let base = sample_envelope();
    type Mutation = Box<dyn Fn(&mut Envelope)>;
    let mutations: Vec<Mutation> = vec![
        Box::new(|e| e.seq += 1),
        Box::new(|e| e.v1_cursor = None),
        Box::new(|e| e.id.push('x')),
        Box::new(|e| e.ts = TsUs(e.ts.0 + 1)),
        Box::new(|e| e.stream.push('x')),
        Box::new(|e| e.stream_rev += 1),
        Box::new(|e| e.kind.push('x')),
        Box::new(|e| e.ver += 1),
        Box::new(|e| e.actor.push('x')),
        Box::new(|e| e.cause = None),
        Box::new(|e| e.corr = Some("card-1".into())),
        Box::new(|e| e.epoch += 1),
        Box::new(|e| e.payload_sha256[0] ^= 1),
        Box::new(|e| e.prev_hash[31] ^= 1),
    ];
    for (i, mutate) in mutations.iter().enumerate() {
        let mut e = base.clone();
        mutate(&mut e);
        assert_ne!(e.compute_hash(), base.hash, "mutation {i} left the hash unchanged");
        assert!(!e.hash_ok(), "mutation {i}");
    }
    // Changing the payload text without its digest is detected by the digest, not the chain.
    let mut tampered = base.clone();
    tampered.payload["data"]["project"] = json!("other");
    assert!(tampered.hash_ok());
    assert!(!tampered.payload_ok());
}

#[test]
fn redaction_tombstone_keeps_the_hash() {
    let original = sample_envelope();
    let mut redacted = original.clone();
    redacted.payload = tombstone("secret slipped past redaction", TsUs(1_794_472_300_000_000), "owner");
    assert!(is_tombstone(&redacted.payload));
    assert_eq!(redacted.compute_hash(), original.hash);
    assert!(redacted.hash_ok());
    assert!(redacted.payload_ok());
    assert_ne!(payload_sha256(&redacted.payload), redacted.payload_sha256);
    match redacted.event().unwrap() {
        Event::Opaque(o) => assert_eq!(o.kind, "run.created"),
        other => panic!("a redacted row reads as opaque, got {other:?}"),
    }
}

/// A payload with computed floats (route propensities, v1 usage costs) still verifies after its canonical text is
/// read back, so a reload never raises a false tamper alarm.
#[test]
fn a_sealed_float_payload_verifies_after_a_reload() {
    let floats = [
        1_175_459.750_403_457_3,
        992_432_532_850.576_5,
        0.1 + 0.2,
        1.0 / 3.0,
        f64::MIN_POSITIVE,
        f64::MAX,
        -2.225_073_858_507_201e-308,
        5e-324,
    ];
    let mut e = sample_envelope();
    e.payload = json!({"propensities": floats, "usage": {"cost_usd": 0.000_123_456_789_012_345_67}});
    e.seal();
    let text = canonical_json(&e.payload);
    let mut reloaded = e.clone();
    reloaded.payload = serde_json::from_slice(&text).unwrap();
    assert_eq!(canonical_json(&reloaded.payload), text);
    assert!(reloaded.payload_ok() && reloaded.hash_ok());
    let back: Vec<f64> = serde_json::from_value(reloaded.payload["propensities"].clone()).unwrap();
    assert_eq!(
        back.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
        floats.map(f64::to_bits)
    );
}

#[test]
fn chained_envelopes_link_by_prev_hash() {
    let first = sample_envelope();
    let mut second = sample_envelope();
    second.seq = 43;
    second.prev_hash = first.hash;
    second.seal();
    assert!(second.hash_ok());
    assert_ne!(second.hash, first.hash);
}

// ---------------------------------------------------------------------------------------------------------------
// v1 events.

/// A sample payload for every v1 kind, with the data keys v1 writes for it.
fn v1_samples() -> Vec<(&'static str, Option<&'static str>, Value)> {
    let run = Some("run-1");
    vec![
        ("controller.started", None, json!({"version": "1.0.0"})),
        ("controller.paused", None, json!({})),
        ("controller.resumed", None, json!({})),
        (
            "execution.defaults_updated",
            None,
            json!({"harnesses": ["codex", "claude"], "applies_to": "new"}),
        ),
        (
            "history.updated",
            run,
            json!({"card_id": "card-1", "project": "demo", "verified": false}),
        ),
        (
            "history.imported",
            run,
            json!({"card_id": "card-1", "project": "demo", "verified": false}),
        ),
        ("hub_intake.available", None, json!({"reason": null})),
        ("hub_intake.unavailable", None, json!({"reason": "hub_unavailable"})),
        (
            "node.enrolled",
            None,
            json!({"node_id": "node-1", "machine": "host-a", "projects": ["demo"], "actor": "owner"}),
        ),
        ("node.enabled", None, json!({"node_id": "node-1", "actor": "owner"})),
        ("node.draining", None, json!({"node_id": "node-1", "actor": "owner"})),
        ("node.revoked", None, json!({"node_id": "node-1", "actor": "owner"})),
        (
            "node.execution_updated",
            None,
            json!({"node_id": "node-1", "harnesses": ["codex"], "applies_to": "all"}),
        ),
        (
            "worker.registered",
            None,
            json!({"worker_id": "worker-1", "machine": "host-a"}),
        ),
        (
            "worker.progress",
            run,
            json!({"harness": "codex", "event_type": "item", "events_seen": 3, "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "worker.session.started",
            run,
            json!({"harness": "claude", "session_id": "s-1", "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "worker.command.started",
            run,
            json!({"stage": "test", "index": 1, "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "worker.command.completed",
            run,
            json!({"stage": "test", "index": 1, "returncode": 0, "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "worker.reservation",
            run,
            json!({"state": "held", "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "worker.artifact.created",
            run,
            json!({"name": "bundle", "job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "artifact.created",
            run,
            json!({"id": "art-1", "job_id": "job-1", "size": 1024, "sha256": "ab".repeat(32)}),
        ),
        ("run.created", run, json!({"project": "demo", "source": "web"})),
        (
            "run.completed",
            run,
            json!({"summary": "Implementation passed configured tests and independent review."}),
        ),
        ("run.failed", run, json!({"summary": "Failed"})),
        ("run.blocked", run, json!({"summary": "Blocked"})),
        ("run.cancelled", run, json!({"summary": "Cancelled"})),
        (
            "run.continuation_created",
            run,
            json!({"source_run_id": "run-0", "source_head": "a".repeat(40), "card_id": "card-1", "seed_mode": "head"}),
        ),
        (
            "run.retry_requested",
            run,
            json!({"job_id": "job-1", "stage": "implement", "next_attempt": 2, "resumed_jobs": [], "actor": "owner"}),
        ),
        (
            "run.repair_requested",
            run,
            json!({"source_job_id": "job-1", "job_id": "job-2", "checkpoint_job_id": null, "checkpoint_head": null, "new_cycle": 2, "operator_repair_count": 1, "origin_job_id": "job-1", "actor": "owner"}),
        ),
        (
            "plan.accepted",
            run,
            json!({"tasks": [{"title": "Do it"}], "summary": "One task"}),
        ),
        (
            "plan.submitted_external",
            run,
            json!({"harness": "claude", "source": "brain"}),
        ),
        (
            "job.queued",
            run,
            json!({"job_id": "job-1", "stage": "plan", "title": "Plan"}),
        ),
        (
            "job.started",
            run,
            json!({"job_id": "job-1", "worker_id": "worker-1", "machine": "host-a", "stage": "plan", "attempt": 1}),
        ),
        (
            "job.succeeded",
            run,
            json!({"job_id": "job-1", "stage": "plan", "summary": "ok", "usage": {"input_tokens": 10}, "session_id": null, "harness": "codex", "attempt": 1}),
        ),
        (
            "job.failed",
            run,
            json!({"job_id": "job-1", "stage": "test", "summary": "tests failed", "usage": {}, "session_id": null, "harness": null, "attempt": 1}),
        ),
        (
            "job.blocked",
            run,
            json!({"job_id": "job-1", "stage": "answer", "reason": "dispatch_blocked", "source": "controller"}),
        ),
        ("job.cancel_acknowledged", run, json!({"job_id": "job-1"})),
        (
            "job.dispatch_blocked",
            run,
            json!({"job_id": "job-1", "stage": "implement", "reason": "workspace_policy", "message": "No worker", "attempt": 1}),
        ),
        (
            "job.failover_queued",
            run,
            json!({"job_id": "job-1", "previous": "codex", "next_harness": "claude"}),
        ),
        (
            "job.harness_fallback",
            run,
            json!({"job_id": "job-1", "stage": "plan", "from": "codex", "to": "claude", "reason": "unavailable"}),
        ),
        (
            "job.lease_expired",
            run,
            json!({"job_id": "job-1", "worker_id": "worker-1"}),
        ),
        (
            "job.publication_pending",
            run,
            json!({"job_id": "job-1", "stage": "merge", "summary": "PR open", "usage": {}, "session_id": null, "harness": null, "attempt": 1}),
        ),
        (
            "job.steer",
            run,
            json!({"job_id": "job-1", "steer_id": "steer-1", "mode": "queue"}),
        ),
        (
            "job.steer_updated",
            run,
            json!({"job_id": "job-1", "steering": [{"id": "steer-1", "status": "delivered"}]}),
        ),
        (
            "job.screen_requeued",
            run,
            json!({"job_id": "job-1", "stage": "implement", "reason": "owner_present", "message": "The owner is using the screen", "attempt": 1}),
        ),
        (
            "job.computer_use_requeued",
            run,
            json!({"job_id": "job-1", "stage": "implement", "reason": "apps_pending", "message": "Waiting for your approval to use Safari on mac-1", "names": ["Safari"], "worker_id": "worker-1", "attempt": 1}),
        ),
        (
            "job.restart_requested",
            run,
            json!({"job_id": "job-1", "stage": "implement", "attempt": 1, "worker_id": "worker-1", "harness": "codex", "next_harness": "codex", "actor": "owner"}),
        ),
        (
            "job.reassigned",
            run,
            json!({"job_id": "job-1", "stage": "implement", "status": "queued", "machine": "win-box", "harness": "codex", "previous_harness": "claude", "restart": false, "actor": "owner"}),
        ),
        (
            "job.restart_queued",
            run,
            json!({"job_id": "job-1", "stage": "implement", "attempt": 1, "reason": "owner_restart", "message": "Restarting implementation on the current settings; its work is kept", "harness": "codex", "next_harness": "codex", "checkpoint_head": "a".repeat(40)}),
        ),
        (
            "route.selected",
            run,
            json!({"job_id": "job-1", "worker_id": "worker-1", "harness": "codex", "confidence": 0.8}),
        ),
        (
            "recovery.none",
            run,
            json!({"job_id": "job-1", "reason": "success", "failure_id": "f-1", "next_job_id": null, "budget": {}, "origin": "job-1", "target": null, "counts": {}, "category": "success"}),
        ),
        (
            "recovery.wait",
            run,
            json!({"job_id": "job-1", "reason": "quota", "failure_id": "f-1", "next_job_id": null, "budget": {}, "origin": "job-1", "target": null, "counts": {}, "category": "infrastructure"}),
        ),
        (
            "recovery.retry",
            run,
            json!({"job_id": "job-1", "reason": "network", "failure_id": "f-1", "next_job_id": "job-2", "budget": {"infrastructure": 1}, "origin": "job-1", "target": null, "counts": {}, "category": "infrastructure"}),
        ),
        (
            "recovery.failover",
            run,
            json!({"job_id": "job-1", "reason": "authentication", "failure_id": "f-1", "next_job_id": "job-2", "budget": {}, "origin": "job-1", "target": "worker-2", "counts": {}, "category": "infrastructure"}),
        ),
        (
            "recovery.repair",
            run,
            json!({"job_id": "job-1", "reason": "code_findings", "failure_id": "f-1", "next_job_id": "job-2", "budget": {"code": 1}, "origin": "job-1", "target": null, "counts": {}, "category": "code"}),
        ),
        (
            "recovery.replan",
            run,
            json!({"job_id": "job-1", "reason": "invalid_plan", "failure_id": "f-1", "next_job_id": "job-2", "budget": {}, "origin": "job-1", "target": null, "counts": {}, "category": "code"}),
        ),
        (
            "recovery.stop",
            run,
            json!({"job_id": "job-1", "reason": "source_mismatch", "failure_id": "f-1", "next_job_id": null, "budget": {}, "origin": "job-1", "target": null, "counts": {}, "category": "integrity"}),
        ),
        (
            "recovery.target_refreshed",
            run,
            json!({"job_id": "job-1", "worker_id": "worker-1"}),
        ),
        ("repair.queued", run, json!({"cycle": 2, "reason": "review findings"})),
        (
            "publication.waiting",
            run,
            json!({"job_id": "job-1", "pr_number": 12, "not_before": "2026-11-12T08:31:00+00:00", "poll": 1, "limit": 60, "operator": false, "verification_only": false}),
        ),
        (
            "publication.wait_stopped",
            run,
            json!({"job_id": "job-1", "reason": "checks_pending"}),
        ),
        ("publication.observed_after_cancel", run, json!({"job_id": "job-1"})),
        (
            "publication.reconciled",
            run,
            json!({"job_id": "job-1", "pr_number": 12, "actor": "owner"}),
        ),
        (
            "publication.reconciliation_required",
            run,
            json!({"job_id": "job-1", "stage": "merge"}),
        ),
        (
            "ci_recovery.queued",
            run,
            json!({"source_run_id": "run-0", "run_id": "run-1", "attempt": 1, "limit": 3}),
        ),
        (
            "ci_recovery.completed",
            run,
            json!({"via_run_id": "run-2", "head": "b".repeat(40), "target_branch": "main", "attempt": 1}),
        ),
        (
            "ci_recovery.superseded",
            run,
            json!({"run_id": "run-1", "via_run_id": "run-2"}),
        ),
        (
            "destination_update.requested",
            run,
            json!({"job_id": "job-1", "target_head": "c".repeat(40), "actor": "owner"}),
        ),
        (
            "destination_update.queued",
            run,
            json!({"source_run_id": "run-0", "run_id": "run-1", "target_head": "c".repeat(40), "update": 1, "limit": 3}),
        ),
        (
            "destination_update.waiting",
            run,
            json!({"source_run_id": "run-0", "job_id": "job-1", "target_branch": "main", "target_head": "c".repeat(40),
                   "waiting_for_run_id": "run-2", "waiting_for_card_id": "card-2", "waiting_for_title": "Other task"}),
        ),
        (
            "review.carried",
            run,
            json!({"job_id": "job-2", "approved_job_id": "job-1"}),
        ),
        (
            "answer.answered",
            run,
            json!({"job_id": "job-1", "message_id": "msg-1", "in_reply_to": "msg-0", "source": "agent"}),
        ),
        (
            "answer.blocked",
            run,
            json!({"job_id": "job-1", "message_id": "msg-1", "in_reply_to": null, "source": "controller_evidence"}),
        ),
        (
            "answer.failed",
            run,
            json!({"job_id": "job-1", "message_id": "msg-1", "in_reply_to": null, "source": "agent"}),
        ),
        (
            "answer.queued",
            run,
            json!({"job_id": "job-1", "message_id": "msg-1", "in_reply_to": null, "source": "agent"}),
        ),
        (
            "answer.evidence_delegated",
            run,
            json!({"job_id": "job-1", "workers": ["worker-1"], "checkout": "head"}),
        ),
        (
            "answer.retry_requested",
            run,
            json!({"job_id": "job-1", "next_attempt": 2, "actor": "owner"}),
        ),
        (
            "proposal.created",
            run,
            json!({"proposal_id": "prop-1", "message_id": "msg-1", "job_id": "job-2", "changes": ["move_step"], "stops_running": false}),
        ),
        (
            "proposal.applied",
            run,
            json!({"proposal_id": "prop-1", "message_id": "msg-1", "changes": ["move_step"], "stops_running": false, "actor": "owner"}),
        ),
        (
            "proposal.refused",
            run,
            json!({"proposal_id": "prop-1", "message_id": "msg-1", "reason": "win-box is offline", "actor": "owner"}),
        ),
        (
            "proposal.cancelled",
            run,
            json!({"proposal_id": "prop-1", "message_id": "msg-1", "actor": "owner"}),
        ),
        (
            "deploy.queued",
            run,
            json!({"job_id": "job-1", "environment": "staging", "head": "d".repeat(40), "actor": "owner"}),
        ),
        (
            "deploy.healthy",
            run,
            json!({"job_id": "job-1", "environment": "staging", "head": "d".repeat(40)}),
        ),
        (
            "deploy.unverified",
            run,
            json!({"job_id": "job-1", "environment": "staging", "head": "d".repeat(40)}),
        ),
        (
            "deploy.failed",
            run,
            json!({"job_id": "job-1", "environment": "staging", "lost": false}),
        ),
        (
            "approval.requested",
            run,
            json!({"approval_id": "approval-1", "environment": "production", "head": "d".repeat(40)}),
        ),
        (
            "approval.approved",
            run,
            json!({"approval_id": "approval-1", "environment": "production"}),
        ),
        (
            "approval.rejected",
            run,
            json!({"approval_id": "approval-1", "environment": "production"}),
        ),
        ("card.created", None, json!({"card_id": "card-1", "project": "demo"})),
        (
            "card.deleted",
            run,
            json!({"card_id": "card-1", "cancellation_requested": false}),
        ),
        (
            "card.hidden",
            run,
            json!({"card_id": "card-1", "cancellation_requested": true}),
        ),
        ("card.restored", run, json!({"card_id": "card-1", "paused": false})),
        ("card.completed", run, json!({"card_id": "card-1"})),
        (
            "card.external_updated",
            None,
            json!({"card_id": "card-1", "task_id": "task-1", "lane": "doing", "external_status": "open", "verified": false}),
        ),
        (
            "card.external_imported",
            None,
            json!({"card_id": "card-1", "task_id": "task-1", "lane": "backlog", "external_status": "open", "verified": false}),
        ),
        (
            "card.computer_use_requested",
            None,
            json!({"card_id": "card-1", "level": "desktop", "apps": ["Safari"], "sites": [], "by": "participant:p1", "approval_id": "ap-1", "in_force": false}),
        ),
        (
            "card.computer_use_decided",
            None,
            json!({"card_id": "card-1", "approval_id": "ap-1", "accepted": true, "level": "desktop", "apps": ["Safari"], "sites": []}),
        ),
        (
            "card.computer_use_noted",
            run,
            json!({"card_id": "card-1", "job_id": "job-1", "stage": "implement", "worker_id": "worker-1", "kind": "site", "name": "example.org"}),
        ),
        (
            "card.retitled",
            run,
            json!({"card_id": "card-1", "from": "Add a CSV export to the reports", "to": "CSV export for reports", "source": "plan"}),
        ),
        ("message.action", run, json!({"message_id": "msg-1"})),
        (
            "brainstorm.created",
            run,
            json!({"draft_id": "draft-1", "brain_harness": "claude"}),
        ),
        (
            "brainstorm.round_completed",
            run,
            json!({"draft_id": "draft-1", "revision": 2, "questions": 3}),
        ),
        (
            "brainstorm.round_retry_requested",
            run,
            json!({"draft_id": "draft-1", "job_id": "job-1", "revision": 2, "retry_of_job_id": "job-0", "attempt": 2, "limit": 3}),
        ),
        (
            "brainstorm.followup_queued",
            run,
            json!({"draft_id": "draft-1", "job_id": "job-1", "read_only": true}),
        ),
        (
            "brainstorm.retry_queued",
            run,
            json!({"draft_id": "draft-1", "job_id": "job-1", "harness": "codex", "attempt": 2, "limit": 3, "not_before": null, "deadline": null, "reason": "timeout"}),
        ),
        (
            "brainstorm.committed",
            run,
            json!({"draft_id": "draft-1", "card_ids": ["card-1", "card-2"]}),
        ),
        ("brainstorm.deleted", run, json!({"draft_id": "draft-1"})),
        ("brainstorm.restored", run, json!({"draft_id": "draft-1"})),
        (
            "brainstorm.idea_changed",
            run,
            json!({"draft_id": "draft-1", "action": "needs_owner", "status": "needs_owner", "card_id": "card-1", "because": "failed"}),
        ),
        (
            "project.created",
            None,
            json!({"project_id": "demo", "github_repo": "acme/demo", "selected_workers": []}),
        ),
        (
            "project.updated",
            None,
            json!({"project_id": "demo", "selected_workers": ["worker-1"]}),
        ),
        ("project.archived", None, json!({"project_id": "demo"})),
        ("project.restored", None, json!({"project_id": "demo"})),
        ("project.catalog_imported", None, json!({"project_ids": ["demo"]})),
        (
            "project.branch_created",
            run,
            json!({"project_id": "demo", "branch": "releases/v1.8.0", "commit": "a".repeat(40)}),
        ),
        ("auth.passkey_registered", None, json!({"credential_id": "cred-1"})),
        ("auth.passkey_revoked", None, json!({"credential_id": "cred-1"})),
    ]
}

#[test]
fn every_v1_kind_has_a_sample() {
    let samples = v1_samples();
    assert_eq!(samples.len(), V1Kind::ALL.len());
    for kind in V1Kind::ALL {
        assert!(
            samples.iter().any(|(k, _, _)| *k == kind.as_str()),
            "no sample for {}",
            kind.as_str()
        );
    }
}

#[test]
fn every_v1_event_round_trips() {
    for (kind, run_id, data) in v1_samples() {
        let data = data.as_object().cloned().unwrap();
        let event = Event::V1(V1Event::from_v1(kind, run_id, data.clone()).unwrap());
        assert_eq!(event.kind(), kind);
        assert_eq!(event.kind_name(), kind);
        assert_eq!(event.ver(), 1);
        assert!(event.v1_visible());
        let bytes = event.payload_bytes();
        let back = Event::decode_bytes(kind, 1, &bytes).unwrap();
        assert_eq!(back, event, "{kind}");
        assert_eq!(back.payload_bytes(), bytes, "{kind}");
        let Event::V1(v1) = back else { panic!("{kind}") };
        assert_eq!(v1.run_id(), run_id);
        assert_eq!(v1.data(), &data);
    }
}

#[test]
fn only_v1_events_are_v1_visible() {
    let fields = Event::decode(
        "run.fields_set",
        1,
        &json!({"id": "run-1", "kind": "run", "set": {}, "unset": []}),
    )
    .unwrap();
    assert!(!fields.v1_visible());
    let opaque = Event::decode("future.kind", 1, &json!({})).unwrap();
    assert!(!opaque.v1_visible());
}

// ---------------------------------------------------------------------------------------------------------------
// Opaque events: forward compatibility.

#[test]
fn unknown_kind_or_higher_version_is_opaque_and_keeps_its_bytes() {
    let stored = canonical_json(
        &json!({"z": [1, {"y": "x"}], "a": 1.5, "b": 1_175_459.750_403_457_3, "c": 0.1 + 0.2, "s": "é\n"}),
    );
    for (kind, ver) in [
        ("gizmo.spun", 1),
        ("run.created", 2),
        ("system.started", 9),
        ("future.thing", 3),
    ] {
        let event = Event::decode_bytes(kind, ver, &stored).unwrap();
        match &event {
            Event::Opaque(OpaqueEvent { kind: k, ver: v, .. }) => {
                assert_eq!((k.as_str(), *v), (kind, ver));
            }
            other => panic!("{kind} v{ver} decoded as {other:?}"),
        }
        assert_eq!(event.kind(), "opaque");
        assert_eq!(event.kind_name(), kind);
        assert_eq!(event.ver(), ver);
        assert_eq!(event.payload_bytes(), stored, "{kind} v{ver}");
    }
}

#[test]
fn a_known_kind_with_a_bad_payload_is_an_error() {
    assert!(Event::decode("run.created", 1, &json!({"data": 3})).is_err());
    assert!(Event::decode("system.started", 1, &json!({})).is_err());
}

// ---------------------------------------------------------------------------------------------------------------
// Failure codes.

/// Every v1 failure reason: the reason sets of `swarmhub/recovery.py`, the reasons `classify_failure` produces,
/// the diagnostic categories of `swarmhub/adapters.py`, and the reasons `swarmhub/attention.py` explains.
const V1_FAILURE_REASONS: &[&str] = &[
    // _INFRA
    "authentication",
    "quota",
    "model",
    "network",
    "runtime",
    "sandbox",
    "dependency",
    "context",
    "lease",
    // _TRANSPORT
    "transport",
    "transport_unavailable",
    "fetch_unavailable",
    "controller_unavailable",
    "timeout",
    // _INFRA_REASONS (rest)
    "evidence_transport",
    "lease_expired",
    "worker_unavailable",
    "process_start_failed",
    "incomplete_agent_stream",
    "completed_cleanup_failed",
    "agent_failed",
    "disk_full",
    "dependency_tool_missing",
    "dependency_timeout",
    "dependency_install_failed",
    "dependency_install_incomplete",
    "reader_unavailable",
    "context_missing",
    "unclassified_executor_failure",
    "answer_generation_failed",
    "review_verdict_unreadable",
    // _INTEGRITY and _RETRYABLE_INTEGRITY
    "checksum_mismatch",
    "source_mismatch",
    "signature_mismatch",
    "reference_mismatch",
    "artifact_missing",
    "artifact_invalid",
    "dependency_lock_changed",
    "readonly_modified",
    "evidence_modified_source",
    "tests_modified_source",
    "invalid_worker_evidence",
    "identity_mismatch",
    "invalid_context",
    "evidence_unverified",
    "integrity_failure",
    // _AUTHORITY
    "scope_denied",
    "permission_denied",
    "dependency_not_authorized",
    "dependency_scope",
    "dependency_hooks_policy",
    "dependency_requirements_policy",
    "dependency_manager_unpinned",
    "dependency_lock_missing",
    "dependency_manifest_invalid",
    "dependency_manifest_limit",
    // classify_failure outputs and inputs
    "publication_reconciliation_required",
    "authority_required",
    "operator_cancelled",
    "cancelled",
    "dependency_cancelled",
    "dependency_merge_conflict",
    "code_findings",
    "invalid_plan",
    "command_failed",
    "unknown",
    // adapters.py diagnostic default
    "provider",
    // attention.py and worker results
    "output_limit",
    "destination_changed",
    "executable_missing",
    "resume_failed",
    "ci_failed",
    "ci_no_source_progress",
    "ci_source_progress_invalid",
    "hub_unavailable",
    "heartbeat_unavailable",
    "workspace_policy",
    "structured_response_invalid",
    "brainstorm_response_format",
    "brainstorm_wait_expired",
    "review_evidence_unavailable",
    "private_archive_unavailable",
    "repair_scope_budget_exhausted",
    "workflow_jobs_wait_budget_exhausted",
    "recovery_configuration_or_checkpoint_invalid",
    "requested_harness_unavailable_on_matching_fleet",
];

#[test]
fn every_v1_failure_reason_maps_to_exactly_one_code() {
    for reason in V1_FAILURE_REASONS {
        if V1_GATE_REASONS.contains(reason) {
            // Its meaning depends on the stage; every stage still gives exactly one outcome.
            assert!(!V1_REASONS.iter().any(|(r, _, _)| r == reason), "{reason}");
            for stage in ["plan", "implement", "test", "review", "evidence"] {
                if let V1Outcome::Failure(code) = classify_v1_reason(reason, stage) {
                    assert!(code.is_known(), "{reason} at {stage}");
                    assert!(CODES.contains(&(code.class, code.code.as_str())), "{reason} at {stage}");
                }
            }
            continue;
        }
        let rows = V1_REASONS.iter().filter(|(r, _, _)| r == reason).count();
        assert_eq!(rows, 1, "{reason} has {rows} rows in the table");
        let code = from_v1_reason(reason);
        assert!(code.is_known(), "{reason}");
        assert!(CODES.contains(&(code.class, code.code.as_str())), "{reason}");
        assert_eq!(code.params["v1_reason"], *reason);
    }
    // The table has nothing beyond the inventory, so the inventory is the whole mapping.
    for (reason, _, _) in V1_REASONS {
        assert!(
            V1_FAILURE_REASONS.contains(reason),
            "{reason} is mapped but not in the inventory"
        );
    }
    // Unclassified is allowed but must be rare: only the reasons v1 itself treats as unknown.
    let unclassified: Vec<&str> = V1_REASONS
        .iter()
        .filter(|(_, class, code)| *class == FailureClass::Internal && *code == "unclassified")
        .map(|(r, _, _)| *r)
        .collect();
    assert_eq!(unclassified, ["unclassified_executor_failure", "provider", "unknown"]);
}

#[test]
fn v1_provider_codes_map() {
    for code in [
        "model_not_found",
        "invalid_request_error",
        "authentication_error",
        "permission_error",
        "rate_limit_error",
        "overloaded_error",
        "api_error",
        "server_error",
    ] {
        assert_eq!(
            V1_PROVIDER_CODES.iter().filter(|(c, _, _)| *c == code).count(),
            1,
            "{code}"
        );
        assert!(from_v1_provider_code(code).is_known());
        assert_ne!(
            from_v1_provider_code(code).full_code(),
            "internal.unclassified",
            "{code}"
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Ids and Known.

struct Seeded(u64);
impl Entropy for Seeded {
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

proptest! {
    #[test]
    fn ids_sort_by_creation_time(a in 0i64..4_000_000_000_000_000, b in 0i64..4_000_000_000_000_000, seed in any::<u64>()) {
        let mut entropy = Seeded(seed);
        let ida = new_id("run", TsUs(a), &mut entropy);
        let idb = new_id("run", TsUs(b), &mut entropy);
        prop_assert!(is_new_id(&ida) && is_new_id(&idb));
        if TsUs(a).as_millis() < TsUs(b).as_millis() {
            prop_assert!(ida < idb);
        }
        prop_assert_eq!(id_time(&ida), Some(TsUs(TsUs(a).as_millis() * 1000)));
    }

    #[test]
    fn ids_match_the_shape(prefix in "[a-z]{1,12}", now in any::<i64>(), seed in any::<u64>()) {
        let id = new_id(&prefix, TsUs(now), &mut Seeded(seed));
        prop_assert!(is_new_id(&id), "{}", id);
        prop_assert_eq!(id.len(), prefix.len() + 33);
        let hex = &id[prefix.len() + 1..];
        prop_assert!(hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn canonical_json_is_idempotent(value in arb_json()) {
        let once = canonical_json(&value);
        let again = canonical_json(&serde_json::from_slice::<Value>(&once).unwrap());
        prop_assert_eq!(once, again);
    }
}

fn arb_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        // Every finite float, full range: the journal re-reads hashed payloads that hold computed floats.
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        any::<String>().prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 64, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..8).prop_map(Value::from),
            prop::collection::btree_map(any::<String>(), inner, 0..8)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

#[test]
fn known_unknown_serialises_as_the_word_unknown() {
    assert_eq!(serde_json::to_string(&Known::<String>::Unknown).unwrap(), "\"unknown\"");
    assert_eq!(
        serde_json::to_string(&Known::Value("codex".to_string())).unwrap(),
        "\"codex\""
    );
    assert_eq!(
        serde_json::from_str::<Known<String>>("\"unknown\"").unwrap(),
        Known::Unknown
    );
}
