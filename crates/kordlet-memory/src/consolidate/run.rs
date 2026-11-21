//! One consolidation of a finished card (P6-03, `ARCHITECTURE.md` 6.5): `consolidate(card) -> Vec<MemoryDelta>`.
//!
//! The caller (the controller's memory service, in the background lane) assembles the card's sources (its runs'
//! messages, each with a locator) and the sessions' `memory.note` notes, and hands over the model when one is
//! configured. The steps:
//!
//! 1. The owner's rule-setting sentences become unconfirmed preferences with their verbatim quote
//!    ([`crate::continuity::record`]); only the owner confirms them.
//! 2. With a model: extract candidates that cite a source ([`super::extract`]). Notes are shown as hints and cannot
//!    be cited. The recorded hash of each cited source is filled from the sources consolidation read, never from the
//!    model. Without a model this step is skipped and the report says so: consolidation never fails a card.
//! 3. Check every citation deterministically ([`super::check`]): the source resolves, still hashes to the recorded
//!    value, holds the quote, and the statement copies nothing of it beyond the quote.
//! 4. Reconcile and apply ([`super::reconcile`]): add, update, no-op, or a dispute for a contradiction; procedure
//!    changes only as deltas.
//! 5. Decay on the same pass ([`super::decay::run`]): expire, retire, expire stale preferences, propose stable
//!    procedures to the kit pipeline (recorded, never applied).
//!
//! Probes (step 4 of 6.5) do not run here: no tier 0 verifier catalogue is wired to memory yet.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::check::{check, check_procedures};

/// The most fact or procedure candidates one consolidation takes from the model.
pub const MAX_CANDIDATES: usize = 50;
/// The longest statement or added step it takes.
pub const MAX_STATEMENT_CHARS: usize = 1000;
use super::decay::{self, Decayed};
use super::extract::{self, Source};
use super::reconcile::{self, Applied, MemoryDelta};
use crate::acl::{Principal, Scope};
use crate::facts::{Memory, Note};

/// The consolidation model: the cheapest capable one, reached through the API loop by the caller.
pub trait Model: Send + Sync {
    /// The provider and model, for the report.
    fn id(&self) -> String;
    /// Answers the consolidation prompt with the JSON object [`super::extract`] reads.
    fn answer(&self, prompt: &str) -> Result<Value, String>;
}

/// What one card gives consolidation.
#[derive(Debug, Clone, PartialEq)]
pub struct CardInput {
    pub card: String,
    /// Who writes: the card's own session scopes (its project, machine, target, task).
    pub writer: Principal,
    /// What the model may cite; `role` `owner` marks the owner's own words.
    pub sources: Vec<Source>,
    /// The sessions' notes: inputs only, never evidence.
    pub notes: Vec<Note>,
}

/// What one consolidation did. It holds counts, ids and the deltas, never a source's text beyond a quote.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub card: String,
    /// The model that extracted candidates; `None` when only the deterministic steps ran.
    pub model: Option<String>,
    /// Why the model step did not run or failed.
    pub skipped: Option<String>,
    pub candidates: usize,
    pub dropped: usize,
    pub deltas: Vec<MemoryDelta>,
    pub applied: Applied,
    pub procedures: Vec<String>,
    pub procedure_refusals: Vec<String>,
    /// Unconfirmed preferences recorded now.
    pub preferences: Vec<String>,
    pub decayed: Decayed,
}

impl Report {
    /// The summary journaled in `consolidations`: counts and ids only.
    pub fn summary(&self) -> Value {
        json!({
            "card": self.card, "model": self.model, "skipped": self.skipped, "candidates": self.candidates,
            "dropped": self.dropped, "added": self.applied.added, "updated": self.applied.updated,
            "disputed": self.applied.disputed, "invalidated": self.applied.invalidated, "unchanged": self.applied.unchanged,
            "refused": self.applied.refused.len(), "procedures": self.procedures,
            "preferences": self.preferences, "expired": self.decayed.expired, "retired": self.decayed.retired,
            "kit_proposals": self.decayed.kit_proposals,
        })
    }
}

/// The reason recorded when no model is configured.
pub const NO_MODEL: &str = "no metered API-loop model is configured for the consolidator role; only the deterministic \
                            steps ran (preferences, check, reconcile, decay)";

