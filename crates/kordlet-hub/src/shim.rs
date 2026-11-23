//! The shared hub entry point, staged by machine (`ARCHITECTURE.md` 9.6, `BUILD_PLAN` P9-03). A frozen safety
//! surface.
//!
//! Every machine's launcher runs `bin/agent_hub.py` on the share. [`render`] produces the standard-library Python
//! file that replaces it, from `packaging/hub/agent_hub_shim.py.in`; the original stays beside it as
//! `agent_hub_legacy.py`, and restoring the one file rolls every machine back.
//!
//! * A `--machine` not on the enable list runs the legacy code unchanged, in the same interpreter and under the
//!   same file name, so with an empty list the shim passes stdout, stderr, the exit status and argparse's program
//!   name through unchanged (an uncaught exception's traceback shows the shim's frames).
//! * The shim reads `--root`, `--machine` and the verb as argparse does: unique prefixes, `--opt=value`, the last
//!   `--machine` wins. It carries the list of every machine id.
//! * For an enabled machine each verb class (`read`, `append`, `exclusive`) has a mode: `legacy` runs the original
//!   code (stage H2 keeps writes there), `file` or `controller` runs `kordlet hub` as a child process, told the mode
//!   in `KORDLET_HUB_BACKEND`. When `kordlet hub` is absent, unhealthy, or exits 75 (it did nothing: the controller
//!   cannot be reached), a read or append verb runs the original code, whose hub-v1 files the controller imports
//!   later.
//! * `controller` mode can be set only with every machine on the enable list and with exclusive verbs in controller
//!   mode. In it an exclusive verb (`claim`, `task-update`, `complete`, `release`, `resource-acquire`,
//!   `resource-release`) never falls back: it exits 3 with the standard "unavailable" message and creates nothing,
//!   because a legacy claim or lock would be made behind the controller's back; and anything the shim cannot
//!   classify for certain (an unknown verb, an unknown machine id, options it cannot read) is treated as exclusive.
//!
//! Installing the shim on the share is the owner's H2 go-ahead; nothing here installs anything.
//!
//! **The local launcher (stage H5).** The shim lives on the share, so with the share down no machine can start a
//! verb although the controller could answer it. [`render_launcher`] produces the standard-library Python file that
//! replaces each machine's local launcher, from `packaging/hub/agent_hub_launcher.py.in`. It reads the machine's
//! existing `agent-hub-config.json` unchanged and sends every verb first to `kordlet hub` in controller mode, on the
//! machine itself or on its ssh gateway. Only when that call did nothing (exit 75, or kordlet cannot be started: on the
//! gateway, the remote shell's 127 or 126 for a kordlet missing or not executable there) does
//! a read or append verb run the share's entry point, and only when the share is reachable (its entry point and its
//! channel marker are files, probed in a child process so a hung mount cannot hang the caller); an exclusive verb,
//! or one the launcher cannot classify, exits 3. Any other answer is the answer. The whole call keeps the 20-second
//! bound and its exact message, the private `transcripts` verb is passed through as before, and the launcher writes
//! nothing anywhere, so no verb can leave a local substitute queue. Installing it is the owner's step.

use crate::fs::layout::{Json, identifier, obj, s};

/// The template of the shim.
pub const TEMPLATE: &str = include_str!("../../../packaging/hub/agent_hub_shim.py.in");

/// The template of the local launcher.
pub const LAUNCHER_TEMPLATE: &str = include_str!("../../../packaging/hub/agent_hub_launcher.py.in");

/// Where the local launcher runs `kordlet hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// On the machine itself.
    Local,
    /// On the ssh gateway named in the machine's `agent-hub-config.json`.
    Gateway,
}

/// What a rendered local launcher does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherConfig {
    /// The absolute path of `kordlet` where it runs (on the gateway for [`Via::Gateway`]).
    pub kordlet: String,
    pub via: Via,
    /// The hub configuration that `kordlet hub` reads there (`KORDLET_HUB_CONFIG`); its default when `None`.
    pub hub_config: Option<String>,
    /// The whole-call bound in seconds: 20, the sessions' bound; shorter only for rehearsals.
    pub bound_s: u64,
}

