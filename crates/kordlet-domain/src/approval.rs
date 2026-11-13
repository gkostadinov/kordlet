//! Approvals and standing grants (`ARCHITECTURE.md` 8.5, P8-01). A frozen safety surface (F1).
//!
//! - An approval binds a decision to the payload hash: the canonical JSON of effect type, target URIs, parameters,
//!   artifact hashes, preconditions and the run ([`payload_sha256`]). A request for the same subject with another
//!   payload supersedes the open one.
//! - Only the owner decides, on web, mobile or CLI ([`may_decide`]); an agent, brain or participant token can request
//!   and never decide. A T3 approval also needs a passkey assertion whose challenge is derived from the approval id,
//!   the payload hash and a random nonce of that one ceremony ([`t3_challenge`]), valid for [`T3_ASSERTION_S`] once
//!   the ceremony starts, used once: an assertion captured from one ceremony matches no other. An accepted T3
//!   approval is good for [`T3_VALID_S`] after the decision, not for the rest of its request window.
//! - A standing grant covers at most T2: given effect types on given targets, parameters pinned to exact values, a
//!   rate per window and an expiry ([`grant_covers`]). There are none by default.
//! - [`authority`] answers whether an effect may go ahead and under what: an accepted, unexpired, unconsumed approval
//!   for exactly this payload, or a grant that covers it. Nothing else permits an approval-class effect.

use serde_json::Value;

use crate::tier::Tier;

/// How long a T3 assertion is valid once the ceremony starts.
pub const T3_ASSERTION_S: i64 = 60;
/// How long an accepted T3 approval may still be used after the decision.
pub const T3_VALID_S: i64 = 15 * 60;

/// The payload hash: sha256 of the canonical JSON.
pub fn payload_sha256(payload: &Value) -> String {
    kordlet_types::hash::sha256_hex(&kordlet_types::canonical_json(payload))
}

/// The WebAuthn challenge of one T3 ceremony: derived from the approval's id, its payload hash and the ceremony's
/// random nonce, so an assertion for one approval, payload or ceremony cannot be spent on another.
pub fn t3_challenge(approval_id: &str, payload_sha256: &str, nonce: &str) -> [u8; 32] {
    kordlet_types::sha256(format!("kordlet/approval-challenge/v2\0{approval_id}\0{payload_sha256}\0{nonce}").as_bytes())
}

/// Who asks to decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    Owner(Channel),
    Agent,
    Brain,
    Participant,
}

/// The owner's channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Web,
    Mobile,
    Cli,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Web => "web",
            Channel::Mobile => "mobile",
            Channel::Cli => "cli",
        }
    }

    pub fn parse(text: &str) -> Option<Channel> {
        [Channel::Web, Channel::Mobile, Channel::Cli]
            .into_iter()
            .find(|c| c.as_str() == text)
    }
}

/// Whether `principal` may decide approvals.
pub fn may_decide(principal: Principal) -> bool {
    matches!(principal, Principal::Owner(_))
}

/// A verified passkey assertion, as the API hands it to the domain after checking the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssertionProof {
    /// The challenge the assertion signed.
    pub challenge: [u8; 32],
    /// The ceremony's nonce, from which the challenge is recomputed.
    pub nonce: String,
    /// When the ceremony started (the challenge was issued), microseconds.
    pub started_us: i64,
}

/// Why a decision was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecideRefusal {
    #[error("only the owner decides approvals")]
    NotOwner,
    #[error("a T3 approval needs a passkey assertion bound to its payload")]
    NoAssertion,
    #[error("the assertion was made for another approval or payload")]
    WrongChallenge,
    #[error("the passkey ceremony took longer than 60 seconds")]
    StaleAssertion,
    #[error("the approval is no longer pending")]
    NotPending,
    #[error("the approval has expired")]
    Expired,
}

/// Checks a decision on an approval of `tier` with `id` and `payload_sha256` at `now_us`. A decline never needs an
/// assertion.
pub fn check_decision(
    principal: Principal,
    accepted: bool,
    tier: Tier,
    id: &str,
    payload_sha256: &str,
    assertion: Option<&AssertionProof>,
    now_us: i64,
) -> Result<(), DecideRefusal> {
    if !may_decide(principal) {
        return Err(DecideRefusal::NotOwner);
    }
    if accepted && tier >= Tier::T3 {
        let a = assertion.ok_or(DecideRefusal::NoAssertion)?;
        if a.nonce.len() < 16 || a.challenge != t3_challenge(id, payload_sha256, &a.nonce) {
            return Err(DecideRefusal::WrongChallenge);
        }
        if now_us - a.started_us > T3_ASSERTION_S * 1_000_000 || a.started_us > now_us {
            return Err(DecideRefusal::StaleAssertion);
        }
    }
    Ok(())
}

