//! Microsecond timestamps and RFC 3339 text.
//!
//! Storage holds integer unix microseconds; the v2 wire format is RFC 3339 in UTC with exactly six fractional
//! digits and a `Z` (`2026-11-12T08:30:00.000000Z`). Parsing accepts any RFC 3339 offset, with or without a
//! fraction, so v1's `datetime.isoformat()` text (`2026-11-12T08:30:00.123456+00:00`) reads back exactly.

use std::fmt;

/// Unix microseconds, UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TsUs(pub i64);

impl TsUs {
    /// Microseconds per second.
    pub const SECOND: i64 = 1_000_000;

    /// The timestamp `seconds` whole seconds after the epoch.
    pub const fn from_secs(seconds: i64) -> Self {
        TsUs(seconds.saturating_mul(Self::SECOND))
    }

    /// Whole milliseconds since the epoch, rounded towards negative infinity.
    pub const fn as_millis(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// This timestamp moved by a signed number of microseconds, saturating at the ends of the range.
    pub const fn add_us(self, us: i64) -> Self {
        TsUs(self.0.saturating_add(us))
    }

    /// Microseconds from `earlier` to `self` (negative when `earlier` is later).
    pub const fn since(self, earlier: TsUs) -> i64 {
        self.0.saturating_sub(earlier.0)
    }
}

impl fmt::Display for TsUs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&rfc3339(*self))
    }
}

impl serde::Serialize for TsUs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl<'de> serde::Deserialize<'de> for TsUs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        i64::deserialize(deserializer).map(TsUs)
    }
}

/// Formats a timestamp as RFC 3339 in UTC with six fractional digits.
///
/// A timestamp outside the years -9999 to 9999 is clamped to the nearest instant that can be written.
pub fn rfc3339(ts: TsUs) -> String {
    let stamp = jiff::Timestamp::from_microsecond(ts.0).unwrap_or(if ts.0 < 0 {
        jiff::Timestamp::MIN
    } else {
        jiff::Timestamp::MAX
    });
    stamp.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Parses RFC 3339 text; `None` when it is not valid. A UTC offset is required; digits below a microsecond are
/// truncated towards negative infinity.
pub fn parse_rfc3339(s: &str) -> Option<TsUs> {
    let stamp: jiff::Timestamp = s.trim().parse().ok()?;
    let ns = stamp.as_nanosecond();
    i64::try_from(ns.div_euclid(1000)).ok().map(TsUs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_with_six_digits_and_z() {
        assert_eq!(rfc3339(TsUs(0)), "1970-01-01T00:00:00.000000Z");
        assert_eq!(rfc3339(TsUs(1_794_472_200_123_456)), "2026-11-12T08:30:00.123456Z");
        assert_eq!(rfc3339(TsUs(-1)), "1969-12-31T23:59:59.999999Z");
    }

    #[test]
    fn parses_v1_isoformat_and_offsets() {
        let t = TsUs(1_794_472_200_123_456);
        assert_eq!(parse_rfc3339("2026-11-12T08:30:00.123456+00:00"), Some(t));
        assert_eq!(parse_rfc3339("2026-11-12T08:30:00.123456Z"), Some(t));
        assert_eq!(parse_rfc3339("2026-11-12T10:30:00.123456+02:00"), Some(t));
        assert_eq!(
            parse_rfc3339("2026-11-12T08:30:00+00:00"),
            Some(TsUs(1_794_472_200_000_000))
        );
        assert_eq!(parse_rfc3339("2026-11-12T08:30:00.1234569Z"), Some(t));
    }

    #[test]
    fn rejects_text_without_an_offset_or_garbage() {
        assert_eq!(parse_rfc3339("2026-11-12T08:30:00"), None);
        assert_eq!(parse_rfc3339("yesterday"), None);
        assert_eq!(parse_rfc3339(""), None);
    }

    #[test]
    fn round_trips_and_clamps() {
        for us in [0, 1, -1, 1_794_472_200_123_456, 4_102_444_800_000_001] {
            assert_eq!(parse_rfc3339(&rfc3339(TsUs(us))), Some(TsUs(us)));
        }
        assert!(rfc3339(TsUs(i64::MAX)).starts_with("9999-12-"));
        assert!(rfc3339(TsUs(i64::MIN)).starts_with("-9999-01-0"));
    }

    #[test]
    fn helpers() {
        assert_eq!(TsUs::from_secs(2), TsUs(2_000_000));
        assert_eq!(TsUs(-1).as_millis(), -1);
        assert_eq!(TsUs(5).add_us(i64::MAX), TsUs(i64::MAX));
        assert_eq!(TsUs(10).since(TsUs(4)), 6);
        assert_eq!(serde_json::to_string(&TsUs(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<TsUs>("7").unwrap(), TsUs(7));
    }
}
