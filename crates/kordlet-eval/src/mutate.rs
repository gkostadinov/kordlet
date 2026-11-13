//! Mutation operators of the improver (`ARCHITECTURE.md` 7.8, P7-08).
//!
//! A proposal is one typed operator on one gene with one hypothesis, over text and data genes only: `prompt.patch`,
//! `guardrail.add|remove`, `playbook.activate|retire`, `skill.add|revise|retire` (the text of a skill),
//! `subagent.add|tune`, `hook.add` (for `inject_text`, `ask_continue` and `deny` only), `memory.pin|unpin`,
//! `retrieval.tune`. A proposal that touches two genes, adds an executable file or a script hook, or uses another
//! operator is rejected before anything runs.

/// The operators.
pub const OPERATORS: [&str; 15] = [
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
    "routing.tune",
];

/// The hook actions a mutation may add.
pub const HOOK_ACTIONS: [&str; 3] = ["inject_text", "ask_continue", "deny"];

/// A proposal from the improver.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub parent: String,
    pub operator: String,
    /// The files the patch touches.
    pub files: Vec<String>,
    /// For `hook.add`: the hook's action.
    pub hook_action: Option<String>,
    pub hypothesis: String,
    /// The patch adds a file with an executable bit, a shebang or a script extension.
    pub adds_executable: bool,
}

/// The gene a file belongs to: its top directory and name without extension (`prompts/plan`, `skills/csv`).
fn gene(file: &str) -> String {
    let path = file.trim_start_matches("./");
    let mut parts = path.split('/');
    let top = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("").split('.').next().unwrap_or("");
    format!("{top}/{name}")
}

/// Validates a proposal; answers why it is rejected.
pub fn validate(p: &Proposal) -> Result<(), String> {
    if !OPERATORS.contains(&p.operator.as_str()) {
        return Err(format!("unknown operator {:?}", p.operator));
    }
    if p.hypothesis.trim().is_empty() {
        return Err("a proposal needs one hypothesis".into());
    }
    if p.adds_executable
        || p.files
            .iter()
            .any(|f| f.ends_with(".sh") || f.ends_with(".py") || f.starts_with("scripts/"))
    {
        return Err("a proposal cannot add an executable file or a script".into());
    }
    if p.operator == "hook.add" && !p.hook_action.as_deref().is_some_and(|a| HOOK_ACTIONS.contains(&a)) {
        return Err("a hook may only inject text, ask to continue or deny".into());
    }
    let genes: std::collections::BTreeSet<String> = p.files.iter().map(|f| gene(f)).collect();
    if genes.len() != 1 {
        return Err(format!("a proposal touches exactly one gene, not {}", genes.len()));
    }
    Ok(())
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

    fn proposal(operator: &str, files: &[&str]) -> Proposal {
        Proposal {
            parent: "k1".into(),
            operator: operator.into(),
            files: files.iter().map(|f| f.to_string()).collect(),
            hook_action: None,
            hypothesis: "naming the tool reduces env.tool_missing".into(),
            adds_executable: false,
        }
    }

    #[test]
    fn one_gene_text_only_and_no_script_hooks() {
        assert_eq!(validate(&proposal("prompt.patch", &["prompts/implement.md"])), Ok(()));
        assert!(
            validate(&proposal("prompt.patch", &["prompts/implement.md", "skills/csv.md"])).is_err(),
            "two genes"
        );
        assert!(
            validate(&proposal("skill.add", &["scripts/setup.sh"])).is_err(),
            "a script"
        );
        let mut exe = proposal("skill.add", &["skills/csv.md"]);
        exe.adds_executable = true;
        assert!(validate(&exe).is_err());
        let mut hook = proposal("hook.add", &["hooks/pre.toml"]);
        hook.hook_action = Some("run_kit_script".into());
        assert!(validate(&hook).is_err());
        hook.hook_action = Some("deny".into());
        assert_eq!(validate(&hook), Ok(()));
        assert!(validate(&proposal("binary.patch", &["prompts/x.md"])).is_err());
    }
}
