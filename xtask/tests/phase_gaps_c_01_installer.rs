//! The POSIX installer of P11-03 under local CI, which until now only the manual release workflow ran: a dry run
//! against a dist directory changes nothing, and `packaging/install/test-install.sh` installs a release signed with a
//! throwaway key, refuses a tampered artifact and a foreign signer, and purges without touching configuration. Every
//! file it writes lives in a scratch directory it removes; nothing is downloaded.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repository root")
        .to_path_buf()
}

fn has(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("phase-gaps-c-01-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_dry_run_from_a_local_dist_directory_verifies_the_checksum_and_changes_nothing() {
    if !(has("shasum") || has("sha256sum")) {
        eprintln!("skipped: neither shasum nor sha256sum is available");
        return;
    }
    let dir = scratch("dry");
    let dist = dir.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    // Every artifact name the installer may pick, with a checksum list over them, as `cargo xtask dist` writes it.
    use sha2::Digest as _;
    let mut sums = String::new();
    for triple in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "aarch64-unknown-linux-musl",
        "x86_64-unknown-linux-musl",
    ] {
        let name = format!("kordlet-{triple}");
        std::fs::write(dist.join(&name), b"#!/bin/sh\necho test\n").unwrap();
        let hash: String = sha2::Sha256::digest(b"#!/bin/sh\necho test\n")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        sums.push_str(&format!("{hash}  {name}\n"));
    }
    std::fs::write(dist.join("SHA256SUMS"), sums).unwrap();
    let prefix = dir.join("prefix");
    let out = Command::new("sh")
        .arg(repo().join("packaging/install/install.sh"))
        .arg("--dry-run")
        .arg("--from")
        .arg(&dist)
        .arg("--prefix")
        .arg(&prefix)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        stdout.contains("matches SHA256SUMS"),
        "the checksum is checked in a dry run: {stdout}"
    );
    assert!(
        stdout.contains("would verify SHA256SUMS.sig"),
        "an unsigned dist is not installed: {stdout}"
    );
    assert!(stdout.contains("dry run: nothing was changed"), "{stdout}");
    assert!(!prefix.exists(), "a dry run creates nothing");
}

#[test]
fn the_installer_script_test_passes() {
    if !has("ssh-keygen") || !(has("shasum") || has("sha256sum")) {
        eprintln!("skipped: ssh-keygen and shasum or sha256sum are needed");
        return;
    }
    let out = Command::new("sh")
        .arg(repo().join("packaging/install/test-install.sh"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        stdout.contains("all checks passed") || stdout.contains("skipped: no artifact"),
        "{stdout}"
    );
}
