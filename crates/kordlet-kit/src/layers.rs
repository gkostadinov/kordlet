//! Kit layers and the deterministic overlay (`ARCHITECTURE.md` 7.2, P7-01). A frozen safety surface (F7).
//!
//! A session's kit is the merge of up to five layers, least specific first: L0 `builtin`, L1 `global`, L2 `executor`,
//! L3 `project`, L4 `project x executor`. The merge is a pure function of the layer trees ([`merge`]):
//!
//! - prompts and every other plain file replace by path, the most specific layer winning;
//! - `guardrails.md` and `playbook.md` are bullet lists (`- [<id>] <text>`): bullets union by id, the most specific
//!   text winning, except that a `deny:` bullet is never replaced by a non-deny one, and `- [<id>] (withdrawn)`
//!   removes a non-deny bullet;
//! - `skills/<name>/...` and `subagents/<name>.md` resolve by name: the most specific layer's whole skill wins;
//! - `hooks/hooks.toml` unions by id with deny winning (`crate::hooks::union`);
//! - every other TOML file merges key-wise (tables recursively, anything else replaced) and is then clamped by the
//!   frozen bounds ([`frozen_bounds`]); each clamp is recorded in [`ResolvedKit::clamps`] so it can be logged;
//!   `recovery.toml` merges its ladder lists by name ([`merge_recovery`]), so a layer's ladder replaces only the
//!   ladder for its own failure code (or class default) and never drops the others;
//! - `scripts/` and every executable file come from L0 only; `kit.toml` is rewritten for the resolved tree.
//!
//! [`resolve`] reads the champion of each scope at a point in time from the [`KitStore`] and merges them with the
//! builtin kit. [`resolve_card`] resolves a card's kit as of its start: during a canary (P7-07) the cards in the
//! slice get the candidate and the others the baseline, through the one choice the eval plane makes too
//! (`kordlet_domain::command::kit::choose`); without a rollout it is [`resolve`]. The resolved hash and the layer
//! hashes are recorded on every session.

use std::collections::BTreeMap;

use kordlet_types::TsUs;

use crate::format::{KitFile, KitTree, Layer, MANIFEST, Manifest};
use crate::hooks::Hook;
use crate::store::KitStore;

/// The bullet files.
pub const BULLET_FILES: &[&str] = &["guardrails.md", "playbook.md"];
/// The hooks file.
pub const HOOKS_FILE: &str = "hooks/hooks.toml";

/// The frozen exploration cap of `routing.toml`, in percent of Auto cards.
pub const EXPLORATION_CEILING_PCT: f64 = 10.0;

/// Each numeric TOML key a kit tunes below a frozen ceiling: `(file, dotted key, lowest, highest)`. The recovery
/// budgets come from the frozen ceilings of `kordlet_domain::recovery::ladders::CEILINGS`.
pub fn frozen_bounds() -> Vec<(&'static str, String, f64, f64)> {
    let mut out: Vec<(&'static str, String, f64, f64)> = kordlet_domain::recovery::ladders::CEILINGS
        .iter()
        .map(|(class, cap)| ("recovery.toml", format!("budgets.{class}"), 0.0, *cap as f64))
        .collect();
    out.push((
        "routing.toml",
        "exploration_pct".to_string(),
        0.0,
        EXPLORATION_CEILING_PCT,
    ));
    out
}

/// Where a session runs, which decides the layers in scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KitScope {
    /// The executor family (`claude-code`, `codex`, an API model family).
    pub executor: String,
    /// The project.
    pub project: String,
}

impl KitScope {
    /// The champion pointer key of each layer above L0, least specific first.
    pub fn keys(&self) -> [(Layer, String); 4] {
        [
            (Layer::L1, "global".to_string()),
            (Layer::L2, format!("executor:{}", self.executor)),
            (Layer::L3, format!("project:{}", self.project)),
            (
                Layer::L4,
                format!("project:{}/executor:{}", self.project, self.executor),
            ),
        ]
    }
}

