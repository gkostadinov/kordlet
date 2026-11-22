//! macOS: a Seatbelt profile run through `/usr/bin/sandbox-exec`.
//!
//! The policy allows by default and then denies, because later rules win in SBPL: every write except the writable
//! directories (the policy's own, the session's CLI state and its temporary directory) and the terminal devices, every
//! read and write under the denied paths but the temporary directory, and every network operation except to and from
//! loopback. Under [`NetPolicy::None`] (a candidate replay's tools) the policy instead denies by
//! default ([`deny_default_policy`]): no network, no Mach service and no program outside the toolchain, the workspace
//! and the session's temporary directory. The policy text is built on every platform so it can be checked anywhere.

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
        for dir in writable.into_iter().chain(profile.state_roots()) {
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
    // The session's temporary directory, created empty for it, after the denies: it may sit below a denied path (the
    // worker's state directory), and it holds none.
    if let Some(temp) = profile.temp_root() {
        p.push_str(&format!(
            "(allow file-read* file-write* (subpath {}))\n",
            quote(&real(&temp))
        ));
    }
    if profile.net == NetPolicy::LoopbackOnly {
        p.push_str("(deny network*)\n");
        // Not `network* (local ip ...)`: an outbound socket's unbound local end matches it and lets every connection
        // through.
        p.push_str("(allow network-outbound (remote ip \"localhost:*\"))\n");
        p.push_str("(allow network-bind network-inbound (local ip \"localhost:*\"))\n");
        p.push_str("(allow network* (remote unix-socket) (local unix-socket))\n");
    }
    p
}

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

    // SANDBOX-CLI-STATE-01: the same allowances as on Linux. A read-only or workspace-write session writes its CLI's
    // state and its temporary directory, the latter granted after the denies (it may sit below the worker's denied
    // state directory); the workspace of a read-only session stays unwritable, and a replay gets no state.
    #[test]
    fn the_policy_lets_a_session_write_its_temp_and_cli_state() {
        let state = vec![
            std::path::PathBuf::from("/no/such/state"),
            std::path::PathBuf::from("/no/such/settings.json"),
        ];
        let ro = policy(
            &SandboxProfile::read_only("/no/such/ws")
                .deny("/no/such/worker")
                .with_temp("/no/such/worker/session-tmp/1")
                .with_state(state.clone()),
        );
        assert!(ro.contains("(allow file-write* (subpath \"/no/such/state\"))"), "{ro}");
        assert!(
            ro.contains("(allow file-write* (subpath \"/no/such/settings.json\"))"),
            "{ro}"
        );
        assert!(
            !ro.contains("(subpath \"/no/such/ws\")"),
            "the workspace stays read-only"
        );
        let temp_rule = "(allow file-read* file-write* (subpath \"/no/such/worker/session-tmp/1\"))";
        let deny_rule = "(deny file-read* file-write* (literal \"/no/such/worker\")";
        assert!(
            ro.find(temp_rule).unwrap() > ro.find(deny_rule).unwrap(),
            "the temporary directory comes after the denies: {ro}"
        );
        let ww = policy(
            &SandboxProfile::workspace_write("/no/such/ws", vec![])
                .deny("/no/such/other-cli")
                .with_temp("/no/such/tmp")
                .with_state(vec![
                    std::path::PathBuf::from("/no/such/state"),
                    std::path::PathBuf::from("/no/such/other-cli"),
                ]),
        );
        assert!(ww.contains("(allow file-write* (subpath \"/no/such/ws\"))"));
        assert!(ww.contains("(allow file-write* (subpath \"/no/such/state\"))"));
        assert!(ww.contains("(allow file-read* file-write* (subpath \"/no/such/tmp\"))"));
        assert!(
            !ww.contains("(allow file-write* (subpath \"/no/such/other-cli\"))"),
            "{ww}"
        );
        let replay = policy(
            &SandboxProfile::replay("/no/such/ws")
                .with_temp("/no/such/tmp")
                .with_state(state),
        );
        assert!(
            !replay.contains("/no/such/state") && !replay.contains("settings.json"),
            "{replay}"
        );
        assert_eq!(
            replay,
            policy(&SandboxProfile::replay("/no/such/ws").with_temp("/no/such/tmp")),
            "the replay's policy is unchanged"
        );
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

        fn sh(profile: &SandboxProfile, script: &str) -> std::process::Output {
            command(profile, &["/bin/sh".into(), "-c".into(), script.into()])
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
            let normal = SandboxProfile::workspace_write(&ws, vec![]);
            let (mut server, port) = http_server(&ws);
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

        // SANDBOX-CLI-STATE-01: a read-only session writes its temporary directory (also below a denied directory)
        // and its CLI's state, never its workspace, a sibling or another CLI's denied state.
        #[test]
        fn a_read_only_session_writes_its_temp_and_cli_state_but_not_the_workspace_or_a_sibling() {
            let dir = tempfile::tempdir().unwrap();
            let [ws, worker, state, sibling, other] =
                ["ws", "worker", "state", "sibling", "other"].map(|d| dir.path().join(d));
            for d in [&ws, &worker, &state, &sibling, &other] {
                fs::create_dir(d).unwrap();
            }
            let tmp = worker.join("session-tmp");
            fs::create_dir(&tmp).unwrap();
            let settings = dir.path().join("settings.json");
            fs::write(&settings, "{}").unwrap();
            let profile = SandboxProfile::read_only(&ws)
                .deny(&worker)
                .deny(&other)
                .with_temp(&tmp)
                .with_state(vec![state.clone(), settings.clone(), other.clone()]);
            let out = sh(
                &profile,
                &format!(
                    "mkdir '{t}/cli-501' && echo x > '{t}/cli-501/f' && cat '{t}/cli-501/f' && mkdir -p '{s}/sessions' \
                     && echo x > '{s}/sessions/f' && echo y > '{j}'",
                    t = tmp.display(),
                    s = state.display(),
                    j = settings.display()
                ),
            );
            assert!(out.status.success(), "{out:?}");
            assert_eq!(fs::read_to_string(&settings).unwrap(), "y\n");
            for refused in [ws.join("f"), sibling.join("f"), other.join("f"), worker.join("f")] {
                let out = sh(&profile, &format!("echo x > '{}'", refused.display()));
                assert!(!out.status.success(), "{}: {out:?}", refused.display());
                assert!(!refused.exists());
            }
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

        #[test]
        fn loopback_only_refuses_a_non_loopback_connection() {
            let dir = tempfile::tempdir().unwrap();
            let profile = SandboxProfile::workspace_write(dir.path(), vec![]);
            let out = command(
                &profile,
                &["/bin/bash".into(), "-c".into(), "exec 3<>/dev/tcp/192.0.2.1/443".into()],
            )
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
            let loopback = SandboxProfile::workspace_write(&ws, vec![]);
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
            assert!(
                sh(&loopback, &unix_try).status.success(),
                "the control: the Unix socket is reachable otherwise"
            );
            let out = sh(&replay, &unix_try);
            assert!(!out.status.success(), "{out:?}");
            assert!(
                sh(&loopback, "/usr/bin/security list-keychains").status.success(),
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
