//! The evidence check of consolidation (P6-03): open each cited source and keep a candidate only when the source
//! still hashes to the value recorded when consolidation read it, its quoted span is really there and long enough to
//! mean something ([`MIN_QUOTE_WORDS`] words, [`MIN_QUOTE_CHARS`] to [`MAX_QUOTE_CHARS`] characters), and only when
//! the consolidating principal may write the candidate's scope (a session writes only its own scopes, never another
//! project's). The kept candidate's evidence is the source's hash, so the store can verify it again later.
//!
//! Two more rules keep origin text out of memory: a session's note (`note:` locator) is never a source, and a
//! statement or an added step that copies [`ECHO_CHARS`] or more characters of the source from outside the quoted
//! span is dropped, so a delta never carries more of its origin than the quote.

use super::extract::{Candidate, ProcedureCandidate};
use crate::acl::{Principal, Scope};
use crate::evidence::EvidenceLink;

/// The fewest words a quote holds.
pub const MIN_QUOTE_WORDS: usize = 3;
/// The fewest characters a quote holds.
pub const MIN_QUOTE_CHARS: usize = 12;
/// The most characters a quote holds (v1's quote guard, `worker.py:370-385`).
pub const MAX_QUOTE_CHARS: usize = 240;
/// The shortest run of source text outside the quote that a statement may not copy.
pub const ECHO_CHARS: usize = 32;
/// The locator prefix of a session's note: an input to consolidation, never evidence.
pub const NOTE_LOCATOR: &str = "note:";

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

/// Whether `text` copies [`ECHO_CHARS`] or more consecutive characters of `source` from outside every occurrence of
/// `quote`.
pub fn copies_beyond_quote(text: &str, source: &str, quote: &str) -> bool {
    let rest = if quote.is_empty() {
        source.to_string()
    } else {
        source.replace(quote, "\u{0}")
    };
    let chars: Vec<char> = text.chars().collect();
    chars.len() >= ECHO_CHARS
        && chars
            .windows(ECHO_CHARS)
            .any(|w| rest.contains(&w.iter().collect::<String>()))
}

/// A candidate whose citation checked out, with its evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub candidate: Candidate,
    pub evidence: EvidenceLink,
}

/// A procedure delta whose citation checked out, with its evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedProcedure {
    pub candidate: ProcedureCandidate,
    pub evidence: EvidenceLink,
}

