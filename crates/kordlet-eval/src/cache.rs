//! The eval cache (`ARCHITECTURE.md` 7.4, P7-09).
//!
//! A session's result is content-addressed by everything that decides it: the provider, the account class, the model
//! version, the prompt, the context tree and the kit hash ([`CacheKey`]). A replicate that would repeat a cached
//! session is answered from the cache at no cost. Each replicate has its own key (a replicate is a separate sample,
//! never the same one counted twice), and only a session that ran to the end is cached: an infrastructure failure is
//! tried again next time. The cache lives in the eval directory as one JSON file per entry, named by the key's
//! digest, written atomically.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Everything that decides a session's result.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CacheKey {
    pub provider: String,
    pub account_class: String,
    pub model_version: String,
    pub prompt_sha256: String,
    pub context_tree_sha256: String,
    pub kit_hash: String,
    /// The replicate this session is.
    pub replicate: u32,
}

impl CacheKey {
    /// The key's digest: the sha256 of its canonical JSON.
    pub fn digest(&self) -> String {
        let v = serde_json::json!({
            "provider": self.provider, "account_class": self.account_class, "model_version": self.model_version,
            "prompt_sha256": self.prompt_sha256, "context_tree_sha256": self.context_tree_sha256,
            "kit_hash": self.kit_hash, "replicate": self.replicate,
        });
        kordlet_types::hash::sha256_hex(&kordlet_types::canonical_json(&v))
    }
}

/// One cached result.
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    pub output: Value,
    /// What the session cost when it ran.
    pub cost_usd: f64,
}

/// The cache: in memory, persisted under a directory when one is given.
#[derive(Debug, Default)]
pub struct EvalCache {
    dir: Option<PathBuf>,
    entries: BTreeMap<String, Cached>,
    pub hits: u64,
    pub misses: u64,
}

impl EvalCache {
    pub fn in_memory() -> EvalCache {
        EvalCache::default()
    }

    /// A cache persisted under `dir` (created 0700).
    pub fn at(dir: &Path) -> std::io::Result<EvalCache> {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(EvalCache {
            dir: Some(dir.to_path_buf()),
            ..EvalCache::default()
        })
    }

    fn load(&self, digest: &str) -> Option<Cached> {
        let path = self.dir.as_ref()?.join(format!("{digest}.json"));
        let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        Some(Cached {
            output: v.get("output").cloned().unwrap_or(Value::Null),
            cost_usd: v.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    /// The cached result for `key`, or `run()`'s; answers the result and what this call cost (zero on a hit). Only
    /// an `Ok` result is stored; an `Err` (the session did not run to the end) carries its cost and is not cached.
    pub fn get_or_run(
        &mut self,
        key: &CacheKey,
        run: impl FnOnce() -> Result<Cached, (String, f64)>,
    ) -> Result<(Value, f64), (String, f64)> {
        let digest = key.digest();
        if let Some(hit) = self.entries.get(&digest).cloned().or_else(|| self.load(&digest)) {
            self.hits += 1;
            self.entries.insert(digest, hit.clone());
            return Ok((hit.output, 0.0));
        }
        self.misses += 1;
        let fresh = run()?;
        if let Some(dir) = &self.dir {
            let body = serde_json::json!({"output": fresh.output, "cost_usd": fresh.cost_usd});
            let tmp = dir.join(format!(".{digest}.tmp"));
            if std::fs::write(&tmp, body.to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, dir.join(format!("{digest}.json")));
            }
        }
        self.entries.insert(digest, fresh.clone());
        Ok((fresh.output, fresh.cost_usd))
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(kit: &str) -> CacheKey {
        CacheKey {
            provider: "fake".into(),
            account_class: "subscription".into(),
            model_version: "m-1".into(),
            prompt_sha256: "p".into(),
            context_tree_sha256: "c".into(),
            kit_hash: kit.into(),
            replicate: 0,
        }
    }

    #[test]
    fn a_cache_hit_costs_nothing_and_any_input_change_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = EvalCache::at(&tmp.path().join("cache")).unwrap();
        let mut runs = 0;
        let mut run = || {
            runs += 1;
            Ok(Cached {
                output: json!({"patch": "diff"}),
                cost_usd: 0.4,
            })
        };
        assert_eq!(
            cache.get_or_run(&key("k1"), &mut run),
            Ok((json!({"patch": "diff"}), 0.4))
        );
        assert_eq!(
            cache.get_or_run(&key("k1"), &mut run).unwrap().1,
            0.0,
            "a hit costs nothing"
        );
        assert_eq!(
            cache.get_or_run(&key("k2"), &mut run).unwrap().1,
            0.4,
            "another kit is another key"
        );
        assert_eq!(runs, 2);
        // A new process finds the entry on disk.
        let mut reopened = EvalCache::at(&tmp.path().join("cache")).unwrap();
        assert_eq!(
            reopened.get_or_run(&key("k1"), || panic!("must not run")).unwrap().1,
            0.0
        );
        assert_ne!(key("a").digest(), key("b").digest());
        let mut second = key("k1");
        second.replicate = 1;
        assert_ne!(second.digest(), key("k1").digest(), "a replicate is its own sample");
        // A failure is not cached.
        let fail = cache.get_or_run(&key("k3"), || Err(("egress down".into(), 0.1)));
        assert_eq!(fail, Err(("egress down".to_string(), 0.1)));
        let again = || {
            Ok(Cached {
                output: json!({}),
                cost_usd: 0.4,
            })
        };
        assert_eq!(cache.get_or_run(&key("k3"), again).unwrap().1, 0.4, "tried again");
    }
}
