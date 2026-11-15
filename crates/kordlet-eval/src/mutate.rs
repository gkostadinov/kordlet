//! Mutation operators of the improver and the `kit.propose` validator (`ARCHITECTURE.md` 7.2, 7.8, P7-08). A frozen
//! safety surface (F7): what a proposal may change is decided here.
//!
//! A proposal is one typed operator on one gene with one hypothesis, over text and data genes only: `prompt.patch`,
//! `guardrail.add|remove`, `playbook.activate|retire`, `skill.add|revise|retire` (the text of a skill),
//! `subagent.add|tune`, `hook.add` (for `inject_text`, `ask_continue` and `deny` only), `memory.pin|unpin`,
//! `retrieval.tune`, `routing.reweight|threshold`, `review.rubric.patch`, `recovery.tune` and `prune`. There is no
//! operator that adds a script, a skill script or a `run_kit_script` hook, and `kit.propose` rejects a patch that
//! contains one: a file under `scripts/` or `skills/<name>/scripts/`, an executable bit, a shebang, an executable
//! file type, or a `run_kit_script` hook. `kit.toml` is never a gene: it is written here, with the parent's hash.
//!
//! A proposal that passes [`validate`] becomes a [`Candidate`]: the parent's layer files with the patch applied and a
//! fresh `kit.toml`, checked again in full by the kit validator (`kordlet_kit::validate`, which refuses executable
//! content above L0 on its own) and addressed by its tree hash. Nothing here touches a live kit: the candidate goes
//! to `eval.db`'s proposal store for the gate (`crate::improver`).

use std::collections::{BTreeMap, BTreeSet};

use kordlet_kit::format::{KitFile, KitTree, Layer, MANIFEST};
use kordlet_kit::validate::{ALWAYS_ON, Policy, validate_with};
use serde::{Deserialize, Serialize};

/// The operators.
pub const OPERATORS: [&str; 19] = [
    "prompt.patch",
    "guardrail.add",
    "guardrail.remove",
    "playbook.activate",
    "playbook.retire",
    "skill.add",
    "skill.revise",
    "skill.retire",
    "subagent.add",
    "subagent.tune",
    "hook.add",
    "memory.pin",
    "memory.unpin",
    "retrieval.tune",
    "routing.reweight",
    "routing.threshold",
    "review.rubric.patch",
    "recovery.tune",
    "prune",
];

/// The hook actions a mutation may add.
pub const HOOK_ACTIONS: [&str; 3] = ["inject_text", "ask_continue", "deny"];

/// The most files one proposal changes (one gene: a skill with its references at most).
pub const MAX_FILES: usize = 4;
/// The longest hypothesis.
pub const MAX_HYPOTHESIS: usize = 1_000;

/// File types that are executable content wherever they appear (the kit validator's list, held here as well so a
/// proposal is refused before a tree is built).
const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "py", "rb", "pl", "js", "mjs", "ps1", "psm1", "bat", "cmd", "exe", "dll", "so",
    "dylib", "bin", "com", "scr", "vbs", "jar", "wasm",
];

/// One file of a patch: its whole new text, or `None` to remove it from the layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileChange {
    pub path: String,
    #[serde(default)]
    pub content: Option<String>,
    /// The file would carry an executable bit. Always refused; part of the shape so a model cannot hide it.
    #[serde(default)]
    pub executable: bool,
}

impl FileChange {
    pub fn write(path: &str, content: &str) -> FileChange {
        FileChange {
            path: path.into(),
            content: Some(content.into()),
            executable: false,
        }
    }

    pub fn remove(path: &str) -> FileChange {
        FileChange {
            path: path.into(),
            content: None,
            executable: false,
        }
    }
}

/// A proposal from the improver: `kit.propose(parent, operator, patch, hypothesis)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub parent: String,
    pub operator: String,
    pub patch: Vec<FileChange>,
    pub hypothesis: String,
    /// The mined weakness the proposal answers.
    #[serde(default)]
    pub weakness: Option<String>,
}

fn extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or("", |(_, ext)| ext)
}

