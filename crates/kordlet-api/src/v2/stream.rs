//! `GET /api/v2/stream`: one resumable SSE stream of typed patches and ephemeral frames (`ARCHITECTURE.md` 2.2, 9.1,
//! BUILD_PLAN P10-01 and P5-06).
//!
//! **Patches.** Every committed event reaches the stream through the controller's bus, in sequence order, from the
//! position the client names in `Last-Event-ID` (the journal `seq`; without it the stream starts at the head). Each
//! event becomes the typed patches it implies ([`frames_for`]), read from live state when the frame is sent, so a
//! client applies them without refetching the board: `card.patched` (a `CardView`), `run.patched` (a `RunView`),
//! `step.progress` (`{run_id, step: StepView}`) and `approval.patched` (`{approval_id, kind}`; the approval itself is
//! read through its own route). An event with no patch still sends its `id`, so the client's cursor moves. A client
//! that falls too far behind gets `resync` with the last sequence it saw and the stream ends; it reconnects with that
//! as `Last-Event-ID`. The owner only, checked when the stream opens and again before every patch and at least every
//! [`RECHECK`] while deltas or keep-alives flow: once the credentials it opened with no longer name the owner (the
//! session was revoked, logged out or expired), the stream sends `session.ended` and ends, and a reconnect is refused.
//!
//! **Ephemeral frames.** Token deltas (`delta`) fan out from memory and carry no `id`: they are never replayed.
//! Drivers emit deltas; the worker coalesces them every 30 to 50 ms and posts them to `/api/v2/workers/<id>/deltas`;
//! nothing per delta is written to SQLite. A subscriber that falls behind on deltas loses them and gets `resync` for
//! deltas only (`delta.resync`), after which it reloads the item's snapshot; the patch stream goes on.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use futures_util::StreamExt as _;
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

/// The next SSE text for a subscriber: a delta, or a `delta.resync` when it fell behind on deltas.
pub async fn next_event(rx: &mut broadcast::Receiver<Delta>) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
        Err(_) => Some(": keep-alive\n\n".into()),
        Ok(Ok(d)) => {
            let data = json!({"step_id": d.step_id, "item_id": d.item_id, "text": d.text});
            Some(format!("event: delta\ndata: {data}\n\n"))
        }
        Ok(Err(broadcast::error::RecvError::Lagged(missed))) => {
            Some(format!("event: delta.resync\ndata: {}\n\n", json!({"missed": missed})))
        }
        Ok(Err(broadcast::error::RecvError::Closed)) => None,
    }
}

/// The typed patches one committed event implies, read from `view` now.
pub fn frames_for(view: &dyn kordlet_domain::View, event: &kordlet_types::Envelope) -> Vec<(&'static str, Value)> {
    let field = |k: &str| event.payload.get(k).and_then(Value::as_str).map(str::to_string);
    let run_of_stream = event.stream.strip_prefix("run:").map(str::to_string);
    let mut out: Vec<(&'static str, Value)> = Vec::new();
    let card = |id: &str, out: &mut Vec<(&'static str, Value)>| {
        if let Some(doc) = view.card(id).map(|c| c.to_v1()) {
            let v = super::cards::card_view(view, &doc);
            out.push(("card.patched", serde_json::to_value(v).unwrap_or(Value::Null)));
        }
    };
    let family = event.kind.split('.').next().unwrap_or("");
    match family {
        "card" => {
            if let Some(id) = field("card_id").or_else(|| field("id")) {
                card(&id, &mut out);
            }
        }
        "run" => {
            let run_id = run_of_stream.or_else(|| field("run_id"));
            if let Some(run) = run_id.as_deref().and_then(|id| super::cards::run_view(view, id)) {
                let card_id = run.card_id.clone();
                out.push(("run.patched", serde_json::to_value(run).unwrap_or(Value::Null)));
                if let Some(id) = card_id {
                    card(&id, &mut out);
                }
            }
        }
        "job" | "step" => {
            let step_id = field("job_id").or_else(|| field("step_id")).or_else(|| field("id"));
            if let Some(step) = step_id.as_deref().and_then(|id| view.step(id)).map(|s| s.to_v1()) {
                let run_id = step.get("run_id").and_then(Value::as_str).unwrap_or("").to_string();
                out.push((
                    "step.progress",
                    json!({"run_id": run_id, "step": super::cards::step_view(&step)}),
                ));
            }
        }
        "approval" => {
            if let Some(id) = field("approval_id").or_else(|| field("id")) {
                out.push(("approval.patched", json!({"approval_id": id, "kind": event.kind})));
            }
        }
        _ => {}
    }
    out
}

/// The SSE text of one committed event: its patches, each with the event's `id`, or the `id` alone.
pub fn sse_for(view: &dyn kordlet_domain::View, event: &kordlet_types::Envelope) -> String {
    let frames = frames_for(view, event);
    if frames.is_empty() {
        return format!("id: {}\n\n", event.seq);
    }
    frames
        .into_iter()
        .map(|(name, data)| format!("id: {}\nevent: {name}\ndata: {data}\n\n", event.seq))
        .collect()
}

/// Where the client resumes: `Last-Event-ID`, else the journal head (live from now).
fn resume_after(state: &AppState, headers: &http::HeaderMap) -> Result<i64, ApiError> {
    if let Some(v) = headers
        .get("last-event-id")
        .filter(|v| !v.as_bytes().iter().all(u8::is_ascii_whitespace))
    {
        return v
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::BadRequest("Last-Event-ID must be a journal sequence".into()));
    }
    Ok(state.journal.readers().head().ok().flatten().map_or(0, |c| c.seq))
}

