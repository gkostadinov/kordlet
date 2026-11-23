//! The effect catalogue (`ARCHITECTURE.md` 8.2, P8-02). A frozen safety surface (F1, F3).
//!
//! The effect types the custody process performs, and what parameters each takes. Tier 3 types take typed parameters
//! or a hash-pinned artifact, never a raw argv: [`check_params`] refuses an `argv` (or a `command`, `script` or
//! `shell` text) in a tier 3 type's parameters, and requires the `sha256` a hash-pinned type names.

use serde_json::Value;

/// Every effect type of the catalogue (`probe.*` matches any probe).
pub const EFFECT_TYPES: &[&str] = &[
    "git.push",
    "forge.pr_open",
    "forge.pr_merge",
    "deploy.run",
    "deploy.production",
    "ssh.exec",
    "host.exec",
    "file.push",
    "service.validate_config",
    "service.reload",
    "vm.snapshot",
    "vm.start",
    "vm.shutdown_synced",
    "vm.reset_guarded",
    "vm.guest_exec",
    "disk.write_image",
    "host.reboot",
    "device.read_identity",
    "device.flash",
    "device.dispatch",
    "probe.*",
];

/// Types that act on a host, hardware or production: typed parameters only.
pub const TYPED_ONLY: &[&str] = &[
    "deploy.production",
    "service.reload",
    "disk.write_image",
    "host.reboot",
    "device.flash",
    "device.dispatch",
    "vm.reset_guarded",
];

/// Types pinned to an artifact by its hash.
pub const HASH_PINNED: &[&str] = &["file.push", "disk.write_image", "device.flash", "device.dispatch"];

/// Why a plan's parameters were refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogueError {
    #[error("{0} is not an effect type of the catalogue")]
    Unknown(String),
    #[error("{0} takes typed parameters, never a raw command")]
    RawCommand(String),
    #[error("{0} is pinned to an artifact: it needs a sha256 of 64 hex characters")]
    NoHash(String),
}

/// Whether `effect_type` is in the catalogue.
pub fn known(effect_type: &str) -> bool {
    EFFECT_TYPES.contains(&effect_type) || effect_type.strip_prefix("probe.").is_some_and(|r| !r.is_empty())
}

/// Checks an effect's parameters against the catalogue.
pub fn check_params(effect_type: &str, params: &Value) -> Result<(), CatalogueError> {
    if !known(effect_type) {
        return Err(CatalogueError::Unknown(effect_type.to_string()));
    }
    if TYPED_ONLY.contains(&effect_type) {
        let raw = ["argv", "command", "script", "shell", "cmd"]
            .iter()
            .any(|k| params.get(k).is_some_and(|v| !v.is_null()));
        if raw {
            return Err(CatalogueError::RawCommand(effect_type.to_string()));
        }
    }
    if HASH_PINNED.contains(&effect_type) {
        let ok = params
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()));
        if !ok {
            return Err(CatalogueError::NoHash(effect_type.to_string()));
        }
    }
    Ok(())
}

/// The largest artifact a hash-pinned effect takes (an image, a firmware file, a print job).
pub const MAX_PINNED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Why a hash-pinned artifact was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PinError {
    #[error("the artifact path must be absolute and must not look like an option")]
    Path,
    #[error("the artifact is not a regular file reached without a symlink")]
    NotRegular,
    #[error("the artifact is larger than {MAX_PINNED_BYTES} bytes")]
    TooLarge,
    #[error("the artifact does not hash to the permitted sha256")]
    Hash,
    #[error("the artifact cannot be read or staged: {0}")]
    Io(String),
}

/// Reads a hash-pinned artifact: an absolute path that does not start with `-`, a regular file whose last component
/// is not a symlink (and is the same file once opened), at most [`MAX_PINNED_BYTES`]; its bytes must hash to `sha`.
pub fn read_pinned(path: &str, sha: &str) -> Result<Vec<u8>, PinError> {
    use std::io::Read;
    let p = std::path::Path::new(path);
    if !p.is_absolute() || path.starts_with('-') {
        return Err(PinError::Path);
    }
    let io = |e: std::io::Error| PinError::Io(e.kind().to_string());
    let link = std::fs::symlink_metadata(p).map_err(io)?;
    if !link.file_type().is_file() {
        return Err(PinError::NotRegular);
    }
    let file = std::fs::File::open(p).map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != link.dev() || meta.ino() != link.ino() {
            return Err(PinError::NotRegular);
        }
    }
    if !meta.is_file() {
        return Err(PinError::NotRegular);
    }
    if meta.len() > MAX_PINNED_BYTES {
        return Err(PinError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_PINNED_BYTES + 1).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() as u64 > MAX_PINNED_BYTES {
        return Err(PinError::TooLarge);
    }
    if kordlet_types::hash::sha256_hex(&bytes) != sha {
        return Err(PinError::Hash);
    }
    Ok(bytes)
}

