//! Isolation of the eval directory (`ARCHITECTURE.md` 7.4, P7-02). A frozen safety surface (F6).
//!
//! `attest` decides the level from a probe run as the worker identity: `OsUser` only when that probe fails to read
//! the eval directory; otherwise `SandboxOnly` (a user-level install where the directory is 0700 and denied by every
//! sandbox profile). [`prepare`] makes the directory private, and [`sandbox_denies`] is the profile rule every session
//! profile carries for it.

use std::path::{Path, PathBuf};

/// How well the eval directory is kept from sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    /// The directory belongs to its own OS user; a read as the worker user fails.
    OsUser,
    /// A user-level install: 0700, denied by every sandbox profile; a bypass session is not bound by it.
    SandboxOnly,
}

impl IsolationLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationLevel::OsUser => "os_user",
            IsolationLevel::SandboxOnly => "sandbox_only",
        }
    }
}

/// Tries to read a path as the worker identity.
pub trait ReadProbe {
    /// Whether the worker identity could read `path`; `None` when the probe could not run as that identity.
    fn worker_can_read(&self, path: &Path) -> Option<bool>;
}

/// The marker file the probe tries to read.
pub const PROBE_FILE: &str = ".isolation-probe";

/// Makes `dir` private to this user (0700) and plants the probe file; answers the probe path.
pub fn prepare(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let probe = dir.join(PROBE_FILE);
    if !probe.exists() {
        std::fs::write(&probe, b"eval-isolation-probe\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(probe)
}

/// The level of `dir`: `OsUser` only when the probe file exists and a probe as the worker identity ran and could not
/// read it.
pub fn attest(dir: &Path, probe: &dyn ReadProbe) -> IsolationLevel {
    let file = dir.join(PROBE_FILE);
    if !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
        return IsolationLevel::SandboxOnly;
    }
    match probe.worker_can_read(&file) {
        Some(false) => IsolationLevel::OsUser,
        _ => IsolationLevel::SandboxOnly,
    }
}

/// The deny rule a session's sandbox profile carries for the eval directory.
pub fn sandbox_denies(dir: &Path) -> kordlet_proc::sandbox::profile::SandboxProfile {
    kordlet_proc::sandbox::profile::SandboxProfile::read_only(std::env::temp_dir()).deny(dir.to_path_buf())
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<bool>);

    impl ReadProbe for Fixed {
        fn worker_can_read(&self, _: &Path) -> Option<bool> {
            self.0
        }
    }

    #[test]
    fn only_a_failed_read_as_the_worker_is_os_user() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        prepare(&dir).unwrap();
        assert_eq!(attest(&dir, &Fixed(Some(false))), IsolationLevel::OsUser);
        assert_eq!(attest(&dir, &Fixed(Some(true))), IsolationLevel::SandboxOnly);
        assert_eq!(
            attest(&dir, &Fixed(None)),
            IsolationLevel::SandboxOnly,
            "no probe is not a pass"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn a_command_under_a_sandbox_profile_cannot_read_the_eval_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("eval");
        let probe = prepare(&dir).unwrap();
        let profile = sandbox_denies(&dir);
        let argv: Vec<std::ffi::OsString> = vec!["/bin/cat".into(), probe.clone().into()];
        let mut cmd = match kordlet_proc::sandbox::exec::direct_command(&profile, &argv) {
            Ok(c) => c,
            // A platform without enforcement here (no Landlock, no Seatbelt) cannot run the check.
            Err(e) if e.is_unsupported() => return,
            Err(e) => panic!("{e:?}"),
        };
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "the sandboxed read must fail");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("eval-isolation-probe"));
        // The same read outside the sandbox works, so the denial is the profile's.
        assert!(std::fs::read(&probe).is_ok());
    }
}
