//! Rendering of the board views v1 serves: the public card, the board, Trash and the brainstorm drafts
//! (`swarmhub/board.py:263-439`, `task_management.py:178-191`, `brainstorm.py:217-229`).
//!
//! The domain derives everything a card shows that a [`View`] can answer. What it cannot is read here from the
//! journal: which cancellations a worker acknowledged, the recorded first actions of a card's run, and (computed
//! last, since it reads the finished card) what needs the owner's attention. Follow-up actions of a card are left
//! out until the publication package exports them (the same known gap as the run view's, `pipeline::public_run`).

use std::collections::BTreeSet;

use kordlet_domain::board::card::{BoardQuery, Doc, PublicInputs, RunAction};
use kordlet_domain::config::Config;
use kordlet_domain::entities::run::V1Entity;
use kordlet_domain::evidence_q::Live;
use kordlet_domain::{Rejection, View, attention, board, brainstorm, operator, pipeline, projects};
use kordlet_journal::{JournalError, ReadPool};
use kordlet_types::TsUs;
use rusqlite::params;
use serde_json::{Map, Value};

/// What a rendering reads: the view, the configuration, the time and the journal.
pub struct Reads<'a> {
    pub view: &'a dyn View,
    pub config: &'a Config,
    pub now: TsUs,
    pub readers: &'a ReadPool,
}

fn text<'v>(doc: &'v Doc, key: &str) -> &'v str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The job ids of every `job.cancel_acknowledged` event.
fn acknowledged(readers: &ReadPool) -> Result<BTreeSet<String>, JournalError> {
    readers.with(|conn| {
        let mut statement = conn.prepare_cached("SELECT payload FROM events WHERE type = 'job.cancel_acknowledged'")?;
        let rows = statement.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = BTreeSet::new();
        for payload in rows {
            if let Ok(Value::Object(body)) = serde_json::from_str::<Value>(&payload?)
                && let Some(id) = body.get("data").and_then(|d| d.get("job_id")).and_then(Value::as_str)
            {
                out.insert(id.to_string());
            }
        }
        Ok(out)
    })
}

/// The recorded first actions of a run (`worker.session.started`, `worker.command.started`), oldest first.
fn first_actions(readers: &ReadPool, run_id: &str) -> Result<Vec<RunAction>, JournalError> {
    let stream = kordlet_domain::view::v1_stream(Some(run_id));
    readers.with(|conn| {
        let mut statement = conn.prepare_cached(
            "SELECT ts_us, payload FROM events WHERE stream = ?1 AND v1_cursor IS NOT NULL \
             AND type IN ('worker.session.started', 'worker.command.started') ORDER BY v1_cursor",
        )?;
        let rows = statement.query_map(params![stream], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (ts, payload) = row?;
            let data = serde_json::from_str::<Value>(&payload)
                .ok()
                .and_then(|v| v.get("data").cloned())
                .unwrap_or(Value::Null);
            let field = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_string);
            out.push(RunAction {
                created_at: pipeline::v1_now(TsUs(ts)),
                job_id: field("job_id"),
                worker_id: field("worker_id"),
            });
        }
        Ok(out)
    })
}

/// The journal reads and retry advice a card's public shape needs.
pub fn inputs(r: &Reads<'_>, card: &Doc) -> PublicInputs {
    let id = text(card, "id");
    let mut inputs = PublicInputs::default();
    if !board::trash::lifecycle(r.view, id).is_empty() {
        inputs.acked = acknowledged(r.readers).unwrap_or_default();
    }
    let run = Some(text(card, "run_id"))
        .filter(|id| !id.is_empty())
        .and_then(|id| r.view.run(id));
    if let Some(run) = run {
        inputs.actions = first_actions(r.readers, run.id()).unwrap_or_default();
        inputs.retry = Some(operator::retry_advice(r.view, r.config, &run, None, r.now));
    }
    inputs
}

