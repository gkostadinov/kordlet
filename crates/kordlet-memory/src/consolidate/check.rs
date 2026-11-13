//! The evidence check of consolidation (P6-03): open each cited source and keep a candidate only when its quoted span
//! is really there and long enough to mean something ([`MIN_QUOTE_WORDS`] words, [`MIN_QUOTE_CHARS`] characters),
//! and only when the consolidating principal may write the candidate's scope (a session writes only its own scopes,
//! never another project's). The kept candidate's evidence is the source's hash, so the store can verify it again later.

use super::extract::Candidate;
use crate::acl::{Principal, Scope};
use crate::evidence::EvidenceLink;

/// The fewest words a quote holds.
pub const MIN_QUOTE_WORDS: usize = 3;
/// The fewest characters a quote holds.
pub const MIN_QUOTE_CHARS: usize = 12;

/// Whether `writer` may write memory of `scope`: the owner anywhere, a session only in its own non-global scopes.
pub fn may_write(writer: &Principal, scope: &Scope) -> bool {
    match writer {
        Principal::Owner => true,
        Principal::Session {
            project,
            machine,
            target,
            task,
            ..
        } => match scope {
            Scope::Global => false,
            Scope::Project(p) => p == project,
            Scope::Machine(m) => m == machine,
            Scope::Target(t) => t == target,
            Scope::Task(t) => t == task,
        },
    }
}

/// A candidate whose citation checked out, with its evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub candidate: Candidate,
    pub evidence: EvidenceLink,
}

/// Keeps the candidates `writer` may write whose quote exists in the source their locator resolves to.
pub fn check(
    writer: &Principal,
    candidates: Vec<Candidate>,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> (Vec<Checked>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0;
    for c in candidates {
        let quote = c.quote.trim();
        if !may_write(writer, &c.scope)
            || quote.split_whitespace().count() < MIN_QUOTE_WORDS
            || quote.chars().count() < MIN_QUOTE_CHARS
        {
            dropped += 1;
            continue;
        }
        let Some(bytes) = resolve(&c.locator) else {
            dropped += 1;
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        if !text.contains(quote) {
            dropped += 1;
            continue;
        }
        kept.push(Checked {
            evidence: EvidenceLink {
                locator: c.locator.clone(),
                sha256: kordlet_types::hash::sha256_hex(&bytes),
            },
            candidate: c,
        });
    }
    (kept, dropped)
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
    use crate::acl::Scope;

    fn cand(quote: &str, locator: &str) -> Candidate {
        Candidate {
            scope: Scope::Global,
            subject: "s".into(),
            statement: "x".into(),
            quote: quote.into(),
            locator: locator.into(),
        }
    }

    #[test]
    fn a_candidate_whose_quoted_evidence_does_not_exist_is_dropped() {
        let resolve = |l: &str| (l == "file:a").then(|| b"run cargo xtask ci before a push".to_vec());
        let (kept, dropped) = check(
            &Principal::Owner,
            vec![
                cand("cargo xtask ci", "file:a"),
                cand("npm test now", "file:a"),
                cand("cargo xtask ci before", "file:missing"),
                cand("ci", "file:a"),
            ],
            &resolve,
        );
        assert_eq!((kept.len(), dropped), (1, 3), "a one-word quote is not evidence");
        let session = Principal::Session {
            project: "demo".into(),
            machine: "mac".into(),
            target: "demo#main".into(),
            task: "card-1".into(),
            grants: vec![],
        };
        let (by_session, _) = check(&session, vec![cand("cargo xtask ci", "file:a")], &resolve);
        assert!(by_session.is_empty(), "a session does not write global memory");
        assert_eq!(
            kept[0].evidence.sha256,
            kordlet_types::hash::sha256_hex(b"run cargo xtask ci before a push")
        );
    }
}
