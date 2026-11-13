//! Credit (P6-02): which retrieved facts helped. When a step ends, every fact its session was shown gets a share of
//! the outcome (helpful, harmful or neutral), weighted down when many items were shown, so a long brief does not earn
//! each item full credit.

use rusqlite::params;

use crate::facts::Memory;

/// How a step went, for the facts it was shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Helpful,
    Harmful,
    Neutral,
}

/// Applies an outcome to every fact of a retrieval; answers the weight each received.
pub fn apply(mem: &Memory, retrieval_id: &str, outcome: Outcome) -> Result<f64, String> {
    let items: String = mem
        .conn()
        .query_row("SELECT items FROM retrievals WHERE id = ?1", [retrieval_id], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    let ids: Vec<String> = serde_json::from_str(&items).map_err(|e| e.to_string())?;
    if ids.is_empty() {
        return Ok(0.0);
    }
    let weight = 1.0 / (ids.len() as f64).sqrt();
    let column = match outcome {
        Outcome::Helpful => "helpful",
        Outcome::Harmful => "harmful",
        Outcome::Neutral => "neutral",
    };
    for id in &ids {
        mem.conn()
            .execute(
                &format!("UPDATE facts SET {column} = {column} + ?2 WHERE id = ?1"),
                params![id, weight],
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(weight)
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
    fn credit_is_shared_and_weighted_down_by_the_number_of_items() {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        let ev = vec![EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        for n in 0..4 {
            mem.assert(
                &FactCandidate {
                    scope: Scope::Global,
                    subject: "s".into(),
                    statement: format!("fact number {n} about exports"),
                    trust: Trust::Verified,
                    sensitivity: "normal".into(),
                    world_from: Some(0),
                },
                &ev,
                &|_| Some(b"x".to_vec()),
                1,
            )
            .unwrap();
        }
        let c = crate::compile::compile(&mem, &Principal::Owner, &[], "exports", AsOf::now(10), "sess");
        assert_eq!(c.items.len(), 4);
        let w = apply(&mem, &c.retrieval_id, Outcome::Helpful).unwrap();
        assert!((w - 0.5).abs() < 1e-9, "1/sqrt(4)");
        let total: f64 = mem
            .conn()
            .query_row("SELECT sum(helpful) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert!((total - 2.0).abs() < 1e-9);
        assert!(apply(&mem, "R-none", Outcome::Neutral).is_err());
    }
}