/// Why a launcher was not rendered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LauncherError {
    #[error("kordlet must be an absolute path without quotes")]
    KordletPath,
    #[error("hub_config must be an absolute path without quotes")]
    HubConfigPath,
    #[error("the bound is 1 to 20 seconds")]
    Bound,
}

fn plain_absolute(path: &str) -> bool {
    let absolute = path.starts_with('/') || path.get(1..3) == Some(":\\");
    absolute && !path.contains(['\'', '"', '\n', '\r', '\0'])
}

/// Renders the local launcher.
pub fn render_launcher(c: &LauncherConfig) -> Result<String, LauncherError> {
    if !plain_absolute(&c.kordlet) {
        return Err(LauncherError::KordletPath);
    }
    if c.hub_config.as_deref().is_some_and(|p| !plain_absolute(p)) {
        return Err(LauncherError::HubConfigPath);
    }
    if !(1..=crate::cli::BOUND.as_secs()).contains(&c.bound_s) {
        return Err(LauncherError::Bound);
    }
    let via = match c.via {
        Via::Local => "local",
        Via::Gateway => "gateway",
    };
    let hub_config = c.hub_config.as_deref().map_or(Json::Null, s);
    Ok(LAUNCHER_TEMPLATE
        .replace("@KORDLET@", &s(&c.kordlet).compact_ascii())
        .replace("@VIA@", &s(via).compact_ascii())
        .replace("@HUB_CONFIG@", &hub_config.compact_ascii())
        .replace("@BOUND@", &c.bound_s.to_string()))
}

/// Where a verb class is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The original code (stage H2 keeps writes there).
    Legacy,
    /// The Rust file backend over the hub-v1 tree.
    File,
    /// The controller's hub service.
    Controller,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Legacy => "legacy",
            Mode::File => "file",
            Mode::Controller => "controller",
        }
    }
}

/// The exit code with which `kordlet hub` says it did nothing (the controller cannot be reached).
pub const NOTHING_DONE: i32 = 75;

/// What a rendered shim does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimConfig {
    /// The `--machine` ids that use `kordlet hub`.
    pub enabled: Vec<String>,
    /// Every machine id of the hub.
    pub machines: Vec<String>,
    pub read: Mode,
    pub append: Mode,
    pub exclusive: Mode,
    /// The absolute path of `kordlet` on the machines that run the shim.
    pub kordlet: String,
}

/// Why a shim was not rendered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShimError {
    #[error("controller mode needs every machine on the enable list; missing: {0}")]
    NotAllEnabled(String),
    #[error("controller mode for any class needs exclusive verbs in controller mode too")]
    ExclusiveNotController,
    #[error("{0} is not a machine id")]
    BadMachine(String),
    #[error("kordlet must be an absolute path without quotes")]
    KordletPath,
}

