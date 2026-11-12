//! The transcript buffer: entries coalesced by id (latest wins), bounded while the controller is unreachable, and
//! split into request bodies the controller accepts. Also the live `command` entry of one trusted command.
//!
//! Ported from v1 `swarmhub/worker.py:133-248` (`_encoded_size`, `_fit_entry`, `transcript_batches`,
//! `TranscriptBuffer`) and `swarmhub/worker.py:274-318` (`CommandFeed`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use kordlet_types::{Clock, TsUs};
use serde_json::{Map, Value, json};

use crate::steer_inbox::{OUTPUT_CHARS, clip, one_line};

/// Most entries in one transcript request (v1 `TRANSCRIPT_BATCH_ENTRIES`).
pub const BATCH_ENTRIES: usize = 200;
/// Most bytes in one transcript request; the controller accepts bodies under 256 KB (v1 `TRANSCRIPT_BATCH_BYTES`).
pub const BATCH_BYTES: usize = 192 * 1024;
/// Most entries held while the controller is unreachable (v1 `TRANSCRIPT_BUFFER_ENTRIES`).
pub const BUFFER_ENTRIES: usize = 1000;
/// Most bytes held while the controller is unreachable (v1 `TRANSCRIPT_BUFFER_BYTES`).
pub const BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Seconds since the epoch rounded to milliseconds, as v1's `round(time.time(), 3)`.
pub fn ts_secs(now: TsUs) -> f64 {
    (now.0 as f64 / 1000.0).round() / 1000.0
}

/// The length of `json.dumps(value)` in Python: ASCII escapes and `", "` / `": "` separators, which is what reaches
/// the controller.
pub fn encoded_size(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => string_size(s),
        Value::Array(items) => 2 + items.iter().map(encoded_size).sum::<usize>() + 2 * items.len().saturating_sub(1),
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| string_size(k) + 2 + encoded_size(v))
                .sum::<usize>()
                + 2 * map.len().saturating_sub(1)
        }
    }
}

fn string_size(s: &str) -> usize {
    2 + s
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            c if (c as u32) < 0x80 => 1,
            c if (c as u32) < 0x10000 => 6,
            _ => 12,
        })
        .sum::<usize>()
}

fn halve_text(value: &mut Value) {
    if let Some(s) = value.as_str() {
        let n = s.chars().count();
        if n > 256 {
            let head: String = s.chars().take(n / 2).collect();
            *value = Value::String(format!("{head}…"));
        }
    }
}

/// Shrinks one oversized entry's bulky fields until it fits a request (v1 `_fit_entry`).
pub fn fit_entry(entry: &Value, limit: usize) -> Value {
    let mut entry = entry.clone();
    for _ in 0..12 {
        if encoded_size(&entry) <= limit {
            break;
        }
        let Some(obj) = entry.as_object_mut() else { break };
        for key in ["text", "output"] {
            if let Some(v) = obj.get_mut(key) {
                halve_text(v);
            }
        }
        if let Some(input) = obj
            .get_mut("tool")
            .and_then(Value::as_object_mut)
            .and_then(|t| t.get_mut("input"))
        {
            halve_text(input);
        }
        for key in ["files", "items"] {
            if let Some(list) = obj.get_mut(key).and_then(Value::as_array_mut)
                && list.len() > 8
            {
                let half = list.len() / 2;
                list.truncate(half);
            }
        }
    }
    entry
}

/// Splits entries into request bodies of at most `max_entries` and about `max_bytes` (v1 `transcript_batches`).
pub fn transcript_batches(entries: Vec<Value>, max_entries: usize, max_bytes: usize) -> Vec<Vec<Value>> {
    let mut out = Vec::new();
    let mut batch: Vec<Value> = Vec::new();
    let mut size = 0usize;
    for entry in entries {
        let mut entry = entry;
        let mut encoded = encoded_size(&entry);
        if encoded > max_bytes.saturating_sub(2048) {
            entry = fit_entry(&entry, max_bytes.saturating_sub(2048));
            encoded = encoded_size(&entry);
        }
        if !batch.is_empty() && (batch.len() >= max_entries || size + encoded + 2 > max_bytes) {
            out.push(std::mem::take(&mut batch));
            size = 0;
        }
        batch.push(entry);
        size += encoded + 2;
    }
    if !batch.is_empty() {
        out.push(batch);
    }
    out
}

