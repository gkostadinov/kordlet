//! The event bus: a ring of recent events and an ephemeral channel for frames that never reach SQLite.
//!
//! The writer loop publishes every committed envelope here once, in sequence order (`writer_loop.rs`). A subscriber
//! names the last sequence it has seen (`Last-Event-ID`) and gets everything after it: from the ring when the ring
//! still holds it, otherwise from the journal through the read pool (the database catch-up path), then live. The
//! live fan-out is a bounded broadcast channel, so a publisher never waits for a subscriber: a subscriber that falls
//! further behind than the channel holds is told to resync and its stream ends. A per-viewer filter is applied when
//! an item is sent to that viewer, so a filtered stream still advances its cursor.
//!
//! Ephemeral frames (token deltas, progress ticks) fan out from memory only and are dropped for a subscriber that
//! cannot keep up.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_util::{Stream, StreamExt};
use kordlet_journal::ReadPool;
use kordlet_types::Envelope;
use tokio::sync::{broadcast, watch};

/// One item of an event stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// A committed event.
    Event(Arc<Envelope>),
    /// The subscriber fell too far behind: it should subscribe again after `last_seq`, the last sequence this stream
    /// delivered (or the one it was opened after). Also sent, with the journal head, to a subscriber that resumes
    /// after a sequence the journal does not have. The stream ends after this item.
    Resync { last_seq: i64 },
}

/// A per-viewer check, applied when an event is sent to that viewer.
pub type ViewerFilter = Arc<dyn Fn(&Envelope) -> bool + Send + Sync>;

/// Events after a sequence number, then live.
pub struct EventStream {
    inner: Pin<Box<dyn Stream<Item = StreamItem> + Send>>,
}

impl EventStream {
    /// The next item; `None` when the stream ended (after a resync, or when the controller stopped).
    pub async fn next(&mut self) -> Option<StreamItem> {
        self.inner.next().await
    }

    /// Keeps only the events `filter` accepts for this viewer. Resync items always pass.
    pub fn filter(self, filter: ViewerFilter) -> EventStream {
        let inner = self.inner.filter(move |item| {
            let keep = match item {
                StreamItem::Event(e) => filter(e),
                StreamItem::Resync { .. } => true,
            };
            futures_util::future::ready(keep)
        });
        EventStream { inner: Box::pin(inner) }
    }
}

impl Stream for EventStream {
    type Item = StreamItem;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamItem>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Sizes of the bus.
#[derive(Debug, Clone, Copy)]
pub struct BusLimits {
    /// Recent events kept in memory for resuming subscribers.
    pub ring: usize,
    /// Events a live subscriber may fall behind before it is told to resync.
    pub lag: usize,
    /// Events read from the journal per catch-up query.
    pub catch_up_batch: usize,
}

impl Default for BusLimits {
    fn default() -> Self {
        BusLimits {
            ring: 4096,
            lag: 1024,
            catch_up_batch: 512,
        }
    }
}

struct BusInner {
    ring: Mutex<VecDeque<Arc<Envelope>>>,
    limits: BusLimits,
    live: broadcast::Sender<Arc<Envelope>>,
    head: watch::Sender<i64>,
    last: AtomicI64,
    readers: ReadPool,
}

/// The committed-event fan-out. Cloning is cheap.
#[derive(Clone)]
pub struct Bus {
    inner: Arc<BusInner>,
}

impl Bus {
    /// A bus whose last published sequence is `last_seq` (the journal head at start).
    pub fn new(readers: ReadPool, last_seq: i64, limits: BusLimits) -> Bus {
        let (live, _) = broadcast::channel(limits.lag.max(1));
        let (head, _) = watch::channel(last_seq);
        Bus {
            inner: Arc::new(BusInner {
                ring: Mutex::new(VecDeque::with_capacity(limits.ring.min(65_536))),
                limits,
                live,
                head,
                last: AtomicI64::new(last_seq),
                readers,
            }),
        }
    }

    /// The last sequence published.
    pub fn last_seq(&self) -> i64 {
        self.inner.last.load(Ordering::SeqCst)
    }

    /// A receiver of the last published sequence, for drivers that catch up from the journal (async projections).
    pub fn head(&self) -> watch::Receiver<i64> {
        self.inner.head.subscribe()
    }

