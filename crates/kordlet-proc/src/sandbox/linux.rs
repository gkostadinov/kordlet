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
//! `io_uring_setup`, with `EACCES`; `socketpair` stays. Landlock filters TCP by port, not by address, and seccomp cannot
//! read the address `connect` is given, so in the worker's network namespace a TCP stream may connect to any host on
//! the egress proxy's (random, per session) port: the helper closes that with a network namespace of the session's own
//! where the node can make one (below). Where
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
//!
//! # A network namespace of the session's own
//!
//! Landlock's port rules cannot tell the egress proxy on loopback from any other host on the same port. So when the
//! helper is given [`NetnsHooks`] (the `kordlet` binary gives them; the network crate alone binds and connects
//! sockets), a loopback-only session with ports ([`netns_ports`]) runs in a user and network namespace of its own
//! (`unshare(CLONE_NEWUSER | CLONE_NEWNET)`, unprivileged): its only interface is its own loopback, brought up by the
//! child before it restricts itself, where a listener bound for each of the profile's ports is relayed by a forwarder
//! process of the helper's, which stays in the worker's namespace, to the same port on the worker's loopback (the
//! egress proxy). Every outbound connection of the session must then go through the proxy; nothing else is routed.
//! The user namespace maps the worker's user and group to themselves only, and the program, started without new
//! privileges and not as root, keeps no capability in it. Where the namespace cannot be made (unprivileged user
//! namespaces off, AppArmor's `kernel.apparmor_restrict_unprivileged_userns` without a profile that allows this binary
//! `userns`, a service manager that restricts namespaces) the session runs as before, in the worker's namespace with
//! TCP filtered by port, and never fails for it: [`net_isolation`] says which a node gets, for its attestation. A node
//! whose last check said it has the namespace ([`netns_attested`]) requires it of every session with network
//! ([`SandboxProfile::require_netns`]): when one session's namespace cannot be made after all (the user namespace limit
//! reached, a failed `fork`, more ports than the cap) the helper fails with the reason and runs nothing
//! ([`netns_plan`], [`netns_fallback`]); without the requirement it says the reason on standard error and runs the
//! session in the worker's namespace.
//!
//! The session itself makes no namespace: its seccomp filter answers `unshare` and `clone` with a namespace flag
//! `EPERM`, and `clone3` (whose flags sit behind a pointer seccomp cannot read) `ENOSYS`, so the C library falls back
//! to `clone` ([`namespace_guard`]). It can neither use up `user.max_user_namespaces` for the other sessions nor give
//! the programs it starts a user namespace's capabilities.

#[cfg(target_os = "linux")]
pub use imp::*;

use super::profile::{NetPolicy, SandboxError, SandboxProfile};

/// What a session's own network namespace needs from the network crate, which alone binds and connects sockets.
#[derive(Clone, Copy)]
pub struct NetnsHooks {
    /// Run inside the session's new namespace, loopback up, before the session restricts itself: a TCP listener bound on
    /// `127.0.0.1:<port>`.
    #[cfg(unix)]
    pub listen: fn(u16) -> std::io::Result<std::os::fd::OwnedFd>,
    /// Run in a process of its own that stays in the worker's namespace: serves each listener, relaying every
    /// connection it accepts to the paired port on the worker's loopback. Returns only when it fails.
    #[cfg(unix)]
    pub relay: fn(Vec<(std::os::fd::OwnedFd, u16)>) -> std::io::Result<()>,
}

/// The most ports a session's own namespace forwards; a profile with more runs in the worker's namespace.
pub const NETNS_MAX_PORTS: usize = 16;

/// The loopback ports a session's own network namespace forwards to the worker's loopback: the profile's, sorted and
/// without repeats. Empty, so no namespace, unless the profile is loopback-only with ports (a session with network
/// reaching its egress proxy) and names at most [`NETNS_MAX_PORTS`].
pub fn netns_ports(profile: &SandboxProfile) -> Vec<u16> {
    if profile.is_bypass() || profile.net != NetPolicy::LoopbackOnly {
        return Vec::new();
    }
    let mut ports: Vec<u16> = profile.loopback_ports.iter().copied().filter(|p| *p != 0).collect();
    ports.sort_unstable();
    ports.dedup();
    if ports.len() > NETNS_MAX_PORTS {
        return Vec::new();
    }
    ports
}

/// The one line of a `uid_map` or `gid_map` that maps `id` to itself: all an unprivileged process may write for the
/// user namespace it made.
pub fn id_map(id: u32) -> String {
    format!("{id} {id} 1\n")
}

/// The steps of making a session's own network namespace, in order; a failure names the step.
pub const NETNS_STEPS: [&str; 6] = [
    "creating a user and network namespace",
    "denying setgroups in it",
    "mapping the user into it",
    "mapping the group into it",
    "bringing its loopback up",
    "binding the forwarded port in it",
];

/// Why a node cannot give a session its own network namespace, from the step that failed (an index of
/// [`NETNS_STEPS`]), its errno, and the kernel's switches as read from `/proc/sys`: AppArmor's restriction of
/// unprivileged user namespaces (`kernel.apparmor_restrict_unprivileged_userns`), Debian's
/// `kernel.unprivileged_userns_clone` and `user.max_user_namespaces`. Plain text without `|`, for the attestation.
pub fn netns_reason(
    step: usize,
    errno: i32,
    apparmor_restrict: Option<bool>,
    unprivileged_clone: Option<bool>,
    max_user_namespaces: Option<u64>,
) -> String {
    const EPERM: i32 = 1;
    const EACCES: i32 = 13;
    const ENOSPC: i32 = 28;
    const EINVAL: i32 = 22;
    let what = NETNS_STEPS.get(step).copied().unwrap_or("an unknown step");
    let denied = errno == EPERM || errno == EACCES;
    let why = if step == 0 && max_user_namespaces == Some(0) {
        "user.max_user_namespaces is 0".to_string()
    } else if step == 0 && errno == ENOSPC {
        "the user namespace limit is reached".to_string()
    } else if step == 0 && unprivileged_clone == Some(false) && denied {
        "kernel.unprivileged_userns_clone is 0".to_string()
    } else if apparmor_restrict == Some(true) && denied {
        "AppArmor restricts unprivileged user namespaces (kernel.apparmor_restrict_unprivileged_userns=1): an AppArmor \
         profile must allow this binary userns"
            .to_string()
    } else if step == 0 && errno == EINVAL {
        "the kernel refused the namespace flags".to_string()
    } else if step == 0 && denied {
        "the service manager or a seccomp filter refuses new namespaces".to_string()
    } else {
        format!("errno {errno}")
    };
    format!("{what} failed: {why}")
}