#[derive(Debug, Default)]
struct Inner {
    order: BTreeMap<i64, String>,
    items: HashMap<String, (i64, Value, usize)>,
    bytes: usize,
    dropped: usize,
    back: i64,
    front: i64,
}

impl Inner {
    fn put(&mut self, key: String, entry: Value, size: usize, front: bool) {
        if let Some((seq, _, old)) = self.items.remove(&key) {
            self.order.remove(&seq);
            self.bytes -= old;
        }
        let seq = if front {
            self.front -= 1;
            self.front
        } else {
            self.back += 1;
            self.back
        };
        self.order.insert(seq, key.clone());
        self.items.insert(key, (seq, entry, size));
        self.bytes += size;
    }

    fn trim(&mut self, max_entries: usize, max_bytes: usize) {
        while !self.items.is_empty() && (self.items.len() > max_entries || self.bytes > max_bytes) {
            let pick = |pred: &dyn Fn(&Value) -> bool| {
                self.order
                    .iter()
                    .find(|(_, k)| self.items.get(*k).is_some_and(|(_, v, _)| pred(v)))
                    .map(|(s, _)| *s)
            };
            let victim = pick(&|v| v.get("kind").and_then(Value::as_str) == Some("reasoning"))
                .or_else(|| pick(&|v| v.get("status").and_then(Value::as_str) == Some("running")))
                .or_else(|| self.order.keys().next().copied());
            let Some(seq) = victim else { break };
            if let Some(key) = self.order.remove(&seq)
                && let Some((_, _, size)) = self.items.remove(&key)
            {
                self.bytes -= size;
            }
            self.dropped += 1;
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.items.clear();
        self.bytes = 0;
    }
}

/// Coalesces entries by id without blocking the harness. Memory stays bounded while the controller is unreachable:
/// the oldest reasoning goes first, then the oldest still-running snapshots, then the oldest entries.
#[derive(Debug)]
pub struct TranscriptBuffer {
    inner: Mutex<Inner>,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for TranscriptBuffer {
    fn default() -> Self {
        Self::new(BUFFER_ENTRIES, BUFFER_BYTES)
    }
}

impl TranscriptBuffer {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        TranscriptBuffer {
            inner: Mutex::new(Inner::default()),
            max_entries,
            max_bytes,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds an entry; one without a string `id` and `kind` is ignored.
    pub fn add(&self, entry: Value) {
        let Some(key) = entry.get("id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        if !entry.get("kind").is_some_and(Value::is_string) {
            return;
        }
        let size = encoded_size(&entry);
        let mut inner = self.lock();
        inner.put(key, entry, size, false);
        inner.trim(self.max_entries, self.max_bytes);
    }

    /// Takes every entry in order, followed by a gap notice when some were dropped.
    pub fn take(&self, now: TsUs) -> Vec<Value> {
        let mut inner = self.lock();
        let mut out: Vec<Value> = Vec::with_capacity(inner.items.len() + 1);
        for key in inner.order.values() {
            if let Some((_, v, _)) = inner.items.get(key) {
                out.push(v.clone());
            }
        }
        if inner.dropped > 0 {
            out.push(json!({
                "id": "transcript-gap", "kind": "system", "ts": ts_secs(now), "status": "error",
                "text": format!("{} transcript updates were dropped while the controller was unreachable", inner.dropped),
            }));
            inner.dropped = 0;
        }
        inner.clear();
        out
    }