/// Adds v1's `attention` to a public card the domain rendered. v1 computes it last, from the finished card, and
/// only for a card that is neither in Trash, paused after a restore, nor managed elsewhere.
fn with_attention(r: &Reads<'_>, mut card: Doc) -> Doc {
    let skip = ["deleted_at", "restore_paused", "managed_externally"]
        .iter()
        .any(|key| card.get(*key).is_some_and(crate::dto::owner::truthy));
    if skip {
        return card;
    }
    let run = Some(text(&card, "run_id"))
        .filter(|id| !id.is_empty())
        .and_then(|id| r.view.run(id));
    let shown = Value::Object(card.clone());
    let advice = |view: &dyn View, config: &Config, run: &kordlet_domain::entities::run::Run, now: TsUs| {
        operator::retry_advice(view, config, run, None, now)
    };
    let found = attention::for_card(r.view, r.config, &shown, run.as_ref(), r.now, &advice);
    card.insert("attention".into(), found.unwrap_or(Value::Null));
    card
}

/// One card as the API shows it (`BoardManager.card`).
pub fn card_view(r: &Reads<'_>, card_id: &str) -> Result<Doc, Rejection> {
    let raw = board::card::raw_in(r.view, card_id)?;
    let shown = board::card::public(r.view, r.config, r.now, raw.clone(), &inputs(r, &raw))?;
    Ok(with_attention(r, shown))
}

/// The cards of a listing the domain rendered, each given its attention.
fn add_attention(r: &Reads<'_>, listing: &mut Value) {
    let Some(Value::Array(cards)) = listing.get_mut("cards") else {
        return;
    };
    for card in cards {
        if let Value::Object(map) = card {
            let done = with_attention(r, std::mem::take(map));
            *map = done;
        }
    }
}

/// `BoardManager.board`: a page of cards with the project's brainstorm drafts.
pub fn board_view(r: &Reads<'_>, query: &BoardQuery, drafts: &[Value]) -> Result<Value, Rejection> {
    let mut listing = board::card::board_listing(r.view, r.config, r.now, query, drafts, &|card| inputs(r, card))?;
    add_attention(r, &mut listing);
    Ok(listing)
}

/// `TaskManager.trash`: the deleted cards, newest first.
pub fn trash_view(r: &Reads<'_>, project: Option<&str>, allowed: Option<&[String]>) -> Result<Value, Rejection> {
    let mut listing = board::trash::trash_listing(r.view, r.config, r.now, project, allowed, &|card| inputs(r, card))?;
    add_attention(r, &mut listing);
    Ok(listing)
}

/// One brainstorm draft as the API shows it.
pub fn draft_view(r: &Reads<'_>, draft: &Doc) -> Result<Value, Rejection> {
    brainstorm::public(&Live, r.view, r.config, r.now, draft)
}

/// `BrainstormManager.list`: the drafts of a project (or of every project), newest first, hiding those of an
/// archived project and showing either the live drafts or the deleted ones. `drafts` are the stored documents; v1
/// orders by insertion, newest first, and the creation time stands in for it. IDEAS-01: the live drafts that hold the
/// idea of one card made on its own (`brainstorm::made_for_card`) are shown only with `cards`; Trash shows them.
pub fn drafts_view(
    r: &Reads<'_>,
    drafts: &[Doc],
    project: Option<&str>,
    allowed: Option<&[String]>,
    deleted: bool,
    cards: bool,
) -> Result<Vec<Value>, Rejection> {
    if let Some(project) = project {
        kordlet_domain::config::effective_project(r.view, r.config, project)?;
    }
    let archived: Map<String, Value> = projects::archived_projects(r.view);
    let mut kept: Vec<&Doc> = drafts
        .iter()
        .filter(|d| {
            let owner = text(d, "project");
            project.is_none_or(|p| p == owner)
                && allowed.is_none_or(|a| a.iter().any(|p| p == owner))
                && d.get("deleted_at").is_some_and(crate::dto::owner::truthy) == deleted
                && !archived.contains_key(owner)
                && (cards || deleted || !brainstorm::made_for_card(d))
        })
        .collect();
    kept.sort_by(|a, b| (text(b, "created_at"), text(b, "id")).cmp(&(text(a, "created_at"), text(a, "id"))));
    kept.into_iter().map(|d| draft_view(r, d)).collect()
}