/// Renders the shim.
pub fn render(c: &ShimConfig) -> Result<String, ShimError> {
    for m in c.enabled.iter().chain(&c.machines) {
        identifier(m).map_err(|_| ShimError::BadMachine(m.clone()))?;
    }
    let absolute = c.kordlet.starts_with('/') || c.kordlet.get(1..3) == Some(":\\");
    if !absolute || c.kordlet.contains(['\'', '"', '\n', '\r']) {
        return Err(ShimError::KordletPath);
    }
    let controller = [c.read, c.append, c.exclusive].contains(&Mode::Controller);
    let missing: Vec<&str> = c
        .machines
        .iter()
        .filter(|m| !c.enabled.contains(m))
        .map(String::as_str)
        .collect();
    if controller && (!missing.is_empty() || c.machines.is_empty()) {
        return Err(ShimError::NotAllEnabled(missing.join(", ")));
    }
    if controller && c.exclusive != Mode::Controller {
        return Err(ShimError::ExclusiveNotController);
    }
    let enabled = Json::Arr(c.enabled.iter().map(|m| s(m)).collect()).compact_ascii();
    let machines = Json::Arr(c.machines.iter().map(|m| s(m)).collect()).compact_ascii();
    let modes = obj(vec![
        ("read", s(c.read.as_str())),
        ("append", s(c.append.as_str())),
        ("exclusive", s(c.exclusive.as_str())),
    ])
    .compact_ascii();
    let kordlet = s(&c.kordlet).compact_ascii();
    Ok(TEMPLATE
        .replace("@ENABLED@", &enabled)
        .replace("@MACHINES@", &machines)
        .replace("@MODES@", &modes)
        .replace("@KORDLET@", &kordlet))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;

    /// A stand-in for the legacy CLI with argparse: prints what it parsed, writes a marker into `--root`, exits 5 on
    /// `fail`.
    const LEGACY: &str = r#"#!/usr/bin/env python3
"""Legacy stand-in."""
import argparse, json, os, sys
p = argparse.ArgumentParser()
p.add_argument("--root", required=True)
p.add_argument("--machine", required=True)
p.add_argument("verb")
p.add_argument("rest", nargs=argparse.REMAINDER)
a = p.parse_args()
open(os.path.join(a.root, "legacy-ran"), "a").write(a.verb + "\n")
print(json.dumps({"prog": os.path.basename(sys.argv[0]), "machine": a.machine, "verb": a.verb}, indent=2))
print("legacy stderr", file=sys.stderr)
sys.exit(5 if "fail" in a.rest else 0)
"#;

    /// A stand-in for `kordlet`: healthy on `--version`; `hub` prints its arguments and backend and exits with
    /// `KORDLET_TEST_EXIT` (75 means it did nothing).
    const KORDLET: &str = r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:] == ["--version"]:
    sys.exit(0)
