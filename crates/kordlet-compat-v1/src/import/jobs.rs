//! v1 `jobs`: steps, their live leases and the lease tokens.
//!
//! A job row becomes the domain's `step` document with three changes (`ARCHITECTURE.md` 3.4, 10.2):
//!
//! * the plaintext `lease_token` is replaced by `lease_token_sha256` (lower hex), the only form the journal ever
//!   holds; for a job with a live lease the plaintext goes to the token vault (`crate::tokens`) so its worker keeps
//!   working after the flip, and the lease row (`lease_state`) gets the raw SHA-256. A live lease is a `running` job
//!   with a token, or a `cancelled` one that still has its `worker_id` and token: v1's owner cancel
//!   (`swarmhub/controller.py:2551-2552`) keeps both, and v1 still accepts that worker's heartbeat (answering
//!   `cancelled: true`) and completion (`_lease(allow_cancelled=True)`, `controller.py:445-453`). Every other job
//!   (finished, or queued without a lease) keeps only the hash, its lease row is removed and its tokens leave the
//!   vault. v1's idempotent-completion check (`controller.py:1324`) compares a finished job's stored token with the
//!   presented one, so the facade must compare hashes for those;
//! * `lease_until`, which v1 rewrites on every five-second heartbeat, is not a document field: its exact value is
//!   kept in the non-journaled `volatile` table (for the mirror) and, for a running job, as the lease row's deadline;
//! * `publication_polling`, a waiting merge step's poll counters and deadline, is not a document field either
//!   (`kordlet_domain::publication::state::POLLING_KEY`): the deciders keep it in the volatile table under the step,
//!   so the import puts v1's value there and the mirror writes the deciders' value back onto the job. Without it a
//!   handback left v1 a pending merge with no deadline, which v1 reads as its poll limit reached and stops.
//!
//! The lease row's `lease_until_us` is v1's wall-clock deadline in unix microseconds, and `last_beat_us` is that
//! deadline less v1's 90-second lease (v1 renews 90 s ahead on every heartbeat and records no beat time). Each
//! `attempt_history` entry stays in the step document as v1 wrote it.

use kordlet_types::{LeaseState, sha256};
use serde_json::{Map, Value};

use crate::import::events::Op;
use crate::manifest::{RowOps, Split, Typed, V1Row};

/// `jobs(id, run_id, status, data)` (`swarmhub/store.py:37`).
pub const JOBS: Typed = Typed {
    table: "jobs",
    kind: kordlet_domain::entities::step::KIND,
    columns: &["run_id", "status"],
    volatile: &["lease_until", kordlet_domain::publication::state::POLLING_KEY],
};

/// v1's lease length: every heartbeat renews the lease 90 seconds ahead (`controller.py`).
pub const LEASE_S: u64 = 90;

/// The hash the journal keeps of a lease token: lower-hex SHA-256 of its text.
pub fn token_sha256(token: &str) -> String {
    hex::encode(sha256(token.as_bytes()))
}

/// Replaces a plaintext `lease_token` with `lease_token_sha256`. A `null` token stays `null`.
pub fn hash_token(data: &mut Map<String, Value>) {
    if let Some(Value::String(token)) = data.get("lease_token") {
        let hash = token_sha256(token);
        data.remove("lease_token");
        data.insert("lease_token_sha256".to_string(), Value::String(hash));
    }
}

/// Epoch seconds (an integer or a float) as unix microseconds, never negative.
pub fn epoch_us(value: &Value) -> Option<u64> {
    let secs = value.as_f64()?;
    if !secs.is_finite() || secs < 0.0 {
        return Some(0);
    }
    Some((secs * 1_000_000.0).round() as u64)
}

/// Whether a job's lease is still live for its worker: `running`, or `cancelled` with its worker still attached.
pub fn lease_live(doc: &Map<String, Value>) -> bool {
    match doc.get("status").and_then(Value::as_str) {
        Some("running") => true,
        Some("cancelled") => doc.get("worker_id").is_some_and(Value::is_string),
        _ => false,
    }
}

