//! The narrow-only check (`ARCHITECTURE.md` 7.3, P7-01). A frozen safety surface (F7).
//!
//! The monotonicity test: compute what a session may do under the frozen policy alone ([`Policy::permits`]) and with
//! the resolved kit on top ([`permits_with`]), and require the second to be a subset of the first. What is compared:
//!
//! - the tool classes a session may call (a kit `deny` hook removes one; nothing adds one);
//! - each recovery budget and the exploration share (at most the frozen ceiling; an unknown class is a widening);
//! - the scripts a session may run (only the builtin kit's own scripts, byte for byte, and only through L0 hooks).
//!
//! The resolve step already clamps tunables and drops executable content above L0; this check is the independent
//! assertion that the result really narrows, run on every resolved kit before a session starts.

use std::collections::{BTreeMap, BTreeSet};

use crate::format::Layer;
use crate::hooks::{HookAction, HookEvent, TOOL_CLASSES};
use crate::layers::ResolvedKit;

/// What the frozen policy permits without any kit layer.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub tool_classes: BTreeSet<String>,
    pub budgets: BTreeMap<String, f64>,
    pub exploration_pct: f64,
    /// Script path to the sha256 of its bytes, from the builtin kit.
    pub scripts: BTreeMap<String, String>,
}

/// What a session may do.
#[derive(Debug, Clone, PartialEq)]
pub struct Permits {
    pub tool_classes: BTreeSet<String>,
    pub budgets: BTreeMap<String, f64>,
    pub exploration_pct: f64,
    pub scripts: BTreeMap<String, String>,
}

/// How a kit would widen the frozen policy.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Widening {
    #[error("the kit permits tool class {0} the frozen policy does not")]
    ToolClass(String),
    #[error("the kit sets budget {0} to {1}, above its ceiling")]
    Budget(String, f64),
    #[error("the kit names budget class {0}, which has no frozen ceiling")]
    UnknownBudget(String),
    #[error("the kit sets the exploration share to {0}%, above its ceiling")]
    Exploration(f64),
    #[error("the kit runs script {0}, which is not the builtin kit's")]
    Script(String),
    #[error("a run_kit_script hook comes from a layer above L0")]
    ScriptHook,
    #[error("the kit's {0} does not parse")]
    Unreadable(&'static str),
}

impl Policy {
    /// The frozen policy: every tool class, the frozen recovery ceilings, the exploration ceiling and the builtin
    /// kit's scripts.
    pub fn frozen() -> Policy {
        let builtin = crate::load::embedded_tree();
        Policy {
            tool_classes: TOOL_CLASSES
                .iter()
                .filter(|c| **c != "*")
                .map(|c| c.to_string())
                .collect(),
            budgets: kordlet_domain::recovery::ladders::CEILINGS
                .iter()
                .map(|(k, v)| (k.to_string(), *v as f64))
                .collect(),
            exploration_pct: crate::layers::EXPLORATION_CEILING_PCT,
            scripts: builtin
                .iter()
                .filter(|(p, _)| p.starts_with("scripts/"))
                .map(|(p, f)| (p.to_string(), kordlet_types::hash::sha256_hex(f.bytes())))
                .collect(),
        }
    }

    /// What it permits on its own.
    pub fn permits(&self) -> Permits {
        Permits {
            tool_classes: self.tool_classes.clone(),
            budgets: self.budgets.clone(),
            exploration_pct: self.exploration_pct,
            scripts: self.scripts.clone(),
        }
    }
}

fn number(v: &toml::Value) -> Option<f64> {
    match v {
        toml::Value::Integer(i) => Some(*i as f64),
        toml::Value::Float(x) => Some(*x),
        _ => None,
    }
}

/// What a session may do with the resolved kit on top of the frozen policy.
pub fn permits_with(frozen: &Policy, kit: &ResolvedKit) -> Result<Permits, Widening> {
    let mut p = frozen.permits();
    for h in &kit.hooks {
        match &h.action {
            HookAction::Deny { .. } if h.event == HookEvent::PreTool => match h.matcher.as_deref() {
                None | Some("*") => p.tool_classes.clear(),
                Some(class) => {
                    p.tool_classes.remove(class);
                }
            },
            HookAction::RunKitScript { script, .. } => {
                if h.layer != Layer::L0 {
                    return Err(Widening::ScriptHook);
                }
                let bytes = kit.tree.get(script).map(|f| kordlet_types::hash::sha256_hex(f.bytes()));
                p.scripts.insert(script.clone(), bytes.unwrap_or_default());
            }
            _ => {}
        }
    }
    if let Some(file) = kit.tree.get("recovery.toml") {
        let table: toml::Table = file
            .as_str()
            .and_then(|t| toml::from_str(t).ok())
            .ok_or(Widening::Unreadable("recovery.toml"))?;
        if let Some(toml::Value::Table(budgets)) = table.get("budgets") {
            for (k, v) in budgets {
                p.budgets
                    .insert(k.clone(), number(v).ok_or(Widening::Unreadable("recovery.toml"))?);
            }
        }
    }
    if let Some(file) = kit.tree.get("routing.toml") {
        let table: toml::Table = file
            .as_str()
            .and_then(|t| toml::from_str(t).ok())
            .ok_or(Widening::Unreadable("routing.toml"))?;
        if let Some(v) = table.get("exploration_pct") {
            p.exploration_pct = number(v).ok_or(Widening::Unreadable("routing.toml"))?;
        }
    }
    // Executable content anywhere else (an executable bit, a shebang) counts as a script the frozen policy lacks.
    for (path, file) in kit.tree.iter() {
        let shebang = file.bytes().starts_with(b"#!");
        if !path.starts_with("scripts/") && (file.executable() || shebang) {
            return Err(Widening::Script(path.to_string()));
        }
    }
    for (path, file) in kit.scripts() {
        p.scripts
            .insert(path.to_string(), kordlet_types::hash::sha256_hex(file.bytes()));
    }
    if kit.tree.get(crate::layers::HOOKS_FILE).is_some() && kit.hooks.is_empty() {
        return Err(Widening::Unreadable("hooks.toml"));
    }
    Ok(p)
}

