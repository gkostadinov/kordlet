//! Retention policy types (`ARCHITECTURE.md` 3.6). Nothing here prunes: the services that prune ask
//! [`may_prune`] first, and nothing is pruned while the `compat_window_open` setting is true.

use rusqlite::Connection;

use crate::settings::COMPAT_WINDOW_OPEN;
use crate::tx::TxError;

/// What happens to transcript entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptRetention {
    /// Kept in full (the default).
    #[default]
    Keep,
    /// Compacted to gzip JSONL blobs in the CAS after this many days.
    CompactAfterDays(u32),
}

impl TranscriptRetention {
    /// Parses `keep` or `compact_after_days:<n>` (n at least 1).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "keep" => Some(TranscriptRetention::Keep),
            other => {
                let n: u32 = other.strip_prefix("compact_after_days:")?.parse().ok()?;
                (n >= 1).then_some(TranscriptRetention::CompactAfterDays(n))
            }
        }
    }

    /// The text form.
    pub fn as_text(&self) -> String {
        match self {
            TranscriptRetention::Keep => "keep".into(),
            TranscriptRetention::CompactAfterDays(n) => format!("compact_after_days:{n}"),
        }
    }
}

/// The retention defaults. Journal events are kept forever and are not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub transcripts: TranscriptRetention,
    /// Days ingress idempotency receipts are kept; publication and effect receipts are kept forever.
    pub ingress_idempotency_days: u32,
    /// Days bundles are kept after their card landed or was cancelled.
    pub bundle_days: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        RetentionPolicy {
            transcripts: TranscriptRetention::Keep,
            ingress_idempotency_days: 30,
            bundle_days: 30,
        }
    }
}

/// Whether anything may be pruned now: false while the `compat_window_open` setting is true.
pub fn may_prune(conn: &Connection) -> Result<bool, TxError> {
    Ok(crate::settings::get(conn, COMPAT_WINDOW_OPEN)? != Some(serde_json::Value::Bool(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_transcript_retention() {
        assert_eq!(TranscriptRetention::parse("keep"), Some(TranscriptRetention::Keep));
        assert_eq!(
            TranscriptRetention::parse("compact_after_days:14"),
            Some(TranscriptRetention::CompactAfterDays(14))
        );
        assert_eq!(TranscriptRetention::parse("compact_after_days:0"), None);
        assert_eq!(TranscriptRetention::parse("forever"), None);
        assert_eq!(
            TranscriptRetention::CompactAfterDays(3).as_text(),
            "compact_after_days:3"
        );
        assert_eq!(RetentionPolicy::default().ingress_idempotency_days, 30);
    }
}
