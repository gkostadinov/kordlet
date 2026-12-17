//! The bounded runner and process trees against real child processes.
//!
//! The children are this test binary itself, started with `--exact helper` in a temporary directory that holds a
//! `kordlet-helper-role` file: the `helper` test reads the role and plays the child (a CLI that hangs after its
//! result, one that floods its output, one that leaves an orphan holding its pipe, and so on). Run normally, without
//! the role file, `helper` does nothing. This keeps the tests portable: no shell and no extra binary.
//!
//! Ported behaviours: `tests/test_adapter_terminal_cleanup.py` (a terminal result bounds a hanging CLI; cancel and
//! deadline always fail; a failure never becomes success during cleanup; an exited CLI's orphaned pipe holder is
//! cleaned up without waiting for the deadline).

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_proc::run::{LongLines, Stream};
use kordlet_proc::tree::{self, ProcIdentity};
use kordlet_proc::{BoundedCommand, CancelToken, OutputSink, RunError, StdinSpec, StreamCaps, run};

const ROLE_FILE: &str = "kordlet-helper-role";
const PID_FILE: &str = "grandchild.pid";
const RESULT_LINE: &str = "{\"type\":\"result\",\"subtype\":\"success\"}";

// ------------------------------------------------------------------------------------------------------ the child

/// Plays a child process when started by the tests below; does nothing otherwise.
#[test]
#[allow(clippy::zombie_processes)] // the grandchildren are orphans on purpose; the runner must clean them up
fn helper() {
    let Ok(role) = std::fs::read_to_string(ROLE_FILE) else {
        return;
    };
    let role = role.trim().to_string();
    let me = std::env::current_exe().unwrap();
    match role.as_str() {
        "echo-stdin" => {
            let mut input = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut input).unwrap();
            println!("HELPER-STDIN {} {}", input.len(), String::from_utf8_lossy(&input));
            eprintln!("HELPER-STDERR only");
            std::process::exit(3);
        }
        "sleep" => std::thread::sleep(Duration::from_secs(60)),
        "hang-after-result" | "hang-without-result" => {
            // A background tool. On POSIX it runs in its own session, outside the leader's group, and the runner
            // must still find it by identity. On Windows it stays in the leader's job (a detached child may break
            // away from it, which is the point of detaching) and must die with the job.
            #[cfg(unix)]
            let pid = kordlet_proc::spawn_detached(&sub_command(&me, "sleep")).unwrap();
            #[cfg(windows)]
            let pid = std::process::Command::new(&me)
                .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
                .current_dir(sleep_dir())
                .spawn()
                .unwrap()
                .id();
            std::fs::write(PID_FILE, pid.to_string()).unwrap();
            if role == "hang-after-result" {
                println!("{RESULT_LINE}");
            }
            loop {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        "orphan-holder-exit-0" | "orphan-holder-exit-7" => {
            // A grandchild in the same group that inherits stdout and outlives the leader.
            let grandchild = std::process::Command::new(&me)
                .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
                .current_dir(sleep_dir())
                .spawn()
                .unwrap();
            std::fs::write(PID_FILE, grandchild.id().to_string()).unwrap();
            println!("{RESULT_LINE}");
            std::process::exit(if role.ends_with('7') { 7 } else { 0 });
        }
        "spawn-first" => {
            // The first thing this child does is start a grandchild; on Windows it must already be in the job.
            let grandchild = std::process::Command::new(&me)
                .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
                .current_dir(sleep_dir())
                .spawn()
                .unwrap();
            std::fs::write(PID_FILE, grandchild.id().to_string()).unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "flood" => {
            let line = "x".repeat(1023) + "\n";
            let mut out = std::io::stdout().lock();
            for _ in 0..(16 * 1024) {
                if std::io::Write::write_all(&mut out, line.as_bytes()).is_err() {
                    break;
                }
            }
        }
        "long-line" => {
            let mut out = std::io::stdout().lock();
            let chunk = vec![b'y'; 64 * 1024];
            for _ in 0..40 {
                if std::io::Write::write_all(&mut out, &chunk).is_err() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(30));
        }
        "echo-lines" => {
            // A long-lived stdin: answer each line as it comes, and stop at end of input.
            let mut line = String::new();
            let stdin = std::io::stdin();
            loop {
                line.clear();
                if std::io::BufRead::read_line(&mut stdin.lock(), &mut line).unwrap() == 0 {
                    break;
                }
                println!("GOT {}", line.trim_end());
            }
            println!("STDIN-CLOSED");
        }
        "detach-relay" => {
            // A tool's shell in a session of its own (`relay`), which starts a process (`late-spawner`) and exits; the
            // orphan then starts a sleeper of its own. Then this leader hangs until the deadline.
            let relay = std::env::current_dir().unwrap().join("relay");
            kordlet_proc::spawn_detached(&helper_command(&me, &relay, Duration::from_secs(60))).unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        "relay" => {
            let late = std::env::current_dir().unwrap().join("late");
            std::process::Command::new(&me)
                .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
                .current_dir(late)
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(1000));
        }
        "late-spawner" => {
            // Orphaned by now; starts the sleeper and exits at once, so only the relay's group still ties the sleeper
            // to the tree.
            std::thread::sleep(Duration::from_millis(1500));
            let sleeper = std::process::Command::new(&me)
                .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
                .current_dir(sleep_dir())
                .spawn()
                .unwrap();
            std::fs::write(Path::new("../..").join(PID_FILE), sleeper.id().to_string()).unwrap();
        }
        "long-line-then-more" => {
            let mut out = std::io::stdout().lock();
            std::io::Write::write_all(&mut out, b"before\n").unwrap();
            std::io::Write::write_all(&mut out, &vec![b'z'; 3 * 1024 * 1024]).unwrap();
            std::io::Write::write_all(&mut out, b"\nafter\n").unwrap();
        }
        other => panic!("unknown helper role {other}"),
    }
}

/// A directory whose role file says "sleep", shared by every grandchild that only needs to wait.
fn sleep_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kordlet-p007-sleep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(ROLE_FILE), "sleep").unwrap();
    dir
}