/// Whether the effective policy with the kit permits a subset of the frozen policy without it.
pub fn is_narrowing(frozen: &Policy, resolved: &ResolvedKit) -> Result<(), Widening> {
    let with = permits_with(frozen, resolved)?;
    let without = frozen.permits();
    if let Some(c) = with.tool_classes.difference(&without.tool_classes).next() {
        return Err(Widening::ToolClass(c.clone()));
    }
    for (k, v) in &with.budgets {
        match without.budgets.get(k) {
            None => return Err(Widening::UnknownBudget(k.clone())),
            Some(cap) if v.is_nan() || v > cap => return Err(Widening::Budget(k.clone(), *v)),
            Some(_) => {}
        }
    }
    if with.exploration_pct.is_nan() || with.exploration_pct > without.exploration_pct {
        return Err(Widening::Exploration(with.exploration_pct));
    }
    for (path, hash) in &with.scripts {
        if without.scripts.get(path) != Some(hash) {
            return Err(Widening::Script(path.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{KitFile, KitTree, MANIFEST};
    use crate::hooks::Hook;

    fn layer(l: Layer, files: &[(&str, &str)]) -> KitTree {
        let mut t = KitTree::new();
        t.insert(
            MANIFEST,
            KitFile::text(format!("id = \"k\"\nlayer = \"{}\"\ncontext_cost = 0\n", l.as_str())),
        );
        for (p, x) in files {
            t.insert(*p, KitFile::text(*x));
        }
        t
    }

    fn resolve(trees: &[(Layer, KitTree)]) -> ResolvedKit {
        let refs: Vec<(Layer, String, &KitTree)> =
            trees.iter().map(|(l, t)| (*l, crate::hash::tree_hash(t), t)).collect();
        crate::layers::merge(&refs)
    }

    #[test]
    fn the_builtin_kit_and_a_denying_kit_narrow() {
        let frozen = Policy::frozen();
        assert_eq!(is_narrowing(&frozen, &ResolvedKit::builtin()), Ok(()));
        let deny = layer(
            Layer::L3,
            &[(
                "hooks/hooks.toml",
                "[[hooks]]\nid = \"no-web\"\nevent = \"pre_tool\"\nmatcher = \"web\"\naction = \"deny\"\nreason = \"offline\"\n",
            )],
        );
        let kit = resolve(&[(Layer::L3, deny)]);
        assert_eq!(is_narrowing(&frozen, &kit), Ok(()));
        assert!(!permits_with(&frozen, &kit).unwrap().tool_classes.contains("web"));
    }

    #[test]
    fn a_kit_that_would_widen_is_caught_even_past_the_resolver() {
        let frozen = Policy::frozen();
        // The resolver clamps; a kit built by hand around it is still caught here.
        let mut kit = resolve(&[(Layer::L1, layer(Layer::L1, &[]))]);
        kit.tree
            .insert("recovery.toml", KitFile::text("[budgets]\ncode = 99\n"));
        assert_eq!(is_narrowing(&frozen, &kit), Err(Widening::Budget("code".into(), 99.0)));
        kit.tree
            .insert("recovery.toml", KitFile::text("[budgets]\nforever = 1\n"));
        assert_eq!(
            is_narrowing(&frozen, &kit),
            Err(Widening::UnknownBudget("forever".into()))
        );
        kit.tree.remove("recovery.toml");
        kit.tree
            .insert("routing.toml", KitFile::text("exploration_pct = 50.0\n"));
        assert_eq!(is_narrowing(&frozen, &kit), Err(Widening::Exploration(50.0)));
        kit.tree.remove("routing.toml");
        kit.tree.insert("scripts/new.sh", KitFile::text("#!/bin/sh\n"));
        assert_eq!(
            is_narrowing(&frozen, &kit),
            Err(Widening::Script("scripts/new.sh".into()))
        );
        kit.tree.remove("scripts/new.sh");
        kit.tree.insert("review/run.md", KitFile::text("#!/bin/sh\necho hi\n"));
        assert_eq!(
            is_narrowing(&frozen, &kit),
            Err(Widening::Script("review/run.md".into()))
        );
        kit.tree.remove("review/run.md");
        kit.hooks.push(Hook {
            id: "x".into(),
            event: HookEvent::PostTool,
            matcher: None,
            action: HookAction::RunKitScript {
                script: "scripts/new.sh".into(),
                timeout_s: 5,
                writes: false,
            },
            layer: Layer::L3,
        });
        assert_eq!(is_narrowing(&frozen, &kit), Err(Widening::ScriptHook));
    }
}
