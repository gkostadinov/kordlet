//! Rollback (`ARCHITECTURE.md` 7.8, P7-07). This file is a frozen safety surface.
//!
//! The champion of a scope is a pointer. A critical violation rolls it back at once; a monitor trip rolls it back
//! automatically; either way the pointer moves back in one journaled event that says why in plain words.

use std::collections::BTreeMap;

/// The champion pointers, with each scope's history.
#[derive(Debug, Default, Clone)]
pub struct Pointers {
    current: BTreeMap<String, String>,
    history: BTreeMap<String, Vec<String>>,
}

/// One pointer move, as it is journaled.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerMoved {
    pub scope: String,
    pub from: String,
    pub to: String,
    /// Plain words: "rolled back because first-pass test failures rose after 12 cards".
    pub cause: String,
}

impl Pointers {
    pub fn champion(&self, scope: &str) -> Option<&str> {
        self.current.get(scope).map(String::as_str)
    }

    /// Promotes `kit` in `scope`.
    pub fn promote(&mut self, scope: &str, kit: &str) {
        if let Some(old) = self.current.insert(scope.to_string(), kit.to_string()) {
            self.history.entry(scope.to_string()).or_default().push(old);
        }
    }

    /// Moves the pointer back to the previous champion; answers the move to journal.
    pub fn rollback(&mut self, scope: &str, cause: &str) -> Option<PointerMoved> {
        let previous = self.history.get_mut(scope)?.pop()?;
        let from = self.current.insert(scope.to_string(), previous.clone())?;
        Some(PointerMoved {
            scope: scope.to_string(),
            from,
            to: previous,
            cause: cause.to_string(),
        })
    }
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
    fn a_rollback_is_one_move_back_with_its_cause() {
        let mut p = Pointers::default();
        p.promote("demo", "k1");
        p.promote("demo", "k2");
        let m = p
            .rollback("demo", "first-pass test failures rose after 12 cards")
            .unwrap();
        assert_eq!((m.from.as_str(), m.to.as_str()), ("k2", "k1"));
        assert_eq!(p.champion("demo"), Some("k1"));
        assert!(p.rollback("demo", "again").is_none(), "nothing older");
    }
}