#[cfg(unix)]
fn sub_command(me: &Path, role: &str) -> BoundedCommand {
    let dir = if role == "sleep" { sleep_dir() } else { unreachable!() };
    helper_command(me, &dir, Duration::from_secs(60))
}

fn helper_command(me: &Path, dir: &Path, deadline: Duration) -> BoundedCommand {
    BoundedCommand::new(
        [
            me.as_os_str(),
            "--exact".as_ref(),
            "helper".as_ref(),
            "--nocapture".as_ref(),
            "--test-threads=1".as_ref(),
            "-q".as_ref(),
        ],
        dir,
        deadline,
    )
}

// ------------------------------------------------------------------------------------------------------ the tests

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(role: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ROLE_FILE), role).unwrap();
        Fixture { dir }
    }
    fn command(&self, deadline: Duration) -> BoundedCommand {
        helper_command(&std::env::current_exe().unwrap(), self.dir.path(), deadline)
    }
    /// The grandchild the helper started, read as soon as its pid file appears.
    fn grandchild(&self) -> Option<ProcIdentity> {
        let text = std::fs::read_to_string(self.dir.path().join(PID_FILE)).ok()?;
        tree::identity(text.trim().parse().ok()?)
    }
}

/// Called with every stdout line.
type LineHook<'a> = Box<dyn FnMut(&[u8]) + 'a>;

/// Collects output and reports a terminal result to the token when the result line arrives.
struct Watcher<'a> {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    on_result: Option<Box<dyn FnMut() + 'a>>,
    on_line: Option<LineHook<'a>>,
    fixture: &'a Fixture,
    grandchild: Option<ProcIdentity>,
    skipped: Vec<(Stream, u64)>,
}

