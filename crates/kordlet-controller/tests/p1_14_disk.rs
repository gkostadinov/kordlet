//! P1-14: the disk guard. Each test has its own free-space probe, because tests in one binary run in parallel.

mod p1_14_support;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use kordlet_controller::disk_guard::{DISK_FULL, DiskState};
use kordlet_controller::startup::Extensions;
use kordlet_controller::writer_loop::SubmitError;
use kordlet_domain::command::worker::Cmd as WorkerCmd;
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_journal::{Journal, ReadPool};
use p1_14_support::*;
use serde_json::{Value, json};

const FLOOR: u64 = 1_000_000;

static FREE_A: AtomicU64 = AtomicU64::new(u64::MAX / 2);
static FREE_B: AtomicU64 = AtomicU64::new(u64::MAX / 2);
static FREE_C: AtomicU64 = AtomicU64::new(u64::MAX / 2);

fn free_a(_: &Path) -> std::io::Result<u64> {
    Ok(FREE_A.load(Ordering::SeqCst))
}
fn free_b(_: &Path) -> std::io::Result<u64> {
    Ok(FREE_B.load(Ordering::SeqCst))
}
fn free_c(_: &Path) -> std::io::Result<u64> {
    Ok(FREE_C.load(Ordering::SeqCst))
}

fn disk_config(probe: kordlet_controller::disk_guard::FreeBytes) -> kordlet_controller::Config {
    let mut c = config();
    c.limits.free_bytes = probe;
    c.limits.disk_floor_bytes = FLOOR;
    c
}

fn claim() -> Submission {
    Submission::new(
        Command::Worker(WorkerCmd::Claim {
            worker_id: "worker-1".into(),
            interactive: false,
            ticket: None,
        }),
        Actor::new("node:worker-1"),
    )
}

fn degraded_events(readers: &ReadPool) -> Vec<Value> {
    readers
        .events_after(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "system.degraded")
        .map(|e| e.payload)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn below_the_floor_new_work_is_refused_with_the_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let h = start(journal, clock, disk_config(free_a), Extensions::default());
    FREE_A.store(FLOOR - 1, Ordering::SeqCst);
    let refused = h.submit_detailed(claim()).await;
    assert_eq!(
        refused,
        Err(SubmitError::LowDisk {
            free: FLOOR - 1,
            floor: FLOOR
        })
    );
    let message = refused.unwrap_err().to_string();
    assert!(message.contains(&format!("{} bytes", FLOOR - 1)) && message.contains(&format!("{FLOOR} bytes")));
    // Work that does not start anything new still commits.
    ok(&h, cmd("test:set:heartbeat", json!(1))).await;
    assert!(!h.read_only());
    FREE_A.store(u64::MAX / 2, Ordering::SeqCst);
    // With space the claim reaches its decider again (which P1-02 fills; here it is only admitted).
    assert!(!matches!(
        h.submit_detailed(claim()).await,
        Err(SubmitError::LowDisk { .. })
    ));
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_disk_keeps_reads_rejects_writes_with_the_cause_and_recovers_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let journal = open_journal(dir.path(), clock.clone());
    let readers = journal.readers();
    let h = start(journal.clone(), clock, disk_config(free_b), Extensions::default());
    ok(&h, cmd("test:set:before", json!(1))).await;
    // Another database of the data directory ran out of space: the journal released its reserve.
    FREE_B.store(10, Ordering::SeqCst);
    journal.report_disk_full();
    let refused = h.submit_detailed(cmd("test:set:during", json!(1))).await;
    assert_eq!(
        refused,
        Err(SubmitError::ReadOnly {
            free: Some(10),
            floor: FLOOR
        })
    );
    assert!(refused.unwrap_err().to_string().contains("serves reads only"));
    assert!(h.read_only());
    // Reads keep working: the live state, the read pool, a stream.
    assert_eq!(h.live().setting("before"), Some(json!(1)));
    let stored = readers
        .entity(kordlet_domain::entities::settings::KIND, "before")
        .unwrap();
    assert_eq!(stored.map(|d| d.doc["data"].clone()), Some(json!(1)));
    assert!(h.live().degraded().iter().any(|d| d.mode == DISK_FULL));
    // The sentinel's heartbeat carries the mode, so the owner is paged.
    let beat = kordlet_controller::sentinel_proto::heartbeat_of(&h, "controller:a", 1, 0);
    assert_eq!(beat.degraded, [DISK_FULL]);
    let mut stream = h.subscribe(0);
    assert!(stream.next().await.is_some());
    assert_eq!(h.check_disk().await, DiskState::ReadOnly, "no space yet");
    // Space returns: the guard restores the reserve, journals the end of the mode and accepts commands.
    FREE_B.store(u64::MAX / 2, Ordering::SeqCst);
    assert_eq!(h.check_disk().await, DiskState::Writable);
    assert!(!h.read_only() && !journal.disk_full() && journal.reserve_present());
    assert!(h.live().degraded().is_empty());
    assert!(
        kordlet_controller::sentinel_proto::heartbeat_of(&h, "controller:a", 2, 0)
            .degraded
            .is_empty()
    );
    ok(&h, cmd("test:set:after", json!(1))).await;
    let modes = degraded_events(&readers);
    assert_eq!(modes.len(), 2, "{modes:?}");
    assert_eq!(modes[0]["mode"], "disk_full");
    assert_eq!(modes[0]["active"], true);
    assert_eq!(modes[0]["detail"]["free_bytes"], 10);
    assert_eq!(modes[1]["active"], false);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_full_disk_error_puts_the_controller_in_read_only_mode() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::at(T0);
    let mut opts = journal_opts(clock.clone());
    // Room for the schema (every declared index is a table and an index) and a few writes, then full.
    opts.pragmas.max_page_count = Some(112);
    let journal = Journal::open(dir.path(), opts).unwrap();
    let readers = journal.readers();
    FREE_C.store(10, Ordering::SeqCst);
    let h = start(journal.clone(), clock, disk_config(free_c), Extensions::default());
    let mut failure = None;
    for n in 0..200 {
        if let Err(e) = h.submit_detailed(cmd(&format!("test:big:k{n}"), json!(null))).await {
            failure = Some(e);
            break;
        }
    }
    assert_eq!(
        failure,
        Some(SubmitError::ReadOnly {
            free: None,
            floor: FLOOR
        })
    );
    assert!(journal.disk_full());
    assert!(h.read_only());
    assert!(h.live().degraded().iter().any(|d| d.mode == DISK_FULL));
    // Every later command is refused with the cause, and reads still answer.
    assert!(matches!(
        h.submit_detailed(cmd("test:set:x", json!(1))).await,
        Err(SubmitError::ReadOnly { .. })
    ));
    assert_eq!(h.live().documents(), readers.all_entities().unwrap());
    assert!(h.journal().verify_chain(None).is_ok());
    h.shutdown().await;
}