print(json.dumps({"kordlet": sys.argv[1:], "backend": os.environ.get("KORDLET_HUB_BACKEND")}))
sys.exit(int(os.environ.get("KORDLET_TEST_EXIT", "0")))
"#;

    fn python() -> bool {
        Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A share `bin/` with the shim (or, without a config, the legacy script itself) as `agent_hub.py`.
    fn install(dir: &Path, shim: Option<&ShimConfig>) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.join("root")).unwrap();
        match shim {
            Some(c) => {
                std::fs::write(bin.join("agent_hub.py"), render(c).unwrap()).unwrap();
                std::fs::write(bin.join("agent_hub_legacy.py"), LEGACY).unwrap();
            }
            None => std::fs::write(bin.join("agent_hub.py"), LEGACY).unwrap(),
        }
        bin.join("agent_hub.py")
    }

    /// Runs the script with raw arguments (`<root>` is replaced by the share's root); `(code, stdout, stderr)`.
    fn raw(script: &Path, args: &[&str], exit: i32) -> (i32, String, String) {
        let root = script.parent().unwrap().parent().unwrap().join("root");
        let r = root.to_string_lossy().into_owned();
        let args: Vec<String> = args.iter().map(|a| a.replace("<root>", &r)).collect();
        let out = Command::new("python3")
            .arg(script)
            .args(&args)
            .env("KORDLET_TEST_EXIT", exit.to_string())
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).replace(&r, "<root>");
        (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
    }

    fn call(script: &Path, machine: &str, args: &[&str]) -> (i32, String, String) {
        let mut all = vec!["--root", "<root>", "--machine", machine];
        all.extend_from_slice(args);
        raw(script, &all, 0)
    }

    fn ran(script: &Path) -> bool {
        script
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("root/legacy-ran")
            .exists()
    }

    fn config(enabled: &[&str], modes: (Mode, Mode, Mode), kordlet: &Path) -> ShimConfig {
        ShimConfig {
            enabled: enabled.iter().map(|s| s.to_string()).collect(),
            machines: vec!["m1".into(), "m2".into()],
            read: modes.0,
            append: modes.1,
            exclusive: modes.2,
            kordlet: kordlet.to_string_lossy().into_owned(),
        }
    }

    const FILE: (Mode, Mode, Mode) = (Mode::File, Mode::File, Mode::File);
    const CONTROLLER: (Mode, Mode, Mode) = (Mode::Controller, Mode::Controller, Mode::Controller);

    #[test]
    fn with_an_empty_enable_list_the_shim_passes_everything_through() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let original = install(&tmp.path().join("a"), None);
        let kordlet = tmp.path().join("kordlet");
        executable(&kordlet, KORDLET);
        let shim = install(&tmp.path().join("b"), Some(&config(&[], FILE, &kordlet)));
        for args in [
            &["--root", "<root>", "--machine", "m1", "claim", "--agent", "a1"][..],
            &["--root", "<root>", "--machine", "m1", "send", "fail"],
            &["--root", "<root>", "--machine", "m1"],
            &["--machine", "m1", "protocol"],
            &["--ro", "<root>", "--mach=m1", "tasks"],
        ] {
            assert_eq!(raw(&shim, args, 0), raw(&original, args, 0), "{args:?}");
        }
    }

    #[test]
    fn an_enabled_machine_uses_kordlet_by_class_and_legacy_mode_keeps_a_class_on_the_original() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let kordlet = tmp.path().join("kordlet");
        executable(&kordlet, KORDLET);
        let shim = install(&tmp.path().join("b"), Some(&config(&["m1"], FILE, &kordlet)));
        let (code, out, _) = call(&shim, "m1", &["claim", "--agent", "a1", "--task", "t"]);
        assert_eq!(code, 0);
        assert!(
            out.contains("\"kordlet\": [\"hub\", \"--root\"") && out.contains("\"backend\": \"file\""),
            "{out}"
        );
        let (_, out, _) = call(&shim, "m2", &["claim", "--agent", "a1", "--task", "t"]);
        assert!(
            out.contains("\"prog\": \"agent_hub.py\""),
            "a machine not enabled stays on legacy: {out}"
        );
        // Stage H2: reads through kordlet, writes on the original code.
        let h2 = install(
            &tmp.path().join("h2"),
            Some(&config(&["m1"], (Mode::File, Mode::Legacy, Mode::Legacy), &kordlet)),
        );
        assert!(call(&h2, "m1", &["tasks"]).1.contains("\"kordlet\""));
        assert!(
            call(&h2, "m1", &["claim", "--agent", "a1", "--task", "t"])
                .1
                .contains("\"prog\"")
        );
        // The last --machine wins, as in argparse.
        let (_, out, _) = raw(
            &shim,
            &["--root", "<root>", "--machine", "m2", "--machine=m1", "claim"],
            0,
        );
        assert!(out.contains("\"kordlet\""), "{out}");
    }

    #[test]
    fn controller_mode_needs_every_machine_and_never_lets_an_exclusive_verb_reach_legacy() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("no-kordlet-here");
        assert_eq!(
            render(&config(&["m1"], CONTROLLER, &gone)),
            Err(ShimError::NotAllEnabled("m2".into()))
        );
        assert_eq!(
            render(&config(
                &["m1", "m2"],
                (Mode::Controller, Mode::Controller, Mode::Legacy),
                &gone
            )),
            Err(ShimError::ExclusiveNotController)
        );
        assert_eq!(
            render(&config(&["m1", "m2"], CONTROLLER, Path::new("kordlet"))),
            Err(ShimError::KordletPath)
        );
        let shim = install(&tmp.path().join("b"), Some(&config(&["m1", "m2"], CONTROLLER, &gone)));
        // Every spelling argparse accepts, an unknown machine, and options the shim cannot read: none reach legacy.
        for args in [
            &[
                "--root",
                "<root>",
                "--machine",
                "m1",
                "claim",
                "--agent",
                "a1",
                "--task",
                "t",
            ][..],
            &[
                "--root",
                "<root>",
                "--mach",
                "m1",
                "resource-acquire",
                "--agent",
                "a1",
                "--resource",
                "r",
            ],
            &[
                "--machine",
                "bogus",
                "--machine",
                "m1",
                "--root",
                "<root>",
                "resource-acquire",
            ],
            &[
                "--machine",
                "m1",
                "--ro",
                "<root>",
                "claim",
                "--agent",
                "a1",
                "--task",
                "t",
            ],
            &[
                "--root",
                "<root>",
                "--machine",
                "m9",
                "claim",
                "--agent",
                "a1",
                "--task",
                "t",
            ],
            &["--root", "<root>", "--weird", "--machine", "m1", "claim"],
            &["--root", "<root>", "--machine", "m1", "task-delete"],
        ] {
            let (code, _, err) = raw(&shim, args, 0);
            assert_eq!(code, 3, "{args:?}: {err}");
            assert!(err.contains("Agent channel unavailable after 20 seconds"), "{err}");
            assert!(!ran(&shim), "{args:?} reached the legacy code");
        }
        // An append-only verb falls back to the legacy files, which the controller imports later.
        let (code, out, _) = call(&shim, "m1", &["send", "--agent", "a1", "--to", "all", "--text", "x"]);
        assert_eq!(code, 0, "{out}");
        assert!(ran(&shim));
    }

    #[test]
    fn when_kordlet_did_nothing_only_reads_and_appends_fall_back() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let kordlet = tmp.path().join("kordlet");
        executable(&kordlet, KORDLET);
        let shim = install(
            &tmp.path().join("b"),
            Some(&config(&["m1", "m2"], CONTROLLER, &kordlet)),
        );
        fn with<'a>(extra: &[&'a str]) -> Vec<&'a str> {
            let mut all = vec!["--root", "<root>", "--machine", "m1"];
            all.extend_from_slice(extra);
            all
        }
        let (code, _, err) = raw(&shim, &with(&["claim", "--agent", "a1", "--task", "t"]), NOTHING_DONE);
        assert_eq!(code, 3, "{err}");
        assert!(!ran(&shim));
        let (code, out, _) = raw(
            &shim,
            &with(&["send", "--agent", "a1", "--to", "all", "--text", "x"]),
            NOTHING_DONE,
        );
        assert_eq!(code, 0);
        assert!(out.contains("\"prog\"") && ran(&shim), "the append fell back: {out}");
        // Any other answer of kordlet is the answer: never a second attempt through the legacy code.
        std::fs::remove_file(tmp.path().join("b/root/legacy-ran")).unwrap();
        let (code, _, _) = raw(
            &shim,
            &with(&["send", "--agent", "a1", "--to", "all", "--text", "x"]),
            2,
        );
        assert_eq!(code, 2);
        assert!(!ran(&shim));
    }

    // The local launcher (stage H5).

    /// A stand-in for `kordlet` where the launcher runs it: prints its arguments and environment, sleeps
    /// `KORDLET_TEST_SLEEP` seconds, exits with `KORDLET_TEST_EXIT` (75 means it did nothing).
    const KORDLET_HUB: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