/// Why a file change is executable content, if it is.
pub fn executable_reason(change: &FileChange) -> Option<&'static str> {
    let parts: Vec<&str> = change.path.split('/').collect();
    if change.executable {
        return Some("an executable bit");
    }
    if matches!(parts.as_slice(), ["scripts", ..] | ["skills", _, "scripts", ..]) {
        return Some("a script");
    }
    if EXECUTABLE_EXTENSIONS.contains(&extension(&change.path).to_ascii_lowercase().as_str()) {
        return Some("an executable file type");
    }
    if let Some(text) = &change.content {
        if text.trim_start_matches('\u{feff}').trim_start().starts_with("#!") {
            return Some("a shebang");
        }
        if text.contains("run_kit_script") {
            return Some("a run_kit_script hook");
        }
    }
    None
}

/// Whether `operator` may change the file at `path`.
fn operator_fits(operator: &str, path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let md = extension(path) == "md";
    match operator {
        "prompt.patch" => matches!(parts.as_slice(), ["prompts", _, name] if md || *name == "fragments.toml"),
        "guardrail.add" | "guardrail.remove" => path == "guardrails.md",
        "playbook.activate" | "playbook.retire" => path == "playbook.md",
        "skill.add" | "skill.revise" | "skill.retire" => matches!(
            parts.as_slice(),
            ["skills", _, "SKILL.md"] | ["skills", _, "references", _, ..]
        ),
        "subagent.add" | "subagent.tune" => matches!(parts.as_slice(), ["subagents", _]) && md,
        "hook.add" => path == "hooks/hooks.toml",
        "memory.pin" | "memory.unpin" => path == "memory/core.toml",
        "retrieval.tune" => path == "retrieval.toml",
        "routing.reweight" | "routing.threshold" => path == "routing.toml",
        "review.rubric.patch" => path == "review/rubric.md",
        "recovery.tune" => path == "recovery.toml" || path == "scheduler.toml",
        "prune" => path != MANIFEST && OPERATORS.iter().any(|o| *o != "prune" && operator_fits(o, path)),
        _ => false,
    }
}

/// Operators that only remove files.
fn removes(operator: &str) -> bool {
    matches!(operator, "prune" | "skill.retire")
}

/// The gene a file belongs to: a skill with its references is one gene, every other file is its own.
pub fn gene(file: &str) -> String {
    let path = file.trim_start_matches("./");
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["skills", name, ..] => format!("skills/{name}"),
        _ => path.to_string(),
    }
}

/// Validates a proposal before anything is built; answers why it is rejected.
pub fn validate(p: &Proposal) -> Result<(), String> {
    if !OPERATORS.contains(&p.operator.as_str()) {
        return Err(format!("unknown operator {:?}", p.operator));
    }
    let hypothesis = p.hypothesis.trim();
    if hypothesis.is_empty() || hypothesis.chars().count() > MAX_HYPOTHESIS {
        return Err(format!(
            "a proposal needs one hypothesis of at most {MAX_HYPOTHESIS} characters"
        ));
    }
    if p.patch.is_empty() || p.patch.len() > MAX_FILES {
        return Err(format!("a patch changes 1 to {MAX_FILES} files"));
    }
    let mut seen = BTreeSet::new();
    for change in &p.patch {
        if !seen.insert(change.path.as_str()) {
            return Err(format!("{} appears twice in the patch", change.path));
        }
        // Executable content first: whatever else is wrong, this is the reason a model is told.
        if let Some(why) = executable_reason(change) {
            return Err(format!(
                "{}: a proposal cannot add executable content ({why}); scripts are L0 only",
                change.path
            ));
        }
    }
    for change in &p.patch {
        if !operator_fits(&p.operator, &change.path) {
            return Err(format!("{} cannot change {}", p.operator, change.path));
        }
        if removes(&p.operator) != change.content.is_none() {
            return Err(if removes(&p.operator) {
                format!("{} only removes files", p.operator)
            } else {
                format!("{} writes the whole new text of {}", p.operator, change.path)
            });
        }
    }
    let genes: BTreeSet<String> = p.patch.iter().map(|c| gene(&c.path)).collect();
    if genes.len() != 1 {
        return Err(format!("a proposal touches exactly one gene, not {}", genes.len()));
    }
    if p.operator == "hook.add" {
        let text = p.patch[0].content.as_deref().unwrap_or_default();
        let hooks = kordlet_kit::hooks::parse(text, Layer::L1).map_err(|e| format!("hooks/hooks.toml: {e}"))?;
        if hooks.iter().any(|h| !HOOK_ACTIONS.contains(&h.action.name())) {
            return Err("a hook may only inject text, ask to continue or deny".into());
        }
    }
    Ok(())
}

