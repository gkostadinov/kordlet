//! Rendering prompts from kit templates.
//!
//! A template is text with `{{name}}` placeholders and no other syntax: no conditionals, loops, filters or escapes.
//! Every budget, clip, conditional section and joined list of v1's prompt builders is computed by the domain package
//! that owns the prompt and arrives as finished text in the key's `PromptVars`. Values are inserted verbatim and never
//! scanned again, so a value that contains `{{name}}` stays literal text.
//!
//! One contract note for the domain: v1's evidence answer ends `...\nController evidence:\n<evidence>\nConversation:\n
//! <recent messages as JSON>\nQuestion:\n<question>` (`swarmhub/controller.py:2861-2879`). `EvidenceAnswerVars` has no
//! conversation field, so the package that builds it (P1-09) puts `\nConversation:\n<json>` at the end of `facts`;
//! the integration test `the_answer_prompt_carries_v1s_conversation_at_the_end_of_facts` pins that frame.

use kordlet_domain::{PromptKey, PromptVars, Prompts, Rendered};

use crate::format::Kit;

// The parser and the exempt fields decide what the frozen validator accepts, so they live in `validate.rs`.
pub use crate::validate::{Piece, TemplateError, UNUSED_FIELDS, parse, placeholders};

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
