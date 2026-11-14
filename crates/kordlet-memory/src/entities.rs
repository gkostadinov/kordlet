//! Entities (BUILD_PLAN P6-01): the named things memory's facts are about (a file, a service, a person's role, a
//! command), each linked to the facts that mention it. Retrieval expands a hit through them (P6-02, "entity-graph
//! expansion"): the facts that share an entity with a fact found by search are its neighbours.
//!
//! An entity is one row per (kind, name, scope), its id derived from those, so recording the same entity again
//! only adds links. Links are fact ids. Reading goes through the same scope rule as facts ([`crate::acl::check`]):
//! neighbours of a fact are only ever facts the reader may read.

use rusqlite::OptionalExtension;

use crate::acl::{Principal, Scope, check};
use crate::asof::AsOf;
use crate::facts::{Fact, Memory};

/// An entity and the facts linked to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub scope: Scope,
    pub links: Vec<String>,
}

/// Why an entity was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EntityError {
    #[error("an entity needs a kind of 1 to 40 and a name of 1 to 200 printable characters")]
    Invalid,
    #[error("no such fact: {0}")]
    UnknownFact(String),
    #[error("fact {0} is in another scope than the entity")]
    OtherScope(String),
    #[error("an entity links at most {MAX_LINKS} facts")]
    TooManyLinks,
    #[error("the store: {0}")]
    Store(String),
}

/// The most facts one entity links.
pub const MAX_LINKS: usize = 500;

fn printable(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}

/// The id of the entity `(kind, name, scope)`: stable, so recording it twice finds the same row.
pub fn id_of(kind: &str, name: &str, scope: &Scope) -> String {
    let digest = kordlet_types::hash::sha256_hex(format!("{kind}\n{name}\n{}", scope.key()).as_bytes());
    format!("E-{}", &digest[..12])
}

fn links_of(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// Records that the facts `facts` mention the entity `(kind, name)` of `scope`; answers its id. Every fact must
/// exist and be of the same scope, so a link never carries a fact into a scope it was not written for.
pub fn record(mem: &Memory, kind: &str, name: &str, scope: &Scope, facts: &[String]) -> Result<String, EntityError> {
    if !printable(kind, 40) || !printable(name, 200) {
        return Err(EntityError::Invalid);
    }
    for f in facts {
        let fact = mem.get(f).ok_or_else(|| EntityError::UnknownFact(f.clone()))?;
        if fact.scope != *scope {
            return Err(EntityError::OtherScope(f.clone()));
        }
    }
    let id = id_of(kind, name, scope);
    let mut links = get(mem, &id).map(|e| e.links).unwrap_or_default();
    for f in facts {
        if !links.contains(f) {
            links.push(f.clone());
        }
    }
    if links.len() > MAX_LINKS {
        return Err(EntityError::TooManyLinks);
    }
    links.sort();
    let encoded = serde_json::to_string(&links).map_err(|e| EntityError::Store(e.to_string()))?;
    mem.conn()
        .execute(
            "INSERT INTO entities(id, kind, name, scope, links) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET links = excluded.links",
            rusqlite::params![id, kind, name, scope.key(), encoded],
        )
        .map_err(|e| EntityError::Store(e.to_string()))?;
    Ok(id)
}

/// The entity `id`.
pub fn get(mem: &Memory, id: &str) -> Option<Entity> {
    mem.conn()
        .query_row(
            "SELECT id, kind, name, scope, links FROM entities WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|(id, kind, name, scope, links)| {
            Some(Entity {
                id,
                kind,
                name,
                scope: Scope::parse(&scope)?,
                links: links_of(&links),
            })
        })
}