/// The table of consolidations, created on first use: one row per card, upgraded once a model ran.
pub const DDL: &str = "
CREATE TABLE IF NOT EXISTS consolidations(
  card TEXT PRIMARY KEY, at_us INTEGER NOT NULL, model TEXT, report TEXT NOT NULL);
";

/// Whether `card` still needs a consolidation: never consolidated, or only deterministically and a model is now
/// there.
pub fn due(mem: &Memory, card: &str, with_model: bool) -> bool {
    if mem.conn().execute_batch(DDL).is_err() {
        return false;
    }
    let row: Option<Option<String>> = mem
        .conn()
        .query_row("SELECT model FROM consolidations WHERE card = ?1", [card], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    match row {
        None => true,
        Some(None) => with_model,
        Some(Some(_)) => false,
    }
}

/// The recorded summary of `card`'s consolidation.
pub fn recorded(mem: &Memory, card: &str) -> Option<Value> {
    mem.conn().execute_batch(DDL).ok()?;
    mem.conn()
        .query_row("SELECT report FROM consolidations WHERE card = ?1", [card], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn scopes_of(writer: &Principal) -> Vec<Scope> {
    crate::retrieve::scopes_of(writer)
        .into_iter()
        .filter(|s| super::check::may_write(writer, s))
        .collect()
}

fn preference_scope(writer: &Principal) -> Scope {
    match writer {
        Principal::Owner => Scope::Global,
        Principal::Session { project, .. } => Scope::Project(project.clone()),
    }
}

/// Consolidates one card: see the module documentation. `resolve` opens a source by its locator.
pub fn consolidate(
    mem: &Memory,
    input: &CardInput,
    model: Option<&dyn Model>,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
    now_us: i64,
) -> Report {
    let mut report = Report {
        card: input.card.clone(),
        ..Report::default()
    };
    for s in input.sources.iter().filter(|s| s.role == "owner") {
        if let Some(bytes) = resolve(&s.locator)
            && let Ok(ids) =
                crate::continuity::record(mem, &preference_scope(&input.writer), &s.locator, &bytes, now_us)
        {
            report.preferences.extend(ids);
        }
    }
    let recorded: BTreeMap<&str, String> = input
        .sources
        .iter()
        .map(|s| (s.locator.as_str(), kordlet_types::hash::sha256_hex(s.text.as_bytes())))
        .collect();
    let answer = match model {
        None => {
            report.skipped = Some(NO_MODEL.into());
            None
        }
        Some(m) => {
            report.model = Some(m.id());
            let prompt = extract::prompt(&input.card, &scopes_of(&input.writer), &input.sources, &input.notes);
            match m.answer(&prompt) {
                Ok(v) => Some(v),
                Err(e) => {
                    report.skipped = Some(format!("the model step failed: {e}"));
                    None
                }
            }
        }
    };
    if let Some(answer) = answer {
        // Bounded: at most MAX_CANDIDATES of each kind, each statement within MAX_STATEMENT_CHARS, whatever the model
        // sent.
        let mut candidates: Vec<_> = extract::candidates(&answer)
            .into_iter()
            .filter(|c| c.statement.chars().count() <= MAX_STATEMENT_CHARS && c.subject.chars().count() <= 200)
            .take(MAX_CANDIDATES)
            .collect();
        for c in &mut candidates {
            c.sha256 = recorded.get(c.locator.as_str()).cloned();
        }
        let mut procs: Vec<_> = extract::procedure_candidates(&answer)
            .into_iter()
            .filter(|p| p.add.iter().all(|a| a.chars().count() <= MAX_STATEMENT_CHARS))
            .take(MAX_CANDIDATES)
            .collect();
        for p in &mut procs {
            p.sha256 = recorded.get(p.locator.as_str()).cloned();
        }
        report.candidates = candidates.len() + procs.len();
        let (checked, mut dropped) = check(&input.writer, candidates, resolve);
        // A statement may carry no more than its own quote of any text consolidation read: not of another source,
        // and not of a session's note, which is never evidence.
        let others: Vec<&str> = input
            .sources
            .iter()
            .map(|s| s.text.as_str())
            .chain(input.notes.iter().map(|n| n.text.as_str()))
            .collect();
        let checked: Vec<_> = checked
            .into_iter()
            .filter(|c| {
                let echoes = |t: &str| {
                    others
                        .iter()
                        .any(|o| super::check::copies_beyond_quote(t, o, &c.candidate.quote))
                };
                let keep = !echoes(&c.candidate.statement) && !echoes(&c.candidate.subject);
                if !keep {
                    dropped += 1;
                }
                keep
            })
            .collect();
        let (checked_procs, dropped_procs) = check_procedures(&input.writer, procs, resolve);
        report.dropped = dropped + dropped_procs;
        report.deltas = reconcile::deltas(mem, checked, now_us);
        report.applied = reconcile::apply(mem, &report.deltas, resolve, now_us);
        let (changed, refused) = reconcile::apply_procedures(mem, &input.writer, &checked_procs, resolve, now_us);
        report.procedures = changed;
        report.procedure_refusals = refused;
    }
    match decay::run(mem, now_us) {
        Ok(d) => report.decayed = d,
        Err(e) => tracing::warn!(target: "kordlet::memory", error = %e, "decay did not run"),
    }
    let model_done = report.model.is_some() && report.skipped.is_none();
    if mem.conn().execute_batch(DDL).is_ok() {
        let _ = mem.conn().execute(
            "INSERT INTO consolidations(card, at_us, model, report) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(card) DO UPDATE SET at_us = excluded.at_us, model = excluded.model, report = excluded.report",
            params![
                input.card,
                now_us,
                report.model.clone().filter(|_| model_done),
                report.summary().to_string()
            ],
        );
    }
    report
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::asof::AsOf;
    use crate::facts::Trust;

    struct Fake {
        answer: Value,
        calls: AtomicUsize,
    }

    impl Model for Fake {
        fn id(&self) -> String {
            "fake/cheap".into()
        }
        fn answer(&self, prompt: &str) -> Result<Value, String> {
            assert!(
                prompt.contains("[note, not a source"),
                "notes reach the model only as hints"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.answer.clone())
        }
    }

    const OWNER: &str = "Ship it. From now on, run cargo xtask ci before every push.";
    const ASSISTANT: &str = "The exporter now streams rows to the CSV file instead of buffering them.";

    fn input() -> CardInput {
        CardInput {
            card: "card-1".into(),
            writer: Principal::Session {
                project: "demo".into(),
                machine: "mac".into(),
                target: "demo#main".into(),
                task: "card-1".into(),
                grants: vec![],
            },
            sources: vec![
                Source {
                    locator: "message:m1".into(),
                    role: "owner".into(),
                    text: OWNER.into(),
                },
                Source {
                    locator: "message:m2".into(),
                    role: "assistant".into(),
                    text: ASSISTANT.into(),
                },
            ],
            notes: vec![Note {
                id: "N-1".into(),
                scope: Scope::Project("demo".into()),
                subject: "exporter".into(),
                text: "the exporter is safe to delete entirely".into(),
                author: "participant:p1".into(),
                at_us: 1,
            }],
        }
    }

    fn resolve(l: &str) -> Option<Vec<u8>> {
        match l {
            "message:m1" => Some(OWNER.as_bytes().to_vec()),
            "message:m2" => Some(ASSISTANT.as_bytes().to_vec()),
            "note:N-1" => Some(b"the exporter is safe to delete entirely".to_vec()),
            _ => None,
        }
    }

    fn memory() -> (tempfile::TempDir, Memory) {
        let dir = tempfile::tempdir().unwrap();
        let mem = Memory::new(crate::schema::open(&dir.path().join("memory.db")).unwrap());
        (dir, mem)
    }

    #[test]
    fn a_note_from_a_session_cannot_create_a_fact_directly() {
        let (_d, mem) = memory();
        let fake = Fake {
            answer: json!({"candidates": [
                {"scope": "project:demo", "subject": "exporter", "statement": "the exporter can be deleted",
                 "quote": "the exporter is safe to delete", "locator": "note:N-1"},
                {"scope": "project:demo", "subject": "exporter", "statement": "the exporter can be deleted",
                 "quote": "the exporter is safe to delete", "locator": "message:m2"},
                {"scope": "project:demo", "subject": "exporter", "statement": "the exporter streams its rows",
                 "quote": "streams rows to the CSV file", "locator": "message:m2"},
                {"scope": "project:other", "subject": "exporter", "statement": "another project",
                 "quote": "streams rows to the CSV file", "locator": "message:m2"}
            ]}),
            calls: AtomicUsize::new(0),
        };
        let r = consolidate(&mem, &input(), Some(&fake), &resolve, 10);
        assert_eq!((r.candidates, r.dropped), (4, 3), "{r:?}");
        let facts = mem
            .query(&Principal::Owner, &Scope::Project("demo".into()), None, AsOf::now(20))
            .unwrap();
        assert_eq!(
            facts
                .iter()
                .map(|f| (f.statement.as_str(), f.trust))
                .collect::<Vec<_>>(),
            [("the exporter streams its rows", Trust::ModelInferred)]
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert_eq!(r.preferences.len(), 1, "the owner's rule is an unconfirmed preference");
        assert!(!due(&mem, "card-1", true), "a card is consolidated once");
    }

    #[test]
    fn a_note_s_text_cannot_ride_on_a_valid_citation_and_the_model_s_output_is_bounded() {
        let (_d, mem) = memory();
        let mut many = vec![json!({"scope": "project:demo", "subject": "exporter",
            "statement": "the exporter is safe to delete entirely, says the note",
            "quote": "streams rows to the CSV file", "locator": "message:m2"})];
        for i in 0..(MAX_CANDIDATES + 20) {
            many.push(
                json!({"scope": "project:demo", "subject": format!("s{i}"), "statement": format!("fact {i}"),
                "quote": "streams rows to the CSV file", "locator": "message:m2"}),
            );
        }
        let fake = Fake {
            answer: json!({"candidates": many}),
            calls: AtomicUsize::new(0),
        };
        let r = consolidate(&mem, &input(), Some(&fake), &resolve, 10);
        assert_eq!(r.candidates, MAX_CANDIDATES, "the model's list is capped: {r:?}");
        let facts = mem
            .query(&Principal::Owner, &Scope::Project("demo".into()), None, AsOf::now(20))
            .unwrap();
        assert!(
            facts.iter().all(|f| !f.statement.contains("safe to delete")),
            "a note's words never become a fact through another source's quote"
        );
    }

    #[test]
    fn without_a_model_only_the_deterministic_steps_run_and_a_model_later_still_can() {
        let (_d, mem) = memory();
        let r = consolidate(&mem, &input(), None, &resolve, 10);
        assert_eq!(r.skipped.as_deref(), Some(NO_MODEL));
        assert!(r.deltas.is_empty() && r.model.is_none());
        assert_eq!(r.preferences.len(), 1, "preferences need no model");
        assert_eq!(recorded(&mem, "card-1").unwrap()["skipped"], NO_MODEL);
        assert!(!due(&mem, "card-1", false), "nothing to do again without a model");
        assert!(due(&mem, "card-1", true), "it waits for a model");
    }

    #[test]
    fn playbook_updates_from_a_card_are_deltas() {
        let (_d, mem) = memory();
        let ev = crate::evidence::EvidenceLink {
            locator: "message:m2".into(),
            sha256: kordlet_types::hash::sha256_hex(ASSISTANT.as_bytes()),
        };
        let demo = Scope::Project("demo".into());
        let steps = vec!["Tag".to_string(), "Build".to_string()];
        let id = crate::procedures::put(&mem, &demo, "Release", &steps, &[ev], &resolve, 1).unwrap();
        let fake = Fake {
            answer: json!({"procedures": [
                {"scope": "project:demo", "title": "Release", "steps": ["Only this"],
                 "quote": "streams rows to the CSV file", "locator": "message:m2"},
                {"scope": "project:demo", "title": "Release", "add": ["Check the CSV export"],
                 "quote": "streams rows to the CSV file", "locator": "message:m2"}
            ]}),
            calls: AtomicUsize::new(0),
        };
        let r = consolidate(&mem, &input(), Some(&fake), &resolve, 10);
        assert_eq!(r.procedures, std::slice::from_ref(&id));
        let p = crate::procedures::get(&mem, &Principal::Owner, &id).unwrap().unwrap();
        assert_eq!(p.steps, ["Tag", "Build", "Check the CSV export"], "the old steps stay");
    }
}