    /// Publishes one committed envelope. Envelopes at or below the last published sequence are ignored, so a
    /// replayed batch is harmless. Never waits for a subscriber.
    pub fn publish(&self, e: Arc<Envelope>) -> bool {
        if e.seq <= self.last_seq() {
            return false;
        }
        {
            let mut ring = self.inner.ring.lock().unwrap_or_else(|p| p.into_inner());
            ring.push_back(e.clone());
            while ring.len() > self.inner.limits.ring.max(1) {
                ring.pop_front();
            }
            self.inner.last.store(e.seq, Ordering::SeqCst);
        }
        self.inner.head.send_replace(e.seq);
        // No subscriber is not an error.
        let _ = self.inner.live.send(e);
        true
    }

    /// Replaces the ring's copy of a published envelope with its committed form after a redaction, so a subscriber
    /// that resumes from the ring later gets the tombstone, not the original payload. Subscribers that already
    /// received the original (live, or holding it in a catch-up batch) cannot be recalled; they learn of the
    /// redaction from the `system.event_redacted` event that follows. Answers whether the ring held it.
    pub fn replace(&self, e: Arc<Envelope>) -> bool {
        let mut ring = self.inner.ring.lock().unwrap_or_else(|p| p.into_inner());
        let Some(front) = ring.front().map(|f| f.seq) else {
            return false;
        };
        let Ok(at) = usize::try_from(e.seq - front) else {
            return false;
        };
        match ring.get_mut(at) {
            Some(slot) if slot.seq == e.seq => {
                *slot = e;
                true
            }
            _ => match ring.iter_mut().find(|s| s.seq == e.seq) {
                Some(slot) => {
                    *slot = e;
                    true
                }
                None => false,
            },
        }
    }

    /// Events after `after` held by the ring, or `None` when the ring no longer reaches back that far.
    fn ring_after(&self, after: i64) -> Option<Vec<Arc<Envelope>>> {
        let ring = self.inner.ring.lock().unwrap_or_else(|p| p.into_inner());
        let first = ring.front().map(|e| e.seq);
        match first {
            Some(first) if first <= after + 1 => Some(ring.iter().filter(|e| e.seq > after).cloned().collect()),
            // An empty ring reaches back to the last published sequence only.
            None if after >= self.last_seq() => Some(Vec::new()),
            _ => None,
        }
    }

    /// Events after `after` from the journal, at most one batch.
    async fn journal_after(&self, after: i64) -> Vec<Arc<Envelope>> {
        let readers = self.inner.readers.clone();
        let limit = self.inner.limits.catch_up_batch.max(1);
        let read = tokio::task::spawn_blocking(move || readers.events_after(after, limit)).await;
        match read {
            Ok(Ok(events)) => events.into_iter().map(Arc::new).collect(),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "an event stream could not catch up from the journal");
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }

