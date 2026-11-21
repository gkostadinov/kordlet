//! Reconciliation (P6-03): what a checked candidate does to memory: add a new fact, update (supersede) the current
//! one, invalidate it, or nothing. A candidate that contradicts an owner-stated or verified fact becomes a dispute,
//! never an update or an invalidation. A retraction (`retracts`, the cited span says the subject's current fact no
//! longer holds) invalidates the newest current fact of its subject, and is nothing when there is none.
//! The deltas carry only the candidate's statement and its quoted span, never more of the source.
//!
//! [`apply`] writes the deltas through the fact store's own rules (evidence verified again, an owner-stated fact
//! never superseded by a model) as `model_inferred` facts; [`apply_procedures`] applies procedure changes only as
//! deltas through [`crate::procedures::update`], never by rewriting a procedure's steps.

use super::check::{Checked, CheckedProcedure};
use crate::acl::Principal;
use crate::asof::AsOf;
use crate::evidence::EvidenceLink;
use crate::facts::{Fact, FactCandidate, Memory, Trust};
use crate::procedures::{self, Delta};

/// One change to memory.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryDelta {
    Add { checked: Checked },
    Update { supersedes: String, checked: Checked },
    Dispute { with: String, checked: Checked },
    Invalidate { fact: String, checked: Checked },
    NoOp { fact: String },
}

impl MemoryDelta {
    pub fn evidence(&self) -> Option<&EvidenceLink> {
        match self {
            MemoryDelta::Add { checked }
            | MemoryDelta::Update { checked, .. }
            | MemoryDelta::Dispute { checked, .. }
            | MemoryDelta::Invalidate { checked, .. } => Some(&checked.evidence),
            MemoryDelta::NoOp { .. } => None,
        }
    }
}

/// Decides the delta of a checked candidate against the current facts of its scope and subject.
pub fn reconcile(checked: Checked, current: &[Fact]) -> MemoryDelta {
    let same: Vec<&Fact> = current
        .iter()
        .filter(|f| {
            f.scope == checked.candidate.scope && f.subject == checked.candidate.subject && f.system.1.is_none()
        })
        .collect();
    if !checked.candidate.retracts
        && let Some(f) = same.iter().find(|f| f.statement == checked.candidate.statement)
    {
        return MemoryDelta::NoOp { fact: f.id.clone() };
    }
    // An owner-stated fact anywhere among the current ones wins, then a verified one: the candidate disputes it,
    // never supersedes a sibling.
    for trust in [Trust::OwnerStated, Trust::Verified] {
        if let Some(f) = same.iter().find(|f| f.trust == trust) {
            return MemoryDelta::Dispute {
                with: f.id.clone(),
                checked,
            };
        }
    }
    // Otherwise the newest current fact is the one updated, or invalidated by a retraction.
    let newest = same.iter().max_by(|a, b| (a.system.0, &a.id).cmp(&(b.system.0, &b.id)));
    if checked.candidate.retracts {
        return match newest {
            None => MemoryDelta::NoOp { fact: String::new() },
            Some(f) => MemoryDelta::Invalidate {
                fact: f.id.clone(),
                checked,
            },
        };
    }
    match newest {
        None => MemoryDelta::Add { checked },
        Some(f) => MemoryDelta::Update {
            supersedes: f.id.clone(),
            checked,
        },
    }
}

