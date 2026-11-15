//! What a spawned child inherits, and what a fork does to an `flock`.
//!
//! Every file, lock, pipe and socket Kordlet opens is close-on-exec, so a child that runs a program keeps nothing but its
//! stdio. Between `fork` and `exec`, though, a child holds a copy of every descriptor, and an `flock` belongs to the
//! open file, not to the descriptor: a lock released by one thread while another thread forks stays held by the child
//! until it execs. A lock taken again right after it was released therefore waits out that window
//! (`kordlet_proc::lock::try_lock_settled`) instead of reporting a holder that is not there.

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kordlet_proc::run::CollectSink;
use kordlet_proc::{BoundedCommand, CancelToken};

/// The descriptors a child sees (`ls -l /dev/fd/`), less its stdio and the directories `ls` opens to list them.
fn child_fds(dir: &std::path::Path) -> Vec<String> {
    let cmd = BoundedCommand::new(["sh", "-c", "ls -l /dev/fd/"], dir, Duration::from_secs(20));
    let mut sink = CollectSink::default();
    let result = kordlet_proc::run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert!(result.success(), "{result:?}");
    // macOS: `cr--r--r-- 1 root wheel 0x3000002 Nov 15 18:01 0`; Linux: `lrwx------ ... 0 -> /dev/null`.
    let fd_of = |line: &str| -> Option<u32> {
        let head = line.split(" -> ").next()?;
        head.split_whitespace().last()?.parse().ok()
    };
    String::from_utf8_lossy(&sink.stdout)
        .lines()
        .filter(|l| !l.starts_with("total") && !l.starts_with('d') && !l.contains("/proc/"))
        .filter(|l| fd_of(l).is_some_and(|fd| fd > 2))
        .map(str::to_string)
        .collect()
}

// While this process holds a state lock, a v1 lock, a token file, a log file and a pipe, a child sees none of them:
// every descriptor is close-on-exec. (Sockets open only in kordlet-net, through std, which sets close-on-exec too.)
#[test]
fn a_spawned_child_inherits_no_lock_file_or_pipe() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(kordlet_proc::lock::V1_LOCK_FILE), b"").unwrap();
    let lock = kordlet_proc::StateLock::acquire(dir.path()).unwrap();
    assert!(lock.holds_v1_lock());
    let token = std::fs::File::open({
        let p = dir.path().join("token");
        std::fs::write(&p, "secret-token-value").unwrap();
        p
    })
    .unwrap();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.path().join("worker.log"))
        .unwrap();
    let pipe = std::io::pipe().unwrap();
    assert_eq!(
        child_fds(dir.path()),
        Vec::<String>::new(),
        "the child inherited a descriptor"
    );
    drop((lock, token, log, pipe));
}

// A state lock released while other threads keep spawning children is taken again at once: the copies the children
// hold between fork and exec are waited out, not read as another holder.
#[test]
fn a_released_lock_is_taken_again_while_other_threads_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            let cwd = dir.path().to_path_buf();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let cmd = BoundedCommand::new(["true"], &cwd, Duration::from_secs(20));
                    let _ = kordlet_proc::run(&cmd, &mut CollectSink::default(), &CancelToken::new());
                }
            })
        })
        .collect();
    let mut failures = 0;
    for _ in 0..200 {
        let lock = kordlet_proc::StateLock::acquire_wait(dir.path(), Duration::ZERO, &|| false);
        match lock {
            Ok(lock) => drop(lock),
            Err(_) => failures += 1,
        }
    }
    stop.store(true, Ordering::SeqCst);
    for s in spawners {
        s.join().unwrap();
    }
    assert_eq!(
        failures, 0,
        "a lock this process released was reported as held elsewhere"
    );
}
