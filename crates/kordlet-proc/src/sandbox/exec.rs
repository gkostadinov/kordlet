//! Starting a sandboxed child, on both sides of the `kordlet sandbox-exec` helper.
//!
//! The worker is multi-threaded, so it never restricts itself or does more than async-signal-safe work after `fork`.
//! It writes the profile to a private file and starts `kordlet sandbox-exec --profile <file> -- <argv>`
//! ([`spawn_sandboxed`]). The helper ([`run_helper`]) is a fresh single-threaded process: on macOS it execs
//! `sandbox-exec` with the generated Seatbelt policy; on Linux it builds the Landlock ruleset, restricts itself and
//! execs the command; on Windows it refuses every profile but `bypass`. A profile that cannot be applied fails with
//! [`SandboxError::Unsupported`] before anything runs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use super::profile::{Enforcement, SandboxError, SandboxProfile};
use crate::run::{BoundedCommand, StdinSpec};

/// The helper subcommand.
pub const HELPER_SUBCOMMAND: &str = "sandbox-exec";

/// Whether this machine can apply the profile, and how much of it. A bypass profile is always supported.
pub fn support(profile: &SandboxProfile) -> Result<Enforcement, SandboxError> {
    if profile.is_bypass() {
        return Ok(Enforcement { fs: false, net: false });
    }
    #[cfg(target_os = "macos")]
    {
        if super::macos::supported() {
            Ok(Enforcement { fs: true, net: true })
        } else {
            Err(SandboxError::Unsupported("sandbox-exec is missing".into()))
        }
    }
    #[cfg(target_os = "linux")]
    {
        match super::linux::abi() {
            None => Err(SandboxError::Unsupported("this kernel has no Landlock".into())),
            Some(abi) => Ok(Enforcement {
                fs: true,
                net: abi >= 4 || profile.net != super::profile::NetPolicy::LoopbackOnly,
            }),
        }
    }
    #[cfg(windows)]
    {
        super::windows::check(profile).map(|()| Enforcement { fs: false, net: false })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(SandboxError::Unsupported("no sandbox on this platform".into()))
    }
}

/// A private profile file that is removed when dropped.
#[derive(Debug)]
pub struct ProfileFile {
    path: PathBuf,
}