/// How a session with network is kept to its egress proxy on this node, for its attestation: `namespace` (a network
/// namespace of its own, only the proxy's port forwarded), or `port_only: <why>` (the worker's namespace, TCP filtered
/// by port, so any host on the proxy's port is reachable). `None` off Linux: Seatbelt filters by address. The answer
/// is kept for [`netns_attested`].
pub fn net_isolation() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let checked = imp::netns_check();
        let said = if checked.is_ok() {
            NETNS_SAID_NAMESPACE
        } else {
            NETNS_SAID_PORT_ONLY
        };
        NETNS_SAID.store(said, std::sync::atomic::Ordering::SeqCst);
        Some(match checked {
            Ok(()) => NET_ISOLATION_NAMESPACE.to_string(),
            Err(why) => format!("{NET_ISOLATION_PORT_ONLY}: {why}"),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// What this process's last [`net_isolation`] said: nothing yet (0), a namespace, or port only.
static NETNS_SAID: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const NETNS_SAID_NAMESPACE: u8 = 1;
#[cfg(target_os = "linux")]
const NETNS_SAID_PORT_ONLY: u8 = 2;

/// Whether this process's last [`net_isolation`] (the worker's route attestation, its egress canary) said its
/// sessions get a network namespace of their own: the worker then requires one of every session with network
/// ([`SandboxProfile::require_netns`]), so a node that attests the namespace never runs such a session without it.
/// False before any check, after one that said `port_only`, and off Linux.
pub fn netns_attested() -> bool {
    NETNS_SAID.load(std::sync::atomic::Ordering::SeqCst) == NETNS_SAID_NAMESPACE
}

/// How the helper starts a session's program ([`netns_plan`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetnsPlan {
    /// In the worker's network namespace: the profile needs no namespace of its own, or does not require one.
    Shared,
    /// In a network namespace of its own, these loopback ports forwarded ([`netns_ports`]).
    Own(Vec<u16>),
    /// In the worker's network namespace although the profile wants one of its own (more ports than the cap), which
    /// it does not require: the warning the helper writes to standard error first ([`netns_fallback`]).
    Fallback(String),
    /// Not at all: the profile requires a namespace of its own ([`SandboxProfile::require_netns`]) that the helper
    /// cannot give it; the reason ([`netns_refusal`]).
    Refuse(String),
}

/// Whether a namespace of its own is what keeps this profile to its ports: loopback-only, not a bypass, with a port
/// to forward. Any other (no network, unrestricted, loopback without ports) is as confined in the worker's.
fn wants_netns(profile: &SandboxProfile) -> bool {
    !profile.is_bypass() && profile.net == NetPolicy::LoopbackOnly && profile.loopback_ports.iter().any(|p| *p != 0)
}

/// How the helper starts a session's program, before it tries anything: in a namespace of its own when the profile
/// wants one and the network crate's listener and forwarder (`hooks`) are given; else refused, naming why, when the
/// profile requires one; else in the worker's namespace, with a warning naming why when the helper was given the hooks
/// but the profile has more ports than the cap.
pub fn netns_plan(profile: &SandboxProfile, hooks: bool) -> NetnsPlan {
    let ports = netns_ports(profile);
    if !ports.is_empty() && hooks {
        return NetnsPlan::Own(ports);
    }
    if !wants_netns(profile) || (!hooks && !profile.require_netns) {
        return NetnsPlan::Shared;
    }
    let why = if ports.is_empty() {
        let mut named: Vec<u16> = profile.loopback_ports.iter().copied().filter(|p| *p != 0).collect();
        named.sort_unstable();
        named.dedup();
        format!(
            "the profile opens {} loopback ports, more than the {NETNS_MAX_PORTS} a session's own namespace forwards",
            named.len()
        )
    } else {
        "this helper cannot forward a session's ports (it was not given the network crate's hooks)".to_string()
    };
    match netns_fallback(profile, &why) {
        Ok(warning) => NetnsPlan::Fallback(warning),
        Err(refusal) => NetnsPlan::Refuse(refusal),
    }
}

/// Why a session that requires its own network namespace was not started: that the node attests one, and the cause.
/// The helper reports it as `sandbox setup failed: ...`, which the job's failure carries as a sandbox problem.
pub fn netns_refusal(why: &str) -> String {
    format!(
        "this node attests a network namespace of each session's own, and this session's could not be made, so it was \
         not started: {why}"
    )
}

/// What the helper does when a session's own namespace could not be made after it tried (`why`): with
/// [`SandboxProfile::require_netns`] the refusal ([`netns_refusal`]), so nothing runs; without, the warning it writes
/// to standard error before the program runs in the worker's namespace, TCP filtered by port only. Either way the
/// cause is said.
pub fn netns_fallback(profile: &SandboxProfile, why: &str) -> Result<String, String> {
    if profile.require_netns {
        Err(netns_refusal(why))
    } else {
        Ok(format!(
            "kordlet sandbox-exec: the session's own network namespace could not be made, so it runs in the worker's, \
             TCP filtered by port only: {why}"
        ))
    }
}

/// [`net_isolation`] of a node whose sessions get a network namespace of their own.
pub const NET_ISOLATION_NAMESPACE: &str = "namespace";
/// The start of [`net_isolation`] of a node whose sessions share the worker's network namespace.
pub const NET_ISOLATION_PORT_ONLY: &str = "port_only";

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
/// UDP, ICMP, a raw or packet socket) answers `EACCES`. No namespace is made ([`namespace_guard`]). Every other call is
/// allowed, `socketpair` (whose two ends reach nothing outside) among them.
pub fn unix_socket_program(arch: u32, socket_nr: u32) -> Vec<Insn> {
    guarded(
        arch,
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
        ],
    )
}

/// The seccomp program of a session without network (a replay's tools), for the architecture `arch` whose `socket`
/// call is `socket_nr`: another architecture is stopped; `socket` and `io_uring_setup` (and any x32 call) answer
/// `EACCES`; no namespace is made ([`namespace_guard`]); everything else is allowed.
pub fn socket_program(arch: u32, socket_nr: u32) -> Vec<Insn> {
    guarded(
        arch,
        vec![
            /* 0 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARCH),
            /* 1 */ insn(BPF_JEQ_K, 1, 0, arch),
            /* 2 */ insn(BPF_RET_K, 0, 0, RET_KILL_PROCESS),
            /* 3 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_NR),
            /* 4 */ insn(BPF_JGE_K, 3, 0, X32_SYSCALL_BIT),
            /* 5 */ insn(BPF_JEQ_K, 2, 0, socket_nr),
            /* 6 */ insn(BPF_JEQ_K, 1, 0, SYS_IO_URING_SETUP),
            /* 7 */ insn(BPF_RET_K, 0, 0, RET_ALLOW),
            /* 8 */ insn(BPF_RET_K, 0, 0, RET_ERRNO | EACCES),
        ],
    )
}

