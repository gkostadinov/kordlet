//! Facts (`ARCHITECTURE.md` 6, P6-01): what Kordlet knows, with evidence, trust, sensitivity and two time axes.
//!
//! [`Memory::assert`] adds a fact only with evidence that exists and hashes to the recorded value. A fact is never
//! edited in place: [`Memory::supersede`] closes the old fact's system window and opens the new one; an owner-stated
//! fact cannot be superseded by a model-inferred one. [`Memory::invalidate`] closes a fact's world window with a
//! reason; [`Memory::dispute`] marks two facts as contradicting each other for the owner to settle; [`Memory::purge`]
//! (owner only) removes a fact's content and evidence and leaves a tombstone hash. [`Memory::query`] answers the facts
//! of a scope visible at a point on both axes (`crate::asof`), after the ACL check (`crate::acl`).

use rusqlite::{Connection, OptionalExtension, params};

use crate::acl::{Denied, Principal, Scope, check};
use crate::asof::{AsOf, visible};
use crate::evidence::{EvidenceError, EvidenceLink, verify};

/// How much a fact is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// The owner said it.
    OwnerStated,
    /// Checked against the world (a probe, a test, the code).
    Verified,
    /// A model inferred it from evidence.
    ModelInferred,
    /// From a source Kordlet does not control; never pinned into a prompt.
    UntrustedSource,
}

impl Trust {
    pub fn as_str(self) -> &'static str {
        match self {
            Trust::OwnerStated => "owner_stated",
            Trust::Verified => "verified",
            Trust::ModelInferred => "model_inferred",
            Trust::UntrustedSource => "untrusted_source",
        }
    }

    pub fn parse(s: &str) -> Option<Trust> {
        [
            Trust::OwnerStated,
            Trust::Verified,
            Trust::ModelInferred,
            Trust::UntrustedSource,
        ]
        .into_iter()
        .find(|t| t.as_str() == s)
    }
}

/// A fact to assert.
#[derive(Debug, Clone, PartialEq)]
pub struct FactCandidate {
    pub scope: Scope,
    pub subject: String,
    pub statement: String,
    pub trust: Trust,
    /// `normal`, `private`, `secret`.
    pub sensitivity: String,
    /// When it started to hold, microseconds; `None` is now.
    pub world_from: Option<i64>,
}

/// A stored fact.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub id: String,
    pub scope: Scope,
    pub subject: String,
    pub statement: String,
    pub trust: Trust,
    pub sensitivity: String,
    pub system: (i64, Option<i64>),
    pub world: (i64, Option<i64>),
    pub supersedes: Option<String>,
    pub disputed_with: Option<String>,
    pub valid_rev: i64,
}

/// Why a write was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Rejected {
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    #[error("an owner-stated fact cannot be superseded by a {0} one")]
    OwnerStated(&'static str),
    #[error("no such fact")]
    Unknown,
    #[error("only the owner may purge memory")]
    NotOwner,
    #[error("the fact is no longer current")]
    NotCurrent,
    #[error(transparent)]
    Denied(#[from] Denied),
    #[error("a note needs a subject of 1 to 200 characters and a text of 1 to 4000")]
    InvalidNote,
    #[error("this author already has {MAX_NOTES_PER_AUTHOR} notes waiting for consolidation")]
    TooManyNotes,
    #[error("the store: {0}")]
    Store(String),
}

/// The most notes one author keeps; consolidation reads them and the owner can clear them.
pub const MAX_NOTES_PER_AUTHOR: i64 = 500;

/// What a session asked memory to remember. A note is never a fact: consolidation may turn it into a candidate,
/// which needs evidence like any other before it is asserted.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub id: String,
    pub scope: Scope,
    pub subject: String,
    pub text: String,
    /// Who wrote it (`participant:<id>`, `session:<id>`, `owner`).
    pub author: String,
    pub at_us: i64,
}

fn store(e: rusqlite::Error) -> Rejected {
    Rejected::Store(e.to_string())
}

/// The fact store.
pub struct Memory {
    conn: Connection,
}

