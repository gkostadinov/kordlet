//! The spool of journaled frames (`ARCHITECTURE.md` 2.2, P4-09). Flag `LinkV2`.
//!
//! A journaled frame (a completion, an event, a transcript batch) is written to the worker's private disk before it
//! is sent, numbered by the worker's boot and a sequence that grows within the boot, with the SHA-256 of its payload.
//! It leaves the spool only when the controller acknowledged it. After a dropped connection, a restart or a crash
//! the pending frames are sent again in order; the controller applies each (worker, boot, sequence) once, so nothing
//! is lost and nothing is applied twice.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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
    /// `None` in every real spool: frames are files, synced to storage before they count as written. The tests of the
    /// modules around the spool keep them here instead ([`Spool::in_memory`]).
    memory: Option<Mutex<BTreeMap<(u64, u64), SpoolFrame>>>,
}

fn file_name(boot: u64, sequence: u64) -> String {
    format!("{boot:020}-{sequence:020}.json")
}

/// The file under the spool directory that keeps the last boot number.
const BOOT_FILE: &str = "boot";

impl Spool {
    /// Takes the boot number of a worker start and records it: above every boot recorded or still pending in `dir`,
    /// and at least `floor` (the wall clock in milliseconds), so a beat of this start never goes back even when the
    /// state directory was lost. The controller refuses a beat whose boot went back (`command::link`).
    pub fn next_boot(dir: &Path, floor: u64) -> io::Result<u64> {
        kordlet_proc::private_dir(dir)?;
        let recorded = std::fs::read_to_string(dir.join(BOOT_FILE))
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let pending = Spool {
            dir: dir.to_path_buf(),
            boot: 0,
            next: 1,
            memory: None,
        }
        .pending()?
        .iter()
        .map(|f| f.boot)
        .max()
        .unwrap_or(0);
        let boot = recorded.max(pending).saturating_add(1).max(floor);
        kordlet_proc::fs::atomic_write(&dir.join(BOOT_FILE), boot.to_string().as_bytes(), true)?;
        Ok(boot)
    }

    /// Opens the spool in `dir` for this boot; frames of earlier boots stay pending with their own numbers.
    pub fn open(dir: &Path, boot: u64) -> io::Result<Spool> {
        kordlet_proc::private_dir(dir)?;
        let mut spool = Spool {
            dir: dir.to_path_buf(),
            boot,
            next: 1,
            memory: None,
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

    /// For the tests of the modules around the spool (the run loop's): the same numbering and the same order, with the
    /// pending frames held in memory instead of synced files. With several test suites running at once, file
    /// operations on macOS wait behind the other processes' full cache flushes, and a frame took seconds to write, so
    /// a run-loop test waited longer on its spool than on anything it tests. The spool's own tests and the link's keep
    /// the files.
    #[cfg(test)]
    pub(crate) fn in_memory(mut self) -> Spool {
        self.memory = Some(Mutex::new(BTreeMap::new()));
        self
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
        if let Some(memory) = &self.memory {
            memory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert((frame.boot, frame.sequence), frame.clone());
        } else {
            let bytes = serde_json::to_vec(&frame.to_json()).map_err(io::Error::other)?;
            kordlet_proc::fs::atomic_write(&self.dir.join(file_name(frame.boot, frame.sequence)), &bytes, true)?;
        }
        self.next += 1;
        Ok(frame)
    }

    /// The frames not yet acknowledged, in (boot, sequence) order. A file that does not read is skipped.
    pub fn pending(&self) -> io::Result<Vec<SpoolFrame>> {
        if let Some(memory) = &self.memory {
            return Ok(memory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .values()
                .cloned()
                .collect());
        }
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
        if let Some(memory) = &self.memory {
            memory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&(boot, sequence));
            return Ok(());
        }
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

    #[test]
    fn every_start_takes_a_boot_above_the_last_and_the_pending_ones() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Spool::next_boot(dir.path(), 0).unwrap(), 1);
        assert_eq!(Spool::next_boot(dir.path(), 0).unwrap(), 2);
        // A wall clock ahead of the counter wins; a clock that went back does not take the boot back.
        assert_eq!(Spool::next_boot(dir.path(), 1_000).unwrap(), 1_000);
        assert_eq!(Spool::next_boot(dir.path(), 10).unwrap(), 1_001);
        // Frames still pending from a later boot (the counter file was lost) keep the boot above them.
        Spool::open(dir.path(), 5_000)
            .unwrap()
            .append("event", json!({}))
            .unwrap();
        std::fs::remove_file(dir.path().join(BOOT_FILE)).unwrap();
        assert_eq!(Spool::next_boot(dir.path(), 0).unwrap(), 5_001);
        assert_eq!(Spool::open(dir.path(), 5_001).unwrap().pending().unwrap().len(), 1);
    }
}
