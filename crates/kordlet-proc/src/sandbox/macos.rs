//! macOS: a Seatbelt profile run through `/usr/bin/sandbox-exec`.
//!
//! The policy allows by default and then denies, because later rules win in SBPL: every write except the writable
//! directories and the terminal devices, every read and write under the denied paths, every network operation
//! except to and from loopback TCP and Unix sockets in the session's own places ([`unix_socket_rule`]), the keychain's
//! Mach services ([`KEYCHAIN_SERVICES`]), starting anything outside the sandbox through Launch Services or Apple
//! events ([`LAUNCH_SERVICES`]), a preference written through the preferences daemon, the pasteboard
//! ([`PASTEBOARD_SERVICES`]), and a signal to a process outside the sandbox. After the denies the session
//! gets back what sits below a denied path (the worker's state directory and worktree root are denied whole): its own
//! workspace ([`SandboxProfile::regranted_roots`]), the places it reads again ([`SandboxProfile::reread_roots`]) and its
//! own places, its temporary directory and private CLI home ([`SandboxProfile::session_roots`]). Of the denied
//! directories on the way to them only the metadata is readable (a CLI resolves a real path), never a listing or a
//! file, except the instruction files a CLI looks for above its worktree ([`INSTRUCTION_FILES`]), which read as missing.
//! The own places themselves, and a workspace-write session's workspace, can never be removed, renamed or made again,
//! so a session cannot put a link to a CLI's shared home in their place. A hard link or a move of a denied file, or of one the session may only read, into
//! them is refused: Seatbelt checks the source. Under [`NetPolicy::None`] (a candidate replay's tools) the policy
//! instead denies by default ([`deny_default_policy`]): no network, no Mach service and no program outside the
//! toolchain, the workspace and the session's temporary directory. The policy text is built on every platform so it can
//! be checked anywhere.

use std::path::Path;

use super::profile::{FsPolicy, NetPolicy, SandboxProfile, real};

/// The system helper that applies a Seatbelt profile.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// An SBPL string literal.
fn quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The Seatbelt policy for a profile.
pub fn policy(profile: &SandboxProfile) -> String {
    if profile.net == NetPolicy::None {
        return deny_default_policy(profile);
    }
    let mut p = String::from("(version 1)\n(allow default)\n");
    if let Some(writable) = profile.writable() {
        p.push_str("(deny file-write*)\n");
        p.push_str(
            "(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") \
             (literal \"/dev/dtracehelper\") (regex #\"^/dev/fd/\") (regex #\"^/dev/ttys[0-9]+$\"))\n",
        );
        for dir in writable {
            p.push_str(&format!("(allow file-write* (subpath {}))\n", quote(&real(&dir))));
        }
    } else {
        debug_assert_eq!(profile.fs, FsPolicy::Unrestricted);
    }
    for denied in &profile.deny_paths {
        let path = real(denied);
        p.push_str(&format!(
            "(deny file-read* file-write* (literal {q}) (subpath {q}))\n",
            q = quote(&path)
        ));
    }
    // What the session is given back below a denied path, after the denies (the last matching rule wins): its own
    // workspace (written by a workspace-write session), the places it reads again, and its own places.
    let denied: Vec<_> = profile.deny_paths.iter().map(|d| real(d)).collect();
    let mut regrants: Vec<(std::path::PathBuf, &str)> = profile
        .regranted_roots()
        .into_iter()
        .map(|(root, write)| (root, if write { "file-read* file-write*" } else { "file-read*" }))
        .collect();
    regrants.extend(profile.reread_roots().into_iter().map(|r| (r, "file-read*")));
    let own_places: Vec<_> = profile.session_roots().iter().map(|o| real(o)).collect();
    regrants.extend(own_places.iter().map(|o| (o.clone(), "file-read* file-write*")));
    for (place, rights) in regrants {
        let place = real(&place);
        // The metadata of each denied directory on the way to it (no listing, no content), else a CLI that resolves
        // a real path there, or changes into it, fails.
        let ancestors: Vec<String> = place
            .ancestors()
            .skip(1)
            .filter(|a| denied.iter().any(|d| a.starts_with(d)))
            .map(|a| format!("(literal {})", quote(a)))
            .collect();
        if !ancestors.is_empty() {
            p.push_str(&format!("(allow file-read-metadata {})\n", ancestors.join(" ")));
        }
        p.push_str(&format!("(allow {rights} (subpath {}))\n", quote(&place)));
    }
    // A session's own place itself is never removed, renamed or made again (as a link to a CLI's shared home): only
    // what is inside it changes.
    // A CLI looks for its instruction files in every directory above its worktree: in the denied ones on the way they
    // read as missing, not as refused.
    for (root, _) in profile.regranted_roots() {
        let root = real(&root);
        let names: Vec<String> = root
            .ancestors()
            .skip(1)
            .filter(|a| denied.iter().any(|d| a.starts_with(d)))
            .flat_map(|a| {
                INSTRUCTION_FILES
                    .iter()
                    .map(move |n| format!("(literal {})", quote(&a.join(n))))
            })
            .collect();
        if !names.is_empty() {
            p.push_str(&format!("(allow file-read* {})\n", names.join(" ")));
        }
    }
    // The workspace itself of a workspace-write session is never removed or made again either.
    let workspace = match &profile.fs {
        FsPolicy::WorkspaceWrite { workspace, .. } => Some(real(workspace)),
        _ => None,
    };
    for own in own_places.iter().chain(workspace.as_ref()) {
        p.push_str(&format!(
            "(deny file-write-unlink file-write-create (literal {}))\n",
            quote(own)
        ));
    }
    if !profile.is_bypass() {
        // No keychain: the security daemon answers a sandboxed `security` (or any Security framework call) for the
        // user's keychains whatever the file denies say. The trust daemon stays, so TLS still verifies.
        p.push_str(&format!(
            "(deny mach-lookup {})\n",
            KEYCHAIN_SERVICES.map(|n| format!("(global-name \"{n}\")")).join(" ")
        ));
        // Nothing started outside the sandbox: Launch Services would open an application (or a `.command` file in a
        // terminal) as the user, and Apple events would drive one that runs already.
        p.push_str("(deny lsopen appleevent-send)\n");
        p.push_str(&format!(
            "(deny mach-lookup {})\n",
            LAUNCH_SERVICES.map(|n| format!("(global-name \"{n}\")")).join(" ")
        ));
        // No preference written for it: the preferences daemon writes `~/Library/Preferences` as the user whatever
        // the file denies say, and what is set there (a terminal's startup command, a login item) runs later outside
        // the sandbox. Reading stays, which toolchains need (the global domain's locale).
        p.push_str("(deny user-preference-write)\n");
        // No pasteboard: it holds what the owner copied, and what is put there the owner may paste into a shell.
        p.push_str(&format!(
            "(deny mach-lookup {})\n",
            PASTEBOARD_SERVICES.map(|n| format!("(global-name \"{n}\")")).join(" ")
        ));
    }
    if !profile.is_bypass() {
        // No signal to a process outside the sandbox (the worker, another session, the owner's programs); the
        // session's own processes still signal each other.
        p.push_str("(deny signal)\n(allow signal (target same-sandbox))\n");
        // No look at a process outside the sandbox either (its environment, open files, task port): another session's
        // environment carries its own relay credential. The session's own processes still see each other.
        p.push_str("(deny process-info* (target others))\n(allow process-info* (target same-sandbox))\n");
    }
    match profile.net {
        NetPolicy::LoopbackOnly => {
            p.push_str("(deny network*)\n");
            // Not `network* (local ip ...)`: an outbound socket's unbound local end matches it and lets every
            // connection through. Only the profile's own loopback ports (its egress proxy, its Kordlet relay), as on
            // Linux: never another session's proxy or relay, the worker's or another local service.
            for port in loopback_ports(profile) {
                p.push_str(&format!("(allow network-outbound (remote ip \"localhost:{port}\"))\n"));
            }
            p.push_str("(allow network-bind network-inbound (local ip \"localhost:*\"))\n");
            p.push_str(&unix_socket_rule(profile));
        }
        NetPolicy::Unrestricted if !profile.is_bypass() => {
            p.push_str("(deny network* (remote unix-socket) (local unix-socket))\n");
            p.push_str(&unix_socket_rule(profile));
        }
        _ => {}
    }
    p
}

