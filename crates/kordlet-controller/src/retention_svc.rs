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
//! `compat_window_open` is true, or was never set on a journal that holds a v1 import, so the v1 mirror and the
//! handback always find every row they need. Only the owner's closing of the window (`false`) lets the jobs prune.
//!
//! The jobs run only on a controller that holds authority (a sidecar never writes), and through the writer's
//! below-floor path: retention frees space, so a low disk does not stop it.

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

/// Runs every retention job once at `now`, in one transaction: what each removed, nothing while the compat window is
/// open.
pub async fn prune_once(journal: &Journal, now: TsUs) -> Result<Vec<Pruned>, String> {
    journal
        .writer()
        .submit_below_floor(move |tx| tx.run_retention(now))
        .await
        .map(|c| c.value)
        .map_err(|e| e.to_string())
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
    let clock = deps.clock.clone();
    let task = tokio::spawn(async move {
        tokio::time::sleep(FIRST_AFTER).await;
        loop {
            match prune_once(&journal, clock.now()).await {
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
        Journal::open(dir, o).unwrap()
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
        assert!(prune_once(&j, now).await.unwrap().is_empty(), "a flipped journal");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(true)))
            .wait()
            .unwrap();
        assert!(prune_once(&j, now).await.unwrap().is_empty(), "an open window");
        assert_eq!(left(&j), [true, true, true]);
        j.writer()
            .submit(|tx| tx.put_setting(COMPAT_WINDOW_OPEN, &json!(false)))
            .wait()
            .unwrap();
        let pruned = prune_once(&j, now).await.unwrap();
        assert_eq!(
            pruned.iter().find(|p| p.table == "idempotency").map(|p| p.rows),
            Some(1)
        );
        assert_eq!(left(&j), [false, true, true], "only the expired ingress receipt");
        // Events are never pruned.
        assert!(!pruned.iter().any(|p| p.table == "events"));
    }

    // A journal without v1's data (a fresh install) prunes from the start.
    #[tokio::test]
    async fn a_fresh_journal_purges_expired_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let j = journal(dir.path());
        let now = TsUs(400 * DAY);
        receipts(&j, now);
        prune_once(&j, now).await.unwrap();
        assert_eq!(left(&j), [false, true, true]);
    }
}
