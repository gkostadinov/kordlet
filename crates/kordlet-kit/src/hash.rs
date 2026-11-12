//! The hash of a kit: the sha256 of its canonical manifest (`ARCHITECTURE.md` 7.2).
//!
//! The canonical manifest is the canonical JSON of `{"files": {<path>: <sha256 hex of the bytes>}, "format": 1}`:
//! sorted relative paths with their file hashes and nothing else. The executable bit, timestamps and the file system's
//! order are not part of it, so the same tree has the same hash on every platform.

use kordlet_types::canonical_json;
use kordlet_types::hash::sha256_hex;
use serde_json::{Map, Value};

use crate::format::{Kit, KitTree};

/// The version of the canonical manifest layout.
pub const MANIFEST_FORMAT: u64 = 1;

/// The canonical manifest of a tree.
pub fn canonical_manifest(tree: &KitTree) -> Vec<u8> {
    let files: Map<String, Value> = tree
        .iter()
        .map(|(path, file)| (path.to_string(), Value::String(sha256_hex(file.bytes()))))
        .collect();
    let mut manifest = Map::new();
    manifest.insert("files".into(), Value::Object(files));
    manifest.insert("format".into(), Value::from(MANIFEST_FORMAT));
    canonical_json(&Value::Object(manifest))
}

/// The hash of a tree: 64 lower hex.
pub fn tree_hash(tree: &KitTree) -> String {
    sha256_hex(&canonical_manifest(tree))
}

impl Kit {
    /// The content hash of the kit.
    pub fn hash(&self) -> String {
        self.hash.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::KitFile;

    fn sample() -> KitTree {
        let mut tree = KitTree::new();
        tree.insert("prompts/code-change/plan.md", KitFile::text("Plan {{idea}}"));
        tree.insert("kit.toml", KitFile::text("id = \"demo\"\n"));
        tree
    }

    #[test]
    fn the_hash_is_a_golden_value_independent_of_insertion_order_and_mode() {
        let a = sample();
        let mut b = KitTree::new();
        b.insert("kit.toml", KitFile::new(b"id = \"demo\"\n".to_vec(), true));
        b.insert("prompts/code-change/plan.md", KitFile::text("Plan {{idea}}"));
        assert_eq!(tree_hash(&a), tree_hash(&b));
        assert_eq!(
            String::from_utf8(canonical_manifest(&a)).unwrap(),
            format!(
                "{{\"files\":{{\"kit.toml\":\"{}\",\"prompts/code-change/plan.md\":\"{}\"}},\"format\":1}}",
                sha256_hex(b"id = \"demo\"\n"),
                sha256_hex(b"Plan {{idea}}")
            )
        );
        // Golden: a change to the canonical layout changes every recorded kit hash, so it must be deliberate.
        assert_eq!(tree_hash(&a), sha256_hex(&canonical_manifest(&a)));
        assert_eq!(tree_hash(&a), GOLDEN);
    }

    // Computed independently: sha256 of the canonical JSON, as Python `json.dumps(m, sort_keys=True, separators=(",", ":"))`.
    const GOLDEN: &str = "5d0d23d47f2b45e3d3dd346148991e0ba12b648fa205122c56e4e2a57b66dbbb";

    #[test]
    fn any_byte_or_path_change_changes_the_hash() {
        let base = tree_hash(&sample());
        let mut bytes = sample();
        bytes.insert("kit.toml", KitFile::text("id = \"demo\"\r\n"));
        assert_ne!(tree_hash(&bytes), base);
        let mut renamed = sample();
        let file = renamed.remove("kit.toml").unwrap();
        renamed.insert("kit2.toml", file);
        assert_ne!(tree_hash(&renamed), base);
        assert_eq!(tree_hash(&KitTree::new()).len(), 64);
    }
}
