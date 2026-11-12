//! `GET /api/v1/stream`: server-sent events for the owner's live wall (`swarmhub/server.py:223-305`).
//!
//! The frames are v1's: `hello {events_after, transcript_after, server_time}` first, then `events {events,
//! events_after}`, `transcript {entries, transcript_after}` and `live {...}` (only when something that matters in
//! it changed), `: ping` every 15 s, and the server closes after 300 s. The cursors are v1's too: `events_after` is
//! the journal's `v1_cursor` (v1's `events.id`) and `transcript_after` is `v1_seq`, so a client that holds a cursor
//! from before an import resumes without a gap or a repeat. `worker.progress` events are not shown. The stream is
//! for the owner only: a brain credential is refused as a worker is.
//!
//! Frames are produced by [`StreamRun`], which reads the journal and `transcript.db` through read pools and wakes on
//! the controller's event bus (or after a short poll, which is how new transcript rows are noticed). Every
//! deadline is measured on the controller's clock, so a test moves a manual clock instead of waiting. The bus also
//! ends the stream when the controller stops, so a shutdown does not wait for open streams.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use bytes::Bytes;
use futures_util::FutureExt;
use kordlet_api::auth::identity::Identity;
use kordlet_api::errors::{ApiError, py_json};
use kordlet_api::state::AppState;
use kordlet_controller::EventStream;
use kordlet_controller::bus::StreamItem;
use kordlet_types::Clock;
use serde_json::{Map, Value, json};

use crate::api::live::{self, Query, blocking, owner_only};
use crate::api::transcript::Transcripts;
use crate::import::events::CREATED_AT_KEY;
use crate::render::live as render;

/// The events and transcript entries one pass reads at most (v1's `limit=500`).
const BATCH: usize = 500;

/// How long the stream waits and how often it speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    /// The longest an idle pass waits before it looks at the transcript again.
    pub poll: Duration,
    /// A comment line every this many microseconds.
    pub ping_us: u64,
    /// A `live` frame at most this often.
    pub live_gap_us: u64,
    /// A `live` frame is considered even when nothing happened after this long.
    pub live_idle_us: u64,
    /// The server closes the stream after this long.
    pub deadline_us: u64,
}

impl Default for Timings {
    fn default() -> Self {
        Timings {
            poll: Duration::from_millis(250),
            ping_us: 15_000_000,
            live_gap_us: 2_000_000,
            live_idle_us: 10_000_000,
            deadline_us: 300_000_000,
        }
    }
}

/// One `event: <kind>` frame.
pub fn frame(kind: &str, value: &Value) -> Bytes {
    let mut out = format!("event: {kind}\ndata: ").into_bytes();
    out.extend(py_json(value));
    out.extend(b"\n\n");
    Bytes::from(out)
}

/// Turns true when the controller stops, so an open stream ends instead of holding up a graceful shutdown.
///
/// `Handle::on_shutdown` keeps every hook until shutdown, so one hook is registered per controller and every stream
/// shares its receiver. The registry holds the controller's configuration weakly: an entry whose controller is gone
/// is dropped, and an address that a later controller reuses is not mistaken for the old one.
fn stopped(controller: &kordlet_controller::Handle) -> tokio::sync::watch::Receiver<bool> {
    use std::sync::{Arc, LazyLock, Mutex, Weak};

    use kordlet_controller::Config;
    type Entry = (Weak<Config>, tokio::sync::watch::Receiver<bool>);
    static HOOKS: LazyLock<Mutex<Vec<Entry>>> = LazyLock::new(|| Mutex::new(Vec::new()));
    let config = controller.config();
    let mut hooks = HOOKS.lock().unwrap_or_else(|p| p.into_inner());
    hooks.retain(|(weak, _)| weak.strong_count() > 0);
    if let Some((_, receiver)) = hooks
        .iter()
        .find(|(weak, _)| weak.upgrade().is_some_and(|c| Arc::ptr_eq(&c, &config)))
    {
        return receiver.clone();
    }
    let (sender, receiver) = tokio::sync::watch::channel(false);
    controller.on_shutdown(Box::new(move || {
        let _ = sender.send(true);
    }));
    hooks.push((Arc::downgrade(&config), receiver.clone()));
    receiver
}

