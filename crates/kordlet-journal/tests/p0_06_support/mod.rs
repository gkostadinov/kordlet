//! Helpers shared by the P0-06 integration tests: a manual clock, journal options for a temporary directory and
//! toy events.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_journal::db::{Pragmas, Synchronous};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_proc::FsKind;
use kordlet_types::events::opaque::OpaqueEvent;
use kordlet_types::events::v1::V1Event;
use kordlet_types::{Clock, Event, NewEvent, TsUs};
use serde_json::{Value, json};

/// A clock the test moves by hand.
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn at(us: i64) -> Arc<Self> {
        Arc::new(ManualClock(AtomicI64::new(us)))
    }
    pub fn advance(&self, us: i64) {
        self.0.fetch_add(us, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
    fn continuous_us(&self) -> u64 {
        self.0.load(Ordering::SeqCst) as u64
    }
}

/// The filesystem check of a local disk (the real `statfs` check belongs to `kordlet-proc`).
pub fn local(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Local)
}

pub const T0: i64 = 1_767_225_600_000_000; // 2026-01-01T00:00:00Z

/// Options for tests: a manual clock, a local filesystem, a small reserve.
pub fn opts(clock: Arc<ManualClock>) -> OpenOpts {
    let mut o = OpenOpts::new(clock);
    o.pragmas = Pragmas {
        fs_check: local,
        ..Pragmas::default()
    };
    o.reserve_bytes = 64 * 1024;
    o
}

/// Test options with `synchronous=NORMAL`, for tests that commit many groups.
pub fn fast_opts(clock: Arc<ManualClock>) -> OpenOpts {
    let mut o = opts(clock);
    o.pragmas.synchronous = Synchronous::Normal;
    o
}

pub fn open(dir: &Path) -> Journal {
    Journal::open(dir, opts(ManualClock::at(T0))).expect("open")
}

/// A toy event of a kind no family claims (stored as opaque).
pub fn toy(stream: &str, payload: Value) -> NewEvent {
    NewEvent {
        stream: stream.into(),
        event: Event::Opaque(OpaqueEvent::new("toy.set", 1, payload)),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

/// A v1-visible event.
pub fn v1(run: &str, kind: &str) -> NewEvent {
    let data = json!({"project": "demo"}).as_object().cloned().unwrap_or_default();
    NewEvent {
        stream: format!("run:{run}"),
        event: Event::V1(V1Event::from_v1(kind, Some(run), data).expect("v1 kind")),
        actor: "owner".into(),
        cause: None,
        corr: Some(format!("card:{run}")),
    }
}

/// Appends events in one job and waits for the commit.
pub fn commit(j: &Journal, events: Vec<NewEvent>) -> Vec<kordlet_types::Envelope> {
    let now = j.clock().now();
    j.writer()
        .submit(move |tx| tx.append(events, now))
        .wait()
        .expect("commit")
        .value
}
