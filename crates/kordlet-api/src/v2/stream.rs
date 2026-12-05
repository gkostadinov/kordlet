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
//! [`RECHECK`], idle or not: once the credentials it opened with no longer name the owner (the session was revoked,
//! logged out or expired), the stream sends `session.ended` and ends, and a reconnect is refused. A session's expiry is
//! checked locally on every look; the stored sessions are read at most once per [`RECHECK`], without refreshing the
//! session's `last_seen`. A storage error is retried, and only [`TRANSIENT_LIMIT`] failures in a row end the stream.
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

/// The most bytes of delta text one worker may send in one second; what comes beyond it in that second is dropped
/// (deltas are ephemeral, and the entries carry the whole text).
pub const WORKER_BYTES_PER_SECOND: usize = 256 * 1024;

/// The in-memory fan-out of ephemeral frames.
#[derive(Debug)]
pub struct DeltaHub {
    tx: broadcast::Sender<Delta>,
    /// Each worker's bytes in its current one-second window.
    rates: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, usize)>>,
}

impl Default for DeltaHub {
    fn default() -> DeltaHub {
        let (tx, _) = broadcast::channel(BACKLOG);
        DeltaHub {
            tx,
            rates: std::sync::Mutex::default(),
        }
    }
}

impl DeltaHub {
    /// Whether `worker` may send `bytes` more of delta text at `now` ([`WORKER_BYTES_PER_SECOND`]); counts them when it
    /// may. A worker's window starts at the first delta it sends after the last one ended.
    pub fn admit(&self, worker: &str, bytes: usize, now: std::time::Instant) -> bool {
        let mut rates = self.rates.lock().unwrap_or_else(|p| p.into_inner());
        let slot = rates.entry(worker.to_string()).or_insert((now, 0));
        if now.duration_since(slot.0) >= Duration::from_secs(1) {
            *slot = (now, 0);
        }
        if slot.1 + bytes > WORKER_BYTES_PER_SECOND {
            return false;
        }
        slot.1 += bytes;
        true
    }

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
/// Every text is redacted again as the live feed redacts what it shows (`kordlet_secrets::redact::redact`): the worker
/// already redacted it with the session's secrets, a piece at a time and never a secret in halves.
pub fn accept(worker: &str, body: &Value, runs: &dyn Fn(&str) -> bool) -> usize {
    accept_into(&hub(), worker, body, runs, std::time::Instant::now())
}

/// [`accept`] into `hub`, within the worker's rate ([`DeltaHub::admit`]); the whole body counts at `now`, the moment it
/// arrived, however long redacting its pieces takes.
pub fn accept_into(
    hub: &DeltaHub,
    worker: &str,
    body: &Value,
    runs: &dyn Fn(&str) -> bool,
    now: std::time::Instant,
) -> usize {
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
        if text.is_empty() || text.len() > 64 * 1024 || s("item_id").is_empty() || !runs(&s("step_id")) {
            continue;
        }
        if !hub.admit(worker, text.len(), now) {
            continue;
        }
        let text = kordlet_secrets::redact::redact(&text).into_owned();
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
    /// A look at the viewer, every [`RECHECK`].
    Tick,
    /// The bus ended: so does the response, and the client reconnects.
    End,
}

/// The longest a stream goes between two looks at its viewer, and the most often it reads the stored sessions.
pub const RECHECK: Duration = Duration::from_secs(1);
/// Storage errors in a row after which a stream ends rather than go on unchecked.
pub const TRANSIENT_LIMIT: u32 = 30;

/// Who a stream is for, checked again while it runs: the credentials it opened with must still name the owner.
struct Viewer {
    live: kordlet_controller::Handle,
    auth: crate::auth::identity::Auth,
    headers: http::HeaderMap,
    /// A browser's session cookie: its expiry is known locally, its revocation from the stored sessions.
    cookie: Option<String>,
    expires_us: Option<i64>,
    read_at: Option<std::time::Instant>,
    failures: u32,
}

impl Viewer {
    fn new(state: &AppState, headers: http::HeaderMap) -> Viewer {
        let bearer = crate::auth::identity::bearer_client(&headers);
        let cookie = (!bearer)
            .then(|| {
                headers
                    .get(http::header::COOKIE)
                    .and_then(|c| c.to_str().ok())
                    .map(str::to_string)
            })
            .flatten();
        Viewer {
            live: state.controller.clone(),
            auth: state.auth.clone(),
            headers,
            cookie,
            expires_us: None,
            read_at: None,
            failures: 0,
        }
    }