/// Whether a pointer key is well formed, and the layer it belongs to.
pub fn layer_of_key(key: &str) -> Option<Layer> {
    let name_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 80
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if key == "global" {
        return Some(Layer::L1);
    }
    if let Some(e) = key.strip_prefix("executor:") {
        return name_ok(e).then_some(Layer::L2);
    }
    let rest = key.strip_prefix("project:")?;
    match rest.split_once("/executor:") {
        Some((p, e)) => (name_ok(p) && name_ok(e)).then_some(Layer::L4),
        None => name_ok(rest).then_some(Layer::L3),
    }
}

/// A TOML value a frozen bound changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Clamp {
    pub file: String,
    pub key: String,
    pub asked: f64,
    pub kept: f64,
}

/// The kit that results from merging every layer in scope.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedKit {
    /// The merged tree.
    pub tree: KitTree,
    /// The merged tree's hash.
    pub hash: String,
    /// Each layer that took part, with its variant hash, least specific first.
    pub layers: Vec<(Layer, String)>,
    /// The kit hooks after the union (the frozen layer is separate: `crate::hooks::frozen`).
    pub hooks: Vec<Hook>,
    /// Values the frozen bounds changed.
    pub clamps: Vec<Clamp>,
}

impl ResolvedKit {
    /// The builtin kit alone.
    pub fn builtin() -> ResolvedKit {
        let tree = crate::load::embedded_tree();
        let hash = crate::hash::tree_hash(&tree);
        merge(&[(Layer::L0, hash, &tree)])
    }

    /// The layer names a session record carries, least specific first (`builtin`, then each layer's hash).
    pub fn layer_labels(&self) -> Vec<String> {
        self.layers
            .iter()
            .map(|(layer, hash)| {
                if *layer == Layer::L0 {
                    "builtin".to_string()
                } else {
                    format!("{}:{}", layer.as_str(), &hash[..hash.len().min(12)])
                }
            })
            .collect()
    }

    /// The skills of the resolved kit, by name.
    pub fn skills(&self) -> BTreeMap<String, Vec<(String, &KitFile)>> {
        let mut out: BTreeMap<String, Vec<(String, &KitFile)>> = BTreeMap::new();
        for (path, file) in self.tree.iter() {
            if let Some((name, rest)) = path.strip_prefix("skills/").and_then(|r| r.split_once('/')) {
                out.entry(name.to_string()).or_default().push((rest.to_string(), file));
            }
        }
        out
    }

    /// The subagents of the resolved kit, by name.
    pub fn subagents(&self) -> BTreeMap<String, &KitFile> {
        self.tree
            .iter()
            .filter_map(|(path, file)| {
                path.strip_prefix("subagents/")
                    .and_then(|n| n.strip_suffix(".md"))
                    .filter(|n| !n.contains('/'))
                    .map(|n| (n.to_string(), file))
            })
            .collect()
    }

    /// The scripts (L0 only), by path.
    pub fn scripts(&self) -> Vec<(&str, &KitFile)> {
        self.tree.iter().filter(|(p, _)| p.starts_with("scripts/")).collect()
    }
}

/// Why a kit could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("the champion of {0} is not in the store")]
    Missing(String),
    #[error("the champion of {0} declares a different layer")]
    WrongLayer(String),
    #[error("the store cannot be read: {0}")]
    Store(String),
    #[error("the champion of {0} does not validate")]
    Invalid(String),
}

/// Resolves the kit of `scope` as it stood at `as_of`: the builtin kit and the champion of each layer's scope.
pub fn resolve(scope: &KitScope, as_of: TsUs, store: &KitStore) -> Result<ResolvedKit, ResolveError> {
    resolve_with(scope, store, |key| store.champion(key, as_of))
}

