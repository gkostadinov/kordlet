//! Resources and leases (`ARCHITECTURE.md` 8.3, P8-03). A frozen safety surface (F9).
//!
//! Kinds: `exclusive` (one holder), `counted` (N holders), `capacity` (a quantity debited and credited),
//! `provider_proved` (an external provider issues a renewable proof; one holder) and `landing` (ordered exclusive).
//! A lease carries a per-resource fence; effects carry it and a driver rejects an older one.
//!
//! **Expired is not free.** A lease past its time-to-live becomes `expired_unreleased` and still counts as held: no
//! other holder gets the resource until a release event. The controller releases it by itself only with proof that a
//! Kordlet-held attempt ended (the attempt fenced, the worker re-registered with a new boot id, the process tree gone)
//! ([`auto_release_allowed`]). A lease held by an external session is never released automatically: the owner gets
//! one item with the evidence, and releasing it is a T3 decision. A stopped resource (a failed provider release) takes
//! no lease until the owner restores it.

use serde_json::Value;

/// The smallest quantity a capacity lease takes.
pub const MIN_AMOUNT: f64 = 0.001;

/// A resource kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Exclusive,
    Counted,
    Capacity,
    ProviderProved,
    Landing,
}

impl Kind {
    pub fn parse(text: &str) -> Option<Kind> {
        Some(match text {
            "exclusive" => Kind::Exclusive,
            "counted" => Kind::Counted,
            "capacity" => Kind::Capacity,
            "provider_proved" => Kind::ProviderProved,
            "landing" => Kind::Landing,
            _ => return None,
        })
    }
}

/// A lease as the rules see it.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseView {
    pub id: String,
    pub holder: String,
    pub amount: f64,
    /// `active`, `expired_unreleased` or `released`.
    pub state: String,
    pub fence: u64,
    pub until_us: i64,
}

impl LeaseView {
    /// Whether the lease still holds the resource: active or expired but unreleased.
    pub fn holds(&self) -> bool {
        matches!(self.state.as_str(), "active" | "expired_unreleased")
    }

    pub fn external(&self) -> bool {
        self.holder.starts_with("external:")
    }
}

