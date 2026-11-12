//! The transcript service: the owner of `transcript.db`.
//!
//! The deciders keep no live transcript (a `View` has none), so a worker's transcript batch and a completion leave
//! items for the service named [`TRANSCRIPT_SERVICE`] in the outbox, as the domain's `lease::transcript` and
//! `complete` say:
//!
//! * `{"op": "upsert", "job_id", "run_id", "entries"}` stores the entries by `(job_id, entry id)` (v1 `store.upsert_transcript`).
//! * `{"op": "settle", "job_id", "run_id"}` shows the tool calls still marked running as stopped (v1
//!   `live.settle_transcript`, `swarmhub/live.py:147-152`), because their job ended.
//!
//! One task handles the items in the order they were committed. The store writes on its own thread and calls the
//! journal's full-disk hook when `transcript.db` runs out of space. A failed write is logged without its content and
//! dropped: a transcript is a live view, never the record, and a worker sends its entries again.
//!
//! The writer loop hands an item over before it answers the request that committed it, but the task applies it a
//! moment later. A reader that must see what its caller just sent (v1 wrote the transcript in the same transaction)
//! calls [`flush`] first, which applies whatever has arrived, in the same order and under the same lock.

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::engine::Outbound;
use kordlet_domain::lease::TRANSCRIPT_SERVICE;
use kordlet_journal::db::Pragmas;
use kordlet_journal::transcript::TranscriptStore;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

/// The service name, for `Handle::service_state` (its state is the [`TranscriptService`]).
pub const SERVICE: &str = TRANSCRIPT_SERVICE;

/// How often the task looks for items that no reader has applied already.
const PERIOD: Duration = Duration::from_millis(20);

/// The service's state: the store and the queue of items still to apply.
pub struct TranscriptService {
    store: TranscriptStore,
    queue: Mutex<UnboundedReceiver<Outbound>>,
}

impl TranscriptService {
    /// Applies every item that has arrived, in order. Blocking: a write waits for the store's writer thread.
    pub fn drain(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        while let Ok(item) = queue.try_recv() {
            if let Outbound::Service { payload, .. } = item {
                apply(&self.store, &payload);
            }
        }
    }

    /// The store, for a reader that wants it.
    pub fn store(&self) -> &TranscriptStore {
        &self.store
    }
}

/// Applies what the transcript service has received and has not applied yet, so that a request that follows the one
/// that sent it sees it. Blocking. Nothing happens when the service is not running.
pub fn flush(handle: &crate::startup::Handle) {
    if let Some(any) = handle.service_state(SERVICE)
        && let Ok(service) = any.downcast::<TranscriptService>()
    {
        service.drain();
    }
}

/// The most entries a settle rewrites; a job's transcript is bounded by what a worker sends.
const SETTLE_SCAN: usize = 1000;

/// Applies one outbox item to the store.
fn apply(store: &TranscriptStore, payload: &Value) {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or_default();
    let (job_id, run_id) = (text("job_id"), text("run_id"));
    match text("op") {
        "upsert" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Err(error) = store.upsert(job_id, run_id, entries) {
                tracing::warn!(%error, "a transcript batch could not be stored");
            }
        }
        "settle" => {
            let stale: Vec<Value> = match store.tail(job_id, SETTLE_SCAN) {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|row| row.data.get("status").and_then(Value::as_str) == Some("running"))
                    .map(|row| {
                        let mut entry = row.data;
                        if let Value::Object(map) = &mut entry {
                            for key in ["seq", "job_id", "run_id"] {
                                map.remove(key);
                            }
                            map.insert("id".into(), Value::String(row.entry_id));
                            map.insert("status".into(), Value::String("stopped".into()));
                        }
                        entry
                    })
                    .collect(),
                Err(error) => {
                    tracing::warn!(%error, "the running transcript entries could not be read");
                    return;
                }
            };
            if !stale.is_empty()
                && let Err(error) = store.upsert(job_id, run_id, stale)
            {
                tracing::warn!(%error, "the stopped transcript entries could not be stored");
            }
        }
        _ => {}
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

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It always runs: a worker's first transcript batch creates `transcript.db`.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let journal = deps.handle.journal();
    let store =
        match TranscriptStore::open_with_hook(journal.dir(), Pragmas::transcript(), Some(journal.disk_full_hook())) {
            Ok(store) => store,
            Err(error) => {
                tracing::error!(%error, "transcript.db cannot be opened; live transcripts are unavailable");
                return None;
            }
        };
    let service = Arc::new(TranscriptService {
        store,
        queue: Mutex::new(deps.handle.outbox(TRANSCRIPT_SERVICE)),
    });
    let running = service.clone();
    let task = tokio::spawn(async move {
        loop {
            let one = running.clone();
            let _ = tokio::task::spawn_blocking(move || one.drain()).await;
            tokio::time::sleep(PERIOD).await;
        }
    });
    let state: Arc<dyn Any + Send + Sync> = service;
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: Some(state),
        task,
    })
}
