//! Tiers and effect classification (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface (F1).
//!
//! [`classify`] decides an effect's tier from declared data only: the effect type's class in
//! `policy/effect_classes.toml`, and for exec effects (`ssh.exec`, `host.exec`) the target profile's argv prefixes.
//! A read-only prefix is T0, but only when every argument after it is a plain word (letters, digits, `.`, `_`, `-`;
//! no path, no flag); a declared mutating prefix gets the profile's mutating tier; where both match, the higher wins.
//! Every argument must use a safe character set; anything else, and any effect type nobody declared, gets the
//! target's highest tier. Nothing a model writes changes a tier.

use std::collections::BTreeMap;

/// A tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub enum Tier {
    T0,
    T1,
    T2,
    T3,
    T4,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::T0 => "T0",
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
            Tier::T4 => "T4",
        }
    }

    pub fn parse(text: &str) -> Option<Tier> {
        [Tier::T0, Tier::T1, Tier::T2, Tier::T3, Tier::T4]
            .into_iter()
            .find(|t| t.as_str() == text)
    }
}

/// The declared classes, compiled in from `policy/effect_classes.toml`.
pub const EFFECT_CLASSES: &str = include_str!("../../../policy/effect_classes.toml");

/// The effect classes.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectClasses {
    pub classes: BTreeMap<String, Tier>,
    pub exec: Vec<String>,
    /// Per effect type, the expect rules that prove it when its answer was lost (`[read_back]`), as templates whose
    /// `{name}` is the effect's text parameter of that name.
    pub read_back: BTreeMap<String, Vec<ReadBackRule>>,
}

/// A read-back rule template: the fact `key` equals `equals`, each with `{name}` placeholders.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadBackRule {
    pub key: String,
    #[serde(default)]
    pub equals: Option<String>,
}

/// `template` with each `{name}` replaced by the text parameter `name` of `params` (a string, or a whole number); `None`
/// when a placeholder names a parameter that is absent or not such a value, or a brace is unmatched.
fn fill(template: &str, params: &serde_json::Value) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let close = rest[open..].find('}')? + open;
        let name = &rest[open + 1..close];
        let value = match params.get(name)? {
            serde_json::Value::String(s) if !s.is_empty() => s.clone(),
            serde_json::Value::Number(n) if n.is_u64() || n.is_i64() => n.to_string(),
            _ => return None,
        };
        out.push_str(&value);
        rest = &rest[close + 1..];
    }
    if rest.contains('}') {
        return None;
    }
    out.push_str(rest);
    Some(out)
}

impl EffectClasses {
    /// Parses a classes file; an unknown tier name refuses the file.
    pub fn parse(text: &str) -> Result<EffectClasses, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            classes: BTreeMap<String, String>,
            #[serde(default)]
            exec: Vec<String>,
            #[serde(default)]
            read_back: BTreeMap<String, Vec<ReadBackRule>>,
        }
        let raw: Raw = toml::from_str(text).map_err(|e| e.message().to_string())?;
        let mut classes = BTreeMap::new();
        for (k, v) in raw.classes {
            classes.insert(k, Tier::parse(&v).ok_or_else(|| format!("unknown tier {v:?}"))?);
        }
        Ok(EffectClasses {
            classes,
            exec: raw.exec,
            read_back: raw.read_back,
        })
    }

    /// The expect rules (`{key, equals}`) that prove an effect of `effect_type` with `params` when its answer was
    /// lost, from its `[read_back]` templates; `None` when the type has none or the parameters do not fill them.
    pub fn read_back(&self, effect_type: &str, params: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
        self.read_back
            .get(effect_type)?
            .iter()
            .map(|r| {
                let key = fill(&r.key, params)?;
                let equals = match &r.equals {
                    Some(e) => serde_json::Value::String(fill(e, params)?),
                    None => serde_json::Value::Null,
                };
                Some(serde_json::json!({"key": key, "equals": equals}))
            })
            .collect()
    }

    /// The compiled-in classes.
    pub fn builtin() -> EffectClasses {
        EffectClasses::parse(EFFECT_CLASSES).unwrap_or(EffectClasses {
            classes: BTreeMap::new(),
            exec: Vec::new(),
            read_back: BTreeMap::new(),
        })
    }
}