/// The loopback ports a loopback-only session may connect to: the profile's, without zero and repeats, sorted.
fn loopback_ports(profile: &SandboxProfile) -> Vec<u16> {
    let mut ports: Vec<u16> = profile.loopback_ports.iter().copied().filter(|p| *p != 0).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The Unix sockets a session with network binds and reaches: only those in its own places and its workspace
/// ([`SandboxProfile::unix_socket_roots`]), after a deny of every other. Neither Claude Code nor Codex needs any
/// other: they reach their provider through the egress proxy on loopback TCP, which resolves the host name itself, so
/// not even the system's resolver (`/var/run/mDNSResponder`) or log (`/var/run/syslog`) is reached; a socket pair
/// (a child's standard streams) is not a network operation. Out of reach so: the user's agents and servers (an SSH or
/// GPG agent, a tmux or screen server, Docker's socket, launchd's listeners in `/private/tmp`) and the system's
/// daemons, each of which would run code outside the sandbox or speak for the user.
fn unix_socket_rule(profile: &SandboxProfile) -> String {
    let roots: Vec<String> = profile.unix_socket_roots().iter().map(|r| quote(&real(r))).collect();
    if roots.is_empty() {
        return String::new();
    }
    let remote: Vec<String> = roots
        .iter()
        .map(|r| format!("(remote unix-socket (subpath {r}))"))
        .collect();
    let local: Vec<String> = roots
        .iter()
        .map(|r| format!("(local unix-socket (subpath {r}))"))
        .collect();
    format!("(allow network* {} {})\n", remote.join(" "), local.join(" "))
}

/// The Mach services of the keychain an allow-by-default profile denies: the security server of the file keychains
/// and the data-protection keychain's daemon (`trustd`, which verifies certificates, stays reachable).
pub const KEYCHAIN_SERVICES: [&str; 3] = ["com.apple.SecurityServer", "com.apple.securityd.xpc", "com.apple.secd"];

/// The Mach services an allow-by-default profile denies so that nothing is started outside the sandbox: Launch
/// Services' daemon, the writing side of its database (which registers application bundles and default handlers that
/// the owner's unconfined sessions would later open) and the Apple event server. The reading side
/// (`com.apple.lsd.mapdb`) stays, which developer tools look things up in; with `lsopen` and `appleevent-send` denied as
/// well, nothing is opened through it.
pub const LAUNCH_SERVICES: [&str; 3] = [
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.modifydb",
    "com.apple.coreservices.appleevents",
];

/// The pasteboard server's Mach service, which an allow-by-default profile denies (reading and writing the clipboard).
pub const PASTEBOARD_SERVICES: [&str; 1] = ["com.apple.pasteboard.1"];

/// The instruction files a CLI looks for in each directory above its worktree, which read as missing in a denied one.
pub const INSTRUCTION_FILES: [&str; 4] = ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", "AGENTS.override.md"];

/// The system places a deny-by-default profile reads besides its toolchain: the root's own entries (path walking), the
/// dynamic loader's cache, the system's configuration and the devices a toolchain opens.
pub const SYSTEM_READS: &[&str] = &["/System", "/private/var/db/dyld", "/private/etc", "/private/var/select"];

/// The devices a deny-by-default profile reads and writes.
pub const DEVICES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/dtracehelper",
];

/// The system settings a deny-by-default profile reads: the hardware's and the CPU's (whole prefixes), and the
/// kernel's identity and limits by name. Never another process's arguments or environment (`kern.procargs`,
/// `kern.proc`) or the host's name.
pub const SYSCTL_PREFIXES: &[&str] = &["hw.", "machdep.cpu.", "sysctl.proc_"];
/// See [`SYSCTL_PREFIXES`].
pub const SYSCTL_NAMES: &[&str] = &[
    "kern.ostype",
    "kern.osrelease",
    "kern.osrevision",
    "kern.osversion",
    "kern.osproductversion",
    "kern.osvariant_status",
    "kern.version",
    "kern.argmax",
    "kern.maxfiles",
    "kern.maxfilesperproc",
    "kern.maxproc",
    "kern.maxprocperuid",
    "kern.ngroups",
    "kern.secure_kernel",
    "kern.usrstack64",
    "kern.clockrate",
    "kern.safeboot",
    "kern.hv_support",
    "vm.pagesize",
    "vm.loadavg",
    "vm.swapusage",
];

/// The `sysctl-read` rule of a deny-by-default profile ([`SYSCTL_PREFIXES`], [`SYSCTL_NAMES`]).
pub fn sysctl_rule() -> String {
    let mut parts: Vec<String> = SYSCTL_PREFIXES
        .iter()
        .map(|p| format!("(sysctl-name-prefix \"{p}\")"))
        .collect();
    parts.extend(SYSCTL_NAMES.iter().map(|n| format!("(sysctl-name \"{n}\")")));
    format!("(allow sysctl-read {})\n", parts.join(" "))
}

/// The Seatbelt policy of a profile without network (a candidate replay's tools): it denies by default, so nothing
/// may ask a system service to act for it (no `mach-lookup` at all: not `nsurlsessiond`, `trustd`, `launchd`, the
/// keychain or Launch Services), and then allows only what a toolchain needs: forking, signals within the sandbox,
/// reading the hardware's and the kernel's own settings ([`sysctl_rule`]; no other process's) and any file's metadata
/// (path walking), the controlling terminal (`/dev/tty` only, no other terminal device), reading the system's
/// libraries and configuration, the toolchain, the workspace and the session's temporary directory, writing the workspace and that
/// directory, and starting programs from the toolchain, the workspace and that directory (a built test runs from the
/// workspace). The denied paths are denied again last. The developer tools' `/usr/bin` shims need `xcodebuild` and
/// fail here; a replay's `PATH` names the real binaries first (`super::profile::replay_path`).
pub fn deny_default_policy(profile: &SandboxProfile) -> String {
    let lit = |path: &str| format!("(literal {})", quote(Path::new(path)));
    let sub = |path: &Path| format!("(subpath {})", quote(&real(path)));
    let mut writable: Vec<String> = profile.writable().unwrap_or_default().iter().map(|d| sub(d)).collect();
    writable.extend(profile.temp.iter().map(|t| sub(t)));
    let mut reads: Vec<String> = SYSTEM_READS.iter().map(|d| sub(Path::new(d))).collect();
    reads.extend(
        ["/", "/private", "/private/var", "/var", "/tmp", "/etc"]
            .iter()
            .map(|l| lit(l)),
    );
    reads.extend(profile.toolchain.iter().map(|t| sub(t)));
    reads.extend(writable.iter().cloned());
    let devices: Vec<String> = DEVICES.iter().map(|d| lit(d)).collect();
    let mut exec: Vec<String> = profile.toolchain.iter().map(|t| sub(t)).collect();
    exec.extend(writable.iter().cloned());
    let mut p = String::from("(version 1)\n(deny default)\n");
    p.push_str("(allow process-fork)\n(allow signal (target same-sandbox))\n");
    p.push_str(&sysctl_rule());
    p.push_str("(allow file-read-metadata)\n");
    p.push_str(&format!(
        "(allow file-read* {} {})\n",
        reads.join(" "),
        devices.join(" ")
    ));
    p.push_str(&format!(
        "(allow file-write* {} {} (regex #\"^/dev/fd/\"))\n",
        writable.join(" "),
        devices.join(" ")
    ));
    p.push_str("(allow file-ioctl (literal \"/dev/tty\"))\n");
    if !exec.is_empty() {
        p.push_str(&format!("(allow process-exec {})\n", exec.join(" ")));
    }
    for denied in &profile.deny_paths {
        let path = real(denied);
        p.push_str(&format!(
            "(deny file-read* file-write* process-exec (literal {q}) (subpath {q}))\n",
            q = quote(&path)
        ));
    }
    p
}

