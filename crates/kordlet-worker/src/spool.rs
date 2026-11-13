//! The spool of journaled frames (`ARCHITECTURE.md` 2.2, P4-09). Flag `LinkV2`.
//!
//! A journaled frame (a completion, an event, a transcript batch) is written to the worker's private disk before it
//! is sent, numbered by the worker's boot and a sequence that grows within the boot, with the SHA-256 of its payload.
//! It leaves the spool only when the controller acknowledged it. After a dropped connection, a restart or a crash
//! the pending frames are sent again in order; the controller applies each (worker, boot, sequence) once, so nothing
//! is lost and nothing is applied twice.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// One spooled frame.
#[derive(Debug, Clone, PartialEq)]
pub struct SpoolFrame {
    pub boot: u64,
    pub sequence: u64,
    pub payload_sha256: String,
    pub kind: String,
    pub body: Value,
}

impl SpoolFrame {
    /// The frame as the frames route takes it.
    pub fn to_json(&self) -> Value {
        json!({"boot": self.boot, "sequence": self.sequence, "payload_sha256": self.payload_sha256,
            "kind": self.kind, "body": self.body})
    }

    fn from_json(v: &Value) -> Option<SpoolFrame> {
        Some(SpoolFrame {
            boot: v.get("boot")?.as_u64()?,
            sequence: v.get("sequence")?.as_u64()?,
            payload_sha256: v.get("payload_sha256")?.as_str()?.to_string(),
            kind: v.get("kind")?.as_str()?.to_string(),
            body: v.get("body")?.clone(),
        })
    }
}

/// The hash a frame is identified by: SHA-256 of `{"kind": ..., "body": ...}` as compact JSON with its keys in order,
/// hex. The controller computes the same from what arrives (`kordlet_domain::command::link::Frame::sha256`) and
/// refuses a frame whose hash does not match.
pub fn payload_sha256(kind: &str, body: &Value) -> String {
    kordlet_types::hash::sha256_hex(json!({"kind": kind, "body": body}).to_string().as_bytes())
}

/// A directory of pending frames.
#[derive(Debug)]
pub struct Spool {
    dir: PathBuf,
    boot: u64,
    next: u64,
}

fn file_name(boot: u64, sequence: u64) -> String {
    format!("{boot:020}-{sequence:020}.json")
}

impl Spool {
    /// Opens the spool in `dir` for this boot; frames of earlier boots stay pending with their own numbers.
    pub fn open(dir: &Path, boot: u64) -> io::Result<Spool> {
        kordlet_proc::private_dir(dir)?;
        let mut spool = Spool {
            dir: dir.to_path_buf(),
            boot,
            next: 1,
        };
        spool.next = spool
            .pending()?
            .iter()
            .filter(|f| f.boot == boot)
            .map(|f| f.sequence + 1)
            .max()
            .unwrap_or(1);
        Ok(spool)
    }

    /// The boot this spool numbers new frames with.
    pub fn boot(&self) -> u64 {
        self.boot
    }

    /// Writes a frame durably and answers it.
    pub fn append(&mut self, kind: &str, body: Value) -> io::Result<SpoolFrame> {
        let frame = SpoolFrame {
            boot: self.boot,
            sequence: self.next,
            payload_sha256: payload_sha256(kind, &body),
            kind: kind.to_string(),
            body,
        };
        let bytes = serde_json::to_vec(&frame.to_json()).map_err(io::Error::other)?;
        kordlet_proc::fs::atomic_write(&self.dir.join(file_name(frame.boot, frame.sequence)), &bytes, true)?;
        self.next += 1;
        Ok(frame)
    }

    /// The frames not yet acknowledged, in (boot, sequence) order. A file that does not read is skipped.
    pub fn pending(&self) -> io::Result<Vec<SpoolFrame>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            if let Some(frame) = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .as_ref()
                .and_then(SpoolFrame::from_json)
            {
                out.push(frame);
            }
        }
        out.sort_by_key(|f| (f.boot, f.sequence));
        Ok(out)
    }

    /// Drops an acknowledged frame.
    pub fn ack(&self, boot: u64, sequence: u64) -> io::Result<()> {
        match std::fs::remove_file(self.dir.join(file_name(boot, sequence))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_a_restart_in_order_and_leave_only_when_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = Spool::open(dir.path(), 5).unwrap();
        let a = spool.append("event", json!({"n": 1})).unwrap();
        let b = spool.append("complete", json!({"n": 2})).unwrap();
        assert_eq!((a.sequence, b.sequence), (1, 2));
        assert_eq!(a.payload_sha256, payload_sha256("event", &json!({"n": 1})));
        // The same boot reopened continues its numbering; a new boot starts its own.
        let mut again = Spool::open(dir.path(), 5).unwrap();
        assert_eq!(again.append("event", json!({"n": 3})).unwrap().sequence, 3);
        let mut next = Spool::open(dir.path(), 6).unwrap();
        assert_eq!(next.append("event", json!({"n": 4})).unwrap().sequence, 1);
        let pending: Vec<(u64, u64)> = next.pending().unwrap().iter().map(|f| (f.boot, f.sequence)).collect();
        assert_eq!(pending, [(5, 1), (5, 2), (5, 3), (6, 1)]);
        next.ack(5, 1).unwrap();
        next.ack(5, 1).unwrap();
        assert_eq!(next.pending().unwrap().len(), 3);
    }
}