/// A stream in progress: what it has sent, where its cursors are, and when it last spoke.
pub struct StreamRun {
    state: AppState,
    clock: std::sync::Arc<dyn Clock>,
    timings: Timings,
    stopped: tokio::sync::watch::Receiver<bool>,
    transcripts: Transcripts,
    bus: EventStream,
    queue: VecDeque<Bytes>,
    start: (Option<i64>, Option<i64>),
    hello_sent: bool,
    done: bool,
    events_after: i64,
    transcript_after: i64,
    started_us: u64,
    ping_us: u64,
    live_at_us: Option<u64>,
    live_print: Option<Value>,
}

/// What one pass read.
struct Read {
    events: Vec<kordlet_types::Envelope>,
    created: Map<String, Value>,
    entries: Vec<Value>,
}

impl StreamRun {
    /// Starts a stream whose cursors default to "now" (`events_after` and `transcript_after` of `start`).
    pub fn new(state: AppState, timings: Timings, start: (Option<i64>, Option<i64>)) -> StreamRun {
        let clock = state.controller.journal().clock();
        let now = clock.continuous_us();
        let bus = state.controller.subscribe(state.controller.live().last_seq());
        StreamRun {
            stopped: stopped(&state.controller),
            transcripts: Transcripts::open(state.controller.journal().dir()),
            state,
            clock,
            timings,
            bus,
            queue: VecDeque::new(),
            start,
            hello_sent: false,
            done: false,
            events_after: 0,
            transcript_after: 0,
            started_us: now,
            ping_us: now,
            live_at_us: None,
            live_print: None,
        }
    }

    /// The next chunk to write; `None` when the stream is over.
    pub async fn next_chunk(&mut self) -> Option<Bytes> {
        loop {
            if let Some(chunk) = self.queue.pop_front() {
                return Some(chunk);
            }
            if self.done {
                return None;
            }
            if self.pass().await.is_err() {
                // Headers are sent already: end this stream and let the client reconnect.
                self.done = true;
            }
        }
    }

    /// The body of the HTTP answer.
    pub fn into_body(self) -> Body {
        let stream = futures_util::stream::unfold(self, |mut run| async move {
            let chunk = run.next_chunk().await?;
            Some((Ok::<Bytes, Infallible>(chunk), run))
        });
        Body::from_stream(stream)
    }

    fn push(&mut self, kind: &str, value: &Value) {
        self.queue.push_back(frame(kind, value));
    }

    fn now_secs(&self) -> f64 {
        self.clock.now().0 as f64 / 1e6
    }

