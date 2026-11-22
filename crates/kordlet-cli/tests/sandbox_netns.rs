//! SANDBOX-NETNS-01: on Linux `kordlet sandbox-exec` runs a loopback-only session with ports in a user and network
//! namespace of its own, where the node can make one. Landlock filters TCP by port only, so in the worker's namespace a
//! session reaches any host on its proxy's port; in its own it reaches its forwarded loopback ports, relayed to the
//! worker's loopback, and nothing else. A node that cannot make the namespace runs the session as before (these tests
//! then check that, and say why), and the forwarder never outlives the program.
#![cfg(target_os = "linux")]

use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use kordlet_proc::sandbox::profile::SandboxProfile;

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");

/// Writes the profile beside `dir`; `None` on a kernel without Landlock.
fn write(dir: &Path, profile: &SandboxProfile) -> Option<PathBuf> {
    if kordlet_proc::sandbox::exec::support(profile).is_err() {
        eprintln!("skipped: this kernel has no Landlock");
        return None;
    }
    let path = dir.join(format!("profile-{}.json", profile.loopback_ports.len()));
    std::fs::write(&path, profile.to_json()).unwrap();
    Some(path)
}

/// Whether this node can give a session its own namespace, as the helper itself says.
fn own_namespace() -> bool {
    let out = Command::new(BIN)
        .args(["sandbox-exec", "--netns-check"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    eprintln!("netns-check: {said}");
    assert!(said == "available" || said.starts_with("unavailable: "), "{said}");
    out.status.success()
}

/// Runs a Python script under the profile through the helper.
fn run(profile: &Path, script: &str) -> std::process::Output {
    Command::new(BIN)
        .args(["sandbox-exec", "--profile"])
        .arg(profile)
        .args(["--", "python3", "-I", "-c", script])
        .output()
        .unwrap()
}

/// Echo servers outside the sandbox on `127.0.0.1` (the proxy's stand-in) and on `127.0.0.2` (another host's), each
/// answering `<its name>:<what it got>`; answers their ports.
fn servers() -> (std::process::Child, u16, u16) {
    let script = "import socket, threading\n\
                  def serve(s, name):\n\
                  \x20   while True:\n\
                  \x20       c, _ = s.accept()\n\
                  \x20       data = b''\n\
                  \x20       while True:\n\
                  \x20           got = c.recv(4096)\n\
                  \x20           if not got: break\n\
                  \x20           data += got\n\
                  \x20       c.sendall(name + b':' + data); c.close()\n\
                  ports = []\n\
                  for addr, name in (('127.0.0.1', b'proxy'), ('127.0.0.2', b'elsewhere')):\n\
                  \x20   s = socket.socket(); s.bind((addr, 0)); s.listen()\n\
                  \x20   ports.append(s.getsockname()[1])\n\
                  \x20   threading.Thread(target=serve, args=(s, name), daemon=True).start()\n\
                  print(*ports, flush=True)\n\
                  threading.Event().wait(120)\n";
    let mut child = Command::new("python3")
        .args(["-I", "-c", script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ports: Vec<u16> = line.split_whitespace().map(|p| p.parse().unwrap()).collect();
    (child, ports[0], ports[1])
}

/// The script a session runs: its network namespace, its user, its interfaces, and what each address answers.
fn probe_script(proxy: u16, elsewhere: u16) -> String {
    format!(
        "import os, socket\n\
         def ask(addr, port):\n\
         \x20   try:\n\
         \x20       c = socket.create_connection((addr, port), timeout=5)\n\
         \x20       c.sendall(b'ping'); c.shutdown(socket.SHUT_WR)\n\
         \x20       data = b''\n\
         \x20       while True:\n\
         \x20           got = c.recv(4096)\n\
         \x20           if not got: break\n\
         \x20           data += got\n\
         \x20       return data.decode()\n\
         \x20   except OSError as e:\n\
         \x20       return 'refused'\n\
         print(os.readlink('/proc/self/ns/net'))\n\
         print(os.getuid())\n\
         print(','.join(sorted(n for _, n in socket.if_nameindex())))\n\
         print(ask('127.0.0.1', {proxy}))\n\
         print(ask('127.0.0.2', {elsewhere}))\n"
    )
}

#[test]
fn a_session_in_its_own_namespace_reaches_only_its_forwarded_ports() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (mut held, proxy, elsewhere) = servers();
    // The other host's port is opened as the proxy's is: Landlock alone lets the session reach it on any address.
    let profile = SandboxProfile::workspace_write(&ws, vec![])
        .with_loopback_port(proxy)
        .with_loopback_port(elsewhere);
    let Some(path) = write(dir.path(), &profile) else {
        let _ = held.kill();
        return;
    };
    let own = own_namespace();
    let out = run(&path, &probe_script(proxy, elsewhere));
    let _ = held.kill();
    let _ = held.wait();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 5, "{out:?}");
    let ours = std::fs::read_link("/proc/self/ns/net").unwrap();
    let uid = kordlet_proc::peer::current_uid();
    assert_eq!(lines[1], uid.to_string(), "the worker's user, mapped to itself");
    assert_eq!(
        lines[3], "proxy:ping",
        "the proxy's port answers through the forwarder: {out:?}"
    );
    if own {
        assert_ne!(lines[0], ours.to_string_lossy(), "a namespace of its own");
        assert_eq!(lines[2], "lo", "its only interface");
        assert_eq!(lines[4], "refused", "no other host on an opened port: {out:?}");
    } else {
        eprintln!("this node cannot make the namespace: the session ran as before, any host on its ports reachable");
        assert_eq!(lines[0], ours.to_string_lossy());
        assert_eq!(lines[4], "elsewhere:ping", "the gap the attestation reports");
    }
}

#[test]
fn a_profile_with_more_ports_than_the_cap_stays_in_the_workers_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let mut profile = SandboxProfile::workspace_write(&ws, vec![]);
    profile.loopback_ports = (40_000..40_000 + kordlet_proc::sandbox::linux::NETNS_MAX_PORTS as u16 + 1).collect();
    let Some(path) = write(dir.path(), &profile) else {
        return;
    };
    let out = run(&path, "import os; print(os.readlink('/proc/self/ns/net'))");
    assert!(out.status.success(), "{out:?}");
    let ours = std::fs::read_link("/proc/self/ns/net").unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), ours.to_string_lossy());
}

#[test]
fn the_forwarder_ends_with_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let (mut held, proxy, _) = servers();
    let profile = SandboxProfile::workspace_write(&ws, vec![]).with_loopback_port(proxy);
    let Some(path) = write(dir.path(), &profile) else {
        let _ = held.kill();
        return;
    };
    let out = run(&path, "raise SystemExit(3)");
    let _ = held.kill();
    let _ = held.wait();
    assert_eq!(out.status.code(), Some(3), "the program's exit code: {out:?}");
    // The forwarder is a fork of the helper: its command line names the profile file.
    let marker = path.to_string_lossy().to_string();
    let left: Vec<String> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().chars().all(|c| c.is_ascii_digit()))
        .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok().map(|c| (e, c)))
        .filter(|(_, c)| String::from_utf8_lossy(c).contains(&marker))
        .map(|(e, _)| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(left.is_empty(), "left running: {left:?}");
}
