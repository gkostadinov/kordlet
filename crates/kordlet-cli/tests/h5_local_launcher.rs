//! Hub stage H5 end to end with the `kordlet` binary: a controller process holding a hub on a temporary share, the
//! local launcher rendered by `kordlet hub --launcher` and run as a session runs it. With the share renamed away
//! (as an unmount leaves it), verbs are still answered through `kordlet hub` in controller mode, the share's entry
//! point is never run and nothing is written on the machine or where the share was; an exclusive verb the controller
//! cannot serve yet fails closed. With the controller down too, every verb answers the channel's "unavailable".
//! With the share back and the controller down, a read reaches the share's entry point as before H5; once the
//! controller runs again, its mirror writes what it answered while the share was down.

#![cfg(unix)]

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");
const ADMIN_TOKEN: &str = "admin-token-of-the-launcher-test-0123456789";
const CHANNEL: &str = "example-v1";
const UNAVAILABLE_LINE: &str = "{\"error\": \"Agent channel unavailable after 20 seconds. Continue independent work; do not create a local queue.\"}\n";

/// The share's entry point stand-in: records that it ran, answers like a read.
const SHARE_ENTRY: &str = r#"#!/usr/bin/env python3
import json, os, sys
root = sys.argv[sys.argv.index("--root") + 1]
open(os.path.join(root, "entry-ran"), "a").write(" ".join(sys.argv[1:]) + "\n")
print(json.dumps({"served_by": "the share"}))
"#;

