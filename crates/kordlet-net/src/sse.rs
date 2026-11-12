//! A server-sent events reader: an incremental parser with bounded lines and `Last-Event-ID` resume.
//!
//! The parser follows the WHATWG event-stream rules: lines end in CR, LF or CRLF (also when the pair is split across
//! chunks), a leading byte-order mark is dropped, `:` starts a comment, a blank line dispatches the event, `id`
//! values containing NUL are ignored, `retry` takes only ASCII digits, and an event without data is not dispatched.
//! An `id` takes effect when its block ends (the specification's last-event-ID buffer), so a block cut off by a
//! dropped connection never moves the resume point past an event that was not delivered. A `retry` takes effect as
//! soon as it is read, whether or not its block carries data.
//! A line longer than its bound, or an event larger than its bound, is an error rather than an allocation.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

use crate::client::{NetError, Request};

/// The default bound of one line: 64 KiB.
pub const DEFAULT_MAX_LINE: usize = 64 * 1024;
/// The default bound of one event's data: 1 MiB.
pub const DEFAULT_MAX_EVENT: usize = 1024 * 1024;

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The event type; `message` when the stream named none.
    pub event: String,
    /// The data lines joined with `\n`.
    pub data: String,
    /// The last event id at dispatch time; empty when none was ever set.
    pub id: String,
    /// The reconnection time the server asked for with this event, in milliseconds.
    pub retry: Option<u64>,
}

/// Why a stream could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SseError {
    #[error("an event-stream line exceeds {limit} bytes")]
    LineTooLong { limit: usize },
    #[error("an event exceeds {limit} bytes")]
    EventTooLarge { limit: usize },
}

/// The incremental parser. Feed it chunks as they arrive; it returns the events that completed.
#[derive(Debug, Clone)]
pub struct SseParser {
    max_line: usize,
    max_event: usize,
    line: Vec<u8>,
    after_cr: bool,
    started: bool,
    event: String,
    data: String,
    has_data: bool,
    /// The id read in the current block, applied at its end.
    id_buffer: String,
    /// The id applied by the last completed block.
    last_id: String,
    /// The `retry` read in the current block, attached to its event.
    retry: Option<u64>,
    /// The last reconnection time the server asked for, kept across blocks.
    reconnection_ms: Option<u64>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_LINE, DEFAULT_MAX_EVENT)
    }
}

impl SseParser {
    /// A parser with the given bounds on one line and on one event's data.
    pub fn new(max_line: usize, max_event: usize) -> Self {
        SseParser {
            max_line,
            max_event,
            line: Vec::new(),
            after_cr: false,
            started: false,
            event: String::new(),
            data: String::new(),
            has_data: false,
            id_buffer: String::new(),
            last_id: String::new(),
            retry: None,
            reconnection_ms: None,
        }
    }

    /// A parser that resumes after `last_event_id`, so events without an `id` field carry it on.
    pub fn resuming(last_event_id: &str) -> Self {
        SseParser {
            id_buffer: last_event_id.to_string(),
            last_id: last_event_id.to_string(),
            ..Self::default()
        }
    }

    /// The id to send as `Last-Event-ID` when reconnecting: the id of the last completed block, never of a block
    /// still being read.
    pub fn last_event_id(&self) -> &str {
        &self.last_id
    }

    /// The last reconnection time the server asked for with `retry`, in milliseconds, whether or not an event was
    /// dispatched with it.
    pub fn reconnection_ms(&self) -> Option<u64> {
        self.reconnection_ms
    }

