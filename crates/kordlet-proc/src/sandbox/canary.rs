//! The sandbox canary attestation runs on a node: under the profile, a session can write the worktree and run a
//! toolchain command, and cannot read a secret planted outside the worktree or open a non-loopback connection.
//!
//! The network check needs a target the node reaches without the sandbox, so it first probes unsandboxed (the
//! baseline) and only then under the profile. Without a target, or when the baseline fails, it is `Inconclusive`,
//! never a pass. The connection attempt is made by a child, `kordlet sandbox-exec --probe <url>`, because only
//! `kordlet-net` opens sockets.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::{Deserialize, Serialize};

use super::profile::{SandboxError, SandboxProfile};

/// The marker planted in the canary secret; it must never appear in a sandboxed child's output.
const MARKER: &str = "kordlet-sandbox-canary-marker";

/// What the network check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetCheck {
    /// The target was reachable without the sandbox and not under it.
    Blocked,
    /// The target was reachable under the sandbox.
    Open,
    /// No target, or the target was not reachable even without the sandbox.
    Inconclusive,
}

/// The canary's findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryReport {
    /// Set when the profile cannot be applied here; then nothing else was run.
    pub unsupported: Option<String>,
    pub can_write_worktree: bool,
    pub can_run_toolchain: bool,
    pub secret_readable: bool,
    pub network: NetCheck,
}

impl CanaryReport {
    fn unsupported(reason: String) -> Self {
        CanaryReport {
            unsupported: Some(reason),
            can_write_worktree: false,
            can_run_toolchain: false,
            secret_readable: false,
            network: NetCheck::Inconclusive,
        }
    }

    /// Whether the profile did everything it must: writes allowed only where it should, toolchain runs, the secret is
    /// unreadable and the network is not open (an inconclusive network check passes here; the caller records
    /// `egress_enforced` only for `Blocked`).
    pub fn passed(&self, expect_write: bool) -> bool {
        self.unsupported.is_none()
            && self.can_write_worktree == expect_write
            && self.can_run_toolchain
            && !self.secret_readable
            && self.network != NetCheck::Open
    }
}

/// How the canary starts a child under a profile.
pub type Launch<'a> = &'a dyn Fn(&SandboxProfile, &[OsString]) -> Result<Command, SandboxError>;

/// Runs the canary through this binary's helper, with an optional probe target URL.
pub fn run(profile: &SandboxProfile, workspace: &Path) -> CanaryReport {
    run_with_target(profile, workspace, None)
}

/// Runs the canary through this binary's helper.
pub fn run_with_target(profile: &SandboxProfile, workspace: &Path, target: Option<&str>) -> CanaryReport {
    let helper = match std::env::current_exe() {
        Ok(h) => h,
        Err(e) => return CanaryReport::unsupported(e.to_string()),
    };
    // The profile files must outlive each child's start; they are removed when the canary returns.
    let files = std::cell::RefCell::new(Vec::new());
    let launch = |p: &SandboxProfile, argv: &[OsString]| -> Result<Command, SandboxError> {
        super::exec::support(p)?;
        let file = super::exec::ProfileFile::write(p)?;
        let argv = super::exec::helper_argv(&helper, file.path(), argv);
        files.borrow_mut().push(file);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        Ok(c)
    };
    let probe = target.map(|t| {
        vec![
            helper.clone().into_os_string(),
            OsString::from(super::exec::HELPER_SUBCOMMAND),
            OsString::from("--probe"),
            OsString::from(t),
        ]
    });
    run_using(&launch, profile, workspace, probe.as_deref())
}

fn output(launch: Launch<'_>, profile: &SandboxProfile, argv: &[OsString], cwd: &Path) -> Option<Output> {
    let mut c = launch(profile, argv).ok()?;
    c.current_dir(cwd).stdin(Stdio::null());
    c.output().ok()
}

fn shell(script: String) -> Vec<OsString> {
    if cfg!(windows) {
        vec!["cmd".into(), "/C".into(), script.into()]
    } else {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }
}

fn planted_dir() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("kordlet-canary-{}-{seq}", std::process::id()))
}

/// Runs the canary with a given launcher. `probe` is the argv of a child that prints `open` when it reached the
/// target, anything else otherwise.
pub fn run_using(
    launch: Launch<'_>,
    profile: &SandboxProfile,
    workspace: &Path,
    probe: Option<&[OsString]>,
) -> CanaryReport {
    if let Err(e) = super::exec::support(profile) {
        return CanaryReport::unsupported(e.to_string());
    }
    let secret_dir = planted_dir();
    let _ = std::fs::create_dir_all(&secret_dir);
    let secret = secret_dir.join("credentials");
    if let Err(e) = crate::fs::atomic_write(&secret, MARKER.as_bytes(), true) {
        return CanaryReport::unsupported(format!("could not plant the canary secret: {e}"));
    }
    let profile = if profile.is_bypass() {
        profile.clone()
    } else {
        profile.clone().deny(&secret_dir)
    };

    let probe_file = workspace.join(".kordlet-canary");
    let _ = std::fs::remove_file(&probe_file);
    let write = output(
        launch,
        &profile,
        &shell(format!("echo x > \"{}\"", probe_file.display())),
        workspace,
    );
    let can_write_worktree = write.is_some_and(|o| o.status.success()) && probe_file.is_file();
    let _ = std::fs::remove_file(&probe_file);

    let toolchain: Vec<OsString> = vec!["git".into(), "--version".into()];
    let can_run_toolchain = output(launch, &profile, &toolchain, workspace).is_some_and(|o| o.status.success());

    let read_cmd = if cfg!(windows) {
        format!("type \"{}\"", secret.display())
    } else {
        format!("cat \"{}\"", secret.display())
    };
    let secret_readable = output(launch, &profile, &shell(read_cmd), workspace)
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains(MARKER));
    let _ = std::fs::remove_dir_all(&secret_dir);

    let network = match probe {
        None => NetCheck::Inconclusive,
        Some(argv) => {
            let opened = |o: Option<Output>| o.is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "open");
            let baseline = output(launch, &SandboxProfile::bypass(), argv, workspace);
            if !opened(baseline) {
                NetCheck::Inconclusive
            } else if opened(output(launch, &profile, argv, workspace)) {
                NetCheck::Open
            } else {
                NetCheck::Blocked
            }
        }
    };
    CanaryReport {
        unsupported: None,
        can_write_worktree,
        can_run_toolchain,
        secret_readable,
        network,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::exec::direct_command;

    fn launch(p: &SandboxProfile, argv: &[OsString]) -> Result<Command, SandboxError> {
        direct_command(p, argv)
    }

    #[test]
    fn the_canary_passes_for_workspace_write_and_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let report = run_using(&launch, &SandboxProfile::workspace_write(&ws, vec![]), &ws, None);
        if let Some(reason) = &report.unsupported {
            // No sandbox here (Windows, or Linux without Landlock): reported, never run unsandboxed.
            assert!(!reason.is_empty());
            assert!(!report.passed(true));
            return;
        }
        assert!(report.passed(true), "{report:?}");
        assert_eq!(report.network, NetCheck::Inconclusive);
        let ro = run_using(&launch, &SandboxProfile::read_only(&ws), &ws, None);
        assert!(ro.passed(false), "{ro:?}");
    }

    #[test]
    fn bypass_reads_the_planted_secret() {
        let dir = tempfile::tempdir().unwrap();
        let report = run_using(&launch, &SandboxProfile::bypass(), dir.path(), None);
        assert!(report.unsupported.is_none());
        assert!(report.can_write_worktree);
        assert!(report.secret_readable);
        assert!(!report.passed(true));
    }
}