    async fn pass(&mut self) -> Result<(), ApiError> {
        if !self.hello_sent {
            return self.hello().await;
        }
        let now = self.clock.continuous_us();
        if now.saturating_sub(self.started_us) >= self.timings.deadline_us || *self.stopped.borrow() {
            self.done = true;
            return Ok(());
        }
        let state = self.state.clone();
        let (after_events, after_entries) = (self.events_after, self.transcript_after);
        self.transcripts = self.transcripts.refreshed(state.controller.journal().dir());
        let transcripts = self.transcripts.clone();
        let read = blocking(move || {
            let journal = state.controller.journal();
            let readers = journal.readers();
            let events = readers.events_after_v1(after_events, BATCH)?;
            let created = if events.is_empty() {
                Map::new()
            } else {
                readers
                    .setting(CREATED_AT_KEY)?
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default()
            };
            let entries = transcripts.after(after_entries, None, None, BATCH as i64)?;
            Ok(Read {
                events,
                created,
                entries,
            })
        })
        .await?;
        let (had_events, had_entries) = (!read.events.is_empty(), !read.entries.is_empty());
        if let Some(last) = read.events.last() {
            self.events_after = last.v1_cursor.unwrap_or(self.events_after);
            let shown: Vec<Value> = read
                .events
                .iter()
                .filter(|e| e.kind != "worker.progress")
                .filter_map(|e| render::event_row(e, &read.created))
                .collect();
            if !shown.is_empty() {
                let frame = json!({"events": shown, "events_after": self.events_after});
                self.push("events", &frame);
            }
        }
        if let Some(last) = read.entries.last() {
            self.transcript_after = last.get("seq").and_then(Value::as_i64).unwrap_or(self.transcript_after);
            let frame = json!({"entries": read.entries, "transcript_after": self.transcript_after});
            self.push("transcript", &frame);
        }
        let since_live = self.live_at_us.map_or(u64::MAX, |at| now.saturating_sub(at));
        if (had_events || had_entries || since_live > self.timings.live_idle_us)
            && since_live >= self.timings.live_gap_us
        {
            let snapshot = live::snapshot_with(&self.state, self.transcripts.clone());
            let payload = blocking(move || Ok(render::live(&snapshot))).await?;
            self.live_at_us = Some(now);
            let print = render::live_fingerprint(&payload);
            if self.live_print.as_ref() != Some(&print) {
                self.live_print = Some(print);
                self.push("live", &payload);
            }
        }
        if now.saturating_sub(self.ping_us) > self.timings.ping_us {
            self.queue.push_back(Bytes::from_static(b": ping\n\n"));
            self.ping_us = now;
        }
        if !had_events && !had_entries && self.queue.is_empty() {
            self.wait().await;
        }
        Ok(())
    }

    /// `hello`, with the cursors the client gave or, by default, the newest ones.
    async fn hello(&mut self) -> Result<(), ApiError> {
        let state = self.state.clone();
        let (events, entries) = self.start;
        let transcripts = self.transcripts.clone();
        let (events_after, transcript_after) = blocking(move || {
            let events_after =
                match events {
                    Some(cursor) => cursor,
                    None => state.controller.journal().readers().with(|c| {
                        Ok(c.query_row("SELECT COALESCE(MAX(v1_cursor), 0) FROM events", [], |r| r.get(0))?)
                    })?,
                };
            let transcript_after = match entries {
                Some(cursor) => cursor,
                None => transcripts.v1_seq()?,
            };
            Ok((events_after, transcript_after))
        })
        .await?;
        self.events_after = events_after;
        self.transcript_after = transcript_after;
        self.hello_sent = true;
        let frame = json!({
            "events_after": events_after,
            "transcript_after": transcript_after,
            "server_time": self.now_secs(),
        });
        self.push("hello", &frame);
        Ok(())
    }

    /// Waits for the next event on the bus, or a short poll for the transcript, whichever comes first.
    async fn wait(&mut self) {
        let poll = tokio::time::sleep(self.timings.poll);
        let mut stopped = self.stopped.clone();
        let stop = async move {
            let _ = stopped.wait_for(|stopped| *stopped).await;
        };
        tokio::pin!(poll, stop);
        tokio::select! {
            item = self.bus.next() => self.woken(item),
            () = &mut stop => self.done = true,
            () = &mut poll => {}
        }
    }

    /// Handles what the bus said and discards what piled up behind it, so a burst costs one pass.
    fn woken(&mut self, first: Option<StreamItem>) {
        let mut item = first;
        loop {
            match item {
                None => {
                    // The controller stopped.
                    self.done = true;
                    return;
                }
                Some(StreamItem::Resync { last_seq }) => {
                    self.bus = self.state.controller.subscribe(last_seq);
                }
                Some(StreamItem::Event(_)) => {}
            }
            match self.bus.next().now_or_never() {
                Some(next) => item = next,
                None => return,
            }
        }
    }
}