    /// Parses a chunk and returns the events it completed. After an error the parser must not be used again.
    ///
    /// On an error the events the chunk completed before it are dropped, and the resume point is put back where it
    /// was before the chunk, so it never moves past an event that was not returned. A reader that wants those events
    /// uses [`SseParser::feed_partial`].
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let before = self.last_id.clone();
        match self.feed_partial(chunk) {
            (events, None) => Ok(events),
            (_, Some(error)) => {
                self.last_id = before;
                Err(error)
            }
        }
    }

    /// Parses a chunk and returns every event it completed, also when a later line of the same chunk is an error,
    /// together with that error. The resume point covers exactly the returned events. After an error the parser
    /// must not be used again.
    pub fn feed_partial(&mut self, chunk: &[u8]) -> (Vec<SseEvent>, Option<SseError>) {
        let mut out = Vec::new();
        if !self.started {
            // The byte-order mark may arrive split, so hold back until three bytes or a line end are known.
            let mut probe = std::mem::take(&mut self.line);
            probe.extend_from_slice(chunk);
            if probe.len() < 3 && b"\xEF\xBB\xBF".starts_with(&probe) {
                self.line = probe;
                return (out, None);
            }
            self.started = true;
            let skip = if probe.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
            let rest = probe[skip..].to_vec();
            let error = self.feed_started(&rest, &mut out).err();
            return (out, error);
        }
        let error = self.feed_started(chunk, &mut out).err();
        (out, error)
    }

    fn feed_started(&mut self, bytes: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        for &b in bytes {
            match b {
                b'\n' if self.after_cr => self.after_cr = false,
                b'\n' | b'\r' => {
                    self.after_cr = b == b'\r';
                    let line = std::mem::take(&mut self.line);
                    if let Some(event) = self.line_done(&line)? {
                        out.push(event);
                    }
                }
                _ => {
                    self.after_cr = false;
                    if self.line.len() >= self.max_line {
                        return Err(SseError::LineTooLong { limit: self.max_line });
                    }
                    self.line.push(b);
                }
            }
        }
        Ok(())
    }

    fn line_done(&mut self, line: &[u8]) -> Result<Option<SseEvent>, SseError> {
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line[0] == b':' {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(line);
        let (field, value) = match text.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (text.as_ref(), ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                if self.data.len() + value.len() + 1 > self.max_event {
                    return Err(SseError::EventTooLarge { limit: self.max_event });
                }
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            "id" if !value.contains('\0') => self.id_buffer = value.to_string(),
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                if let Ok(ms) = value.parse() {
                    self.retry = Some(ms);
                    self.reconnection_ms = Some(ms);
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        self.last_id.clone_from(&self.id_buffer);
        let event = std::mem::take(&mut self.event);
        let retry = self.retry.take();
        if !self.has_data {
            self.data.clear();
            return None;
        }
        self.has_data = false;
        Some(SseEvent {
            event: if event.is_empty() { "message".to_string() } else { event },
            data: std::mem::take(&mut self.data),
            id: self.last_id.clone(),
            retry,
        })
    }
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, NetError>> + Send>>;

/// A stream of server-sent events.
pub struct SseStream {
    body: ByteStream,
    parser: SseParser,
    ready: VecDeque<SseEvent>,
    done: bool,
    /// A parse error to report once the events completed before it are delivered.
    failed: Option<SseError>,
    /// The id of the last event handed out (or the id resumed from), used while parsed events wait in `ready`.
    delivered: String,
    idle: Option<Duration>,
}

impl SseStream {
    /// Reads events from a stream of byte chunks.
    pub fn from_bytes(body: impl Stream<Item = Result<Bytes, NetError>> + Send + 'static, parser: SseParser) -> Self {
        let delivered = parser.last_event_id().to_string();
        SseStream {
            body: Box::pin(body),
            delivered,
            parser,
            ready: VecDeque::new(),
            done: false,
            failed: None,
            idle: None,
        }
    }

    /// Ends the stream with [`NetError::Timeout`] when no chunk arrives for `idle` (a keep-alive comment counts as a
    /// chunk). Needs a tokio runtime with its timer enabled.
    pub fn with_idle_timeout(mut self, idle: Duration) -> Self {
        self.idle = Some(idle);
        self
    }

    /// The next event; `None` when the server closed the stream. A parse error ends the stream.
    pub async fn next(&mut self) -> Option<Result<SseEvent, NetError>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                self.delivered.clone_from(&event.id);
                return Some(Ok(event));
            }
            if let Some(error) = self.failed.take() {
                return Some(Err(NetError::Sse(error)));
            }
            if self.done {
                return None;
            }
            let chunk = match self.idle {
                None => self.body.next().await,
                Some(idle) => match tokio::time::timeout(idle, self.body.next()).await {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        self.done = true;
                        return Some(Err(NetError::Timeout));
                    }
                },
            };
            match chunk {
                None => {
                    // An unterminated last event is discarded, as the specification says.
                    self.done = true;
                }
                Some(Err(error)) => {
                    self.done = true;
                    return Some(Err(error));
                }
                Some(Ok(chunk)) => {
                    let (events, error) = self.parser.feed_partial(&chunk);
                    self.ready.extend(events);
                    if let Some(error) = error {
                        // The events completed before the error are delivered first; the error ends the stream.
                        self.done = true;
                        self.failed = Some(error);
                    }
                }
            }
        }
    }

    /// The id to resume from. While parsed events still wait to be handed out it is the id of the last event handed
    /// out, so a reconnect may repeat an event but never skips one.
    pub fn last_event_id(&self) -> &str {
        if self.ready.is_empty() {
            self.parser.last_event_id()
        } else {
            &self.delivered
        }
    }

    /// The last reconnection time the server asked for, in milliseconds.
    pub fn reconnection_ms(&self) -> Option<u64> {
        self.parser.reconnection_ms()
    }

    /// The request to reconnect with: `req` with `Last-Event-ID` set to the last id seen, if any.
    pub fn resume(&self, req: Request) -> Request {
        match self.last_event_id() {
            "" => req,
            id => req.last_event_id(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn parse_all(input: &[u8]) -> Vec<SseEvent> {
        SseParser::default().feed(input).expect("parse")
    }

    #[test]
    fn events_follow_the_specification() {
        let events =
            parse_all(b"\xEF\xBB\xBF: comment\nevent: job\ndata: one\ndata:two\nid: 7\nretry: 1500\n\ndata\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "job");
        assert_eq!(events[0].data, "one\ntwo");
        assert_eq!(events[0].id, "7");
        assert_eq!(events[0].retry, Some(1500));
        assert_eq!(events[1].event, "message");
        assert_eq!(events[1].data, "");
        assert_eq!(events[1].id, "7");
    }

    #[test]
    fn crlf_split_across_chunks_is_one_line_end() {
        let mut p = SseParser::default();
        assert!(p.feed(b"data: a\r").expect("feed").is_empty());
        assert!(p.feed(b"\n\r").expect("feed").len() == 1);
        assert!(p.feed(b"\ndata: b\r\r").expect("feed").len() == 1);
    }

    #[test]
    fn an_event_without_data_is_not_dispatched_and_ids_with_nul_are_ignored() {
        let events = parse_all(b"event: x\nid: 1\n\nid: 2\0\ndata: y\n\nretry: soon\ndata: z\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].id, "1");
        assert_eq!(events[1].retry, None);
    }

    #[test]
    fn an_id_takes_effect_only_when_its_block_ends() {
        let mut p = SseParser::default();
        let events = p.feed(b"id: 1\ndata: a\n\nid: 2\ndata: b\n").expect("feed");
        assert_eq!(events.len(), 1);
        assert_eq!(p.last_event_id(), "1", "the cut block's id is not the resume point");
        let mut p = SseParser::default();
        assert!(p.feed(b"id: 5\n\n").expect("feed").is_empty());
        assert_eq!(p.last_event_id(), "5", "a block without data still sets the id");
    }

    #[test]
    fn a_stream_cut_mid_event_resumes_from_the_last_delivered_event() {
        let chunks = vec![
            Ok(Bytes::from_static(b"id: 1\ndata: a\n\nid: 2\nda")),
            Err(NetError::Transport),
        ];
        let mut s = SseStream::from_bytes(futures_util::stream::iter(chunks), SseParser::default());
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        rt.block_on(async {
            assert_eq!(s.next().await.expect("event").expect("ok").data, "a");
            assert!(matches!(s.next().await, Some(Err(NetError::Transport))));
        });
        let req = s.resume(Request::get("https://events.example.com/feed").expect("url"));
        assert_eq!(req.headers["last-event-id"], "1");
    }

    #[test]
    fn a_retry_without_data_is_kept() {
        let mut p = SseParser::default();
        assert!(p.feed(b"retry: 3000\n\n").expect("feed").is_empty());
        assert_eq!(p.reconnection_ms(), Some(3000));
        let events = p.feed(b"data: x\n\n").expect("feed");
        assert_eq!(events[0].retry, None, "the event did not carry a retry of its own");
        assert_eq!(p.reconnection_ms(), Some(3000));
    }

    #[test]
    fn an_idle_stream_times_out() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let body = futures_util::stream::iter(vec![Ok(Bytes::from_static(b"data: a\n\n"))])
                .chain(futures_util::stream::pending());
            let mut s = SseStream::from_bytes(body, SseParser::default()).with_idle_timeout(Duration::from_millis(50));
            assert_eq!(s.next().await.expect("event").expect("ok").data, "a");
            assert!(matches!(s.next().await, Some(Err(NetError::Timeout))));
            assert!(s.next().await.is_none());
        });
    }

    #[test]
    fn a_resumed_parser_carries_the_last_id() {
        let mut p = SseParser::resuming("41");
        let events = p.feed(b"data: x\n\n").expect("feed");
        assert_eq!(events[0].id, "41");
    }

    #[test]
    fn long_lines_and_large_events_are_errors() {
        let mut p = SseParser::new(8, 1024);
        assert_eq!(p.feed(b"data: 123456789"), Err(SseError::LineTooLong { limit: 8 }));
        let mut p = SseParser::new(64, 6);
        assert_eq!(
            p.feed(b"data: abc\ndata: def\n"),
            Err(SseError::EventTooLarge { limit: 6 })
        );
    }

    #[test]
    fn events_before_an_error_in_the_same_chunk_are_delivered_first() {
        let mut chunk = b"id: 1\ndata: a\n\nid: 2\ndata: b\n\n".to_vec();
        chunk.extend(std::iter::repeat_n(b'x', 64));
        let mut p = SseParser::new(32, 1024);
        let (events, error) = p.feed_partial(&chunk);
        assert_eq!(events.len(), 2);
        assert_eq!(error, Some(SseError::LineTooLong { limit: 32 }));
        assert_eq!(p.last_event_id(), "2");
        let mut p = SseParser::new(32, 1024);
        assert_eq!(p.feed(&chunk), Err(SseError::LineTooLong { limit: 32 }));
        assert_eq!(
            p.last_event_id(),
            "",
            "feed drops the events, so the resume point stays before them"
        );

        let mut s = SseStream::from_bytes(
            futures_util::stream::iter(vec![Ok(Bytes::from(chunk))]),
            SseParser::new(32, 1024),
        );
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        rt.block_on(async {
            assert_eq!(s.next().await.expect("event").expect("ok").data, "a");
            assert_eq!(s.last_event_id(), "1", "event 2 is parsed but not handed out yet");
            assert_eq!(s.next().await.expect("event").expect("ok").data, "b");
            assert!(matches!(
                s.next().await,
                Some(Err(NetError::Sse(SseError::LineTooLong { limit: 32 })))
            ));
            assert!(s.next().await.is_none());
        });
        assert_eq!(
            s.last_event_id(),
            "2",
            "both delivered events are behind the resume point"
        );
    }

    #[test]
    fn a_stream_yields_events_then_ends() {
        let chunks = vec![
            Ok(Bytes::from_static(b"data: a\n")),
            Ok(Bytes::from_static(b"id: 3\n\ndata: unterminated")),
        ];
        let mut s = SseStream::from_bytes(futures_util::stream::iter(chunks), SseParser::default());
        let rt = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        rt.block_on(async {
            let first = s.next().await.expect("event").expect("ok");
            assert_eq!((first.data.as_str(), first.id.as_str()), ("a", "3"));
            assert!(s.next().await.is_none());
            assert_eq!(s.last_event_id(), "3");
        });
    }

    fn arb_event() -> impl Strategy<Value = (String, Vec<String>, Option<String>)> {
        let text = "[a-zA-Z0-9 :{}\"]{0,12}";
        (
            "[a-z]{0,6}",
            proptest::collection::vec(text, 1..4),
            proptest::option::of("[a-z0-9]{1,5}"),
        )
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512),
                                       cuts in proptest::collection::vec(0usize..512, 0..8)) {
            let mut p = SseParser::new(64, 256);
            let mut cuts = cuts;
            cuts.push(bytes.len());
            cuts.sort_unstable();
            let mut start = 0;
            for cut in cuts {
                let cut = cut.min(bytes.len());
                if cut < start { continue; }
                if p.feed(&bytes[start..cut]).is_err() { break; }
                start = cut;
            }
        }

        #[test]
        fn split_frames_reassemble(events in proptest::collection::vec(arb_event(), 1..6),
                                   endings in proptest::collection::vec(prop_oneof![Just("\n"), Just("\r"), Just("\r\n")], 1..4),
                                   cuts in proptest::collection::vec(0usize..400, 0..10)) {
            let mut wire = String::new();
            for (i, (kind, lines, id)) in events.iter().enumerate() {
                let eol = endings[i % endings.len()];
                if !kind.is_empty() { wire.push_str(&format!("event: {kind}{eol}")); }
                for line in lines { wire.push_str(&format!("data: {line}{eol}")); }
                if let Some(id) = id { wire.push_str(&format!("id: {id}{eol}")); }
                wire.push_str(eol);
            }
            let whole = SseParser::default().feed(wire.as_bytes()).expect("whole");
            prop_assert_eq!(whole.len(), events.len());
            let bytes = wire.as_bytes();
            let mut cuts: Vec<usize> = cuts.into_iter().map(|c| c.min(bytes.len())).collect();
            cuts.push(bytes.len());
            cuts.sort_unstable();
            let mut p = SseParser::default();
            let mut pieces = Vec::new();
            let mut start = 0;
            for cut in cuts {
                pieces.extend(p.feed(&bytes[start..cut]).expect("piece"));
                start = cut;
            }
            prop_assert_eq!(pieces, whole);
        }
    }
}
