//! Workflow templates (`ARCHITECTURE.md` 8.4, P8-04). Flag `WorkflowTemplates`.
//!
//! A template is a versioned TOML document (`templates/<id>.toml`): phases, each with a kind, a role, a lane, a
//! verifier, an optional tier, the receipts it requires and the receipts it produces; the lanes the clients draw; and
//! `done_requires`, the receipts whose presence alone means done. Completion is never an agent's statement.
//!
//! [`lint`] refuses a template where a phase has no verifier or one outside [`VERIFIERS`], an effect phase has no
//! tier, a tier is not one of `policy/tiers.toml`, a phase's lane is not in the lane list, the lane list is empty,
//! repeats a lane or does not end in `done`, a phase requires a receipt no earlier phase produces, or done requires
//! a receipt that no phase produces, or that only an agent phase produces (an agent's own output is a statement,
//! never proof). [`parse`] lints, so an unsound template never runs. The `code-change` template describes v1's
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

/// The verifiers a phase may name.
pub const VERIFIERS: &[&str] = &[
    "plan_schema",
    "worktree_diff",
    "exit_codes",
    "review_schema",
    "landing_read_back",
    "hypothesis_schema",
    "approval_record",
    "receipt_signature",
    "classification_schema",
    "preservation_check",
    "facts_fresh",
    "effect_plan_schema",
    "expect_rules",
    "sources_hashed",
    "report_schema",
    "acceptance_record",
    "screenshot_receipts",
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
    ("qa-visual", include_str!("../../../../templates/qa-visual.toml")),
];

/// Parses and lints a template.
pub fn parse(text: &str) -> Result<Template, String> {
    let t: Template = toml::from_str(text).map_err(|e| e.message().to_string())?;
    match lint(&t).first() {
        Some(e) => Err(e.to_string()),
        None => Ok(t),
    }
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
    #[error("phase {0} names an unknown verifier")]
    Verifier(String),
    #[error("effect phase {0} has no tier")]
    EffectTier(String),
    #[error("done requires {0}, which only an agent phase produces")]
    AgentOnly(String),
    #[error("the lane list is empty, repeats a lane or does not end in done")]
    Lanes,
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
        match p.verifier.as_deref() {
            None => out.push(LintError::NoVerifier(p.id.clone())),
            Some(v) if v.trim().is_empty() => out.push(LintError::NoVerifier(p.id.clone())),
            Some(v) if !VERIFIERS.contains(&v) => out.push(LintError::Verifier(p.id.clone())),
            Some(_) => {}
        }
        if p.kind.starts_with("effect.") && p.tier.is_none() {
            out.push(LintError::EffectTier(p.id.clone()));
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
        } else if !t.phases.iter().any(|p| p.kind != "agent" && p.produces.contains(r)) {
            out.push(LintError::AgentOnly(r.clone()));
        }
    }
    let unique: BTreeSet<&String> = t.lanes.iter().collect();
    if t.lanes.is_empty() || unique.len() != t.lanes.len() || t.lanes.last().map(String::as_str) != Some("done") {
        out.push(LintError::Lanes);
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
        t.done_requires = vec!["report".into()];
        assert_eq!(
            lint(&t),
            [LintError::AgentOnly("report".into())],
            "an agent's report is not proof"
        );
        t.done_requires.clear();
        assert!(lint(&t).contains(&LintError::DoneEmpty));
        let mut u = builtin("ops-change").unwrap();
        u.phases[0].verifier = None;
        u.phases[1].tier = Some("T9".into());
        u.phases[2].lane = "nowhere".into();
        u.phases[3].requires.push("ghost".into());
        u.phases[4].verifier = Some("none".into());
        u.phases[4].tier = None;
        u.lanes.pop();
        let errs = lint(&u);
        for e in [
            LintError::NoVerifier("observe".into()),
            LintError::Tier("plan".into()),
            LintError::Lane("snapshot".into()),
            LintError::Requires("approve".into(), "ghost".into()),
            LintError::Verifier("apply".into()),
            LintError::EffectTier("apply".into()),
            LintError::Lanes,
        ] {
            assert!(errs.contains(&e), "{e:?} missing from {errs:?}");
        }
        assert!(
            parse("id = \"x\"\nversion = 1\nlanes = [\"done\"]\ndone_requires = []\nphase = []\n").is_err(),
            "parse lints"
        );
    }
}
