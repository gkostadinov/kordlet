//! Trials of an experiment (`ARCHITECTURE.md` 3.3, 8.7, P8-07).
//!
//! A trial walks a fixed sequence of states; every transition names the receipt it produced and the hash of the
//! previous receipt, so a trial resumes from its last receipt and its history cannot be rewritten. A receipt id is
//! used once; a failed step's receipt is kept like any other. Paired OFF/ON designs are first-class: both arms must
//! have run the same binary before the pair concludes.

use serde_json::Value;

/// The trial states, in order. `restored` may follow `concluded`.
pub const STATES: &[&str] = &[
    "hypothesised",
    "patched",
    "reviewed",
    "built",
    "staged",
    "preflighted",
    "permitted",
    "quiesced",
    "deployed",
    "booted",
    "collected",
    "decoded",
    "analysed",
    "preserved",
    "concluded",
    "restored",
];

/// The classifications a concluded trial may carry.
pub const CLASSIFICATIONS: &[&str] = &[
    "progress",
    "qualified_negative",
    "rejected",
    "complete",
    "regression",
    "blocked",
];

/// Why a transition was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrialError {
    #[error("{from} cannot move to {to}")]
    Order { from: String, to: String },
    #[error("the previous receipt does not match the trial's last receipt")]
    Chain,
    #[error("receipt {0} is already recorded")]
    Reused(String),
    #[error("a concluded trial needs one of the classifications")]
    Classification,
    #[error("the two arms of the pair ran different binaries")]
    BinaryMismatch,
}

/// The state a transition must come from to reach `to`.
pub fn previous(to: &str) -> Option<&'static str> {
    let i = STATES.iter().position(|s| *s == to)?;
    i.checked_sub(1).map(|j| STATES[j])
}

/// Checks a transition of a trial document to `to` with receipt `receipt` chained on `prev_receipt`.
pub fn check_step(
    trial: &Value,
    to: &str,
    receipt: &str,
    prev_receipt: Option<&str>,
    classification: Option<&str>,
) -> Result<(), TrialError> {
    let state = trial.get("state").and_then(Value::as_str).unwrap_or("");
    let expected_from = previous(to);
    let ok_order = match (state, to) {
        ("", "hypothesised") => true,
        (from, _) => expected_from == Some(from),
    };
    if !ok_order {
        return Err(TrialError::Order {
            from: if state.is_empty() { "(new)".into() } else { state.into() },
            to: to.into(),
        });
    }
    let last = trial.get("last_receipt").and_then(Value::as_str);
    if last != prev_receipt {
        return Err(TrialError::Chain);
    }
    let used = trial
        .get("receipts")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|r| r.get("id").and_then(Value::as_str) == Some(receipt)));
    if used {
        return Err(TrialError::Reused(receipt.into()));
    }
    if to == "concluded" && !classification.is_some_and(|c| CLASSIFICATIONS.contains(&c)) {
        return Err(TrialError::Classification);
    }
    Ok(())
}

/// Whether the two arms of a pair ran the same binary (both known and equal).
pub fn same_binary(off: &Value, on: &Value) -> Result<(), TrialError> {
    let b = |t: &Value| t.get("binary_sha256").and_then(Value::as_str).map(str::to_string);
    match (b(off), b(on)) {
        (Some(x), Some(y)) if x == y && !x.is_empty() => Ok(()),
        _ => Err(TrialError::BinaryMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transitions_follow_the_sequence_and_chain_on_the_last_receipt() {
        let new = json!({});
        assert!(check_step(&new, "hypothesised", "r1", None, None).is_ok());
        assert!(matches!(
            check_step(&new, "patched", "r1", None, None),
            Err(TrialError::Order { .. })
        ));
        let t = json!({"state": "hypothesised", "last_receipt": "r1", "receipts": [{"id": "r1"}]});
        assert!(check_step(&t, "patched", "r2", Some("r1"), None).is_ok());
        assert_eq!(
            check_step(&t, "patched", "r2", Some("r0"), None),
            Err(TrialError::Chain)
        );
        assert_eq!(
            check_step(&t, "patched", "r1", Some("r1"), None),
            Err(TrialError::Reused("r1".into())),
            "no overwrite"
        );
        let a = json!({"state": "preserved", "last_receipt": "r14", "receipts": []});
        assert_eq!(
            check_step(&a, "concluded", "r15", Some("r14"), None),
            Err(TrialError::Classification)
        );
        assert!(check_step(&a, "concluded", "r15", Some("r14"), Some("qualified_negative")).is_ok());
        assert!(same_binary(&json!({"binary_sha256": "b"}), &json!({"binary_sha256": "b"})).is_ok());
        assert_eq!(
            same_binary(&json!({"binary_sha256": "b"}), &json!({})),
            Err(TrialError::BinaryMismatch)
        );
    }
}
