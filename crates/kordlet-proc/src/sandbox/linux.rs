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
//! A session with network (a provider's CLI under `LoopbackOnly`) reaches TCP through the egress proxy on loopback, and
//! never a Unix socket: Landlock does not govern `connect` to a socket bound to a path, and every such socket of the
//! worker's user (its systemd user manager and D-Bus session bus, so `systemd-run --user`; a tmux or screen server; an
//! SSH or GPG agent; a container engine) would run code outside the sandbox. Its seccomp filter
//! ([`unix_socket_filter`]) lets `socket` make only a TCP stream (IPv4 or IPv6) or a netlink socket, so no Unix socket,
//! no UDP (Landlock does not filter it: DNS or any datagram to any host), no ICMP and no raw socket, and refuses
//! `io_uring_setup`, with `EACCES`; `socketpair` stays. What remains: Landlock filters TCP by port, not by address, so
//! a TCP stream may connect to any host on the egress proxy's (random, per session) port; seccomp cannot read the
//! address `connect` is given. Where
//! the kernel has Landlock ABI 6, every profile also scopes abstract Unix sockets and signals to the session's own
//! domain ([`scopes`]): no abstract socket of a process outside it, no signal to one. The helper is a child subreaper
//! (`PR_SET_CHILD_SUBREAPER`) and runs the session's program in a restricted child below itself
//! ([`Ruleset::run_below_reaper`]), so a process its tools orphan or detach into a session of their own stays below it,
//! where the worker's tracking of the tree finds and stops it, and is reaped as soon as it ends (the program, Node's or
//! tokio's runtime, never waits for it). The helper passes on the signals it is sent and ends as the program does.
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

/// One classic BPF instruction (`struct sock_filter`), as plain data so the programs can be built and checked on every
/// platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

