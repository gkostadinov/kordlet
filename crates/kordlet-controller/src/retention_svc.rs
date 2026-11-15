//! The retention service (`ARCHITECTURE.md` 3.6, BUILD_PLAN P11-04): runs the journal's retention jobs
//! (`kordlet_journal::retention`) [`FIRST_AFTER`] after start and then every [`EVERY`], on the one writer.
//!
//! What is retained:
//!
//! - journal events and entity documents: forever (the journal is the record);
//! - idempotency receipts: until their expiry (30 days for ingress keys; publication and effect receipts carry none
//!   and are kept), then purged. A receipt past its expiry still answers a retry until it is purged;
//! - fired timers and lease rows that ended: 30 days;
//! - transcripts: in full (the default, `retention.transcripts = "keep"`, `ARCHITECTURE.md` 16 item 23). Compaction
//!   (`compact_after_days:<n>`) is not built: nothing here compacts a transcript.
//!
//! **Nothing is pruned while the compat window is open** (`kordlet_journal::retention::may_prune`): while
//! `compat_window_open` is true, or was never set on a journal that holds any v1 data (the import's setting, its
//! `system.import_manifest` event, an event with a v1 cursor), so the v1 mirror and the handback always find every
//! row they need. Only the owner's closing of the window (`false`, BUILD_PLAN P11-05) lets the jobs prune.
//!
//! Each run checks in its own transactions that this journal's latest authority epoch is still held (a sidecar, or a
//! controller after a handback, prunes nothing), and prunes in batches of at most
//! `kordlet_journal::retention::BATCH` rows per table, one transaction each, yielding between them. Pruning does not
//! give disk space back: SQLite reuses the freed pages and a `DELETE` first grows the write-ahead log, so the jobs
//! go through the writer's normal path and stand down under the disk floor like any other write.

use std::time::Duration;

use kordlet_journal::Journal;
use kordlet_journal::retention::Pruned;
use kordlet_types::TsUs;

/// How long after start the jobs first run.
pub const FIRST_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often they run.
pub const EVERY: Duration = Duration::from_secs(6 * 3600);
/// The service's name.
pub const SERVICE: &str = "retention";

/// Runs every retention job at `now` in bounded batches of `limit` rows per table, one transaction each, until a
/// batch removes fewer than `limit` from every table: the rows each table lost in all, nothing while the compat
/// window is open or authority is not held.
pub async fn prune_once(journal: &Journal, now: TsUs, limit: usize) -> Result<Vec<Pruned>, String> {
    let mut total: Vec<Pruned> = Vec::new();
    loop {
        let batch = journal
            .writer()
            .submit(move |tx| tx.run_retention(now, limit))
            .await
            .map(|c| c.value)
            .map_err(|e| e.to_string())?;
        let more = batch.iter().any(|p| p.rows >= limit);
        for p in batch {
            match total.iter_mut().find(|t| t.table == p.table) {
                Some(t) => t.rows += p.rows,
                None => total.push(p),
            }
        }
        if !more {
            return Ok(total);
        }
        tokio::task::yield_now().await;
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: runs the retention jobs while this controller holds authority.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let journal = deps.handle.journal().clone();
    if journal.readers().epoch().unwrap_or(0) == 0 {
        return None;
    }
    // Every run checks again, in its transactions, that the latest epoch is still held.
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        tokio::time::sleep(FIRST_AFTER).await;
        loop {
            match prune_once(&journal, clock.now(), kordlet_journal::retention::BATCH).await {
                Ok(pruned) if pruned.is_empty() => {
                    tracing::debug!(target: "kordlet::retention", "the compat window is open: nothing pruned")
                }
                Ok(pruned) => {
                    for p in pruned.iter().filter(|p| p.rows > 0) {
                        tracing::info!(target: "kordlet::retention", table = p.table, rows = p.rows, "pruned");
                    }
                }
                Err(e) => tracing::warn!(target: "kordlet::retention", error = %e, "the retention jobs failed"),
            }
            tokio::time::sleep(EVERY).await;
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_journal::settings::{COMPAT_WINDOW_OPEN, V1_IMPORTED};
    use serde_json::json;

    const DAY: i64 = 86_400 * TsUs::SECOND;

    fn journal(dir: &std::path::Path) -> Journal {
        let mut o = kordlet_journal::db::OpenOpts::new(std::sync::Arc::new(kordlet_proc::clock::SystemClock));
        o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
        o.reserve_bytes = 4096;
        let j = Journal::open(dir, o).unwrap();
        j.writer()
            .submit(|tx| tx.authority_acquire("controller:test", TsUs(1)).map(|_| ()))
            .wait()
            .unwrap();
        j
    }

    /// Two ingress receipts, one expired, and one publication receipt that never expires.
    fn receipts(j: &Journal, now: TsUs) {
        j.writer()
            .submit(move |tx| {
                tx.put_idem("ingress", "old", b"d", "{}", Some(TsUs(now.0 - DAY)))?;
                tx.put_idem("ingress", "new", b"d", "{}", Some(TsUs(now.0 + DAY)))?;
                tx.put_idem("publication", "kept", b"d", "{}", None)
            })
            .wait()
            .unwrap();
    }

    fn left(j: &Journal) -> Vec<bool> {
        ["old", "new"]
            .iter()
            .map(|k| j.readers().idem("ingress", k).unwrap().is_some())
            .chain(std::iter::once(
                j.readers().idem("publication", "kept").unwrap().is_some(),
            ))
            .collect()
    }

    // A flipped journal (a v1 import, the window never set) and an explicitly open window prune nothing, not even an
    // expired receipt; once the owner closes the window, expired ingress receipts go and the rest stay.
    #[tokio::test]
    async fn nothing_is_pruned_until_the_owner_closes_the_compat_window() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        receipts(&j, now);
        j.writer()
            .submit(|tx| tx.put_setting(V1_IMPORTED, &json!({"tables": []})))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "a flipped journal");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(true)))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "an open window");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(false)))
            .wait()
            .unwrap();
        let pruned = prune_once(&j, now, 1).await.unwrap();
        assert_eq!(
            pruned.iter().find(|p| p.table == "idempotency").map(|p| p.rows),
            Some(1)
        );
        assert_eq!(left(&j), [false, true, true], "only the expired ingress receipt");
        // Events are never pruned.
        assert!(!pruned.iter().any(|p| p.table == "events"));
    }

    // Batches of one row each still prune everything due, and a released authority (a handback) prunes nothing.
    #[tokio::test]
    async fn pruning_goes_in_bounded_batches_and_only_while_authority_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        j.writer()
            .submit(move |tx| {
                for k in ["a", "b", "c"] {
                    tx.put_idem("ingress", k, b"d", "{}", Some(TsUs(now.0 - DAY)))?;
                }
                Ok(())
            })
            .wait()
            .unwrap();
        j.writer()
            .submit(|tx| tx.authority_release(1, "handback", TsUs(2)))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now, 1).await.unwrap().is_empty(), "authority released");
        j.writer()
            .submit(|tx| tx.authority_acquire("controller:test", TsUs(3)).map(|_| ()))
            .wait()
            .unwrap();
        let pruned = prune_once(&j, now, 1).await.unwrap();
        assert_eq!(
            pruned.iter().find(|p| p.table == "idempotency").map(|p| p.rows),
            Some(3)
        );
    }

    // A journal without v1's data (a fresh install) prunes from the start.
    #[tokio::test]
    async fn a_fresh_journal_purges_expired_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        receipts(&j, now);
        prune_once(&j, now, 1).await.unwrap();
        assert_eq!(left(&j), [false, true, true]);
    }
}
