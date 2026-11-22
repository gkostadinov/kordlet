//! SANDBOX-REVIEW-02: on Linux `kordlet sandbox-exec` runs the session's program below a reaper. A process the
//! program's tools orphan is reaped as soon as it ends, though the program itself never waits for it (Node's and
//! tokio's runtimes do not); the helper ends with the program's exit code, and passes on a signal it is sent. Before,
//! the program itself was the child subreaper and an orphan that ended stayed a zombie until the session ended.
#![cfg(target_os = "linux")]

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");

/// A workspace-write profile over `ws`, written beside it; `None` on a kernel without Landlock.
fn profile(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let profile = kordlet_proc::sandbox::profile::SandboxProfile::workspace_write(&ws, vec![]);
    if kordlet_proc::sandbox::exec::support(&profile).is_err() {
        eprintln!("skipped: this kernel has no Landlock");
        return None;
    }
    let path = dir.join("profile.json");
    std::fs::write(&path, profile.to_json()).unwrap();
    Some(path)
}

#[test]
fn an_orphan_of_the_sessions_tools_is_reaped_while_the_program_runs() {
    let dir = tempfile::tempdir().unwrap();
    let Some(profile) = profile(dir.path()) else {
        return;
    };
    // The program double-forks a grandchild that ends at once, never waits for it, and reads its state after a while:
    // a zombie (`Z`) when nothing reaps it, gone when the helper did.
    let script = "import os, time\n\
                  r, w = os.pipe()\n\
                  if os.fork() == 0:\n\
                  \x20   if os.fork() == 0:\n\
                  \x20       os.write(w, str(os.getpid()).encode()); os._exit(0)\n\
                  \x20   os._exit(0)\n\
                  os.wait()\n\
                  pid = int(os.read(r, 32))\n\
                  time.sleep(0.5)\n\
                  try:\n\
                  \x20   state = open(f'/proc/{pid}/stat').read().split(')')[1].split()[0]\n\
                  except FileNotFoundError:\n\
                  \x20   state = 'reaped'\n\
                  print(state, flush=True)\n\
                  raise SystemExit(7)\n";
    let out = Command::new(BIN)
        .args(["sandbox-exec", "--profile"])
        .arg(&profile)
        .args(["--", "python3", "-I", "-c", script])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "reaped", "{out:?}");
    assert_eq!(out.status.code(), Some(7), "the program's exit code: {out:?}");
}

#[test]
fn a_signal_sent_to_the_helper_reaches_the_program_and_the_helper_ends_by_it() {
    use std::os::unix::process::ExitStatusExt as _;
    let dir = tempfile::tempdir().unwrap();
    let Some(profile) = profile(dir.path()) else {
        return;
    };
    let mut child = Command::new(BIN)
        .args(["sandbox-exec", "--profile"])
        .arg(&profile)
        .args(["--", "sleep", "30"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(15), "{status:?}");
}

// SANDBOX-REVIEW-03 (MEDIUM): the program starts with every signal at its default action, as an exec of the helper
// left it: the helper's Rust runtime ignores `SIGPIPE`, which the program inherited, so a pipeline whose reader ended
// early ran on and reported "Broken pipe". Now the writer ends quietly, and a signal sent in the gap before the helper
// forwards it still reaches the program.
#[test]
fn the_program_starts_with_default_signal_actions() {
    let dir = tempfile::tempdir().unwrap();
    let Some(profile) = profile(dir.path()) else {
        return;
    };
    let out = Command::new(BIN)
        .args(["sandbox-exec", "--profile"])
        .arg(&profile)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "yes | head -n 1 >/dev/null; grep -E '^SigIgn|^SigBlk' /proc/self/status",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("Broken pipe"), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        assert!(
            line.ends_with("0000000000000000"),
            "nothing ignored or blocked: {stdout}"
        );
    }
}
