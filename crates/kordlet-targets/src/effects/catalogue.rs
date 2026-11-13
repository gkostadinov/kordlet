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
    "ssh.exec",
    "host.exec",
    "file.push",
    "service.validate_config",
    "service.reload",
    "vm.start",
    "vm.shutdown_synced",
    "vm.reset_guarded",
    "disk.write_image",
    "host.reboot",
    "device.read_identity",
    "device.flash",
    "device.dispatch",
    "probe.*",
];

/// Types that act on a host, hardware or production: typed parameters only.
pub const TYPED_ONLY: &[&str] = &[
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
}