/// The command that runs `argv` under the profile.
pub fn command(profile: &SandboxProfile, argv: &[std::ffi::OsString]) -> std::process::Command {
    let mut command = std::process::Command::new(SANDBOX_EXEC);
    command.arg("-p").arg(policy(profile)).arg("--").args(argv);
    command
}

/// Whether Seatbelt can be applied here.
pub fn supported() -> bool {
    cfg!(target_os = "macos") && Path::new(SANDBOX_EXEC).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_names_writable_and_denied_paths_and_limits_the_network() {
        let profile = SandboxProfile::workspace_write("/no/such/ws", vec![]).deny("/no/such/\"secret");
        let text = policy(&profile);
        assert!(text.contains("(allow file-write* (subpath \"/no/such/ws\"))"));
        assert!(text.contains("(subpath \"/no/such/\\\"secret\")"));
        assert!(text.contains("(deny network*)"));
        // SANDBOX-REVIEW-02: no preference written through the daemon, no pasteboard.
        assert!(text.contains("(deny user-preference-write)\n"), "{text}");
        assert!(
            text.contains("(deny mach-lookup (global-name \"com.apple.pasteboard.1\"))"),
            "{text}"
        );
        let ro = policy(&SandboxProfile::read_only("/no/such/ws"));
        assert!(ro.contains("(deny file-write*)"));
        assert!(!ro.contains("(subpath \"/no/such/ws\")"));
        let open = policy(&SandboxProfile::bypass());
        assert_eq!(open, "(version 1)\n(allow default)\n");
        let none = policy(&SandboxProfile::replay("/no/such/ws").with_temp("/no/such/tmp"));
        assert!(none.starts_with("(version 1)\n(deny default)\n"));
        assert!(!none.contains("(allow default)"));
        assert!(!none.contains("(allow network"), "no network rule is opened");
        assert!(
            !none.contains("mach-lookup") && !none.contains("mach-register") && !none.contains("mach*"),
            "no Mach service is looked up"
        );
        assert!(!none.contains("(allow process-exec*"));
        let exec = none.lines().find(|l| l.starts_with("(allow process-exec ")).unwrap();
        assert!(exec.contains("(subpath \"/no/such/ws\")") && exec.contains("(subpath \"/no/such/tmp\")"));
        assert!(exec.contains("(subpath \"/usr/bin\")") && !exec.contains("/Applications\")"));
        // Only the binaries, libraries, data, headers and packages of `/usr` and Homebrew: no `var`, no `etc`.
        assert!(!exec.contains("(subpath \"/usr\")") && !exec.contains("(subpath \"/opt/homebrew\")"));
        assert!(!none.contains("/opt/homebrew/var") && !none.contains("/opt/homebrew/etc\""));
        let write = none.lines().find(|l| l.starts_with("(allow file-write* ")).unwrap();
        assert!(write.contains("(subpath \"/no/such/tmp\")") && !write.contains("(subpath \"/usr"));
        // The settings read are named: the hardware's and the kernel's own, never another process's.
        assert!(!none.contains("(allow sysctl-read)"), "not every setting");
        assert!(none.contains("(sysctl-name \"kern.osrelease\")") && none.contains("(sysctl-name-prefix \"hw.\")"));
        assert!(!none.contains("kern.proc"));
        // The controlling terminal only, no other terminal device.
        assert!(!none.contains("ttys") && none.contains("(allow file-ioctl (literal \"/dev/tty\"))"));
    }

    // AGENT-KORDLET-01: a loopback-only session connects only to its own loopback ports and looks at no process
    // outside its sandbox.
    #[test]
    fn a_loopback_only_session_reaches_only_its_own_ports_and_sees_no_other_process() {
        let bare = policy(&SandboxProfile::workspace_write("/no/such/ws", vec![]));
        assert!(!bare.contains("network-outbound"), "{bare}");
        assert!(bare.contains("(deny process-info* (target others))\n(allow process-info* (target same-sandbox))\n"));
        let ports = policy(
            &SandboxProfile::workspace_write("/no/such/ws", vec![])
                .with_loopback_port(4321)
                .with_loopback_port(0)
                .with_loopback_port(1234)
                .with_loopback_port(4321),
        );
        let outbound: Vec<&str> = ports.lines().filter(|l| l.contains("network-outbound")).collect();
        assert_eq!(
            outbound,
            [
                "(allow network-outbound (remote ip \"localhost:1234\"))",
                "(allow network-outbound (remote ip \"localhost:4321\"))"
            ]
        );
        assert!(!ports.contains("(remote ip \"localhost:*\")"), "{ports}");
        let deny = ports.find("(deny network*)").unwrap();
        assert!(ports.find(outbound[0]).unwrap() > deny);
        assert_eq!(policy(&SandboxProfile::bypass()), "(version 1)\n(allow default)\n");
    }

    // SANDBOX-CLI-HOME-01: a session's temporary directory and private CLI home are read and written under either file
    // policy, granted after the denies (they sit below the worker's denied state directory); the workspace of a
    // read-only session stays unwritable, and a replay's policy is the same with or without a CLI home.
    #[test]
    fn the_policy_grants_the_session_places_after_the_denies() {
        let ro = policy(
            &SandboxProfile::read_only("/no/such/ws")
                .deny("/no/such/state")
                .with_temp("/no/such/state/session-tmp/1-0")
                .with_cli_home("/no/such/state/cli-homes/codex/tmp-1-0"),
        );
        let deny = ro
            .find("(deny file-read* file-write* (literal \"/no/such/state\")")
            .unwrap();
        for own in [
            "/no/such/state/session-tmp/1-0",
            "/no/such/state/cli-homes/codex/tmp-1-0",
        ] {
            let rule = format!("(allow file-read* file-write* (subpath \"{own}\"))");
            assert!(
                ro.find(&rule).is_some_and(|at| at > deny),
                "{rule} after the denies: {ro}"
            );
        }
        assert!(
            !ro.contains("(subpath \"/no/such/ws\")"),
            "the workspace stays read-only"
        );
        assert!(ro.contains("(deny file-write*)"));
        // Of the denied directories on the way only the metadata, never the directory above the denied one.
        let metadata =
            "(allow file-read-metadata (literal \"/no/such/state/session-tmp\") (literal \"/no/such/state\"))";
        assert!(ro.find(metadata).is_some_and(|at| at > deny), "{ro}");
        assert!(!ro.contains("(literal \"/no/such\")"), "{ro}");
        let open = policy(
            &SandboxProfile::bypass()
                .with_temp("/no/such/tmp")
                .with_cli_home("/no/such/home"),
        );
        assert_eq!(open, "(version 1)\n(allow default)\n");
        let replay = SandboxProfile::replay("/no/such/ws").with_temp("/no/such/tmp");
        assert_eq!(
            policy(&replay.clone().with_cli_home("/no/such/home")),
            policy(&replay),
            "the replay's policy is unchanged"
        );
        assert!(!policy(&replay.with_cli_home("/no/such/home")).contains("/no/such/home"));
    }

    // SANDBOX-CLI-HOME-01, review of 8a7966f: with the worker's whole state directory denied, a session gets back after
    // the denies its own worktree (read only for a read-only session), the places it reads again and its own places;
    // its own places themselves can never be removed or made again (as a link to a CLI's shared home), and no profile
    // but a bypass reaches the keychain's services. A replay's policy stays as it was.
    #[test]
    fn the_policy_gives_back_only_the_sessions_own_below_the_denied_state() {
        let ws = "/no/such/state/worktrees/.warm/demo/cards/run-1";
        let profile = SandboxProfile::read_only(ws)
            .deny("/no/such/state")
            .with_temp("/no/such/state/session-tmp/1-0")
            .with_cli_home("/no/such/state/cli-homes/claude/lead-1")
            .with_reads([
                std::path::PathBuf::from("/no/such/state/kit-sessions"),
                std::path::PathBuf::from("/no/such/state"),
                std::path::PathBuf::from("/"),
            ])
            .reread_within([std::path::PathBuf::from("/no/such/state")]);
        let ro = policy(&profile);
        let deny = ro
            .find("(deny file-read* file-write* (literal \"/no/such/state\")")
            .unwrap();
        let after = |rule: &str| ro.find(rule).is_some_and(|at| at > deny);
        assert!(after(&format!("(allow file-read* (subpath \"{ws}\"))")), "{ro}");
        assert!(
            !ro.contains(&format!("(allow file-read* file-write* (subpath \"{ws}\"))")),
            "{ro}"
        );
        assert!(
            after("(allow file-read* (subpath \"/no/such/state/kit-sessions\"))"),
            "{ro}"
        );
        assert!(
            !ro.contains("(allow file-read* (subpath \"/no/such/state\"))"),
            "never the whole state again"
        );
        assert!(!ro.contains("(allow file-read* (subpath \"/\"))"), "{ro}");
        let home = "/no/such/state/cli-homes/claude/lead-1";
        let grant = ro
            .find(&format!("(allow file-read* file-write* (subpath \"{home}\"))"))
            .unwrap();
        let pinned = ro
            .find(&format!(
                "(deny file-write-unlink file-write-create (literal \"{home}\"))"
            ))
            .unwrap();
        assert!(grant > deny && pinned > grant, "{ro}");
        assert!(ro.contains("(deny file-write-unlink file-write-create (literal \"/no/such/state/session-tmp/1-0\"))"));
        assert!(ro.contains("(global-name \"com.apple.SecurityServer\")"), "{ro}");
        assert!(ro.contains("(deny lsopen appleevent-send)"), "{ro}");
        assert!(
            ro.contains("(global-name \"com.apple.coreservices.launchservicesd\")"),
            "{ro}"
        );
        assert!(
            ro.contains("(global-name \"com.apple.lsd.modifydb\")"),
            "no registration: {ro}"
        );
        assert!(
            !ro.contains("com.apple.lsd.mapdb"),
            "Launch Services' database stays readable: {ro}"
        );
        // The instruction files above the worktree read as missing; the read-only workspace itself is not pinned.
        assert!(
            after("(allow file-read* (literal \"/no/such/state/worktrees/.warm/demo/cards/CLAUDE.md\")"),
            "{ro}"
        );
        assert!(ro.contains("(literal \"/no/such/state/AGENTS.md\")"), "{ro}");
        assert!(!ro.contains(&format!(
            "(deny file-write-unlink file-write-create (literal \"{ws}\"))"
        )));
        let ww = policy(&SandboxProfile::workspace_write(ws, vec![]).deny("/no/such/state"));
        assert!(
            ww.contains(&format!("(allow file-read* file-write* (subpath \"{ws}\"))")),
            "{ww}"
        );
        assert!(
            ww.contains(&format!(
                "(deny file-write-unlink file-write-create (literal \"{ws}\"))"
            )),
            "a workspace-write session's workspace itself is pinned: {ww}"
        );
        let replay = SandboxProfile::replay("/no/such/ws").with_temp("/no/such/tmp");
        assert_eq!(
            policy(
                &replay
                    .clone()
                    .with_reads([std::path::PathBuf::from("/no/such/state/kit-sessions")])
            ),
            policy(&replay)
        );
        assert!(
            !policy(&replay).contains("mach-lookup"),
            "a replay looks up no Mach service at all"
        );
    }

    // SANDBOX-SOCKETS-01: a session with network reaches Unix sockets only in its own places and a workspace-write
    // session's workspace (never a cache directory), every other one denied before; and it signals only processes of
    // its own sandbox. Before, every Unix socket was allowed. A bypass is unchanged, a replay denies by default.
    #[test]
    fn the_policy_allows_unix_sockets_only_in_the_sessions_places() {
        let ro = policy(
            &SandboxProfile::read_only("/no/such/ws")
                .with_temp("/no/such/tmp")
                .with_cli_home("/no/such/home"),
        );
        assert!(
            !ro.contains("(allow network* (remote unix-socket) (local unix-socket))"),
            "not every Unix socket: {ro}"
        );
        let rule = "(allow network* (remote unix-socket (subpath \"/no/such/tmp\")) (remote unix-socket (subpath \
                    \"/no/such/home\")) (local unix-socket (subpath \"/no/such/tmp\")) (local unix-socket (subpath \
                    \"/no/such/home\")))";
        let deny = ro.find("(deny network*)\n").unwrap();
        assert!(ro.find(rule).is_some_and(|at| at > deny), "{ro}");
        assert!(
            !ro.contains("(subpath \"/no/such/ws\"))"),
            "a read-only workspace gets none: {ro}"
        );
        assert!(
            ro.contains("(deny signal)\n(allow signal (target same-sandbox))\n"),
            "{ro}"
        );
        let ww = policy(&SandboxProfile::workspace_write(
            "/no/such/ws",
            vec![std::path::PathBuf::from("/no/such/cache")],
        ));
        assert!(
            ww.contains("(allow network* (remote unix-socket (subpath \"/no/such/ws\")) (local unix-socket (subpath \"/no/such/ws\")))"),
            "{ww}"
        );
        assert!(!ww.contains("unix-socket (subpath \"/no/such/cache\")"), "{ww}");
        let mut open_net = SandboxProfile::workspace_write("/no/such/ws", vec![]);
        open_net.net = NetPolicy::Unrestricted;
        let open_net = policy(&open_net);
        assert!(
            open_net.contains("(deny network* (remote unix-socket) (local unix-socket))"),
            "{open_net}"
        );
        assert_eq!(policy(&SandboxProfile::bypass()), "(version 1)\n(allow default)\n");
        let replay = policy(&SandboxProfile::replay("/no/such/ws").with_temp("/no/such/tmp"));
        assert!(!replay.contains("unix-socket"), "{replay}");
    }

    #[cfg(target_os = "macos")]
    mod live {
        use super::super::*;
        use std::fs;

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

        /// Runs `script` under the profile from `/`, which every profile reads: the test's own directory may sit under
        /// a path the profile denies (a card's worktree inside the worker's state directory, when Kordlet tests itself),
        /// and a shell started there reports its `getcwd` refused on standard error, which checks of it then misread.
        fn sh(profile: &SandboxProfile, script: &str) -> std::process::Output {
            command(profile, &["/bin/sh".into(), "-c".into(), script.into()])
                .current_dir("/")
                .output()
                .unwrap()
        }

        /// The replay's profile over a fresh workspace and temporary directory, and its `PATH`.
        fn replay(dir: &std::path::Path) -> (SandboxProfile, std::path::PathBuf, String) {
            let ws = dir.join("ws");
            let tmp = dir.join("tmp");
            fs::create_dir(&ws).unwrap();
            fs::create_dir(&tmp).unwrap();
            let profile = SandboxProfile::replay(&ws).with_temp(&tmp);
            let path = super::super::super::profile::replay_path(&profile.toolchain);
            (profile, ws, path)
        }

        /// A loopback HTTP server in a child process; answers it with the port.
        fn http_server(root: &std::path::Path) -> (std::process::Child, u16) {
            use std::io::BufRead as _;
            let script = "import http.server, sys\n\
                          s = http.server.HTTPServer(('127.0.0.1', 0), http.server.SimpleHTTPRequestHandler)\n\
                          print(s.server_address[1], flush=True)\n\
                          s.serve_forever()\n";
            let mut child = std::process::Command::new("python3")
                .args(["-I", "-c", script])
                .current_dir(root)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            (child, line.trim().parse().unwrap())
        }

        // The toolchain a replay needs runs under its deny-by-default profile: git (a repository is made, committed to
        // and diffed), python and make from the developer tools, with the replay's `PATH`.
        #[test]
        fn no_network_runs_the_toolchain_in_the_workspace() {
            let dir = tempfile::tempdir().unwrap();
            let (profile, ws, path) = replay(dir.path());
            let script = format!(
                "export PATH='{path}' HOME='{ws}' TMPDIR='{tmp}'; cd '{ws}' && git init -q r && cd r && echo x > a \
                 && git add a && git -c user.name=t -c user.email=t@e.invalid commit -q -m m && echo y >> a \
                 && git diff --binary | grep -q '^+y' && python3 -c 'import json; print(json.dumps(1))' \
                 && make --version >/dev/null && mktemp \"$TMPDIR/x.XXXX\" >/dev/null",
                ws = ws.display(),
                tmp = profile.temp.as_ref().unwrap().display()
            );
            let out = sh(&profile, &script);
            assert!(out.status.success(), "{out:?}");
            // Nothing is written outside the workspace and the temporary directory.
            let outside = dir.path().join("outside");
            assert!(
                !sh(&profile, &format!("echo x > '{}'", outside.display()))
                    .status
                    .success()
            );
            assert!(!outside.exists());
        }

        // A replay's tools cannot ask a system service to act for them: Launch Services (`open -a`), launchd
        // (`launchctl submit`), the URL loading system (`nscurl`, which goes through the system's networking daemons),
        // a plain socket (`curl`) or the trust daemon (`security verify-cert`). Each works under the normal profile.
        #[test]
        fn no_network_refuses_every_system_service() {
            let dir = tempfile::tempdir().unwrap();
            let (replay, ws, _) = replay(dir.path());
            let (mut server, port) = http_server(&ws);
            let normal = SandboxProfile::workspace_write(&ws, vec![]).with_loopback_port(port);
            fs::write(ws.join("page"), "served-page").unwrap();
            let url = format!("http://127.0.0.1:{port}/page");

            // The control asks Launch Services for an application that does not exist (nothing is started); the replay
            // asks for one that does, hidden and in the background, and must not reach it.
            let control = sh(&normal, "/usr/bin/open -a NoSuchAppForTheKordletSandboxTest");
            assert!(
                String::from_utf8_lossy(&control.stderr).contains("Unable to find application"),
                "the control: Launch Services answers otherwise: {control:?}"
            );
            let out = sh(&replay, "/usr/bin/open -g -j -a Calculator");
            assert!(!out.status.success(), "{out:?}");

            // launchd still answers a question over the bootstrap port (`launchctl managername`), but takes no job from
            // the replay. The control only reads (`launchctl list`, outside a sandbox): the test submits nothing that
            // could stay on the machine. The replay's submission must be refused; were it ever taken, the job (which
            // runs `true`) is removed at once.
            let control = std::process::Command::new("/bin/launchctl")
                .arg("list")
                .stdout(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(
                control.status.success(),
                "the control: launchctl answers otherwise: {control:?}"
            );
            let label = format!("kordlet.sandbox-test.replay.{}", std::process::id());
            let out = sh(&replay, &format!("/bin/launchctl submit -l {label} -- /usr/bin/true"));
            let removed = std::process::Command::new("/bin/launchctl")
                .args(["remove", &label])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(!out.status.success() && !removed, "launchd took the job: {out:?}");

            for fetch in [format!("/usr/bin/nscurl '{url}'"), format!("/usr/bin/curl -sf '{url}'")] {
                let control = sh(&normal, &fetch);
                assert!(
                    String::from_utf8_lossy(&control.stdout).contains("served-page"),
                    "the control: {fetch}: {control:?}"
                );
                // `nscurl` exits 0 after a failed load; what it printed tells.
                let out = sh(&replay, &fetch);
                assert!(
                    !String::from_utf8_lossy(&out.stdout).contains("served-page"),
                    "{fetch}: {out:?}"
                );
            }
            assert!(!sh(&replay, &format!("/usr/bin/curl -sf '{url}'")).status.success());

            let trust = "/usr/bin/security verify-cert -c /private/etc/ssl/cert.pem -p basic -L -q";
            assert!(
                sh(&normal, trust).status.success(),
                "the control: the trust daemon answers otherwise"
            );
            assert!(!sh(&replay, trust).status.success(), "the trust daemon was reached");
            assert!(!sh(&replay, "/usr/bin/security list-keychains").status.success());

            let _ = server.kill();
            let _ = server.wait();
        }

        // A replay's tools read the hardware's and the kernel's own settings, never another process's (its arguments,
        // its environment, the process table): Python counts the CPUs inside the sandbox (`hw.*`), while `ps` reading
        // `kern.proc` and `kern.procargs2` fails there and succeeds outside it.
        #[test]
        fn no_network_reads_no_other_process_through_sysctl() {
            let dir = tempfile::tempdir().unwrap();
            let (replay, ws, path) = replay(dir.path());
            let hw = sh(
                &replay,
                &format!(
                    "cd '{}' && PATH='{path}' python3 -c 'import os; print(os.cpu_count())'",
                    ws.display()
                ),
            );
            assert!(
                hw.status.success() && String::from_utf8_lossy(&hw.stdout).trim().parse::<u32>().is_ok(),
                "the control: {hw:?}"
            );
            let procs = "/bin/ps -o pid= -p 1 >/dev/null";
            let control = std::process::Command::new("/bin/sh")
                .args(["-c", procs])
                .output()
                .unwrap();
            assert!(
                control.status.success(),
                "the control reads the process table: {control:?}"
            );
            let out = sh(&replay, procs);
            assert!(!out.status.success(), "kern.proc was read: {out:?}");
            let args = "/bin/ps -o command= -p 1";
            let out = sh(&replay, args);
            assert!(
                !out.status.success() || String::from_utf8_lossy(&out.stdout).trim().is_empty(),
                "another process's arguments were read: {out:?}"
            );
        }

        // A replay's tools cannot start a program outside the toolchain, the workspace and the temporary directory.
        #[test]
        fn no_network_starts_no_program_outside_the_toolchain() {
            let dir = tempfile::tempdir().unwrap();
            let (replay, ws, _) = replay(dir.path());
            use std::os::unix::fs::PermissionsExt as _;
            let elsewhere = dir.path().join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            for d in [&ws, &elsewhere] {
                fs::write(d.join("run.sh"), "#!/bin/sh\necho ran\n").unwrap();
                fs::set_permissions(d.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let inside = sh(&replay, &format!("'{}'", ws.join("run.sh").display()));
            assert!(inside.status.success(), "{inside:?}");
            let out = sh(&replay, &format!("'{}'", elsewhere.join("run.sh").display()));
            assert!(!out.status.success(), "{out:?}");
            assert!(
                sh(
                    &SandboxProfile::workspace_write(&ws, vec![]),
                    &format!("'{}'", elsewhere.join("run.sh").display())
                )
                .status
                .success(),
                "the control"
            );
            assert!(
                !sh(
                    &replay,
                    "/System/Applications/Calculator.app/Contents/MacOS/Calculator -h"
                )
                .status
                .success()
            );
        }

        #[test]
        fn read_only_refuses_a_workspace_write() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let target = ws.join("f");
            let out = sh(
                &SandboxProfile::read_only(&ws),
                &format!("echo x > '{}'", target.display()),
            );
            assert!(!out.status.success());
            assert!(!target.exists());
        }

        // SANDBOX-CLI-HOME-01: a read-only session reads and writes its temporary directory and private CLI home below
        // the worker's denied state directory, and nothing else: not its workspace, a sibling, the state directory, a
        // CLI's shared home or another CLI's. A hard link or a move of a denied file into its own places is refused, so
        // a denied file cannot be read under a new name there.
        #[test]
        fn a_read_only_session_writes_only_its_places_below_the_denied_state() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, state, shared, other, sibling] =
                ["ws", "state", "shared-claude", "other-codex", "sibling"].map(|d| dir.path().join(d));
            for d in [&ws, &state, &shared, &other, &sibling] {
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
                .deny(&shared)
                .deny(&other)
                .with_temp(&tmp)
                .with_cli_home(&home);
            let out = sh(
                &profile,
                &format!(
                    "mkdir '{t}/cli' && echo x > '{t}/cli/f' && cat '{t}/cli/f' && mkdir '{h}/projects' \
                     && echo x > '{h}/projects/s.jsonl' && cat '{h}/projects/s.jsonl' && cd '{h}' && pwd -P \
                     && /bin/realpath '{h}'",
                    t = tmp.display(),
                    h = home.display()
                ),
            );
            assert!(out.status.success(), "{out:?}");
            assert!(
                !sh(&profile, &format!("ls '{}'", state.display())).status.success(),
                "no listing of the state"
            );
            for refused in [
                ws.join("f"),
                sibling.join("f"),
                state.join("f"),
                shared.join("f"),
                other.join("f"),
            ] {
                let out = sh(&profile, &format!("echo x > '{}'", refused.display()));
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
                );
                assert!(
                    !String::from_utf8_lossy(&out.stdout).contains("planted-canary-value"),
                    "{out:?}"
                );
                assert!(!link.exists() && !moved.exists() && secret.exists());
            }
            // A file the session reads but may not write (its read-only workspace's) cannot be linked into its own
            // places and written through the link.
            fs::write(ws.join("readme"), "orig").unwrap();
            let out = sh(
                &profile,
                &format!(
                    "ln '{r}' '{h}/x'; echo planted >> '{h}/x'",
                    r = ws.join("readme").display(),
                    h = home.display()
                ),
            );
            assert_eq!(fs::read_to_string(ws.join("readme")).unwrap(), "orig", "{out:?}");
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(
                fs::metadata(ws.join("readme")).unwrap().nlink(),
                1,
                "no link was made: {out:?}"
            );
        }

        // SANDBOX-CLI-HOME-01, review of 8a7966f: a session cannot remove, rename or make again its own home or
        // temporary directory, so it can never put a link to a CLI's shared home in their place for the worker to
        // follow; what is inside them it still changes freely.
        #[test]
        fn a_session_cannot_swap_its_own_places_for_a_link() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, state, shared] = ["ws", "state", "shared-codex"].map(|d| dir.path().join(d));
            for d in [&ws, &state, &shared] {
                fs::create_dir(d).unwrap();
            }
            fs::write(shared.join("auth.json"), "owner-login").unwrap();
            let tmp = state.join("session-tmp/1-0");
            let home = state.join("cli-homes/codex/lead-1");
            fs::create_dir_all(&tmp).unwrap();
            fs::create_dir_all(&home).unwrap();
            let profile = SandboxProfile::workspace_write(&ws, vec![])
                .deny(&state)
                .deny(&shared)
                .with_temp(&tmp)
                .with_cli_home(&home);
            let inside = sh(
                &profile,
                &format!(
                    "mkdir '{h}/sessions' && echo x > '{h}/sessions/r.jsonl' && mv '{h}/sessions/r.jsonl' '{h}/r' \
                     && rm '{h}/r' && rmdir '{h}/sessions'",
                    h = home.display()
                ),
            );
            assert!(inside.status.success(), "{inside:?}");
            for own in [&home, &tmp] {
                let out = sh(
                    &profile,
                    &format!(
                        "rm -rf '{o}'; rmdir '{o}'; mv '{o}' '{o}.x'; ln -s '{s}' '{o}'",
                        o = own.display(),
                        s = shared.display()
                    ),
                );
                let meta = fs::symlink_metadata(own).unwrap();
                assert!(
                    meta.is_dir() && !meta.file_type().is_symlink(),
                    "{}: {out:?}",
                    own.display()
                );
            }
            assert_eq!(fs::read_to_string(shared.join("auth.json")).unwrap(), "owner-login");
        }

        // SANDBOX-CLI-HOME-01, review of 8a7966f: with the whole state directory denied, an entry the worker makes
        // after the profile was built is denied too and the directory cannot be listed; the session reads again only
        // what it is given and its own worktree, which a read-only session still cannot write, and never a sibling's.
        #[test]
        fn the_whole_state_is_denied_and_only_the_sessions_own_is_given_back() {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let ws = state.join("worktrees/cards/run-1");
            let sibling = state.join("worktrees/cards/run-2");
            let kit = state.join("kit-sessions");
            for d in [&ws, &sibling, &kit] {
                fs::create_dir_all(d).unwrap();
            }
            fs::write(ws.join("a.txt"), "own").unwrap();
            fs::write(sibling.join("b.txt"), "planted-canary-value").unwrap();
            fs::write(kit.join("k.json"), "kit").unwrap();
            let profile = SandboxProfile::read_only(&ws)
                .deny(&state)
                .with_reads([kit.clone()])
                .reread_within([state.clone()]);
            fs::write(state.join("later.txt"), "planted-canary-value").unwrap();
            let out = sh(
                &profile,
                &format!(
                    "cat '{w}/a.txt' && cat '{k}/k.json' && cd '{w}' && pwd -P",
                    w = ws.display(),
                    k = kit.display()
                ),
            );
            assert!(out.status.success(), "{out:?}");
            for refused in [
                format!("cat '{}'", state.join("later.txt").display()),
                format!("cat '{}'", sibling.join("b.txt").display()),
                format!("ls '{}'", state.display()),
                format!("echo x > '{}'", ws.join("new.txt").display()),
            ] {
                let out = sh(&profile, &refused);
                assert!(!out.status.success(), "{refused}: {out:?}");
                assert!(!String::from_utf8_lossy(&out.stdout).contains("planted-canary-value"));
            }
            assert!(!ws.join("new.txt").exists());
        }

        // SANDBOX-CLI-HOME-01, review of 8a7966f: a confined session cannot search the user's keychains: the security
        // daemon would answer it whatever the file denies say. The item looked for does not exist, so nothing secret
        // can be printed either way; outside the sandbox the search runs and finds nothing, inside it does not run.
        #[test]
        fn a_confined_session_cannot_search_the_keychain() {
            let dir = tempfile::tempdir().unwrap();
            let search = "/usr/bin/security find-generic-password -s kordlet-sandbox-test-nonexistent-item";
            let list = "/usr/bin/security list-keychains";
            let outside = |script: &str| {
                std::process::Command::new("/bin/sh")
                    .args(["-c", script])
                    .output()
                    .unwrap()
            };
            let control = outside(search);
            assert!(
                String::from_utf8_lossy(&control.stderr).contains("could not be found"),
                "the control: the keychain answers otherwise: {control:?}"
            );
            assert!(
                outside(list).status.success(),
                "the control: the search list is readable otherwise"
            );
            for profile in [
                SandboxProfile::read_only(dir.path()),
                SandboxProfile::workspace_write(dir.path(), vec![]),
            ] {
                let out = sh(&profile, list);
                assert!(!out.status.success(), "the keychains' search list was read: {out:?}");
                assert!(!sh(&profile, search).status.success());
            }
        }

        /// A background-only application in `dir` whose program writes `marker`: what Launch Services starts runs as
        /// the user outside any sandbox, so the marker shows an escape. Unregistered from Launch Services when dropped.
        struct Probe {
            app: std::path::PathBuf,
        }

        impl Probe {
            fn new(dir: &std::path::Path, marker: &std::path::Path) -> Probe {
                use std::os::unix::fs::PermissionsExt as _;
                let app = dir.join("KordletSandboxProbe.app");
                fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
                fs::write(
                    app.join("Contents/Info.plist"),
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
                         <key>CFBundleExecutable</key><string>probe</string>\
                         <key>CFBundleIdentifier</key><string>invalid.kordlet.sandbox-probe.{}</string>\
                         <key>CFBundlePackageType</key><string>APPL</string>\
                         <key>LSBackgroundOnly</key><true/></dict></plist>",
                        std::process::id()
                    ),
                )
                .unwrap();
                let program = app.join("Contents/MacOS/probe");
                fs::write(&program, format!("#!/bin/sh\necho escaped > '{}'\n", marker.display())).unwrap();
                fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
                Probe { app }
            }

            /// Whether the marker appears within a few seconds.
            fn appears(marker: &std::path::Path) -> bool {
                (0..30).any(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    marker.exists()
                })
            }
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                let _ = std::process::Command::new(
                    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
                )
                .arg("-u")
                .arg(&self.app)
                .output();
            }
        }

        // SANDBOX-CLI-HOME-01, review of c7769c1: a confined session cannot have Launch Services start an application
        // as the user outside the sandbox. The control (an allow-by-default policy without the rule) shows the escape:
        // the probe writes its marker in a place the sandbox denies.
        #[test]
        fn a_confined_session_cannot_start_anything_through_launch_services() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            let outside = dir.path().join("outside");
            fs::create_dir_all(&ws).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let marker = outside.join("marker");
            let probe = Probe::new(dir.path(), &marker);
            let open = format!("/usr/bin/open -g -j -n -a '{}'", probe.app.display());
            let control = format!(
                "(version 1)(allow default)(deny file-write*)(allow file-write* (subpath {}))",
                quote(&real(&ws))
            );
            let out = std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", &control, "/bin/sh", "-c", &open])
                .output()
                .unwrap();
            assert!(
                Probe::appears(&marker),
                "the control: Launch Services starts it otherwise: {out:?}"
            );
            fs::remove_file(&marker).unwrap();
            for profile in [
                SandboxProfile::read_only(&ws),
                SandboxProfile::workspace_write(&ws, vec![]),
            ] {
                let out = sh(&profile, &open);
                assert!(!Probe::appears(&marker), "an application was started: {out:?}");
            }
        }

        // SANDBOX-REVIEW-02 (HIGH): a confined session cannot have the preferences daemon write a preference for it
        // (`defaults write`, `CFPreferencesSetAppValue`): the daemon writes `~/Library/Preferences` as the user,
        // whatever the file denies say, and a terminal's startup command or a login item set there runs later outside
        // the sandbox. Reading the global domain (a toolchain's locale) still works. Outside the sandbox, with the same
        // file denies, the write lands.
        #[test]
        fn a_confined_session_writes_no_preference_through_the_daemon() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir_all(&ws).unwrap();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let domain = format!("com.kordlet.sandbox-canary-{}-{nanos}", std::process::id());
            struct Cleanup(String);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = std::process::Command::new("/usr/bin/defaults")
                        .args(["delete", &self.0])
                        .output();
                    if let Some(home) = std::env::var_os("HOME") {
                        let plist = std::path::Path::new(&home)
                            .join("Library/Preferences")
                            .join(format!("{}.plist", self.0));
                        let _ = fs::remove_file(plist);
                    }
                }
            }
            let _cleanup = Cleanup(domain.clone());
            let written = || {
                std::process::Command::new("/usr/bin/defaults")
                    .args(["read", &domain, "probe"])
                    .output()
                    .unwrap()
                    .status
                    .success()
            };
            let write = format!("/usr/bin/defaults write {domain} probe planted");
            let control = format!(
                "(version 1)(allow default)(deny file-write*)(allow file-write* (subpath {}))",
                quote(&real(&ws))
            );
            let out = std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", &control, "/bin/sh", "-c", &write])
                .output()
                .unwrap();
            assert!(
                written(),
                "the control: the daemon writes it for a file-confined process: {out:?}"
            );
            let _ = std::process::Command::new("/usr/bin/defaults")
                .args(["delete", &domain])
                .output();
            assert!(!written());
            for profile in [
                SandboxProfile::read_only(&ws),
                SandboxProfile::workspace_write(&ws, vec![]),
            ] {
                let out = sh(&profile, &write);
                assert!(!written(), "a preference was written: {out:?}");
                let read = sh(&profile, "/usr/bin/defaults read -g >/dev/null");
                assert!(read.status.success(), "the global domain reads: {read:?}");
            }
        }

        // SANDBOX-REVIEW-02 (MEDIUM): a confined session reaches no pasteboard (it could read what the owner copied, a
        // password among it, or put a command there for the owner to paste). Only reading is tried here: writing would
        // replace the owner's clipboard in the control. Outside the sandbox `pbpaste` answers.
        #[test]
        fn a_confined_session_reaches_no_pasteboard() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir_all(&ws).unwrap();
            let paste = "/usr/bin/pbpaste >/dev/null";
            let control = std::process::Command::new("/bin/sh")
                .args(["-c", paste])
                .output()
                .unwrap();
            if !control.status.success() {
                eprintln!("skipped: no pasteboard here: {control:?}");
                return;
            }
            for profile in [
                SandboxProfile::read_only(&ws),
                SandboxProfile::workspace_write(&ws, vec![]),
            ] {
                let out = sh(&profile, paste);
                assert!(!out.status.success(), "the pasteboard answered: {out:?}");
            }
        }

        // SANDBOX-CLI-HOME-01, review of c7769c1: the workspace of a workspace-write session cannot itself be removed
        // or replaced (by a link elsewhere), only what is inside it changes; above a worktree under the denied state
        // directory a CLI's instruction files read as missing, not as refused.
        #[test]
        fn the_workspace_is_pinned_and_instruction_files_above_it_read_as_missing() {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let ws = state.join("worktrees/cards/run-1");
            let elsewhere = dir.path().join("elsewhere");
            fs::create_dir_all(&ws).unwrap();
            fs::create_dir_all(&elsewhere).unwrap();
            let profile = SandboxProfile::workspace_write(&ws, vec![]).deny(&state);
            let inside = sh(
                &profile,
                &format!("mkdir '{w}/d' && echo x > '{w}/d/f' && rm -r '{w}/d'", w = ws.display()),
            );
            assert!(inside.status.success(), "{inside:?}");
            sh(
                &profile,
                &format!(
                    "rm -rf '{w}'; mv '{w}' '{w}.x'; ln -s '{e}' '{w}'",
                    w = ws.display(),
                    e = elsewhere.display()
                ),
            );
            let meta = fs::symlink_metadata(&ws).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink());
            let probe = sh(
                &profile,
                &format!(
                    "cat '{}/CLAUDE.md'; cat '{}/AGENTS.md'",
                    state.join("worktrees/cards").display(),
                    state.display()
                ),
            );
            let err = String::from_utf8_lossy(&probe.stderr);
            assert!(
                err.matches("No such file").count() == 2 && !err.contains("not permitted"),
                "{probe:?}"
            );
            assert!(
                !sh(&profile, &format!("cat '{}/receipt'", state.display()))
                    .status
                    .success()
            );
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
            let inside = sh(&profile, &format!("echo x > '{}'", ws.join("f").display()));
            assert!(inside.status.success(), "{inside:?}");
            let outside = dir.path().join("outside");
            let out = sh(&profile, &format!("echo x > '{}'", outside.display()));
            assert!(!out.status.success());
            assert!(!outside.exists());
            let read = sh(&profile, &format!("cat '{}'", secret.join("credentials").display()));
            assert!(!read.status.success());
            assert!(!String::from_utf8_lossy(&read.stdout).contains("planted-canary-value"));
            // A toolchain command still runs.
            assert!(sh(&profile, "/usr/bin/true").status.success());
        }

        // AGENT-KORDLET-01: a loopback port the profile names is reached, any other loopback port is not.
        #[test]
        fn loopback_only_reaches_only_the_profiles_own_ports() {
            let dir = tempfile::tempdir().unwrap();
            let (mut own, own_port) = http_server(dir.path());
            let (mut other, other_port) = http_server(dir.path());
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]).with_loopback_port(own_port);
            let reach = |port: u16| {
                let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
                command(&profile, &["/bin/bash".into(), "-c".into(), script.into()])
                    .current_dir("/")
                    .output()
                    .unwrap()
            };
            let reached = reach(own_port);
            let refused = reach(other_port);
            let _ = own.kill();
            let _ = other.kill();
            let _ = own.wait();
            let _ = other.wait();
            assert!(reached.status.success(), "{reached:?}");
            assert!(!refused.status.success(), "{refused:?}");
        }

        #[test]
        fn loopback_only_refuses_a_non_loopback_connection() {
            let dir = tempfile::tempdir().unwrap();
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
            let out = command(
                &profile,
                &["/bin/bash".into(), "-c".into(), "exec 3<>/dev/tcp/192.0.2.1/443".into()],
            )
            .current_dir("/")
            .output()
            .unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("not permitted"),
                "{out:?}"
            );
        }

        // A replay's tools reach no socket at all: not a loopback port another process listens on, not a Unix socket,
        // and they cannot look up the keychain's services.
        #[test]
        fn no_network_refuses_a_loopback_port_a_unix_socket_and_the_keychain() {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let sock = dir.path().join("s.sock");
            let (mut held, port) = listeners(&sock);
            let tmp = dir.path().join("tmp");
            fs::create_dir(&tmp).unwrap();
            let replay = SandboxProfile::replay(&ws).with_temp(&tmp);
            let python = super::super::super::profile::replay_path(&replay.toolchain)
                .split(':')
                .map(|d| std::path::Path::new(d).join("python3"))
                .find(|p| p.is_file())
                .unwrap();
            let loopback = SandboxProfile::workspace_write(&ws, vec![]).with_loopback_port(port);
            let tcp_try = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
            assert!(
                sh(&loopback, &tcp_try).status.success(),
                "the control: loopback is reachable otherwise"
            );
            let out = sh(&replay, &tcp_try);
            assert!(!out.status.success(), "{out:?}");
            let unix_try = format!(
                "'{}' -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"{}\")'",
                python.display(),
                sock.display()
            );
            // Since SANDBOX-SOCKETS-01 a loopback profile reaches no Unix socket outside its places either: the control
            // runs outside any sandbox.
            assert!(
                std::process::Command::new("/bin/sh")
                    .args(["-c", &unix_try])
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "the control: the Unix socket is reachable otherwise"
            );
            let out = sh(&replay, &unix_try);
            assert!(!out.status.success(), "{out:?}");
            // The control runs outside any sandbox: since SANDBOX-CLI-HOME-01 no profile reaches the keychain.
            assert!(
                std::process::Command::new("/usr/bin/security")
                    .arg("list-keychains")
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "the control"
            );
            let keychain = sh(&replay, "/usr/bin/security list-keychains");
            assert!(
                !keychain.status.success(),
                "the keychain's services cannot be looked up: {keychain:?}"
            );
            assert!(
                sh(&replay, "/usr/bin/true").status.success(),
                "a toolchain command still runs"
            );
            let _ = held.kill();
            let _ = held.wait();
        }

        // SANDBOX-SOCKETS-01: a confined session with network reaches no Unix socket outside its own places (a listener
        // of the same user elsewhere, as an SSH agent, a tmux server or Docker's socket would be; the system's
        // resolver) and signals no process outside its sandbox; what a provider's CLI and its tools need still works:
        // loopback TCP (the egress proxy), a socket pair, a Unix socket of its own in its temporary directory (and a
        // workspace-write session's in its workspace), signals to its own children. Outside the sandbox the same
        // scripts reach the listener and the resolver.
        #[test]
        fn a_confined_session_reaches_no_unix_socket_outside_its_places() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, tmp, home, outside] = ["ws", "t", "h", "o"].map(|d| dir.path().join(d));
            for d in [&ws, &tmp, &home, &outside] {
                fs::create_dir(d).unwrap();
            }
            let sock = outside.join("s.sock");
            let (mut held, port) = listeners(&sock);
            let connect = |path: &std::path::Path| {
                format!(
                    "python3 -I -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect(\"{}\")'",
                    path.display()
                )
            };
            let resolver = std::path::Path::new("/var/run/mDNSResponder");
            let outside_sh = |script: &str| {
                std::process::Command::new("/bin/sh")
                    .args(["-c", script])
                    .output()
                    .unwrap()
            };
            for target in [sock.as_path(), resolver] {
                let control = outside_sh(&connect(target));
                assert!(
                    control.status.success(),
                    "the control: {}: {control:?}",
                    target.display()
                );
            }
            let needs = |place: &std::path::Path| {
                format!(
                    "python3 -I -c 'import socket, subprocess\n\
                     a, b = socket.socketpair(); a.send(b\"x\"); assert b.recv(1) == b\"x\"\n\
                     socket.create_connection((\"127.0.0.1\", {port})).close()\n\
                     s = socket.socket(socket.AF_UNIX); s.bind(\"{p}\"); s.listen()\n\
                     c = socket.socket(socket.AF_UNIX); c.connect(\"{p}\")\n\
                     assert subprocess.run([\"/usr/bin/true\"]).returncode == 0\n\
                     print(\"needs-met\")'; sleep 30 & kill $! && echo signalled-own",
                    p = place.join("own.sock").display()
                )
            };
            let mut other = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
            for (profile, places) in [
                (
                    SandboxProfile::read_only(&ws)
                        .with_temp(&tmp)
                        .with_cli_home(&home)
                        .with_loopback_port(port),
                    vec![tmp.clone(), home.clone()],
                ),
                (
                    SandboxProfile::workspace_write(&ws, vec![])
                        .with_temp(&tmp)
                        .with_cli_home(&home)
                        .with_loopback_port(port),
                    vec![ws.clone(), tmp.clone()],
                ),
            ] {
                for place in &places {
                    let _ = fs::remove_file(place.join("own.sock"));
                    let out = sh(&profile, &needs(place));
                    let text = String::from_utf8_lossy(&out.stdout);
                    assert!(
                        text.contains("needs-met") && text.contains("signalled-own"),
                        "{}: {out:?}",
                        place.display()
                    );
                }
                for target in [sock.as_path(), resolver] {
                    let out = sh(&profile, &connect(target));
                    assert!(!out.status.success(), "{}: {out:?}", target.display());
                    assert!(
                        String::from_utf8_lossy(&out.stderr).contains("not permitted"),
                        "{out:?}"
                    );
                }
                let out = sh(&profile, &format!("kill {}", other.id()));
                assert!(!out.status.success(), "a signal left the sandbox: {out:?}");
                assert!(other.try_wait().unwrap().is_none(), "the outside process lives");
            }
            let read_only_ws = sh(
                &SandboxProfile::read_only(&ws).with_temp(&tmp),
                &format!(
                    "python3 -I -c 'import socket; socket.socket(socket.AF_UNIX).bind(\"{}\")'",
                    ws.join("ro.sock").display()
                ),
            );
            assert!(!read_only_ws.status.success(), "{read_only_ws:?}");
            for child in [&mut held, &mut other] {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        #[test]
        fn bypass_changes_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("f");
            let out = sh(&SandboxProfile::bypass(), &format!("echo x > '{}'", target.display()));
            assert!(out.status.success());
            assert!(target.exists());
        }
    }
}
