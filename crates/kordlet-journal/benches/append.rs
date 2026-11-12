//! Append throughput of the journal with group commit and `synchronous=FULL` (`ARCHITECTURE.md` 4.2).
//!
//! `cargo bench -p kordlet-journal --bench append -- --quick` submits single-event commands from several threads
//! without waiting, as the controller's ingress does, then waits for every commit. It prints events per second and
//! exits 1 below the design target of 2,000. Without `--quick` it runs a longer measurement.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use kordlet_journal::db::Pragmas;
use kordlet_journal::{Journal, OpenOpts};
use kordlet_proc::FsKind;
use kordlet_types::events::opaque::OpaqueEvent;
use kordlet_types::{Clock, Event, NewEvent, TsUs};
use serde_json::json;

/// The design target.
const TARGET_PER_SEC: f64 = 2000.0;

struct WallClock;

impl Clock for WallClock {
    fn now(&self) -> TsUs {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        TsUs(i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
    }
    fn monotonic_us(&self) -> u64 {
        0
    }
    fn continuous_us(&self) -> u64 {
        0
    }
}

// The bench's temporary directory is on the build machine's local disk; the statfs check is P0-07's.
fn local(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Local)
}

fn event(i: usize) -> NewEvent {
    NewEvent {
        stream: format!("step:bench-{}", i % 97),
        event: Event::Opaque(OpaqueEvent::new(
            "bench.appended",
            1,
            json!({"i": i, "worker": "worker-1", "summary": "a typical small payload of a few dozen bytes"}),
        )),
        actor: "system".into(),
        cause: None,
        corr: Some(format!("card:bench-{}", i % 13)),
    }
}

fn run(total: usize, threads: usize) -> f64 {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut opts = OpenOpts::new(Arc::new(WallClock));
    opts.pragmas = Pragmas {
        fs_check: local,
        ..Pragmas::default()
    };
    opts.head_key = Some(b"bench-head-key".to_vec());
    let journal = Journal::open(dir.path(), opts).expect("open");
    let start = Instant::now();
    let per = total / threads;
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let w = journal.writer();
            std::thread::spawn(move || {
                let tickets: Vec<_> = (0..per)
                    .map(|k| {
                        let i = t * per + k;
                        w.submit(move |tx| tx.append(vec![event(i)], TsUs(0)).map(|_| ()))
                    })
                    .collect();
                for ticket in tickets {
                    ticket.wait().expect("commit");
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread");
    }
    let secs = start.elapsed().as_secs_f64();
    let report = journal.verify_chain(None).expect("chain");
    assert_eq!(report.rows as usize, per * threads);
    (per * threads) as f64 / secs
}

fn main() -> ExitCode {
    let quick = std::env::args().any(|a| a == "--quick");
    let (total, rounds) = if quick { (8_000, 1) } else { (40_000, 3) };
    let mut best = 0f64;
    for _ in 0..rounds {
        best = best.max(run(total, 8));
    }
    println!("append: {total} events, group commit, synchronous=FULL: {best:.0} events/s (target {TARGET_PER_SEC:.0})");
    if best < TARGET_PER_SEC {
        eprintln!("append: below the design target");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
