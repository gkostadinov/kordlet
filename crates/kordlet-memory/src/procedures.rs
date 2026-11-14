//! Procedures (BUILD_PLAN P6-01): how something is done here, as ordered steps (a release checklist, how a
//! project's flaky test is rerun). Consolidation keeps them up to date (P6-03, "playbook updates are deltas, never
//! rewrites") and stable ones become kit proposals, never self-promoting.
//!
//! A procedure is written like a fact: only with evidence that exists and hashes to the recorded value
//! ([`crate::evidence::verify`]), and read only within the reader's scope ([`crate::acl::check`]). An update is a
//! delta against the current steps: steps added, steps removed by their exact text; a delta whose removal names a
//! step that is not there is refused instead of rewriting the procedure.

use rusqlite::OptionalExtension;

use crate::acl::{Denied, Principal, Scope, check};
use crate::evidence::{EvidenceLink, verify};
use crate::facts::{Memory, Rejected};

/// A procedure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Procedure {
    pub id: String,
    pub scope: Scope,
    pub title: String,
    pub steps: Vec<String>,
    pub updated_us: i64,
}

/// A change to a procedure's steps: `remove` names current steps by their exact text; `add` appends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delta {
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

/// The most steps one procedure holds, and the longest step.
pub const MAX_STEPS: usize = 50;
pub const MAX_STEP_CHARS: usize = 1000;

fn step_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= MAX_STEP_CHARS && !s.contains(['\n', '\r'])
}

/// The id of the procedure titled `title` in `scope`.
pub fn id_of(scope: &Scope, title: &str) -> String {
    let digest = kordlet_types::hash::sha256_hex(format!("{}\n{title}", scope.key()).as_bytes());
    format!("P-{}", &digest[..12])
}

fn store(mem: &Memory, p: &Procedure, evidence: &[EvidenceLink]) -> Result<(), Rejected> {
    let steps = serde_json::to_string(&p.steps).map_err(|e| Rejected::Store(e.to_string()))?;
    // The procedure and its evidence are one write: a procedure is never stored without the evidence it cites.
    let conn = mem
        .conn()
        .unchecked_transaction()
        .map_err(|e| Rejected::Store(e.to_string()))?;
    conn.execute(
        "INSERT INTO procedures(id, scope, title, steps, updated_us) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET steps = excluded.steps, updated_us = excluded.updated_us",
        rusqlite::params![p.id, p.scope.key(), p.title, steps, p.updated_us],
    )
    .map_err(|e| Rejected::Store(e.to_string()))?;
    for link in evidence {
        conn.execute(
            "INSERT OR REPLACE INTO procedure_evidence(procedure_id, locator, sha256) VALUES(?1, ?2, ?3)",
            rusqlite::params![p.id, link.locator, link.sha256],
        )
        .map_err(|e| Rejected::Store(e.to_string()))?;
    }
    conn.commit().map_err(|e| Rejected::Store(e.to_string()))
}

/// Writes a new procedure, or answers the existing one's id unchanged when one of that title is already in
/// `scope` (change it with [`update`]).
pub fn put(
    mem: &Memory,
    scope: &Scope,
    title: &str,
    steps: &[String],
    evidence: &[EvidenceLink],
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
    now_us: i64,
) -> Result<String, Rejected> {
    if title.trim().is_empty() || title.chars().count() > 200 || title.chars().any(char::is_control) {
        return Err(Rejected::Store(
            "a procedure needs a title of 1 to 200 printable characters".into(),
        ));
    }
    if steps.is_empty() || steps.len() > MAX_STEPS || !steps.iter().all(|s| step_ok(s)) {
        return Err(Rejected::Store(format!(
            "a procedure has 1 to {MAX_STEPS} one-line steps of at most {MAX_STEP_CHARS} characters"
        )));
    }
    verify(evidence, resolve)?;
    let id = id_of(scope, title);
    if get_any(mem, &id).is_some() {
        return Ok(id);
    }
    let p = Procedure {
        id: id.clone(),
        scope: scope.clone(),
        title: title.to_string(),
        steps: steps.to_vec(),
        updated_us: now_us,
    };
    store(mem, &p, evidence)?;
    Ok(id)
}

