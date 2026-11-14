//! Retrieval (P6-02): facts relevant to a question, by FTS5 BM25 over their statements, after the scope check.
//!
//! Every hit is checked against the reader's scope (`crate::acl`) and its sensitivity ([`may_read`]) before anything
//! is rendered: a fact of another project never appears without a grant, a `private` fact only in its own scope, a
//! `secret` one never in a session. The check runs before the limit, so hidden facts never crowd out readable ones.
//! Hits are visible at the as-of point, deduplicated by statement, best first. [`expand`] adds the facts about the
//! entities the question names and their neighbours in the entity graph (`crate::entities`), under the same checks.

use crate::acl::{Principal, Scope, check};
use crate::asof::{AsOf, visible};
use crate::facts::{Fact, Memory};

/// A fact that matched, with its BM25 rank (lower is better, as SQLite reports it; infinite for a fact found by
/// entity-graph expansion rather than by its text).
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub fact: Fact,
    pub rank: f64,
}

/// The words of a question as an FTS5 query: letters and digits only, joined with OR, so no input is FTS syntax.
pub fn fts_query(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(|w| format!("\"{}\"", w.to_lowercase()))
        .collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

/// The most index rows one search looks at, readable or not.
pub const MAX_SCANNED: usize = 5_000;
const PAGE: usize = 256;

/// Whether `principal` may read `fact` by its sensitivity: `normal` anywhere it may read the scope, `private` only in
/// the session's own (non-global, ungranted) scope, `secret` (or anything unknown) only by the owner.
pub fn may_read(principal: &Principal, fact: &Fact) -> bool {
    if check(principal, &fact.scope, None).is_err() {
        return false;
    }
    match (principal, fact.sensitivity.as_str()) {
        (Principal::Owner, _) | (_, "normal") => true,
        (Principal::Session { .. }, "private") => fact.scope != Scope::Global,
        _ => false,
    }
}

/// The facts matching `question` that `principal` may read, visible at `as_of`, best first, at most `limit`.
pub fn search(mem: &Memory, principal: &Principal, question: &str, as_of: AsOf, limit: usize) -> Vec<Hit> {
    let Some(q) = fts_query(question) else {
        return Vec::new();
    };
    let Ok(mut stmt) = mem.conn().prepare(
        "SELECT fact_id, bm25(memory_fts) FROM memory_fts WHERE memory_fts MATCH ?1 ORDER BY 2, 1 LIMIT ?2 OFFSET ?3",
    ) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    let mut offset = 0usize;
    while out.len() < limit && offset < MAX_SCANNED {
        let rows: Vec<(String, f64)> = stmt
            .query_map(rusqlite::params![q, PAGE as i64, offset as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        if rows.is_empty() {
            break;
        }
        offset += rows.len();
        for (id, rank) in rows {
            let Some(fact) = mem.get(&id) else { continue };
            if !may_read(principal, &fact) || !visible(as_of, fact.system, fact.world) {
                continue;
            }
            if !seen.insert(fact.statement.clone()) {
                continue;
            }
            out.push(Hit { fact, rank });
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// The words of a question that may name an entity: whitespace-separated, trimmed of punctuation at either end,
/// lower case, longer than two characters, first occurrence only.
fn entity_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text.split_whitespace() {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if w.chars().count() > 2 && !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// Entity-graph expansion: the facts about the entities the question names and about their neighbours within
/// `hops` links of them and of the entities the `hits` are about, that `principal` may read at `as_of`, not already
/// among the hits (by statement), in a stable order (entity id, then the fact's recording time and id), at most
/// `limit`. The scope and sensitivity checks run before a fact is taken, as in [`search`].
pub fn expand(
    mem: &Memory,
    principal: &Principal,
    question: &str,
    hits: &[Hit],
    as_of: AsOf,
    hops: usize,
    limit: usize,
) -> Vec<Hit> {
    if limit == 0 {
        return Vec::new();
    }
    let conn = mem.conn();
    let named = crate::entities::named(conn, principal, &entity_words(question));
    let mut subjects: Vec<String> = hits.iter().map(|h| h.fact.subject.clone()).collect();
    subjects.sort();
    subjects.dedup();
    let mut seeds = named.clone();
    for e in crate::entities::named(conn, principal, &subjects) {
        if !seeds.iter().any(|s| s.id == e.id) {
            seeds.push(e);
        }
    }
    seeds.sort_by(|a, b| a.id.cmp(&b.id));
    let mut targets = named;
    for n in crate::entities::neighbours(conn, principal, &seeds, hops) {
        if !targets.iter().any(|t| t.id == n.id) {
            targets.push(n);
        }
    }
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM facts WHERE (subject = ?1 OR lower(subject) = lower(?2)) AND tombstone IS NULL
         ORDER BY system_from_us, id",
    ) else {
        return Vec::new();
    };
    let mut seen: std::collections::BTreeSet<String> = hits.iter().map(|h| h.fact.statement.clone()).collect();
    let mut out = Vec::new();
    for t in &targets {
        let ids: Vec<String> = stmt
            .query_map(rusqlite::params![t.id, t.name], |r| r.get(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        for id in ids {
            let Some(fact) = mem.get(&id) else { continue };
            if !may_read(principal, &fact) || !visible(as_of, fact.system, fact.world) {
                continue;
            }
            if !seen.insert(fact.statement.clone()) {
                continue;
            }
            out.push(Hit {
                fact,
                rank: f64::INFINITY,
            });
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

/// The scope keys a session reads, for callers that list them.
pub fn scopes_of(principal: &Principal) -> Vec<Scope> {
    match principal {
        Principal::Owner => vec![Scope::Global],
        Principal::Session {
            project,
            machine,
            target,
            task,
            ..
        } => vec![
            Scope::Global,
            Scope::Project(project.clone()),
            Scope::Machine(machine.clone()),
            Scope::Target(target.clone()),
            Scope::Task(task.clone()),
        ],
    }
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
    use crate::acl::Grant;
    use crate::entities::{Entity, upsert};
    use crate::evidence::EvidenceLink;
    use crate::facts::{FactCandidate, Trust};

    fn add(mem: &Memory, scope: Scope, subject: &str, statement: &str, sensitivity: &str) -> String {
        let ev = vec![EvidenceLink {
            locator: "l".into(),
            sha256: kordlet_types::hash::sha256_hex(b"x"),
        }];
        mem.assert(
            &FactCandidate {
                scope,
                subject: subject.into(),
                statement: statement.into(),
                trust: Trust::Verified,
                sensitivity: sensitivity.into(),
                world_from: Some(0),
            },
            &ev,
            &|_: &str| Some(b"x".to_vec()),
            10,
        )
        .unwrap()
    }

    fn store() -> (tempfile::TempDir, Memory) {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        (dir, mem)
    }

    fn session(grants: Vec<Grant>) -> Principal {
        Principal::Session {
            project: "demo".into(),
            machine: "m".into(),
            target: "t".into(),
            task: "c".into(),
            grants,
        }
    }

    #[test]
    fn a_question_never_becomes_full_text_syntax() {
        assert_eq!(
            fts_query("NEAR(\"a\" b*) OR csv-export: x"),
            Some("\"near\" OR \"csv\" OR \"export\"".to_string())
        );
        assert_eq!(fts_query("a b ?"), None);
    }

    #[test]
    fn search_checks_scope_and_sensitivity_before_the_limit() {
        let (_d, mem) = store();
        // Many hidden hits rank first; the readable ones must still be found.
        for n in 0..40 {
            add(
                &mem,
                Scope::Project("secret".into()),
                "x",
                &format!("deploy deploy deploy {n}"),
                "normal",
            );
        }
        add(&mem, Scope::Global, "x", "secret deploy keys live elsewhere", "secret");
        add(&mem, Scope::Global, "x", "a private deploy note", "private");
        add(
            &mem,
            Scope::Project("demo".into()),
            "x",
            "a private demo deploy note",
            "private",
        );
        add(
            &mem,
            Scope::Project("demo".into()),
            "x",
            "deploy runs from main",
            "normal",
        );
        add(
            &mem,
            Scope::Project("demo".into()),
            "x",
            "deploy runs from main",
            "normal",
        );
        let grant = Grant {
            project: "secret".into(),
            digest: "d".into(),
        };
        for principal in [session(vec![]), session(vec![grant])] {
            let hits = search(&mem, &principal, "deploy", AsOf::now(100), 3);
            let texts: Vec<&str> = hits.iter().map(|h| h.fact.statement.as_str()).collect();
            assert_eq!(texts.len(), 2, "{texts:?}");
            assert!(texts.contains(&"deploy runs from main"), "deduplicated by statement");
            assert!(
                texts.contains(&"a private demo deploy note"),
                "private in its own scope"
            );
            assert!(
                texts.iter().all(|t| !t.starts_with("deploy deploy")),
                "a grant needs its digest"
            );
        }
        let owner = search(&mem, &Principal::Owner, "deploy", AsOf::now(100), 100);
        assert_eq!(owner.len(), 44);
        assert_eq!(
            search(&mem, &Principal::Owner, "deploy", AsOf::now(5), 100),
            vec![],
            "nothing was recorded yet"
        );
    }

    #[test]
    fn search_is_deterministic_for_a_fixed_store() {
        let (_d, mem) = store();
        for n in 0..20 {
            add(&mem, Scope::Global, "x", &format!("cargo build step {n}"), "normal");
        }
        let a = search(&mem, &Principal::Owner, "cargo build", AsOf::now(100), 10);
        let b = search(&mem, &Principal::Owner, "cargo build", AsOf::now(100), 10);
        assert_eq!(a, b);
        assert_eq!(a.len(), 10);
        assert!(a.windows(2).all(|w| w[0].rank <= w[1].rank));
    }

    #[test]
    fn expansion_follows_links_within_scope_and_adds_nothing_twice() {
        let (_d, mem) = store();
        let conn = mem.conn();
        let entity = |id: &str, name: &str, project: &str, links: &[&str]| Entity {
            id: id.into(),
            kind: "module".into(),
            name: name.into(),
            scope: Scope::Project(project.into()),
            links: links.iter().map(|l| l.to_string()).collect(),
        };
        upsert(conn, &entity("E-api", "api", "demo", &["E-store", "E-other"])).unwrap();
        upsert(conn, &entity("E-store", "store", "demo", &[])).unwrap();
        upsert(conn, &entity("E-cli", "cli", "demo", &["E-api"])).unwrap();
        upsert(conn, &entity("E-other", "other", "secret", &["E-far"])).unwrap();
        upsert(conn, &entity("E-far", "far", "demo", &[])).unwrap();
        let demo = || Scope::Project("demo".into());
        add(&mem, demo(), "api", "the api serves JSON over loopback", "normal");
        add(&mem, demo(), "store", "the store keeps one SQLite file", "normal");
        add(&mem, demo(), "E-cli", "the cli parses flags with clap", "normal");
        add(
            &mem,
            Scope::Project("secret".into()),
            "other",
            "the other project's secret",
            "normal",
        );
        add(&mem, demo(), "far", "far is reachable only through other", "normal");
        let p = session(vec![]);
        let hits = search(&mem, &p, "loopback JSON", AsOf::now(100), 10);
        assert_eq!(hits.len(), 1);
        let more = expand(&mem, &p, "loopback JSON", &hits, AsOf::now(100), 1, 10);
        let texts: Vec<&str> = more.iter().map(|h| h.fact.statement.as_str()).collect();
        assert_eq!(
            texts,
            vec!["the cli parses flags with clap", "the store keeps one SQLite file"],
            "both directions, sorted by entity id; the hit is not repeated; another project is not walked"
        );
        assert!(more.iter().all(|h| h.rank.is_infinite()));
        let named = expand(&mem, &p, "what does the Store do?", &[], AsOf::now(100), 0, 10);
        assert_eq!(named.len(), 1, "an entity the question names, case ignored");
        assert_eq!(
            expand(&mem, &p, "api", &[], AsOf::now(100), 2, 1).len(),
            1,
            "the limit holds"
        );
        let deep = expand(&mem, &p, "api", &[], AsOf::now(100), 3, 10);
        assert!(deep.iter().all(|h| !h.fact.statement.contains("far is reachable")));
        let owner = expand(&mem, &Principal::Owner, "api", &[], AsOf::now(100), 2, 10);
        assert!(owner.iter().any(|h| h.fact.statement.contains("far is reachable")));
    }
}
