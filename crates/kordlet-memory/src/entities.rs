//! Entities (`ARCHITECTURE.md` 6.2): projects, repositories, modules, machines, services, cards. Facts connect them
//! through their subject (a fact whose subject is an entity's id or name is about that entity), and an entity's
//! `links` name the entities it is related to, which gives the light graph retrieval expands over (P6-02).
//!
//! Every entity has a scope and is read only where its scope may be read (`crate::acl`): a walk never passes
//! through another project's entity without a grant.

use rusqlite::{Connection, params};

use crate::acl::{Principal, Scope, check};

/// One entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub scope: Scope,
    /// The ids of related entities.
    pub links: Vec<String>,
}

/// Adds or replaces an entity.
pub fn upsert(conn: &Connection, e: &Entity) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO entities(id, kind, name, scope, links) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            e.id,
            e.kind,
            e.name,
            e.scope.key(),
            serde_json::to_string(&e.links).unwrap_or_else(|_| "[]".into())
        ],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Entity>> {
    let scope: String = r.get(3)?;
    let links: String = r.get(4)?;
    Ok(Scope::parse(&scope).map(|scope| Entity {
        id: r.get(0).unwrap_or_default(),
        kind: r.get(1).unwrap_or_default(),
        name: r.get(2).unwrap_or_default(),
        scope,
        links: serde_json::from_str(&links).unwrap_or_default(),
    }))
}

/// The entity `id`, if `principal` may read its scope.
pub fn get(conn: &Connection, principal: &Principal, id: &str) -> Option<Entity> {
    conn.query_row(
        "SELECT id, kind, name, scope, links FROM entities WHERE id = ?1",
        [id],
        row,
    )
    .ok()
    .flatten()
    .filter(|e| check(principal, &e.scope, None).is_ok())
}

/// The readable entities named by any of `names` (by id, or by name ignoring case), sorted by id.
pub fn named(conn: &Connection, principal: &Principal, names: &[String]) -> Vec<Entity> {
    let Ok(mut stmt) =
        conn.prepare("SELECT id, kind, name, scope, links FROM entities WHERE id = ?1 OR lower(name) = lower(?1)")
    else {
        return Vec::new();
    };
    let mut out: Vec<Entity> = Vec::new();
    for name in names {
        let found = stmt
            .query_map([name], row)
            .map(|rows| rows.flatten().flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        for e in found {
            if check(principal, &e.scope, None).is_ok() && !out.iter().any(|o| o.id == e.id) {
                out.push(e);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The entities within `hops` links of `seeds` (the seeds excluded) that `principal` may read, sorted by id. Links
/// are followed both ways; an entity outside the principal's scope is neither returned nor walked through.
pub fn neighbours(conn: &Connection, principal: &Principal, seeds: &[Entity], hops: usize) -> Vec<Entity> {
    let mut seen: std::collections::BTreeSet<String> = seeds.iter().map(|s| s.id.clone()).collect();
    let mut frontier: Vec<Entity> = seeds.to_vec();
    let mut out: Vec<Entity> = Vec::new();
    let Ok(mut back) = conn.prepare(
        "SELECT entities.id FROM entities, json_each(entities.links) WHERE json_each.value = ?1 ORDER BY entities.id",
    ) else {
        return Vec::new();
    };
    for _ in 0..hops {
        let mut next: Vec<Entity> = Vec::new();
        for e in &frontier {
            let mut ids = e.links.clone();
            ids.extend(
                back.query_map([&e.id], |r| r.get::<_, String>(0))
                    .map(|rows| rows.flatten().collect::<Vec<_>>())
                    .unwrap_or_default(),
            );
            ids.sort();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(n) = get(conn, principal, &id) {
                    next.push(n);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        out.extend(next.iter().cloned());
        frontier = next;
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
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
