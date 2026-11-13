//! `GET /api/v2/stream`: ephemeral frames, token deltas first (`ARCHITECTURE.md` 2.2, P5-06). Flag `TokenDeltas`.
//!
//! Drivers emit deltas; the worker coalesces them every 30 to 50 ms and posts them to `/api/v2/workers/<id>/deltas`;
//! the controller fans them out from memory ([`DeltaHub`]) to every stream subscriber as SSE. Nothing per delta is
//! written to SQLite: the deltas route submits no command. A subscriber that falls behind does not slow anyone down:
//! it loses the frames it missed and gets a `resync` event, after which it reloads the current item snapshot.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::ask::require_owner;
use crate::auth::identity::Identity;
use crate::errors::ApiError;
use crate::state::AppState;

/// Frames a slow subscriber may fall behind by before it is resynced.
pub const BACKLOG: usize = 1024;

/// One coalesced delta: the text a session's item grew by.
#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    pub worker: String,
    pub step_id: String,
    pub item_id: String,
    pub text: String,
}

/// The in-memory fan-out of ephemeral frames.
#[derive(Debug)]
pub struct DeltaHub {
    tx: broadcast::Sender<Delta>,
}

impl Default for DeltaHub {
    fn default() -> DeltaHub {
        let (tx, _) = broadcast::channel(BACKLOG);
        DeltaHub { tx }
    }
}

impl DeltaHub {
    /// Sends a delta to every subscriber; with none it is dropped.
    pub fn publish(&self, delta: Delta) -> usize {
        self.tx.send(delta).unwrap_or(0)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Delta> {
        self.tx.subscribe()
    }
}

/// The process's delta hub.
pub fn hub() -> Arc<DeltaHub> {
    static HUB: OnceLock<Arc<DeltaHub>> = OnceLock::new();
    HUB.get_or_init(|| Arc::new(DeltaHub::default())).clone()
}

/// Reads a deltas body `{"deltas": [{step_id, item_id, text}]}` from a worker and fans out the deltas of steps it
/// runs now (`runs(step_id)`); answers how many. A delta for another worker's step, or a step not running, is dropped.
pub fn accept(worker: &str, body: &Value, runs: &dyn Fn(&str) -> bool) -> usize {
    let hub = hub();
    let mut n = 0;
    for d in body
        .get("deltas")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(512)
    {
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let text = s("text");
        if text.is_empty() || text.len() > 64 * 1024 || !runs(&s("step_id")) {
            continue;
        }
        hub.publish(Delta {
            worker: worker.to_string(),
            step_id: s("step_id"),
            item_id: s("item_id"),
            text,
        });
        n += 1;
    }
    n
}

/// The next SSE text for a subscriber: a delta, or a `resync` when it fell behind.
pub async fn next_event(rx: &mut broadcast::Receiver<Delta>) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
        Err(_) => Some(": keep-alive\n\n".into()),
        Ok(Ok(d)) => {
            let data = json!({"step_id": d.step_id, "item_id": d.item_id, "text": d.text});
            Some(format!("event: delta\ndata: {data}\n\n"))
        }
        Ok(Err(broadcast::error::RecvError::Lagged(missed))) => {
            Some(format!("event: resync\ndata: {}\n\n", json!({"missed": missed})))
        }
        Ok(Err(broadcast::error::RecvError::Closed)) => None,
    }
}

async fn get_stream(State(_state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let rx = hub().subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let text = next_event(&mut rx).await?;
        Some((Ok::<_, std::io::Error>(text), rx))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> axum::Router<crate::state::AppState> {
    Router::new().route("/api/v2/stream", get(get_stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deltas_fan_out_and_a_slow_subscriber_is_resynced() {
        let hub = DeltaHub::default();
        let mut fast = hub.subscribe();
        let mut slow = hub.subscribe();
        let d = |n: usize| Delta {
            worker: "w1".into(),
            step_id: "s1".into(),
            item_id: "i1".into(),
            text: format!("t{n}"),
        };
        hub.publish(d(0));
        assert!(next_event(&mut fast).await.unwrap().contains("\"text\":\"t0\""));
        for n in 1..=(BACKLOG + 10) {
            hub.publish(d(n));
        }
        let first = next_event(&mut slow).await.unwrap();
        assert!(first.starts_with("event: resync"), "{first}");
        assert!(next_event(&mut slow).await.unwrap().starts_with("event: delta"));
    }

    #[test]
    fn a_deltas_body_is_bounded_and_empty_text_is_dropped() {
        let mine = |s: &str| s == "s";
        let n = accept(
            "w1",
            &json!({"deltas": [{"step_id": "s", "item_id": "i", "text": "hi"}, {"text": ""},
                {"step_id": "other", "item_id": "i", "text": "not mine"}]}),
            &mine,
        );
        assert_eq!(n, 1, "only the worker's own running step");
        assert_eq!(accept("w1", &json!({}), &mine), 0);
    }
}