    /// Requeues unsent entries in front; a fresher update of the same id wins.
    pub fn restore(&self, items: Vec<Value>) {
        let mut inner = self.lock();
        for entry in items.into_iter().rev() {
            let Some(key) = entry.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            if !inner.items.contains_key(&key) {
                let size = encoded_size(&entry);
                inner.put(key, entry, size, true);
            }
        }
        inner.trim(self.max_entries, self.max_bytes);
    }

    /// Drops everything, the drop count included.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.clear();
        inner.dropped = 0;
    }
}

/// Where a command feed publishes its entries: `(kind, data)` as the job's emitter takes them.
pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// One trusted command as a live `command` entry with a rolling output tail (v1 `CommandFeed`).
pub struct CommandFeed {
    emit: Emit,
    clock: Arc<dyn Clock>,
    secrets: Vec<String>,
    entry: Map<String, Value>,
    lines: VecDeque<String>,
    size: usize,
    last_us: u64,
}

impl CommandFeed {
    /// Starts the entry and publishes it. `id_hex` is 20 random hex characters (v1 uses `uuid4().hex[:20]`).
    pub fn new(
        emit: Emit,
        clock: Arc<dyn Clock>,
        argv: &[String],
        label: &str,
        secrets: Vec<String>,
        id_hex: &str,
    ) -> Self {
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let mut entry = Map::new();
        entry.insert("id".into(), json!(format!("cmd-{id_hex}")));
        entry.insert("kind".into(), json!("command"));
        entry.insert("ts".into(), json!(ts_secs(clock.now())));
        entry.insert("turn".into(), json!(0));
        entry.insert("status".into(), json!("running"));
        entry.insert(
            "tool".into(),
            json!({"name": one_line(label, &refs, 80), "title": one_line(&argv.join(" "), &refs, 240)}),
        );
        let mut feed = CommandFeed {
            emit,
            clock,
            secrets,
            entry,
            lines: VecDeque::new(),
            size: 0,
            last_us: 0,
        };
        feed.publish();
        feed
    }

    fn publish(&mut self) {
        let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        let mut entry = self.entry.clone();
        entry.insert("ts".into(), json!(ts_secs(self.clock.now())));
        let joined = self.lines.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        let output = clip(&joined, OUTPUT_CHARS, &refs, true);
        if !output.is_empty() {
            entry.insert("output".into(), json!(output));
        }
        self.last_us = self.clock.monotonic_us();
        (self.emit)("transcript", Value::Object(entry));
    }

    /// Adds one output line; publishes at most once a second.
    pub fn line(&mut self, text: &str) {
        let n = text.chars().count();
        let piece: String = text.chars().skip(n.saturating_sub(OUTPUT_CHARS)).collect();
        self.size += piece.chars().count() + 1;
        self.lines.push_back(piece);
        while self.lines.len() > 1 {
            let first = self.lines[0].chars().count();
            if self.size - first - 1 < OUTPUT_CHARS + 2048 {
                break;
            }
            self.size -= first + 1;
            self.lines.pop_front();
        }
        if self.clock.monotonic_us().saturating_sub(self.last_us) >= 1_000_000 {
            self.publish();
        }
    }

