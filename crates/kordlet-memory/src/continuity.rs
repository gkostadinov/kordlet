//! Continuity (P6-03): preferences from the owner's words, and the checkpoint of a long campaign.
//!
//! An owner sentence that sets a rule ("always ...", "never ...", "from now on ...", "prefer ...") becomes an
//! unconfirmed preference carrying the verbatim quote, shown once for a one-tap confirm; it is not a fact until the
//! owner confirms it. [`checkpoint`] folds a campaign's receipts into pointers and open items, so a later session
//! starts from where the campaign is, not from its transcript.

use serde_json::Value;

/// A preference the owner may confirm.
#[derive(Debug, Clone, PartialEq)]
pub struct Preference {
    /// The owner's words, verbatim.
    pub quote: String,
    pub confirmed: bool,
}

/// The rule-setting sentences of an owner message, as unconfirmed preferences.
pub fn preferences(owner_text: &str) -> Vec<Preference> {
    let markers = ["always ", "never ", "from now on", "prefer ", "do not ", "don't "];
    owner_text
        .split(['.', '!', '\n'])
        .map(str::trim)
        .filter(|s| {
            let l = s.to_lowercase();
            s.len() >= 8 && markers.iter().any(|m| l.starts_with(m) || l.contains(&format!(" {m}")))
        })
        .map(|s| Preference {
            quote: s.to_string(),
            confirmed: false,
        })
        .collect()
}

/// Where a campaign is.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Checkpoint {
    /// Pointers to what was done: `kind:id` of each receipt.
    pub pointers: Vec<String>,
    /// What is still open.
    pub open_items: Vec<String>,
}

/// Folds receipts (`{"kind", "id", "status"}`) into a checkpoint: done receipts become pointers, open ones open items.
pub fn checkpoint(receipts: &[Value]) -> Checkpoint {
    let mut c = Checkpoint::default();
    for r in receipts {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
        let key = format!("{}:{}", s("kind"), s("id"));
        if matches!(s("status"), "done" | "landed" | "confirmed") {
            c.pointers.push(key);
        } else {
            c.open_items.push(key);
        }
    }
    c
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
    fn an_owner_rule_becomes_an_unconfirmed_preference_with_its_quote() {
        let p = preferences("Thanks. From now on, run the tests before pushing. The export looks fine.");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].quote, "From now on, run the tests before pushing");
        assert!(!p[0].confirmed);
        assert!(preferences("The export looks fine.").is_empty());
    }

    #[test]
    fn a_checkpoint_keeps_pointers_and_open_items() {
        let c = checkpoint(&[
            json!({"kind": "card", "id": "c1", "status": "landed"}),
            json!({"kind": "card", "id": "c2", "status": "running"}),
        ]);
        assert_eq!(c.pointers, ["card:c1"]);
        assert_eq!(c.open_items, ["card:c2"]);
    }
}