/// `BPF_LD | BPF_W | BPF_ABS`.
pub const BPF_LD_W_ABS: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`.
pub const BPF_JEQ_K: u16 = 0x15;
/// `BPF_JMP | BPF_JGE | BPF_K`.
pub const BPF_JGE_K: u16 = 0x35;
/// `BPF_RET | BPF_K`.
pub const BPF_RET_K: u16 = 0x06;
/// `BPF_ALU | BPF_AND | BPF_K`.
pub const BPF_AND_K: u16 = 0x54;
/// `SECCOMP_RET_KILL_PROCESS`.
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
/// `SECCOMP_RET_ERRNO`, the errno in the low bits.
pub const RET_ERRNO: u32 = 0x0005_0000;
/// `SECCOMP_RET_ALLOW`.
pub const RET_ALLOW: u32 = 0x7fff_0000;
/// `EACCES`.
pub const EACCES: u32 = 13;
/// `AF_UNIX`.
pub const AF_UNIX: u32 = 1;
/// `AF_INET`.
pub const AF_INET: u32 = 2;
/// `AF_INET6`.
pub const AF_INET6: u32 = 10;
/// `AF_NETLINK`.
pub const AF_NETLINK: u32 = 16;
/// `SOCK_STREAM`.
pub const SOCK_STREAM: u32 = 1;
/// `IPPROTO_TCP`.
pub const IPPROTO_TCP: u32 = 6;
/// The flag bits `socket` takes in its type argument (`SOCK_NONBLOCK`, `SOCK_CLOEXEC`), masked off before the type is
/// compared.
pub const SOCK_FLAGS: u32 = 0o4000 | 0o2_000_000;
/// `io_uring_setup`, the same number on x86-64 and arm64.
pub const SYS_IO_URING_SETUP: u32 = 425;
/// x32 system calls carry this bit; none is allowed through.
pub const X32_SYSCALL_BIT: u32 = 0x4000_0000;
/// Offsets in `struct seccomp_data`: the call's number, its architecture, and the low half of its first argument (on
/// the little-endian architectures this builds for).
pub const SECCOMP_NR: u32 = 0;
pub const SECCOMP_ARCH: u32 = 4;
pub const SECCOMP_ARG0_LOW: u32 = 16;
/// The low half of the second argument.
pub const SECCOMP_ARG1_LOW: u32 = 24;
/// The low half of the third argument.
pub const SECCOMP_ARG2_LOW: u32 = 32;

fn insn(code: u16, jt: u8, jf: u8, k: u32) -> Insn {
    Insn { code, jt, jf, k }
}

/// The seccomp program of a session with network, for the architecture `arch` (its `AUDIT_ARCH_*`) whose `socket`
/// call is `socket_nr`: another architecture is stopped; `io_uring_setup` (whose rings can make a socket without the
/// `socket` call) and any x32 call answer `EACCES`; `socket` is allowed only for a TCP stream (`AF_INET` or
/// `AF_INET6` with `SOCK_STREAM`, its flag bits masked off, and protocol 0 or `IPPROTO_TCP`: not SCTP or MPTCP, which
/// Landlock's TCP port rules do not cover), which Landlock then lets connect to the egress proxy's port only, and for
/// `AF_NETLINK` with protocol 0 (`NETLINK_ROUTE`: the kernel's routing and device tables, which reach nothing off the
/// host and which the C library reads for the interface list); every other family, type and protocol (a Unix socket,
/// UDP, ICMP, a raw or packet socket) answers `EACCES`. Every other call is allowed, `socketpair` (whose two ends reach
/// nothing outside) among them.
pub fn unix_socket_program(arch: u32, socket_nr: u32) -> Vec<Insn> {
    vec![
        /* 0 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARCH),
        /* 1 */ insn(BPF_JEQ_K, 1, 0, arch),
        /* 2 */ insn(BPF_RET_K, 0, 0, RET_KILL_PROCESS),
        /* 3 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_NR),
        /* 4 */ insn(BPF_JGE_K, 15, 0, X32_SYSCALL_BIT),
        /* 5 */ insn(BPF_JEQ_K, 14, 0, SYS_IO_URING_SETUP),
        /* 6 */ insn(BPF_JEQ_K, 0, 12, socket_nr),
        /* 7 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG0_LOW),
        /* 8 */ insn(BPF_JEQ_K, 8, 0, AF_NETLINK),
        /* 9 */ insn(BPF_JEQ_K, 1, 0, AF_INET),
        /* 10 */ insn(BPF_JEQ_K, 0, 9, AF_INET6),
        /* 11 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG1_LOW),
        /* 12 */ insn(BPF_AND_K, 0, 0, !SOCK_FLAGS),
        /* 13 */ insn(BPF_JEQ_K, 0, 6, SOCK_STREAM),
        /* 14 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG2_LOW),
        /* 15 */ insn(BPF_JEQ_K, 3, 0, 0),
        /* 16 */ insn(BPF_JEQ_K, 2, 3, IPPROTO_TCP),
        /* 17 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG2_LOW),
        /* 18 */ insn(BPF_JEQ_K, 0, 1, 0),
        /* 19 */ insn(BPF_RET_K, 0, 0, RET_ALLOW),
        /* 20 */ insn(BPF_RET_K, 0, 0, RET_ERRNO | EACCES),
    ]
}

/// Runs a seccomp program over one call (`arch`, `nr`, the first argument, the second zero), as the kernel would:
/// what it returns ([`evaluate_args`]).
pub fn evaluate(program: &[Insn], arch: u32, nr: u32, arg0: u64) -> u32 {
    evaluate_args(program, arch, nr, arg0, 0)
}

/// Runs a seccomp program over one call (`arch`, `nr`, its first two arguments), as the kernel would: what it
/// returns. Only the instructions the programs here use; anything else, or a jump out of the program, kills.
pub fn evaluate_args(program: &[Insn], arch: u32, nr: u32, arg0: u64, arg1: u64) -> u32 {
    evaluate_call(program, arch, nr, [arg0, arg1, 0])
}

/// Runs a seccomp program over one call (`arch`, `nr`, its first three arguments), as the kernel would: what it
/// returns. Only the instructions the programs here use; anything else, or a jump out of the program, kills.
pub fn evaluate_call(program: &[Insn], arch: u32, nr: u32, args: [u64; 3]) -> u32 {
    let [arg0, arg1, arg2] = args;
    let mut acc: u32 = 0;
    let mut pc = 0usize;
    while let Some(i) = program.get(pc) {
        pc += 1;
        match i.code {
            BPF_LD_W_ABS => {
                acc = match i.k {
                    SECCOMP_NR => nr,
                    SECCOMP_ARCH => arch,
                    SECCOMP_ARG0_LOW => arg0 as u32,
                    SECCOMP_ARG1_LOW => arg1 as u32,
                    SECCOMP_ARG2_LOW => arg2 as u32,
                    _ => return RET_KILL_PROCESS,
                }
            }
            BPF_AND_K => acc &= i.k,
            BPF_JEQ_K => pc += usize::from(if acc == i.k { i.jt } else { i.jf }),
            BPF_JGE_K => pc += usize::from(if acc >= i.k { i.jt } else { i.jf }),
            BPF_RET_K => return i.k,
            _ => return RET_KILL_PROCESS,
        }
    }
    RET_KILL_PROCESS
}

/// `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`: no connection to an abstract Unix socket bound outside the domain (ABI 6).
pub const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
/// `LANDLOCK_SCOPE_SIGNAL`: no signal to a process outside the domain (ABI 6).
pub const SCOPE_SIGNAL: u64 = 1 << 1;

/// The Landlock scopes a ruleset of this ABI asks for: abstract Unix sockets and signals from ABI 6, nothing before.
pub fn scopes(abi: u32) -> u64 {
    if abi >= 6 {
        SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
    } else {
        0
    }
}

/// The size of the ruleset attribute a kernel of this ABI reads: the file rights alone before ABI 4, the network
/// rights from 4, the scopes from 6.
pub fn ruleset_attr_size(abi: u32) -> usize {
    match abi {
        0..=3 => 8,
        4..=5 => 16,
        _ => 24,
    }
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
        /// The scopes (ABI 6); a kernel of an older ABI is given a shorter attribute that leaves it out.
        scoped: u64,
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
    use super::{
        BPF_JEQ_K, BPF_JGE_K, BPF_LD_W_ABS, BPF_RET_K, RET_ALLOW, RET_ERRNO, RET_KILL_PROCESS, SYS_IO_URING_SETUP,
        X32_SYSCALL_BIT,
    };

    fn bpf(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    /// The seccomp program of a session with network on this architecture ([`super::unix_socket_program`]).
    pub fn unix_socket_filter() -> Vec<libc::sock_filter> {
        super::unix_socket_program(AUDIT_ARCH, libc::SYS_socket as u32)
            .into_iter()
            .map(|i| bpf(i.code, i.jt, i.jf, i.k))
            .collect()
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
        /// The socket filter, built before `fork`: no socket at all without network ([`socket_filter`]), no Unix
        /// socket with it ([`unix_socket_filter`]).
        sockets: Option<Vec<libc::sock_filter>>,
    }

    /// Opens the path itself for a rule, never what a symbolic link there points at (`O_NOFOLLOW`): a link placed
    /// beside a denied path must not grant its target.
    fn open_path(path: &Path) -> io::Result<OwnedFd> {
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        // SAFETY: `bytes` is a NUL-terminated path that outlives the call.
        let fd = unsafe { libc::open(bytes.as_ptr().cast(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by open and is owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The directories beneath which reading is granted: `/` split around every denied path. A symbolic link beside
    /// a denied path is never one: granted, it would grant its target (a denied directory, or one above it). What it
    /// points at is granted, or not, in its own place; resolving the link needs no right.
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
                if ancestors.contains(&child)
                    || denied.iter().any(|d| d == &child)
                    || !entry.file_type().is_ok_and(|t| !t.is_symlink())
                {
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
                scoped: super::scopes(abi),
            };
            let size = super::ruleset_attr_size(abi).min(std::mem::size_of::<RulesetAttr>());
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
                sockets: Some(if no_network {
                    socket_filter()
                } else {
                    unix_socket_filter()
                }),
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
            let is_dir = std::fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false);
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

        /// Restricts the calling thread (and everything it later executes). Only `prctl` (no new privileges, a child
        /// subreaper, and the prebuilt socket filter) and `landlock_restrict_self`: async-signal-safe, so it may run
        /// between `fork` and `exec`.
        pub fn restrict_self(&self) -> io::Result<()> {
            self.restrict(true)
        }

        /// [`Ruleset::restrict_self`], making the calling process a child subreaper or not.
        fn restrict(&self, subreaper: bool) -> io::Result<()> {
            // SAFETY: plain system calls with integer arguments.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // What the session's tools orphan, or detach into a session of their own, stays below its first
                // process (the attribute survives `exec`), where the worker's tracking of the tree still finds it.
                if subreaper && libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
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

    /// The child of [`Ruleset::run_below_reaper`], for the signals the reaper passes on.
    static REAPED_CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    /// The signals the reaper passes on to the program it runs: what the worker or a driver sends the process it
    /// started (an interrupt, a stop, a hang-up) is meant for the program.
    const FORWARDED: [libc::c_int; 9] = [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGWINCH,
        libc::SIGCONT,
        libc::SIGTSTP,
    ];

    /// In the reaper's child before it execs the program: every signal back to its default action (the Rust runtime of
    /// the helper ignores `SIGPIPE`, which an exec would keep, and a shell pipeline would then report "Broken pipe" or
    /// run on) and none blocked, as `Command::exec` leaves them.
    ///
    /// SAFETY: plain system calls, made in a single-threaded child.
    unsafe fn reset_signals_for_exec() {
        unsafe {
            for signal in 1..32 {
                if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                    libc::signal(signal, libc::SIG_DFL);
                }
            }
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        }
    }

    extern "C" fn forward(signal: libc::c_int) {
        let child = REAPED_CHILD.load(std::sync::atomic::Ordering::SeqCst);
        if child > 0 {
            // SAFETY: kill is async-signal-safe.
            unsafe {
                libc::kill(child, signal);
            }
        }
    }

    impl Ruleset {
        /// Runs `argv` under the ruleset below a reaper, in the helper (single-threaded, so it may fork and then do
        /// anything in the child). The helper makes itself a child subreaper and forks; the child restricts itself and
        /// execs the program; the helper waits on every process that ends below it (`waitpid(-1)`), so what the
        /// program's tools orphan or detach is reaped as it ends instead of staying a zombie under a program that never
        /// waits for it (Node's and tokio's runtimes do not), and passes the program the signals it is sent
        /// ([`FORWARDED`]). When the program ends the helper ends the same way: with its exit code, or by the same
        /// signal. The helper itself is never restricted; it runs no code but this loop.
        pub fn run_below_reaper(&self, argv: &[std::ffi::OsString]) -> Result<i32, SandboxError> {
            use std::ffi::CString;
            let args: Vec<CString> = argv
                .iter()
                .map(|a| CString::new(a.as_bytes()).map_err(|_| SandboxError::Profile("a NUL in the command".into())))
                .collect::<Result<_, _>>()?;
            let Some(program) = args.first() else {
                return Err(SandboxError::Profile("empty command".into()));
            };
            let mut pointers: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
            pointers.push(std::ptr::null());
            // SAFETY: plain system calls; the helper is single-threaded, so the child may run any code before it
            // execs; the argument vector and the signal sets outlive their use.
            unsafe {
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                // The forwarded signals are held from before the fork until the handlers are in place, so one sent in
                // between reaches the program instead of ending the helper.
                let mut held: libc::sigset_t = std::mem::zeroed();
                let mut before: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut held);
                for signal in FORWARDED {
                    libc::sigaddset(&mut held, signal);
                }
                if libc::sigprocmask(libc::SIG_BLOCK, &held, &mut before) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                let child = libc::fork();
                if child < 0 {
                    let error = io::Error::last_os_error();
                    libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
                    return Err(error.into());
                }
                if child == 0 {
                    reset_signals_for_exec();
                    if let Err(e) = self.restrict(false) {
                        eprintln!("kordlet sandbox-exec: sandbox setup failed: {e}");
                        libc::_exit(125);
                    }
                    libc::execvp(program.as_ptr(), pointers.as_ptr());
                    eprintln!(
                        "kordlet sandbox-exec: sandbox setup failed: {}",
                        io::Error::last_os_error()
                    );
                    libc::_exit(125);
                }
                REAPED_CHILD.store(child, std::sync::atomic::Ordering::SeqCst);
                let handler: extern "C" fn(libc::c_int) = forward;
                for signal in FORWARDED {
                    libc::signal(signal, handler as libc::sighandler_t);
                }
                libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
                loop {
                    let mut status: libc::c_int = 0;
                    let ended = libc::waitpid(-1, &mut status, 0);
                    if ended < 0 {
                        match io::Error::last_os_error().raw_os_error() {
                            Some(libc::EINTR) => continue,
                            _ => return Err(io::Error::last_os_error().into()),
                        }
                    }
                    if ended != child {
                        continue;
                    }
                    if libc::WIFEXITED(status) {
                        return Ok(libc::WEXITSTATUS(status));
                    }
                    if libc::WIFSIGNALED(status) {
                        let signal = libc::WTERMSIG(status);
                        // Ended the same way, without a core of the helper's own (the program wrote its own, if any).
                        let none = libc::rlimit {
                            rlim_cur: 0,
                            rlim_max: 0,
                        };
                        libc::setrlimit(libc::RLIMIT_CORE, &none);
                        libc::signal(signal, libc::SIG_DFL);
                        let mut only: libc::sigset_t = std::mem::zeroed();
                        libc::sigemptyset(&mut only);
                        libc::sigaddset(&mut only, signal);
                        libc::sigprocmask(libc::SIG_UNBLOCK, &only, std::ptr::null_mut());
                        libc::kill(libc::getpid(), signal);
                        return Ok(128 + signal);
                    }
                }
            }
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

        // SANDBOX-REVIEW-02 (LOW): a symbolic link beside a denied path is no read root, so it never grants the denied
        // directory it points at; and a rule never follows a link (`O_NOFOLLOW`): under the profile the denied file
        // is unreadable through the link.
        #[test]
        fn a_link_beside_a_denied_path_grants_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let root = real(dir.path());
            fs::create_dir(root.join("secret")).unwrap();
            fs::write(root.join("secret/key"), "planted").unwrap();
            std::os::unix::fs::symlink(root.join("secret"), root.join("link")).unwrap();
            fs::create_dir(root.join("ws")).unwrap();
            let roots = read_roots(&[root.join("secret")]);
            assert!(!roots.contains(&root.join("link")), "{roots:?}");
            assert!(roots.contains(&root.join("ws")), "{roots:?}");
            let profile = SandboxProfile::workspace_write(root.join("ws"), vec![]).deny(root.join("secret"));
            let Some(out) = sh(&profile, &format!("cat '{}'", root.join("link/key").display())) else {
                return;
            };
            assert!(!out.status.success(), "read through the link: {out:?}");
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
        // a path (which Landlock does not cover); outside the sandbox the same script reaches the Unix socket, and a
        // loopback profile the port.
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
            let outside = Command::new("/bin/sh").args(["-c", &unix_try]).output().unwrap();
            assert!(outside.status.success(), "the control: {outside:?}");
            let mut loopback = SandboxProfile::workspace_write(&ws, vec![]);
            loopback.loopback_ports.push(port);
            let Some(control) = sh(&loopback, &tcp_try) else {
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

        // SANDBOX-REVIEW-02 (HIGH): a session with network opens no UDP, ICMP or raw socket (Landlock does not filter
        // them): a datagram to a loopback receiver outside the sandbox arrives from outside it, never from inside,
        // while a TCP stream to its loopback port still connects.
        #[test]
        fn a_networked_session_opens_no_datagram_socket() {
            use std::io::BufRead as _;
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let script = "import socket, time\n\
                          t = socket.socket(); t.bind(('127.0.0.1', 0)); t.listen()\n\
                          u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind(('127.0.0.1', 0))\n\
                          print(t.getsockname()[1], u.getsockname()[1], flush=True)\n\
                          time.sleep(120)\n";
            let mut held = Command::new("python3")
                .args(["-I", "-c", script])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(held.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let ports: Vec<u16> = line.split_whitespace().map(|p| p.parse().unwrap()).collect();
            let (tcp, udp) = (ports[0], ports[1]);
            let send = format!(
                "python3 -I -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b\"x\", (\"127.0.0.1\", {udp}))'"
            );
            let icmp =
                "python3 -I -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)'";
            let tcp_try = format!("python3 -I -c 'import socket; socket.create_connection((\"127.0.0.1\", {tcp}))'");
            let outside = Command::new("/bin/sh").args(["-c", &send]).output().unwrap();
            assert!(outside.status.success(), "the control: {outside:?}");
            let mut profile = SandboxProfile::workspace_write(&ws, vec![]);
            profile.loopback_ports.push(tcp);
            let control = sh(&profile, &tcp_try);
            let inside: Vec<_> = [send.as_str(), icmp]
                .into_iter()
                .filter_map(|script| sh(&profile, script).map(|out| (script, out)))
                .collect();
            let _ = held.kill();
            let _ = held.wait();
            let Some(control) = control else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(control.status.success(), "a TCP stream to its port: {control:?}");
            assert_eq!(inside.len(), 2);
            for (script, out) in inside {
                assert!(!out.status.success(), "{script}: {out:?}");
            }
        }

        // SANDBOX-SOCKETS-01: a session with network (a provider's CLI) reaches its loopback port and makes a socket
        // pair, but reaches no Unix socket: not one bound to a path outside it (the systemd user manager, a tmux
        // server, an SSH agent, a container engine), not an abstract one, and not one in its own workspace either
        // (seccomp cannot tell them apart). Outside the sandbox the same scripts reach both sockets.
        #[test]
        fn a_networked_session_reaches_no_unix_socket_but_its_loopback_port() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let sock = dir.path().join("s.sock");
            let (mut held, port) = listeners(&sock);
            let abstract_name = format!("kordlet-sandbox-test-{}", std::process::id());
            let mut abstract_held = Command::new("python3")
                .args([
                    "-I",
                    "-c",
                    "import socket, sys, time\n\
                     u = socket.socket(socket.AF_UNIX); u.bind('\\0' + sys.argv[1]); u.listen()\n\
                     print('ready', flush=True)\n\
                     time.sleep(120)\n",
                    &abstract_name,
                ])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::BufRead as _;
                let mut line = String::new();
                std::io::BufReader::new(abstract_held.stdout.take().unwrap())
                    .read_line(&mut line)
                    .unwrap();
            }
            let unix_try = format!(
                "python3 -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"{}\")'",
                sock.display()
            );
            let abstract_try = format!(
                "python3 -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"\\0{abstract_name}\")'"
            );
            let own_try = format!(
                "python3 -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.bind(\"{}\")'",
                ws.join("own.sock").display()
            );
            let tcp_try = format!("python3 -I -c 'import socket; socket.create_connection((\"127.0.0.1\", {port}))'");
            let pair =
                "python3 -I -c 'import socket; a, b = socket.socketpair(); a.send(b\"x\"); assert b.recv(1) == b\"x\"'";
            for control in [&unix_try, &abstract_try] {
                let out = Command::new("/bin/sh").args(["-c", control]).output().unwrap();
                assert!(out.status.success(), "the control: {control}: {out:?}");
            }
            let mut profile = SandboxProfile::workspace_write(&ws, vec![]);
            profile.loopback_ports.push(port);
            let Some(tcp) = sh(&profile, &tcp_try) else {
                eprintln!("skipped: this kernel has no Landlock");
                for child in [&mut held, &mut abstract_held] {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return;
            };
            assert!(tcp.status.success(), "the loopback port: {tcp:?}");
            assert!(sh(&profile, pair).unwrap().status.success(), "a socket pair");
            for script in [&unix_try, &abstract_try, &own_try] {
                let out = sh(&profile, script).unwrap();
                assert!(!out.status.success(), "{script}: {out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains("Permission denied"),
                    "{out:?}"
                );
            }
            assert!(
                sh(&SandboxProfile::read_only(&ws), &unix_try).is_some_and(|o| !o.status.success()),
                "a read-only session neither"
            );
            for child in [&mut held, &mut abstract_held] {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        // SANDBOX-SOCKETS-01: where the kernel has Landlock ABI 6 a session signals no process outside its domain (the
        // worker, another session, the owner's programs) while it still signals its own children.
        #[test]
        fn a_session_signals_only_its_own_processes_with_abi_6() {
            if abi().is_none_or(|v| v < 6) {
                eprintln!("skipped: this kernel has no Landlock ABI 6");
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let mut outside = Command::new("sleep").arg("30").spawn().unwrap();
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
            let own = sh(&profile, "sleep 30 & kill $!").unwrap();
            assert!(own.status.success(), "its own child: {own:?}");
            let out = sh(&profile, &format!("kill {}", outside.id())).unwrap();
            assert!(!out.status.success(), "{out:?}");
            assert!(outside.try_wait().unwrap().is_none(), "the outside process lives");
            let _ = outside.kill();
            let _ = outside.wait();
        }

        // SANDBOX-SOCKETS-01: a process the session's tools orphan stays below the session's first process (a child
        // subreaper), where the worker's tracking of the tree finds it, never under init.
        #[test]
        fn an_orphan_of_the_session_stays_below_its_first_process() {
            let dir = tempfile::tempdir().unwrap();
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
            let script = "sh -c 'sleep 30 >/dev/null 2>&1 & echo $!' > orphan; o=$(cat orphan); \
                          p=$(cut -d' ' -f4 /proc/$o/stat); kill $o; [ \"$p\" = \"$$\" ] && echo below";
            let Some(out) = sh(&profile, &format!("cd '{}' && {script}", dir.path().display())) else {
                eprintln!("skipped: this kernel has no Landlock");
                return;
            };
            assert!(String::from_utf8_lossy(&out.stdout).contains("below"), "{out:?}");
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

    // SANDBOX-SOCKETS-01: the seccomp program of a session with network refuses a Unix socket and an io_uring ring,
    // and lets a socket pair and other calls through; another architecture or an x32 call never passes. Checked for
    // x86-64 and arm64 on every platform. SANDBOX-REVIEW-02: of the other families only a TCP stream and netlink pass.
    #[test]
    fn the_networked_program_refuses_only_unix_sockets_and_rings() {
        // (AUDIT_ARCH_*, socket, socketpair, connect)
        for (arch, socket, socketpair, connect) in [(0xc000_003e_u32, 41, 53, 42), (0xc000_00b7, 198, 199, 203)] {
            let program = unix_socket_program(arch, socket);
            let run = |nr: u32, arg0: u64| evaluate_args(&program, arch, nr, arg0, u64::from(SOCK_STREAM));
            let refused = RET_ERRNO | EACCES;
            assert_eq!(run(socket, u64::from(AF_UNIX)), refused, "AF_UNIX");
            assert_eq!(
                run(socket, 0xffff_ffff_0000_0001),
                refused,
                "only the low half is the family"
            );
            assert_eq!(run(SYS_IO_URING_SETUP, 0), refused, "io_uring_setup");
            assert_eq!(run(X32_SYSCALL_BIT | socket, 2), refused, "x32");
            for family in [AF_INET, AF_INET6, AF_NETLINK] {
                assert_eq!(run(socket, u64::from(family)), RET_ALLOW, "family {family}");
            }
            assert_eq!(run(socketpair, u64::from(AF_UNIX)), RET_ALLOW, "socketpair");
            assert_eq!(run(connect, 3), RET_ALLOW, "connect");
            assert_eq!(evaluate(&program, 0x4000_0003, socket, 2), RET_KILL_PROCESS);
        }
    }

    // SANDBOX-REVIEW-02 (HIGH): Landlock filters TCP by port only and UDP not at all, so with network a session could
    // send UDP (a DNS tunnel, a datagram to any host), ICMP or raw packets anywhere. The program now lets `socket`
    // through only for a TCP stream over IPv4 or IPv6, whatever flag bits the type carries, and for netlink; a UDP,
    // ICMP, raw, packet or sequenced socket, and any other family, answers `EACCES`.
    #[test]
    fn the_networked_program_allows_only_tcp_streams_and_netlink() {
        const SOCK_DGRAM: u64 = 2;
        const SOCK_RAW: u64 = 3;
        const SOCK_SEQPACKET: u64 = 5;
        const AF_PACKET: u64 = 17;
        for (arch, socket) in [(0xc000_003e_u32, 41), (0xc000_00b7, 198)] {
            let program = unix_socket_program(arch, socket);
            let run = |family: u64, kind: u64| evaluate_args(&program, arch, socket, family, kind);
            let refused = RET_ERRNO | EACCES;
            let flags = u64::from(SOCK_FLAGS);
            for family in [u64::from(AF_INET), u64::from(AF_INET6)] {
                assert_eq!(run(family, u64::from(SOCK_STREAM)), RET_ALLOW, "{family} stream");
                assert_eq!(
                    run(family, u64::from(SOCK_STREAM) | flags),
                    RET_ALLOW,
                    "{family} with flags"
                );
                for kind in [SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET, SOCK_DGRAM | flags, 0] {
                    assert_eq!(run(family, kind), refused, "{family} type {kind:#x}");
                }
            }
            assert_eq!(run(u64::from(AF_NETLINK), SOCK_RAW), RET_ALLOW, "netlink");
            for family in [AF_PACKET, 0, 38] {
                assert_eq!(run(family, u64::from(SOCK_STREAM)), refused, "family {family}");
            }
            assert_eq!(run(u64::from(AF_UNIX), u64::from(SOCK_STREAM)), refused, "AF_UNIX");
        }
    }

    // SANDBOX-REVIEW-03 (MEDIUM): a stream socket of another protocol over IPv4 or IPv6 (SCTP, MPTCP), which
    // Landlock's TCP port rules do not cover, answers `EACCES`; a TCP stream (protocol 0 or `IPPROTO_TCP`) passes;
    // netlink passes only as `NETLINK_ROUTE` (protocol 0).
    #[test]
    fn the_networked_program_checks_the_protocol_too() {
        const IPPROTO_SCTP: u64 = 132;
        const IPPROTO_MPTCP: u64 = 262;
        const NETLINK_AUDIT: u64 = 9;
        for (arch, socket) in [(0xc000_003e_u32, 41), (0xc000_00b7, 198)] {
            let program = unix_socket_program(arch, socket);
            let run = |family: u32, kind: u64, protocol: u64| {
                evaluate_call(&program, arch, socket, [u64::from(family), kind, protocol])
            };
            let refused = RET_ERRNO | EACCES;
            let stream = u64::from(SOCK_STREAM);
            for family in [AF_INET, AF_INET6] {
                assert_eq!(run(family, stream, 0), RET_ALLOW, "{family} default");
                assert_eq!(run(family, stream, u64::from(IPPROTO_TCP)), RET_ALLOW, "{family} TCP");
                for protocol in [IPPROTO_SCTP, IPPROTO_MPTCP, 17] {
                    assert_eq!(run(family, stream, protocol), refused, "{family} protocol {protocol}");
                }
            }
            assert_eq!(run(AF_NETLINK, 3, 0), RET_ALLOW, "NETLINK_ROUTE");
            assert_eq!(run(AF_NETLINK, 3, NETLINK_AUDIT), refused, "another netlink family");
        }
    }

    #[test]
    fn scopes_and_the_attribute_follow_the_landlock_abi() {
        assert_eq!(scopes(5), 0);
        assert_eq!(scopes(6), SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL);
        assert_eq!(scopes(7), SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL);
        assert_eq!([1, 3, 4, 5, 6, 7].map(ruleset_attr_size), [8, 8, 16, 16, 24, 24]);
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
