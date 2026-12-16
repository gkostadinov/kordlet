//! Owner steers taken from heartbeat and transcript replies, and the bounded text helpers their transcript entries use.
//!
//! Ported from v1's `SteerInbox` (`swarmhub/worker.py:251-272`) and the helpers it relies on in
//! `swarmhub/adapters.py` (`normalize_steer`, `steer_entry`, `clip`, `one_line`).

use std::collections::HashSet;
use std::sync::Mutex;

use serde_json::{Map, Value, json};

/// Longest steer text kept (v1 `STEER_TEXT_CHARS`).
pub const STEER_TEXT_CHARS: usize = 8000;
/// Longest text of a transcript entry (v1 `TEXT_CHARS`).
pub const TEXT_CHARS: usize = 16000;
/// Longest output tail of a transcript entry (v1 `OUTPUT_CHARS`).
pub const OUTPUT_CHARS: usize = 8000;
/// Longest title (v1 `TITLE_CHARS`).
pub const TITLE_CHARS: usize = 240;
/// Stages whose agent can take a steer (v1 `STEERABLE_STAGES`).
pub const STEERABLE_STAGES: [&str; 4] = ["implement", "plan", "review", "answer"];

const OFFER_LIMIT: usize = 32;
const QUEUE_LIMIT: usize = 32;
const SEEN_LIMIT: usize = 4096;

/// One accepted steer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steer {
    pub id: String,
    pub text: String,
    /// `queue` or `interrupt`.
    pub mode: String,
    /// The files the owner attached (at most [`MAX_ATTACHMENTS`] references, as the controller sent them); empty for
    /// a steer without files.
    pub attachments: Vec<Value>,
    /// The controller's `attachments` was not a list of at most [`MAX_ATTACHMENTS`] objects: the steer is rejected
    /// with a reason, never delivered without its files.
    pub attachments_malformed: bool,
}

/// Files one steer may carry (`attachment::MAX_PER_STEER`).
pub const MAX_ATTACHMENTS: usize = kordlet_types::api::common::attachment::MAX_PER_STEER;

impl Steer {
    /// Whether the steer names files (or claims to, malformed).
    pub fn has_files(&self) -> bool {
        !self.attachments.is_empty() || self.attachments_malformed
    }
}

/// v1 `_STEER_ID`: `[A-Za-z0-9][A-Za-z0-9_.:-]{0,119}`.
fn steer_id_ok(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 120
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Accepts only a bounded owner steer (v1 `normalize_steer`).
pub fn normalize_steer(raw: &Value) -> Option<Steer> {
    let obj = raw.as_object()?;
    let id = obj.get("id")?.as_str()?;
    // The prefix of Kordlet's own notes (the stall watchdog's "continue") is never an owner's.
    if !steer_id_ok(id) || id.starts_with(kordlet_exec::steer::NOTE_ID_PREFIX) {
        return None;
    }
    let text = obj.get("text")?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let mode = match obj.get("mode").and_then(Value::as_str) {
        Some("interrupt") => "interrupt",
        _ => "queue",
    };
    let (attachments, attachments_malformed) = match obj.get("attachments") {
        None | Some(Value::Null) => (Vec::new(), false),
        Some(Value::Array(list)) if list.len() <= MAX_ATTACHMENTS && list.iter().all(Value::is_object) => {
            (list.clone(), false)
        }
        Some(_) => (Vec::new(), true),
    };
    Some(Steer {
        id: id.to_string(),
        text: text.chars().take(STEER_TEXT_CHARS).collect(),
        mode: mode.to_string(),
        attachments,
        attachments_malformed,
    })
}

/// Steers deduplicated by id; at most 32 waiting and 4,096 ids remembered.
#[derive(Debug, Default)]
pub struct SteerInbox {
    inner: Mutex<Inbox>,
}

#[derive(Debug, Default)]
struct Inbox {
    items: Vec<Steer>,
    seen: HashSet<String>,
}

impl SteerInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Offers the `steer` value of a controller reply; anything but a list is ignored.
    pub fn offer(&self, steers: Option<&Value>) {
        let Some(list) = steers.and_then(Value::as_array) else {
            return;
        };
        let mut inbox = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for raw in list.iter().take(OFFER_LIMIT) {
            if let Some(item) = normalize_steer(raw)
                && !inbox.seen.contains(&item.id)
                && inbox.items.len() < QUEUE_LIMIT
                && inbox.seen.len() < SEEN_LIMIT
            {
                inbox.seen.insert(item.id.clone());
                inbox.items.push(item);
            }
        }
    }

    /// Takes every waiting steer.
    pub fn drain(&self) -> Vec<Steer> {
        let mut inbox = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut inbox.items)
    }
}

/// The acknowledgement (`user`) or rejection (`system`) entry for one steer (v1 `steer_entry`).
pub fn steer_entry(steer: &Steer, turn: i64, ts: f64, secrets: &[&str], reason: Option<&str>) -> Value {
    let mut entry = Map::new();
    entry.insert("id".into(), json!(format!("steer-{}", steer.id)));
    entry.insert("kind".into(), json!(if reason.is_none() { "user" } else { "system" }));
    entry.insert("ts".into(), json!(ts));
    entry.insert("turn".into(), json!(turn));
    entry.insert("steer_id".into(), json!(steer.id));
    match reason {
        None => {
            entry.insert("text".into(), json!(clip(&steer.text, TEXT_CHARS, secrets, false)));
        }
        Some(reason) => {
            entry.insert("status".into(), json!("error"));
            entry.insert("text".into(), json!(format!("Steering unavailable: {reason}")));
        }
    }
    Value::Object(entry)
}

