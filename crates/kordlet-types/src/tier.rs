//! Approval tiers. A frozen safety surface: the rules each tier carries are fixed here, and
//! which operation falls into which tier is policy data read by the domain.
//!
//! | Tier | Class | Rule |
//! |---|---|---|
//! | T0 | Observe | automatic, journaled |
//! | T1 | Reversible, inside the envelope or an owned scratch area | automatic, journaled |
//! | T2 | External side effect, bounded or reversible | automatic under enrollment policy or a standing grant; otherwise one tap |
//! | T3 | Host, hardware, production | approved per action, bound to the payload hash, fresh passkey assertion, single use |
//! | T4 | Human only | never executed by Kordlet; a human-action item |

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Approval tier of an operation, from read-only to host, hardware or production.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Tier {
    T0,
    T1,
    T2,
    T3,
    T4,
}

impl Tier {
    /// Every tier, lowest first.
    pub const ALL: [Tier; 5] = [Tier::T0, Tier::T1, Tier::T2, Tier::T3, Tier::T4];

    /// The name: `T0` to `T4`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Tier::T0 => "T0",
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
            Tier::T4 => "T4",
        }
    }

    /// The class the tier stands for.
    pub const fn class(self) -> &'static str {
        match self {
            Tier::T0 => "observe",
            Tier::T1 => "reversible",
            Tier::T2 => "external",
            Tier::T3 => "host_hardware_production",
            Tier::T4 => "human_only",
        }
    }

    /// Runs without anyone's approval (T0 and T1); still journaled.
    pub const fn automatic(self) -> bool {
        matches!(self, Tier::T0 | Tier::T1)
    }

    /// A standing grant may cover it. Grants have a ceiling of T2 and never cover T3 or T4.
    pub const fn grant_may_cover(self) -> bool {
        matches!(self, Tier::T0 | Tier::T1 | Tier::T2)
    }

    /// Needs an approval of this one action, bound to its payload hash, with a fresh passkey assertion (T3).
    pub const fn per_action_approval(self) -> bool {
        matches!(self, Tier::T3)
    }

    /// Never executed by Kordlet: it becomes a human-action item (T4).
    pub const fn human_only(self) -> bool {
        matches!(self, Tier::T4)
    }

    /// A permit for this tier requires the custody store to be isolated (T2 and above).
    pub const fn permit_needs_isolated_custody(self) -> bool {
        matches!(self, Tier::T2 | Tier::T3 | Tier::T4)
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Text that is not a tier name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown tier {0:?}; expected T0 to T4")]
pub struct UnknownTier(pub String);

impl FromStr for Tier {
    type Err = UnknownTier;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Tier::ALL
            .into_iter()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| UnknownTier(s.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_and_names() {
        assert!(Tier::T0 < Tier::T1 && Tier::T1 < Tier::T2 && Tier::T2 < Tier::T3 && Tier::T3 < Tier::T4);
        for t in Tier::ALL {
            assert_eq!(t.as_str().parse::<Tier>(), Ok(t));
            assert_eq!(serde_json::to_value(t).unwrap(), t.as_str());
        }
        // One parsing rule for text and serde: the exact names only.
        assert!("t3".parse::<Tier>().is_err());
        assert!(serde_json::from_value::<Tier>(serde_json::json!("t3")).is_err());
        assert!("T5".parse::<Tier>().is_err());
    }

    /// The rules of every tier, pinned.
    #[test]
    fn rules_are_frozen() {
        let table: Vec<(Tier, bool, bool, bool, bool, bool)> = Tier::ALL
            .into_iter()
            .map(|t| {
                (
                    t,
                    t.automatic(),
                    t.grant_may_cover(),
                    t.per_action_approval(),
                    t.human_only(),
                    t.permit_needs_isolated_custody(),
                )
            })
            .collect();
        assert_eq!(
            table,
            [
                (Tier::T0, true, true, false, false, false),
                (Tier::T1, true, true, false, false, false),
                (Tier::T2, false, true, false, false, true),
                (Tier::T3, false, false, true, false, true),
                (Tier::T4, false, false, false, true, true),
            ]
        );
    }
}
