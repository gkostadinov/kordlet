//! A screen lease held by a process that dies is free again at once.
//!
//! The holder is this test binary itself, started with `--exact helper` and `KORDLET_SCREEN_LEASE_DIR` naming the
//! lease directory: the `helper` test takes the lease, writes its record, prints `held` and sleeps until it is killed.
//! Run normally, without the variable, `helper` does nothing. No shell and no extra binary, so it runs on every
//! system.

use std::io::BufRead;
use std::path::Path;
use std::time::{Duration, Instant};

use kordlet_proc::lock::DisplayLease;

const DIR_VAR: &str = "KORDLET_SCREEN_LEASE_DIR";

/// Holds the lease when started by the test below; does nothing otherwise.
#[test]
fn helper() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let lease = DisplayLease::try_acquire(Path::new(&dir), "main")
        .unwrap()
        .expect("the parent left the lease free");
    lease
        .write_record(&serde_json::json!({"pid": std::process::id()}))
        .unwrap();
    println!("held");
    std::thread::sleep(Duration::from_secs(60));
    drop(lease);
}

#[test]
fn a_lease_whose_holder_is_killed_is_free_again() {
    // The lease refuses a directory others may enter; `tempdir` makes one with the umask's mode.
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
        .env(DIR_VAR, dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut held = false;
    let mut line = String::new();
    while out.read_line(&mut line).unwrap() > 0 {
        if line.trim() == "held" {
            held = true;
            break;
        }
        line.clear();
    }
    if !held {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the helper never took the lease");
    }

    assert!(
        DisplayLease::try_acquire(dir.path(), "main").unwrap().is_none(),
        "the child holds the lease"
    );
    let record = DisplayLease::read_record(dir.path(), "main").expect("the holder's record");
    assert_eq!(record["pid"], child.id());

    child.kill().unwrap();
    child.wait().unwrap();

    // The OS released the lock with the process. A child another test of this binary forks could hold a copy of a
    // descriptor for a moment, so the lease is tried for a short while.
    let deadline = Instant::now() + Duration::from_secs(5);
    let lease = loop {
        match DisplayLease::try_acquire(dir.path(), "main").unwrap() {
            Some(lease) => break lease,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            None => panic!("the killed holder's lease was never released"),
        }
    };
    // A killed holder never removed its record: it stays for the next holder to replace or clear.
    assert_eq!(DisplayLease::read_record(dir.path(), "main"), Some(record));
    DisplayLease::clear_record(dir.path(), "main");
    assert_eq!(DisplayLease::read_record(dir.path(), "main"), None);
    drop(lease);
}