impl ProfileFile {
    /// Writes the profile to a new private file in the temporary directory.
    pub fn write(profile: &SandboxProfile) -> Result<Self, SandboxError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "kordlet-sandbox-{}-{}.json",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        crate::fs::atomic_write(&path, &profile.to_json(), true)?;
        Ok(ProfileFile { path })
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProfileFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The helper's argv for running `argv` under a profile file.
pub fn helper_argv(helper: &Path, profile_file: &Path, argv: &[OsString]) -> Vec<OsString> {
    let mut out = vec![
        helper.as_os_str().to_os_string(),
        OsString::from(HELPER_SUBCOMMAND),
        OsString::from("--profile"),
        profile_file.as_os_str().to_os_string(),
        OsString::from("--"),
    ];
    out.extend(argv.iter().cloned());
    out
}

/// The same bounded command, run through the helper. The caller keeps `profile_file` alive until the child started.
pub fn wrap(helper: &Path, profile_file: &ProfileFile, cmd: &BoundedCommand) -> BoundedCommand {
    let mut wrapped = cmd.clone();
    wrapped.argv = helper_argv(helper, profile_file.path(), &cmd.argv);
    wrapped
}

/// A sandboxed child and its profile file.
#[derive(Debug)]
pub struct SandboxedChild {
    pub child: Child,
    pub profile: ProfileFile,
}

/// Starts `cmd` under the profile through this binary's `sandbox-exec` helper.
pub fn spawn_sandboxed(profile: &SandboxProfile, cmd: &BoundedCommand) -> Result<SandboxedChild, SandboxError> {
    let helper = std::env::current_exe()?;
    spawn_sandboxed_with(&helper, profile, cmd)
}

/// Starts `cmd` under the profile through the given helper binary. stdout and stderr are piped; stdin is piped unless
/// the command reads nothing. The environment is built from `cmd.env`.
pub fn spawn_sandboxed_with(
    helper: &Path,
    profile: &SandboxProfile,
    cmd: &BoundedCommand,
) -> Result<SandboxedChild, SandboxError> {
    support(profile)?;
    if cmd.argv.is_empty() {
        return Err(SandboxError::Profile("empty command".into()));
    }
    let file = ProfileFile::write(profile)?;
    let argv = helper_argv(helper, file.path(), &cmd.argv);
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(&cmd.cwd);
    crate::env::apply(&cmd.env, &mut command);
    command
        .stdin(match cmd.stdin {
            StdinSpec::Null => Stdio::null(),
            _ => Stdio::piped(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command.spawn()?;
    Ok(SandboxedChild { child, profile: file })
}

/// The helper's side: applies the profile in this (single-threaded) process and runs `argv`. On macOS (and for a bypass)
/// it replaces this process and returns only on failure; on Linux it runs the program in a restricted child below
/// itself, reaping what the program's tools leave and passing on the signals it is sent, and returns the program's exit
/// code ([`super::linux::Ruleset::run_below_reaper`]). The program inherits no descriptor above standard error (each
/// one is marked close-on-exec first: `crate::posix::cloexec_from`). On Windows it runs a bypass command and returns
/// its exit code.
pub fn run_helper(profile: &SandboxProfile, argv: &[OsString]) -> Result<i32, SandboxError> {
    run_helper_with(profile, argv, None)
}

/// [`run_helper`], given what a session's own network namespace needs from the network crate: on Linux a
/// loopback-only session with ports then runs in a user and network namespace of its own whose loopback ports are
/// forwarded to the worker's, so it reaches no other host on them; where the namespace cannot be made it runs as
/// [`run_helper`] runs it, unless the profile requires the namespace (`SandboxProfile::require_netns`), which then
/// fails with the reason and runs nothing ([`super::linux::Ruleset::run_below_reaper_in`]). Elsewhere `netns` is
/// unused.
pub fn run_helper_with(
    profile: &SandboxProfile,
    argv: &[OsString],
    netns: Option<&super::linux::NetnsHooks>,
) -> Result<i32, SandboxError> {
    #[cfg(not(target_os = "linux"))]
    let _ = netns;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| SandboxError::Profile("empty command".into()))?;
    support(profile)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        crate::posix::cloexec_from(3);
        if profile.is_bypass() {
            return Err(Command::new(program).args(args).exec().into());
        }
        #[cfg(target_os = "macos")]
        {
            Err(super::macos::command(profile, argv).exec().into())
        }
        #[cfg(target_os = "linux")]
        {
            // Below a reaper: the program runs in a child of this (single-threaded) helper, which reaps what the
            // program's tools leave and ends as the program does.
            let _ = (program, args);
            super::linux::ensure_single_threaded()?;
            let ruleset = super::linux::Ruleset::build(profile)?;
            ruleset.run_below_reaper_in(argv, netns, profile)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (program, args);
            Err(SandboxError::Unsupported("no sandbox on this platform".into()))
        }
    }
    #[cfg(windows)]
    {
        super::windows::check(profile)?;
        let status = Command::new(program).args(args).status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Runs `argv` under the profile inside this process's own child, without the helper binary: Seatbelt through
/// `sandbox-exec` on macOS, Landlock between `fork` and `exec` on Linux. For the canary and tests that have no
/// `kordlet` binary. A sandboxed program inherits no descriptor above standard error.
pub fn direct_command(profile: &SandboxProfile, argv: &[OsString]) -> Result<Command, SandboxError> {
    support(profile)?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| SandboxError::Profile("empty command".into()))?;
    if profile.is_bypass() {
        let mut c = Command::new(program);
        c.args(args);
        return Ok(c);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        let _ = (program, args);
        let mut command = super::macos::command(profile, argv);
        // SAFETY: the hook makes only fcntl and getrlimit calls, which are async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                crate::posix::cloexec_from(3);
                Ok(())
            });
        }
        Ok(command)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (program, args);
        super::linux::command_in_process(profile, argv)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (program, args);
        Err(SandboxError::Unsupported("no sandbox on this platform".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_helper_argv_wraps_the_command() {
        let cmd = BoundedCommand::new(["git", "status"], "/w", Duration::from_secs(1));
        let file = ProfileFile::write(&SandboxProfile::bypass()).unwrap();
        let path = file.path().to_path_buf();
        assert!(path.is_file());
        let wrapped = wrap(Path::new("/bin/kordlet"), &file, &cmd);
        let expect: Vec<OsString> = ["/bin/kordlet", "sandbox-exec", "--profile"]
            .iter()
            .map(OsString::from)
            .chain([path.clone().into_os_string()])
            .chain(["--", "git", "status"].iter().map(OsString::from))
            .collect();
        assert_eq!(wrapped.argv, expect);
        let back = SandboxProfile::from_json(&std::fs::read(&path).unwrap()).unwrap();
        assert!(back.is_bypass());
        drop(file);
        assert!(!path.exists());
    }

    // A descriptor this process holds open without close-on-exec reaches a plain child, but not a sandboxed one.
    #[cfg(unix)]
    #[test]
    fn a_sandboxed_program_inherits_no_descriptor_above_standard_error() {
        use std::os::fd::AsRawFd as _;
        let dir = tempfile::tempdir().unwrap();
        let held = std::fs::File::open(dir.path()).unwrap();
        let fd = held.as_raw_fd();
        // SAFETY: fcntl on a descriptor this test owns.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            assert!(libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) >= 0);
        }
        let argv: Vec<OsString> = ["/bin/sh", "-c", &format!("test -e /dev/fd/{fd}")]
            .iter()
            .map(OsString::from)
            .collect();
        let control = Command::new(&argv[0]).args(&argv[1..]).status().unwrap();
        assert!(control.success(), "the control: a plain child inherits it");
        let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
        let Ok(mut sandboxed) = direct_command(&profile, &argv) else {
            eprintln!("skipped: no sandbox here");
            return;
        };
        assert!(!sandboxed.status().unwrap().success(), "the sandboxed program does not");
        drop(held);
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_a_sandboxed_profile() {
        let cmd = BoundedCommand::new(["cmd", "/C", "echo"], ".", Duration::from_secs(1));
        let err = spawn_sandboxed_with(Path::new("kordlet.exe"), &SandboxProfile::read_only("."), &cmd).unwrap_err();
        assert!(err.is_unsupported());
        assert!(
            run_helper(&SandboxProfile::workspace_write(".", vec![]), &["cmd".into()])
                .unwrap_err()
                .is_unsupported()
        );
    }
}