/// `BPF_JMP | BPF_JSET | BPF_K`: jumps on `acc & k != 0`.
pub const BPF_JSET_K: u16 = 0x45;
/// `EPERM`.
pub const EPERM: u32 = 1;
/// `ENOSYS`.
pub const ENOSYS: u32 = 38;
/// The namespace flags of `clone`: `CLONE_NEWNS`, `CLONE_NEWCGROUP`, `CLONE_NEWUTS`, `CLONE_NEWIPC`, `CLONE_NEWUSER`,
/// `CLONE_NEWPID` and `CLONE_NEWNET`. Its low byte is the exit signal, so `CLONE_NEWTIME` (`0x80`) is none there.
pub const CLONE_NAMESPACES: u32 = 0x7e02_0000;
/// The namespace flags of `unshare`: [`CLONE_NAMESPACES`] and `CLONE_NEWTIME`.
pub const UNSHARE_NAMESPACES: u32 = CLONE_NAMESPACES | 0x80;
/// `clone3`, the same number on x86-64 and arm64.
pub const SYS_CLONE3: u32 = 435;

/// The `clone` and `unshare` numbers of an architecture (its `AUDIT_ARCH_*`): x86-64 and arm64, the ones this builds
/// for. Both take their flags as the first argument there.
pub fn namespace_calls(arch: u32) -> Option<(u32, u32)> {
    match arch {
        0xc000_003e => Some((56, 272)),
        0xc000_00b7 => Some((220, 97)),
        _ => None,
    }
}

/// The part of a session's seccomp program that keeps it from making a namespace, entered and left with the call's
/// number loaded: `unshare` with any of [`UNSHARE_NAMESPACES`] and `clone` with any of [`CLONE_NAMESPACES`] answer
/// `EPERM`, as the kernel answers a process without the capability; `clone3`, whose flags sit behind a pointer the
/// filter cannot read, answers `ENOSYS`, so glibc falls back to `clone` (musl never uses it). A thread, `fork`, `vfork`
/// and `posix_spawn` carry no namespace flag and pass. A session that cannot make a user namespace can neither use up
/// `user.max_user_namespaces`, which other sessions' namespaces need, nor give the programs it starts a namespace's
/// capabilities (the kernel surface Ubuntu's restriction of unprivileged user namespaces exists to remove). Empty for
/// an architecture [`namespace_calls`] does not know.
pub fn namespace_guard(arch: u32) -> Vec<Insn> {
    let Some((clone, unshare)) = namespace_calls(arch) else {
        return Vec::new();
    };
    vec![
        /* 0 */ insn(BPF_JEQ_K, 0, 1, SYS_CLONE3),
        /* 1 */ insn(BPF_RET_K, 0, 0, RET_ERRNO | ENOSYS),
        /* 2 */ insn(BPF_JEQ_K, 0, 2, unshare),
        /* 3 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG0_LOW),
        /* 4 */ insn(BPF_JSET_K, 3, 4, UNSHARE_NAMESPACES),
        /* 5 */ insn(BPF_JEQ_K, 0, 4, clone),
        /* 6 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_ARG0_LOW),
        /* 7 */ insn(BPF_JSET_K, 0, 1, CLONE_NAMESPACES),
        /* 8 */ insn(BPF_RET_K, 0, 0, RET_ERRNO | EPERM),
        /* 9 */ insn(BPF_LD_W_ABS, 0, 0, SECCOMP_NR),
    ]
}