/// What a target profile declares about tiers.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetProfile {
    /// Argv prefixes that only observe: tier 0.
    pub read_only: Vec<Vec<String>>,
    /// Argv prefixes that mutate: the profile's mutating tier.
    pub mutating: Vec<Vec<String>>,
    pub mutating_tier: Tier,
    /// The tier of anything the profile does not declare (and of every undeclared effect type).
    pub highest: Tier,
}

/// One effect to classify.
#[derive(Debug, Clone, PartialEq)]
pub struct Effect {
    pub effect_type: String,
    pub argv: Vec<String>,
}

/// Whether `argv` is one of `prefixes` followed by plain words only: no flag, no path, no other host. The custody
/// process's SSH driver (`kordlet_targets::ssh::SshProfile::tier_of`) applies the same rule to both lists, so the
/// controller and the custody process rate an argv alike.
fn declared(argv: &[String], prefixes: &[Vec<String>]) -> bool {
    prefixes.iter().any(|p| {
        !p.is_empty()
            && argv.len() >= p.len()
            && argv[..p.len()] == p[..]
            && argv[p.len()..].iter().all(|a| {
                a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    && !a.starts_with('-')
            })
    })
}

/// The tier of `effect` on a target with `profile`. An exec effect's argv is rated exactly as the custody process's
/// SSH driver rates it: a declared mutating prefix followed by plain words is the profile's mutating tier (at least
/// T1, at most its highest), a declared read-only one T0, anything else (a flag or a path after a prefix included)
/// the highest.
pub fn classify(effect: &Effect, profile: &TargetProfile, classes: &EffectClasses) -> Tier {
    if classes.exec.contains(&effect.effect_type) {
        // Only a safe character set: a quote, a shell metacharacter, a space or a control character means the argv may
        // not be what it looks like once it reaches the remote shell.
        let safe = |a: &String| {
            !a.is_empty()
                && a.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '=' | ',' | '@' | '+' | '-')
                })
        };
        if effect.argv.is_empty() || !effect.argv.iter().all(safe) {
            return profile.highest;
        }
        let read_only = declared(&effect.argv, &profile.read_only);
        let mutating = declared(&effect.argv, &profile.mutating);
        return match (read_only, mutating) {
            (_, true) => profile.mutating_tier.max(Tier::T1).min(profile.highest),
            (true, false) => Tier::T0,
            (false, false) => profile.highest,
        };
    }
    match classes.classes.get(&effect.effect_type) {
        // A declared class never lowers below what it says; T4 stays T4 whatever the target.
        Some(t) => *t,
        None => profile.highest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn profile() -> TargetProfile {
        TargetProfile {
            read_only: vec![v(&["systemctl", "status"]), v(&["cat", "/etc/hostname"])],
            mutating: vec![v(&["systemctl", "restart", "app"])],
            mutating_tier: Tier::T2,
            highest: Tier::T3,
        }
    }

    #[test]
    fn tiers_come_from_declared_classes_and_prefixes_and_the_unknown_is_highest() {
        let c = EffectClasses::builtin();
        let exec = |argv: &[&str]| Effect {
            effect_type: "ssh.exec".into(),
            argv: v(argv),
        };
        assert_eq!(
            classify(&exec(&["systemctl", "status", "app"]), &profile(), &c),
            Tier::T0
        );
        assert_eq!(
            classify(&exec(&["systemctl", "restart", "app"]), &profile(), &c),
            Tier::T2
        );
        assert_eq!(
            classify(&exec(&["rm", "-rf", "/"]), &profile(), &c),
            Tier::T3,
            "an unknown command"
        );
        assert_eq!(
            classify(&exec(&["systemctl", "status", "x;reboot"]), &profile(), &c),
            Tier::T3
        );
        assert_eq!(classify(&exec(&[]), &profile(), &c), Tier::T3);
        let typed = |t: &str| Effect {
            effect_type: t.into(),
            argv: vec![],
        };
        assert_eq!(classify(&typed("host.reboot"), &profile(), &c), Tier::T3);
        assert_eq!(classify(&typed("forge.pr_open"), &profile(), &c), Tier::T2);
        assert_eq!(classify(&typed("repository.make_public"), &profile(), &c), Tier::T4);
        assert_eq!(
            classify(&typed("something.new"), &profile(), &c),
            Tier::T3,
            "undeclared"
        );
        assert!(EffectClasses::parse("[classes]\n\"x\" = \"T9\"\n").is_err());
    }

    // A mutating prefix counts only with plain words after it, as the custody process's SSH driver rates it: a flag
    // after `systemctl restart` makes the argv undeclared, so it is the highest tier (the owner's passkey), never the
    // mutating tier a tap would cover.
    #[test]
    fn a_mutating_prefix_followed_by_a_flag_is_the_highest_tier() {
        let c = EffectClasses::builtin();
        let p = TargetProfile {
            read_only: vec![],
            mutating: vec![v(&["systemctl", "restart"])],
            mutating_tier: Tier::T2,
            highest: Tier::T3,
        };
        let exec = |argv: &[&str]| Effect {
            effect_type: "ssh.exec".into(),
            argv: v(argv),
        };
        assert_eq!(classify(&exec(&["systemctl", "restart", "app"]), &p, &c), Tier::T2);
        assert_eq!(
            classify(&exec(&["systemctl", "restart", "app", "--now"]), &p, &c),
            Tier::T3
        );
        assert_eq!(classify(&exec(&["systemctl", "restart", "/etc/app"]), &p, &c), Tier::T3);
        let low = TargetProfile {
            mutating_tier: Tier::T3,
            highest: Tier::T2,
            ..p
        };
        assert_eq!(
            classify(&exec(&["systemctl", "restart", "app"]), &low, &c),
            Tier::T2,
            "never above the profile's highest, as the driver rates it"
        );
        assert!(
            EffectClasses::parse(EFFECT_CLASSES).is_ok(),
            "the compiled-in classes parse"
        );
    }

    // The custody drivers' effects are classified as the plan gives them (a push, a pull request and a staging deploy
    // tier 2, a production deploy tier 3), a guest command by the guest profile's prefixes, and each publication and
    // deploy effect names the read-back rule that proves it from its own parameters, or none when they do not fill it.
    #[test]
    fn custody_driver_effects_have_their_tiers_and_read_back_rules() {
        let c = EffectClasses::builtin();
        let typed = |t: &str| Effect {
            effect_type: t.into(),
            argv: vec![],
        };
        for (t, tier) in [
            ("git.push", Tier::T2),
            ("forge.pr_open", Tier::T2),
            ("forge.pr_merge", Tier::T2),
            ("deploy.run", Tier::T2),
            ("deploy.production", Tier::T3),
        ] {
            assert_eq!(classify(&typed(t), &profile(), &c), tier, "{t}");
        }
        let guest = |argv: &[&str]| Effect {
            effect_type: "vm.guest_exec".into(),
            argv: v(argv),
        };
        assert_eq!(
            classify(&guest(&["systemctl", "restart", "app"]), &profile(), &c),
            Tier::T2
        );
        assert_eq!(classify(&guest(&["reboot"]), &profile(), &c), Tier::T3);
        let rev = "a".repeat(40);
        assert_eq!(
            c.read_back("git.push", &serde_json::json!({"branch": "kordlet/x", "revision": rev})),
            Some(vec![serde_json::json!({"key": "ref:kordlet/x", "equals": rev})])
        );
        assert_eq!(
            c.read_back(
                "forge.pr_merge",
                &serde_json::json!({"base": "main", "head": "kordlet/x", "revision": rev})
            ),
            Some(vec![
                serde_json::json!({"key": "pr:main:kordlet/x", "equals": format!("merged@{rev}")})
            ])
        );
        assert_eq!(
            c.read_back("deploy.run", &serde_json::json!({"revision": rev})),
            Some(vec![serde_json::json!({"key": "deployed_revision", "equals": rev})])
        );
        assert_eq!(
            c.read_back("git.push", &serde_json::json!({"branch": "kordlet/x"})),
            None
        );
        assert_eq!(
            c.read_back("git.push", &serde_json::json!({"branch": ["x"], "revision": rev})),
            None
        );
        assert_eq!(c.read_back("vm.start", &serde_json::json!({"vmid": 101})), None);
        assert!(EffectClasses::parse("[classes]\n[read_back]\n\"x\" = [{ key = \"k\", other = 1 }]\n").is_err());
    }
}