impl Memory {
    pub fn new(conn: Connection) -> Memory {
        Memory { conn }
    }

    /// The connection, for the retrieval and credit modules of this crate.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn next_id(&self, now_us: i64, statement: &str) -> String {
        let n: i64 = self
            .conn
            .query_row("SELECT count(*) FROM facts", [], |r| r.get(0))
            .unwrap_or(0);
        let digest = kordlet_types::hash::sha256_hex(format!("{now_us}:{n}:{statement}").as_bytes());
        format!("F-{}", &digest[..12])
    }

    fn insert(
        &self,
        c: &FactCandidate,
        evidence: &[EvidenceLink],
        supersedes: Option<&str>,
        now_us: i64,
    ) -> Result<String, Rejected> {
        let id = self.next_id(now_us, &c.statement);
        self.conn
            .execute(
                "INSERT INTO facts(id, scope, subject, statement, trust, origin, sensitivity, system_from_us,
                 world_from_us, supersedes) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    c.scope.key(),
                    c.subject,
                    c.statement,
                    c.trust.as_str(),
                    c.sensitivity,
                    now_us,
                    c.world_from.unwrap_or(now_us),
                    supersedes
                ],
            )
            .map_err(store)?;
        for e in evidence {
            self.conn
                .execute(
                    "INSERT INTO fact_evidence(fact_id, locator, sha256) VALUES (?1, ?2, ?3)",
                    params![id, e.locator, e.sha256],
                )
                .map_err(store)?;
        }
        self.conn
            .execute(
                "INSERT INTO memory_fts(fact_id, statement) VALUES (?1, ?2)",
                params![id, c.statement],
            )
            .map_err(store)?;
        Ok(id)
    }

    /// Adds a fact with evidence that exists and hashes to its recorded value.
    pub fn assert(
        &self,
        c: &FactCandidate,
        evidence: &[EvidenceLink],
        resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
        now_us: i64,
    ) -> Result<String, Rejected> {
        verify(evidence, resolve)?;
        self.insert(c, evidence, None, now_us)
    }

    /// The fact `id`, whatever its windows.
    pub fn get(&self, id: &str) -> Option<Fact> {
        self.conn
            .query_row(
                "SELECT id, scope, subject, statement, trust, sensitivity, system_from_us, system_to_us, world_from_us,
                 world_to_us, supersedes, disputed_with, valid_rev FROM facts WHERE id = ?1 AND tombstone IS NULL",
                [id],
                row_to_fact,
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Replaces a current fact: closes its system window at `now` and adds the new one, with its own evidence. An
    /// owner-stated fact is superseded only by another owner-stated one.
    pub fn supersede(
        &self,
        old: &str,
        c: &FactCandidate,
        evidence: &[EvidenceLink],
        resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
        now_us: i64,
    ) -> Result<String, Rejected> {
        let current = self.get(old).ok_or(Rejected::Unknown)?;
        if current.system.1.is_some() {
            return Err(Rejected::NotCurrent);
        }
        if current.trust == Trust::OwnerStated && c.trust != Trust::OwnerStated {
            return Err(Rejected::OwnerStated(c.trust.as_str()));
        }
        verify(evidence, resolve)?;
        self.conn
            .execute("UPDATE facts SET system_to_us = ?2 WHERE id = ?1", params![old, now_us])
            .map_err(store)?;
        self.insert(c, evidence, Some(old), now_us)
    }

    /// Closes a fact's world window at `now`: it no longer holds.
    pub fn invalidate(&self, id: &str, reason: &str, now_us: i64) -> Result<(), Rejected> {
        let n = self
            .conn
            .execute(
                "UPDATE facts SET world_to_us = ?2, invalid_reason = ?3, valid_rev = valid_rev + 1
                 WHERE id = ?1 AND tombstone IS NULL",
                params![id, now_us, reason],
            )
            .map_err(store)?;
        if n == 0 { Err(Rejected::Unknown) } else { Ok(()) }
    }

    /// Marks two facts as contradicting each other, for the owner to settle.
    pub fn dispute(&self, a: &str, b: &str) -> Result<(), Rejected> {
        if self.get(a).is_none() || self.get(b).is_none() {
            return Err(Rejected::Unknown);
        }
        for (x, y) in [(a, b), (b, a)] {
            self.conn
                .execute("UPDATE facts SET disputed_with = ?2 WHERE id = ?1", params![x, y])
                .map_err(store)?;
        }
        Ok(())
    }

    /// Removes a fact's content and evidence (owner only), leaving a tombstone: the hash of what was removed.
    pub fn purge(&self, principal: &Principal, id: &str) -> Result<String, Rejected> {
        if *principal != Principal::Owner {
            return Err(Rejected::NotOwner);
        }
        let fact = self.get(id).ok_or(Rejected::Unknown)?;
        let tombstone = kordlet_types::hash::sha256_hex(format!("{}\n{}", fact.subject, fact.statement).as_bytes());
        // The fact and every predecessor it superseded: an older wording of the same thing goes with it.
        let mut chain = vec![(id.to_string(), tombstone.clone())];
        let mut next = fact.supersedes.clone();
        while let Some(prev) = next.take() {
            if chain.iter().any(|(c, _)| *c == prev) {
                break;
            }
            let Some(p) = self.get(&prev) else { break };
            let t = kordlet_types::hash::sha256_hex(format!("{}\n{}", p.subject, p.statement).as_bytes());
            next = p.supersedes.clone();
            chain.push((prev, t));
        }
        for (fid, t) in &chain {
            self.conn
                .execute(
                    "UPDATE facts SET subject = '', statement = '', tombstone = ?2 WHERE id = ?1",
                    params![fid, t],
                )
                .map_err(store)?;
            self.conn
                .execute("DELETE FROM fact_evidence WHERE fact_id = ?1", [fid])
                .map_err(store)?;
            self.conn
                .execute("DELETE FROM memory_fts WHERE fact_id = ?1", [fid])
                .map_err(store)?;
        }
        Ok(tombstone)
    }

    /// The facts of `scope` visible at `as_of`, if `principal` may read the scope (`digest` for a grant).
    pub fn query(
        &self,
        principal: &Principal,
        scope: &Scope,
        digest: Option<&str>,
        as_of: AsOf,
    ) -> Result<Vec<Fact>, Denied> {
        check(principal, scope, digest)?;
        let mut stmt = match self.conn.prepare(
            "SELECT id, scope, subject, statement, trust, sensitivity, system_from_us, system_to_us, world_from_us,
             world_to_us, supersedes, disputed_with, valid_rev FROM facts WHERE scope = ?1 AND tombstone IS NULL
             ORDER BY system_from_us, id",
        ) {
            Ok(s) => s,
            Err(_) => return Ok(Vec::new()),
        };
        let facts = stmt
            .query_map([scope.key()], row_to_fact)
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        Ok(facts
            .into_iter()
            .filter(|f| visible(as_of, f.system, f.world))
            .collect())
    }

    /// Keeps a note in `scope`. A session notes only into its own project, machine, target or task, never into
    /// global memory or another project, grant or not.
    pub fn note(
        &self,
        principal: &Principal,
        scope: &Scope,
        subject: &str,
        text: &str,
        author: &str,
        now_us: i64,
    ) -> Result<String, Rejected> {
        let (subject, text) = (subject.trim(), text.trim());
        if !(1..=200).contains(&subject.chars().count()) || !(1..=4000).contains(&text.chars().count()) {
            return Err(Rejected::InvalidNote);
        }
        if matches!(principal, Principal::Session { .. }) && *scope == Scope::Global {
            return Err(Denied(scope.key()).into());
        }
        check(principal, scope, None)?;
        let mine: i64 = self
            .conn
            .query_row("SELECT count(*) FROM notes WHERE author = ?1", [author], |r| r.get(0))
            .map_err(store)?;
        if mine >= MAX_NOTES_PER_AUTHOR {
            return Err(Rejected::TooManyNotes);
        }
        let n: i64 = self
            .conn
            .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
            .map_err(store)?;
        let digest = kordlet_types::hash::sha256_hex(format!("{now_us}:{n}:{author}:{text}").as_bytes());
        let id = format!("N-{}", &digest[..12]);
        self.conn
            .execute(
                "INSERT INTO notes(id, scope, subject, text, author, at_us) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, scope.key(), subject, text, author, now_us],
            )
            .map_err(store)?;
        Ok(id)
    }

    /// The newest notes, at most `limit`, of `scope` or of every scope `principal` may read (a session: its own
    /// scopes and global ones, never through a grant).
    pub fn notes(&self, principal: &Principal, scope: Option<&Scope>, limit: usize) -> Result<Vec<Note>, Denied> {
        if let Some(s) = scope {
            check(principal, s, None)?;
        }
        let keys: Option<Vec<String>> = match (scope, principal) {
            (Some(s), _) => Some(vec![s.key()]),
            (None, Principal::Owner) => None,
            (None, session) => Some(crate::retrieve::scopes_of(session).iter().map(Scope::key).collect()),
        };
        let mut sql = String::from("SELECT id, scope, subject, text, author, at_us FROM notes");
        let mut args: Vec<String> = Vec::new();
        if let Some(keys) = &keys {
            let marks: Vec<String> = (1..=keys.len()).map(|i| format!("?{i}")).collect();
            sql.push_str(&format!(" WHERE scope IN ({})", marks.join(", ")));
            args.extend(keys.iter().cloned());
        }
        sql.push_str(&format!(" ORDER BY at_us DESC, id DESC LIMIT {}", limit.min(10_000)));
        let Ok(mut stmt) = self.conn.prepare(&sql) else {
            return Ok(Vec::new());
        };
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map(|rows| rows.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter_map(|(id, key, subject, text, author, at_us)| {
                let scope = Scope::parse(&key)?;
                Some(Note {
                    id,
                    scope,
                    subject,
                    text,
                    author,
                    at_us,
                })
            })
            .collect())
    }

    /// The current facts that contradict another current fact, each pair once, for the owner to settle.
    pub fn disputes(&self, limit: usize) -> Vec<(Fact, Fact)> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, disputed_with FROM facts WHERE disputed_with IS NOT NULL AND id < disputed_with
             AND tombstone IS NULL AND system_to_us IS NULL ORDER BY system_from_us DESC, id",
        ) else {
            return Vec::new();
        };
        let pairs: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        pairs
            .into_iter()
            .filter_map(|(a, b)| {
                let (a, b) = (self.get(&a)?, self.get(&b)?);
                (b.system.1.is_none() && b.disputed_with.as_deref() == Some(a.id.as_str())).then_some((a, b))
            })
            .take(limit)
            .collect()
    }

    /// A purged fact's tombstone.
    pub fn tombstone(&self, id: &str) -> Option<String> {
        self.conn
            .query_row("SELECT tombstone FROM facts WHERE id = ?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .ok()
            .flatten()
    }
}

