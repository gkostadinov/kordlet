//! P0-06 crash injection: a child process is killed (it aborts) between append and commit, or right after a
//! commit, and the parent reopens the journal. Nothing committed is lost and nothing uncommitted appears.

mod p0_06_support;

use std::path::Path;
use std::process::{Command, Stdio};

use kordlet_journal::Journal;
use kordlet_types::TsUs;
use p0_06_support::*;
use serde_json::json;

const MODE_VAR: &str = "KORDLET_P0_06_CRASH_MODE";
const DIR_VAR: &str = "KORDLET_P0_06_CRASH_DIR";
const COMMITTED: i64 = 10;

/// The child side. Without the environment variables it does nothing, so it passes as an ordinary test.
#[test]
fn crash_child() {
    let (Ok(mode), Ok(dir)) = (std::env::var(MODE_VAR), std::env::var(DIR_VAR)) else {
        return;
    };
    let j = Journal::open(Path::new(&dir), opts(ManualClock::at(T0))).unwrap();
    for i in 0..COMMITTED {
        commit(&j, vec![toy("s", json!({"committed": i}))]);
    }
    match mode.as_str() {
        "before_commit" => {
            // Abort inside the job: the events are appended in the open transaction, never committed.
            let _ = j
                .writer()
                .submit(|tx| -> Result<(), kordlet_journal::TxError> {
                    tx.append(
                        vec![toy("s", json!({"uncommitted": 1})), toy("s", json!({"uncommitted": 2}))],
                        TsUs(T0),
                    )?;
                    tx.put_setting("uncommitted", &json!(true))?;
                    std::process::abort();
                })
                .wait();
        }
        "after_commit" => {
            let t = j
                .writer()
                .submit(|tx| tx.append(vec![toy("s", json!({"committed": "last"}))], TsUs(T0)));
            t.wait().unwrap();
            std::process::abort();
        }
        other => panic!("unknown crash mode {other}"),
    }
    unreachable!("the child aborts");
}

fn crash(mode: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["crash_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(MODE_VAR, mode)
        .env(DIR_VAR, dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "the child must die, not exit cleanly");
    dir
}

#[test]
fn a_crash_between_append_and_commit_loses_nothing_committed() {
    let dir = crash("before_commit");
    let j = open(dir.path());
    let report = j.verify_chain(None).unwrap();
    assert_eq!(report.rows, COMMITTED);
    let all = j.readers().events_after(0, 100).unwrap();
    assert!(all.iter().all(|e| e.payload.get("uncommitted").is_none()));
    assert_eq!(j.readers().setting("uncommitted").unwrap(), None);
    // The journal keeps working after the crash, continuing the chain.
    let next = commit(&j, vec![toy("s", json!({"after": true}))]);
    assert_eq!(next[0].seq, COMMITTED + 1);
    assert_eq!(next[0].prev_hash, report.head.unwrap().hash);
    j.verify_chain(None).unwrap();
}

#[test]
fn a_crash_after_commit_keeps_the_commit() {
    let dir = crash("after_commit");
    let j = open(dir.path());
    let report = j.verify_chain(None).unwrap();
    assert_eq!(report.rows, COMMITTED + 1);
    let last = j.readers().event(COMMITTED + 1).unwrap().unwrap();
    assert_eq!(last.payload, json!({"committed": "last"}));
}
