//! Evidence of a fact (P6-01). This file is a frozen safety surface (`frozen.d/`).
//!
//! A fact is asserted only with evidence that exists and hashes to the recorded value: a locator (a journal event, a
//! file at a commit, a transcript span) and the SHA-256 of what it points at. The caller resolves a locator to its
//! bytes; nothing here reads the world.

/// One piece of evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceLink {
    pub locator: String,
    /// Hex SHA-256 of the bytes the locator points at.
    pub sha256: String,
}

/// Why evidence was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvidenceError {
    #[error("a fact needs evidence")]
    None,
    #[error("evidence {0} does not exist")]
    Missing(String),
    #[error("evidence {0} does not hash to the recorded value")]
    Mismatch(String),
}

/// Checks every link: it resolves, and its bytes hash to the recorded value.
pub fn verify(links: &[EvidenceLink], resolve: &dyn Fn(&str) -> Option<Vec<u8>>) -> Result<(), EvidenceError> {
    if links.is_empty() {
        return Err(EvidenceError::None);
    }
    for l in links {
        let bytes = resolve(&l.locator).ok_or_else(|| EvidenceError::Missing(l.locator.clone()))?;
        if kordlet_types::hash::sha256_hex(&bytes) != l.sha256 {
            return Err(EvidenceError::Mismatch(l.locator.clone()));
        }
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

    #[test]
    fn evidence_must_exist_and_match_its_hash() {
        let resolve = |l: &str| (l == "file:a@abc").then(|| b"content".to_vec());
        let good = EvidenceLink {
            locator: "file:a@abc".into(),
            sha256: kordlet_types::hash::sha256_hex(b"content"),
        };
        assert_eq!(verify(std::slice::from_ref(&good), &resolve), Ok(()));
        assert_eq!(verify(&[], &resolve), Err(EvidenceError::None));
        let missing = EvidenceLink {
            locator: "file:b@abc".into(),
            ..good.clone()
        };
        assert!(matches!(verify(&[missing], &resolve), Err(EvidenceError::Missing(_))));
        let wrong = EvidenceLink {
            sha256: "00".into(),
            ..good
        };
        assert!(matches!(verify(&[wrong], &resolve), Err(EvidenceError::Mismatch(_))));
    }
}