/// Redacts a bounded window first, so truncation never splits a match (v1 `clip`). Counts characters.
pub fn clip(text: &str, limit: usize, secrets: &[&str], tail: bool) -> String {
    let count = text.chars().count();
    let span = limit + 2048;
    let window: String = if tail {
        text.chars().skip(count.saturating_sub(span)).collect()
    } else {
        text.chars().take(span).collect()
    };
    let window = kordlet_secrets::redact::redact_with(&window, secrets).into_owned();
    let len = window.chars().count();
    if len <= limit {
        return window;
    }
    let keep = limit.saturating_sub(1);
    if tail {
        let rest: String = window.chars().skip(len - keep).collect();
        format!("…{rest}")
    } else {
        let head: String = window.chars().take(keep).collect();
        format!("{head}…")
    }
}

/// One line of at most `limit` characters (v1 `one_line`).
pub fn one_line(text: &str, secrets: &[&str], limit: usize) -> String {
    let head: String = text.chars().take(limit * 4).collect();
    let joined = head.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(&joined, limit, secrets, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inbox_deduplicates_and_bounds_steers() {
        let inbox = SteerInbox::new();
        inbox.offer(Some(&json!([
            {"id": "s1", "text": "  go left  "},
            {"id": "s1", "text": "again"},
            {"id": "-bad", "text": "x"},
            {"id": "s2", "text": "   "},
            {"id": "s3", "text": "stop", "mode": "interrupt"},
        ])));
        inbox.offer(Some(&json!({"id": "s4", "text": "not a list"})));
        let items = inbox.drain();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "go left");
        assert_eq!(items[0].mode, "queue");
        assert_eq!(items[1].mode, "interrupt");
        inbox.offer(Some(&json!([{"id": "s1", "text": "seen before"}])));
        assert!(inbox.drain().is_empty());
        let many: Vec<Value> = (0..40).map(|i| json!({"id": format!("m{i}"), "text": "t"})).collect();
        inbox.offer(Some(&Value::Array(many)));
        assert_eq!(inbox.drain().len(), 32);
    }

    // Review of 69f7725: the prefix of Kordlet's own notes is never an owner's steer id.
    #[test]
    fn an_owner_steer_in_the_prefix_of_kordlets_notes_is_dropped() {
        assert!(normalize_steer(&json!({"id": "kordlet-stall-continue-1", "text": "x"})).is_none());
        assert!(normalize_steer(&json!({"id": "kordletish", "text": "x"})).is_some());
    }

    #[test]
    fn clip_keeps_the_head_or_the_tail() {
        assert_eq!(clip("abcdef", 4, &[], false), "abc…");
        assert_eq!(clip("abcdef", 4, &[], true), "…def");
        assert_eq!(clip("abc", 4, &[], false), "abc");
        assert_eq!(one_line("a \n b\t c", &[], 240), "a b c");
    }

    #[test]
    fn a_rejected_steer_names_the_reason() {
        let steer = Steer {
            id: "s1".into(),
            text: "hi".into(),
            mode: "queue".into(),
            attachments: Vec::new(),
            attachments_malformed: false,
        };
        let entry = steer_entry(&steer, 0, 1.5, &[], Some("trusted command stages cannot be steered"));
        assert_eq!(entry["kind"], "system");
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["id"], "steer-s1");
        let ack = steer_entry(&steer, 2, 1.5, &[], None);
        assert_eq!(ack["kind"], "user");
        assert_eq!(ack["text"], "hi");
    }

    #[test]
    fn a_steer_keeps_its_attachments_and_one_without_them_is_as_before() {
        let file = json!({"id": "attachment-0123456789abcdef0123456789abcdef", "name": "a.png", "type": "image/png",
            "kind": "image", "size": 3, "sha256": "0".repeat(64)});
        let with = normalize_steer(&json!({"id": "s1", "text": "look", "attachments": [file]})).unwrap();
        assert_eq!(with.attachments, vec![file.clone()]);
        assert!(!with.attachments_malformed && with.has_files());
        let plain = normalize_steer(&json!({"id": "s2", "text": "look"})).unwrap();
        assert!(plain.attachments.is_empty() && !plain.attachments_malformed && !plain.has_files());
        let empty = normalize_steer(&json!({"id": "s3", "text": "look", "attachments": []})).unwrap();
        assert!(!empty.has_files());
        // A list that is too long, or not a list of objects, is never dropped silently.
        for bad in [
            json!([file, file, file, file, file]),
            json!("x"),
            json!([1]),
            json!({"a": 1}),
        ] {
            let steer = normalize_steer(&json!({"id": "s4", "text": "look", "attachments": bad})).unwrap();
            assert!(steer.attachments_malformed && steer.has_files(), "{bad}");
        }
    }
}