/// The lease row and the vault entry of a job with a live lease, or the removal of a stale lease row and its
/// tokens.
pub fn extra_ops(row: &V1Row, split: &Split, out: &mut RowOps) {
    let token = row
        .columns
        .get("data")
        .and_then(|d| d.get("lease_token"))
        .and_then(Value::as_str);
    let (true, Some(token)) = (lease_live(&split.doc), token) else {
        out.ops.push(Op::LeaseClear { step: split.id.clone() });
        out.vault_clear.push(split.id.clone());
        return;
    };
    let attempt = split.doc.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    let lease_until_us = split
        .volatile
        .iter()
        .find(|(k, _)| k == "lease_until")
        .and_then(|(_, v)| v.as_ref())
        .and_then(epoch_us)
        .unwrap_or(0);
    out.tokens.push((split.id.clone(), attempt, token.to_string()));
    out.ops.push(Op::Lease(LeaseState {
        step: split.id.clone(),
        attempt,
        token_hash: sha256(token.as_bytes()).to_vec(),
        lease_until_us,
        last_beat_us: lease_until_us.saturating_sub(LEASE_S * 1_000_000),
    }));
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::manifest::ops_for_row;

    fn job(status: &str, token: Value) -> V1Row {
        V1Row {
            table: "jobs".into(),
            key: json!(["job-1"]),
            columns: serde_json::from_value(json!({
                "id": "job-1", "run_id": "run-1", "status": status,
                "data": {"id": "job-1", "run_id": "run-1", "status": status, "attempt": 2,
                         "lease_token": token, "lease_until": 1767225690.5}
            }))
            .unwrap(),
            nonfinite: false,
        }
    }

    // A waiting merge's poll counters go where the deciders read them, the volatile row under the step, not into the
    // document, and the row still joins back to v1's job exactly.
    #[test]
    fn a_waiting_merges_poll_counters_go_to_the_volatile_table() {
        let mut row = job("queued", Value::Null);
        let polling = json!({"first_pending_at": 1767225600.5, "deadline": 1767236400.5, "polls": 3});
        if let Some(Value::Object(data)) = row.columns.get_mut("data") {
            data.insert("publication_polling".into(), polling.clone());
        }
        let ops = ops_for_row(&row);
        let kept = ops.ops.iter().find_map(|op| match op {
            Op::Volatile { key, value, .. } if key == "publication_polling" => Some(value.clone()),
            _ => None,
        });
        assert_eq!(kept, Some(Some(polling)));
        let docs: Vec<&Map<String, Value>> = ops
            .ops
            .iter()
            .filter_map(|op| match op {
                Op::Doc { doc, .. } => Some(doc),
                _ => None,
            })
            .collect();
        assert!(!docs[0].contains_key("publication_polling"));
        assert!(
            docs.iter().all(|d| !d.contains_key("row")),
            "the typed row rebuilds exactly, so no verbatim copy is kept"
        );
    }

    #[test]
    fn a_running_job_moves_its_token_to_the_vault_and_its_hash_to_the_lease() {
        let ops = ops_for_row(&job("running", json!("tok-plain-123")));
        assert_eq!(ops.tokens, vec![("job-1".to_string(), 2, "tok-plain-123".to_string())]);
        let lease = ops
            .ops
            .iter()
            .find_map(|op| match op {
                Op::Lease(l) => Some(l.clone()),
                _ => None,
            })
            .expect("a lease row");
        assert_eq!(lease.attempt, 2);
        assert_eq!(lease.token_hash, sha256(b"tok-plain-123").to_vec());
        assert_eq!(lease.lease_until_us, 1_767_225_690_500_000);
        assert_eq!(lease.last_beat_us, 1_767_225_600_500_000);
        let doc = ops
            .ops
            .iter()
            .find_map(|op| match op {
                Op::Doc { doc, .. } => Some(doc.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            doc.get("lease_token_sha256"),
            Some(&json!(token_sha256("tok-plain-123")))
        );
        assert!(!format!("{:?}", ops.ops).contains("tok-plain-123"));
    }

    #[test]
    fn a_cancelled_job_with_its_worker_keeps_its_lease() {
        let mut row = job("cancelled", json!("tok-cancelled-456"));
        if let Some(Value::Object(data)) = row.columns.get_mut("data") {
            data.insert("worker_id".into(), json!("worker-1"));
        }
        let ops = ops_for_row(&row);
        assert_eq!(
            ops.tokens,
            vec![("job-1".to_string(), 2, "tok-cancelled-456".to_string())]
        );
        assert!(ops.ops.iter().any(|op| matches!(op, Op::Lease(_))));
        assert!(ops.vault_clear.is_empty());
        // Without a worker the cancelled job has no lease left.
        let ops = ops_for_row(&job("cancelled", json!("tok-cancelled-456")));
        assert!(ops.tokens.is_empty());
        assert_eq!(ops.vault_clear, vec!["job-1".to_string()]);
    }

    #[test]
    fn debug_output_never_shows_a_token() {
        let row = job("running", json!("tok-secret-789"));
        let ops = ops_for_row(&row);
        assert!(!format!("{ops:?}").contains("tok-secret-789"));
        assert!(!format!("{row:?}").contains("tok-secret-789"));
        assert!(format!("{row:?}").contains("<redacted>"));
    }

    #[test]
    fn a_finished_job_keeps_only_the_hash() {
        let ops = ops_for_row(&job("succeeded", json!("old-token")));
        assert!(ops.tokens.is_empty());
        assert_eq!(ops.vault_clear, vec!["job-1".to_string()]);
        assert!(ops.ops.iter().any(|op| matches!(op, Op::LeaseClear { .. })));
        assert!(!format!("{:?}", ops.ops).contains("old-token"));
        let ops = ops_for_row(&job("queued", Value::Null));
        let doc = ops
            .ops
            .iter()
            .find_map(|op| match op {
                Op::Doc { doc, .. } => Some(doc.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(doc.get("lease_token"), Some(&Value::Null));
    }

    #[test]
    fn epoch_seconds_become_microseconds() {
        assert_eq!(epoch_us(&json!(1.5)), Some(1_500_000));
        assert_eq!(epoch_us(&json!(2)), Some(2_000_000));
        assert_eq!(epoch_us(&json!(-3)), Some(0));
        assert_eq!(epoch_us(&json!("x")), None);
    }
}