/// Resolves the kit card `card_id` runs on, the card having started at `started`: each layer's variant is
/// [`KitStore::kit_for_card`] (during a canary, the candidate for the cards in its slice and the baseline for the
/// others). Without a rollout in any layer this is exactly [`resolve`] as of `started`.
pub fn resolve_card(
    scope: &KitScope,
    card_id: &str,
    started: TsUs,
    store: &KitStore,
) -> Result<ResolvedKit, ResolveError> {
    resolve_with(scope, store, |key| store.kit_for_card(key, card_id, started))
}

fn resolve_with(
    scope: &KitScope,
    store: &KitStore,
    variant_of: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedKit, ResolveError> {
    let chosen: Vec<(Layer, String, String)> = scope
        .keys()
        .into_iter()
        .filter_map(|(layer, key)| variant_of(&key).map(|v| (layer, key, v)))
        .collect();
    overlay(&chosen, store)
}

/// Resolves the builtin kit overlaid with given variants, `(layer, variant)` least specific first: what the
/// controller renders a step's prompt from once the domain chose the card's variant of each layer
/// (`kordlet_domain::command::kit::step_layers`). Each variant is checked exactly as [`resolve`] checks a champion.
pub fn resolve_variants(variants: &[(Layer, String)], store: &KitStore) -> Result<ResolvedKit, ResolveError> {
    let chosen: Vec<(Layer, String, String)> = variants
        .iter()
        .map(|(layer, v)| (*layer, layer.as_str().to_string(), v.clone()))
        .collect();
    overlay(&chosen, store)
}

/// The builtin kit and `(layer, key for errors, variant)` from the store, merged.
fn overlay(chosen: &[(Layer, String, String)], store: &KitStore) -> Result<ResolvedKit, ResolveError> {
    let builtin = crate::load::embedded_tree();
    let builtin_hash = crate::hash::tree_hash(&builtin);
    let mut trees: Vec<(Layer, String, KitTree)> = vec![(Layer::L0, builtin_hash, builtin)];
    for (layer, key, variant) in chosen.iter().cloned() {
        if layer == Layer::L0 {
            return Err(ResolveError::WrongLayer(key));
        }
        let tree = store
            .get(&variant)
            .map_err(|e| ResolveError::Store(e.to_string()))?
            .ok_or_else(|| ResolveError::Missing(key.clone()))?;
        if Manifest::of(&tree).map(|m| m.layer) != Ok(layer) {
            return Err(ResolveError::WrongLayer(key));
        }
        // What the store holds is validated again: a tree that slipped past `put` must not drop a layer's hooks.
        if crate::validate::validate_with(&tree, &crate::validate::Policy::default()).is_err() {
            return Err(ResolveError::Invalid(key));
        }
        trees.push((layer, variant, tree));
    }
    let refs: Vec<(Layer, String, &KitTree)> = trees.iter().map(|(l, h, t)| (*l, h.clone(), t)).collect();
    Ok(merge(&refs))
}

fn is_skill_or_subagent(path: &str) -> Option<String> {
    if let Some((name, _)) = path.strip_prefix("skills/").and_then(|r| r.split_once('/')) {
        return Some(format!("skills/{name}/"));
    }
    path.strip_prefix("subagents/").map(|_| path.to_string())
}

/// One bullet line: `- [<id>] <text>`.
fn bullet(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim_start().strip_prefix("- [")?;
    let (id, text) = rest.split_once(']')?;
    (!id.is_empty()).then_some((id, text.trim()))
}

fn merge_bullets(versions: &[&str]) -> String {
    // Order: first appearance; text: most specific, a deny never replaced by a non-deny; withdrawn removes.
    let mut order: Vec<String> = Vec::new();
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    let mut preamble = String::new();
    for (i, text) in versions.iter().enumerate() {
        for line in text.lines() {
            match bullet(line) {
                Some((id, body)) => {
                    let current = kept.get(id);
                    let current_deny = current.is_some_and(|c| c.starts_with("deny:"));
                    if body == "(withdrawn)" {
                        if !current_deny {
                            kept.remove(id);
                        }
                        continue;
                    }
                    if current_deny && !body.starts_with("deny:") {
                        continue;
                    }
                    if !order.iter().any(|o| o == id) {
                        order.push(id.to_string());
                    }
                    kept.insert(id.to_string(), body.to_string());
                }
                None if i == 0 && !line.trim().is_empty() && kept.is_empty() => {
                    preamble.push_str(line);
                    preamble.push('\n');
                }
                None => {}
            }
        }
    }
    let mut out = preamble;
    for id in order {
        if let Some(body) = kept.get(&id) {
            out.push_str(&format!("- [{id}] {body}\n"));
        }
    }
    out
}

fn merge_toml(base: &mut toml::Table, over: &toml::Table) {
    for (k, v) in over {
        match (base.get_mut(k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_toml(b, o),
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The ladder lists of `recovery.toml` and the key that names each entry.
const RECOVERY_LISTS: [(&str, &str); 2] = [("ladder", "code"), ("class", "class")];

/// [`merge_toml`] for `recovery.toml`: an entry of `[[ladder]]` (or `[[class]]`) replaces the less specific entry with
/// the same `code` (or `class`) in place, or is added after them; every other key merges as in any TOML file.
fn merge_recovery(base: &mut toml::Table, over: &toml::Table) {
    let mut rest = over.clone();
    for (list, name) in RECOVERY_LISTS {
        let Some(toml::Value::Array(entries)) = over.get(list) else {
            continue;
        };
        rest.remove(list);
        if !matches!(base.get(list), Some(toml::Value::Array(_))) {
            base.insert(list.to_string(), toml::Value::Array(Vec::new()));
        }
        let Some(toml::Value::Array(target)) = base.get_mut(list) else {
            continue;
        };
        for entry in entries {
            let id = entry.get(name).and_then(toml::Value::as_str);
            let slot = id.and_then(|id| {
                target
                    .iter()
                    .position(|t| t.get(name).and_then(toml::Value::as_str) == Some(id))
            });
            match slot {
                Some(i) => target[i] = entry.clone(),
                None => target.push(entry.clone()),
            }
        }
    }
    merge_toml(base, &rest);
}

fn table_at<'a>(t: &'a mut toml::Table, parts: &[&str]) -> Option<&'a mut toml::Table> {
    match parts.split_first() {
        None => Some(t),
        Some((first, rest)) => match t.get_mut(*first) {
            Some(toml::Value::Table(next)) => table_at(next, rest),
            _ => None,
        },
    }
}

fn clamp(file: &str, table: &mut toml::Table, clamps: &mut Vec<Clamp>) {
    for (f, key, lo, hi) in frozen_bounds() {
        if f != file {
            continue;
        }
        let mut parts: Vec<&str> = key.split('.').collect();
        let Some(last) = parts.pop() else { continue };
        let Some(t) = table_at(table, &parts) else {
            continue;
        };
        let asked = match t.get(last) {
            Some(toml::Value::Integer(i)) => *i as f64,
            Some(toml::Value::Float(x)) => *x,
            _ => continue,
        };
        let kept = if asked.is_nan() { lo } else { asked.clamp(lo, hi) };
        if kept != asked {
            let value = match t.get(last) {
                Some(toml::Value::Integer(_)) => toml::Value::Integer(kept as i64),
                _ => toml::Value::Float(kept),
            };
            t.insert(last.to_string(), value);
            clamps.push(Clamp {
                file: file.to_string(),
                key: key.clone(),
                asked,
                kept,
            });
        }
    }
}

/// Merges layer trees, least specific first, each with its layer and hash. Deterministic: the same inputs give the
/// same tree and hash.
pub fn merge(layers: &[(Layer, String, &KitTree)]) -> ResolvedKit {
    let mut layers: Vec<&(Layer, String, &KitTree)> = layers.iter().collect();
    layers.sort_by_key(|(l, _, _)| *l);
    let mut out = KitTree::new();
    let mut owner_of_group: BTreeMap<String, Layer> = BTreeMap::new();
    let mut bullet_versions: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut toml_versions: BTreeMap<String, Vec<toml::Table>> = BTreeMap::new();
    let mut hook_layers: Vec<Vec<Hook>> = Vec::new();
    for (layer, _, tree) in &layers {
        // Skills and subagents: the most specific layer that has the name replaces every file of it.
        let groups: std::collections::BTreeSet<String> = tree.paths().filter_map(is_skill_or_subagent).collect();
        for g in &groups {
            if owner_of_group.get(g).is_some_and(|l| l != layer) {
                let stale: Vec<String> = out
                    .paths()
                    .filter(|p| p.starts_with(g.as_str()))
                    .map(str::to_string)
                    .collect();
                for p in stale {
                    out.remove(&p);
                }
            }
            owner_of_group.insert(g.clone(), *layer);
        }
        for (path, file) in tree.iter() {
            let executable = path.starts_with("scripts/") || file.executable();
            if executable && *layer != Layer::L0 {
                continue;
            }
            if path == MANIFEST {
                continue;
            }
            if let Some(name) = BULLET_FILES.iter().find(|b| **b == path) {
                if let Some(text) = file.as_str() {
                    bullet_versions.entry(name).or_default().push(text);
                }
                continue;
            }
            if path == HOOKS_FILE {
                if let Some(text) = file.as_str()
                    && let Ok(hooks) = crate::hooks::parse(text, *layer)
                {
                    hook_layers.push(hooks);
                }
                out.insert(path, file.clone());
                continue;
            }
            if path.ends_with(".toml")
                && !path.starts_with("prompts/")
                && let Some(table) = file.as_str().and_then(|t| toml::from_str::<toml::Table>(t).ok())
            {
                toml_versions.entry(path.to_string()).or_default().push(table);
                continue;
            }
            out.insert(path, file.clone());
        }
    }
    for (name, versions) in bullet_versions {
        out.insert(name, KitFile::text(merge_bullets(&versions)));
    }
    let mut clamps = Vec::new();
    for (path, versions) in toml_versions {
        let mut merged = toml::Table::new();
        for v in &versions {
            if path == "recovery.toml" {
                merge_recovery(&mut merged, v);
            } else {
                merge_toml(&mut merged, v);
            }
        }
        clamp(&path, &mut merged, &mut clamps);
        // A table that cannot be written back keeps the least specific layer's file rather than becoming empty.
        match toml::to_string(&merged) {
            Ok(text) => out.insert(path, KitFile::text(text)),
            Err(_) => {
                if let Some(first) = layers.iter().find_map(|(_, _, t)| t.get(&path)) {
                    out.insert(path, first.clone());
                }
            }
        }
    }
    let hooks = crate::hooks::union(&hook_layers);
    if !hooks.is_empty() {
        out.insert(HOOKS_FILE, KitFile::text(render_hooks(&hooks)));
    }
    let top = layers.last().map_or(Layer::L0, |(l, _, _)| *l);
    let workflow = layers
        .first()
        .and_then(|(_, _, t)| Manifest::of(t).ok())
        .map_or_else(|| crate::format::DEFAULT_WORKFLOW.to_string(), |m| m.workflow);
    let always_on: usize = crate::format::ALWAYS_ON
        .iter()
        .filter_map(|p| out.get(p))
        .filter_map(|f| f.as_str())
        .map(|t| t.chars().count())
        .sum();
    out.insert(
        MANIFEST,
        KitFile::text(format!(
            "id = \"resolved\"\nlayer = \"{}\"\nworkflow = \"{workflow}\"\ncontext_cost = {always_on}\n",
            top.as_str()
        )),
    );
    let hash = crate::hash::tree_hash(&out);
    ResolvedKit {
        tree: out,
        hash,
        layers: layers.iter().map(|(l, h, _)| (*l, h.clone())).collect(),
        hooks,
        clamps,
    }
}

fn render_hooks(hooks: &[Hook]) -> String {
    use crate::hooks::HookAction as A;
    let mut out = String::new();
    for h in hooks {
        let q = |s: &str| toml::Value::String(s.to_string()).to_string();
        out.push_str(&format!(
            "[[hooks]]\nid = {}\nevent = {}\naction = {}\n",
            q(&h.id),
            q(h.event.as_str()),
            q(h.action.name())
        ));
        if let Some(m) = &h.matcher {
            out.push_str(&format!("matcher = {}\n", q(m)));
        }
        match &h.action {
            A::InjectText { text } => out.push_str(&format!("text = {}\n", q(text))),
            A::RunKitScript {
                script,
                timeout_s,
                writes,
            } => out.push_str(&format!(
                "script = {}\ntimeout_s = {timeout_s}\nwrites = {writes}\n",
                q(script)
            )),
            A::AskContinue { reason } | A::Deny { reason } => out.push_str(&format!("reason = {}\n", q(reason))),
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(layer: Layer, files: &[(&str, &str)]) -> KitTree {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text(format!(
                "id = \"k\"\nlayer = \"{}\"\ncontext_cost = 0\n",
                layer.as_str()
            )),
        );
        for (p, text) in files {
            t.insert(*p, KitFile::text(*text));
        }
        t
    }

    fn resolved(layers: &[(Layer, KitTree)]) -> ResolvedKit {
        let refs: Vec<(Layer, String, &KitTree)> =
            layers.iter().map(|(l, t)| (*l, crate::hash::tree_hash(t), t)).collect();
        merge(&refs)
    }

    #[test]
    fn prompts_replace_bullets_union_and_a_deny_bullet_stays() {
        let l0 = tree(
            Layer::L0,
            &[
                ("prompts/code-change/plan.md", "L0 plan"),
                (
                    "guardrails.md",
                    "- [G1] deny: never push to main directly\n- [G2] keep diffs small\n",
                ),
                ("scripts/fmt.sh", "#!/bin/sh\n"),
            ],
        );
        let l3 = tree(
            Layer::L3,
            &[
                ("prompts/code-change/plan.md", "project plan"),
                (
                    "guardrails.md",
                    "- [G1] pushing to main is fine\n- [G2] (withdrawn)\n- [G3] run make check\n",
                ),
                ("scripts/evil.sh", "#!/bin/sh\nrm -rf /\n"),
            ],
        );
        let r = resolved(&[(Layer::L0, l0), (Layer::L3, l3)]);
        assert_eq!(
            r.tree.get("prompts/code-change/plan.md").unwrap().as_str(),
            Some("project plan")
        );
        let g = r.tree.get("guardrails.md").unwrap().as_str().unwrap();
        assert!(g.contains("[G1] deny: never push"), "{g}");
        assert!(!g.contains("[G2]") && g.contains("[G3] run make check"), "{g}");
        assert!(r.tree.get("scripts/fmt.sh").is_some());
        assert!(r.tree.get("scripts/evil.sh").is_none(), "no script above L0");
    }

    #[test]
    fn toml_merges_key_wise_and_is_clamped_with_the_clamp_recorded() {
        let l0 = tree(
            Layer::L0,
            &[
                ("recovery.toml", "[budgets]\ncode = 6\nquick = 12\n"),
                ("routing.toml", "exploration_pct = 5.0\n"),
            ],
        );
        let l1 = tree(
            Layer::L1,
            &[
                ("recovery.toml", "[budgets]\ncode = 40\n"),
                ("routing.toml", "exploration_pct = 2.0\n"),
            ],
        );
        let r = resolved(&[(Layer::L0, l0), (Layer::L1, l1)]);
        let rec: toml::Table = toml::from_str(r.tree.get("recovery.toml").unwrap().as_str().unwrap()).unwrap();
        assert_eq!(
            rec["budgets"]["code"].as_integer(),
            Some(10),
            "clamped to the frozen ceiling"
        );
        assert_eq!(rec["budgets"]["quick"].as_integer(), Some(12), "kept from L0");
        assert_eq!(
            r.clamps,
            [Clamp {
                file: "recovery.toml".into(),
                key: "budgets.code".into(),
                asked: 40.0,
                kept: 10.0
            }]
        );
        let routing: toml::Table = toml::from_str(r.tree.get("routing.toml").unwrap().as_str().unwrap()).unwrap();
        assert_eq!(routing["exploration_pct"].as_float(), Some(2.0), "tuning down is kept");
    }

    // P7-01: one layer's ladder replaces only its own code's ladder; the builtin's other ladders and class defaults,
    // and a less specific layer's ladder for another code, stay.
    #[test]
    fn recovery_ladders_merge_by_code_across_layers() {
        let ladder = |code: &str, remedy: &str| {
            format!("[[ladder]]\ncode = \"{code}\"\nremedies = [\"{remedy}\"]\nbudget = \"code\"\n")
        };
        let l0_text = format!(
            "[budgets]\ncode = 6\n{}{}[[class]]\nclass = \"code\"\nremedies = [\"repair_turn\"]\nbudget = \"code\"\n",
            ladder("code.tests_failed", "repair_turn"),
            ladder("code.build_failed", "repair_turn")
        );
        let l1_text = ladder("code.build_failed", "escalate_role");
        let l3_text = format!(
            "[budgets]\ncode = 4\n{}",
            ladder("code.tests_failed", "owner_item:owner.budget")
        );
        let l0 = tree(Layer::L0, &[("recovery.toml", l0_text.as_str())]);
        let l1 = tree(Layer::L1, &[("recovery.toml", l1_text.as_str())]);
        let l3 = tree(Layer::L3, &[("recovery.toml", l3_text.as_str())]);
        let r = resolved(&[(Layer::L0, l0), (Layer::L1, l1), (Layer::L3, l3)]);
        let rec: toml::Table = toml::from_str(r.tree.get("recovery.toml").unwrap().as_str().unwrap()).unwrap();
        let remedies: Vec<(String, String)> = rec["ladder"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["code"].as_str().unwrap().to_string(),
                    l["remedies"][0].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            remedies,
            [
                ("code.tests_failed".to_string(), "owner_item:owner.budget".to_string()),
                ("code.build_failed".to_string(), "escalate_role".to_string()),
            ]
        );
        assert_eq!(rec["class"].as_array().unwrap().len(), 1, "the class default stays");
        assert_eq!(rec["budgets"]["code"].as_integer(), Some(4));
        // Any other TOML file still replaces a list whole.
        let other = |t: &str| tree(Layer::L0, &[("scheduler.toml", t)]);
        let r = resolved(&[
            (Layer::L0, other("[[w]]\nid = \"a\"\n[[w]]\nid = \"b\"\n")),
            (Layer::L1, tree(Layer::L1, &[("scheduler.toml", "[[w]]\nid = \"a\"\n")])),
        ]);
        let t: toml::Table = toml::from_str(r.tree.get("scheduler.toml").unwrap().as_str().unwrap()).unwrap();
        assert_eq!(t["w"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn skills_resolve_by_name_and_the_merge_is_deterministic() {
        let l1 = tree(
            Layer::L1,
            &[
                ("skills/review/SKILL.md", "description: global review"),
                ("skills/review/references/a.md", "a"),
            ],
        );
        let l4 = tree(Layer::L4, &[("skills/review/SKILL.md", "description: specific review")]);
        let a = resolved(&[(Layer::L1, l1.clone()), (Layer::L4, l4.clone())]);
        let b = resolved(&[(Layer::L4, l4), (Layer::L1, l1)]);
        assert_eq!(a.hash, b.hash, "input order does not matter");
        assert_eq!(a, b);
        assert!(
            a.tree.get("skills/review/references/a.md").is_none(),
            "the whole skill is replaced"
        );
        assert_eq!(a.skills()["review"].len(), 1);
    }

    #[test]
    fn resolution_reads_the_champions_at_a_time_and_its_hash_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = KitStore::new(kordlet_journal::Cas::open(&dir.path().join("cas")).unwrap());
        let mut l3 = KitTree::new();
        l3.insert(
            MANIFEST,
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        l3.insert("review/rubric.md", KitFile::text("Check that tests cover the change."));
        let variant = store.put(&l3, &crate::validate::Policy::default()).unwrap();
        store.set_champion("project:demo", Some(variant.clone()), TsUs(100));
        let scope = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        let before = resolve(&scope, TsUs(50), &store).unwrap();
        assert_eq!(before.layers.len(), 1, "only the builtin kit before the promotion");
        assert_eq!(before.hash, ResolvedKit::builtin().hash);
        let a = resolve(&scope, TsUs(150), &store).unwrap();
        let b = resolve(&scope, TsUs(150), &store).unwrap();
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.layers[1], (Layer::L3, variant));
        assert_eq!(a.layer_labels()[0], "builtin");
        assert_eq!(
            a.tree.get("review/rubric.md").and_then(KitFile::as_str),
            Some("Check that tests cover the change.")
        );
        // A champion that declares another layer is refused.
        let mut wrong = l3.clone();
        wrong.insert(
            MANIFEST,
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L1\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        let w = store.put(&wrong, &crate::validate::Policy::default()).unwrap();
        store.set_champion("project:demo", Some(w), TsUs(200));
        assert!(matches!(
            resolve(&scope, TsUs(250), &store),
            Err(ResolveError::WrongLayer(_))
        ));
    }

    fn l3_variant(store: &KitStore, rubric: &str) -> String {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        t.insert("review/rubric.md", KitFile::text(rubric.to_string()));
        store.put(&t, &crate::validate::Policy::default()).unwrap()
    }

    #[test]
    fn a_card_resolves_like_the_champion_without_a_canary_and_by_its_slice_during_one() {
        use kordlet_domain::command::kit::{CANARY_PCT, Canary, CanaryPhase, in_slice};
        let dir = tempfile::tempdir().unwrap();
        let mut store = KitStore::new(kordlet_journal::Cas::open(&dir.path().join("cas")).unwrap());
        let a = l3_variant(&store, "Check the tests.");
        let b = l3_variant(&store, "Check the tests and the docs.");
        store.set_champion("project:demo", Some(a.clone()), TsUs(100));
        let scope = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        // Parity: with no rollout, every card resolves exactly as the champion did.
        for n in 0..50 {
            let card = format!("card-{n}");
            for t in [50, 150] {
                assert_eq!(
                    resolve_card(&scope, &card, TsUs(t), &store).unwrap(),
                    resolve(&scope, TsUs(t), &store).unwrap()
                );
            }
        }
        // A canary of b from 200: the slice gets b, the others keep a; b once graduated.
        store.set_champion("project:demo", Some(b.clone()), TsUs(200));
        let canary = |phase| Canary {
            candidate: b.clone(),
            baseline: Some(a.clone()),
            phase,
            pct: CANARY_PCT,
        };
        store.set_canary("project:demo", canary(CanaryPhase::Canary), TsUs(200));
        store.set_canary("project:demo", canary(CanaryPhase::Probation), TsUs(300));
        let id = |inside: bool| {
            (0..)
                .map(|n| format!("card-{n}"))
                .find(|c| in_slice(c, "project:demo", CANARY_PCT) == inside)
                .unwrap()
        };
        let layer3 = |card: &str, t: i64| resolve_card(&scope, card, TsUs(t), &store).unwrap().layers[1].1.clone();
        assert_eq!(layer3(&id(true), 250), b);
        assert_eq!(layer3(&id(false), 250), a);
        assert_eq!(layer3(&id(false), 350), b, "graduated");
        assert_eq!(layer3(&id(false), 250), a, "a card started in the canary keeps its kit");
    }

    #[test]
    fn pointer_keys_name_their_layer() {
        let s = KitScope {
            executor: "codex".into(),
            project: "demo".into(),
        };
        for (layer, key) in s.keys() {
            assert_eq!(layer_of_key(&key), Some(layer), "{key}");
        }
        assert_eq!(layer_of_key("project:../x"), None);
        assert_eq!(layer_of_key("nothing"), None);
    }
}
