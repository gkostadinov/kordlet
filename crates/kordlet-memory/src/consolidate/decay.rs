//! Decay (P6-03): facts past their time to live that no probe re-verified are retired (their world window closed,
//! with the reason), so a stale fact stops being served as current.

use rusqlite::params;

use crate::facts::Memory;

/// Retires the facts whose verification is older than their time to live at `now_us`; answers how many.
pub fn decay(mem: &Memory, now_us: i64) -> Result<usize, String> {
    mem.conn()
        .execute(
            "UPDATE facts SET world_to_us = ?1, invalid_reason = 'expired', valid_rev = valid_rev + 1
             WHERE world_to_us IS NULL AND tombstone IS NULL AND ttl_s IS NOT NULL
               AND coalesce(verified_us, system_from_us) + ttl_s * 1000000 < ?1",
            params![now_us],
        )
        .map_err(|e| e.to_string())
}

/// The fewest harmful credits before a model-inferred fact can be retired.
pub const RETIRE_HARMFUL: f64 = 3.0;

/// Retires the current model-inferred facts that retrievals keep showing to failing steps: at least
/// [`RETIRE_HARMFUL`] harmful credit and more than twice as harmful as helpful. Owner-stated and verified facts are
/// never retired here. Answers how many.
pub fn retire(mem: &Memory, now_us: i64) -> Result<usize, String> {
    mem.conn()
        .execute(
            "UPDATE facts SET world_to_us = ?1, invalid_reason = 'retired', valid_rev = valid_rev + 1
             WHERE world_to_us IS NULL AND system_to_us IS NULL AND tombstone IS NULL AND trust = 'model_inferred'
               AND harmful >= ?2 AND harmful > 2 * helpful",
            params![now_us, RETIRE_HARMFUL],
        )
        .map_err(|e| e.to_string())
}

/// What one scheduled decay did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decayed {
    pub expired: usize,
    pub retired: usize,
    pub preferences_expired: usize,
    pub kit_proposals: Vec<String>,
}

/// The scheduled pass: expire facts past their time to live, retire harmful inferred ones, expire unconfirmed
/// preferences nobody confirmed, and record kit proposals for stable procedures (never applying them).
pub fn run(mem: &Memory, now_us: i64) -> Result<Decayed, String> {
    Ok(Decayed {
        expired: decay(mem, now_us)?,
        retired: retire(mem, now_us)?,
        preferences_expired: crate::continuity::expire_unconfirmed(mem, now_us).map_err(|e| e.to_string())?,
        kit_proposals: crate::procedures::propose_stable(mem, now_us).map_err(|e| e.to_string())?,
    })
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
    use crate::acl::{Principal, Scope};
    use crate::asof::AsOf;
    use crate::evidence::EvidenceLink;
    use crate::facts::{FactCandidate, Trust};

    #[test]
    fn a_fact_past_its_time_to_live_is_retired_and_others_stay() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let ev = vec![EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        let add = |statement: &str| {
            mem.assert(
                &FactCandidate {
                    scope: Scope::Global,
                    subject: "s".into(),
                    statement: statement.into(),
                    trust: Trust::Verified,
                    sensitivity: "normal".into(),
                    world_from: Some(0),
                },
                &ev,
                &|_| Some(b"x".to_vec()),
                1_000_000,
            )
            .unwrap()
        };
        let old = add("old");
        add("fresh");
        mem.conn()
            .execute("UPDATE facts SET ttl_s = 10 WHERE id = ?1", [&old])
            .unwrap();
        assert_eq!(decay(&mem, 100_000_000).unwrap(), 1);
        let now = mem
            .query(&Principal::Owner, &Scope::Global, None, AsOf::now(200_000_000))
            .unwrap();
        assert_eq!(now.iter().map(|f| f.statement.as_str()).collect::<Vec<_>>(), ["fresh"]);
    }

    #[test]
    fn a_harmful_inferred_fact_is_retired_on_schedule_and_a_verified_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let ev = vec![EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        let add = |statement: &str, trust: Trust| {
            mem.assert(
                &FactCandidate {
                    scope: Scope::Global,
                    subject: "s".into(),
                    statement: statement.into(),
                    trust,
                    sensitivity: "normal".into(),
                    world_from: Some(0),
                },
                &ev,
                &|_| Some(b"x".to_vec()),
                1,
            )
            .unwrap()
        };
        let bad = add("misleading", Trust::ModelInferred);
        let checked = add("checked", Trust::Verified);
        mem.conn()
            .execute("UPDATE facts SET harmful = 4, helpful = 1", [])
            .unwrap();
        let done = run(&mem, 10).unwrap();
        assert_eq!((done.expired, done.retired), (0, 1));
        let left = mem
            .query(&Principal::Owner, &Scope::Global, None, AsOf::now(20))
            .unwrap();
        assert_eq!(
            left.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            [checked.as_str()]
        );
        assert!(mem.get(&bad).is_some(), "retired, never deleted");
    }
}
