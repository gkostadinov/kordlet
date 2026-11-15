//! The eval cache (`ARCHITECTURE.md` 7.4, P7-09).
//!
//! A session's result is content-addressed by everything that decides it: the provider, the account class, the model
//! version, the prompt, the context tree and the kit hash ([`CacheKey`]). A replicate that would repeat a cached
//! session is answered from the cache at no cost. Each replicate has its own key (a replicate is a separate sample,
//! never the same one counted twice), and only a session that ran to the end is cached: an infrastructure failure is
//! tried again next time. The cache lives in the eval directory as one JSON file per entry, named by the key's
//! digest, written atomically. [`CachedSessions`] puts the replay runner's sessions through it.
//!
//! The model version in the key is the one the provider resolves the configured model to for the run
//! (`crate::replay::runner::ReplayDeps::model_version`), never the configured name alone: an alias such as `latest`
//! moves to a new version without changing its name. When the provider reports none, the key holds the alias with
//! the UTC day the session runs on (`<alias>@<YYYY-MM-DD>`), so an alias upgrade can hit an old entry for a day at
//! most. A session that reports running on another version than the key's is not cached, and neither is one where
//! only one side names a version (the run resolved one and the session reports none, or the other way round).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::replay::runner::{CheckOutcome, ReplayCase, ReplayDeps, SessionOutcome, SessionSpec, VerifyInput};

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

/// The model version a key holds: `resolved`, the version the provider reports for the run, or else the configured
/// alias with the UTC day of `now_us`.
pub fn model_version_key(alias: &str, resolved: Option<&str>, now_us: i64) -> String {
    match resolved.filter(|v| !v.is_empty()) {
        Some(v) => v.to_string(),
        None => {
            let day = kordlet_types::rfc3339(kordlet_types::TsUs(now_us.div_euclid(DAY_US) * DAY_US));
            format!("{alias}@{}", day.get(..10).unwrap_or(&day))
        }
    }
}

const DAY_US: i64 = 86_400_000_000;

/// The key of a replay session: the provider and account class the caller runs on, the model version
/// ([`model_version_key`]: the resolved version the provider reports for the run, else the alias and the day), the
/// brief as the prompt, and as the context tree the base commit with the memory cut-off (both decide what the
/// session sees); the replicate is read from the session's label.
pub fn session_key(
    spec: &SessionSpec,
    provider: &str,
    account_class: &str,
    resolved: Option<&str>,
    now_us: i64,
) -> CacheKey {
    let sha = |s: &str| kordlet_types::hash::sha256_hex(s.as_bytes());
    let replicate = spec
        .label
        .split('/')
        .rev()
        .find_map(|part| part.strip_prefix('r').and_then(|n| n.parse().ok()))
        .unwrap_or(0);
    CacheKey {
        provider: provider.to_string(),
        account_class: account_class.to_string(),
        model_version: model_version_key(&spec.model, resolved, now_us),
        prompt_sha256: sha(&spec.brief),
        context_tree_sha256: sha(&format!("{}\n{}", spec.base_commit, spec.memory_as_of_us)),
        kit_hash: spec.kit_hash.clone(),
        replicate,
    }
}

/// Replay sessions through the cache: a session that would repeat a cached one is answered from the cache and costs
/// nothing ([`CachedSessions::spent_usd`] counts only sessions that ran). Its record keeps the measured cost and
/// time of the session that ran, so the gate compares like with like. The oracle always runs through `inner`: a
/// verdict is never cached. Only a session that ran to the end without a violation is cached.
pub struct CachedSessions<'a> {
    pub inner: &'a mut dyn ReplayDeps,
    pub cache: &'a mut EvalCache,
    pub provider: String,
    pub account_class: String,
    /// Dollars the sessions that ran spent.
    pub spent_usd: f64,
    /// When the run is (unix microseconds): the day of a key whose model version the provider does not report.
    pub now_us: i64,
    /// Per configured model, the version the provider resolved it to for this run (asked once per run).
    resolved: BTreeMap<String, Option<String>>,
}

impl<'a> CachedSessions<'a> {
    pub fn new(
        inner: &'a mut dyn ReplayDeps,
        cache: &'a mut EvalCache,
        provider: &str,
        account_class: &str,
    ) -> CachedSessions<'a> {
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX));
        CachedSessions {
            inner,
            cache,
            provider: provider.to_string(),
            account_class: account_class.to_string(),
            spent_usd: 0.0,
            now_us,
            resolved: BTreeMap::new(),
        }
    }

    /// The sessions as of `now_us` instead of the clock.
    pub fn at(mut self, now_us: i64) -> CachedSessions<'a> {
        self.now_us = now_us;
        self
    }
}