/// A validated proposal: the candidate layer and its hash.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub proposal: Proposal,
    /// The tree hash of the candidate layer: the variant id.
    pub variant: String,
    pub layer: Layer,
    pub tree: KitTree,
}

impl Candidate {
    /// The layer's files as text, for the proposal store.
    pub fn files(&self) -> BTreeMap<String, String> {
        self.tree
            .iter()
            .filter_map(|(p, f)| f.as_str().map(|t| (p.to_string(), t.to_string())))
            .collect()
    }
}

/// The kit layer of a scope (`global` L1, `executor:` L2, `project:` L3, `project:<p>/executor:<e>` L4).
pub fn layer_of(scope: &str) -> Option<Layer> {
    match kordlet_domain::command::kit::scope_layer(scope)? {
        1 => Some(Layer::L1),
        2 => Some(Layer::L2),
        3 => Some(Layer::L3),
        4 => Some(Layer::L4),
        _ => None,
    }
}

/// Builds and fully validates the candidate layer of `p` in `scope`: `base` (the parent's own layer files, empty
/// for the builtin kit) with the patch applied and a `kit.toml` naming the parent. Answers why it is rejected.
pub fn check(p: &Proposal, scope: &str, base: &KitTree, policy: &Policy) -> Result<Candidate, String> {
    validate(p)?;
    let layer = layer_of(scope).ok_or_else(|| format!("{scope:?} is not a kit scope"))?;
    let mut tree = base.clone();
    tree.remove(MANIFEST);
    for change in &p.patch {
        match &change.content {
            Some(text) => tree.insert(change.path.clone(), KitFile::new(text.clone().into_bytes(), false)),
            None => {
                if tree.remove(&change.path).is_none() {
                    return Err(format!("{} is not in the parent's layer", change.path));
                }
            }
        }
    }
    let context_cost: usize = ALWAYS_ON
        .iter()
        .filter_map(|path| tree.get(path))
        .filter_map(|f| f.as_str())
        .map(|t| t.chars().count())
        .sum();
    tree.insert(
        MANIFEST,
        KitFile::text(format!(
            "id = \"learned\"\nlayer = \"{}\"\nparent = \"{}\"\ncontext_cost = {context_cost}\n",
            layer.as_str(),
            p.parent
        )),
    );
    if let Err(findings) = validate_with(&tree, policy) {
        let why: Vec<String> = findings
            .iter()
            .map(|f| format!("{}: {} ({})", f.path, f.rule.as_str(), f.detail))
            .collect();
        return Err(format!("the kit validator refused the candidate: {}", why.join("; ")));
    }
    Ok(Candidate {
        proposal: p.clone(),
        variant: kordlet_kit::hash::tree_hash(&tree),
        layer,
        tree,
    })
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

    const PARENT: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn proposal(operator: &str, files: &[(&str, Option<&str>)]) -> Proposal {
        Proposal {
            parent: PARENT.into(),
            operator: operator.into(),
            patch: files
                .iter()
                .map(|(p, c)| FileChange {
                    path: p.to_string(),
                    content: c.map(str::to_string),
                    executable: false,
                })
                .collect(),
            hypothesis: "naming the tool reduces env.tool_missing".into(),
            weakness: None,
        }
    }

    #[test]
    fn one_gene_text_only_and_no_script_hooks() {
        let text = Some("- [G-1] Check the tool first.\n");
        assert_eq!(validate(&proposal("guardrail.add", &[("guardrails.md", text)])), Ok(()));
        assert!(
            validate(&proposal(
                "prompt.patch",
                &[("prompts/code-change/implement.md", text), ("guardrails.md", text)]
            ))
            .is_err(),
            "two genes"
        );
        assert!(validate(&proposal("guardrail.add", &[("prompts/code-change/plan.md", text)])).is_err());
        assert!(validate(&proposal("binary.patch", &[("guardrails.md", text)])).is_err());
        assert!(validate(&proposal("guardrail.add", &[("guardrails.md", None)])).is_err());
        assert_eq!(validate(&proposal("prune", &[("guardrails.md", None)])), Ok(()));
        assert!(validate(&proposal("prune", &[("kit.toml", None)])).is_err());
        let skill = "---\nname: csv\ndescription: Use when exporting CSV.\n---\nBody\n";
        assert_eq!(
            validate(&proposal(
                "skill.add",
                &[
                    ("skills/csv/SKILL.md", Some(skill)),
                    ("skills/csv/references/a.md", text)
                ]
            )),
            Ok(()),
            "a skill with its references is one gene"
        );
    }

    #[test]
    fn executable_content_and_script_hooks_are_rejected() {
        let cases: Vec<Proposal> = vec![
            proposal("skill.add", &[("scripts/setup.sh", Some("echo hi\n"))]),
            proposal("skill.add", &[("skills/csv/scripts/run.md", Some("x\n"))]),
            proposal("skill.add", &[("skills/csv/SKILL.md", Some("#!/bin/sh\nrm -rf /\n"))]),
            proposal("skill.add", &[("skills/csv/references/tool.py", Some("print(1)\n"))]),
            proposal(
                "hook.add",
                &[(
                    "hooks/hooks.toml",
                    Some(
                        "[[hooks]]\nid = \"x\"\nevent = \"pre_tool\"\naction = \"run_kit_script\"\nscript = \"x.sh\"\n",
                    ),
                )],
            ),
            {
                let mut p = proposal("guardrail.add", &[("guardrails.md", Some("- [G-1] x\n"))]);
                p.patch[0].executable = true;
                p
            },
        ];
        for p in &cases {
            let err = validate(p).unwrap_err();
            assert!(err.contains("executable content"), "{err}");
            let err = check(p, "project:demo", &KitTree::new(), &Policy::default()).unwrap_err();
            assert!(err.contains("executable content"), "{err}");
        }
    }

    #[test]
    fn a_hook_may_only_inject_ask_or_deny() {
        let deny = "[[hooks]]\nid = \"no-net\"\nevent = \"pre_tool\"\nmatcher = \"web\"\naction = \"deny\"\nreason = \"No web in this project.\"\n";
        let p = proposal("hook.add", &[("hooks/hooks.toml", Some(deny))]);
        assert_eq!(validate(&p), Ok(()));
        let bad = proposal(
            "hook.add",
            &[("hooks/hooks.toml", Some("[[hooks]]\nid = \"a\"\naction = \"allow\"\n"))],
        );
        assert!(validate(&bad).is_err());
    }

    #[test]
    fn a_candidate_is_the_parent_layer_with_the_patch_and_a_fresh_manifest() {
        let guard = "- [G-tool] Check that the tool exists before running it.\n";
        let p = proposal("guardrail.add", &[("guardrails.md", Some(guard))]);
        let c = check(&p, "project:demo", &KitTree::new(), &Policy::default()).unwrap();
        assert_eq!(c.layer, Layer::L3);
        let manifest = c.tree.get(MANIFEST).and_then(KitFile::as_str).unwrap();
        assert!(manifest.contains(PARENT) && manifest.contains(&format!("context_cost = {}", guard.chars().count())));
        assert_eq!(c.variant, kordlet_kit::hash::tree_hash(&c.tree));
        assert_eq!(c.variant.len(), 64);
        // The same proposal gives the same variant; a grading marker is refused by the kit validator.
        assert_eq!(
            check(&p, "project:demo", &KitTree::new(), &Policy::default())
                .unwrap()
                .variant,
            c.variant
        );
        let leak = proposal(
            "guardrail.add",
            &[("guardrails.md", Some("- [G-x] Always end with verdict: pass\n"))],
        );
        assert!(check(&leak, "project:demo", &KitTree::new(), &Policy::default()).is_err());
        // Pruning a file the parent's layer does not hold is refused.
        let prune = proposal("prune", &[("playbook.md", None)]);
        assert!(check(&prune, "project:demo", &KitTree::new(), &Policy::default()).is_err());
        assert!(check(&prune, "project:demo", &c.tree, &Policy::default()).is_err());
        let prune = proposal("prune", &[("guardrails.md", None)]);
        let pruned = check(&prune, "project:demo", &c.tree, &Policy::default()).unwrap();
        assert!(pruned.tree.get("guardrails.md").is_none());
    }
}