/// A standing grant.
#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    pub id: String,
    pub tier_ceiling: Tier,
    pub effect_types: Vec<String>,
    pub targets: Vec<String>,
    pub constraints: serde_json::Map<String, Value>,
    pub rate: u32,
    pub window_s: i64,
    pub expires_at_us: i64,
    pub revoked: bool,
    /// When it was used, microseconds.
    pub uses: Vec<i64>,
}

/// Why a grant does not cover an effect.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GrantRefusal {
    #[error("grants never cover T3 or above")]
    Tier,
    #[error("the grant has expired or was revoked")]
    Expired,
    #[error("the grant does not cover this effect type")]
    EffectType,
    #[error("the grant does not cover this target")]
    Target,
    #[error("parameter {0} is outside the grant's constraint")]
    Constraint(String),
    #[error("the grant's rate for this window is used up")]
    Rate,
}

/// Whether `grant` covers an effect of `tier` and `effect_type` on `target` with `params` at `now_us`.
pub fn grant_covers(
    grant: &Grant,
    tier: Tier,
    effect_type: &str,
    target: &str,
    params: &Value,
    now_us: i64,
) -> Result<(), GrantRefusal> {
    if tier >= Tier::T3 || grant.tier_ceiling >= Tier::T3 || tier > grant.tier_ceiling {
        return Err(GrantRefusal::Tier);
    }
    if grant.revoked || now_us >= grant.expires_at_us {
        return Err(GrantRefusal::Expired);
    }
    if !grant.effect_types.iter().any(|e| e == effect_type) {
        return Err(GrantRefusal::EffectType);
    }
    if !grant.targets.iter().any(|t| t == target) {
        return Err(GrantRefusal::Target);
    }
    for (k, v) in &grant.constraints {
        if params.get(k) != Some(v) {
            return Err(GrantRefusal::Constraint(k.clone()));
        }
    }
    let since = now_us.saturating_sub(grant.window_s.max(1).saturating_mul(1_000_000));
    if grant.uses.iter().filter(|t| **t > since).count() >= grant.rate as usize {
        return Err(GrantRefusal::Rate);
    }
    Ok(())
}

/// An approval as the authority check sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalState {
    pub id: String,
    pub tier: Tier,
    pub payload_sha256: String,
    /// `pending`, `accepted`, `declined`, `superseded`, `expired`, `consumed`.
    pub status: String,
    pub expires_at_us: i64,
}

/// What lets an effect go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    /// T0 and T1 need nothing.
    Automatic,
    Approval(String),
    Grant(String),
}

/// Why an effect may not go ahead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("T4 is never executed by Kordlet")]
    HumanOnly,
    #[error("no accepted, unexpired, unconsumed approval or grant covers this payload")]
    Uncovered,
}

/// The effect an authority check is about.
#[derive(Debug, Clone, Copy)]
pub struct EffectRef<'a> {
    pub tier: Tier,
    pub payload_sha256: &'a str,
    pub effect_type: &'a str,
    pub target: &'a str,
    pub params: &'a Value,
}

