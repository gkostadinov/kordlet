//! The custody process (`kordlet fx`) serves only the parent that started it and named itself, and never outlives it
//! (P5-04): it refuses to start for another process, and exits once its parent has gone.

#![cfg(unix)]

use std::io::{BufRead as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");

/// An fx configuration with a `[custody]` table under `root`; answers its path and the control socket.
fn fx_config(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    for d in ["run", "spent", "store"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
        std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let key = kordlet_secrets::sign::Signer::from_seed(&[3; 32]).public_key().to_hex();
    let socket = root.join("run/fx.sock");
    let text = format!(
        "intent_dir = \"{r}/intents\"\nreceipts_dir = \"{r}/receipts\"\npermit_key = \"{key}\"\nepoch = 1\n\
         [custody]\nsocket = \"{s}\"\nspent_dir = \"{r}/spent\"\nstore_dir = \"{r}/store\"\nkey_slot = \"fx/lease-seal\"\n",
        r = root.display(),
        s = socket.display()
    );
    let path = root.join("fx.toml");
    std::fs::write(&path, text).unwrap();
    (path, socket)
}

fn short_dir() -> tempfile::TempDir {
    // A Unix socket path is short; the system temporary directory may be long.
    tempfile::Builder::new().prefix("kfx").tempdir_in("/tmp").unwrap()
}

// fx starts for no process but its own parent: not without one named, not for this test process named with another
// start time, and not for a process that is not its parent.
#[test]
fn fx_refuses_a_parent_that_is_not_its_own() {
    let dir = short_dir();
    let (config, socket) = fx_config(dir.path());
    let me = kordlet_proc::tree::current().unwrap();
    let run = |extra: &[String]| {
        Command::new(BIN)
            .args(["fx", "--config"])
            .arg(&config)
            .args(extra)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let none = run(&[]);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("parent"), "{none:?}");
    let named = |pid: u32, start: u64| {
        vec![
            "--parent-pid".into(),
            pid.to_string(),
            "--parent-start".into(),
            start.to_string(),
        ]
    };
    for (pid, start) in [(me.pid, me.start + 1), (1, 0)] {
        let out = run(&named(pid, start));
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("not the process named"),
            "{out:?}"
        );
    }
    assert!(!socket.exists(), "nothing was served");
}

// fx started by a shell that names itself serves its socket, and exits once that shell is killed: it does not
// linger as an orphan holding the socket.
#[test]
fn fx_exits_when_its_parent_dies() {
    let dir = short_dir();
    let (config, socket) = fx_config(dir.path());
    let mut shell = Command::new("/bin/sh")
        .args([
            "-c",
            "read start; \"$0\" fx --config \"$1\" --parent-pid $$ --parent-start \"$start\" & echo \"fx $!\"; wait",
        ])
        .arg(BIN)
        .arg(&config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let parent = kordlet_proc::tree::identity(shell.id()).unwrap();
    writeln!(shell.stdin.take().unwrap(), "{}", parent.start).unwrap();
    let mut lines = std::io::BufReader::new(shell.stdout.take().unwrap()).lines();
    let fx_pid: u32 = lines
        .next()
        .unwrap()
        .unwrap()
        .strip_prefix("fx ")
        .unwrap()
        .parse()
        .unwrap();
    let serving = lines.next().unwrap().unwrap();
    assert!(
        serving.contains("\"serving\"") && serving.contains("\"boot\""),
        "{serving}"
    );
    assert!(socket.exists());
    // fx learns of its parent's death from the kernel (the parent-death signal on Linux, a kqueue event on macOS): it
    // says which, and with either it has no look-every-second behind it (`watch_exit`'s `poll` is the only watch that
    // looks), so its exit after the parent is killed is the kernel's notice. The bound is loose for a loaded machine.
    let said: serde_json::Value = serde_json::from_str(&serving).unwrap();
    let watch = said["parent_watch"].as_str().unwrap_or_default().to_string();
    assert!(watch == "pdeathsig" || watch == "event", "{serving}");
    let fx = kordlet_proc::tree::identity(fx_pid).unwrap();
    shell.kill().unwrap();
    shell.wait().unwrap();
    let killed = Instant::now();
    let deadline = killed + Duration::from_secs(10);
    while kordlet_proc::tree::alive(&fx) {
        assert!(Instant::now() < deadline, "fx outlived its parent");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        killed.elapsed() < Duration::from_secs(2),
        "fx took {:?} to notice its parent's death: the kernel's notice did not reach it",
        killed.elapsed()
    );
}