/// The source text of a citation that checks out: `writer` may write `scope`, the locator is not a note, the
/// source resolves, hashes to `recorded` and holds the quote.
fn cited(
    writer: &Principal,
    scope: &Scope,
    quote: &str,
    locator: &str,
    recorded: Option<&str>,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Option<(String, EvidenceLink)> {
    let quote = quote.trim();
    let n = quote.chars().count();
    if !may_write(writer, scope)
        || locator.starts_with(NOTE_LOCATOR)
        || quote.split_whitespace().count() < MIN_QUOTE_WORDS
        || !(MIN_QUOTE_CHARS..=MAX_QUOTE_CHARS).contains(&n)
    {
        return None;
    }
    let recorded = recorded?;
    let bytes = resolve(locator)?;
    let sha256 = kordlet_types::hash::sha256_hex(&bytes);
    if sha256 != recorded {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !text.contains(quote) {
        return None;
    }
    Some((
        text,
        EvidenceLink {
            locator: locator.to_string(),
            sha256,
        },
    ))
}

/// Keeps the candidates `writer` may write whose quote exists in the source their locator resolves to, and which
/// carry no more of the source than the quote; answers them and how many were dropped.
pub fn check(
    writer: &Principal,
    candidates: Vec<Candidate>,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> (Vec<Checked>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0;
    for c in candidates {
        let quote = c.quote.trim().to_string();
        match cited(writer, &c.scope, &quote, &c.locator, c.sha256.as_deref(), resolve) {
            Some((text, evidence))
                if !copies_beyond_quote(&c.statement, &text, &quote)
                    && !copies_beyond_quote(&c.subject, &text, &quote) =>
            {
                kept.push(Checked {
                    candidate: Candidate { quote, ..c },
                    evidence,
                });
            }
            _ => dropped += 1,
        }
    }
    (kept, dropped)
}

/// [`check`] for procedure deltas: the citation must check out and no added step may copy the source beyond the
/// quote.
pub fn check_procedures(
    writer: &Principal,
    candidates: Vec<ProcedureCandidate>,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> (Vec<CheckedProcedure>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0;
    for c in candidates {
        let quote = c.quote.trim().to_string();
        match cited(writer, &c.scope, &quote, &c.locator, c.sha256.as_deref(), resolve) {
            Some((text, evidence)) if !c.add.iter().any(|s| copies_beyond_quote(s, &text, &quote)) => {
                kept.push(CheckedProcedure { candidate: c, evidence });
            }
            _ => dropped += 1,
        }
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

    const SOURCE: &[u8] = b"run cargo xtask ci before a push";

    fn cand(quote: &str, locator: &str) -> Candidate {
        Candidate {
            scope: Scope::Global,
            subject: "s".into(),
            statement: "x".into(),
            quote: quote.into(),
            locator: locator.into(),
            sha256: Some(kordlet_types::hash::sha256_hex(SOURCE)),
            retracts: false,
        }
    }

    #[test]
    fn a_candidate_whose_quoted_evidence_does_not_exist_is_dropped() {
        let resolve = |l: &str| (l == "file:a" || l == "note:N-1").then(|| SOURCE.to_vec());
        let unrecorded = Candidate {
            sha256: None,
            ..cand("cargo xtask ci", "file:a")
        };
        let stale = Candidate {
            sha256: Some(kordlet_types::hash::sha256_hex(b"what it said before")),
            ..cand("cargo xtask ci", "file:a")
        };
        let (kept, dropped) = check(
            &Principal::Owner,
            vec![
                cand("cargo xtask ci", "file:a"),
                cand("npm test now", "file:a"),
                cand("cargo xtask ci before", "file:missing"),
                cand("ci", "file:a"),
                unrecorded,
                stale,
                cand("cargo xtask ci", "note:N-1"),
            ],
            &resolve,
        );
        assert_eq!(
            (kept.len(), dropped),
            (1, 6),
            "a one-word quote, an unrecorded or changed source and a note are not evidence"
        );
        let session = Principal::Session {
            project: "demo".into(),
            machine: "mac".into(),
            target: "demo#main".into(),
            task: "card-1".into(),
            grants: vec![],
        };
        let (by_session, _) = check(&session, vec![cand("cargo xtask ci", "file:a")], &resolve);
        assert!(by_session.is_empty(), "a session does not write global memory");
        assert_eq!(kept[0].evidence.sha256, kordlet_types::hash::sha256_hex(SOURCE));
    }

    #[test]
    fn origin_text_never_appears_in_a_delta_beyond_the_quoted_span() {
        let origin = "The deploy key lives in the vault under ops/deploy. Run cargo xtask ci before every push. \
                      Private customer list: alice, bob and carol at the north office.";
        let resolve = |_: &str| Some(origin.as_bytes().to_vec());
        let hash = kordlet_types::hash::sha256_hex(origin.as_bytes());
        let with = |statement: &str| Candidate {
            scope: Scope::Global,
            subject: "build".into(),
            statement: statement.into(),
            quote: "Run cargo xtask ci before every push".into(),
            locator: "message:m1".into(),
            sha256: Some(hash.clone()),
            retracts: false,
        };
        let (kept, dropped) = check(
            &Principal::Owner,
            vec![
                with("CI runs through xtask before pushes"),
                with("Run cargo xtask ci before every push (quoted span)"),
                with("CI first; Private customer list: alice, bob and carol at the north office"),
            ],
            &resolve,
        );
        assert_eq!((kept.len(), dropped), (2, 1));
        for k in &kept {
            assert!(!copies_beyond_quote(&k.candidate.statement, origin, &k.candidate.quote));
            assert!(!k.candidate.statement.contains("customer"));
        }
        let long = "word ".repeat(60);
        assert!(cited(&Principal::Owner, &Scope::Global, &long, "l", Some("h"), &resolve).is_none());
        let step = ProcedureCandidate {
            scope: Scope::Global,
            title: "Release".into(),
            add: vec!["Private customer list: alice, bob and carol at the north office".into()],
            remove: vec![],
            quote: "Run cargo xtask ci before every push".into(),
            locator: "message:m1".into(),
            sha256: Some(hash.clone()),
        };
        assert_eq!(check_procedures(&Principal::Owner, vec![step], &resolve).1, 1);
    }
}