/// Applies `delta` to procedure `id` for `principal`, which must be allowed its scope, with evidence for the change;
/// answers the new steps.
pub fn update(
    mem: &Memory,
    principal: &Principal,
    id: &str,
    delta: &Delta,
    evidence: &[EvidenceLink],
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
    now_us: i64,
) -> Result<Vec<String>, Rejected> {
    let mut p = get_any(mem, id).ok_or(Rejected::Unknown)?;
    check(principal, &p.scope, None)?;
    verify(evidence, resolve)?;
    for r in &delta.remove {
        let at = p
            .steps
            .iter()
            .position(|s| s == r)
            .ok_or_else(|| Rejected::Store(format!("no step {r:?} to remove; a delta never rewrites")))?;
        p.steps.remove(at);
    }
    for a in &delta.add {
        if !step_ok(a) {
            return Err(Rejected::Store("a step is one line of at most 1000 characters".into()));
        }
        if !p.steps.contains(a) {
            p.steps.push(a.clone());
        }
    }
    if p.steps.is_empty() || p.steps.len() > MAX_STEPS {
        return Err(Rejected::Store(format!("a procedure keeps 1 to {MAX_STEPS} steps")));
    }
    p.updated_us = now_us;
    store(mem, &p, evidence)?;
    Ok(p.steps)
}

fn get_any(mem: &Memory, id: &str) -> Option<Procedure> {
    mem.conn()
        .query_row(
            "SELECT id, scope, title, steps, updated_us FROM procedures WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|(id, scope, title, steps, updated_us)| {
            Some(Procedure {
                id,
                scope: Scope::parse(&scope)?,
                title,
                steps: serde_json::from_str(&steps).ok()?,
                updated_us,
            })
        })
}

/// Procedure `id`, if `principal` may read its scope.
pub fn get(mem: &Memory, principal: &Principal, id: &str) -> Result<Option<Procedure>, Denied> {
    match get_any(mem, id) {
        Some(p) => {
            check(principal, &p.scope, None)?;
            Ok(Some(p))
        }
        None => Ok(None),
    }
}

/// The procedures of `scope`, by title, if `principal` may read it.
pub fn list(mem: &Memory, principal: &Principal, scope: &Scope) -> Result<Vec<Procedure>, Denied> {
    check(principal, scope, None)?;
    let Ok(mut stmt) = mem
        .conn()
        .prepare("SELECT id FROM procedures WHERE scope = ?1 ORDER BY title")
    else {
        return Ok(Vec::new());
    };
    let ids: Vec<String> = stmt
        .query_map([scope.key()], |r| r.get(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    Ok(ids.iter().filter_map(|id| get_any(mem, id)).collect())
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

    const NOW: i64 = 1_800_000_000_000_000;

    fn memory() -> (tempfile::TempDir, Memory) {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        (dir, Memory::new(conn))
    }

    fn evidence(text: &str) -> (Vec<EvidenceLink>, Vec<u8>) {
        let bytes = text.as_bytes().to_vec();
        (
            vec![EvidenceLink {
                locator: "file:RELEASING.md".into(),
                sha256: kordlet_types::hash::sha256_hex(&bytes),
            }],
            bytes,
        )
    }

    fn steps(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn a_procedure_needs_real_evidence_and_changes_only_by_deltas() {
        let (_dir, mem) = memory();
        let demo = Scope::Project("demo".into());
        let (ev, bytes) = evidence("release: tag, build, publish");
        let wrong = |_: &str| Some(b"something else".to_vec());
        assert!(put(&mem, &demo, "Release", &steps(&["Tag"]), &ev, &wrong, NOW).is_err());
        let right = |_: &str| Some(bytes.clone());
        let id = put(&mem, &demo, "Release", &steps(&["Tag", "Build"]), &ev, &right, NOW).unwrap();
        // Writing it again keeps it as it is.
        assert_eq!(
            put(&mem, &demo, "Release", &steps(&["Other"]), &ev, &right, NOW).unwrap(),
            id
        );
        let delta = Delta {
            add: steps(&["Publish"]),
            remove: steps(&["Build"]),
        };
        assert_eq!(
            update(&mem, &Principal::Owner, &id, &delta, &ev, &right, NOW + 1).unwrap(),
            steps(&["Tag", "Publish"])
        );
        let rewrite = Delta {
            add: steps(&["Anything"]),
            remove: steps(&["A step that is not there"]),
        };
        assert!(update(&mem, &Principal::Owner, &id, &rewrite, &ev, &right, NOW + 2).is_err());
        assert_eq!(get_any(&mem, &id).unwrap().steps, steps(&["Tag", "Publish"]));
    }

    #[test]
    fn another_project_cannot_read_a_procedure() {
        let (_dir, mem) = memory();
        let demo = Scope::Project("demo".into());
        let (ev, bytes) = evidence("x");
        let right = |_: &str| Some(bytes.clone());
        let id = put(&mem, &demo, "Release", &steps(&["Tag"]), &ev, &right, NOW).unwrap();
        let other = Principal::Session {
            project: "other".into(),
            machine: "m".into(),
            target: String::new(),
            task: String::new(),
            grants: Vec::new(),
        };
        assert!(get(&mem, &other, &id).is_err());
        assert!(list(&mem, &other, &demo).is_err());
        assert_eq!(list(&mem, &Principal::Owner, &demo).unwrap().len(), 1);
    }
}
