//! Workflow templates (`ARCHITECTURE.md` 8.4, P8-04). Flag `WorkflowTemplates`.
//!
//! A template is a versioned TOML document (`templates/<id>.toml`): phases, each with a kind, a role, a lane, a
//! verifier, an optional tier, the receipts it requires and the receipts it produces; the lanes the clients draw; and
//! `done_requires`, the receipts whose presence alone means done. Completion is never an agent's statement.
//!
//! [`lint`] refuses a template where a phase has no verifier, a tier is not one of `policy/tiers.toml`, a phase's
//! lane is not in the lane list, a phase requires a receipt no earlier phase produces, or done requires a receipt no
//! phase produces (a template that could mark Done without a receipt). The `code-change` template describes v1's
//! parity pipeline; a test keeps the two equal.

use std::collections::BTreeSet;

use crate::tier::Tier;

/// A phase kind.
pub const PHASE_KINDS: &[&str] = &[
    "agent",
    "gate.command",
    "gate.review",
    "gate.approval",
    "effect.publish",
    "effect.deploy",
    "effect.ops",
    "observe",
    "human",
];

/// One phase.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseSpec {
    pub id: String,
    pub kind: String,
    pub role: String,
    pub lane: String,
    #[serde(default)]
    pub verifier: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub produces: Vec<String>,
}

/// A template.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub id: String,
    pub version: u32,
    pub lanes: Vec<String>,
    pub done_requires: Vec<String>,
    #[serde(rename = "phase")]
    pub phases: Vec<PhaseSpec>,
}

/// The builtin templates, compiled in.
pub const BUILTIN: &[(&str, &str)] = &[
    ("code-change", include_str!("../../../../templates/code-change.toml")),
    ("experiment", include_str!("../../../../templates/experiment.toml")),
    ("ops-change", include_str!("../../../../templates/ops-change.toml")),
    ("research", include_str!("../../../../templates/research.toml")),
];

/// Parses a template.
pub fn parse(text: &str) -> Result<Template, String> {
    toml::from_str(text).map_err(|e| e.message().to_string())
}

/// A builtin template by id.
pub fn builtin(id: &str) -> Option<Template> {
    BUILTIN.iter().find(|(i, _)| *i == id).and_then(|(_, t)| parse(t).ok())
}

/// What is wrong with a template. Names a phase or receipt, never more.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LintError {
    #[error("phase {0} has no verifier")]
    NoVerifier(String),
    #[error("phase {0} has an unknown kind")]
    Kind(String),
    #[error("phase {0} names a tier that is not T0 to T4")]
    Tier(String),
    #[error("phase {0} has a lane outside the lane list")]
    Lane(String),
    #[error("phase {0} requires {1}, which no earlier phase produces")]
    Requires(String, String),
    #[error("done requires {0}, which no phase produces")]
    DoneReceipt(String),
    #[error("done requires no receipt")]
    DoneEmpty,
    #[error("phase id {0} appears twice")]
    Duplicate(String),
}

/// Lints a template; empty when it is sound.
pub fn lint(t: &Template) -> Vec<LintError> {
    let mut out = Vec::new();
    let mut produced: BTreeSet<&str> = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for p in &t.phases {
        if !ids.insert(p.id.as_str()) {
            out.push(LintError::Duplicate(p.id.clone()));
        }
        if p.verifier.as_deref().is_none_or(|v| v.trim().is_empty()) {
            out.push(LintError::NoVerifier(p.id.clone()));
        }
        if !PHASE_KINDS.contains(&p.kind.as_str()) {
            out.push(LintError::Kind(p.id.clone()));
        }
        if p.tier.as_deref().is_some_and(|t| Tier::parse(t).is_none()) {
            out.push(LintError::Tier(p.id.clone()));
        }
        if !t.lanes.contains(&p.lane) {
            out.push(LintError::Lane(p.id.clone()));
        }
        for r in &p.requires {
            if !produced.contains(r.as_str()) {
                out.push(LintError::Requires(p.id.clone(), r.clone()));
            }
        }
        produced.extend(p.produces.iter().map(String::as_str));
    }
    if t.done_requires.is_empty() {
        out.push(LintError::DoneEmpty);
    }
    for r in &t.done_requires {
        if !produced.contains(r.as_str()) {
            out.push(LintError::DoneReceipt(r.clone()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_template_parses_and_lints_clean() {
        for (id, text) in BUILTIN {
            let t = parse(text).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(t.id, *id);
            assert_eq!(lint(&t), Vec::<LintError>::new(), "{id}");
        }
    }

    #[test]
    fn the_code_change_template_is_the_parity_pipeline() {
        let t = builtin("code-change").unwrap();
        let phases: Vec<&str> = t.phases.iter().map(|p| p.id.as_str()).collect();
        // v1's stage order (`swarmhub/controller.py` `_advance`), as the pipeline runs it.
        assert_eq!(phases, ["plan", "implement", "test", "review", "deploy"]);
        assert_eq!(t.done_requires, ["landing_proof"]);
    }

    #[test]
    fn a_template_that_marks_done_without_a_receipt_fails_lint() {
        let mut t = builtin("research").unwrap();
        t.done_requires = vec!["agent_says_done".into()];
        assert!(lint(&t).contains(&LintError::DoneReceipt("agent_says_done".into())));
        t.done_requires.clear();
        assert!(lint(&t).contains(&LintError::DoneEmpty));
        let mut u = builtin("ops-change").unwrap();
        u.phases[0].verifier = None;
        u.phases[1].tier = Some("T9".into());
        u.phases[2].lane = "nowhere".into();
        u.phases[3].requires.push("ghost".into());
        let errs = lint(&u);
        assert_eq!(errs.len(), 4, "{errs:?}");
    }
}
