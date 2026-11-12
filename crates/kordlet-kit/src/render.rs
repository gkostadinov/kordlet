//! Rendering prompts from kit templates.
//!
//! A template is text with `{{name}}` placeholders and no other syntax: no conditionals, loops, filters or escapes.
//! Every budget, clip, conditional section and joined list of v1's prompt builders is computed by the domain package
//! that owns the prompt and arrives as finished text in the key's `PromptVars`. Values are inserted verbatim and never
//! scanned again, so a value that contains `{{name}}` stays literal text.

use kordlet_domain::{PromptKey, PromptVars, Prompts, Rendered};

use crate::format::Kit;

/// Fields of a key's `PromptVars` that v1's text does not use, so the L0 template cannot place them without changing
/// v1's bytes. The validator allows exactly these to be absent from a template. Each entry is a gap in the shared
/// contract (`kordlet_domain::prompts`), reported to the orchestrator; when the field is removed there, the entry goes.
pub const UNUSED_FIELDS: &[(PromptKey, &str)] = &[
    // v1 sends the idea inside the conversation snapshot (`brainstorm.py:282`), never on its own.
    (PromptKey::BrainstormRound, "idea"),
    // v1's destination-update prompt names only the branch and the request (`ci_recovery.py:386-391`).
    (PromptKey::DestinationUpdate, "destination_head"),
    (PromptKey::DestinationUpdate, "details"),
];

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<'a> {
    /// Literal text.
    Text(&'a str),
    /// A `{{name}}` placeholder.
    Var(&'a str),
}

/// Why a template could not be parsed or rendered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    /// `{{` without a closing `}}`, at this byte offset.
    #[error("unclosed placeholder at byte {0}")]
    Unclosed(usize),
    /// A placeholder whose name is not lower snake case, at this byte offset.
    #[error("malformed placeholder at byte {0}")]
    Malformed(usize),
    /// A placeholder that the key's variables do not have.
    #[error("unknown placeholder {0}")]
    Unknown(String),
}

/// Splits a template into text and placeholders.
pub fn parse(template: &str) -> Result<Vec<Piece<'_>>, TemplateError> {
    let mut pieces = Vec::new();
    let mut rest = template;
    let mut offset = 0;
    while let Some(start) = rest.find("{{") {
        if start > 0 {
            pieces.push(Piece::Text(&rest[..start]));
        }
        let after = &rest[start + 2..];
        let end = after.find("}}").ok_or(TemplateError::Unclosed(offset + start))?;
        let name = &after[..end];
        if !is_name(name) {
            return Err(TemplateError::Malformed(offset + start));
        }
        pieces.push(Piece::Var(name));
        let consumed = start + 2 + end + 2;
        rest = &rest[consumed..];
        offset += consumed;
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    Ok(pieces)
}

/// The distinct placeholder names of a template, in order of first use.
pub fn placeholders(template: &str) -> Result<Vec<&str>, TemplateError> {
    let mut names: Vec<&str> = Vec::new();
    for piece in parse(template)? {
        if let Piece::Var(name) = piece
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    Ok(names)
}

/// Substitutes every placeholder with its value. A placeholder that `vars` lacks is an error; a value that `vars`
/// has and the template does not use is ignored.
pub fn render_template(template: &str, vars: &PromptVars) -> Result<String, TemplateError> {
    let pieces = parse(template)?;
    let mut out = String::with_capacity(template.len());
    for piece in pieces {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Var(name) => out.push_str(vars.get(name).ok_or_else(|| TemplateError::Unknown(name.to_string()))?),
        }
    }
    Ok(out)
}

/// Lower snake case: `[a-z][a-z0-9_]*`.
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z')) && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
}

impl Prompts for Kit {
    /// Renders one prompt. A kit is validated when it is loaded, so every key has a template whose placeholders are
    /// fields of its variables; a key that does not match its variables is a programming error.
    fn render(&self, key: PromptKey, vars: &PromptVars) -> Rendered {
        assert_eq!(
            vars.key(),
            key,
            "prompt variables of {:?} rendered as {:?}",
            vars.key(),
            key
        );
        let path = self.prompt_path(key);
        let template = self
            .tree
            .get(&path)
            .and_then(|file| file.as_str())
            .unwrap_or_else(|| panic!("validated kit lacks the template {path}"));
        let text = render_template(template, vars).unwrap_or_else(|err| panic!("validated template {path}: {err}"));
        Rendered {
            text,
            kit_hash: self.hash.clone(),
        }
    }

    fn data(&self, path: &str) -> Option<&str> {
        self.tree.get(path).and_then(|file| file.as_str())
    }

    fn data_paths(&self, prefix: &str) -> Vec<&str> {
        self.tree.paths().filter(|path| path.starts_with(prefix)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kordlet_domain::prompts::{ImplementTaskVars, ReviewBriefVars};

    #[test]
    fn parse_splits_text_and_placeholders() {
        assert_eq!(
            parse("a {{idea}} b {{task}}").unwrap(),
            vec![
                Piece::Text("a "),
                Piece::Var("idea"),
                Piece::Text(" b "),
                Piece::Var("task")
            ]
        );
        assert_eq!(parse("").unwrap(), vec![]);
        assert_eq!(
            parse("{\"approved\":boolean}").unwrap(),
            vec![Piece::Text("{\"approved\":boolean}")]
        );
        assert_eq!(parse("x {{idea"), Err(TemplateError::Unclosed(2)));
        assert_eq!(parse("{{Idea}}"), Err(TemplateError::Malformed(0)));
        assert_eq!(parse("{{ idea }}"), Err(TemplateError::Malformed(0)));
        assert_eq!(parse("{{}}"), Err(TemplateError::Malformed(0)));
        assert_eq!(placeholders("{{a}}{{b}}{{a}}").unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn values_are_inserted_verbatim_and_never_expanded_again() {
        let vars = PromptVars::ImplementTask(ImplementTaskVars {
            task: "use {{idea}} and }} {{".into(),
        });
        assert_eq!(
            render_template("[{{task}}]", &vars).unwrap(),
            "[use {{idea}} and }} {{]"
        );
        assert_eq!(
            render_template("{{idea}}", &vars),
            Err(TemplateError::Unknown("idea".into()))
        );
    }

    #[test]
    fn unused_fields_name_real_fields() {
        for (key, field) in UNUSED_FIELDS {
            assert!(key.fields().contains(field), "{key:?} has no field {field}");
        }
        let vars = PromptVars::ReviewBrief(ReviewBriefVars {
            idea: "x".into(),
            ..Default::default()
        });
        assert_eq!(render_template("only {{idea}}", &vars).unwrap(), "only x");
    }
}