/// `program` (whose first four instructions check the architecture and load the call's number, and whose jumps all
/// stay on their side of that point) with [`namespace_guard`] after them.
fn guarded(arch: u32, mut program: Vec<Insn>) -> Vec<Insn> {
    let tail = program.split_off(4);
    program.extend(namespace_guard(arch));
    program.extend(tail);
    program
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
            BPF_JSET_K => pc += usize::from(if acc & i.k != 0 { i.jt } else { i.jf }),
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
    use super::NetnsHooks;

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

    /// The seccomp program of a session without network on this architecture ([`super::socket_program`]).
    pub fn socket_filter() -> Vec<libc::sock_filter> {
        super::socket_program(AUDIT_ARCH, libc::SYS_socket as u32)
            .into_iter()
            .map(|i| bpf(i.code, i.jt, i.jf, i.k))
            .collect()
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

    // ------------------------------------------------------------------------------- the session's own namespace

    /// `SIOCGIFFLAGS` and `SIOCSIFFLAGS`, the same on every Linux architecture this builds for.
    const SIOCGIFFLAGS: u32 = 0x8913;
    const SIOCSIFFLAGS: u32 = 0x8914;
    /// `IFF_UP`.
    const IFF_UP: libc::c_short = 0x1;

    /// `struct ifreq` with its flags member: the name, the flags, and the rest of the union (40 bytes in all).
    #[repr(C)]
    struct IfreqFlags {
        name: [u8; 16],
        flags: libc::c_short,
        _rest: [u8; 22],
    }

    /// Brings the `lo` interface of this process's network namespace up. Only `socket`, `ioctl` and `close`, so it may
    /// run in the child of a multi-threaded process.
    ///
    /// Not a network socket in the sense of the rule that only `kordlet-net` binds or connects one
    /// (`xtask/src/boundaries.rs`, `sockets-only-in-net`): the datagram socket is never bound, connected or sent on; it
    /// is the handle `SIOCSIFFLAGS` needs, in the session's new namespace, whose only interface is that loopback.
    fn loopback_up() -> io::Result<()> {
        // SAFETY: plain system calls on a socket this function owns and a local request structure.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut req = IfreqFlags {
                name: [0; 16],
                flags: 0,
                _rest: [0; 22],
            };
            req.name[..2].copy_from_slice(b"lo");
            if libc::ioctl(fd.as_raw_fd(), SIOCGIFFLAGS as _, &mut req as *mut IfreqFlags) < 0 {
                return Err(io::Error::last_os_error());
            }
            req.flags |= IFF_UP;
            if libc::ioctl(fd.as_raw_fd(), SIOCSIFFLAGS as _, &req as *const IfreqFlags) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Writes `bytes` to a `/proc` file in one `write`, with `open`, `write` and `close` only (async-signal-safe).
    fn write_proc(path: &std::ffi::CStr, bytes: &[u8]) -> io::Result<()> {
        // SAFETY: a NUL-terminated path and a live buffer; the descriptor is closed before returning.
        unsafe {
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let written = libc::write(fd, bytes.as_ptr().cast(), bytes.len());
            let error = io::Error::last_os_error();
            libc::close(fd);
            if written != bytes.len() as isize {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Moves the calling (single-threaded) process into a new user and network namespace, maps the given user and
    /// group (written before as [`super::id_map`] lines) to themselves, and brings the new loopback up. Only system
    /// calls, so it may also run in the child of a multi-threaded process. On failure: the index of the step
    /// ([`super::NETNS_STEPS`]) and its error.
    fn enter_own_netns(uid_map: &[u8], gid_map: &[u8]) -> Result<(), (usize, io::Error)> {
        // SAFETY: unshare takes flags only.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
            return Err((0, io::Error::last_os_error()));
        }
        match write_proc(c"/proc/self/setgroups", b"deny") {
            Err(e) if e.raw_os_error() != Some(libc::ENOENT) => return Err((1, e)),
            _ => {}
        }
        write_proc(c"/proc/self/uid_map", uid_map).map_err(|e| (2, e))?;
        write_proc(c"/proc/self/gid_map", gid_map).map_err(|e| (3, e))?;
        loopback_up().map_err(|e| (4, e))
    }

    /// The kernel's switches that decide whether an unprivileged process may make a user namespace.
    fn userns_switches() -> (Option<bool>, Option<bool>, Option<u64>) {
        let read = |p: &str| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
        (
            read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").map(|v| v != "0"),
            read("/proc/sys/kernel/unprivileged_userns_clone").map(|v| v != "0"),
            read("/proc/sys/user/max_user_namespaces").and_then(|v| v.parse().ok()),
        )
    }

    /// The reason of a failed step, with the kernel's switches.
    fn reason(step: usize, error: &io::Error) -> String {
        let (apparmor, clone, max) = userns_switches();
        super::netns_reason(step, error.raw_os_error().unwrap_or(0), apparmor, clone, max)
    }

    /// Whether this node can give a session a user and network namespace of its own: a throwaway child makes one,
    /// maps its user and brings its loopback up, then ends; nothing else changes. Only system calls in the child, so
    /// any process may call it (the worker's attestation does). The reason names the step that failed and the switch
    /// that likely refused it ([`super::netns_reason`]).
    pub fn netns_check() -> Result<(), String> {
        // SAFETY: geteuid and getegid cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid_map, gid_map) = (super::id_map(uid), super::id_map(gid));
        let mut pipe = [0; 2];
        // SAFETY: pipe2 writes two descriptors into a local array; fork's child makes only system calls (no
        // allocation, no lock) before _exit; the parent closes both descriptors and reaps the child.
        unsafe {
            if libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return Err(format!("no pipe: {}", io::Error::last_os_error()));
            }
            let child = libc::fork();
            if child < 0 {
                let error = io::Error::last_os_error();
                libc::close(pipe[0]);
                libc::close(pipe[1]);
                return Err(format!("no fork: {error}"));
            }
            if child == 0 {
                libc::close(pipe[0]);
                if let Err((step, error)) = enter_own_netns(uid_map.as_bytes(), gid_map.as_bytes()) {
                    let errno = error.raw_os_error().unwrap_or(0).to_le_bytes();
                    let report = [step as u8, errno[0], errno[1], errno[2], errno[3]];
                    libc::write(pipe[1], report.as_ptr().cast(), report.len());
                    libc::_exit(1);
                }
                libc::_exit(0);
            }
            libc::close(pipe[1]);
            let mut report = [0u8; 5];
            let mut got = 0usize;
            while got < report.len() {
                let n = libc::read(pipe[0], report[got..].as_mut_ptr().cast(), report.len() - got);
                if n > 0 {
                    got += n as usize;
                } else if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                } else {
                    break;
                }
            }
            libc::close(pipe[0]);
            let mut status = 0;
            while libc::waitpid(child, &mut status, 0) < 0 {
                if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            if got == report.len() {
                let errno = i32::from_le_bytes([report[1], report[2], report[3], report[4]]);
                return Err(reason(usize::from(report[0]), &io::Error::from_raw_os_error(errno)));
            }
            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err("the namespace check ended without a report".into())
            }
        }
    }

    /// A pair of connected `AF_UNIX` sequenced-packet sockets (close-on-exec), between the helper and its child.
    ///
    /// Not a network socket in the sense of `sockets-only-in-net` (`xtask/src/boundaries.rs`): an unnamed pair has no
    /// address, so nothing but its two ends, both this helper's, can reach it; like a pipe, it only carries the
    /// listeners `kordlet-net` bound from the child to the helper.
    fn packet_pair() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: socketpair writes two new descriptors into a local array.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just made and are owned by nobody else.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    /// The control buffer of a message that carries up to [`super::NETNS_MAX_PORTS`] descriptors, aligned for
    /// `cmsghdr`.
    fn control_buffer() -> Vec<u64> {
        // SAFETY: CMSG_SPACE is arithmetic.
        let bytes =
            unsafe { libc::CMSG_SPACE((super::NETNS_MAX_PORTS * std::mem::size_of::<libc::c_int>()) as u32) } as usize;
        vec![0u64; bytes.div_ceil(8)]
    }

    /// Sends one message, with descriptors (`SCM_RIGHTS`) when `fds` is not empty.
    fn send_message(sock: &OwnedFd, bytes: &[u8], fds: &[libc::c_int]) -> io::Result<()> {
        if fds.len() > super::NETNS_MAX_PORTS {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many descriptors"));
        }
        let mut control = control_buffer();
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        // SAFETY: the message header points at live locals: one I/O vector over `bytes` and a control buffer large
        // enough for `fds`, whose header and data are written through the CMSG macros inside it.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if !fds.is_empty() {
                let data = std::mem::size_of_val(fds);
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = libc::CMSG_SPACE(data as u32) as _;
                let header = libc::CMSG_FIRSTHDR(&msg);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(data as u32) as _;
                std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(header).cast::<libc::c_int>(), fds.len());
            }
            loop {
                let sent = libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
                if sent >= 0 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            }
        }
    }

    /// Receives one message and the descriptors it carries (close-on-exec). An empty message: the other end closed.
    fn recv_message(sock: &OwnedFd) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
        let mut buf = vec![0u8; 1024];
        let mut control = control_buffer();
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: the message header points at live locals; the kernel fills at most their lengths, and the CMSG
        // macros walk only the control length it reports.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = (control.len() * 8) as _;
            let got = loop {
                let got = libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
                if got >= 0 {
                    break got as usize;
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            };
            let mut fds = Vec::new();
            let mut header = libc::CMSG_FIRSTHDR(&msg);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(header).cast::<libc::c_int>();
                    let len = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..len / std::mem::size_of::<libc::c_int>() {
                        fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                    }
                }
                header = libc::CMSG_NXTHDR(&msg, header);
            }
            if msg.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(io::Error::other("descriptors were cut off"));
            }
            buf.truncate(got);
            Ok((buf, fds))
        }
    }

    /// The child's report that its namespace is ready: the listeners ride with it.
    const NETNS_READY: &[u8] = b"ready";
    /// The helper's word that the forwarder runs: the child may restrict itself and start the program.
    const NETNS_GO: &[u8] = b"go";
    /// The start of the child's report that it could not make its namespace, followed by the reason.
    const NETNS_FAILED: &[u8] = b"failed: ";

    /// How the helper starts the session's program.
    enum Start<'a> {
        /// In the worker's network namespace.
        Shared,
        /// In a network namespace of its own, these ports forwarded; the profile says whether it may fall back.
        OwnNamespace(&'a NetnsHooks, &'a [u16], &'a SandboxProfile),
    }

    impl Ruleset {
        /// In the child, after `fork`, signals back to their defaults: restricts itself and execs the program, or ends
        /// with 125.
        ///
        /// SAFETY: call only in a single-threaded child; `program` and `pointers` must be a NUL-terminated program
        /// name and argument vector that outlive the call.
        unsafe fn exec_restricted(&self, program: &std::ffi::CStr, pointers: &[*const libc::c_char]) -> ! {
            unsafe {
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
        }

        /// Forks the session's child in a network namespace of its own: the child makes the namespace, binds a
        /// listener for each port in it (`hooks.listen`) and hands them over; the helper forks the forwarder
        /// (`hooks.relay`, in the worker's namespace) and tells the child to go on, which restricts itself and execs
        /// the program. Returns the child and the forwarder, or why there is no namespace, with nothing left running.
        ///
        /// SAFETY: call only in the single-threaded helper, the forwarded signals held; `program` and `pointers` as for
        /// [`Ruleset::exec_restricted`].
        unsafe fn fork_in_own_netns(
            &self,
            hooks: &NetnsHooks,
            ports: &[u16],
            program: &std::ffi::CStr,
            pointers: &[*const libc::c_char],
        ) -> Result<(libc::pid_t, libc::pid_t), String> {
            let (here, there) = packet_pair().map_err(|e| format!("no socket pair: {e}"))?;
            // SAFETY (the block): fork in a single-threaded process; each side owns what it keeps of the pair.
            unsafe {
                let helper = libc::getpid();
                let child = libc::fork();
                if child < 0 {
                    return Err(format!("no fork: {}", io::Error::last_os_error()));
                }
                if child == 0 {
                    drop(here);
                    reset_signals_for_exec();
                    let (uid, gid) = (libc::geteuid(), libc::getegid());
                    let made = enter_own_netns(super::id_map(uid).as_bytes(), super::id_map(gid).as_bytes())
                        .map_err(|(step, e)| reason(step, &e))
                        .and_then(|()| {
                            ports
                                .iter()
                                .map(|port| (hooks.listen)(*port))
                                .collect::<io::Result<Vec<OwnedFd>>>()
                                .map_err(|e| reason(5, &e))
                        });
                    let listeners = match made {
                        Ok(listeners) => listeners,
                        Err(why) => {
                            let mut report = NETNS_FAILED.to_vec();
                            report.extend_from_slice(why.as_bytes());
                            let _ = send_message(&there, &report, &[]);
                            libc::_exit(0);
                        }
                    };
                    let raw: Vec<libc::c_int> = listeners.iter().map(AsRawFd::as_raw_fd).collect();
                    if send_message(&there, NETNS_READY, &raw).is_err() {
                        libc::_exit(125);
                    }
                    drop(listeners);
                    match recv_message(&there) {
                        Ok((word, _)) if word == NETNS_GO => {}
                        _ => libc::_exit(125),
                    }
                    drop(there);
                    self.exec_restricted(program, pointers);
                }
                drop(there);
                let end = |pids: &[libc::pid_t], why: String| -> Result<(libc::pid_t, libc::pid_t), String> {
                    for pid in pids {
                        libc::kill(*pid, libc::SIGKILL);
                        let mut status = 0;
                        while libc::waitpid(*pid, &mut status, 0) < 0
                            && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {}
                    }
                    Err(why)
                };
                let (report, listeners) = match recv_message(&here) {
                    Ok(got) => got,
                    Err(e) => return end(&[child], format!("no report from the child: {e}")),
                };
                if report != NETNS_READY || listeners.len() != ports.len() {
                    let why = match report.strip_prefix(NETNS_FAILED) {
                        Some(why) => String::from_utf8_lossy(why).into_owned(),
                        None if report.is_empty() => "the child ended before it reported".into(),
                        None => "the child's report was malformed".into(),
                    };
                    return end(&[child], why);
                }
                let relay = libc::fork();
                if relay < 0 {
                    return end(
                        &[child],
                        format!("no fork for the forwarder: {}", io::Error::last_os_error()),
                    );
                }
                if relay == 0 {
                    // The forwarder: ends with the helper, ignores what the worker sends the session (the program
                    // still reaches its proxy while it winds down), and serves the listeners until killed.
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 || libc::getppid() != helper {
                        libc::_exit(0);
                    }
                    for signal in FORWARDED {
                        libc::signal(signal, libc::SIG_IGN);
                    }
                    drop(here);
                    let pairs: Vec<(OwnedFd, u16)> = listeners.into_iter().zip(ports.iter().copied()).collect();
                    let served = (hooks.relay)(pairs);
                    if let Err(e) = served {
                        eprintln!("kordlet sandbox-exec: the session's loopback forwarder stopped: {e}");
                    }
                    libc::_exit(0);
                }
                drop(listeners);
                if let Err(e) = send_message(&here, NETNS_GO, &[]) {
                    return end(&[child, relay], format!("the child did not take the go: {e}"));
                }
                Ok((child, relay))
            }
        }

        /// Runs `argv` under the ruleset below a reaper, in the helper (single-threaded, so it may fork and then do
        /// anything in the child). The helper makes itself a child subreaper and forks; the child restricts itself and
        /// execs the program; the helper waits on every process that ends below it (`waitpid(-1)`), so what the
        /// program's tools orphan or detach is reaped as it ends instead of staying a zombie under a program that never
        /// waits for it (Node's and tokio's runtimes do not), and passes the program the signals it is sent
        /// ([`FORWARDED`]). When the program ends the helper ends the same way: with its exit code, or by the same
        /// signal. The helper itself is never restricted; it runs no code but this loop.
        ///
        /// Given `netns` and a profile whose [`super::netns_ports`] are not empty, the child first moves into a user and
        /// network namespace of its own whose loopback ports are forwarded to the worker's by a forwarder process below
        /// the helper ([`Ruleset::fork_in_own_netns`]), which the helper kills when the program ends. When the namespace
        /// cannot be made the helper says why on standard error and, unless the profile requires the namespace
        /// ([`SandboxProfile::require_netns`]), runs the program in the worker's namespace, as without `netns`; a
        /// profile that requires it fails with the reason and runs nothing ([`super::netns_plan`],
        /// [`super::netns_fallback`]).
        pub fn run_below_reaper_in(
            &self,
            argv: &[std::ffi::OsString],
            netns: Option<&NetnsHooks>,
            profile: &SandboxProfile,
        ) -> Result<i32, SandboxError> {
            match (super::netns_plan(profile, netns.is_some()), netns) {
                (super::NetnsPlan::Own(ports), Some(hooks)) => {
                    self.reap(argv, Start::OwnNamespace(hooks, &ports, profile))
                }
                (super::NetnsPlan::Refuse(why), _) => Err(io::Error::other(why).into()),
                (super::NetnsPlan::Fallback(warning), _) => {
                    eprintln!("{warning}");
                    self.reap(argv, Start::Shared)
                }
                _ => self.reap(argv, Start::Shared),
            }
        }

        /// [`Ruleset::run_below_reaper_in`] without a namespace of the session's own.
        pub fn run_below_reaper(&self, argv: &[std::ffi::OsString]) -> Result<i32, SandboxError> {
            self.reap(argv, Start::Shared)
        }

        fn reap(&self, argv: &[std::ffi::OsString], start: Start<'_>) -> Result<i32, SandboxError> {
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
                let mut relay: libc::pid_t = 0;
                let own = match start {
                    Start::OwnNamespace(hooks, ports, profile) => {
                        match self.fork_in_own_netns(hooks, ports, program, &pointers) {
                            Ok(started) => Some(started),
                            // Said either way; refused when the node attests the namespace, so nothing runs where
                            // any host on the proxy's port is reachable.
                            Err(why) => match super::netns_fallback(profile, &why) {
                                Ok(warning) => {
                                    eprintln!("{warning}");
                                    None
                                }
                                Err(refusal) => {
                                    libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
                                    return Err(io::Error::other(refusal).into());
                                }
                            },
                        }
                    }
                    Start::Shared => None,
                };
                let child = match own {
                    Some((child, forwarder)) => {
                        relay = forwarder;
                        child
                    }
                    // No namespace of its own (none asked for, or none could be made): the worker's, TCP filtered by
                    // port, as the attestation says (`super::net_isolation`).
                    None => libc::fork(),
                };
                if child < 0 {
                    let error = io::Error::last_os_error();
                    libc::sigprocmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
                    return Err(error.into());
                }
                if child == 0 {
                    reset_signals_for_exec();
                    self.exec_restricted(program, &pointers);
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
                    if ended == relay {
                        // Reaped already: never signal its number again.
                        relay = 0;
                    }
                    if ended != child {
                        continue;
                    }
                    if relay > 0 {
                        // The program ended: its forwarder goes with it.
                        libc::kill(relay, libc::SIGKILL);
                        let mut gone = 0;
                        while libc::waitpid(relay, &mut gone, 0) < 0
                            && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {}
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

        // SANDBOX-NETNS-REVIEW-01: the namespace guard's numbers are this architecture's.
        #[test]
        fn the_namespace_guard_knows_this_architectures_calls() {
            assert_eq!(
                super::super::namespace_calls(AUDIT_ARCH),
                Some((libc::SYS_clone as u32, libc::SYS_unshare as u32))
            );
            assert_eq!(libc::SYS_clone3 as u32, super::super::SYS_CLONE3);
            assert_eq!(
                libc::CLONE_NEWUSER as u32 & super::super::CLONE_NAMESPACES,
                libc::CLONE_NEWUSER as u32
            );
            assert_eq!(
                libc::CLONE_NEWNET as u32 & super::super::CLONE_NAMESPACES,
                libc::CLONE_NEWNET as u32
            );
            assert_eq!(libc::ENOSYS as u32, super::super::ENOSYS);
        }

        // SANDBOX-NETNS-REVIEW-01 (MEDIUM): under the filter of a session with network and of one without, `unshare`
        // with a namespace flag answers EPERM and `clone3` ENOSYS, while a thread, a fork and a started program work.
        #[test]
        fn a_sandboxed_program_makes_no_namespace_but_threads_and_forks() {
            let script = "import ctypes, os, subprocess, threading\n\
                          libc = ctypes.CDLL(None, use_errno=True)\n\
                          def errno_of(r):\n\
                          \x20   return 0 if r == 0 else ctypes.get_errno()\n\
                          print(errno_of(libc.unshare(0x10000000)), errno_of(libc.unshare(0x40000000)))\n\
                          print(errno_of(libc.unshare(0x200)), errno_of(libc.syscall(435, None, 0)))\n\
                          out = []\n\
                          t = threading.Thread(target=lambda: out.append('ok')); t.start(); t.join()\n\
                          pid = os.fork()\n\
                          if pid == 0: os._exit(0)\n\
                          print(out[0], os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))\n\
                          print(subprocess.run(['true']).returncode, flush=True)\n";
            let dir = tempfile::tempdir().unwrap();
            let ws = real(dir.path());
            for profile in [
                SandboxProfile::workspace_write(&ws, vec![]).with_loopback_port(9),
                SandboxProfile::replay(&ws),
            ] {
                let argv: Vec<std::ffi::OsString> = vec!["python3".into(), "-I".into(), "-c".into(), script.into()];
                let mut command = match command_in_process(&profile, &argv) {
                    Ok(c) => c,
                    Err(e) => {
                        assert!(e.is_unsupported(), "{e}");
                        return;
                    }
                };
                let out = command.output().unwrap();
                assert!(out.status.success(), "{:?}: {out:?}", profile.net);
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    "1 1\n0 38\nok 0\n0\n",
                    "{:?}: {out:?}",
                    profile.net
                );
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

        // SANDBOX-NETNS-01: the child hands the helper its listeners over a sequenced-packet pair: the message and each
        // descriptor arrive, close-on-exec, and an ended peer reads as an empty message.
        #[test]
        fn descriptors_pass_between_the_helper_and_its_child() {
            use std::io::{Read as _, Write as _};
            let (a, b) = packet_pair().unwrap();
            let file = tempfile::tempfile().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let held = fs::File::open(dir.path()).unwrap();
            send_message(&a, NETNS_READY, &[file.as_raw_fd(), held.as_raw_fd()]).unwrap();
            let (said, fds) = recv_message(&b).unwrap();
            assert_eq!(said, NETNS_READY);
            assert_eq!(fds.len(), 2);
            // SAFETY: fcntl on a descriptor this test owns.
            let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
            assert!(flags & libc::FD_CLOEXEC != 0);
            let mut passed = fs::File::from(fds.into_iter().next().unwrap());
            passed.write_all(b"through").unwrap();
            let mut original = file;
            std::io::Seek::rewind(&mut original).unwrap();
            let mut text = String::new();
            original.read_to_string(&mut text).unwrap();
            assert_eq!(text, "through");
            drop(a);
            assert!(recv_message(&b).unwrap().0.is_empty(), "an ended peer");
            let too_many = vec![held.as_raw_fd(); super::super::NETNS_MAX_PORTS + 1];
            let (c, _d) = packet_pair().unwrap();
            assert!(send_message(&c, NETNS_READY, &too_many).is_err());
        }

        // SANDBOX-NETNS-01: the check makes a throwaway namespace in a child and leaves this process where it was; where
        // it cannot, the reason names the step.
        #[test]
        fn the_namespace_check_leaves_this_process_in_its_namespace() {
            let before = fs::read_link("/proc/self/ns/net").unwrap();
            match netns_check() {
                Ok(()) => eprintln!("this node can make a network namespace of a session's own"),
                Err(why) => {
                    eprintln!("no namespace here: {why}");
                    assert!(
                        super::super::NETNS_STEPS.iter().any(|s| why.starts_with(s))
                            || why.starts_with("no ")
                            || why.starts_with("the namespace check"),
                        "{why}"
                    );
                }
            }
            assert_eq!(fs::read_link("/proc/self/ns/net").unwrap(), before);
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

    // SANDBOX-NETNS-REVIEW-01 (MEDIUM): under both session programs, with network and without, `unshare` and `clone`
    // with a namespace flag answer EPERM and `clone3` ENOSYS, on x86-64 and arm64; `clone` for a thread, a fork or a
    // vfork-style spawn, `unshare` of a non-namespace flag, and other calls behave as before (the socket checks of the
    // programs are unchanged). Only the low half of the flags is read, as the kernel's `clone` does.
    #[test]
    fn neither_session_program_lets_the_session_make_a_namespace() {
        const CLONE_NEWNS: u64 = 0x0002_0000;
        const CLONE_NEWCGROUP: u64 = 0x0200_0000;
        const CLONE_NEWUTS: u64 = 0x0400_0000;
        const CLONE_NEWIPC: u64 = 0x0800_0000;
        const CLONE_NEWUSER: u64 = 0x1000_0000;
        const CLONE_NEWPID: u64 = 0x2000_0000;
        const CLONE_NEWNET: u64 = 0x4000_0000;
        const CLONE_NEWTIME: u64 = 0x80;
        const SIGCHLD: u64 = 17;
        // glibc's pthread_create and posix_spawn, and fork.
        const THREAD: u64 = 0x003d_0f00;
        const SPAWN: u64 = 0x4100 | SIGCHLD;
        const FORK: u64 = 0x0120_0000 | SIGCHLD;
        // (AUDIT_ARCH_*, socket, clone, unshare, getpid)
        for (arch, socket, clone, unshare, getpid) in
            [(0xc000_003e_u32, 41, 56, 272, 39), (0xc000_00b7, 198, 220, 97, 172)]
        {
            for (name, program) in [
                ("networked", unix_socket_program(arch, socket)),
                ("offline", socket_program(arch, socket)),
            ] {
                let run = |nr: u32, arg0: u64| evaluate(&program, arch, nr, arg0);
                let refused = RET_ERRNO | EPERM;
                for flag in [
                    CLONE_NEWUSER,
                    CLONE_NEWNET,
                    CLONE_NEWNS,
                    CLONE_NEWPID,
                    CLONE_NEWIPC,
                    CLONE_NEWUTS,
                    CLONE_NEWCGROUP,
                    CLONE_NEWUSER | CLONE_NEWNET,
                ] {
                    assert_eq!(run(unshare, flag), refused, "{name} unshare {flag:#x}");
                    assert_eq!(run(clone, flag | SIGCHLD), refused, "{name} clone {flag:#x}");
                    assert_eq!(
                        run(clone, 0xffff_ffff_0000_0000 | flag),
                        refused,
                        "{name} high bits {flag:#x}"
                    );
                }
                assert_eq!(run(unshare, CLONE_NEWTIME), refused, "{name} unshare CLONE_NEWTIME");
                assert_eq!(run(SYS_CLONE3, 0), RET_ERRNO | ENOSYS, "{name} clone3");
                for flags in [THREAD, SPAWN, FORK, SIGCHLD, CLONE_NEWTIME | SIGCHLD] {
                    assert_eq!(run(clone, flags), RET_ALLOW, "{name} clone {flags:#x}");
                }
                assert_eq!(run(unshare, 0x200), RET_ALLOW, "{name} unshare CLONE_FS");
                assert_eq!(run(getpid, 0), RET_ALLOW, "{name} getpid");
                assert_eq!(
                    run(X32_SYSCALL_BIT | unshare, CLONE_NEWUSER),
                    RET_ERRNO | EACCES,
                    "{name} x32"
                );
                assert_eq!(
                    evaluate(&program, 0x4000_0003, clone, 0),
                    RET_KILL_PROCESS,
                    "{name} i386"
                );
            }
            let offline = socket_program(arch, socket);
            assert_eq!(evaluate(&offline, arch, socket, u64::from(AF_INET)), RET_ERRNO | EACCES);
            assert_eq!(evaluate(&offline, arch, SYS_IO_URING_SETUP, 0), RET_ERRNO | EACCES);
        }
        assert!(namespace_guard(0x4000_0003).is_empty());
    }

    // SANDBOX-NETNS-REVIEW-01 (MEDIUM): a profile that requires its own namespace is refused, naming why, when the
    // helper cannot give one (more ports than the cap, no hooks); one that does not require it, or needs none (no
    // network, no port, a bypass), runs in the worker's namespace. A failed attempt is refused with the cause under
    // the requirement and said as a warning without it. The requirement survives the profile file and is absent from
    // the JSON of a profile without it.
    #[test]
    fn a_required_namespace_is_never_silently_dropped() {
        let ws = std::path::Path::new("/w");
        let one = SandboxProfile::workspace_write(ws, vec![]).with_loopback_port(4321);
        assert_eq!(netns_plan(&one, true), NetnsPlan::Own(vec![4321]));
        assert_eq!(netns_plan(&one, false), NetnsPlan::Shared);
        let required = one.clone().with_netns_required(true);
        assert_eq!(netns_plan(&required, true), NetnsPlan::Own(vec![4321]));
        match netns_plan(&required, false) {
            NetnsPlan::Refuse(why) => assert!(why.contains("hooks") && why.contains("attests"), "{why}"),
            other => panic!("{other:?}"),
        }
        let mut many = required.clone();
        many.loopback_ports = (1..=NETNS_MAX_PORTS as u16 + 1).collect();
        match netns_plan(&many, true) {
            NetnsPlan::Refuse(why) => assert!(why.contains("17 loopback ports"), "{why}"),
            other => panic!("{other:?}"),
        }
        many.require_netns = false;
        match netns_plan(&many, true) {
            NetnsPlan::Fallback(warning) => assert!(
                warning.starts_with("kordlet sandbox-exec: ") && warning.contains("17 loopback ports"),
                "{warning}"
            ),
            other => panic!("the cap without the requirement: {other:?}"),
        }
        assert_eq!(netns_plan(&many, false), NetnsPlan::Shared, "no hooks, no requirement");
        for needs_none in [
            SandboxProfile::workspace_write(ws, vec![]).with_netns_required(true),
            SandboxProfile::replay(ws)
                .with_loopback_port(443)
                .with_netns_required(true),
            SandboxProfile::bypass()
                .with_loopback_port(443)
                .with_netns_required(true),
        ] {
            assert_eq!(netns_plan(&needs_none, false), NetnsPlan::Shared, "{needs_none:?}");
        }
        let cause = "creating a user and network namespace failed: the user namespace limit is reached";
        let refused = netns_fallback(&required, cause).unwrap_err();
        assert!(refused.ends_with(cause) && refused.contains("not started"), "{refused}");
        let warned = netns_fallback(&one, cause).unwrap();
        assert!(
            warned.starts_with("kordlet sandbox-exec: ") && warned.ends_with(cause),
            "{warned}"
        );
        let back = SandboxProfile::from_json(&required.to_json()).unwrap();
        assert!(back.require_netns);
        assert!(!String::from_utf8(one.to_json()).unwrap().contains("require_netns"));
        if !cfg!(target_os = "linux") {
            assert!(!netns_attested());
        }
    }

    // SANDBOX-NETNS-01: only a loopback-only session with ports gets a namespace of its own, which forwards each of its
    // ports once; a replay (no network), an unrestricted or bypass profile, a profile without ports or with more than
    // the cap stays in the worker's namespace.
    #[test]
    fn only_a_loopback_session_with_ports_gets_its_own_namespace() {
        let ws = std::path::Path::new("/w");
        let profile = SandboxProfile::workspace_write(ws, vec![])
            .with_loopback_port(4321)
            .with_loopback_port(443)
            .with_loopback_port(4321)
            .with_loopback_port(0);
        assert_eq!(netns_ports(&profile), [443, 4321]);
        assert!(netns_ports(&SandboxProfile::workspace_write(ws, vec![])).is_empty());
        assert!(netns_ports(&SandboxProfile::replay(ws).with_loopback_port(443)).is_empty());
        assert!(netns_ports(&SandboxProfile::bypass().with_loopback_port(443)).is_empty());
        let mut open = SandboxProfile::read_only(ws).with_loopback_port(443);
        open.net = NetPolicy::Unrestricted;
        assert!(netns_ports(&open).is_empty());
        let mut many = SandboxProfile::read_only(ws);
        many.loopback_ports = (1..=NETNS_MAX_PORTS as u16 + 1).collect();
        assert!(netns_ports(&many).is_empty(), "more than the cap");
        many.loopback_ports.pop();
        assert_eq!(netns_ports(&many).len(), NETNS_MAX_PORTS);
        assert_eq!(id_map(1001), "1001 1001 1\n");
    }

    // SANDBOX-NETNS-01: the attestation says which switch most likely refused the namespace, so the owner knows what
    // to change; the reason is plain text without `|`.
    #[test]
    fn a_refused_namespace_names_the_switch_that_refused_it() {
        let apparmor = netns_reason(0, 1, Some(true), None, Some(63_000));
        assert!(
            apparmor.contains("apparmor_restrict_unprivileged_userns=1"),
            "{apparmor}"
        );
        assert!(apparmor.starts_with("creating a user and network namespace failed"));
        // On Ubuntu the restriction may let the namespace be made but deny the capabilities in it.
        let caps = netns_reason(2, 1, Some(true), None, None);
        assert!(
            caps.starts_with("mapping the user into it failed") && caps.contains("AppArmor"),
            "{caps}"
        );
        assert!(netns_reason(0, 28, None, None, Some(0)).contains("max_user_namespaces is 0"));
        assert!(netns_reason(0, 28, None, None, Some(10)).contains("limit is reached"));
        assert!(netns_reason(0, 1, Some(false), Some(false), None).contains("unprivileged_userns_clone is 0"));
        assert!(netns_reason(0, 1, Some(false), Some(true), None).contains("service manager"));
        assert!(netns_reason(4, 19, None, None, None).ends_with("errno 19"));
        assert!(netns_reason(9, 1, None, None, None).starts_with("an unknown step"));
        for step in 0..=NETNS_STEPS.len() {
            for errno in [1, 13, 22, 28, 99] {
                assert!(!netns_reason(step, errno, Some(true), Some(false), Some(0)).contains('|'));
            }
        }
    }

    #[test]
    fn net_isolation_is_said_on_linux_only() {
        let said = net_isolation();
        assert_eq!(said.is_some(), cfg!(target_os = "linux"));
        if let Some(said) = said {
            assert!(
                said == NET_ISOLATION_NAMESPACE || said.starts_with(&format!("{NET_ISOLATION_PORT_ONLY}: ")),
                "{said}"
            );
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
