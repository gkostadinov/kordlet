//! Extraction (P6-03): the candidates a consolidation model proposes, each citing its evidence.
//!
//! The model (the cheapest capable one, on the background lane, through the API loop) answers
//! `{"candidates": [{"scope", "subject", "statement", "quote", "locator"}]}`. Each candidate must cite a locator
//! and quote the span of the source that supports it; [`super::check`] then opens the source and keeps only the
//! candidates whose quote is really there. A `memory.note` from a session is the same kind of input: it never becomes
//! a fact without a checked citation.

use serde_json::Value;

use crate::acl::Scope;

/// A proposed fact with its citation.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub scope: Scope,
    pub subject: String,
    pub statement: String,
    /// The span of the source that supports it, verbatim.
    pub quote: String,
    pub locator: String,
}

/// The candidates of a model's answer; one without a locator or a quote, or with an unknown scope, is dropped.
pub fn candidates(answer: &Value) -> Vec<Candidate> {
    answer
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let s = |k: &str| {
                c.get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            };
            Some(Candidate {
                scope: Scope::parse(s("scope")?)?,
                subject: s("subject")?.to_string(),
                statement: s("statement")?.to_string(),
                quote: s("quote")?.to_string(),
                locator: s("locator")?.to_string(),
            })
        })
        .collect()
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_candidate_needs_a_citation_and_a_known_scope() {
        let got = candidates(&json!({"candidates": [
            {"scope": "project:demo", "subject": "build", "statement": "uses xtask", "quote": "cargo xtask ci", "locator": "file:AGENTS.md@abc"},
            {"scope": "project:demo", "subject": "build", "statement": "uses make"},
            {"scope": "planet:mars", "subject": "x", "statement": "y", "quote": "q", "locator": "l"}
        ]}));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].quote, "cargo xtask ci");
    }
}
