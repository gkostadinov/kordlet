//! The kit store (`ARCHITECTURE.md` 7.2, P7-01): content-addressed variants and champion pointers.
//!
//! A variant is a kit tree frozen and addressed by its hash (`crate::hash::tree_hash`). [`KitStore::put`] validates a
//! tree as a variant above L0 (the builtin kit is compiled in and never stored), writes every file and the canonical
//! manifest to the content store, and answers the hash, which is the store digest of that manifest. [`KitStore::get`]
//! reads a variant back and verifies it. The champion of each scope is a journaled pointer (`kit.champion_set`,
//! `kordlet_domain::command::kit`); the store keeps the pointers' history so [`KitStore::champion`] can answer what a
//! scope's champion was at any time.

use std::collections::BTreeMap;

use kordlet_domain::View;
use kordlet_domain::command::kit::{Canary, choose, kit_for_card};
use kordlet_journal::Cas;
use kordlet_journal::cas::Sha256;
use kordlet_types::TsUs;
use serde_json::Value;

use kordlet_domain::prompts::{KitRecord, Layers, PromptKey, PromptVars, Prompts, Rendered};

use crate::format::{Kit, KitFile, KitTree, Layer, Manifest};
use crate::layers::{KitScope, ResolvedKit};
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
    #[error("the variant is too large: {0}")]
    TooLarge(String),
    #[error("the variant is not admissible: {0}")]
    Inadmissible(String),
}

/// The most files a variant admitted from outside the controller may hold ([`KitStore::admit`]).
pub const ADMIT_MAX_FILES: usize = 200;
/// The most bytes, all files together, a variant admitted from outside the controller may hold.
pub const ADMIT_MAX_BYTES: usize = 512 * 1024;

/// The variants and the champion pointers.
#[derive(Debug, Clone)]
pub struct KitStore {
    cas: Cas,
    /// Per scope key: `(from_us, variant)`, oldest first. `None` falls back to the less specific layers.
    pointers: BTreeMap<String, Vec<(i64, Option<String>)>>,
    /// Per scope key: `(from_us, rollout)`, oldest first.
    canaries: BTreeMap<String, Vec<(i64, Canary)>>,
}

