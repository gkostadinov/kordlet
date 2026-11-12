//! Ids shaped `<prefix>-<32 lower hex>` that sort by creation time.
//!
//! The 16 bytes are a ULID: 48 bits of unix milliseconds, big-endian, then 80 random bits. That is the shape of
//! v1's `uid()` (`<prefix>-<uuid4 hex>`), so v1 workers and branch names accept the new ids; imported ids are kept
//! verbatim. Two ids made in different milliseconds sort by creation time; within one millisecond the order is
//! random.

use crate::clock::Entropy;
use crate::time::TsUs;

/// The largest millisecond value a ULID can hold (48 bits).
const MAX_MS: i64 = (1 << 48) - 1;

/// Makes an id whose leading bytes are the creation time, so ids sort by creation.
///
/// `prefix` should match `[a-z]+` (for example `run`, `job`, `card`); a timestamp before the epoch is written as 0.
pub fn new_id(prefix: &str, now: TsUs, entropy: &mut dyn Entropy) -> String {
    let ms = now.as_millis().clamp(0, MAX_MS) as u64;
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    entropy.fill(&mut bytes[6..]);
    let mut out = String::with_capacity(prefix.len() + 33);
    out.push_str(prefix);
    out.push('-');
    out.push_str(&hex::encode(bytes));
    out
}

/// Whether `id` has the shape `^[a-z]+-[0-9a-f]{32}$` that new ids have.
pub fn is_new_id(id: &str) -> bool {
    let Some((prefix, hex)) = id.rsplit_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_lowercase())
        && hex.len() == 32
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The creation millisecond written into an id made by [`new_id`], as a timestamp; `None` for other shapes.
///
/// Imported v1 ids are random (uuid4), so the value read from one of them means nothing.
pub fn id_time(id: &str) -> Option<TsUs> {
    if !is_new_id(id) {
        return None;
    }
    let hex = &id[id.len() - 32..];
    let ms = u64::from_str_radix(&hex[..12], 16).ok()?;
    Some(TsUs(i64::try_from(ms).ok()?.saturating_mul(1000)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter(u8);
    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(37);
                *b = self.0;
            }
        }
    }

    #[test]
    fn shape_and_time_prefix() {
        let id = new_id("run", TsUs(1_794_472_200_123_456), &mut Counter(0));
        assert!(is_new_id(&id), "{id}");
        assert_eq!(id.len(), 36);
        assert_eq!(&id[4..16], "01a1cee0c7bb");
        assert_eq!(id_time(&id), Some(TsUs(1_794_472_200_123_000)));
    }

    #[test]
    fn clamps_negative_time() {
        let id = new_id("job", TsUs(-5), &mut Counter(1));
        assert!(id.starts_with("job-000000000000"));
    }

    #[test]
    fn recognises_shapes() {
        assert!(is_new_id("msg-0123456789abcdef0123456789abcdef"));
        assert!(!is_new_id("msg-0123456789ABCDEF0123456789abcdef"));
        assert!(!is_new_id("Msg-0123456789abcdef0123456789abcdef"));
        assert!(!is_new_id("-0123456789abcdef0123456789abcdef"));
        assert!(!is_new_id("msg-0123"));
        assert!(!is_new_id("msg0123456789abcdef0123456789abcdef0"));
        assert_eq!(id_time("node_x-1"), None);
    }
}
