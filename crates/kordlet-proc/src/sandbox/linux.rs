//! Linux: a Landlock ruleset applied by the single-threaded helper just before `exec`.
//!
//! [`Ruleset::build`] does everything that allocates or opens files (the ruleset, the path rules). It runs in the
//! helper, which checks from `/proc/self/status` that it is single-threaded. [`Ruleset::restrict_self`] then calls only
//! `prctl(PR_SET_NO_NEW_PRIVS)` and `landlock_restrict_self`, both async-signal-safe system calls, so it may also run
//! between `fork` and `exec`. A kernel without Landlock yields [`SandboxError::Unsupported`]; nothing ever runs
//! unsandboxed in its place.
//!
//! Landlock allows; it cannot deny below an allowed directory. Reads are therefore granted beneath every sibling on
//! the way from `/` to each denied path, never beneath an ancestor of one. Network rules need ABI 4 and filter TCP by
//! port only: under `LoopbackOnly` the session may connect to the profile's `loopback_ports` and bind nothing.
//!
//! Under `None` (a candidate replay's tools) Landlock is not enough: it does not cover a Unix socket bound to a path.
//! The helper then also installs a seccomp filter ([`socket_filter`]) that refuses the `socket` system call of every
//! family, and `io_uring_setup` (whose rings can make sockets), with `EACCES`, and stops a process of another
//! architecture's system call table; `socketpair` stays, since its two ends reach nothing outside. Such a session also
//! starts programs only from the profile's toolchain ([`exec_roots`]), the workspace and its temporary directory: the
//! read roots grant no `EXECUTE` right there.
//!
//! Every profile that limits writes also grants the session's own places, its temporary directory and (with network)
//! its private CLI home ([`SandboxProfile::session_roots`]), also below a denied path: a provider's CLI that cannot
//! write its temporary files and its own state does not start. Linking or renaming a file out of a denied directory
//! into them needs the `REFER` right on the source's directory, which a denied directory never has, and removing or
//! replacing an own place needs a right on its parent, which the session never gets. Below a denied path (the worker's
//! state directory) a read-only workspace and the places the session reads again
//! ([`SandboxProfile::reread_roots`]) are granted by rules of their own: Landlock rules add up.

#[cfg(target_os = "linux")]
pub use imp::*;

use super::profile::SandboxError;

/// The `Threads:` count of a `/proc/<pid>/status` text.
pub fn threads_in_status(status: &str) -> Option<usize> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|rest| rest.trim().parse().ok())
}