async fn stream_route(state: &AppState, identity: &Identity, request: Request) -> Result<Response, ApiError> {
    owner_only(identity)?;
    if request.method() != Method::GET || request.uri().path().trim_end_matches('/') != "/api/v1/stream" {
        return Err(ApiError::UnknownRoute);
    }
    let query = Query::parse(request.uri().query());
    let events = if query.has("events_after") {
        Some(query.number("events_after")?)
    } else {
        None
    };
    let entries = if query.has("transcript_after") {
        Some(query.number("transcript_after")?)
    } else {
        None
    };
    let run = StreamRun::new(state.clone(), Timings::default(), (events, entries));
    let mut response = (StatusCode::OK, run.into_body()).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONNECTION, "close"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    Ok(response)
}

async fn handle(State(state): State<AppState>, identity: Identity, request: Request) -> Response {
    match stream_route(&state, &identity, request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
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

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/stream", any(handle))
        .route("/api/v1/stream/", any(handle))
        .route("/api/v1/stream/{*rest}", any(handle))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use kordlet_journal::transcript::TranscriptRow;
    use kordlet_types::TsUs;

    use super::*;
    use crate::api::live::testing::*;

    /// One frame: its event name and parsed data.
    fn parse(chunk: &Bytes) -> (String, Value) {
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        if text.starts_with(": ping") {
            return ("ping".to_string(), Value::Null);
        }
        let (head, data) = text.split_once("\ndata: ").unwrap();
        let name = head.strip_prefix("event: ").unwrap().to_string();
        (name, serde_json::from_str(data.trim_end()).unwrap())
    }

    async fn next(run: &mut StreamRun) -> Option<(String, Value)> {
        let chunk = tokio::time::timeout(Duration::from_secs(10), run.next_chunk())
            .await
            .expect("the stream stalled")?;
        Some(parse(&chunk))
    }

    async fn frame_named(run: &mut StreamRun, name: &str) -> Value {
        loop {
            let (kind, data) = next(run).await.expect("the stream ended");
            if kind == name {
                return data;
            }
        }
    }

    /// Appends a v1-visible event straight to the journal and answers its v1 cursor.
    fn append(h: &Harness, kind: &str, run_id: Option<&str>, data: Value) -> i64 {
        let mut event = kordlet_domain::view::v1_event(kind, data.as_object().cloned().unwrap(), run_id).unwrap();
        event.actor = "test".to_string();
        let now = TsUs((T0 + 1) * 1_000_000);
        let committed = h
            .journal
            .writer()
            .submit(move |tx| tx.append(vec![event], now))
            .wait()
            .unwrap();
        committed.value[0].v1_cursor.unwrap()
    }

    fn row(job: &str, entry: &str, v1_seq: i64, text: &str) -> TranscriptRow {
        TranscriptRow {
            job_id: job.to_string(),
            entry_id: entry.to_string(),
            run_id: "run-1".to_string(),
            seq: 0,
            v1_seq,
            data: json!({"id": entry, "kind": "message", "ts": T0 as f64, "text": text, "seq": v1_seq, "job_id": job, "run_id": "run-1"}),
        }
    }

    async fn harness() -> Harness {
        Harness::start(standard(), vec![lease("job-1"), lease("job-4")]).await
    }

    #[tokio::test]
    async fn the_stream_says_hello_with_the_newest_cursors_then_shows_the_live_picture() {
        let h = harness().await;
        h.upsert(
            "job-1",
            "run-1",
            vec![entry("m1", "message", -5, json!({"text": "first"}))],
        );
        let cursor = append(&h, "job.started", Some("run-1"), json!({"job_id": "job-1"}));
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        let (kind, hello) = next(&mut run).await.unwrap();
        assert_eq!(kind, "hello");
        assert_eq!(hello["events_after"], json!(cursor));
        assert_eq!(hello["transcript_after"], json!(1));
        assert_eq!(hello["server_time"].as_f64().unwrap(), T0 as f64);
        let (kind, live) = next(&mut run).await.unwrap();
        assert_eq!(kind, "live", "the first live frame follows at once");
        assert_eq!(live["active"][0]["id"], json!("job-1"));
        h.stop().await;
    }

    #[tokio::test]
    async fn new_entries_and_events_arrive_once_each_in_cursor_order() {
        let h = harness().await;
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        let hello = frame_named(&mut run, "hello").await;
        frame_named(&mut run, "live").await;
        h.upsert(
            "job-1",
            "run-1",
            vec![
                entry("m1", "message", -5, json!({"text": "Planning the export"})),
                entry(
                    "t1",
                    "tool",
                    -4,
                    json!({"tool": {"name": "Read", "title": "src/export.py"}, "status": "running"}),
                ),
            ],
        );
        let transcript = frame_named(&mut run, "transcript").await;
        let entries = transcript["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["seq"], json!(1));
        assert_eq!(entries[1]["seq"], json!(2));
        assert_eq!(entries[1]["job_id"], json!("job-1"));
        assert_eq!(transcript["transcript_after"], json!(2));
        // The picture was sent less than two seconds ago, so the change waits for the next idle look, as in v1.
        h.clock.advance(11);
        let live = frame_named(&mut run, "live").await;
        assert_eq!(live["active"][0]["activity"], json!("reading `src/export.py`"));
        // A rewrite of an entry moves it to the newest position and is delivered again, as v1 does.
        h.upsert(
            "job-1",
            "run-1",
            vec![entry(
                "t1",
                "tool",
                -4,
                json!({"tool": {"name": "Read"}, "status": "ok"}),
            )],
        );
        let again = frame_named(&mut run, "transcript").await;
        assert_eq!(again["entries"][0]["seq"], json!(3));
        assert_eq!(again["entries"][0]["status"], json!("ok"));
        let first = append(&h, "job.started", Some("run-1"), json!({"job_id": "job-1"}));
        let second = append(&h, "job.succeeded", Some("run-1"), json!({"job_id": "job-1"}));
        let events = frame_named(&mut run, "events").await;
        let ids: Vec<i64> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [first, second]);
        assert_eq!(events["events_after"], json!(second));
        assert!(first > hello["events_after"].as_i64().unwrap());
        let row = &events["events"][0];
        assert_eq!(row["kind"], json!("job.started"));
        assert_eq!(row["run_id"], json!("run-1"));
        assert_eq!(row["data"], json!({"job_id": "job-1"}));
        assert!(row["created_at"].as_str().unwrap().starts_with("2027-01-15T08:00:01"));
        h.stop().await;
    }

    #[tokio::test]
    async fn a_cursor_from_before_an_import_continues_without_a_gap_or_a_repeat() {
        let h = harness().await;
        // Rows an import copied keep v1's sequence; the stream is resumed at a cursor v1 handed out.
        h.transcripts
            .import(vec![
                row("job-1", "a", 10, "ten"),
                row("job-1", "b", 20, "twenty"),
                row("job-1", "c", 30, "thirty"),
            ])
            .unwrap();
        let first = append(&h, "job.queued", Some("run-1"), json!({"job_id": "job-1"}));
        let second = append(&h, "job.started", Some("run-1"), json!({"job_id": "job-1"}));
        let third = append(&h, "job.succeeded", Some("run-1"), json!({"job_id": "job-1"}));
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (Some(second - 1), Some(15)));
        let hello = frame_named(&mut run, "hello").await;
        assert_eq!(hello["events_after"], json!(second - 1));
        assert_eq!(hello["transcript_after"], json!(15));
        let events = frame_named(&mut run, "events").await;
        let ids: Vec<i64> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [second, third], "events at or before the cursor are not repeated");
        assert!(first < second);
        let transcript = frame_named(&mut run, "transcript").await;
        let seqs: Vec<i64> = transcript["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [20, 30]);
        assert_eq!(transcript["entries"][0]["text"], json!("twenty"));
        // A row written after the import continues the numbering.
        h.upsert("job-1", "run-1", vec![entry("d", "message", 0, json!({"text": "new"}))]);
        let next_frame = frame_named(&mut run, "transcript").await;
        assert_eq!(next_frame["entries"][0]["seq"], json!(31));
        assert_eq!(next_frame["entries"].as_array().unwrap().len(), 1);
        h.stop().await;
    }

    #[tokio::test]
    async fn progress_events_are_hidden_but_their_cursor_is_passed() {
        let h = harness().await;
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        frame_named(&mut run, "hello").await;
        frame_named(&mut run, "live").await;
        let hidden = append(&h, "worker.progress", Some("run-1"), json!({"worker_id": "worker-1"}));
        let shown = append(&h, "job.started", Some("run-1"), json!({"job_id": "job-1"}));
        let events = frame_named(&mut run, "events").await;
        let kinds: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["job.started"]);
        assert!(hidden < shown);
        assert_eq!(events["events_after"], json!(shown));
        // A batch of progress alone sends no frame; the next batch starts after it.
        let only = append(&h, "worker.progress", None, json!({"worker_id": "worker-1"}));
        let after = append(&h, "job.succeeded", Some("run-1"), json!({"job_id": "job-1"}));
        let events = frame_named(&mut run, "events").await;
        assert_eq!(events["events"].as_array().unwrap().len(), 1);
        assert_eq!(events["events"][0]["id"], json!(after));
        assert!(only < after);
        h.stop().await;
    }

    #[tokio::test]
    async fn a_ping_every_fifteen_seconds_and_a_close_after_three_hundred() {
        let h = harness().await;
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        frame_named(&mut run, "hello").await;
        frame_named(&mut run, "live").await;
        h.clock.advance(14);
        h.upsert(
            "job-1",
            "run-1",
            vec![entry("m", "message", 0, json!({"text": "busy"}))],
        );
        let (kind, _) = next(&mut run).await.unwrap();
        assert_eq!(kind, "transcript", "no ping before fifteen seconds");
        h.clock.advance(2);
        let mut pinged = false;
        for _ in 0..4 {
            let (kind, _) = next(&mut run).await.unwrap();
            pinged |= kind == "ping";
            if pinged {
                break;
            }
        }
        assert!(pinged, "a comment line after fifteen seconds");
        h.clock.advance(300);
        loop {
            match next(&mut run).await {
                None => break,
                Some((kind, _)) => assert!(matches!(kind.as_str(), "live" | "ping" | "transcript"), "{kind}"),
            }
        }
        h.stop().await;
    }

    #[tokio::test]
    async fn a_live_frame_is_sent_only_when_something_that_matters_changed() {
        let h = harness().await;
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        frame_named(&mut run, "hello").await;
        frame_named(&mut run, "live").await;
        // Time passing changes elapsed times and ages, which are not part of the picture: after an event (so that
        // a pass looks at the picture again) and a quarter of a minute (so that a ping is due), the frames are the
        // event and the ping, and no live frame between them.
        h.clock.advance(3);
        append(&h, "job.started", Some("run-1"), json!({"job_id": "job-1"}));
        let (kind, _) = next(&mut run).await.unwrap();
        assert_eq!(kind, "events");
        h.clock.advance(16);
        let (kind, _) = next(&mut run).await.unwrap();
        assert_eq!(kind, "ping", "the live picture did not change");
        // A new line of work changes the picture.
        h.upsert(
            "job-1",
            "run-1",
            vec![entry("m1", "message", 0, json!({"text": "now something else"}))],
        );
        h.clock.advance(3);
        let live = frame_named(&mut run, "live").await;
        assert_eq!(live["active"][0]["activity"], json!("now something else"));
        h.stop().await;
    }

    #[tokio::test]
    async fn no_planted_secret_reaches_a_frame() {
        let h = harness().await;
        let planted = kordlet_secrets::canary::corpus(&mut kordlet_secrets::sign::OsEntropy);
        let mut entries = Vec::new();
        for (i, p) in planted.iter().enumerate() {
            entries.push(entry(
                &format!("c{i}"),
                "message",
                -10,
                json!({"text": p.text, "tool": {"name": "Bash", "title": p.text, "input": p.text}, "output": p.text}),
            ));
        }
        h.upsert("job-1", "run-1", entries);
        let mut data = Map::new();
        for (i, p) in planted.iter().enumerate() {
            data.insert(format!("note{i}"), json!(p.text));
        }
        append(&h, "job.started", Some("run-1"), Value::Object(data));
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (Some(0), Some(0)));
        let mut all = String::new();
        for want in ["hello", "events", "transcript", "live"] {
            let (kind, data) = next(&mut run).await.unwrap();
            assert_eq!(kind, want);
            all.push_str(&data.to_string());
        }
        let leaks = kordlet_secrets::canary::find_planted(&all, &planted);
        assert!(leaks.is_empty(), "leaked: {leaks:?}");
        assert!(all.contains("[redacted]"), "the text itself still arrives");
        h.stop().await;
    }

    #[tokio::test]
    async fn the_stream_ends_when_the_controller_stops() {
        let h = harness().await;
        let mut run = StreamRun::new(h.state.clone(), Timings::default(), (None, None));
        frame_named(&mut run, "hello").await;
        frame_named(&mut run, "live").await;
        h.state.controller.shutdown().await;
        loop {
            if next(&mut run).await.is_none() {
                break;
            }
        }
        h.stop().await;
    }

    #[tokio::test]
    async fn over_http_the_owner_gets_event_stream_headers_and_everyone_else_is_refused() {
        let h = harness().await;
        h.upsert(
            "job-1",
            "run-1",
            vec![entry("m1", "message", 0, json!({"text": "hello"}))],
        );
        let mut sse = h.sse("/api/v1/stream?transcript_after=0", ADMIN).await.unwrap();
        let hello = sse.next().await.unwrap().unwrap();
        assert_eq!(hello.event, "hello");
        let hello: Value = serde_json::from_str(&hello.data).unwrap();
        assert_eq!(hello["transcript_after"], json!(0));
        let mut seen = Vec::new();
        while !(seen.contains(&"transcript".to_string()) && seen.contains(&"live".to_string())) {
            let event = sse.next().await.unwrap().unwrap();
            seen.push(event.event);
        }
        drop(sse);
        for token in [WORKER, BRAIN, READER] {
            let denied = h.get("/api/v1/stream", Some(token)).await;
            assert_eq!(denied.status.as_u16(), 403);
            assert_eq!(
                json_of(&denied),
                json!({"error": "Live agent feeds require owner access"})
            );
        }
        assert_eq!(h.get("/api/v1/stream", None).await.status.as_u16(), 403);
        let bad = h.get("/api/v1/stream?events_after=x", Some(ADMIN)).await;
        assert_eq!(bad.status.as_u16(), 400);
        assert_eq!(json_of(&bad), json!({"error": "events_after must be an integer"}));
        let worse = h.get("/api/v1/stream?transcript_after=1.5", Some(ADMIN)).await;
        assert_eq!(json_of(&worse), json!({"error": "transcript_after must be an integer"}));
        let wrong = h.call(Method::POST, "/api/v1/stream", Some(ADMIN), None).await;
        assert_eq!(wrong.status.as_u16(), 404);
        assert_eq!(json_of(&wrong), json!({"error": "Unknown route"}));
        h.stop().await;
    }

    #[tokio::test]
    async fn the_response_carries_v1s_stream_headers() {
        let h = harness().await;
        let request = Request::builder().uri("/api/v1/stream").body(Body::empty()).unwrap();
        let response = stream_route(&h.state, &Harness::owner(), request).await.unwrap();
        let headers = response.headers();
        assert_eq!(headers["content-type"], "text/event-stream; charset=utf-8");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-accel-buffering"], "no");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["connection"], "close");
        h.stop().await;
    }

    #[test]
    fn a_frame_is_v1s_wire_text() {
        let chunk = frame("hello", &json!({"events_after": 3, "server_time": 1.5, "t": "é"}));
        assert_eq!(
            String::from_utf8(chunk.to_vec()).unwrap(),
            "event: hello\ndata: {\"events_after\": 3, \"server_time\": 1.5, \"t\": \"é\"}\n\n"
        );
        let timings = Timings::default();
        assert_eq!((timings.ping_us, timings.deadline_us), (15_000_000, 300_000_000));
    }
}
