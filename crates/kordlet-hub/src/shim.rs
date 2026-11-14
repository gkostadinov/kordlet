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

use crate::fs::layout::{Json, identifier, obj, s};

/// The template of the shim.
pub const TEMPLATE: &str = include_str!("../../../packaging/hub/agent_hub_shim.py.in");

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
}
