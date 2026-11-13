//! The evidence check of consolidation (P6-03): open each cited source and keep a candidate only when its quoted span
//! is really there. The kept candidate's evidence is the source's hash, so the store can verify it again later.

use super::extract::Candidate;
use crate::evidence::EvidenceLink;

/// A candidate whose citation checked out, with its evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub candidate: Candidate,
    pub evidence: EvidenceLink,
}

/// Keeps the candidates whose quote exists in the source their locator resolves to.
pub fn check(candidates: Vec<Candidate>, resolve: &dyn Fn(&str) -> Option<Vec<u8>>) -> (Vec<Checked>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0;
    for c in candidates {
        let Some(bytes) = resolve(&c.locator) else {
            dropped += 1;
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        if c.quote.is_empty() || !text.contains(c.quote.as_str()) {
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
            vec![
                cand("cargo xtask ci", "file:a"),
                cand("npm test", "file:a"),
                cand("x", "file:missing"),
            ],
            &resolve,
        );
        assert_eq!((kept.len(), dropped), (1, 2));
        assert_eq!(
            kept[0].evidence.sha256,
            kordlet_types::hash::sha256_hex(b"run cargo xtask ci before a push")
        );
    }
}