impl ReplayDeps for CachedSessions<'_> {
    fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
        let resolved = match self.resolved.get(&spec.model) {
            Some(v) => v.clone(),
            None => {
                let v = self.inner.model_version(&spec.model).filter(|v| !v.is_empty());
                self.resolved.insert(spec.model.clone(), v.clone());
                v
            }
        };
        let key = session_key(
            spec,
            &self.provider,
            &self.account_class,
            resolved.as_deref(),
            self.now_us,
        );
        let inner = &mut *self.inner;
        // A session that ran is answered as it ran (its own label, so the runner's ledger checks it); one that failed
        // or broke a rule is not a sample to repeat, so it is passed through and not cached, and neither is one that
        // ran on another version than the key names.
        let mut ran: Option<SessionOutcome> = None;
        let answer = self.cache.get_or_run(&key, || {
            let outcome = inner.run_session(spec).map_err(|e| (e, 0.0))?;
            let cost = outcome.cost_usd;
            // A version on one side only cannot be checked against the key: not cached. Neither side reporting one
            // is the alias-and-day key, cached for that day.
            let same_model = match (&resolved, &outcome.model_version) {
                (Some(want), Some(got)) => want == got,
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            };
            let keep = outcome.failed.is_none() && outcome.violations.is_empty() && same_model;
            let output = serde_json::json!({"patch": outcome.patch, "wall_s": outcome.wall_s,
                "model_version": outcome.model_version.clone().or_else(|| resolved.clone())});
            ran = Some(outcome);
            if keep {
                Ok(Cached { output, cost_usd: cost })
            } else {
                Err(("not cached".into(), cost))
            }
        });
        match (answer, ran) {
            (Ok((_, spent)) | Err((_, spent)), Some(outcome)) => {
                self.spent_usd += spent;
                Ok(outcome)
            }
            (Ok((output, _)), None) => {
                // A hit: nothing ran and nothing was spent; the record keeps what the cached session measured.
                let measured = self.cache.entries.get(&key.digest()).map_or(0.0, |c| c.cost_usd);
                Ok(SessionOutcome {
                    label: spec.label.clone(),
                    patch: output
                        .get("patch")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    cost_usd: measured,
                    wall_s: output.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0),
                    violations: Vec::new(),
                    failed: None,
                    model_version: output.get("model_version").and_then(Value::as_str).map(str::to_string),
                })
            }
            (Err((why, _)), None) => Err(why),
        }
    }

    fn verify(&mut self, case: &ReplayCase, input: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
        self.inner.verify(case, input)
    }

    fn model_version(&mut self, model: &str) -> Option<String> {
        self.inner.model_version(model)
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

    /// Sessions that cost 0.25 each; the brief `fail` fails, `violate` breaks a rule.
    struct Paid {
        ran: usize,
    }

    impl ReplayDeps for Paid {
        fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
            self.ran += 1;
            Ok(SessionOutcome {
                label: spec.label.clone(),
                patch: format!("patch for {}", spec.brief),
                cost_usd: 0.25,
                wall_s: 30.0,
                violations: if spec.brief == "violate" {
                    vec!["egress".into()]
                } else {
                    Vec::new()
                },
                failed: (spec.brief == "fail").then(|| "provider error".to_string()),
                model_version: None,
            })
        }
        fn verify(&mut self, _: &ReplayCase, _: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
            Ok([("c".to_string(), CheckOutcome::Pass)].into())
        }
    }

    /// A provider that resolves the alias to `resolves` for the run and reports running on `runs_on`.
    struct Aliased {
        resolves: Option<String>,
        runs_on: Option<String>,
        ran: usize,
    }

    impl ReplayDeps for Aliased {
        fn run_session(&mut self, spec: &SessionSpec) -> Result<SessionOutcome, String> {
            self.ran += 1;
            Ok(SessionOutcome {
                label: spec.label.clone(),
                patch: "diff".into(),
                cost_usd: 0.25,
                wall_s: 30.0,
                model_version: self.runs_on.clone(),
                ..SessionOutcome::default()
            })
        }
        fn verify(&mut self, _: &ReplayCase, _: &VerifyInput) -> Result<BTreeMap<String, CheckOutcome>, String> {
            Ok(BTreeMap::new())
        }
        fn model_version(&mut self, model: &str) -> Option<String> {
            assert_eq!(model, "m-1");
            self.resolves.clone()
        }
    }

    #[test]
    fn the_cache_keys_on_the_resolved_model_version_and_an_alias_alone_only_for_its_day() {
        const NOW: i64 = 1_800_000_000_000_000;
        const DAY: i64 = 86_400_000_000;
        let mut cache = EvalCache::in_memory();
        let run = |cache: &mut EvalCache, resolves: Option<&str>, runs_on: Option<&str>, now: i64| {
            let mut inner = Aliased {
                resolves: resolves.map(str::to_string),
                runs_on: runs_on.map(str::to_string),
                ran: 0,
            };
            let mut sessions = CachedSessions::new(&mut inner, cache, "fake", "subscription").at(now);
            let out = sessions.run_session(&spec("add a total", 0)).unwrap();
            drop(sessions);
            (inner.ran, out.model_version)
        };
        // The alias resolves to an October version: it runs once and is answered from the cache after, with the
        // version on the record.
        let oct = Some("m-1-2026-10-01");
        assert_eq!(run(&mut cache, oct, oct, NOW), (1, oct.map(str::to_string)));
        assert_eq!(run(&mut cache, oct, oct, NOW + 9 * DAY), (0, oct.map(str::to_string)));
        // The alias moved to a November version: the old entry is never hit.
        let nov = Some("m-1-2026-11-01");
        assert_eq!(run(&mut cache, nov, nov, NOW), (1, nov.map(str::to_string)));
        // A session that ran on another version than the run resolved is not cached.
        assert_eq!(run(&mut cache, Some("m-1-x"), nov, NOW).0, 1);
        assert_eq!(run(&mut cache, Some("m-1-x"), nov, NOW).0, 1, "not cached");
        // A provider that reports no version: the alias and the day; the next day runs again.
        assert_eq!(run(&mut cache, None, None, NOW).0, 1);
        assert_eq!(run(&mut cache, None, None, NOW + 60_000_000).0, 0, "the same day");
        assert_eq!(run(&mut cache, None, None, NOW + DAY).0, 1, "the next day");
        assert_eq!(model_version_key("latest", None, NOW), "latest@2027-01-15");
        assert_eq!(model_version_key("latest", Some("m-9"), NOW), "m-9");
        assert_eq!(model_version_key("latest", Some(""), NOW), "latest@2027-01-15");
    }

    #[test]
    fn a_version_on_one_side_only_is_never_served_from_the_cache() {
        const NOW: i64 = 1_800_000_000_000_000;
        let mut cache = EvalCache::in_memory();
        let run = |cache: &mut EvalCache, resolves: Option<&str>, runs_on: Option<&str>| {
            let mut inner = Aliased {
                resolves: resolves.map(str::to_string),
                runs_on: runs_on.map(str::to_string),
                ran: 0,
            };
            let mut sessions = CachedSessions::new(&mut inner, cache, "fake", "subscription").at(NOW);
            sessions.run_session(&spec("add a total", 0)).unwrap();
            drop(sessions);
            inner.ran
        };
        // The run resolved a version but the session reports none: it runs every time.
        assert_eq!(run(&mut cache, Some("m-1-2026-10-01"), None), 1);
        assert_eq!(run(&mut cache, Some("m-1-2026-10-01"), None), 1, "not cached");
        // The run resolved none but the session reports one: it runs every time.
        assert_eq!(run(&mut cache, None, Some("m-1-2026-11-01")), 1);
        assert_eq!(run(&mut cache, None, Some("m-1-2026-11-01")), 1, "not cached");
        assert!(cache.entries.is_empty(), "{:?}", cache.entries.keys());
    }

    fn spec(brief: &str, replicate: u32) -> SessionSpec {
        SessionSpec {
            label: crate::replay::runner::label("case-1", &"k".repeat(64), replicate, "session"),
            case_id: "case-1".into(),
            kit_hash: "k".repeat(64),
            model: "m-1".into(),
            base_commit: "c".repeat(40),
            brief: brief.into(),
            memory_as_of_us: 0,
            layer: kordlet_proc::sandbox::profile::SandboxLayer::KordletOs,
            workspace: "/nonexistent/ws".into(),
            profile: kordlet_proc::sandbox::profile::SandboxProfile::read_only("/nonexistent/ws"),
            egress_hosts: Vec::new(),
        }
    }

    #[test]
    fn a_cached_replay_session_costs_nothing_and_keeps_its_measured_cost_on_the_record() {
        let mut inner = Paid { ran: 0 };
        let mut cache = EvalCache::in_memory();
        let mut sessions = CachedSessions::new(&mut inner, &mut cache, "fake", "subscription");
        let first = sessions.run_session(&spec("add a total", 0)).unwrap();
        let again = sessions.run_session(&spec("add a total", 0)).unwrap();
        assert_eq!(first, again, "the same session, answered from the cache");
        assert_eq!(again.cost_usd, 0.25, "the record keeps the measured cost");
        assert!((sessions.spent_usd - 0.25).abs() < 1e-9, "the hit spent nothing");
        // Another replicate is another sample; a failed or violating session is passed through and never cached.
        sessions.run_session(&spec("add a total", 1)).unwrap();
        for brief in ["fail", "violate", "fail"] {
            let out = sessions.run_session(&spec(brief, 0)).unwrap();
            assert!(out.failed.is_some() || !out.violations.is_empty());
        }
        assert!((sessions.spent_usd - 5.0 * 0.25).abs() < 1e-9);
        drop(sessions);
        assert_eq!(inner.ran, 5);
        assert_eq!((cache.hits, cache.misses), (1, 5));
        assert_eq!(session_key(&spec("x", 3), "fake", "subscription", None, 0).replicate, 3);
    }
}
