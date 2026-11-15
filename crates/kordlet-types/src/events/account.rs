//! Events of the `account` family: the account pool and its quota ledger (`ARCHITECTURE.md` 4.5, P5-02). Flag
//! `QuotaDispatch`.
//!
//! Kinds, all version 1, on the stream `account:<id>`: `account.defined` (the account and its windows),
//! `account.window_read` (a reading of a window: utilisation, reset, source, confidence), `account.reserved` (an
//! attempt's reservation on a window), `account.trued_up` (the attempt ended: its reservation is replaced by what it
//! used). None is v1-visible.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{DecodeError, EventFamily};

/// The version of every `account` payload.
pub const ACCOUNT_VER: u32 = 1;

/// The share of every window of a subscription that Kordlet never spends, unless the owner sets another.
pub const SUBSCRIPTION_OWNER_RESERVE_PCT: f64 = 15.0;

/// The owner reserve an account gets when its definition names none: 15% on a subscription, nothing on a metered or
/// local account (the dollar caps bound those).
pub fn default_owner_reserve(cost_basis: &str) -> f64 {
    if cost_basis == "subscription" {
        SUBSCRIPTION_OWNER_RESERVE_PCT
    } else {
        0.0
    }
}

/// An account as the owner defined it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountDefined {
    pub account_id: String,
    /// The provider id (`claude-code`, `codex`, `anthropic-api`, ...).
    pub provider: String,
    /// v1's harness name of the provider's CLI, when it has one; how a step's harness finds its accounts.
    #[serde(default)]
    pub harness: Option<String>,
    /// `subscription`, `metered` or `local`.
    pub cost_basis: String,
    /// The share of every window Kordlet never spends (default 15 for subscriptions).
    pub owner_reserve_pct: f64,
    /// The windows it has (`five_hour`, `seven_day`, `rpm`, `tpm`, `credits`).
    pub windows: Vec<String>,
    /// The worker ids it is bound to (a subscription login lives on a machine).
    #[serde(default)]
    pub bindings: Vec<String>,
    /// The CLI versions whose concurrent-refresh check has passed; a binding on any other version runs at most 2
    /// sessions at once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refresh_checked: Vec<String>,
    /// Dollar caps of a metered account (`card`, `day`, `month`); a subscription has none and counts $0.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spend_caps: BTreeMap<String, f64>,
    /// The pseudonym (`acct-...`) the worker's observations carry for this account, which tells two accounts of one
    /// CLI on one machine apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
}

/// A reading of one window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowRead {
    pub account_id: String,
    pub window: String,
    /// Percent used, when known.
    #[serde(default)]
    pub utilization_pct: Option<f64>,
    /// Unix seconds, when known.
    #[serde(default)]
    pub reset_at: Option<i64>,
    /// `provider`, `headers`, `command`, `rejection`.
    pub source: String,
    /// When the source observed it, Unix seconds; a reading is applied once, and never over a newer one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<i64>,
}

/// An attempt's reservation on a window, in percent of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reserved {
    pub account_id: String,
    pub window: String,
    pub attempt: String,
    pub amount_pct: f64,
}

/// An attempt ended: its reservation is replaced by what it used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TruedUp {
    pub account_id: String,
    pub window: String,
    pub attempt: String,
    pub used_pct: f64,
}

/// Events of the `account` family.
#[derive(Debug, Clone, PartialEq)]
pub enum AccountEvent {
    Defined(Box<AccountDefined>),
    WindowRead(WindowRead),
    Reserved(Reserved),
    TruedUp(TruedUp),
}

const KINDS: &[(&str, u32)] = &[
    ("account.defined", ACCOUNT_VER),
    ("account.window_read", ACCOUNT_VER),
    ("account.reserved", ACCOUNT_VER),
    ("account.trued_up", ACCOUNT_VER),
];

impl EventFamily for AccountEvent {
    const KINDS: &'static [(&'static str, u32)] = KINDS;

    fn kind(&self) -> &'static str {
        match self {
            AccountEvent::Defined(_) => KINDS[0].0,
            AccountEvent::WindowRead(_) => KINDS[1].0,
            AccountEvent::Reserved(_) => KINDS[2].0,
            AccountEvent::TruedUp(_) => KINDS[3].0,
        }
    }

    fn ver(&self) -> u32 {
        ACCOUNT_VER
    }

    fn payload(&self) -> Value {
        let v = match self {
            AccountEvent::Defined(p) => serde_json::to_value(p),
            AccountEvent::WindowRead(p) => serde_json::to_value(p),
            AccountEvent::Reserved(p) => serde_json::to_value(p),
            AccountEvent::TruedUp(p) => serde_json::to_value(p),
        };
        v.unwrap_or(Value::Null)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        fn parse<T: serde::de::DeserializeOwned>(kind: &str, payload: &Value) -> Result<T, DecodeError> {
            T::deserialize(payload).map_err(|e| DecodeError::BadPayload {
                kind: kind.to_string(),
                reason: e.to_string(),
            })
        }
        Ok(match kind {
            "account.defined" => AccountEvent::Defined(Box::new(parse(kind, payload)?)),
            "account.window_read" => AccountEvent::WindowRead(parse(kind, payload)?),
            "account.reserved" => AccountEvent::Reserved(parse(kind, payload)?),
            "account.trued_up" => AccountEvent::TruedUp(parse(kind, payload)?),
            _ => return Err(DecodeError::UnknownKind(kind.to_string())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_events_round_trip_and_are_not_v1_visible() {
        let events = [
            AccountEvent::Defined(Box::new(AccountDefined {
                account_id: "personal-max".into(),
                provider: "claude-code".into(),
                harness: Some("claude".into()),
                cost_basis: "subscription".into(),
                owner_reserve_pct: 15.0,
                windows: vec!["five_hour".into(), "seven_day".into()],
                bindings: vec!["worker-1".into()],
                refresh_checked: vec!["2.1.0".into()],
                spend_caps: BTreeMap::new(),
                account_ref: None,
            })),
            AccountEvent::WindowRead(WindowRead {
                account_id: "personal-max".into(),
                window: "five_hour".into(),
                utilization_pct: Some(42.0),
                reset_at: Some(1_800_000_000),
                source: "provider".into(),
                observed_at: Some(1_799_990_000),
            }),
            AccountEvent::Reserved(Reserved {
                account_id: "personal-max".into(),
                window: "five_hour".into(),
                attempt: "s1:1".into(),
                amount_pct: 4.0,
            }),
            AccountEvent::TruedUp(TruedUp {
                account_id: "personal-max".into(),
                window: "five_hour".into(),
                attempt: "s1:1".into(),
                used_pct: 2.5,
            }),
        ];
        for event in events {
            assert_eq!(
                AccountEvent::decode(event.kind(), event.ver(), &event.payload()).unwrap(),
                event
            );
            assert!(!event.v1_visible());
        }
        // A payload written before the optional fields existed still reads, with them empty.
        let old = serde_json::json!({"account_id": "a", "provider": "codex", "cost_basis": "subscription",
            "owner_reserve_pct": 15.0, "windows": ["five_hour"]});
        let AccountEvent::Defined(a) = AccountEvent::decode("account.defined", 1, &old).unwrap() else {
            panic!("defined")
        };
        assert!(a.refresh_checked.is_empty() && a.spend_caps.is_empty() && a.account_ref.is_none());
        assert_eq!(default_owner_reserve("subscription"), 15.0);
        assert_eq!(default_owner_reserve("metered"), 0.0);
    }
}
