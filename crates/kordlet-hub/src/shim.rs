//! The shared hub entry point, staged by machine (`ARCHITECTURE.md` 9.6, `BUILD_PLAN` P9-03). A frozen safety
//! surface.
//!
//! Every machine's launcher runs `bin/agent_hub.py` on the share. [`render`] produces the standard-library Python
//! file that replaces it, from `packaging/hub/agent_hub_shim.py.in`; the original stays beside it as
//! `agent_hub_legacy.py`, and restoring the one file rolls every machine back.
//!
//! * A `--machine` not on the enable list runs the legacy code unchanged, in the same interpreter and under the
//!   same file name, so with an empty list the shim is a byte-for-byte pass-through.
//! * For an enabled machine, `kordlet hub` runs when it is present and healthy, told the mode of the verb's class
//!   (`read`, `append`, `exclusive`: `file` or `controller`) in `KORDLET_HUB_BACKEND`.
//! * `controller` mode can be set only when every machine id is on the enable list. In it, an exclusive verb
//!   (`claim`, `task-update`, `complete`, `release`, `resource-acquire`, `resource-release`) never falls back to the
//!   legacy code when `kordlet hub` is absent or unhealthy: it exits 3 with the standard "unavailable" message and
//!   creates nothing, because a legacy claim or lock would be made behind the controller's back. Other verbs fall
//!   back to the legacy code, which writes hub-v1 files the controller imports later.
//!
//! Installing the shim on the share is the owner's H2 go-ahead; nothing here installs anything.

use crate::fs::layout::{Json, identifier, obj, s};

/// The template of the shim.
pub const TEMPLATE: &str = include_str!("../../../packaging/hub/agent_hub_shim.py.in");

/// Where a verb class is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The Rust file backend over the hub-v1 tree.
    File,
    /// The controller's hub service.
    Controller,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::File => "file",
            Mode::Controller => "controller",
        }
    }
}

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
    let enabled = Json::Arr(c.enabled.iter().map(|m| s(m)).collect()).compact_ascii();
    let modes = obj(vec![
        ("read", s(c.read.as_str())),
        ("append", s(c.append.as_str())),
        ("exclusive", s(c.exclusive.as_str())),
    ])
    .compact_ascii();
    let kordlet = s(&c.kordlet).compact_ascii();
    Ok(TEMPLATE
        .replace("@ENABLED@", &enabled)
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

    /// A stand-in for the legacy CLI: prints what it was given, writes a marker into `--root`, and exits 5 on `fail`.
    const LEGACY: &str = r#"#!/usr/bin/env python3
"""Legacy stand-in."""
import json, os, sys
root = sys.argv[sys.argv.index("--root") + 1]
open(os.path.join(root, "legacy-ran"), "a").write(" ".join(sys.argv[1:]) + "\n")
print(json.dumps({"prog": os.path.basename(sys.argv[0]), "args": sys.argv[1:]}, indent=2))
print("legacy stderr", file=sys.stderr)
sys.exit(5 if "fail" in sys.argv else 0)
"#;

    /// A stand-in for `kordlet`: healthy on `--version`, prints its arguments and backend otherwise.
    const KORDLET: &str = r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:] == ["--version"]:
    sys.exit(0)
print(json.dumps({"kordlet": sys.argv[1:], "backend": os.environ.get("KORDLET_HUB_BACKEND")}))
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

    fn call(script: &Path, machine: &str, args: &[&str]) -> (i32, String, String) {
        let root = script.parent().unwrap().parent().unwrap().join("root");
        let out = Command::new("python3")
            .arg(script)
            .args(["--root", &root.to_string_lossy(), "--machine", machine])
            .args(args)
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).replace(&*root.to_string_lossy(), "<root>");
        (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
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

    #[test]
    fn with_an_empty_enable_list_the_shim_is_a_byte_for_byte_pass_through() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let original = install(&tmp.path().join("a"), None);
        let kordlet = tmp.path().join("kordlet");
        executable(&kordlet, KORDLET);
        let shim = install(
            &tmp.path().join("b"),
            Some(&config(&[], (Mode::File, Mode::File, Mode::File), &kordlet)),
        );
        for args in [
            &["claim", "--agent", "a1", "--task", "t"][..],
            &["send", "fail"],
            &["protocol"],
        ] {
            assert_eq!(call(&shim, "m1", args), call(&original, "m1", args), "{args:?}");
        }
    }

    #[test]
    fn an_enabled_machine_uses_kordlet_with_the_mode_of_the_verb_class_and_others_stay_on_legacy() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let kordlet = tmp.path().join("kordlet");
        executable(&kordlet, KORDLET);
        let shim = install(
            &tmp.path().join("b"),
            Some(&config(&["m1"], (Mode::File, Mode::File, Mode::File), &kordlet)),
        );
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
    }

    #[test]
    fn controller_mode_needs_every_machine_and_never_falls_back_for_an_exclusive_verb() {
        if !python() {
            eprintln!("skipped: python3 not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("no-kordlet-here");
        let controller = (Mode::Controller, Mode::Controller, Mode::Controller);
        assert_eq!(
            render(&config(&["m1"], controller, &gone)),
            Err(ShimError::NotAllEnabled("m2".into())),
            "one machine missing from the enable list"
        );
        assert_eq!(
            render(&config(&["m1", "m2"], controller, Path::new("kordlet"))),
            Err(ShimError::KordletPath)
        );
        let shim = install(&tmp.path().join("b"), Some(&config(&["m1", "m2"], controller, &gone)));
        let root = tmp.path().join("b/root");
        let (code, _, err) = call(&shim, "m1", &["claim", "--agent", "a1", "--task", "t"]);
        assert_eq!(code, 3);
        assert!(err.contains("Agent channel unavailable after 20 seconds"), "{err}");
        assert!(!root.join("legacy-ran").exists(), "nothing was created on the share");
        // An append-only verb falls back to the legacy files, which the controller imports later.
        let (code, out, _) = call(&shim, "m1", &["send", "--agent", "a1", "--to", "all", "--text", "x"]);
        assert_eq!(code, 0, "{out}");
        assert!(root.join("legacy-ran").is_file());
    }
}