enum Source {
    Patch(kordlet_controller::bus::StreamItem),
    Delta(Option<String>),
    /// The bus ended: so does the response, and the client reconnects.
    End,
}

/// How long a stream sends deltas and keep-alives between two checks of its viewer. Every patch is checked.
pub const RECHECK: Duration = Duration::from_secs(1);

/// Who a stream is for, checked again while it runs: the credentials it opened with must still name the owner.
struct Viewer {
    live: kordlet_controller::Handle,
    auth: crate::auth::identity::Auth,
    headers: http::HeaderMap,
    checked: std::time::Instant,
}

impl Viewer {
    /// The request's credentials again, as the stream opened with them: a session revoked, logged out or expired
    /// since, or a node credential revoked, ends the stream.
    async fn recheck(&mut self) -> Result<(), String> {
        let caller = self
            .auth
            .identify(&self.headers)
            .await
            .map_err(|e| ApiError::from(e).to_string())?;
        require_owner(&caller).map_err(|e| e.to_string())?;
        self.checked = std::time::Instant::now();
        Ok(())
    }
}

async fn get_stream(
    State(state): State<AppState>,
    caller: Identity,
    headers: http::HeaderMap,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let after = resume_after(&state, &headers)?;
    let patches = state
        .controller
        .subscribe(after)
        .map(Source::Patch)
        .chain(futures_util::stream::once(async { Source::End }));
    let deltas = futures_util::stream::unfold(hub().subscribe(), |mut rx| async move {
        let text = next_event(&mut rx).await;
        let done = text.is_none();
        (!done).then_some((Source::Delta(text), rx))
    });
    let merged = Box::pin(futures_util::stream::select(patches, deltas));
    let watch = Viewer {
        live: state.controller.clone(),
        auth: state.auth.clone(),
        headers,
        checked: std::time::Instant::now(),
    };
    let stream = futures_util::stream::unfold((merged, watch, false), |(mut merged, mut watch, ended)| async move {
        if ended {
            return None;
        }
        let item = futures_util::StreamExt::next(&mut merged).await?;
        let patch = matches!(item, Source::Patch(_));
        if (patch || watch.checked.elapsed() >= RECHECK)
            && let Err(why) = watch.recheck().await
        {
            let frame = format!(
                "event: session.ended\ndata: {}\n\n",
                json!({"code": "session_ended", "message": why})
            );
            return Some((Ok(frame), (merged, watch, true)));
        }
        let live = &watch.live;
        let (text, end) = match item {
            Source::Patch(kordlet_controller::bus::StreamItem::Event(e)) => {
                let view = live.live();
                (sse_for(&*view, &e), false)
            }
            Source::Patch(kordlet_controller::bus::StreamItem::Resync { last_seq }) => (
                format!("event: resync\ndata: {}\n\n", json!({"last_seq": last_seq})),
                true,
            ),
            Source::Delta(text) => (text.unwrap_or_default(), false),
            Source::End => return None,
        };
        Some((Ok::<_, std::io::Error>(text), (merged, watch, end)))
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
        assert!(first.starts_with("event: delta.resync"), "{first}");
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