    /// Closes the entry with the command's outcome.
    pub fn finish(&mut self, returncode: Option<i64>, error: Option<&str>) {
        let ok = returncode == Some(0) && error.is_none_or(str::is_empty);
        self.entry
            .insert("status".into(), json!(if ok { "ok" } else { "error" }));
        if let Some(code) = returncode {
            self.entry.insert("exit_code".into(), json!(code));
        }
        if let Some(error) = error.filter(|e| !e.is_empty() && !ok) {
            let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
            self.entry.insert("text".into(), json!(one_line(error, &refs, 200)));
        }
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(id: &str, kind: &str) -> Value {
        json!({"id": id, "kind": kind, "text": "x"})
    }

    #[test]
    fn encoded_size_matches_python_json_dumps() {
        // json.dumps({"a": [1, "é"], "b": None}) == '{"a": [1, "\\u00e9"], "b": null}'
        assert_eq!(encoded_size(&json!({"a": [1, "é"], "b": null})), 31);
        assert_eq!(encoded_size(&json!("a\"\n\u{1}😀")), 2 + 1 + 2 + 2 + 6 + 12);
    }

    #[test]
    fn latest_update_of_an_id_wins_and_keeps_its_new_place() {
        let buf = TranscriptBuffer::default();
        buf.add(e("a", "assistant"));
        buf.add(e("b", "assistant"));
        buf.add(json!({"id": "a", "kind": "assistant", "text": "new"}));
        buf.add(json!({"id": 3, "kind": "x"}));
        let items = buf.take(TsUs(0));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "b");
        assert_eq!(items[1]["text"], "new");
        assert!(buf.is_empty());
    }

    #[test]
    fn trimming_drops_reasoning_then_running_then_oldest_and_reports_a_gap() {
        let buf = TranscriptBuffer::new(3, usize::MAX);
        buf.add(e("old", "assistant"));
        buf.add(json!({"id": "run", "kind": "tool", "status": "running"}));
        buf.add(e("think", "reasoning"));
        buf.add(e("n1", "assistant"));
        buf.add(e("n2", "assistant"));
        buf.add(e("n3", "assistant"));
        let ids: Vec<String> = buf
            .take(TsUs(1_500_000))
            .iter()
            .map(|v| v["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["n1", "n2", "n3", "transcript-gap"]);
        assert!(buf.take(TsUs(0)).is_empty(), "the gap is reported once");
    }

    #[test]
    fn restore_puts_unsent_entries_in_front_unless_newer_exists() {
        let buf = TranscriptBuffer::default();
        buf.add(json!({"id": "a", "kind": "k", "text": "fresh"}));
        buf.restore(vec![
            e("x", "k"),
            json!({"id": "a", "kind": "k", "text": "stale"}),
            e("y", "k"),
        ]);
        let items = buf.take(TsUs(0));
        let ids: Vec<&str> = items.iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["x", "y", "a"]);
        assert_eq!(items[2]["text"], "fresh");
    }

    #[test]
    fn batches_respect_count_and_size_and_shrink_oversized_entries() {
        let entries: Vec<Value> = (0..450).map(|i| e(&format!("e{i}"), "k")).collect();
        let batches = transcript_batches(entries, BATCH_ENTRIES, BATCH_BYTES);
        assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), [200, 200, 50]);
        let big = json!({"id": "big", "kind": "k", "text": "y".repeat(400_000)});
        let batches = transcript_batches(vec![big], BATCH_ENTRIES, BATCH_BYTES);
        assert!(encoded_size(&batches[0][0]) <= BATCH_BYTES - 2048);
    }

    #[test]
    fn a_command_feed_publishes_a_rolling_tail() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct C(AtomicU64);
        impl Clock for C {
            fn now(&self) -> TsUs {
                TsUs(self.0.load(Ordering::SeqCst) as i64)
            }
            fn monotonic_us(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
            fn continuous_us(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        let clock = Arc::new(C(AtomicU64::new(10)));
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = seen.clone();
        let emit: Emit = Arc::new(move |_, v| sink.lock().unwrap().push(v));
        let mut feed = CommandFeed::new(
            emit,
            clock.clone(),
            &["cargo".into(), "test".into()],
            "test",
            vec![],
            "abc",
        );
        feed.line("one");
        assert_eq!(seen.lock().unwrap().len(), 1, "no publish within a second");
        clock.0.fetch_add(1_000_000, Ordering::SeqCst);
        feed.line("two");
        feed.finish(Some(1), Some("failed"));
        let seen = seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last["status"], "error");
        assert_eq!(last["exit_code"], 1);
        assert_eq!(last["output"], "one\ntwo");
        assert_eq!(last["tool"]["title"], "cargo test");
    }
}