    /// Events after `after_seq`, then live.
    pub fn subscribe(&self, after_seq: i64) -> EventStream {
        let state = SubState {
            bus: self.clone(),
            rx: self.inner.live.subscribe(),
            cursor: after_seq,
            backlog: VecDeque::new(),
            live: after_seq >= self.last_seq(),
            checked_ahead: false,
            done: false,
        };
        let inner = futures_util::stream::unfold(state, |mut s| async move {
            let item = s.step().await?;
            Some((item, s))
        });
        EventStream { inner: Box::pin(inner) }
    }
}

struct SubState {
    bus: Bus,
    rx: broadcast::Receiver<Arc<Envelope>>,
    cursor: i64,
    backlog: VecDeque<Arc<Envelope>>,
    /// Caught up: further events come from the live channel, whose lag is the resync signal.
    live: bool,
    /// Whether a cursor ahead of the bus was checked against the journal head.
    checked_ahead: bool,
    done: bool,
}

enum Live {
    Event(Arc<Envelope>),
    Resync,
    Closed,
}

impl SubState {
    async fn step(&mut self) -> Option<StreamItem> {
        if self.done {
            return None;
        }
        loop {
            if let Some(e) = self.backlog.pop_front() {
                if e.seq > self.cursor {
                    self.cursor = e.seq;
                    return Some(StreamItem::Event(e));
                }
                continue;
            }
            if self.cursor > self.bus.last_seq() && !self.checked_ahead {
                // Resuming after a sequence the bus has not published: wrong cursor, or one from another journal.
                // The journal decides, since the post-commit stage may still be publishing a commit.
                self.checked_ahead = true;
                let readers = self.bus.inner.readers.clone();
                let head = tokio::task::spawn_blocking(move || readers.head()).await;
                if let Ok(Ok(head)) = head {
                    let head = head.map_or(0, |c| c.seq);
                    if self.cursor > head {
                        self.done = true;
                        return Some(StreamItem::Resync { last_seq: head });
                    }
                }
            }
            if self.cursor >= self.bus.last_seq() {
                self.live = true;
            }
            let incoming = if !self.live && self.cursor < self.bus.last_seq() {
                // Behind what was published: the ring, or the journal when the ring no longer reaches back. The
                // live receiver restarts at the tail first: whatever it skips is in the ring or the journal, so a
                // long catch-up is never mistaken for a slow subscriber. The cursor drops duplicates.
                self.rx = self.rx.resubscribe();
                let batch = match self.bus.ring_after(self.cursor) {
                    Some(batch) => batch,
                    None => self.bus.journal_after(self.cursor).await,
                };
                if !batch.is_empty() {
                    self.backlog.extend(batch);
                    continue;
                }
                // Nothing readable although the bus is ahead (a read failed): wait for live events instead.
                self.live().await
            } else {
                self.live().await
            };
            match incoming {
                Live::Event(e) if e.seq == self.cursor + 1 => {
                    self.cursor = e.seq;
                    return Some(StreamItem::Event(e));
                }
                // Older than the cursor: already delivered.
                Live::Event(e) if e.seq <= self.cursor => continue,
                // Newer with a gap: catch up from the ring or the journal, which hold this one too.
                Live::Event(_) => {
                    self.live = false;
                    continue;
                }
                Live::Resync => {
                    self.done = true;
                    return Some(StreamItem::Resync { last_seq: self.cursor });
                }
                Live::Closed => {
                    self.done = true;
                    return None;
                }
            }
        }
    }

    async fn live(&mut self) -> Live {
        match self.rx.recv().await {
            Ok(e) => Live::Event(e),
            Err(broadcast::error::RecvError::Lagged(_)) => Live::Resync,
            Err(broadcast::error::RecvError::Closed) => Live::Closed,
        }
    }
}

/// One in-memory frame, for example a token delta.
#[derive(Debug, Clone, PartialEq)]
pub struct EphemeralFrame {
    pub stream: String,
    pub payload: serde_json::Value,
}

/// A stream of ephemeral frames. Frames a slow subscriber missed are skipped, never waited for.
pub struct EphemeralStream {
    inner: Pin<Box<dyn Stream<Item = EphemeralFrame> + Send>>,
}

impl EphemeralStream {
    /// The next frame; `None` when the bus is gone.
    pub async fn next(&mut self) -> Option<EphemeralFrame> {
        self.inner.next().await
    }
}

impl Stream for EphemeralStream {
    type Item = EphemeralFrame;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<EphemeralFrame>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Fan-out of ephemeral frames.
#[derive(Clone)]
pub struct EphemeralBus {
    tx: broadcast::Sender<EphemeralFrame>,
}

impl EphemeralBus {
    /// A bus that keeps at most `capacity` frames for a slow subscriber.
    pub fn new(capacity: usize) -> EphemeralBus {
        let (tx, _) = broadcast::channel(capacity.max(1));
        EphemeralBus { tx }
    }

    /// Sends a frame to every subscriber; with none, the frame is dropped.
    pub fn send(&self, frame: EphemeralFrame) {
        let _ = self.tx.send(frame);
    }

    /// Subscribes to frames sent from now on.
    pub fn subscribe(&self) -> EphemeralStream {
        let rx = self.tx.subscribe();
        let inner = futures_util::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(frame) => return Some((frame, rx)),
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::debug!(missed, "an ephemeral subscriber skipped frames");
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        EphemeralStream { inner: Box::pin(inner) }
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