/// The entities that link `fact`.
pub fn of_fact(mem: &Memory, fact: &str) -> Vec<Entity> {
    let Ok(mut stmt) = mem.conn().prepare(
        "SELECT id FROM entities WHERE EXISTS (SELECT 1 FROM json_each(entities.links) WHERE value = ?1) ORDER BY id",
    ) else {
        return Vec::new();
    };
    let ids: Vec<String> = stmt
        .query_map([fact], |r| r.get(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    ids.iter().filter_map(|id| get(mem, id)).collect()
}

/// The facts that share an entity with `fact`, other than `fact`, that `principal` may read and that are visible at
/// `as_of`; at most `limit`, in id order.
pub fn neighbours(mem: &Memory, principal: &Principal, fact: &str, as_of: AsOf, limit: usize) -> Vec<Fact> {
    let mut ids: Vec<String> = of_fact(mem, fact)
        .into_iter()
        .filter(|e| check(principal, &e.scope, None).is_ok())
        .flat_map(|e| e.links)
        .filter(|id| id != fact)
        .collect();
    ids.sort();
    ids.dedup();
    let mut out = Vec::new();
    for id in ids {
        if out.len() >= limit {
            break;
        }
        let Some(f) = mem.get(&id) else { continue };
        if check(principal, &f.scope, None).is_err() {
            continue;
        }
        let visible = mem
            .query(principal, &f.scope, None, as_of)
            .is_ok_and(|current| current.iter().any(|c| c.id == f.id));
        if visible {
            out.push(f);
        }
    }
    out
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
    use crate::evidence::EvidenceLink;
    use crate::facts::{FactCandidate, Trust};

    const NOW: i64 = 1_800_000_000_000_000;

    fn memory() -> (tempfile::TempDir, Memory) {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        (dir, Memory::new(conn))
    }

    fn fact(mem: &Memory, scope: Scope, subject: &str, statement: &str) -> String {
        let bytes = statement.as_bytes().to_vec();
        let link = EvidenceLink {
            locator: format!("file:{subject}.md"),
            sha256: kordlet_types::hash::sha256_hex(&bytes),
        };
        mem.assert(
            &FactCandidate {
                scope,
                subject: subject.into(),
                statement: statement.into(),
                trust: Trust::Verified,
                sensitivity: "normal".into(),
                world_from: None,
            },
            &[link],
            &|_| Some(bytes.clone()),
            NOW - 10,
        )
        .unwrap()
    }

    fn session(project: &str) -> Principal {
        Principal::Session {
            project: project.into(),
            machine: "m".into(),
            target: String::new(),
            task: String::new(),
            grants: Vec::new(),
        }
    }

    #[test]
    fn facts_that_share_an_entity_are_neighbours_and_recording_twice_only_adds_links() {
        let (_dir, mem) = memory();
        let demo = Scope::Project("demo".into());
        let a = fact(&mem, demo.clone(), "exporter", "the exporter writes CSV");
        let b = fact(&mem, demo.clone(), "exporter", "the exporter runs nightly");
        let c = fact(&mem, demo.clone(), "deploys", "staging deploys on merge");
        let id = record(&mem, "file", "src/export.rs", &demo, std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            record(&mem, "file", "src/export.rs", &demo, std::slice::from_ref(&b)).unwrap(),
            id
        );
        assert_eq!(get(&mem, &id).unwrap().links, vec![a.clone(), b.clone()]);
        let near: Vec<String> = neighbours(&mem, &session("demo"), &a, AsOf::now(NOW), 10)
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(near, vec![b.clone()]);
        assert!(neighbours(&mem, &session("demo"), &c, AsOf::now(NOW), 10).is_empty());
    }

    #[test]
    fn a_link_never_crosses_scopes_and_another_project_sees_no_neighbours() {
        let (_dir, mem) = memory();
        let demo = Scope::Project("demo".into());
        let other = Scope::Project("other".into());
        let a = fact(&mem, demo.clone(), "exporter", "the exporter writes CSV");
        let o = fact(&mem, other.clone(), "exporter", "the other exporter writes parquet");
        assert_eq!(
            record(&mem, "file", "src/export.rs", &demo, &[a.clone(), o.clone()]),
            Err(EntityError::OtherScope(o.clone()))
        );
        let b = fact(&mem, demo.clone(), "exporter", "the exporter runs nightly");
        record(&mem, "file", "src/export.rs", &demo, &[a.clone(), b]).unwrap();
        assert!(neighbours(&mem, &session("other"), &a, AsOf::now(NOW), 10).is_empty());
        assert_eq!(neighbours(&mem, &Principal::Owner, &a, AsOf::now(NOW), 10).len(), 1);
        assert_eq!(record(&mem, "", "x", &demo, &[]), Err(EntityError::Invalid));
        assert!(matches!(
            record(&mem, "file", "x", &demo, &["F-missing".into()]),
            Err(EntityError::UnknownFact(_))
        ));
    }
}
