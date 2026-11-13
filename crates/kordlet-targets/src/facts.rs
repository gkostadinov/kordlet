//! Facts observed about a target (`ARCHITECTURE.md` 8.2, P8-05).
//!
//! A fact set carries when it was read, how long it is good for, and the boot id of the target it was read under.
//! A stale fact set (past its time to live, or read under another boot) forces re-observation before any tier 2 or
//! higher effect ([`Facts::usable_for`]). `Expect` rules, data and not code, say which observation proves an effect
//! ([`Expect::holds`]); a preservation snapshot of the protected children is compared before and after every tier 2
//! and tier 3 effect ([`preserved`]).

use std::collections::BTreeMap;

/// What was observed about a target.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Facts {
    pub values: BTreeMap<String, String>,
    /// When they were read, microseconds.
    pub read_at_us: i64,
    pub ttl_s: i64,
    /// The target's boot id when they were read.
    pub boot_id: String,
}

impl Facts {
    /// Whether these facts may be relied on for an effect of `tier` (0 to 4) at `now_us` on a target now running
    /// `boot_id`: tier 0 and 1 always; tier 2 and up only when fresh and read under the same boot.
    pub fn usable_for(&self, tier: u8, now_us: i64, boot_id: &str) -> bool {
        if tier < 2 {
            return true;
        }
        let age = now_us.saturating_sub(self.read_at_us);
        let fresh = age >= 0 && age <= self.ttl_s.max(0).saturating_mul(1_000_000);
        fresh && !self.boot_id.is_empty() && self.boot_id == boot_id
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
}

/// An observation that proves an effect: the fact `key` equals `equals` (or merely exists when `equals` is `None`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Expect {
    pub key: String,
    pub equals: Option<String>,
}

impl Expect {
    pub fn holds(&self, facts: &Facts) -> bool {
        match (&self.equals, facts.get(&self.key)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(want), Some(got)) => want == got,
        }
    }
}

/// The facts of protected children, by name (`protected:<child>` keys).
pub fn protected(facts: &Facts) -> BTreeMap<&str, &str> {
    facts
        .values
        .iter()
        .filter_map(|(k, v)| k.strip_prefix("protected:").map(|c| (c, v.as_str())))
        .collect()
}

/// The protected children whose observed value changed between `before` and `after` (including one that vanished
/// or appeared): empty means preserved.
pub fn preserved<'a>(before: &'a Facts, after: &'a Facts) -> Vec<&'a str> {
    let (b, a) = (protected(before), protected(after));
    let mut changed: Vec<&str> = b
        .iter()
        .filter(|(k, v)| a.get(*k) != Some(*v))
        .map(|(k, _)| *k)
        .chain(a.keys().filter(|k| !b.contains_key(*k)).copied())
        .collect();
    changed.sort();
    changed.dedup();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(pairs: &[(&str, &str)], read_at_us: i64, boot: &str) -> Facts {
        Facts {
            values: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            read_at_us,
            ttl_s: 60,
            boot_id: boot.into(),
        }
    }

    #[test]
    fn stale_or_rebooted_facts_cannot_carry_a_tier_2_effect() {
        let f = facts(&[("service:app", "active")], 0, "b1");
        assert!(f.usable_for(2, 30_000_000, "b1"));
        assert!(!f.usable_for(2, 61_000_000, "b1"), "stale");
        assert!(!f.usable_for(3, 1, "b2"), "another boot");
        assert!(f.usable_for(1, 999_000_000, "b2"), "tier 1 needs no fresh facts");
        assert!(
            Expect {
                key: "service:app".into(),
                equals: Some("active".into())
            }
            .holds(&f)
        );
        assert!(
            !Expect {
                key: "service:db".into(),
                equals: None
            }
            .holds(&f)
        );
    }

    #[test]
    fn a_changed_protected_child_is_named() {
        let before = facts(&[("protected:vm/101", "running:abc"), ("protected:etc", "h1")], 0, "b");
        let same = facts(&[("protected:vm/101", "running:abc"), ("protected:etc", "h1")], 1, "b");
        assert!(preserved(&before, &same).is_empty());
        let changed = facts(&[("protected:vm/101", "stopped:abc"), ("protected:new", "x")], 1, "b");
        assert_eq!(preserved(&before, &changed), ["etc", "new", "vm/101"]);
    }
}