fn row_to_fact(r: &rusqlite::Row<'_>) -> rusqlite::Result<Fact> {
    let scope: String = r.get(1)?;
    let trust: String = r.get(4)?;
    // A scope that does not parse is never read as global: the row is not a fact anyone but a repair sees.
    let scope = Scope::parse(&scope).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, "unparseable scope".into())
    })?;
    Ok(Fact {
        id: r.get(0)?,
        scope,
        subject: r.get(2)?,
        statement: r.get(3)?,
        trust: Trust::parse(&trust).unwrap_or(Trust::UntrustedSource),
        sensitivity: r.get(5)?,
        system: (r.get(6)?, r.get(7)?),
        world: (r.get(8)?, r.get(9)?),
        supersedes: r.get(10)?,
        disputed_with: r.get(11)?,
        valid_rev: r.get(12)?,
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

    fn memory() -> (tempfile::TempDir, Memory) {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        (dir, Memory::new(conn))
    }

    fn evidence(text: &str) -> (Vec<EvidenceLink>, impl Fn(&str) -> Option<Vec<u8>>) {
        let bytes = text.as_bytes().to_vec();
        let link = EvidenceLink {
            locator: "file:notes.md@abc".into(),
            sha256: kordlet_types::hash::sha256_hex(&bytes),
        };
        (vec![link], move |l: &str| {
            (l == "file:notes.md@abc").then(|| bytes.clone())
        })
    }

    fn candidate(statement: &str, trust: Trust) -> FactCandidate {
        FactCandidate {
            scope: Scope::Project("demo".into()),
            subject: "exporter".into(),
            statement: statement.into(),
            trust,
            sensitivity: "normal".into(),
            world_from: None,
        }
    }

    #[test]
    fn a_fact_needs_real_evidence_and_a_superseded_fact_is_visible_only_in_its_window() {
        let (_d, m) = memory();
        let (ev, resolve) = evidence("the exporter writes CSV");
        assert!(matches!(
            m.assert(&candidate("x", Trust::Verified), &[], &resolve, 10),
            Err(Rejected::Evidence(EvidenceError::None))
        ));
        let old = m
            .assert(&candidate("writes CSV", Trust::Verified), &ev, &resolve, 10)
            .unwrap();
        let new = m
            .supersede(
                &old,
                &candidate("writes CSV and JSON", Trust::Verified),
                &ev,
                &resolve,
                20,
            )
            .unwrap();
        let at = |s: i64| {
            m.query(
                &Principal::Owner,
                &Scope::Project("demo".into()),
                None,
                AsOf { system: s, world: s },
            )
            .unwrap()
            .into_iter()
            .map(|f| f.statement)
            .collect::<Vec<_>>()
        };
        assert_eq!(at(15), ["writes CSV"]);
        assert_eq!(at(25), ["writes CSV and JSON"]);
        assert_eq!(m.get(&new).unwrap().supersedes.as_deref(), Some(old.as_str()));
        assert_eq!(
            m.supersede(&old, &candidate("again", Trust::Verified), &ev, &resolve, 30),
            Err(Rejected::NotCurrent)
        );
    }

    #[test]
    fn an_owner_preference_is_not_superseded_by_a_model_and_a_purge_leaves_a_tombstone() {
        let (_d, m) = memory();
        let (ev, resolve) = evidence("prefer small commits");
        let owner = m
            .assert(&candidate("prefer small commits", Trust::OwnerStated), &ev, &resolve, 1)
            .unwrap();
        assert_eq!(
            m.supersede(
                &owner,
                &candidate("prefer big commits", Trust::ModelInferred),
                &ev,
                &resolve,
                2
            ),
            Err(Rejected::OwnerStated("model_inferred"))
        );
        let session = Principal::Session {
            project: "demo".into(),
            machine: "m".into(),
            target: "t".into(),
            task: "c".into(),
            grants: vec![],
        };
        assert_eq!(m.purge(&session, &owner), Err(Rejected::NotOwner));
        let stone = m.purge(&Principal::Owner, &owner).unwrap();
        assert_eq!(m.tombstone(&owner), Some(stone));
        assert!(m.get(&owner).is_none(), "only the tombstone is left");
        let fts: i64 = m
            .conn
            .query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
        // A purge takes the older wordings the fact superseded with it.
        let old = m
            .assert(&candidate("deploys on Fridays", Trust::ModelInferred), &ev, &resolve, 3)
            .unwrap();
        let new = m
            .supersede(
                &old,
                &candidate("deploys on Thursdays", Trust::ModelInferred),
                &ev,
                &resolve,
                4,
            )
            .unwrap();
        m.purge(&Principal::Owner, &new).unwrap();
        assert!(m.tombstone(&old).is_some(), "the predecessor is purged too");
        let fts: i64 = m
            .conn
            .query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
    }

    #[test]
    fn invalidation_closes_the_world_window_and_disputes_link_both_facts() {
        let (_d, m) = memory();
        let (ev, resolve) = evidence("e");
        let a = m
            .assert(&candidate("uses Python 3.11", Trust::Verified), &ev, &resolve, 1)
            .unwrap();
        let b = m
            .assert(&candidate("uses Python 3.12", Trust::ModelInferred), &ev, &resolve, 2)
            .unwrap();
        m.dispute(&a, &b).unwrap();
        assert_eq!(m.get(&a).unwrap().disputed_with.as_deref(), Some(b.as_str()));
        m.invalidate(&a, "the project moved to 3.12", 5).unwrap();
        let now = m
            .query(&Principal::Owner, &Scope::Project("demo".into()), None, AsOf::now(6))
            .unwrap();
        assert_eq!(now.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), [b.as_str()]);
        let session = Principal::Session {
            project: "other".into(),
            machine: "m".into(),
            target: "t".into(),
            task: "c".into(),
            grants: vec![],
        };
        assert!(
            m.query(&session, &Scope::Project("demo".into()), None, AsOf::now(6))
                .is_err()
        );
    }

    #[test]
    fn a_note_is_never_a_fact_and_a_session_notes_only_into_its_own_scopes() {
        let (_d, m) = memory();
        let session = Principal::Session {
            project: "demo".into(),
            machine: "mac".into(),
            target: "t".into(),
            task: "c1".into(),
            grants: vec![crate::acl::Grant {
                project: "other".into(),
                digest: "d".into(),
            }],
        };
        let demo = Scope::Project("demo".into());
        let id = m
            .note(
                &session,
                &demo,
                "exporter",
                "the exporter now writes JSON too",
                "participant:p1",
                5,
            )
            .unwrap();
        assert!(id.starts_with("N-"));
        let facts: i64 = m
            .conn()
            .query_row("SELECT count(*) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(facts, 0, "a note creates no fact");
        assert!(crate::retrieve::search(&m, &session, "exporter JSON", AsOf::now(6), 10).is_empty());
        for scope in [Scope::Global, Scope::Project("other".into())] {
            assert!(matches!(
                m.note(&session, &scope, "s", "t", "participant:p1", 6),
                Err(Rejected::Denied(_))
            ));
        }
        assert!(matches!(
            m.note(&session, &demo, " ", "t", "participant:p1", 6),
            Err(Rejected::InvalidNote)
        ));
        assert!(
            m.note(&Principal::Owner, &Scope::Global, "owner", "a global note", "owner", 7)
                .is_ok()
        );
        let seen = m.notes(&session, None, 10).unwrap();
        assert_eq!(seen.len(), 2, "a session sees its own scopes' notes and global ones");
        assert_eq!(m.notes(&Principal::Owner, None, 10).unwrap().len(), 2);
        assert!(m.notes(&session, Some(&Scope::Project("other".into())), 10).is_err());
        for i in 1..MAX_NOTES_PER_AUTHOR {
            m.note(&session, &demo, "s", &format!("note {i}"), "participant:p1", 10 + i)
                .unwrap();
        }
        assert!(matches!(
            m.note(&session, &demo, "s", "one too many", "participant:p1", 9_999),
            Err(Rejected::TooManyNotes)
        ));
        assert_eq!(
            m.notes(&session, None, 5).unwrap().len(),
            5,
            "the limit is applied by the query"
        );
    }

    #[test]
    fn disputes_list_each_current_pair_once() {
        let (_d, m) = memory();
        let (ev, resolve) = evidence("the exporter writes CSV");
        let a = m
            .assert(&candidate("writes CSV", Trust::Verified), &ev, &resolve, 10)
            .unwrap();
        let b = m
            .assert(&candidate("writes JSON", Trust::Verified), &ev, &resolve, 11)
            .unwrap();
        assert!(m.disputes(10).is_empty());
        m.dispute(&a, &b).unwrap();
        let pairs = m.disputes(10);
        assert_eq!(pairs.len(), 1);
        let ids = [pairs[0].0.id.clone(), pairs[0].1.id.clone()];
        assert!(ids.contains(&a) && ids.contains(&b));
    }
}