fn python() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn write_private(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Every entry under `dir`, relative to it.
fn listing(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            out.push(e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(base, &e.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

struct Site {
    dir: tempfile::TempDir,
}

impl Site {
    fn new() -> Site {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir(p.join("keys")).unwrap();
        write_private(&p.join("keys/admin.key"), &format!("{ADMIN_TOKEN}\n"));
        std::fs::write(
            p.join("kordlet.toml"),
            "schema = 1\n[server]\nhost = \"127.0.0.1\"\nport = 0\ndata_dir = \"data\"\n\
             [secrets]\nadmin_token_file = \"keys/admin.key\"\n[limits]\ndisk_floor_mib = 0\n",
        )
        .unwrap();
        // The share.
        let root = p.join("mount/hub");
        for d in ["registry", "tasks", "messages", "acks", "resources", "bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("channel.json"),
            format!("{{\"channel_id\": \"{CHANNEL}\"}}\n"),
        )
        .unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Example hub protocol\n").unwrap();
        std::fs::write(root.join("machines.json"), "{\"m1\": {\"hostname\": \"host-m1\"}}\n").unwrap();
        std::fs::write(root.join("bin/agent_hub.py"), SHARE_ENTRY).unwrap();
        // The controller's explicit hub configuration: it holds the hub.
        std::fs::write(
            p.join("controller-hub.toml"),
            format!(
                "root = \"{}\"\nchannel_id = \"{CHANNEL}\"\nauthority = true\nstate_dir = \"{}\"\n",
                root.display(),
                p.join("hub-state").display()
            ),
        )
        .unwrap();
        // The machine: the rendered launcher beside its unchanged configuration.
        std::fs::write(
            p.join("launcher.toml"),
            format!(
                "kordlet = \"{BIN}\"\nhub_config = \"{}\"\n",
                p.join("client-hub.toml").display()
            ),
        )
        .unwrap();
        let rendered = Command::new(BIN)
            .args(["hub", "--launcher"])
            .arg(p.join("launcher.toml"))
            .output()
            .unwrap();
        assert!(
            rendered.status.success(),
            "{}",
            String::from_utf8_lossy(&rendered.stderr)
        );
        let codex = p.join("home/.codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(codex.join("agent-hub.py"), &rendered.stdout).unwrap();
        std::fs::write(
            codex.join("agent-hub-config.json"),
            serde_json::json!({"machine": "m1", "transport": "filesystem", "root": root.to_string_lossy()}).to_string(),
        )
        .unwrap();
        Site { dir }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn root(&self) -> PathBuf {
        self.path("mount/hub")
    }

    /// Points this machine's `kordlet hub` at the controller.
    fn client_config(&self, port: u16) {
        std::fs::write(
            self.path("client-hub.toml"),
            format!(
                "controller_url = \"http://127.0.0.1:{port}\"\ntoken_file = \"{}\"\nchannel_id = \"{CHANNEL}\"\n",
                self.path("keys/admin.key").display()
            ),
        )
        .unwrap();
    }

    /// Runs the launcher as a session does: `(code, stdout, stderr)`.
    fn hub(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new("python3")
            .arg(self.path("home/.codex/agent-hub.py"))
            .args(args)
            .env("HOME", self.path("home"))
            .env_remove("KORDLET_HUB_BACKEND")
            .env_remove("KORDLET_HUB_CONFIG")
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
    }

    fn ok(&self, args: &[&str]) -> serde_json::Value {
        let (code, out, err) = self.hub(args);
        assert_eq!(code, 0, "{args:?}: {err}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    fn entry_ran(&self) -> bool {
        self.root().join("entry-ran").exists()
    }
}

/// A controller process that is killed when dropped.
struct Controller {
    child: Child,
    port: u16,
}

impl Controller {
    fn start(site: &Site) -> Controller {
        let log = File::create(site.path("controller.log")).unwrap();
        let mut child = Command::new(BIN)
            .args(["controller", "--config"])
            .arg(site.path("kordlet.toml"))
            .env("KORDLET_HUB_CONFIG", site.path("controller-hub.toml"))
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            let _ = tx.send(lines.next());
            for _ in lines {}
        });
        let line = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Some(Ok(line))) => line,
            other => {
                let _ = child.kill();
                let log = std::fs::read_to_string(site.path("controller.log")).unwrap_or_default();
                panic!("the controller printed no address ({other:?}): {log}");
            }
        };
        let port = line
            .rsplit(':')
            .next()
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or_else(|| panic!("no port in {line:?}"));
        site.client_config(port);
        Controller { child, port }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for: {what}");
}

#[test]
fn h5_the_local_launcher_keeps_the_hub_answering_through_the_controller_while_the_share_is_down() {
    if !python() {
        eprintln!("skipped: python3 not available");
        return;
    }
    let site = Site::new();
    let controller = Controller::start(&site);
    assert_ne!(controller.port, 0);

    // The share up: verbs reach the controller, never the share's entry point.
    site.ok(&["register", "--agent", "a1", "--tool", "codex"]);
    eventually("the first sync pass read the share", Duration::from_secs(30), || {
        site.hub(&["protocol"]).0 == 0
    });
    assert!(!site.entry_ran());

    // The share goes away.
    std::fs::rename(site.path("mount"), site.path("away")).unwrap();
    let home = listing(&site.path("home"));
    assert!(site.hub(&["protocol"]).1.contains("Example hub protocol"));
    site.ok(&["register", "--agent", "b2", "--tool", "claude"]);
    let sent = site.ok(&[
        "send",
        "--agent",
        "a1",
        "--to",
        "b2",
        "--text",
        "while the share is down",
    ]);
    let inbox = site.ok(&["inbox", "--agent", "b2"]);
    assert_eq!(inbox[0]["id"], sent["id"]);
    let task = site.ok(&[
        "task-create",
        "--agent",
        "a1",
        "--title",
        "offline",
        "--project",
        "demo",
        "--authorization",
        "owner",
    ]);
    let tasks = site.ok(&["tasks"]);
    assert_eq!(tasks[0]["id"], task["id"]);
    assert_eq!(site.ok(&["agents"]).as_array().map(Vec::len), Some(2));
    // An exclusive verb the controller does not serve yet (here: the cutover's grace period) fails closed.
    let claim = site.hub(&["claim", "--agent", "b2", "--task", task["id"].as_str().unwrap()]);
    assert_eq!((claim.0, claim.1.as_str(), claim.2.as_str()), (3, "", UNAVAILABLE_LINE));
    assert!(!site.root().exists(), "nothing was written where the share was");
    assert_eq!(listing(&site.path("home")), home, "nothing was written on the machine");

    // The controller down too: every verb answers the channel's "unavailable", and nothing is queued.
    drop(controller);
    for verb in [
        &["tasks"][..],
        &["send", "--agent", "a1", "--to", "all", "--text", "x"],
        &["claim"],
    ] {
        assert_eq!(
            site.hub(verb),
            (3, String::new(), UNAVAILABLE_LINE.to_string()),
            "{verb:?}"
        );
    }
    assert!(!site.root().exists());
    assert_eq!(listing(&site.path("home")), home);

    // The share back, the controller still down: a read reaches the share's entry point, as before H5.
    std::fs::rename(site.path("away"), site.path("mount")).unwrap();
    assert_eq!(site.ok(&["tasks"])["served_by"], "the share");
    assert!(site.entry_ran());
    assert_eq!(site.hub(&["claim"]).0, 3, "an exclusive verb never reaches it");

    // The controller back: its mirror writes what it answered while the share was down.
    let _controller = Controller::start(&site);
    site.ok(&["heartbeat", "--agent", "a1"]);
    eventually("the mirror caught up", Duration::from_secs(30), || {
        site.root().join("registry/b2.json").is_file()
            && site
                .root()
                .join("messages")
                .join(format!("{}.json", sent["id"].as_str().unwrap()))
                .is_file()
            && site
                .root()
                .join("tasks")
                .join(task["id"].as_str().unwrap())
                .join("task.json")
                .is_file()
    });
}
