//! Release manifests as the launcher reads them (`ARCHITECTURE.md` 10.3).
//!
//! The checks themselves live in `kordlet_worker::update`, which the worker's updater and the launcher share: a
//! manifest is installed only when its signature verifies under the pinned release key, its `sequence` is not below the
//! installed one (or a signed rollback names it), it speaks a protocol this build speaks, and the binary for this
//! target has the manifest's size and hash. This module adds what only the launcher needs.

use std::path::Path;

use kordlet_types::events::release::SignedManifest;
use kordlet_worker::update::MAX_MANIFEST_BYTES;

/// Reads a signed manifest file (at most [`MAX_MANIFEST_BYTES`]).
pub fn read(path: &Path) -> Result<SignedManifest, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return Err(format!("{} is not a manifest file", path.display()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{} is not a signed manifest: {e}", path.display()))
}

/// Whether version `have` is at least `need`, comparing dotted numbers (a non-numeric part compares as 0).
pub fn version_at_least(have: &str, need: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (mut a, mut b) = (parse(have), parse(need));
    a.resize(3, 0);
    b.resize(3, 0);
    a >= b
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kordlet_secrets::sign::{self, Signer};
    use kordlet_types::events::release::{ReleaseManifest, ReleaseTarget};
    use kordlet_worker::update::{Installed, accept, check_binary, this_target};

    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(version_at_least("2.10.0", "2.9.9"));
        assert!(version_at_least("2.0.0", "2.0"));
        assert!(!version_at_least("1.9.9", "2.0.0"));
    }

    #[test]
    fn a_manifest_file_is_read_and_checked_with_the_shared_rules() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Signer::from_seed(&[4; 32]);
        let manifest = ReleaseManifest {
            version: "2.1.0".into(),
            sequence: 3,
            targets: BTreeMap::from([(
                this_target(),
                ReleaseTarget {
                    sha256: kordlet_types::hash::sha256_hex(b"bin"),
                    size: 3,
                },
            )]),
            min_launcher: "2.0.0".into(),
            protocols: vec![1],
        };
        let signed = SignedManifest {
            signature: signer.sign(sign::RELEASE, &manifest.signing_bytes()).to_hex(),
            manifest,
        };
        let path = dir.path().join("release.json");
        std::fs::write(&path, serde_json::to_vec(&signed).unwrap()).unwrap();
        let read_back = read(&path).unwrap();
        let key = signer.public_key();
        let installed = Installed {
            key: &key,
            sequence: 2,
            failed: &[],
            rollbacks: &[],
        };
        assert_eq!(accept(&read_back, &installed), Ok(()));
        assert!(check_binary(&read_back.manifest, b"bin").is_ok());
        std::fs::write(&path, b"{}").unwrap();
        assert!(read(&path).is_err());

        // What `cargo xtask dist` writes is unsigned: as a signed manifest with no signature it is refused.
        let unsigned = SignedManifest {
            manifest: read_back.manifest.clone(),
            signature: String::new(),
        };
        assert!(accept(&unsigned, &installed).is_err());
    }
}