    /// Whether the credentials the stream opened with still name the owner. `Err` with why when they no longer do;
    /// `Ok` also while storage fails, up to [`TRANSIENT_LIMIT`] looks in a row.
    async fn recheck(&mut self) -> Result<(), String> {
        if self.expires_us.is_some_and(|t| self.auth.now().0 >= t) {
            return Err("The session has expired".into());
        }
        if self.read_at.is_some_and(|t| t.elapsed() < RECHECK) {
            return Ok(());
        }
        self.read_at = Some(std::time::Instant::now());
        let looked = match &self.cookie {
            // The stored session itself, read without refreshing its `last_seen`.
            Some(cookie) => match self.auth.session(cookie).await {
                Ok(Some(row)) => {
                    self.expires_us = Some(row.expires_us);
                    Ok(())
                }
                Ok(None) => Err(Some("The session was revoked, logged out or has expired".to_string())),
                Err(crate::auth::identity::AuthError::Internal) => Err(None),
                Err(e) => Err(Some(ApiError::from(e).to_string())),
            },
            None => match self.auth.identify(&self.headers).await {
                Ok(caller) => require_owner(&caller).map_err(|e| Some(e.to_string())),
                Err(crate::auth::identity::AuthError::Internal) => Err(None),
                Err(e) => Err(Some(ApiError::from(e).to_string())),
            },
        };
        match looked {
            Ok(()) => {
                self.failures = 0;
                Ok(())
            }
            Err(Some(why)) => Err(why),
            Err(None) => {
                self.failures += 1;
                if self.failures >= TRANSIENT_LIMIT {
                    Err("The session could not be checked".into())
                } else {
                    Ok(())
                }
            }
        }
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
    let ticks = futures_util::stream::unfold(tokio::time::interval(RECHECK), |mut every| async move {
        every.tick().await;
        Some((Source::Tick, every))
    });
    let merged = Box::pin(futures_util::stream::select(
        futures_util::stream::select(patches, deltas),
        ticks,
    ));
    let mut watch = Viewer::new(&state, headers);
    // The look the stream opened with: it records the session's expiry.
    if let Err(why) = watch.recheck().await {
        return Err(ApiError::Forbidden(why));
    }
    let stream = futures_util::stream::unfold((merged, watch, false), |(mut merged, mut watch, ended)| async move {
        if ended {
            return None;
        }
        let item = futures_util::StreamExt::next(&mut merged).await?;
        if let Err(why) = watch.recheck().await {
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
            Source::Tick => (String::new(), false),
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
        let hub = DeltaHub::default();
        // One clock for the whole test: a machine busy enough to stall a second between two bodies (as a card's Test
        // beside builds was on 2026-12-05) must not open a new window and let the whole body through.
        let start = std::time::Instant::now();
        let accept_at = |worker: &str, body: &Value, runs: &dyn Fn(&str) -> bool, at: std::time::Instant| {
            accept_into(&hub, worker, body, runs, at)
        };
        let accept = |worker: &str, body: &Value, runs: &dyn Fn(&str) -> bool| accept_at(worker, body, runs, start);
        let mine = |s: &str| s == "s";
        let n = accept(
            "w1",
            &json!({"deltas": [{"step_id": "s", "item_id": "i", "text": "hi"}, {"text": ""},
                {"step_id": "other", "item_id": "i", "text": "not mine"}]}),
            &mine,
        );
        assert_eq!(n, 1, "only the worker's own running step");
        assert_eq!(accept("w1", &json!({}), &mine), 0);
        // What reaches a viewer is redacted again.
        let mut rx = hub.subscribe();
        let token = format!("ghp_{}", "a".repeat(36));
        let n = accept(
            "w1",
            &json!({"deltas": [{"step_id": "s", "item_id": "i", "text": format!("push with {token} now ")}]}),
            &mine,
        );
        assert_eq!(n, 1);
        let seen = rx.try_recv().unwrap();
        assert!(seen.text.starts_with("push"), "{}", seen.text);
        assert!(!seen.text.contains(&token), "{}", seen.text);
        assert!(seen.text.contains("[redacted]"), "{}", seen.text);
        // A worker's deltas are bounded per second; another worker has its own bound.
        let chunk = "x".repeat(60 * 1024);
        let body = json!({"deltas": (0..8).map(|_| json!({"step_id": "s", "item_id": "i", "text": chunk})).collect::<Vec<_>>()});
        let admitted = accept("w2", &body, &mine);
        assert_eq!(
            admitted,
            WORKER_BYTES_PER_SECOND / chunk.len(),
            "within the second's bound"
        );
        assert_eq!(accept("w2", &body, &mine), 0, "the second's bound is spent");
        assert_eq!(accept("w3", &body, &mine), admitted, "per worker");
        let almost = start + Duration::from_millis(999);
        assert_eq!(accept_at("w2", &body, &mine, almost), 0, "still the same second");
        let next = start + Duration::from_secs(1);
        assert_eq!(
            accept_at("w2", &body, &mine, next),
            admitted,
            "the next second has its own bound"
        );
    }
}
