//! Microsecond timestamps and RFC 3339 text.

/// Unix microseconds, UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TsUs(pub i64);

/// Formats a timestamp as RFC 3339 in UTC.
#[allow(unused)]
pub fn rfc3339(ts: TsUs) -> String {
    todo!()
}

/// Parses RFC 3339 text; `None` when it is not valid.
#[allow(unused)]
pub fn parse_rfc3339(s: &str) -> Option<TsUs> {
    todo!()
}
