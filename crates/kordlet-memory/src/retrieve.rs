//! Retrieval (P6-02): facts relevant to a question, by FTS5 BM25 over their statements, after the scope check.
//!
//! Every hit is checked against the reader's scope (`crate::acl`) before anything is rendered: a fact of another
//! project never appears without a grant. Hits are visible at the as-of point, deduplicated by statement, best first.

use crate::acl::{Principal, Scope, check};
use crate::asof::{AsOf, visible};
use crate::facts::{Fact, Memory};

/// A fact that matched, with its BM25 rank (lower is better, as SQLite reports it).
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

/// The facts matching `question` that `principal` may read, visible at `as_of`, best first, at most `limit`.
pub fn search(mem: &Memory, principal: &Principal, question: &str, as_of: AsOf, limit: usize) -> Vec<Hit> {
    let Some(q) = fts_query(question) else {
        return Vec::new();
    };
    let Ok(mut stmt) = mem
        .conn()
        .prepare("SELECT fact_id, bm25(memory_fts) FROM memory_fts WHERE memory_fts MATCH ?1 ORDER BY 2, 1 LIMIT ?2")
    else {
        return Vec::new();
    };
    let rows: Vec<(String, f64)> = stmt
        .query_map(rusqlite::params![q, (limit * 4) as i64], |r| Ok((r.get(0)?, r.get(1)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (id, rank) in rows {
        let Some(fact) = mem.get(&id) else { continue };
        if check(principal, &fact.scope, None).is_err() || !visible(as_of, fact.system, fact.world) {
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