time.sleep(float(os.environ.get("KORDLET_TEST_SLEEP", "0")))
print(json.dumps({"kordlet": sys.argv[1:], "backend": os.environ.get("KORDLET_HUB_BACKEND"),
                  "config": os.environ.get("KORDLET_HUB_CONFIG")}))
print("kordlet stderr", file=sys.stderr)
sys.exit(int(os.environ.get("KORDLET_TEST_EXIT", "0")))
"#;

    /// A stand-in for `ssh`: runs the remote command with `sh` on this machine, or fails as an unreachable gateway
    /// does when `FAKE_SSH_DOWN` is set.
    const SSH: &str = r#"#!/usr/bin/env python3
import os, subprocess, sys
if os.environ.get("FAKE_SSH_DOWN"):
    print("ssh: connect to host gateway port 22: Connection refused", file=sys.stderr)
    sys.exit(255)
assert sys.argv[-2] == "gateway", sys.argv
sys.exit(subprocess.call(["/bin/sh", "-c", sys.argv[-1]]))
"#;

    const UNAVAILABLE_LINE: &str = "{\"error\": \"Agent channel unavailable after 20 seconds. Continue independent work; do not create a local queue.\"}\n";

    /// A machine (`home/.codex/agent-hub.py` and its configuration), a share (`share/hub` with the legacy stand-in as
    /// its entry point) and a `kordlet` stand-in.
    struct Machine {
        dir: tempfile::TempDir,
    }

    impl Machine {
        fn new(via: Via, transport: &str, bound_s: u64, kordlet: Option<&str>) -> Machine {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path();
            let root = p.join("share/hub");
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::write(root.join("bin/agent_hub.py"), LEGACY).unwrap();
            std::fs::write(root.join("channel.json"), "{\"channel_id\": \"example-v1\"}\n").unwrap();
            executable(&p.join("kordlet"), KORDLET_HUB);
            executable(&p.join("ssh"), SSH);
            let codex = p.join("home/.codex");
            std::fs::create_dir_all(&codex).unwrap();
            let kordlet = kordlet.map_or_else(|| p.join("kordlet").to_string_lossy().into_owned(), str::to_string);
            let launcher = render_launcher(&LauncherConfig {
                kordlet,
                via,
                hub_config: Some("/etc/example/hub.toml".into()),
                bound_s,
            })
            .unwrap();
            executable(&codex.join("agent-hub.py"), &launcher);
            let mut config = obj(vec![
                ("machine", s("m1")),
                ("transport", s(transport)),
                ("root", s(&root.to_string_lossy())),
            ]);
            if transport == "ssh"
                && let Some(o) = config.as_obj_mut()
            {
                o.set("gateway", s("gateway"));
                o.set("ssh", s(&p.join("ssh").to_string_lossy()));
            }
            std::fs::write(codex.join("agent-hub-config.json"), config.compact_ascii()).unwrap();
            Machine { dir }
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("share/hub")
        }

        /// Runs the launcher as a session does; `(code, stdout, stderr)` with the share's root shown as `<root>`.
        fn call(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
            let mut cmd = Command::new("python3");
            cmd.arg(self.dir.path().join("home/.codex/agent-hub.py"))
                .args(args)
                .env("HOME", self.dir.path().join("home"))
                .env_remove("KORDLET_HUB_BACKEND")
                .env_remove("KORDLET_HUB_CONFIG")
                .env_remove("FAKE_SSH_DOWN");
            for (k, v) in env {
                cmd.env(k, v);
            }
            let out = cmd.output().unwrap();
            let r = self.root().to_string_lossy().into_owned();
            let text = |b: &[u8]| String::from_utf8_lossy(b).replace(&r, "<root>");
            (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
        }

        fn legacy_ran(&self) -> bool {
            self.root().join("legacy-ran").exists()
        }

        fn forget_legacy(&self) {
            let _ = std::fs::remove_file(self.root().join("legacy-ran"));
        }

        /// Every entry of the machine's home, relative to it.
        fn home(&self) -> Vec<String> {
            fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
                for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    out.push(e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned());
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        walk(base, &e.path(), out);
                    }
                }
            }
            let mut out = Vec::new();
            let home = self.dir.path().join("home");
            walk(&home, &home, &mut out);
            out.sort();
            out
        }
    }

    const EXIT_75: &[(&str, &str)] = &[("KORDLET_TEST_EXIT", "75")];

    #[test]
    fn the_launcher_asks_the_controller_first_and_its_answer_is_the_answer() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let m = Machine::new(Via::Local, "filesystem", 20, None);
        let (code, out, err) = m.call(&["claim", "--agent", "a1", "--task", "t"], &[]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(
            out,
            "{\"kordlet\": [\"hub\", \"--root\", \"<root>\", \"--machine\", \"m1\", \"claim\", \"--agent\", \"a1\", \"--task\", \"t\"], \"backend\": \"controller\", \"config\": \"/etc/example/hub.toml\"}\n"
        );
        assert_eq!(err, "kordlet stderr\n");
        assert!(!m.legacy_ran());
        // No verb is `protocol`, as before.
        assert!(m.call(&[], &[]).1.contains("\"protocol\""));
        // A refusal, the channel's "unavailable" or a crash of kordlet is the answer: never a second try on the share.
        for exit in ["2", "3", "1"] {
            let (code, _, _) = m.call(
                &["send", "--agent", "a1", "--to", "all", "--text", "x"],
                &[("KORDLET_TEST_EXIT", exit)],
            );
            assert_eq!(code.to_string(), exit);
            assert!(!m.legacy_ran(), "exit {exit} reached the share");
        }
    }

    #[test]
    fn when_the_controller_path_did_nothing_only_reads_and_appends_reach_the_share_and_only_while_it_is_there() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let m = Machine::new(Via::Local, "filesystem", 20, None);
        let home = m.home();
        for verb in [&["tasks"][..], &["send", "--agent", "a1", "--to", "all", "--text", "x"]] {
            let (code, out, err) = m.call(verb, EXIT_75);
            assert_eq!(code, 0, "{err}");
            assert!(
                out.contains("\"prog\": \"agent_hub.py\"") && out.contains("\"machine\": \"m1\""),
                "{out}"
            );
            assert!(m.legacy_ran(), "{verb:?} ran the share's entry point");
            m.forget_legacy();
        }
        for verb in [
            &["claim", "--agent", "a1", "--task", "t"][..],
            &["resource-acquire"],
            &["task-delete"],
            &["--weird"],
        ] {
            let (code, out, err) = m.call(verb, EXIT_75);
            assert_eq!(
                (code, out.as_str(), err.as_str()),
                (3, "", UNAVAILABLE_LINE),
                "{verb:?}"
            );
            assert!(!m.legacy_ran(), "{verb:?} reached the share");
        }
        // kordlet absent on this machine is the same as kordlet having done nothing.
        let absent = Machine::new(Via::Local, "filesystem", 20, Some("/nonexistent/kordlet"));
        assert_eq!(absent.call(&["agents"], &[]).0, 0);
        assert!(absent.legacy_ran());
        assert_eq!(absent.call(&["release"], &[]).0, 3);

        // The share away (an unmount), then an empty mount point where it was: nothing reaches it or is made there.
        let away = m.dir.path().join("away");
        std::fs::rename(m.root(), &away).unwrap();
        for verb in [
            &["tasks"][..],
            &["send", "--agent", "a1", "--to", "all", "--text", "x"],
            &["claim"],
        ] {
            assert_eq!(
                m.call(verb, EXIT_75),
                (3, String::new(), UNAVAILABLE_LINE.to_string()),
                "{verb:?}"
            );
        }
        assert!(!m.root().exists(), "the share's root was not made again");
        std::fs::create_dir(m.root()).unwrap();
        assert_eq!(m.call(&["inbox", "--agent", "a1"], EXIT_75).0, 3);
        assert_eq!(
            std::fs::read_dir(m.root()).unwrap().count(),
            0,
            "the mount point is left empty"
        );
        // With the controller answering, the share being away changes nothing.
        assert_eq!(m.call(&["claim", "--agent", "a1", "--task", "t"], &[]).0, 0);
        assert_eq!(m.home(), home, "the launcher wrote nothing on the machine");
    }

    #[test]
    fn the_launcher_keeps_its_bound_and_never_waits_for_a_child_past_it() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let m = Machine::new(Via::Local, "filesystem", 2, None);
        let started = std::time::Instant::now();
        let (code, out, err) = m.call(&["tasks"], &[("KORDLET_TEST_SLEEP", "30")]);
        assert_eq!((code, out.as_str(), err.as_str()), (3, "", UNAVAILABLE_LINE));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        assert!(!m.legacy_ran(), "a call that ran out of time is not tried on the share");
    }

    #[test]
    fn the_transcripts_verb_goes_to_the_private_client_unchanged() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let m = Machine::new(Via::Local, "filesystem", 20, None);
        let support = m.dir.path().join("home/.codex/transcript-collector");
        std::fs::create_dir_all(&support).unwrap();
        std::fs::write(support.join("config.json"), "{\"python\": \"python3\"}").unwrap();
        std::fs::write(
            support.join("transcript_client.py"),
            "import json, sys\nprint(json.dumps(sys.argv[1:]))\nsys.exit(4)\n",
        )
        .unwrap();
        let (code, out, _) = m.call(&["transcripts", "list", "--limit", "25"], &[]);
        assert_eq!((code, out.as_str()), (4, "[\"list\", \"--limit\", \"25\"]\n"));
        assert!(!m.legacy_ran());
    }

    #[test]
    fn through_a_gateway_kordlet_and_the_share_are_reached_there() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let kordlet = dir.path().join("kordlet-on-the-gateway");
        executable(&kordlet, KORDLET_HUB);
        let m = Machine::new(Via::Gateway, "ssh", 20, Some(&kordlet.to_string_lossy()));
        let (code, out, err) = m.call(&["inbox", "--agent", "a 1"], &[]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("\"inbox\", \"--agent\", \"a 1\"]") && out.contains("\"backend\": \"controller\""),
            "the remote command keeps every argument whole: {out}"
        );
        assert!(out.contains("\"config\": \"/etc/example/hub.toml\""), "{out}");
        let (code, out, _) = m.call(&["tasks"], EXIT_75);
        assert_eq!(code, 0);
        assert!(out.contains("\"prog\": \"agent_hub.py\"") && m.legacy_ran(), "{out}");
        m.forget_legacy();
        assert_eq!(m.call(&["complete"], EXIT_75).0, 3);
        // The gateway down: the share is reached through it too.
        assert_eq!(
            m.call(&["tasks"], &[("FAKE_SSH_DOWN", "1")]),
            (3, String::new(), UNAVAILABLE_LINE.to_string())
        );
        // The share away on the gateway.
        std::fs::rename(m.root(), m.dir.path().join("away")).unwrap();
        assert_eq!(
            m.call(&["tasks"], EXIT_75),
            (3, String::new(), UNAVAILABLE_LINE.to_string())
        );
        assert!(!m.legacy_ran() && !m.root().exists());
    }

    // kordlet missing on the gateway (the remote `env` exits 127) or there but not executable (126) ran no verb: a read
    // or append verb then reaches the share once, as with kordlet absent on this machine, and an exclusive one exits 3;
    // the remote shell's 127 or 126 never comes back as the answer. kordlet itself never exits 127 or 126.
    #[cfg(unix)]
    #[test]
    fn kordlet_missing_or_broken_on_the_gateway_is_the_controller_path_doing_nothing() {
        use std::os::unix::fs::PermissionsExt;
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("kordlet-not-executable");
        std::fs::write(&broken, KORDLET_HUB).unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o644)).unwrap();
        let missing = dir.path().join("no-kordlet-here");
        for kordlet in [&missing, &broken] {
            let m = Machine::new(Via::Gateway, "ssh", 20, Some(&kordlet.to_string_lossy()));
            for verb in [&["tasks"][..], &["send", "--agent", "a1", "--to", "all", "--text", "x"]] {
                let (code, out, err) = m.call(verb, &[]);
                assert_eq!(code, 0, "{kordlet:?} {verb:?}: {err}");
                assert!(
                    out.contains("\"prog\": \"agent_hub.py\""),
                    "{kordlet:?} {verb:?}: {out}"
                );
                assert!(!out.contains("\"kordlet\""), "{out}");
                assert!(m.legacy_ran(), "{kordlet:?} {verb:?} reached the share");
                m.forget_legacy();
            }
            let (code, out, err) = m.call(&["claim", "--agent", "a1", "--task", "t"], &[]);
            assert_eq!(
                (code, out.as_str(), err.as_str()),
                (3, "", UNAVAILABLE_LINE),
                "{kordlet:?}"
            );
            assert!(
                !m.legacy_ran(),
                "{kordlet:?}: an exclusive verb never reaches the share"
            );
        }
    }

    #[test]
    fn a_launcher_that_breaks_a_rule_is_not_rendered() {
        let ok = LauncherConfig {
            kordlet: "/usr/local/bin/kordlet".into(),
            via: Via::Local,
            hub_config: None,
            bound_s: 20,
        };
        assert!(render_launcher(&ok).is_ok());
        assert!(
            render_launcher(&LauncherConfig {
                kordlet: "C:\\kordlet\\kordlet.exe".into(),
                ..ok.clone()
            })
            .is_ok()
        );
        for (bad, why) in [
            (
                LauncherConfig {
                    kordlet: "kordlet".into(),
                    ..ok.clone()
                },
                LauncherError::KordletPath,
            ),
            (
                LauncherConfig {
                    kordlet: "/k'".into(),
                    ..ok.clone()
                },
                LauncherError::KordletPath,
            ),
            (
                LauncherConfig {
                    hub_config: Some("hub.toml".into()),
                    ..ok.clone()
                },
                LauncherError::HubConfigPath,
            ),
            (
                LauncherConfig {
                    bound_s: 21,
                    ..ok.clone()
                },
                LauncherError::Bound,
            ),
            (
                LauncherConfig {
                    bound_s: 0,
                    ..ok.clone()
                },
                LauncherError::Bound,
            ),
        ] {
            assert_eq!(render_launcher(&bad), Err(why));
        }
    }
}