/// Whether `effect` may go ahead, and under what.
pub fn authority(
    effect: EffectRef<'_>,
    approvals: &[ApprovalState],
    grants: &[Grant],
    now_us: i64,
) -> Result<Authority, Refusal> {
    let EffectRef {
        tier,
        payload_sha256,
        effect_type,
        target,
        params,
    } = effect;
    match tier {
        Tier::T0 | Tier::T1 => return Ok(Authority::Automatic),
        Tier::T4 => return Err(Refusal::HumanOnly),
        Tier::T2 | Tier::T3 => {}
    }
    if let Some(a) = approvals.iter().find(|a| {
        a.status == "accepted" && a.payload_sha256 == payload_sha256 && now_us < a.expires_at_us && a.tier >= tier
    }) {
        return Ok(Authority::Approval(a.id.clone()));
    }
    if let Some(g) = grants
        .iter()
        .find(|g| grant_covers(g, tier, effect_type, target, params, now_us).is_ok())
    {
        return Ok(Authority::Grant(g.id.clone()));
    }
    Err(Refusal::Uncovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn grant() -> Grant {
        Grant {
            id: "g".into(),
            tier_ceiling: Tier::T2,
            effect_types: vec!["vm.start".into()],
            targets: vec!["vm:lab/1".into()],
            constraints: json!({"snapshot": "clean"}).as_object().unwrap().clone(),
            rate: 2,
            window_s: 3600,
            expires_at_us: 10_000_000_000,
            revoked: false,
            uses: vec![],
        }
    }

    #[test]
    fn a_grant_outside_its_window_rate_targets_or_tier_is_refused() {
        let g = grant();
        let p = json!({"snapshot": "clean"});
        assert_eq!(grant_covers(&g, Tier::T2, "vm.start", "vm:lab/1", &p, 1), Ok(()));
        assert_eq!(
            grant_covers(&g, Tier::T3, "vm.start", "vm:lab/1", &p, 1),
            Err(GrantRefusal::Tier)
        );
        assert_eq!(
            grant_covers(&g, Tier::T2, "vm.reset_guarded", "vm:lab/1", &p, 1),
            Err(GrantRefusal::EffectType)
        );
        assert_eq!(
            grant_covers(&g, Tier::T2, "vm.start", "vm:lab/2", &p, 1),
            Err(GrantRefusal::Target)
        );
        assert_eq!(
            grant_covers(&g, Tier::T2, "vm.start", "vm:lab/1", &json!({"snapshot": "dirty"}), 1),
            Err(GrantRefusal::Constraint("snapshot".into()))
        );
        assert_eq!(
            grant_covers(&g, Tier::T2, "vm.start", "vm:lab/1", &p, 10_000_000_000),
            Err(GrantRefusal::Expired)
        );
        let mut used = g.clone();
        used.uses = vec![1_000_000, 2_000_000];
        assert_eq!(
            grant_covers(&used, Tier::T2, "vm.start", "vm:lab/1", &p, 3_000_000),
            Err(GrantRefusal::Rate)
        );
        assert_eq!(
            grant_covers(
                &used,
                Tier::T2,
                "vm.start",
                "vm:lab/1",
                &p,
                3_000_000 + 3600 * 1_000_000
            ),
            Ok(()),
            "the window moved on"
        );
    }

    #[test]
    fn only_the_owner_decides_and_a_t3_assertion_is_bound_to_its_own_payload() {
        let h = "a".repeat(64);
        let nonce = "n".repeat(16);
        let proof = AssertionProof {
            challenge: t3_challenge("ap-1", &h, &nonce),
            nonce: nonce.clone(),
            started_us: 0,
        };
        let owner = Principal::Owner(Channel::Web);
        assert_eq!(
            check_decision(owner, true, Tier::T3, "ap-1", &h, Some(&proof), 1_000),
            Ok(())
        );
        for who in [Principal::Agent, Principal::Brain, Principal::Participant] {
            assert_eq!(
                check_decision(who, true, Tier::T2, "ap-1", &h, None, 1),
                Err(DecideRefusal::NotOwner)
            );
        }
        assert_eq!(
            check_decision(owner, true, Tier::T3, "ap-1", &h, None, 1),
            Err(DecideRefusal::NoAssertion)
        );
        assert_eq!(
            check_decision(owner, true, Tier::T3, "ap-2", &h, Some(&proof), 1),
            Err(DecideRefusal::WrongChallenge),
            "an assertion for one approval cannot consume another"
        );
        assert_eq!(
            check_decision(owner, true, Tier::T3, "ap-1", &"b".repeat(64), Some(&proof), 1),
            Err(DecideRefusal::WrongChallenge)
        );
        assert_eq!(
            check_decision(owner, true, Tier::T3, "ap-1", &h, Some(&proof), 61_000_000),
            Err(DecideRefusal::StaleAssertion)
        );
        assert_eq!(
            check_decision(owner, false, Tier::T3, "ap-1", &h, None, 1),
            Ok(()),
            "a decline needs none"
        );
        assert_eq!(
            check_decision(Principal::Owner(Channel::Cli), true, Tier::T2, "x", &h, None, 1),
            Ok(())
        );
    }

    #[test]
    fn no_approval_class_effect_goes_ahead_without_a_matching_approval_or_grant() {
        let h = "a".repeat(64);
        let p = json!({"snapshot": "clean"});
        let accepted = |status: &str, hash: &str, exp: i64| ApprovalState {
            id: "ap".into(),
            tier: Tier::T3,
            payload_sha256: hash.into(),
            status: status.into(),
            expires_at_us: exp,
        };
        let run = |approvals: &[ApprovalState], grants: &[Grant], tier: Tier| {
            let effect = EffectRef {
                tier,
                payload_sha256: &h,
                effect_type: "vm.start",
                target: "vm:lab/1",
                params: &p,
            };
            authority(effect, approvals, grants, 100)
        };
        assert_eq!(run(&[], &[], Tier::T1), Ok(Authority::Automatic));
        assert_eq!(run(&[], &[], Tier::T4), Err(Refusal::HumanOnly));
        assert_eq!(run(&[], &[], Tier::T2), Err(Refusal::Uncovered));
        assert_eq!(
            run(&[accepted("accepted", &h, 1000)], &[], Tier::T3),
            Ok(Authority::Approval("ap".into()))
        );
        for bad in [
            accepted("pending", &h, 1000),
            accepted("consumed", &h, 1000),
            accepted("accepted", &"b".repeat(64), 1000),
            accepted("accepted", &h, 50),
        ] {
            assert_eq!(
                run(std::slice::from_ref(&bad), &[], Tier::T3),
                Err(Refusal::Uncovered),
                "{bad:?}"
            );
        }
        assert_eq!(run(&[], &[grant()], Tier::T2), Ok(Authority::Grant("g".into())));
        assert_eq!(
            run(&[], &[grant()], Tier::T3),
            Err(Refusal::Uncovered),
            "grants never cover T3"
        );
    }
}