/// Copies checked bytes into the private, content-addressed stage `dir` (`<sha>.bin`, read-only) and returns that
/// path: the tool is handed the copy, so the file that was hashed is the file that is written, whatever happens to
/// the original afterwards.
pub fn stage_pinned(dir: &std::path::Path, sha: &str, bytes: &[u8]) -> Result<std::path::PathBuf, PinError> {
    use std::io::Write;
    if !dir.is_absolute() || sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(PinError::Path);
    }
    let io = |e: std::io::Error| PinError::Io(e.kind().to_string());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(io)?;
    let dest = dir.join(format!("{sha}.bin"));
    if read_pinned(&dest.to_string_lossy(), sha).is_ok() {
        return Ok(dest);
    }
    let part = dir.join(format!("{sha}.{}.part", std::process::id()));
    let _ = std::fs::remove_file(&part);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(io)?;
    f.write_all(bytes).and_then(|()| f.sync_all()).map_err(io)?;
    let mut perms = f.metadata().map_err(io)?.permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&part, perms).map_err(io)?;
    let _ = std::fs::remove_file(&dest);
    std::fs::rename(&part, &dest).map_err(io)?;
    Ok(dest)
}

/// Re-checks a staged artifact right before it is used: under `dir`, named by its hash, still hashing to it. Returns
/// the hash.
pub fn recheck_staged(dir: &std::path::Path, path: &str) -> Result<String, PinError> {
    let p = std::path::Path::new(path);
    if p.parent() != Some(dir) {
        return Err(PinError::Path);
    }
    let sha = p
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".bin"))
        .ok_or(PinError::Path)?
        .to_string();
    read_pinned(path, &sha)?;
    Ok(sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_raw_command_never_makes_a_tier_3_plan_and_pinned_types_need_their_hash() {
        assert_eq!(
            check_params("host.reboot", &json!({"argv": ["reboot", "-f"]})),
            Err(CatalogueError::RawCommand("host.reboot".into()))
        );
        assert!(check_params("host.reboot", &json!({"mode": "graceful"})).is_ok());
        assert_eq!(
            check_params("device.flash", &json!({"image": "fw.bin"})),
            Err(CatalogueError::NoHash("device.flash".into()))
        );
        assert!(check_params("device.flash", &json!({"sha256": "a".repeat(64)})).is_ok());
        assert!(
            check_params("ssh.exec", &json!({"argv": ["uptime"]})).is_ok(),
            "exec types take an argv"
        );
        assert!(check_params("probe.http", &json!({})).is_ok());
        assert_eq!(
            check_params("rm.everything", &json!({})),
            Err(CatalogueError::Unknown("rm.everything".into()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pinned_artifact_is_a_regular_file_by_its_hash_and_is_used_from_a_private_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("fw.bin");
        std::fs::write(&real, b"firmware").unwrap();
        let sha = kordlet_types::hash::sha256_hex(b"firmware");
        let path = real.to_string_lossy().into_owned();
        assert!(read_pinned(&path, &sha).is_ok());
        assert_eq!(read_pinned("fw.bin", &sha), Err(PinError::Path), "relative");
        assert_eq!(read_pinned(&path, &"0".repeat(64)), Err(PinError::Hash));
        let link = tmp.path().join("link.bin");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_pinned(&link.to_string_lossy(), &sha), Err(PinError::NotRegular));
        assert_eq!(read_pinned("/dev/zero", &sha), Err(PinError::NotRegular));
        let stage = tmp.path().join("stage");
        let staged = stage_pinned(&stage, &sha, b"firmware").unwrap();
        // The original is swapped after the check: the staged copy is what is used, and it still checks.
        std::fs::write(&real, b"evil").unwrap();
        assert_eq!(recheck_staged(&stage, &staged.to_string_lossy()).unwrap(), sha);
        assert!(recheck_staged(&stage, &path).is_err(), "only staged files");
        assert_eq!(stage_pinned(&stage, &sha, b"firmware").unwrap(), staged, "idempotent");
    }
}