/// A draft document as a plain object, from the typed entity.
pub fn draft_docs(docs: &[kordlet_types::EntityDoc]) -> Vec<Doc> {
    docs.iter()
        .filter_map(kordlet_domain::entities::brainstorm::Brainstorm::from_doc)
        .filter_map(|b| match b.to_v1() {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .collect()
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
    use kordlet_domain::view::MemView;
    use kordlet_types::TsUs;
    use serde_json::json;

    use super::*;

    fn draft(id: &str, project: &str, created: &str, deleted: bool) -> Doc {
        let mut value = json!({"id": id, "project": project, "title": "t", "status": "drafting", "revision": 1,
            "messages": [], "questions": [], "answers": {}, "created_at": created, "updated_at": created});
        if deleted {
            value["deleted_at"] = json!("2027-01-02T00:00:00+00:00");
        }
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn drafts_list_newest_first_inside_the_callers_scope() {
        let config = Config::from_v1(&json!({"projects": {"demo": {}, "other": {}}}));
        let view = MemView::new();
        let readers_dir = tempfile::tempdir().unwrap();
        let journal = kordlet_journal::Journal::open(
            readers_dir.path(),
            kordlet_journal::OpenOpts::new(std::sync::Arc::new(Fixed)),
        )
        .unwrap();
        let readers = journal.readers();
        let r = Reads {
            view: &view,
            config: &config,
            now: TsUs(0),
            readers: &readers,
        };
        let docs = vec![
            draft("b1", "demo", "2027-01-01T00:00:00+00:00", false),
            draft("b2", "demo", "2027-01-01T01:00:00+00:00", false),
            draft("b3", "other", "2027-01-01T02:00:00+00:00", false),
            draft("b4", "demo", "2027-01-01T03:00:00+00:00", true),
        ];
        let ids = |shown: Vec<Value>| {
            shown
                .iter()
                .map(|d| d["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(drafts_view(&r, &docs, None, None, false, false).unwrap()),
            ["b3", "b2", "b1"]
        );
        assert_eq!(
            ids(drafts_view(&r, &docs, Some("demo"), None, false, false).unwrap()),
            ["b2", "b1"]
        );
        let allowed = ["demo".to_string()];
        assert_eq!(
            ids(drafts_view(&r, &docs, None, Some(&allowed), false, false).unwrap()),
            ["b2", "b1"]
        );
        assert_eq!(ids(drafts_view(&r, &docs, None, None, true, false).unwrap()), ["b4"]);
        assert!(drafts_view(&r, &docs, Some("nope"), None, false, false).is_err());
    }

    // IDEAS-01: the draft that holds the idea of one card made on its own is listed only when asked for, and in Trash.
    #[test]
    fn the_drafts_of_single_card_ideas_are_listed_only_when_asked_for() {
        let config = Config::from_v1(&json!({"projects": {"demo": {}}}));
        let view = MemView::new();
        let readers_dir = tempfile::tempdir().unwrap();
        let journal = kordlet_journal::Journal::open(
            readers_dir.path(),
            kordlet_journal::OpenOpts::new(std::sync::Arc::new(Fixed)),
        )
        .unwrap();
        let readers = journal.readers();
        let r = Reads {
            view: &view,
            config: &config,
            now: TsUs(0),
            readers: &readers,
        };
        let mut card = draft("c1", "demo", "2027-01-01T01:00:00+00:00", false);
        card.insert("origin".into(), json!({"source": "card", "card_id": "card-1"}));
        let mut trashed = draft("c2", "demo", "2027-01-01T02:00:00+00:00", true);
        trashed.insert("origin".into(), json!({"source": "card", "card_id": "card-2"}));
        let docs = vec![draft("b1", "demo", "2027-01-01T00:00:00+00:00", false), card, trashed];
        let ids = |shown: Vec<Value>| {
            shown
                .iter()
                .map(|d| d["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(drafts_view(&r, &docs, None, None, false, false).unwrap()), ["b1"]);
        assert_eq!(
            ids(drafts_view(&r, &docs, None, None, false, true).unwrap()),
            ["c1", "b1"]
        );
        assert_eq!(ids(drafts_view(&r, &docs, None, None, true, false).unwrap()), ["c2"]);
    }

    struct Fixed;

    impl kordlet_types::Clock for Fixed {
        fn now(&self) -> TsUs {
            TsUs(0)
        }
        fn monotonic_us(&self) -> u64 {
            0
        }
        fn continuous_us(&self) -> u64 {
            0
        }
    }
}
