//! The kit store (`ARCHITECTURE.md` 7.2, P7-01): content-addressed variants and champion pointers.
//!
//! A variant is a kit tree frozen and addressed by its hash (`crate::hash::tree_hash`). [`KitStore::put`] validates a
//! tree as a variant above L0 (the builtin kit is compiled in and never stored), writes every file and the canonical
//! manifest to the content store, and answers the hash, which is the store digest of that manifest. [`KitStore::get`]
//! reads a variant back and verifies it. The champion of each scope is a journaled pointer (`kit.champion_set`,
//! `kordlet_domain::command::kit`); the store keeps the pointers' history so [`KitStore::champion`] can answer what a
//! scope's champion was at any time.

use std::collections::BTreeMap;

use kordlet_journal::Cas;
use kordlet_journal::cas::Sha256;
use kordlet_types::TsUs;
use serde_json::Value;

use crate::format::{KitFile, KitTree, Layer, Manifest};
use crate::validate::{Finding, Policy, validate_with};

/// Why the store refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the kit does not validate ({} findings)", .0.len())]
    Invalid(Vec<Finding>),
    #[error("the builtin layer is not stored")]
    Builtin,
    #[error("the store: {0}")]
    Cas(String),
    #[error("the stored variant is damaged: {0}")]
    Damaged(&'static str),
}

/// The variants and the champion pointers.
#[derive(Debug, Clone)]
pub struct KitStore {
    cas: Cas,
    /// Per scope key: `(from_us, variant)`, oldest first. `None` falls back to the less specific layers.
    pointers: BTreeMap<String, Vec<(i64, Option<String>)>>,
}

impl KitStore {
    pub fn new(cas: Cas) -> KitStore {
        KitStore {
            cas,
            pointers: BTreeMap::new(),
        }
    }

    /// Validates `tree` as a variant (never L0) under `policy` and stores it; answers its hash.
    pub fn put(&self, tree: &KitTree, policy: &Policy) -> Result<String, StoreError> {
        validate_with(tree, policy).map_err(StoreError::Invalid)?;
        if Manifest::of(tree).map(|m| m.layer).ok() == Some(Layer::L0) {
            return Err(StoreError::Builtin);
        }
        for (_, file) in tree.iter() {
            self.cas.put(file.bytes()).map_err(|e| StoreError::Cas(e.to_string()))?;
        }
        let manifest = crate::hash::canonical_manifest(tree);
        let digest = self.cas.put(&manifest).map_err(|e| StoreError::Cas(e.to_string()))?;
        Ok(digest.hex())
    }

    /// Reads a variant back; `None` when it is not stored.
    pub fn get(&self, variant: &str) -> Result<Option<KitTree>, StoreError> {
        let digest = Sha256::from_hex(variant).ok_or(StoreError::Damaged("not a variant hash"))?;
        let Some(bytes) = self.cas.get(&digest).map_err(|e| StoreError::Cas(e.to_string()))? else {
            return Ok(None);
        };
        let manifest: Value = serde_json::from_slice(&bytes).map_err(|_| StoreError::Damaged("manifest"))?;
        let files = manifest
            .get("files")
            .and_then(Value::as_object)
            .ok_or(StoreError::Damaged("manifest files"))?;
        let mut tree = KitTree::new();
        for (path, hash) in files {
            let d = hash
                .as_str()
                .and_then(Sha256::from_hex)
                .ok_or(StoreError::Damaged("file hash"))?;
            let file = self
                .cas
                .get(&d)
                .map_err(|e| StoreError::Cas(e.to_string()))?
                .ok_or(StoreError::Damaged("a file is missing"))?;
            tree.insert(path.clone(), KitFile::new(file, false));
        }
        if crate::hash::tree_hash(&tree) != variant {
            return Err(StoreError::Damaged("the tree does not hash to its name"));
        }
        Ok(Some(tree))
    }

    /// Records a journaled pointer move (`kit.champion_set`) at `at`.
    pub fn set_champion(&mut self, scope: &str, variant: Option<String>, at: TsUs) {
        let history = self.pointers.entry(scope.to_string()).or_default();
        history.push((at.0, variant));
        history.sort_by_key(|(t, _)| *t);
    }

    /// Loads the pointers from the journaled `kit` documents (`{scope, history: [{variant, at_us}]}`).
    pub fn load_pointers<'a>(&mut self, docs: impl IntoIterator<Item = &'a Value>) {
        for doc in docs {
            let Some(scope) = doc.get("scope").and_then(Value::as_str) else {
                continue;
            };
            for h in doc.get("history").and_then(Value::as_array).into_iter().flatten() {
                let at = h.get("at_us").and_then(Value::as_i64).unwrap_or(0);
                let variant = h.get("variant").and_then(Value::as_str).map(str::to_string);
                self.set_champion(scope, variant, TsUs(at));
            }
        }
    }

    /// The champion of `scope` at `as_of`.
    pub fn champion(&self, scope: &str, as_of: TsUs) -> Option<String> {
        self.pointers
            .get(scope)?
            .iter()
            .rev()
            .find(|(t, _)| *t <= as_of.0)
            .and_then(|(_, v)| v.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(layer: &str, plan: &str) -> KitTree {
        let mut t = KitTree::new();
        t.insert(
            "kit.toml",
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"{layer}\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        t.insert("review/rubric.md", KitFile::text(plan.to_string()));
        t
    }

    #[test]
    fn variants_round_trip_by_hash_and_champions_answer_as_of_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = KitStore::new(Cas::open(&dir.path().join("cas")).unwrap());
        let policy = Policy::default();
        let a = variant("L3", "Check the tests.");
        let h = store.put(&a, &policy).unwrap();
        assert_eq!(h, crate::hash::tree_hash(&a));
        assert_eq!(store.get(&h).unwrap().unwrap(), {
            let mut back = KitTree::new();
            for (p, f) in a.iter() {
                back.insert(p, KitFile::new(f.bytes().to_vec(), false));
            }
            back
        });
        assert!(store.get(&"0".repeat(64)).unwrap().is_none());
        assert!(matches!(
            store.put(&variant("L0", "x"), &policy),
            Err(StoreError::Invalid(_) | StoreError::Builtin)
        ));
        let mut scripted = variant("L3", "Check the tests.");
        scripted.insert("scripts/x.sh", KitFile::text("#!/bin/sh\n"));
        assert!(matches!(store.put(&scripted, &policy), Err(StoreError::Invalid(_))));
        store.set_champion("project:demo", Some(h.clone()), TsUs(100));
        store.set_champion("project:demo", None, TsUs(200));
        assert_eq!(store.champion("project:demo", TsUs(50)), None);
        assert_eq!(store.champion("project:demo", TsUs(150)), Some(h));
        assert_eq!(store.champion("project:demo", TsUs(250)), None);
    }
}