impl KitStore {
    pub fn new(cas: Cas) -> KitStore {
        KitStore {
            cas,
            pointers: BTreeMap::new(),
            canaries: BTreeMap::new(),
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

    /// Admits a variant that arrives from outside the controller (the eval channel's `kit-put`) for a scope of
    /// `layer`, and stores it; answers its hash. Besides [`KitStore::put`]'s checks, the variant must be within
    /// [`ADMIT_MAX_FILES`] and [`ADMIT_MAX_BYTES`] and belong to `layer`, and, merged over the builtin kit as a card
    /// would resolve it (the frozen bounds clamp what they bound), its recovery ladders must parse and be admissible
    /// against the builtin's (`kordlet_domain::recovery::ladders::parse_variant`) and its routing table must parse,
    /// name only providers the builtin ranks and keep every subagent model the builtin's. Nothing is stored for a
    /// refused variant.
    pub fn admit(&self, tree: &KitTree, layer: Layer, policy: &Policy) -> Result<String, StoreError> {
        use kordlet_domain::recovery::ladders;
        use kordlet_domain::routing_policy;
        if tree.len() > ADMIT_MAX_FILES {
            return Err(StoreError::TooLarge(format!(
                "{} files, at most {ADMIT_MAX_FILES}",
                tree.len()
            )));
        }
        let bytes: usize = tree.iter().map(|(_, f)| f.bytes().len()).sum();
        if bytes > ADMIT_MAX_BYTES {
            return Err(StoreError::TooLarge(format!(
                "{bytes} bytes, at most {ADMIT_MAX_BYTES}"
            )));
        }
        validate_with(tree, policy).map_err(StoreError::Invalid)?;
        let own = Manifest::of(tree).map(|m| m.layer).ok();
        if own == Some(Layer::L0) {
            return Err(StoreError::Builtin);
        }
        if own != Some(layer) {
            return Err(StoreError::Inadmissible(format!(
                "the kit is not of the scope's layer {}",
                layer.as_str()
            )));
        }
        let builtin = crate::load::embedded_tree();
        let builtin_hash = crate::hash::tree_hash(&builtin);
        let resolved = crate::layers::merge(&[
            (Layer::L0, builtin_hash, &builtin),
            (layer, crate::hash::tree_hash(tree), tree),
        ]);
        let text = |path: &str| resolved.tree.get(path).and_then(KitFile::as_str).unwrap_or_default();
        ladders::parse_variant(text(ladders::KIT_FILE))
            .map_err(|e| StoreError::Inadmissible(format!("{}: {e}", ladders::KIT_FILE)))?;
        let routing = routing_policy::parse_variant(text(routing_policy::KIT_FILE))
            .map_err(|e| StoreError::Inadmissible(format!("{}: {e}", routing_policy::KIT_FILE)))?;
        let base = routing_policy::builtin();
        let known: Vec<&String> = base.order.values().flatten().collect();
        if let Some((role, _)) = routing
            .order
            .iter()
            .find(|(_, providers)| providers.iter().any(|p| !known.contains(&p)))
        {
            return Err(StoreError::Inadmissible(format!(
                "{}: role {role} names a provider the builtin table does not rank",
                routing_policy::KIT_FILE
            )));
        }
        if let Some((role, _)) = routing.models.iter().find(|(r, m)| base.models.get(*r) != Some(*m)) {
            return Err(StoreError::Inadmissible(format!(
                "{}: the model of subagent role {role} must stay the builtin's",
                routing_policy::KIT_FILE
            )));
        }
        self.put(tree, policy)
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
            for h in doc
                .get("canary_history")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let at = h.get("at_us").and_then(Value::as_i64).unwrap_or(0);
                if let Some(canary) = Canary::from_value(h) {
                    self.set_canary(scope, canary, TsUs(at));
                }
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

    /// Records a journaled rollout move (`kit.canary_set`, or the end a pointer move folds) at `at`.
    pub fn set_canary(&mut self, scope: &str, canary: Canary, at: TsUs) {
        let history = self.canaries.entry(scope.to_string()).or_default();
        history.push((at.0, canary));
        history.sort_by_key(|(t, _)| *t);
    }

    /// The variant of `scope` card `card_id` runs on, the card having started at `started`: the same choice the
    /// controller makes (`kordlet_domain::command::kit::choose`) from the champion and the rollout as of that time.
    /// Without a rollout this is [`KitStore::champion`].
    pub fn kit_for_card(&self, scope: &str, card_id: &str, started: TsUs) -> Option<String> {
        let canary = self
            .canaries
            .get(scope)
            .and_then(|h| h.iter().rev().find(|(t, _)| *t <= started.0))
            .map(|(_, c)| c);
        choose(scope, card_id, self.champion(scope, started).as_deref(), canary)
    }
}

/// The variant of each layer above L0 a card's steps run on, least specific first, read from the journaled `kit`
/// documents of `view` as of the card's start (`kordlet_domain::command::kit::kit_for_card`): what the controller
/// resolves a step's kit from. A layer without a variant is left out.
pub fn card_variants(view: &dyn View, scope: &KitScope, card_id: &str, started: TsUs) -> Vec<(Layer, String)> {
    scope
        .keys()
        .into_iter()
        .filter_map(|(layer, key)| kit_for_card(view, &key, card_id, started).map(|v| (layer, v)))
        .collect()
}

/// The most resolved kits [`LayeredPrompts`] keeps; a full cache starts over.
const RESOLVED_CACHE: usize = 64;

/// Resolved kits by the layers they came from.
type Resolved = BTreeMap<Vec<(u8, String)>, std::sync::Arc<ResolvedKit>>;

/// The controller's prompts: the builtin kit, overlaid per step with the variants the domain chose for the step's card
/// (`kordlet_domain::command::kit::step_layers`), read from the content store. Without layers every answer is the
/// builtin kit's, byte for byte. A set of layers that cannot be resolved (a variant missing from the store, damaged,
/// of the wrong layer, or a template the prompt variables cannot fill) renders from the builtin kit and resolves to
/// `None`, so what the attempt records is what rendered its prompt.
pub struct LayeredPrompts {
    builtin: std::sync::Arc<Kit>,
    store: KitStore,
    cache: std::sync::Mutex<Resolved>,
}

impl LayeredPrompts {
    pub fn new(builtin: std::sync::Arc<Kit>, cas: Cas) -> LayeredPrompts {
        LayeredPrompts {
            builtin,
            store: KitStore::new(cas),
            cache: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// The kit `layers` resolve to; `None` when they cannot be (nothing is cached then, so a variant stored later is
    /// found).
    pub fn resolve(&self, layers: &Layers) -> Option<std::sync::Arc<ResolvedKit>> {
        if layers.is_empty() {
            return None;
        }
        let key = layers.to_vec();
        let mut cache = self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = cache.get(&key) {
            return Some(hit.clone());
        }
        let variants: Vec<(Layer, String)> = layers
            .iter()
            .map(|(n, v)| {
                Layer::ALL
                    .get(usize::from(*n))
                    .filter(|l| **l != Layer::L0)
                    .map(|l| (*l, v.clone()))
            })
            .collect::<Option<_>>()?;
        let resolved = crate::layers::resolve_variants(&variants, &self.store).ok()?;
        if !renders_every_key(&resolved) {
            return None;
        }
        if cache.len() >= RESOLVED_CACHE {
            cache.clear();
        }
        let resolved = std::sync::Arc::new(resolved);
        cache.insert(key, resolved.clone());
        Some(resolved)
    }
}

/// Whether every prompt key has a template in the resolved tree that its variables can fill.
fn renders_every_key(kit: &ResolvedKit) -> bool {
    let Ok(manifest) = Manifest::of(&kit.tree) else {
        return false;
    };
    PromptKey::ALL.iter().all(|key| {
        kit.tree
            .get(&crate::format::prompt_path(&manifest.workflow, *key))
            .and_then(KitFile::as_str)
            .and_then(|t| crate::validate::placeholders(t).ok())
            .is_some_and(|names| names.iter().all(|n| key.fields().contains(n)))
    })
}

/// An implementation step's prompt rendered from a resolved kit with `task` as the plan's task
/// (`PromptKey::ImplementTask`, through [`render_resolved`]): what a candidate replay's session is given as its task.
pub fn render_implement_task(kit: &ResolvedKit, task: &str) -> Option<String> {
    let vars = PromptVars::ImplementTask(kordlet_domain::prompts::ImplementTaskVars { task: task.to_string() });
    render_resolved(kit, PromptKey::ImplementTask, &vars).map(|r| r.text)
}

/// Renders one prompt from a resolved kit that [`renders_every_key`]: what [`Prompts::render_layered`] renders a
/// card's step from, and what a candidate replay renders its session's task from (`kordlet_worker::kit_surface`).
pub fn render_resolved(kit: &ResolvedKit, key: PromptKey, vars: &PromptVars) -> Option<Rendered> {
    let workflow = Manifest::of(&kit.tree).ok()?.workflow;
    let template = kit.tree.get(&crate::format::prompt_path(&workflow, key))?.as_str()?;
    let text = crate::render::render_template(template, vars).ok()?;
    Some(Rendered {
        text,
        kit_hash: kit.hash.clone(),
    })
}

impl Prompts for LayeredPrompts {
    fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
        self.builtin.render(key, vars)
    }

    fn data(&self, path: &str) -> Option<&str> {
        self.builtin.data(path)
    }

    fn data_paths(&self, prefix: &str) -> Vec<&str> {
        self.builtin.data_paths(prefix)
    }

    fn render_layered(&self, layers: &Layers, key: PromptKey, vars: &PromptVars) -> Rendered {
        self.resolve(layers)
            .and_then(|kit| render_resolved(&kit, key, vars))
            .unwrap_or_else(|| self.builtin.render(key, vars))
    }

    /// A data file of the kit `layers` resolve to (the same resolution, cache and checks as
    /// [`Prompts::render_layered`]), or the builtin file when they do not resolve, so what reads it agrees with what
    /// the attempt records.
    fn data_layered(&self, layers: &Layers, path: &str) -> Option<std::borrow::Cow<'_, str>> {
        match self.resolve(layers) {
            Some(kit) => kit
                .tree
                .get(path)
                .and_then(KitFile::as_str)
                .map(|t| std::borrow::Cow::Owned(t.to_string())),
            None => self.builtin.data(path).map(std::borrow::Cow::Borrowed),
        }
    }

    fn resolved(&self, layers: &Layers) -> Option<KitRecord> {
        let kit = self.resolve(layers)?;
        Some(KitRecord {
            hash: kit.hash.clone(),
            layers: kit
                .layers
                .iter()
                .map(|(layer, variant)| match layer {
                    Layer::L0 => "L0".to_string(),
                    l => format!("{}:{variant}", l.as_str()),
                })
                .collect(),
        })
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

    #[test]
    fn the_controllers_choice_from_the_journal_and_the_stores_agree_through_a_canary_and_its_rollback() {
        use kordlet_domain::command::kit::{CANARY_PCT, in_slice};
        use kordlet_domain::view::MemView;
        use kordlet_types::events::kit::{CanarySet, ChampionSet, KitEvent};
        use kordlet_types::{EntityKind, Event, NewEvent};
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let ev = |e: KitEvent| NewEvent {
            stream: "kit:project:demo".into(),
            event: Event::Kit(e),
            actor: "eval".into(),
            cause: None,
            corr: None,
        };
        let moved = |variant: &str, reason: &str, at_us| {
            ev(KitEvent::ChampionSet(ChampionSet {
                scope: "project:demo".into(),
                variant: Some(variant.to_string()),
                previous: None,
                reason: reason.into(),
                at_us,
                cause: Some("why".into()),
            }))
        };
        let mut view = MemView::new();
        view.apply_events(&[
            moved(&a, "owner", 100),
            moved(&b, "promoted", 200),
            ev(KitEvent::CanarySet(CanarySet {
                scope: "project:demo".into(),
                candidate: b.clone(),
                baseline: Some(a.clone()),
                phase: "canary".into(),
                pct: CANARY_PCT,
                at_us: 200,
                cause: None,
            })),
            moved(&a, "rolled_back", 300),
        ]);
        let scope = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        let inside = (0..)
            .map(|n| format!("card-{n}"))
            .find(|c| in_slice(c, "project:demo", CANARY_PCT))
            .unwrap();
        assert_eq!(
            card_variants(&view, &scope, &inside, TsUs(250)),
            vec![(Layer::L3, b.clone())]
        );
        assert_eq!(
            card_variants(&view, &scope, &inside, TsUs(350)),
            vec![(Layer::L3, a.clone())]
        );
        assert!(card_variants(&view, &scope, &inside, TsUs(50)).is_empty());
        let dir = tempfile::tempdir().unwrap();
        let mut store = KitStore::new(Cas::open(&dir.path().join("cas")).unwrap());
        let docs: Vec<Value> = view.docs_of(&EntityKind::new("kit")).map(|d| d.doc.clone()).collect();
        store.load_pointers(docs.iter());
        for n in 0..100 {
            let card = format!("card-{n}");
            for t in [50, 150, 200, 250, 300, 350] {
                assert_eq!(
                    store.kit_for_card("project:demo", &card, TsUs(t)),
                    kit_for_card(&view, "project:demo", &card, TsUs(t)),
                    "{card} at {t}"
                );
            }
        }
    }

    #[test]
    fn layered_prompts_render_the_builtin_byte_for_byte_without_layers_and_the_variant_with_them() {
        use kordlet_domain::prompts::{ImplementTaskVars, PlanBriefVars};
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let builtin = std::sync::Arc::new(Kit::load_embedded());
        let prompts = LayeredPrompts::new(builtin.clone(), cas.clone());
        let task = PromptVars::ImplementTask(ImplementTaskVars {
            task: "Add the page.".into(),
        });
        let plan = PromptVars::PlanBrief(PlanBriefVars {
            allowed_harnesses: "codex, claude".into(),
            task_shape: "One task. ".into(),
            idea: "Add the page.".into(),
            authorization: "demo".into(),
        });
        // Parity: no layers is the builtin kit, text and hash.
        for vars in [&task, &plan] {
            assert_eq!(prompts.render(vars.key(), vars), builtin.render(vars.key(), vars));
            assert_eq!(
                prompts.render_layered(&[], vars.key(), vars),
                builtin.render(vars.key(), vars)
            );
        }
        assert_eq!(prompts.resolved(&[]), None);
        assert_eq!(prompts.data("recovery.toml"), builtin.data("recovery.toml"));
        // A promoted L3 variant replaces the implement template only.
        let mut t = variant("L3", "Check the tests.");
        t.insert(
            "prompts/code-change/implement.md",
            KitFile::text("Project rules first.\n{{task}}"),
        );
        let v = KitStore::new(cas).put(&t, &Policy::default()).unwrap();
        let layers = vec![(3u8, v.clone())];
        let record = prompts.resolved(&layers).expect("the variant resolves");
        let rendered = prompts.render_layered(&layers, PromptKey::ImplementTask, &task);
        assert_eq!(rendered.text, "Project rules first.\nAdd the page.");
        assert_eq!(rendered.kit_hash, record.hash);
        assert_eq!(record.layers, vec!["L0".to_string(), format!("L3:{v}")]);
        assert_ne!(record.hash, builtin.hash);
        assert_eq!(
            prompts.render_layered(&layers, PromptKey::PlanBrief, &plan).text,
            builtin.render(PromptKey::PlanBrief, &plan).text,
            "a template the variant does not replace is the builtin's"
        );
        // Data files overlay through the same layers: the variant's rubric, the builtin's for what it leaves alone,
        // and without layers exactly the builtin file.
        let rubric = "review/rubric.md";
        for path in [rubric, "recovery.toml", "review/standards.toml", "missing.toml"] {
            assert_eq!(prompts.data_layered(&[], path).as_deref(), builtin.data(path), "{path}");
        }
        assert_eq!(
            prompts.data_layered(&layers, rubric).as_deref(),
            Some("Check the tests.")
        );
        assert_ne!(builtin.data(rubric), Some("Check the tests."));
        // A TOML file is merged key by key through the layers, so the variant's copy is the builtin's table.
        let table = |t: Option<&str>| toml::from_str::<toml::Table>(t.unwrap()).unwrap();
        for path in ["recovery.toml", "review/standards.toml"] {
            assert_eq!(
                table(prompts.data_layered(&layers, path).as_deref()),
                table(builtin.data(path)),
                "{path}"
            );
        }
        assert_eq!(prompts.data_layered(&layers, "missing.toml"), None);
        // A variant missing from the store, or named for the wrong layer, renders from the builtin kit, reads the
        // builtin files and records nothing, so the attempt says what rendered its prompt.
        for bad in [
            vec![(3u8, "d".repeat(64))],
            vec![(2u8, v.clone())],
            vec![(0u8, v.clone())],
        ] {
            assert_eq!(prompts.resolved(&bad), None, "{bad:?}");
            assert_eq!(
                prompts.render_layered(&bad, PromptKey::ImplementTask, &task),
                builtin.render(PromptKey::ImplementTask, &task)
            );
            assert_eq!(prompts.data_layered(&bad, rubric).as_deref(), builtin.data(rubric));
        }
    }

    // P7-01: the recovery ladders and the routing table the domain decides a card by come through the same layers. A
    // variant's narrower budget reaches the domain's ladders; one that asks past a frozen ceiling is clamped by the
    // resolve step and again by the domain; a routing table is narrowed to the builtin's; without layers both are
    // exactly the builtin tables.
    #[test]
    fn a_variants_ladders_and_routing_reach_the_domain_narrowed() {
        use kordlet_domain::recovery::ladders;
        use kordlet_domain::routing_policy;
        use kordlet_types::FailureClass;
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let builtin = std::sync::Arc::new(Kit::load_embedded());
        let prompts = LayeredPrompts::new(builtin.clone(), cas.clone());
        let store = KitStore::new(cas);
        let ladders_of = |layers: &[(u8, String)]| {
            ladders::parse_variant(&prompts.data_layered(layers, ladders::KIT_FILE).unwrap()).unwrap()
        };
        let routing_of = |layers: &[(u8, String)]| {
            routing_policy::parse_variant(&prompts.data_layered(layers, routing_policy::KIT_FILE).unwrap()).unwrap()
        };
        assert_eq!(ladders_of(&[]), *ladders::builtin());
        assert_eq!(routing_of(&[]), *routing_policy::builtin());
        let mut narrower = variant("L3", "Check the tests.");
        narrower.insert(ladders::KIT_FILE, KitFile::text("[budgets]\ncode = 4\n"));
        narrower.insert(
            routing_policy::KIT_FILE,
            KitFile::text("exploration_pct = 2.0\n[[role]]\nrole = \"lead\"\nproviders = [\"codex\", \"other\"]\n"),
        );
        let narrower = vec![(3u8, store.put(&narrower, &Policy::default()).unwrap())];
        let table = ladders_of(&narrower);
        assert_eq!(table.ladder_for(FailureClass::Code, "tests_failed").unwrap().limit, 4);
        assert_eq!(
            table.ladder_for(FailureClass::Transient, "provider_stream_stalled"),
            ladders::builtin().ladder_for(FailureClass::Transient, "provider_stream_stalled"),
            "what the variant leaves alone is the builtin's"
        );
        let routed = routing_policy::narrow(routing_policy::builtin(), &routing_of(&narrower), "v".into());
        assert_eq!(routed.exploration_pct, 2.0);
        assert_eq!(routed.order["lead"], vec!["codex".to_string(), "claude-code".into()]);
        assert_eq!(routed.order["reviewer"], routing_policy::builtin().order["reviewer"]);
        let mut wider = variant("L3", "Check the tests.");
        wider.insert(ladders::KIT_FILE, KitFile::text("[budgets]\ncode = 50\n"));
        wider.insert(routing_policy::KIT_FILE, KitFile::text("exploration_pct = 9.0\n"));
        let wider = vec![(3u8, store.put(&wider, &Policy::default()).unwrap())];
        let table = ladders_of(&wider);
        assert_eq!(table.ladder_for(FailureClass::Code, "tests_failed").unwrap().limit, 10);
        assert_eq!(routing_of(&wider).exploration_pct, routing_policy::MAX_EXPLORATION_PCT);
    }

    // The review texts the domain reads through a card's layers (`pipeline::review_brief_on_kit`) are v1's in the
    // builtin files, so a variant that leaves them alone reviews by exactly v1's standard.
    #[test]
    fn the_builtin_review_files_hold_the_domains_review_texts() {
        use kordlet_domain::pipeline::{DESTINATION_UPDATE_STANDARD, REVIEW_STANDARD, RUBRIC_PATH, STANDARDS_PATH};
        let builtin = Kit::load_embedded();
        assert_eq!(builtin.data(RUBRIC_PATH), Some(REVIEW_STANDARD));
        let standards: toml::Table = toml::from_str(builtin.data(STANDARDS_PATH).unwrap()).unwrap();
        assert_eq!(
            standards["destination_update"]["addition"].as_str(),
            Some(DESTINATION_UPDATE_STANDARD)
        );
    }

    #[test]
    fn the_domains_layer_keys_are_the_kit_scopes() {
        let scope = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        let domain: Vec<(Layer, String)> = kordlet_domain::command::kit::layer_keys("codex", "demo")
            .into_iter()
            .map(|(n, k)| (Layer::ALL[usize::from(n)], k))
            .collect();
        assert_eq!(domain, scope.keys().to_vec());
    }

    // The eval channel's kit-put: a variant from outside the controller is stored only within the size bounds, valid,
    // of the scope's layer, with ladders admissible against the builtin's and a routing table within the builtin's;
    // a budget past a frozen ceiling is clamped, not refused; admitting the same variant again answers the same hash.
    #[test]
    fn a_variant_from_outside_is_admitted_only_within_the_builtins_bounds() {
        use kordlet_domain::recovery::ladders;
        use kordlet_domain::routing_policy;
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(&dir.path().join("cas")).unwrap();
        let store = KitStore::new(cas.clone());
        let policy = Policy::default();
        let blobs = || cas.list().unwrap().len();

        let mut good = variant("L3", "Check the tests.");
        good.insert(
            ladders::KIT_FILE,
            KitFile::text("[budgets]\ncode = 4\ninfrastructure = 99\n"),
        );
        good.insert(
            routing_policy::KIT_FILE,
            KitFile::text("exploration_pct = 50.0\n[[role]]\nrole = \"lead\"\nproviders = [\"codex\"]\n"),
        );
        let h = store.admit(&good, Layer::L3, &policy).unwrap();
        assert_eq!(h, crate::hash::tree_hash(&good));
        assert_eq!(store.get(&h).unwrap().as_ref().map(KitTree::len), Some(good.len()));
        let stored = blobs();
        assert_eq!(store.admit(&good, Layer::L3, &policy).unwrap(), h, "idempotent by hash");
        assert_eq!(blobs(), stored);

        let with = |path: &str, text: &str| {
            let mut t = variant("L3", "Check the tests.");
            t.insert(path, KitFile::text(text));
            t
        };
        let mut too_many = variant("L3", "Check the tests.");
        for i in 0..ADMIT_MAX_FILES {
            too_many.insert(format!("review/extra-{i}.md"), KitFile::text("x"));
        }
        let refused = [
            (too_many, "too large"),
            (with("review/big.md", &"x".repeat(ADMIT_MAX_BYTES + 1)), "too large"),
            (with("kit.toml", "not a manifest"), "validate"),
            (variant("L2", "Check the tests."), "layer"),
            // A looser budget class for a failure code is past the builtin's bounds.
            (
                with(
                    ladders::KIT_FILE,
                    "[[ladder]]\ncode = \"code.tests_failed\"\nremedies = [\"repair_turn\"]\nbudget = \"quick\"\n",
                ),
                "recovery.toml",
            ),
            (
                with(
                    routing_policy::KIT_FILE,
                    "[[role]]\nrole = \"lead\"\nproviders = [\"elsewhere\"]\n",
                ),
                "provider",
            ),
            (
                with(
                    routing_policy::KIT_FILE,
                    "[[model]]\nrole = \"implementer\"\nmodel = \"opus\"\n",
                ),
                "subagent",
            ),
        ];
        for (tree, why) in refused {
            let e = store.admit(&tree, Layer::L3, &policy).unwrap_err();
            assert!(e.to_string().contains(why), "{why}: {e}");
            assert_eq!(store.get(&crate::hash::tree_hash(&tree)).unwrap(), None);
        }
        assert_eq!(blobs(), stored, "nothing refused was stored");
    }
}