/// The leases of a resource document.
pub fn leases_of(doc: &Value) -> Vec<LeaseView> {
    doc.get("leases")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(id, l)| LeaseView {
                    id: id.clone(),
                    holder: l.get("holder").and_then(Value::as_str).unwrap_or_default().to_string(),
                    amount: l.get("amount").and_then(Value::as_f64).unwrap_or(1.0),
                    state: l.get("state").and_then(Value::as_str).unwrap_or_default().to_string(),
                    fence: l.get("fence").and_then(Value::as_u64).unwrap_or(0),
                    until_us: l.get("until_us").and_then(Value::as_i64).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Why a lease was not granted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Busy {
    #[error("the resource is held by {holder} ({state})")]
    Held { holder: String, state: String },
    #[error("all {0} slots are held")]
    Full(u64),
    #[error("the capacity left is below what was asked")]
    Capacity,
    #[error("the resource is stopped for inspection: {0}")]
    Stopped(String),
    #[error("unknown resource kind")]
    Kind,
}

/// Whether a new lease of `amount` may be taken on a resource of `kind` with `capacity` whose leases are `leases`.
/// An `expired_unreleased` lease is held.
pub fn may_acquire(
    kind: Kind,
    capacity: f64,
    leases: &[LeaseView],
    amount: f64,
    stopped: Option<&str>,
) -> Result<(), Busy> {
    if let Some(reason) = stopped {
        return Err(Busy::Stopped(reason.to_string()));
    }
    let held: Vec<&LeaseView> = leases.iter().filter(|l| l.holds()).collect();
    match kind {
        Kind::Exclusive | Kind::ProviderProved | Kind::Landing => match held.first() {
            Some(l) => Err(Busy::Held {
                holder: l.holder.clone(),
                state: l.state.clone(),
            }),
            None => Ok(()),
        },
        Kind::Counted => {
            let n = capacity.max(0.0) as u64;
            if held.len() as u64 >= n {
                Err(Busy::Full(n))
            } else {
                Ok(())
            }
        }
        Kind::Capacity => {
            let used: f64 = held.iter().map(|l| l.amount).sum();
            // A minimum amount: a vanishing one would add nothing to the sum and lease a full ledger forever.
            if !amount.is_finite() || amount < MIN_AMOUNT || used + amount > capacity + 1e-9 {
                Err(Busy::Capacity)
            } else {
                Ok(())
            }
        }
    }
}

/// What proves that a Kordlet-held attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndEvidence {
    pub attempt_fenced: bool,
    pub new_boot_id: bool,
    pub process_tree_gone: bool,
}

/// Whether the controller may release an `expired_unreleased` lease by itself: only a Kordlet holder, only with all
/// three proofs. An external holder's lease never.
pub fn auto_release_allowed(lease: &LeaseView, evidence: EndEvidence) -> bool {
    lease.state == "expired_unreleased"
        && lease.holder.starts_with("kordlet:")
        && evidence.attempt_fenced
        && evidence.new_boot_id
        && evidence.process_tree_gone
}

/// Whether an effect carrying `fence` may act on a resource whose lease `lease_id` has fence `current`.
pub fn fence_current(fence: u64, current: u64) -> bool {
    fence == current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(holder: &str, state: &str) -> LeaseView {
        LeaseView {
            id: "l".into(),
            holder: holder.into(),
            amount: 1.0,
            state: state.into(),
            fence: 1,
            until_us: 0,
        }
    }

    #[test]
    fn an_expired_lease_is_still_held_and_only_proof_frees_a_kordlet_one() {
        let expired = lease("kordlet:s1:1", "expired_unreleased");
        assert!(may_acquire(Kind::Exclusive, 1.0, std::slice::from_ref(&expired), 1.0, None).is_err());
        assert!(may_acquire(Kind::Exclusive, 1.0, &[lease("kordlet:s1:1", "released")], 1.0, None).is_ok());
        let all = EndEvidence {
            attempt_fenced: true,
            new_boot_id: true,
            process_tree_gone: true,
        };
        assert!(auto_release_allowed(&expired, all));
        for partial in [
            EndEvidence {
                attempt_fenced: false,
                ..all
            },
            EndEvidence {
                new_boot_id: false,
                ..all
            },
            EndEvidence {
                process_tree_gone: false,
                ..all
            },
        ] {
            assert!(!auto_release_allowed(&expired, partial));
        }
        let external = lease("external:session-9", "expired_unreleased");
        assert!(
            !auto_release_allowed(&external, all),
            "an external holder's lease is never taken"
        );
        assert!(
            !auto_release_allowed(&lease("kordlet:s1:1", "active"), all),
            "an active lease is not released by proof"
        );
    }

    #[test]
    fn counted_capacity_and_stopped_resources() {
        let two = [
            lease("kordlet:a:1", "active"),
            lease("kordlet:b:1", "expired_unreleased"),
        ];
        assert_eq!(may_acquire(Kind::Counted, 2.0, &two, 1.0, None), Err(Busy::Full(2)));
        assert!(may_acquire(Kind::Counted, 3.0, &two, 1.0, None).is_ok());
        let mut big = lease("kordlet:a:1", "active");
        big.amount = 6.0;
        assert_eq!(
            may_acquire(Kind::Capacity, 8.0, &[big.clone()], 3.0, None),
            Err(Busy::Capacity)
        );
        assert!(may_acquire(Kind::Capacity, 8.0, &[big], 2.0, None).is_ok());
        assert!(may_acquire(Kind::Capacity, 8.0, &[], f64::NAN, None).is_err());
        let mut full = lease("kordlet:a:1", "active");
        full.amount = 8.0;
        assert_eq!(
            may_acquire(Kind::Capacity, 8.0, &[full], 1e-20, None),
            Err(Busy::Capacity),
            "no vanishing lease"
        );
        assert!(matches!(
            may_acquire(Kind::ProviderProved, 1.0, &[], 1.0, Some("release failed")),
            Err(Busy::Stopped(_))
        ));
        assert!(fence_current(3, 3) && !fence_current(2, 3));
    }
}
