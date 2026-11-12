//! Bounded bodies and exact content-type checks.
//!
//! v1 reads at most one byte past its limit and refuses the response when that byte arrives
//! (`swarmhub/github_api.py:53-70`, `swarmhub/private_history.py:166-176`), and it refuses a declared
//! `Content-Length` above the limit before reading. [`read_bounded`] does the same and also reports how much it kept,
//! so a caller that wants a cut body (a log tail) can have one. Content types are compared exactly on the media type:
//! v1's `startswith("application/json")` would also accept `application/jsonp`.

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use http::HeaderMap;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE};

/// The default response limit: 1 MiB, v1's GitHub limit.
pub const DEFAULT_MAX_BODY: usize = 1024 * 1024;

/// A body read up to a limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounded {
    /// At most `limit` bytes.
    pub bytes: Bytes,
    /// More bytes followed and were not read.
    pub truncated: bool,
}

/// Reads a stream of chunks until it ends or passes `limit` bytes. When it passes, the bytes are cut at `limit`,
/// `truncated` is set and the rest of the stream is never read (dropping it closes the connection).
pub async fn read_bounded<S, E>(stream: S, limit: usize) -> Result<Bounded, E>
where
    S: Stream<Item = Result<Bytes, E>>,
{
    let mut stream = std::pin::pin!(stream);
    let mut buf = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let room = limit - buf.len();
        if chunk.len() > room {
            buf.extend_from_slice(&chunk[..room]);
            return Ok(Bounded {
                bytes: buf.freeze(),
                truncated: true,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bounded {
        bytes: buf.freeze(),
        truncated: false,
    })
}

/// The declared `Content-Length`: `None` when absent, `Some(None)` when present but not a plain decimal number.
pub fn declared_length(headers: &HeaderMap) -> Option<Option<u64>> {
    let value = headers.get(CONTENT_LENGTH)?;
    let text = value.to_str().ok().map(str::trim);
    Some(
        text.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|t| t.parse().ok()),
    )
}

/// The media type of a `Content-Type` value: lower case, parameters and whitespace removed.
pub fn media_type(value: &str) -> Option<String> {
    let essence = value.split(';').next()?.trim();
    let (kind, sub) = essence.split_once('/')?;
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    if !token(kind) || !token(sub) {
        return None;
    }
    Some(essence.to_ascii_lowercase())
}

/// Whether the response's `Content-Type` has exactly this media type (parameters such as `charset` are ignored).
/// A missing, repeated or malformed header does not match.
pub fn content_type_is(headers: &HeaderMap, expected: &str) -> bool {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    value
        .to_str()
        .ok()
        .and_then(media_type)
        .is_some_and(|m| m.eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn chunks(parts: &[&[u8]]) -> impl Stream<Item = Result<Bytes, std::convert::Infallible>> {
        futures_util::stream::iter(parts.iter().map(|p| Ok(Bytes::copy_from_slice(p))).collect::<Vec<_>>())
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(f)
    }

    #[test]
    fn a_body_within_the_limit_is_read_whole() {
        let b = block_on(read_bounded(chunks(&[b"ab", b"cd"]), 4)).expect("read");
        assert_eq!(&b.bytes[..], b"abcd");
        assert!(!b.truncated);
    }

    #[test]
    fn an_oversize_body_is_cut_and_reported() {
        let b = block_on(read_bounded(chunks(&[b"ab", b"cdef", b"gh"]), 5)).expect("read");
        assert_eq!(&b.bytes[..], b"abcde");
        assert!(b.truncated);
        let empty = block_on(read_bounded(chunks(&[b"x"]), 0)).expect("read");
        assert!(empty.truncated && empty.bytes.is_empty());
    }

    #[test]
    fn errors_of_the_stream_pass_through() {
        let s = futures_util::stream::iter(vec![Ok(Bytes::from_static(b"a")), Err("boom")]);
        assert_eq!(block_on(read_bounded(s, 10)), Err("boom"));
    }

    #[test]
    fn content_types_are_compared_exactly() {
        let mut h = HeaderMap::new();
        assert!(!content_type_is(&h, "application/json"));
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("Application/JSON; charset=utf-8"),
        );
        assert!(content_type_is(&h, "application/json"));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/jsonp"));
        assert!(!content_type_is(&h, "application/json"));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json-seq"));
        assert!(!content_type_is(&h, "application/json"));
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.append(CONTENT_TYPE, HeaderValue::from_static("text/html"));
        assert!(!content_type_is(&h, "application/json"));
        assert_eq!(media_type("text/event-stream"), Some("text/event-stream".into()));
        assert_eq!(media_type("garbage"), None);
        assert_eq!(media_type("a b/c"), None);
    }

    #[test]
    fn declared_lengths_are_plain_decimals() {
        let mut h = HeaderMap::new();
        assert_eq!(declared_length(&h), None);
        h.insert(CONTENT_LENGTH, HeaderValue::from_static("42"));
        assert_eq!(declared_length(&h), Some(Some(42)));
        h.insert(CONTENT_LENGTH, HeaderValue::from_static("+42"));
        assert_eq!(declared_length(&h), Some(None));
        h.insert(CONTENT_LENGTH, HeaderValue::from_static("99999999999999999999999"));
        assert_eq!(declared_length(&h), Some(None));
    }
}
