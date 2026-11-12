//! Completion receipts: a job's result survives a crash between finishing and reaching the controller.
//!
//! Ported from v1 (`swarmhub/worker.py:2138-2163` and the end of `_run_job`). The completion body is written to
//! `<state>/receipts/<job id>.json` (private, atomically, synced) before `complete` is posted, and removed once the
//! controller accepted it. Every loop re-posts each receipt whose job is not in flight; completion is idempotent on
//! the controller for one result and lease. A receipt the controller rejects with 403 or 409 belongs to a fenced
//! former lease: it is moved to `receipts/rejected/` for inspection and the execution is never run again. Any other
//! failure leaves the receipt for the next loop.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::v1_client::{ControllerError, V1Client};

/// The receipts directory under a state directory.
pub const RECEIPTS_DIR: &str = "receipts";
/// The quarantine of rejected receipts under the receipts directory.
pub const REJECTED_DIR: &str = "rejected";
/// Statuses that fence a former lease's receipt.
pub const FENCED_RECEIPT_STATUSES: [u16; 2] = [403, 409];

/// What one flush did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FlushReport {
    pub completed: Vec<String>,
    pub quarantined: Vec<String>,
}

/// The receipts of one worker state directory, and the jobs in flight whose own thread completes them.
#[derive(Debug)]
pub struct Receipts {
    dir: PathBuf,
    inflight: Mutex<HashSet<String>>,
}

impl Receipts {
    /// Opens (creating as private) `<state>/receipts`.
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join(RECEIPTS_DIR);
        kordlet_proc::private_dir(&dir)?;
        Ok(Receipts {
            dir,
            inflight: Mutex::new(HashSet::new()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The receipt path of a job. Job ids are identifiers checked when the job is accepted.
    pub fn path(&self, job_id: &str) -> PathBuf {
        self.dir.join(format!("{job_id}.json"))
    }

    /// Marks a job in flight (its own thread completes it) or no longer in flight.
    pub fn set_inflight(&self, job_id: &str, inflight: bool) {
        let mut set = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if inflight {
            set.insert(job_id.to_string());
        } else {
            set.remove(job_id);
        }
    }

    fn is_inflight(&self, job_id: &str) -> bool {
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).contains(job_id)
    }

    /// Writes the completion body of a job before it is posted.
    pub fn write(&self, job_id: &str, body: &Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(body).map_err(io::Error::other)?;
        kordlet_proc::atomic_write(&self.path(job_id), &bytes, true)
    }

    /// Removes a receipt the controller accepted.
    pub fn remove(&self, job_id: &str) {
        let _ = std::fs::remove_file(self.path(job_id));
    }

    /// The job ids with a receipt waiting, sorted.
    pub fn pending(&self) -> Vec<String> {
        let Ok(read) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<String> = read
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".json"))
                    .map(str::to_string)
            })
            .collect();
        out.sort();
        out
    }

    /// Re-posts every waiting receipt whose job is not in flight. A 403 or 409 quarantines the receipt; any other
    /// failure stops the flush and is returned, leaving the receipt in place. `stamp_ns` names the quarantined copy.
    pub fn flush(&self, client: &V1Client, stamp_ns: i64) -> Result<FlushReport, ControllerError> {
        let mut report = FlushReport::default();
        for job_id in self.pending() {
            if self.is_inflight(&job_id) {
                continue;
            }
            let path = self.path(&job_id);
            let body: Value = match std::fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice(&bytes) {
                    Ok(v) => v,
                    // An unreadable receipt cannot be completed; keep it for inspection.
                    Err(_) => {
                        self.quarantine(&path, &job_id, stamp_ns);
                        report.quarantined.push(job_id);
                        continue;
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(ControllerError::invalid()),
            };
            match client.complete(&body) {
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                    report.completed.push(job_id);
                }
                Err(e) if e.status.is_some_and(|s| FENCED_RECEIPT_STATUSES.contains(&s)) => {
                    tracing::warn!("former completion lease rejected; receipt retained for inspection");
                    self.quarantine(&path, &job_id, stamp_ns);
                    report.quarantined.push(job_id);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(report)
    }

    fn quarantine(&self, path: &Path, job_id: &str, stamp_ns: i64) {
        let rejected = self.dir.join(REJECTED_DIR);
        if kordlet_proc::private_dir(&rejected).is_err() {
            return;
        }
        let _ = std::fs::rename(path, rejected.join(format!("{job_id}-{stamp_ns}.json")));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::v1_client::fake::FakeController;

    fn setup() -> (tempfile::TempDir, Receipts, std::sync::Arc<FakeController>, V1Client) {
        let dir = tempfile::tempdir().unwrap();
        let receipts = Receipts::open(dir.path()).unwrap();
        let fake = FakeController::new();
        let client = V1Client::new(fake.clone(), "worker-1");
        (dir, receipts, fake, client)
    }

    #[test]
    fn a_receipt_survives_a_crash_between_write_and_post() {
        let (dir, receipts, fake, client) = setup();
        let body = json!({"job_id": "j1", "lease_token": "t", "result": {"ok": true}});
        receipts.write("j1", &body).unwrap();
        drop(receipts); // the process dies before `complete` is posted
        let receipts = Receipts::open(dir.path()).unwrap();
        assert_eq!(receipts.pending(), ["j1"]);
        let report = receipts.flush(&client, 1).unwrap();
        assert_eq!(report.completed, ["j1"]);
        assert_eq!(fake.bodies("/complete"), [body]);
        assert!(receipts.pending().is_empty());
    }

    #[test]
    fn a_fenced_receipt_is_quarantined_and_never_posted_again() {
        let (_dir, receipts, fake, client) = setup();
        receipts.write("j1", &json!({"job_id": "j1"})).unwrap();
        receipts.write("j2", &json!({"job_id": "j2"})).unwrap();
        fake.answer("/complete", Err(ControllerError::rejected(409, "")));
        fake.answer("/complete", Err(ControllerError::rejected(403, "")));
        let report = receipts.flush(&client, 7).unwrap();
        assert_eq!(report.quarantined, ["j1", "j2"]);
        assert!(receipts.pending().is_empty());
        assert!(receipts.dir().join("rejected/j1-7.json").is_file());
        receipts.flush(&client, 8).unwrap();
        assert_eq!(fake.bodies("/complete").len(), 2, "never re-posted");
    }

    #[test]
    fn a_transient_failure_keeps_the_receipt_and_inflight_jobs_are_skipped() {
        let (_dir, receipts, fake, client) = setup();
        receipts.write("j1", &json!({"job_id": "j1"})).unwrap();
        receipts.write("j2", &json!({"job_id": "j2"})).unwrap();
        receipts.set_inflight("j1", true);
        fake.answer("/complete", Err(ControllerError::transport()));
        assert_eq!(receipts.flush(&client, 1), Err(ControllerError::transport()));
        assert_eq!(receipts.pending(), ["j1", "j2"]);
        let report = receipts.flush(&client, 2).unwrap();
        assert_eq!(report.completed, ["j2"]);
        assert_eq!(receipts.pending(), ["j1"]);
    }
}