/// The deltas of `checked` against the facts current at `now_us`, each candidate seeing the ones decided before it
/// as if they were stored.
pub fn deltas(mem: &Memory, checked: Vec<Checked>, now_us: i64) -> Vec<MemoryDelta> {
    let mut out = Vec::new();
    for c in checked {
        let current = mem
            .query(&Principal::Owner, &c.candidate.scope, None, AsOf::now(now_us))
            .unwrap_or_default();
        let repeat = out.iter().any(|d: &MemoryDelta| match d {
            MemoryDelta::Add { checked }
            | MemoryDelta::Update { checked, .. }
            | MemoryDelta::Dispute { checked, .. }
            | MemoryDelta::Invalidate { checked, .. } => {
                checked.candidate.scope == c.candidate.scope
                    && checked.candidate.subject == c.candidate.subject
                    && checked.candidate.statement == c.candidate.statement
            }
            MemoryDelta::NoOp { .. } => false,
        });
        if !repeat {
            out.push(reconcile(c, &current));
        }
    }
    out
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Applied {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    /// The new facts now in dispute with an existing one.
    pub disputed: Vec<String>,
    /// The facts a checked retraction invalidated.
    pub invalidated: Vec<String>,
    pub unchanged: usize,
    /// Why a delta was refused by the store.
    pub refused: Vec<String>,
}

fn fact_of(c: &Checked) -> FactCandidate {
    FactCandidate {
        scope: c.candidate.scope.clone(),
        subject: c.candidate.subject.clone(),
        statement: c.candidate.statement.clone(),
        trust: Trust::ModelInferred,
        sensitivity: "normal".into(),
        world_from: None,
    }
}

/// Writes `deltas` as model-inferred facts through the store's rules.
pub fn apply(mem: &Memory, deltas: &[MemoryDelta], resolve: &dyn Fn(&str) -> Option<Vec<u8>>, now_us: i64) -> Applied {
    let mut done = Applied::default();
    for d in deltas {
        let result = match d {
            MemoryDelta::NoOp { .. } => {
                done.unchanged += 1;
                continue;
            }
            MemoryDelta::Add { checked } => mem
                .assert(
                    &fact_of(checked),
                    std::slice::from_ref(&checked.evidence),
                    resolve,
                    now_us,
                )
                .map(|id| done.added.push(id)),
            MemoryDelta::Update { supersedes, checked } => mem
                .supersede(
                    supersedes,
                    &fact_of(checked),
                    std::slice::from_ref(&checked.evidence),
                    resolve,
                    now_us,
                )
                .map(|id| done.updated.push(id)),
            MemoryDelta::Dispute { with, checked } => mem
                .assert(
                    &fact_of(checked),
                    std::slice::from_ref(&checked.evidence),
                    resolve,
                    now_us,
                )
                .and_then(|id| mem.dispute(&id, with).map(|()| done.disputed.push(id))),
            // The retraction's evidence is checked again before the fact is invalidated, as an assertion's is.
            MemoryDelta::Invalidate { fact, checked } => {
                match crate::evidence::verify(std::slice::from_ref(&checked.evidence), resolve) {
                    Ok(()) => {
                        let why: String = checked.candidate.statement.chars().take(200).collect();
                        mem.invalidate(
                            fact,
                            &format!("retracted ({}): {why}", checked.evidence.locator),
                            now_us,
                        )
                        .map(|()| done.invalidated.push(fact.clone()))
                    }
                    Err(e) => Err(crate::facts::Rejected::Evidence(e)),
                }
            }
        };
        if let Err(e) = result {
            done.refused.push(e.to_string());
        }
    }
    done
}

/// Applies checked procedure changes as deltas, for `writer`: an existing procedure gets the delta, a new one is
/// written only from additions. Answers the ids changed and the refusals.
pub fn apply_procedures(
    mem: &Memory,
    writer: &Principal,
    checked: &[CheckedProcedure],
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
    now_us: i64,
) -> (Vec<String>, Vec<String>) {
    let (mut changed, mut refused) = (Vec::new(), Vec::new());
    for c in checked {
        let p = &c.candidate;
        let id = procedures::id_of(&p.scope, &p.title);
        let evidence = std::slice::from_ref(&c.evidence);
        let exists = procedures::get(mem, &Principal::Owner, &id).ok().flatten().is_some();
        let result = if exists {
            let delta = Delta {
                add: p.add.clone(),
                remove: p.remove.clone(),
            };
            procedures::update(mem, writer, &id, &delta, evidence, resolve, now_us).map(|_| id)
        } else if p.remove.is_empty() {
            procedures::put(mem, &p.scope, &p.title, &p.add, evidence, resolve, now_us)
        } else {
            Err(crate::facts::Rejected::Store(format!(
                "no procedure {:?} to remove steps from; a delta never rewrites",
                p.title
            )))
        };
        match result {
            Ok(id) => changed.push(id),
            Err(e) => refused.push(e.to_string()),
        }
    }
    (changed, refused)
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
    use crate::acl::Scope;
    use crate::consolidate::extract::Candidate;

    fn checked(statement: &str) -> Checked {
        Checked {
            candidate: Candidate {
                scope: Scope::Project("demo".into()),
                subject: "commits".into(),
                statement: statement.into(),
                quote: "q".into(),
                locator: "l".into(),
                sha256: None,
                retracts: false,
            },
            evidence: EvidenceLink {
                locator: "l".into(),
                sha256: kordlet_types::hash::sha256_hex(b"x"),
            },
        }
    }

    fn fact(id: &str, statement: &str, trust: Trust) -> Fact {
        Fact {
            id: id.into(),
            scope: Scope::Project("demo".into()),
            subject: "commits".into(),
            statement: statement.into(),
            trust,
            sensitivity: "normal".into(),
            system: (0, None),
            world: (0, None),
            supersedes: None,
            disputed_with: None,
            valid_rev: 1,
        }
    }

    #[test]
    fn contradictions_with_the_owner_become_disputes_and_repeats_change_nothing() {
        assert!(matches!(
            reconcile(checked("small commits"), &[]),
            MemoryDelta::Add { .. }
        ));
        let owner = [fact("F-1", "small commits", Trust::OwnerStated)];
        assert!(matches!(
            reconcile(checked("small commits"), &owner),
            MemoryDelta::NoOp { .. }
        ));
        assert!(
            matches!(reconcile(checked("big commits"), &owner), MemoryDelta::Dispute { with, .. } if with == "F-1")
        );
        // An owner-stated sibling behind an inferred one still wins.
        let both = [
            fact("F-3", "tiny commits", Trust::ModelInferred),
            fact("F-1", "small commits", Trust::OwnerStated),
        ];
        assert!(matches!(reconcile(checked("big commits"), &both), MemoryDelta::Dispute { with, .. } if with == "F-1"));
        let verified = [fact("F-4", "signed commits", Trust::Verified)];
        assert!(
            matches!(reconcile(checked("unsigned commits"), &verified), MemoryDelta::Dispute { with, .. } if with == "F-4")
        );
        let inferred = [fact("F-2", "big commits", Trust::ModelInferred)];
        assert!(
            matches!(reconcile(checked("medium commits"), &inferred), MemoryDelta::Update { supersedes, .. } if supersedes == "F-2")
        );
    }

    #[test]
    fn contradictions_become_disputes_in_the_store_and_never_overwrite_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let resolve = |_: &str| Some(b"x".to_vec());
        let owner = mem
            .assert(
                &FactCandidate {
                    trust: Trust::OwnerStated,
                    ..fact_of(&checked("small commits"))
                },
                &[checked("x").evidence],
                &resolve,
                1,
            )
            .unwrap();
        let d = deltas(&mem, vec![checked("big commits"), checked("big commits")], 2);
        assert_eq!(d.len(), 1, "a repeated candidate is one delta");
        let done = apply(&mem, &d, &resolve, 2);
        assert_eq!(done.disputed.len(), 1, "{done:?}");
        assert_eq!(mem.disputes(10).len(), 1);
        let kept = mem.get(&owner).unwrap();
        assert_eq!((kept.statement.as_str(), kept.system.1), ("small commits", None));
    }

    fn retraction(statement: &str) -> Checked {
        let mut c = checked(statement);
        c.candidate.retracts = true;
        c
    }

    #[test]
    fn a_checked_retraction_invalidates_an_inferred_fact_but_only_disputes_the_owner() {
        assert!(matches!(
            reconcile(retraction("commits are no longer squashed"), &[]),
            MemoryDelta::NoOp { fact } if fact.is_empty()
        ));
        let inferred = [fact("F-2", "commits are squashed", Trust::ModelInferred)];
        assert!(matches!(
            reconcile(retraction("commits are no longer squashed"), &inferred),
            MemoryDelta::Invalidate { fact, .. } if fact == "F-2"
        ));
        let owner = [fact("F-1", "commits are squashed", Trust::OwnerStated)];
        assert!(matches!(
            reconcile(retraction("commits are no longer squashed"), &owner),
            MemoryDelta::Dispute { with, .. } if with == "F-1"
        ));

        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let resolve = |_: &str| Some(b"x".to_vec());
        let id = mem
            .assert(
                &fact_of(&checked("commits are squashed")),
                &[checked("x").evidence],
                &resolve,
                1,
            )
            .unwrap();
        // Evidence that no longer hashes to its value invalidates nothing.
        let d = deltas(&mem, vec![retraction("commits are no longer squashed")], 2);
        let changed = |_: &str| Some(b"changed".to_vec());
        let refused = apply(&mem, &d, &changed, 2);
        assert!(
            refused.invalidated.is_empty() && refused.refused.len() == 1,
            "{refused:?}"
        );
        let done = apply(&mem, &d, &resolve, 3);
        assert_eq!(done.invalidated, std::slice::from_ref(&id));
        let current = mem
            .query(&Principal::Owner, &Scope::Project("demo".into()), None, AsOf::now(4))
            .unwrap();
        assert!(current.iter().all(|f| f.id != id), "no longer current");
    }
}