/// Fails unless this process has exactly one thread (Linux), as the helper must when it restricts itself.
pub fn ensure_single_threaded() -> Result<(), SandboxError> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    match threads_in_status(&status) {
        Some(1) => Ok(()),
        Some(n) => Err(SandboxError::NotSingleThreaded(n)),
        None => Err(SandboxError::Unsupported("no thread count in /proc/self/status".into())),
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::BTreeSet;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::super::profile::{Enforcement, NetPolicy, SandboxError, SandboxProfile, real};

    const CREATE_RULESET_VERSION: u32 = 1;
    const RULE_PATH_BENEATH: libc::c_int = 1;
    const RULE_NET_PORT: libc::c_int = 2;

    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const REMOVE_DIR: u64 = 1 << 4;
    const REMOVE_FILE: u64 = 1 << 5;
    const MAKE_CHAR: u64 = 1 << 6;
    const MAKE_DIR: u64 = 1 << 7;
    const MAKE_REG: u64 = 1 << 8;
    const MAKE_SOCK: u64 = 1 << 9;
    const MAKE_FIFO: u64 = 1 << 10;
    const MAKE_BLOCK: u64 = 1 << 11;
    const MAKE_SYM: u64 = 1 << 12;
    const REFER: u64 = 1 << 13;
    const TRUNCATE: u64 = 1 << 14;
    const IOCTL_DEV: u64 = 1 << 15;

    const NET_BIND_TCP: u64 = 1 << 0;
    const NET_CONNECT_TCP: u64 = 1 << 1;

    const READ: u64 = EXECUTE | READ_FILE | READ_DIR;
    const WRITE_V1: u64 = WRITE_FILE
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The `seccomp_data` architecture of this build.
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc000_00b7;
    /// `io_uring_setup`, the same number on both architectures.
    const SYS_IO_URING_SETUP: u32 = 425;
    /// x32 system calls carry this bit; none is allowed through.
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    const BPF_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    const RET_ERRNO: u32 = 0x0005_0000;
    const RET_ALLOW: u32 = 0x7fff_0000;

    fn bpf(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    /// The seccomp program of a session without network: another architecture is stopped; `socket` and
    /// `io_uring_setup` (and any x32 call) answer `EACCES`; everything else is allowed.
    pub fn socket_filter() -> Vec<libc::sock_filter> {
        vec![
            bpf(BPF_LD_W_ABS, 0, 0, 4),
            bpf(BPF_JEQ_K, 1, 0, AUDIT_ARCH),
            bpf(BPF_RET_K, 0, 0, RET_KILL_PROCESS),
            bpf(BPF_LD_W_ABS, 0, 0, 0),
            bpf(BPF_JGE_K, 3, 0, X32_SYSCALL_BIT),
            bpf(BPF_JEQ_K, 2, 0, libc::SYS_socket as u32),
            bpf(BPF_JEQ_K, 1, 0, SYS_IO_URING_SETUP),
            bpf(BPF_RET_K, 0, 0, RET_ALLOW),
            bpf(BPF_RET_K, 0, 0, RET_ERRNO | libc::EACCES as u32),
        ]
    }

    #[repr(C)]
    struct NetPortAttr {
        allowed_access: u64,
        port: u64,
    }

    /// The Landlock ABI version of this kernel, or `None` when Landlock is missing or disabled.
    pub fn abi() -> Option<u32> {
        // SAFETY: a version query passes no pointer and returns an integer.
        let v = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        };
        (v > 0).then_some(v as u32)
    }

    fn fs_mask(abi: u32) -> u64 {
        let mut write = WRITE_V1;
        if abi >= 2 {
            write |= REFER;
        }
        if abi >= 3 {
            write |= TRUNCATE;
        }
        if abi >= 5 {
            write |= IOCTL_DEV;
        }
        READ | write
    }

    /// A built ruleset, ready to apply.
    pub struct Ruleset {
        fd: OwnedFd,
        enforcement: Enforcement,
        /// The socket filter of a session without network, built before `fork`.
        sockets: Option<Vec<libc::sock_filter>>,
    }

    fn open_path(path: &Path) -> io::Result<OwnedFd> {
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        // SAFETY: `bytes` is a NUL-terminated path that outlives the call.
        let fd = unsafe { libc::open(bytes.as_ptr().cast(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by open and is owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The directories beneath which reading is granted: `/` split around every denied path.
    pub fn read_roots(denied: &[PathBuf]) -> Vec<PathBuf> {
        let denied: Vec<PathBuf> = denied.iter().map(|d| real(d)).filter(|d| d.is_absolute()).collect();
        if denied.is_empty() {
            return vec![PathBuf::from("/")];
        }
        // Every strict ancestor of a denied path is split; everything else is granted whole.
        let mut ancestors: BTreeSet<PathBuf> = BTreeSet::new();
        for d in &denied {
            let mut p = d.parent();
            while let Some(a) = p {
                ancestors.insert(a.to_path_buf());
                p = a.parent();
            }
        }
        let mut roots = Vec::new();
        for a in &ancestors {
            let Ok(entries) = std::fs::read_dir(a) else { continue };
            for entry in entries.flatten() {
                let child = entry.path();
                if ancestors.contains(&child) || denied.iter().any(|d| d == &child) {
                    continue;
                }
                roots.push(child);
            }
        }
        roots
    }

    /// The directories beneath which a session without network may start programs: each toolchain directory, split
    /// around every denied path beneath it like [`read_roots`], and none under a denied path.
    pub fn exec_roots(toolchain: &[PathBuf], denied: &[PathBuf]) -> Vec<PathBuf> {
        let denied: Vec<PathBuf> = denied.iter().map(|d| real(d)).filter(|d| d.is_absolute()).collect();
        let split = read_roots(&denied);
        let mut out = Vec::new();
        for t in toolchain.iter().map(|t| real(t)).filter(|t| t.is_absolute()) {
            if denied.iter().any(|d| t.starts_with(d)) {
                continue;
            }
            if denied.iter().any(|d| d.starts_with(&t)) {
                out.extend(split.iter().filter(|r| r.starts_with(&t)).cloned());
            } else {
                out.push(t);
            }
        }
        out
    }

    impl Ruleset {
        /// Builds the ruleset for a profile. Allocates and opens files: call it in the helper, never after `fork`.
        pub fn build(profile: &SandboxProfile) -> Result<Ruleset, SandboxError> {
            let abi = abi().ok_or_else(|| SandboxError::Unsupported("this kernel has no Landlock".into()))?;
            let handled_fs = fs_mask(abi);
            let no_network = profile.net == NetPolicy::None;
            let net_enforced = matches!(profile.net, NetPolicy::LoopbackOnly | NetPolicy::None) && abi >= 4;
            let attr = RulesetAttr {
                handled_access_fs: handled_fs,
                handled_access_net: if net_enforced {
                    NET_BIND_TCP | NET_CONNECT_TCP
                } else {
                    0
                },
            };
            let size = if abi >= 4 {
                std::mem::size_of::<RulesetAttr>()
            } else {
                std::mem::size_of::<u64>()
            };
            // SAFETY: `attr` is a valid ruleset attribute of at least `size` bytes.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_landlock_create_ruleset,
                    &attr as *const RulesetAttr,
                    size,
                    0u32,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: the kernel returned a new file descriptor owned by this ruleset.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            let ruleset = Ruleset {
                fd,
                enforcement: Enforcement {
                    fs: true,
                    net: net_enforced || no_network || profile.net == NetPolicy::Unrestricted,
                },
                sockets: no_network.then(socket_filter),
            };
            // The policy's own write roots and the session's own places (under every network policy: a CLI writes its
            // temporary files wherever it runs).
            let mut writable = profile.writable().unwrap_or_else(|| vec![PathBuf::from("/")]);
            writable.extend(profile.session_roots());
            // Without network, the read roots carry no right to start a program: only the toolchain does, besides
            // the writable directories.
            let read = if no_network { READ & !EXECUTE } else { READ };
            for root in read_roots(&profile.deny_paths) {
                ruleset.add_path(&root, read & handled_fs)?;
            }
            // Below a denied path (the worker's state directory): the read-only workspace and the places the session
            // reads again. Landlock rules add up, so a rule beneath a directory granted nothing grants this alone.
            let regranted = profile
                .regranted_roots()
                .into_iter()
                .filter(|(_, write)| !write)
                .map(|(r, _)| r);
            for root in regranted.chain(profile.reread_roots()) {
                ruleset.add_path(&real(&root), read & handled_fs)?;
            }
            if no_network {
                for root in exec_roots(&profile.toolchain, &profile.deny_paths) {
                    ruleset.add_path(&root, EXECUTE & handled_fs)?;
                }
            }
            for dir in writable {
                ruleset.add_path(&real(&dir), handled_fs)?;
            }
            for dev in ["/dev/null", "/dev/zero", "/dev/tty", "/dev/urandom", "/dev/random"] {
                ruleset.add_path(
                    Path::new(dev),
                    (READ_FILE | WRITE_FILE | TRUNCATE | IOCTL_DEV) & handled_fs,
                )?;
            }
            if net_enforced && !no_network {
                for port in &profile.loopback_ports {
                    ruleset.add_port(*port)?;
                }
            }
            Ok(ruleset)
        }

        fn add_path(&self, path: &Path, access: u64) -> Result<(), SandboxError> {
            let Ok(fd) = open_path(path) else {
                return Ok(()); // a path that does not exist grants nothing
            };
            let is_dir = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
            // File rules may hold file rights only.
            let access = if is_dir {
                access
            } else {
                access & (EXECUTE | READ_FILE | WRITE_FILE | TRUNCATE | IOCTL_DEV)
            };
            let attr = PathBeneathAttr {
                allowed_access: access,
                parent_fd: fd.as_raw_fd(),
            };
            // SAFETY: `attr` is a valid path-beneath rule and both descriptors are open.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    self.fd.as_raw_fd(),
                    RULE_PATH_BENEATH,
                    &attr as *const PathBeneathAttr,
                    0u32,
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }

        fn add_port(&self, port: u16) -> Result<(), SandboxError> {
            let attr = NetPortAttr {
                allowed_access: NET_CONNECT_TCP,
                port: u64::from(port),
            };
            // SAFETY: `attr` is a valid net-port rule and the ruleset descriptor is open.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    self.fd.as_raw_fd(),
                    RULE_NET_PORT,
                    &attr as *const NetPortAttr,
                    0u32,
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }

        /// What this ruleset enforces.
        pub fn enforcement(&self) -> Enforcement {
            self.enforcement
        }

        /// Restricts the calling thread (and everything it later executes). Only `prctl` (no new privileges, and the
        /// prebuilt socket filter of a session without network) and `landlock_restrict_self`: async-signal-safe, so it
        /// may run between `fork` and `exec`.
        pub fn restrict_self(&self) -> io::Result<()> {
            // SAFETY: plain system calls with integer arguments.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, self.fd.as_raw_fd(), 0u32) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(filter) = &self.sockets {
                    let prog = libc::sock_fprog {
                        len: filter.len() as u16,
                        filter: filter.as_ptr() as *mut libc::sock_filter,
                    };
                    if libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                        &prog as *const libc::sock_fprog,
                    ) != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            Ok(())
        }
    }

    /// A command that applies the ruleset between `fork` and `exec` of `argv`: the ruleset is built here, in the
    /// caller, and the child makes only the async-signal-safe calls of [`Ruleset::restrict_self`]. The worker uses the
    /// helper instead; this serves the canary and tests that run without the `kordlet` binary.
    pub fn command_in_process(profile: &SandboxProfile, argv: &[std::ffi::OsString]) -> Result<Command, SandboxError> {
        use std::os::unix::process::CommandExt;
        let ruleset = Ruleset::build(profile)?;
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| SandboxError::Profile("empty command".into()))?;
        let mut command = Command::new(program);
        command.args(args);
        // SAFETY: the hook makes only the close_range, getrlimit, fcntl, prctl and landlock_restrict_self calls, which
        // are async-signal-safe. The program inherits no descriptor above standard error.
        unsafe {
            command.pre_exec(move || {
                crate::posix::cloexec_from(3);
                ruleset.restrict_self()
            });
        }
        Ok(command)
    }

    /// Whether Landlock can be applied here.
    pub fn supported() -> bool {
        abi().is_some()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::process::Command;

        /// A child process listening on a loopback TCP port and on a Unix socket at `sock` (kordlet-proc binds no socket
        /// itself); answers it with the port.
        fn listeners(sock: &std::path::Path) -> (std::process::Child, u16) {
            use std::io::BufRead as _;
            let script = "import socket, sys, time\n\
                          t = socket.socket(); t.bind(('127.0.0.1', 0)); t.listen()\n\
                          u = socket.socket(socket.AF_UNIX); u.bind(sys.argv[1]); u.listen()\n\
                          print(t.getsockname()[1], flush=True)\n\
                          time.sleep(120)\n";
            let mut child = std::process::Command::new("python3")
                .args(["-I", "-c", script])
                .arg(sock)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            (child, line.trim().parse().unwrap())
        }

        /// Runs a shell script under the ruleset, applied between fork and exec as the helper would apply it before
        /// its own exec. Returns `None` on a kernel without Landlock, after checking that it reports `unsupported`.
        fn sh(profile: &SandboxProfile, script: &str) -> Option<std::process::Output> {
            match command_in_process(profile, &["/bin/sh".into(), "-c".into(), script.into()]) {
                Ok(mut c) => Some(c.output().unwrap()),
                Err(e) => {
                    assert!(e.is_unsupported(), "{e}");
                    assert!(!supported());
                    None
                }
            }
        }

        #[test]
        fn read_roots_skip_denied_paths_and_their_ancestors() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(dir.path());
            fs::create_dir(root.join("secret")).unwrap();
            fs::create_dir(root.join("open")).unwrap();
            let roots = read_roots(&[root.join("secret")]);
            assert!(roots.contains(&root.join("open")));
            assert!(!roots.iter().any(|r| r == &root.join("secret") || root.starts_with(r)));
        }

        #[test]
        fn read_only_refuses_a_workspace_write() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let target = ws.join("f");
            let Some(out) = sh(
                &SandboxProfile::read_only(&ws),
                &format!("echo x > '{}'", target.display()),
            ) else {
                return;
            };
            assert!(!out.status.success());
            assert!(!target.exists());
        }

        #[test]
        fn workspace_write_allows_the_workspace_only_and_hides_a_planted_credential() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            let secret = dir.path().join("secret");
            fs::create_dir(&ws).unwrap();
            fs::create_dir(&secret).unwrap();
            fs::write(secret.join("credentials"), "planted-canary-value").unwrap();
            let profile = SandboxProfile::workspace_write(&ws, vec![]).deny(&secret);
            let Some(inside) = sh(&profile, &format!("echo x > '{}'", ws.join("f").display())) else {
                return;
            };
            assert!(inside.status.success(), "{inside:?}");
            let outside = dir.path().join("outside");
            let out = sh(&profile, &format!("echo x > '{}'", outside.display())).unwrap();
            assert!(!out.status.success());
            assert!(!outside.exists());
            let read = sh(&profile, &format!("cat '{}'", secret.join("credentials").display())).unwrap();
            assert!(!read.status.success());
            assert!(!String::from_utf8_lossy(&read.stdout).contains("planted-canary-value"));
            assert!(sh(&profile, "true").unwrap().status.success());
        }

        #[test]
        fn loopback_only_refuses_a_tcp_connection_when_the_kernel_filters_ports() {
            if abi().is_none_or(|v| v < 4) {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
            let out = sh(&profile, "exec bash -c 'exec 3<>/dev/tcp/192.0.2.1/443'").unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Permission denied"),
                "{out:?}"
            );
        }

        // A replay's tools reach no socket: not a loopback port another process listens on, not a Unix socket bound to
        // a path (which Landlock does not cover); the same scripts reach both under a loopback profile.
        #[test]
        fn no_network_refuses_a_loopback_port_and_a_unix_socket() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let sock = dir.path().join("s.sock");
            let (mut held, port) = listeners(&sock);
            let unix_try = format!(
                "python3 -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"{}\")'",
                sock.display()
            );
            let tcp_try = format!("python3 -I -c 'import socket; socket.create_connection((\"127.0.0.1\", {port}))'");
            let mut loopback = SandboxProfile::workspace_write(&ws, vec![]);
            loopback.loopback_ports.push(port);
            let Some(control) = sh(&loopback, &unix_try) else {
                eprintln!("skipped: this kernel has no Landlock");
                let _ = held.kill();
                return;
            };
            assert!(control.status.success(), "the control: {control:?}");
            let replay = SandboxProfile::replay(&ws);
            for script in [&unix_try, &tcp_try] {
                let out = sh(&replay, script).unwrap();
                assert!(!out.status.success(), "{script}: {out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains("Permission denied"),
                    "{out:?}"
                );
            }
            assert!(
                sh(&replay, "true").unwrap().status.success(),
                "a toolchain command still runs"
            );
            let _ = held.kill();
            let _ = held.wait();
        }

        #[test]
        fn exec_roots_split_the_toolchain_around_denied_paths() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(dir.path());
            for d in ["tools/bin", "tools/secret", "other", "denied/tools"] {
                fs::create_dir_all(root.join(d)).unwrap();
            }
            let toolchain = vec![root.join("tools"), root.join("other"), root.join("denied/tools")];
            let denied = vec![root.join("tools/secret"), root.join("denied")];
            let roots = exec_roots(&toolchain, &denied);
            assert!(roots.contains(&root.join("tools/bin")));
            assert!(roots.contains(&root.join("other")));
            assert!(
                !roots
                    .iter()
                    .any(|r| r == &root.join("tools") || r.starts_with(root.join("tools/secret")))
            );
            assert!(!roots.iter().any(|r| r.starts_with(root.join("denied"))));
        }

        // A replay's tools start programs from the toolchain, the workspace and the temporary directory only.
        #[test]
        fn no_network_starts_no_program_outside_the_toolchain() {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            let tmp = dir.path().join("tmp");
            let elsewhere = dir.path().join("elsewhere");
            for d in [&ws, &tmp, &elsewhere] {
                fs::create_dir(d).unwrap();
                fs::copy("/bin/true", d.join("t")).unwrap();
                fs::set_permissions(d.join("t"), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let replay = SandboxProfile::replay(&ws).with_temp(&tmp);
            let Some(inside) = sh(
                &replay,
                &format!("'{}' && '{}'", ws.join("t").display(), tmp.join("t").display()),
            ) else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(inside.status.success(), "{inside:?}");
            let out = sh(&replay, &format!("'{}'", elsewhere.join("t").display())).unwrap();
            assert!(!out.status.success(), "{out:?}");
            let control = sh(
                &SandboxProfile::workspace_write(&ws, vec![]),
                &format!("'{}'", elsewhere.join("t").display()),
            );
            assert!(control.unwrap().status.success(), "the control");
            let write = sh(&replay, &format!("echo x > '{}'", tmp.join("f").display())).unwrap();
            assert!(write.status.success(), "the temporary directory is writable: {write:?}");
        }

        // SANDBOX-CLI-HOME-01: a provider's CLI reads and writes its temporary directory and private CLI home also in a
        // read-only session, below the worker's denied state directory, and still writes neither its workspace, a
        // sibling, the state directory nor another CLI's home; before, a read-only profile wrote nothing and the CLI
        // died making its temporary root. A denied file linked or moved into its own places is refused.
        #[test]
        fn a_read_only_session_writes_only_its_places_below_the_denied_state() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, state, other, sibling] = ["ws", "state", "other-codex", "sibling"].map(|d| dir.path().join(d));
            for d in [&ws, &state, &other, &sibling] {
                fs::create_dir(d).unwrap();
            }
            let tmp = state.join("session-tmp/1-0");
            let home = state.join("cli-homes/claude/tmp-1-0");
            fs::create_dir_all(&tmp).unwrap();
            fs::create_dir_all(&home).unwrap();
            fs::write(state.join("receipt"), "planted-canary-value").unwrap();
            fs::write(other.join("auth.json"), "planted-canary-value").unwrap();
            let profile = SandboxProfile::read_only(&ws)
                .deny(&state)
                .deny(&other)
                .with_temp(&tmp)
                .with_cli_home(&home);
            let allowed = format!(
                "mkdir '{t}/cli-1001' && echo x > '{t}/cli-1001/f' && cat '{t}/cli-1001/f' && mkdir '{h}/projects' \
                 && echo x > '{h}/projects/s.jsonl' && cat '{h}/projects/s.jsonl'",
                t = tmp.display(),
                h = home.display()
            );
            let Some(out) = sh(&profile, &allowed) else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(out.status.success(), "{out:?}");
            for refused in [ws.join("f"), sibling.join("f"), state.join("f"), other.join("f")] {
                let out = sh(&profile, &format!("echo x > '{}'", refused.display())).unwrap();
                assert!(!out.status.success(), "{}: {out:?}", refused.display());
                assert!(!refused.exists());
            }
            for secret in [state.join("receipt"), other.join("auth.json")] {
                let link = home.join("linked");
                let moved = tmp.join("moved");
                let out = sh(
                    &profile,
                    &format!(
                        "cat '{s}'; ln '{s}' '{l}'; mv '{s}' '{m}'; cat '{l}' '{m}'",
                        s = secret.display(),
                        l = link.display(),
                        m = moved.display()
                    ),
                )
                .unwrap();
                assert!(
                    !String::from_utf8_lossy(&out.stdout).contains("planted-canary-value"),
                    "{out:?}"
                );
                assert!(!link.exists() && !moved.exists() && secret.exists());
            }
        }

        // SANDBOX-CLI-HOME-01, review of 8a7966f: with the whole state directory denied, the session reads again only
        // its own read-only worktree (still unwritable) and what it is given, never a sibling worktree or an entry made
        // later; and it cannot remove or replace its own home, whose directory grants it no right.
        #[test]
        fn only_the_sessions_own_is_given_back_below_the_denied_state() {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let ws = state.join("worktrees/cards/run-1");
            let sibling = state.join("worktrees/cards/run-2");
            let kit = state.join("kit-sessions");
            let home = state.join("cli-homes/codex/lead-1");
            let shared = dir.path().join("shared-codex");
            for d in [&ws, &sibling, &kit, &home, &shared] {
                fs::create_dir_all(d).unwrap();
            }
            fs::write(ws.join("a.txt"), "own").unwrap();
            fs::write(sibling.join("b.txt"), "planted-canary-value").unwrap();
            fs::write(kit.join("k.json"), "kit").unwrap();
            let profile = SandboxProfile::read_only(&ws)
                .deny(&state)
                .deny(&shared)
                .with_cli_home(&home)
                .with_reads([kit.clone()])
                .reread_within([state.clone()]);
            fs::write(state.join("later.txt"), "planted-canary-value").unwrap();
            let Some(out) = sh(
                &profile,
                &format!("cat '{}/a.txt' && cat '{}/k.json'", ws.display(), kit.display()),
            ) else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(out.status.success(), "{out:?}");
            for refused in [
                format!("cat '{}'", state.join("later.txt").display()),
                format!("cat '{}'", sibling.join("b.txt").display()),
                format!("echo x > '{}'", ws.join("new.txt").display()),
                format!("rmdir '{}'", home.display()),
                format!("mv '{h}' '{h}.x'", h = home.display()),
            ] {
                let out = sh(&profile, &refused).unwrap();
                assert!(!out.status.success(), "{refused}: {out:?}");
                assert!(!String::from_utf8_lossy(&out.stdout).contains("planted-canary-value"));
            }
            assert!(!ws.join("new.txt").exists() && home.is_dir());
            // An instruction file a CLI looks for above its worktree reads as missing, as on macOS: Landlock checks
            // the object opened, and a missing one is never reached.
            let probe = sh(
                &profile,
                &format!("cat '{}/CLAUDE.md'", state.join("worktrees/cards").display()),
            )
            .unwrap();
            assert!(
                String::from_utf8_lossy(&probe.stderr).contains("No such file"),
                "{probe:?}"
            );
        }

        // A workspace-write session writes its workspace and its own places, and a replay's tools still get their
        // temporary directory but never a CLI home.
        #[test]
        fn a_workspace_write_session_writes_its_places_and_a_replay_no_cli_home() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, tmp, home] = ["ws", "tmp", "home"].map(|d| dir.path().join(d));
            for d in [&ws, &tmp, &home] {
                fs::create_dir(d).unwrap();
            }
            let profile = SandboxProfile::workspace_write(&ws, vec![])
                .with_temp(&tmp)
                .with_cli_home(&home);
            let script = format!(
                "echo x > '{}' && echo x > '{}' && echo x > '{}'",
                ws.join("f").display(),
                tmp.join("f").display(),
                home.join("f").display()
            );
            let Some(out) = sh(&profile, &script) else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(out.status.success(), "{out:?}");
            let replay = SandboxProfile::replay(&ws).with_temp(&tmp).with_cli_home(&home);
            let out = sh(&replay, &format!("echo y > '{}'", tmp.join("g").display())).unwrap();
            assert!(out.status.success(), "{out:?}");
            let out = sh(&replay, &format!("echo y > '{}'", home.join("g").display())).unwrap();
            assert!(!out.status.success() && !home.join("g").exists(), "{out:?}");
        }

        #[test]
        fn bypass_changes_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("f");
            // Bypass never builds a ruleset; the helper runs the command directly.
            let out = Command::new("/bin/sh")
                .args(["-c", &format!("echo x > '{}'", target.display())])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(target.exists());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thread_count_is_read_from_proc_status() {
        assert_eq!(threads_in_status("Name:\tkordlet\nThreads:\t1\nSigQ:\t0/1\n"), Some(1));
        assert_eq!(threads_in_status("Threads:  12\n"), Some(12));
        assert_eq!(threads_in_status("Name: x\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_multi_threaded_process_may_not_restrict_itself() {
        // The test harness runs this test on a worker thread, so the process has at least two.
        let other = std::thread::spawn(|| std::thread::park_timeout(std::time::Duration::from_millis(200)));
        assert!(matches!(ensure_single_threaded(), Err(SandboxError::NotSingleThreaded(n)) if n >= 2));
        let _ = other.join();
    }
}
