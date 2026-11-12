//! macOS: a Seatbelt profile run through `/usr/bin/sandbox-exec`.
//!
//! The policy allows by default and then denies, because later rules win in SBPL: every write except the writable
//! directories and the terminal devices, every read and write under the denied paths, and every network operation
//! except to and from loopback. The policy text is built on every platform so it can be checked anywhere.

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
    }

    #[cfg(target_os = "macos")]
    mod live {
        use super::super::*;
        use std::fs;

        fn sh(profile: &SandboxProfile, script: &str) -> std::process::Output {
            command(profile, &["/bin/sh".into(), "-c".into(), script.into()])
                .output()
                .unwrap()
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