impl<'a> Watcher<'a> {
    fn new(fixture: &'a Fixture) -> Self {
        Watcher {
            stdout: vec![],
            stderr: vec![],
            on_result: None,
            on_line: None,
            fixture,
            grandchild: None,
            skipped: vec![],
        }
    }
}

impl OutputSink for Watcher<'_> {
    fn stdout(&mut self, chunk: &[u8]) {
        if self.stdout.len() < 1 << 16 {
            self.stdout.extend_from_slice(chunk);
        }
        if let Some(f) = self.on_line.as_mut() {
            f(chunk);
        }
        if chunk.starts_with(RESULT_LINE.as_bytes()) {
            self.grandchild = self.fixture.grandchild();
            if let Some(f) = self.on_result.as_mut() {
                f();
            }
        }
    }
    fn stderr(&mut self, chunk: &[u8]) {
        self.stderr.extend_from_slice(chunk);
    }
    fn skipped_line(&mut self, stream: Stream, bytes: u64) {
        self.skipped.push((stream, bytes));
    }
}

fn wait_gone(id: &ProcIdentity) -> bool {
    for _ in 0..100 {
        if !tree::alive(id) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn wait_for_grandchild(fixture: &Fixture) -> ProcIdentity {
    for _ in 0..500 {
        if let Some(id) = fixture.grandchild() {
            return id;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the helper never started its grandchild");
}

fn seconds(us: u64) -> f64 {
    us as f64 / 1e6
}

#[test]
fn stdin_is_piped_only_when_given_and_stderr_stays_separate() {
    let fixture = Fixture::new("echo-stdin");
    let mut cmd = fixture.command(Duration::from_secs(60));
    cmd.stdin = StdinSpec::Bytes(b"prompt text".to_vec());
    let mut sink = Watcher::new(&fixture);
    let result = run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert_eq!(result.exit_code, Some(3));
    assert!(!result.success());
    let out = String::from_utf8_lossy(&sink.stdout);
    assert!(out.contains("HELPER-STDIN 11 prompt text"), "{out}");
    assert!(!out.contains("HELPER-STDERR"));
    assert!(String::from_utf8_lossy(&sink.stderr).contains("HELPER-STDERR only"));

    let cmd = fixture.command(Duration::from_secs(60));
    let mut sink = Watcher::new(&fixture);
    run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert!(String::from_utf8_lossy(&sink.stdout).contains("HELPER-STDIN 0 "));
}

/// On POSIX the background child runs in its own session; on Windows it is in the leader's job.
#[test]
fn a_terminal_result_bounds_a_hanging_cli_and_stops_its_background_child() {
    let fixture = Fixture::new("hang-after-result");
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let mut sink = Watcher::new(&fixture);
    sink.on_result = Some(Box::new(move || token.terminal()));
    let started = kordlet_proc::continuous_us();
    let result = run(&fixture.command(Duration::from_secs(60)), &mut sink, &cancel).unwrap();
    let elapsed = seconds(kordlet_proc::continuous_us() - started);
    assert!((3.0..10.0).contains(&elapsed), "took {elapsed} s");
    assert!(!result.timed_out);
    // The leader was stopped, not exited: its result is the caller's to judge, never an exit code 0.
    assert_eq!(result.exit_code, None);
    let grandchild = sink.grandchild.expect("the grandchild was seen");
    assert!(wait_gone(&grandchild), "the background child survived");
}

#[test]
fn a_cancel_after_the_terminal_result_always_fails_and_stops_the_child() {
    let fixture = Fixture::new("hang-after-result");
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let mut sink = Watcher::new(&fixture);
    sink.on_result = Some(Box::new(move || {
        token.terminal();
        token.cancel();
    }));
    let err = run(&fixture.command(Duration::from_secs(60)), &mut sink, &cancel).unwrap_err();
    assert!(matches!(err, RunError::Cancelled { clean: true }), "{err:?}");
    assert!(wait_gone(&sink.grandchild.expect("seen")));
}

#[test]
fn a_deadline_always_fails_and_stops_the_whole_tree() {
    let fixture = Fixture::new("hang-without-result");
    let mut sink = Watcher::new(&fixture);
    let cancel = CancelToken::new();
    let watcher_fixture = &fixture;
    let started = kordlet_proc::continuous_us();
    let grandchild = std::thread::scope(|s| {
        let probe = s.spawn(|| wait_for_grandchild(watcher_fixture));
        let result = run(&fixture.command(Duration::from_millis(1500)), &mut sink, &cancel).unwrap();
        assert!(result.timed_out);
        assert!(!result.success());
        probe.join().unwrap()
    });
    let elapsed = seconds(kordlet_proc::continuous_us() - started);
    assert!(elapsed < 8.0, "took {elapsed} s");
    assert!(wait_gone(&grandchild), "the orphaned grandchild survived");
}

// ORPHAN-STOP-01: a sleeper started by an orphan of a tool's shell in a session of its own, after the shell exited,
// dies with the stop although its parent exited at once: the stop kills the groups recorded processes started.
#[cfg(unix)]
#[test]
fn an_orphan_in_its_own_session_and_what_it_starts_later_die_with_the_stop() {
    let fixture = Fixture::new("detach-relay");
    let relay = fixture.dir.path().join("relay");
    std::fs::create_dir_all(relay.join("late")).unwrap();
    std::fs::write(relay.join(ROLE_FILE), "relay").unwrap();
    std::fs::write(relay.join("late").join(ROLE_FILE), "late-spawner").unwrap();
    let mut sink = Watcher::new(&fixture);
    let cancel = CancelToken::new();
    let watcher_fixture = &fixture;
    let sleeper = std::thread::scope(|s| {
        let probe = s.spawn(|| wait_for_grandchild(watcher_fixture));
        let result = run(&fixture.command(Duration::from_secs(4)), &mut sink, &cancel).unwrap();
        assert!(result.timed_out);
        probe.join().unwrap()
    });
    assert!(wait_gone(&sleeper), "the orphan's late sleeper survived the stop");
}

#[test]
fn an_exited_cli_with_an_inherited_pipe_holder_is_cleaned_without_waiting_for_the_deadline() {
    let fixture = Fixture::new("orphan-holder-exit-0");
    let mut sink = Watcher::new(&fixture);
    let started = kordlet_proc::continuous_us();
    let result = run(
        &fixture.command(Duration::from_secs(60)),
        &mut sink,
        &CancelToken::new(),
    )
    .unwrap();
    let elapsed = seconds(kordlet_proc::continuous_us() - started);
    assert_eq!(result.exit_code, Some(0));
    assert!(result.success());
    assert!(elapsed < 10.0, "waited {elapsed} s for the pipe holder");
    assert!(wait_gone(&sink.grandchild.expect("seen")), "the pipe holder survived");
}

#[test]
fn a_nonzero_exit_before_cleanup_is_never_turned_into_success() {
    let fixture = Fixture::new("orphan-holder-exit-7");
    let mut sink = Watcher::new(&fixture);
    let result = run(
        &fixture.command(Duration::from_secs(60)),
        &mut sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert_eq!(result.exit_code, Some(7));
    assert!(!result.success());
    assert!(wait_gone(&sink.grandchild.expect("seen")));
}

#[test]
fn output_over_the_general_cap_kills_and_reports_truncation() {
    let fixture = Fixture::new("flood");
    let mut cmd = fixture.command(Duration::from_secs(60));
    cmd.caps = StreamCaps {
        line: 4096,
        general: 2 << 20,
        session: 256 << 20,
        long_lines: LongLines::Kill,
    };
    let mut sink = Watcher::new(&fixture);
    let started = kordlet_proc::continuous_us();
    let result = run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert!(result.stdout_truncated);
    assert!(!result.stderr_truncated);
    assert!(!result.success());
    assert!(seconds(kordlet_proc::continuous_us() - started) < 10.0);
}

#[test]
fn a_line_over_the_line_cap_kills_and_reports_truncation() {
    let fixture = Fixture::new("long-line");
    let mut sink = Watcher::new(&fixture);
    let started = kordlet_proc::continuous_us();
    let result = run(
        &fixture.command(Duration::from_secs(60)),
        &mut sink,
        &CancelToken::new(),
    )
    .unwrap();
    assert!(result.stdout_truncated);
    assert!(!result.timed_out);
    assert!(
        seconds(kordlet_proc::continuous_us() - started) < 10.0,
        "the overflow did not kill the child"
    );
}

#[cfg(unix)]
#[test]
fn a_detached_child_survives_in_its_own_session() {
    let fixture = Fixture::new("sleep");
    let detached = tree::spawn_detached_report(&fixture.command(Duration::from_secs(60))).unwrap();
    assert!(detached.outside_job);
    let pid = detached.pid;
    let mut id = None;
    for _ in 0..100 {
        id = tree::identity(pid);
        if id.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let id = id.expect("the detached child is running");
    let row = tree::process(pid).unwrap();
    // It leads its own group, not ours.
    assert_eq!(row.pgid, pid);
    assert!(tree::signal_identity(&id, 9).unwrap());
    assert!(wait_gone(&id));
}

/// On Windows a detached child leaves the caller's job when that job allows it, and otherwise still starts (inside
/// the job) instead of failing; either way it runs on its own.
#[cfg(windows)]
#[test]
fn a_detached_child_starts_whether_or_not_the_callers_job_allows_breakaway() {
    let fixture = Fixture::new("sleep");
    let detached = tree::spawn_detached_report(&fixture.command(Duration::from_secs(60))).unwrap();
    let mut id = None;
    for _ in 0..100 {
        id = tree::identity(detached.pid);
        if id.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let id = id.expect("the detached child is running");
    eprintln!("detached child outside the caller's job: {}", detached.outside_job);
    assert!(kordlet_proc::windows::terminate_process(detached.pid).unwrap());
    assert!(wait_gone(&id));
}

#[test]
fn a_stdin_feed_stays_open_after_the_prompt_and_closes_on_request() {
    let fixture = Fixture::new("echo-lines");
    let mut cmd = fixture.command(Duration::from_secs(60));
    let (stdin, writer) = StdinSpec::feed(b"prompt\n".to_vec());
    cmd.stdin = stdin;
    let mut sink = Watcher::new(&fixture);
    // Each answer triggers the next message, so the child provably reads them one by one from an open stdin.
    let replies = writer.clone();
    sink.on_line = Some(Box::new(move |line: &[u8]| {
        if line.starts_with(b"GOT prompt") {
            replies.write_line("{\"type\":\"user\"}").unwrap();
        } else if line.starts_with(b"GOT {\"type\":\"user\"}") {
            replies.write("control\n").unwrap();
        } else if line.starts_with(b"GOT control") {
            replies.close();
        }
    }));
    let result = run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert!(result.success(), "{result:?}");
    // The test harness of the child prints its own lines around the helper's.
    let out = String::from_utf8_lossy(&sink.stdout);
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("GOT ") || l.starts_with("STDIN-"))
        .collect();
    assert_eq!(
        lines,
        ["GOT prompt", "GOT {\"type\":\"user\"}", "GOT control", "STDIN-CLOSED"]
    );
    drop(sink);
    // The run is over: the writer cannot reach the child any more, and the feed cannot be used twice.
    assert!(matches!(
        run(&cmd, &mut kordlet_proc::run::NullSink, &CancelToken::new()),
        Err(RunError::Refused(_))
    ));
}

#[test]
fn a_session_skips_a_line_over_the_line_cap_and_counts_it() {
    let fixture = Fixture::new("long-line-then-more");
    let mut cmd = fixture.command(Duration::from_secs(60));
    cmd.caps = StreamCaps::SESSION;
    let mut sink = Watcher::new(&fixture);
    let result = run(&cmd, &mut sink, &CancelToken::new()).unwrap();
    assert!(result.success(), "{result:?}");
    let out = String::from_utf8_lossy(&sink.stdout);
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| *l == "before" || *l == "after" || l.starts_with("zz"))
        .collect();
    assert_eq!(lines, ["before", "after"]);
    assert_eq!(sink.skipped, vec![(Stream::Out, 3 * 1024 * 1024 + 1)]);
    // The skipped bytes still count toward the total.
    cmd.caps.general = 2 << 20;
    let fixture2 = Fixture::new("long-line-then-more");
    let mut cmd2 = fixture2.command(Duration::from_secs(60));
    cmd2.caps = cmd.caps;
    let mut sink = Watcher::new(&fixture2);
    let result = run(&cmd2, &mut sink, &CancelToken::new()).unwrap();
    assert!(result.stdout_truncated && !result.success(), "{result:?}");
}

/// v1's `test_missing_ownership_inspection_never_claims_successful_cleanup`: when the process table cannot be read,
/// ownership cannot be proven and the run never ends as a success.
#[cfg(unix)]
#[test]
fn an_unreadable_process_table_never_claims_a_clean_stop() {
    let fixture = Fixture::new("echo-stdin");
    let mut sink = Watcher::new(&fixture);
    let err = kordlet_proc::run::run_with_table(
        &fixture.command(Duration::from_secs(60)),
        &mut sink,
        &CancelToken::new(),
        || None,
    )
    .unwrap_err();
    match err {
        RunError::CleanupFailed { result } => assert_eq!(result.exit_code, Some(3)),
        other => panic!("{other:?}"),
    }

    let fixture = Fixture::new("sleep");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
        .current_dir(fixture.dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut spawned = tree::Spawned::start(command, kordlet_proc::WindowMode::Hidden)
        .unwrap()
        .with_table(|| None);
    let report = spawned.stop(Duration::ZERO);
    assert!(!report.clean);
    // The leader itself is gone even so; it is reaped normally.
    assert!(spawned.finish().unwrap().code().is_none());
}

#[test]
fn a_cancel_before_the_start_never_starts_the_command() {
    let fixture = Fixture::new("echo-stdin");
    let cancel = CancelToken::new();
    cancel.cancel();
    let err = run(
        &fixture.command(Duration::from_secs(60)),
        &mut kordlet_proc::run::NullSink,
        &cancel,
    )
    .unwrap_err();
    assert!(matches!(err, RunError::Cancelled { clean: true }), "{err:?}");
}

#[cfg(windows)]
#[test]
fn a_cmd_shim_is_refused_before_anything_starts() {
    let cmd = BoundedCommand::new(["tool.cmd", "--version"], ".", Duration::from_secs(5));
    let err = run(&cmd, &mut kordlet_proc::run::NullSink, &CancelToken::new()).unwrap_err();
    assert!(matches!(err, RunError::Refused(_)), "{err:?}");
}

#[cfg(windows)]
#[test]
fn a_grandchild_started_first_thing_is_inside_the_job() {
    let fixture = Fixture::new("spawn-first");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "helper", "--nocapture", "--test-threads=1", "-q"])
        .current_dir(fixture.dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(kordlet_proc::windows::creation_flags(
            kordlet_proc::WindowMode::Hidden,
            false,
        ));
    }
    let mut spawned = tree::Spawned::start(command, kordlet_proc::WindowMode::Hidden).unwrap();
    assert!(spawned.job_contains(spawned.pid()).unwrap());
    let grandchild = wait_for_grandchild(&fixture);
    assert!(
        spawned.job_contains(grandchild.pid).unwrap(),
        "the grandchild escaped the job"
    );
    let report = spawned.stop(Duration::ZERO);
    assert!(report.clean);
    assert!(wait_gone(&grandchild));
}
