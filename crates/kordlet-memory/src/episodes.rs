//! Episodes (P6-01): one per closed phase, written from journal events as phases close.
//!
//! Three kinds of phase close in the journal: a step (`job.succeeded`, `job.failed`, `job.blocked`), a run
//! (`run.completed`, `run.failed`, `run.blocked`, `run.cancelled`) and a card (`card.completed`, `card.deleted`).
//! [`episode_of`] turns such an event into an episode that holds only identifiers and references: the run, the step
//! or card, the event's journal sequence. It never copies text from the event (an agent's summary, an owner's message,
//! a title): summaries are filled later by the consolidator, and private transcript content never enters memory here.
//!
//! The controller's memory service feeds the journal through [`ingest`], which writes a batch's episodes and the
//! writer's watermark ([`WATERMARK`]) in one transaction. An episode's id is its event's sequence, and the insert
//! ignores one already there, so a restart that reads an event again, or a batch replayed after a crash between the
//! episodes and the watermark, writes nothing twice; and resuming from the watermark misses nothing written while
//! the service was down. An event whose project is unknown (its run or card is gone) closes no episode: an episode
//! without a project could not be scoped (`acl`).

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// One closed phase.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    pub id: String,
    pub project: String,
    pub run_id: String,
    pub step_id: String,
    /// The step's stage, or `run` or `card` for a run or a card.
    pub stage: String,
    /// `succeeded`, `failed`, `blocked`; `completed`, `cancelled`; `deleted`.
    pub outcome: String,
    /// `journal:<seq>`, `run:<id>`, `step:<id>`, `card:<id>`.
    pub refs: Vec<String>,
    pub at_us: i64,
}

/// The name of the episode writer's watermark in `memory_cursors`.
pub const WATERMARK: &str = "episodes";

/// What a journal event closes, before its project is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closes {
    Step { run_id: String, step_id: String },
    Run { run_id: String },
    Card { card_id: String, run_id: String },
}

fn data_str<'v>(e: &'v kordlet_types::Envelope, key: &str) -> &'v str {
    e.payload
        .get("data")
        .and_then(|d| d.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn run_of(e: &kordlet_types::Envelope) -> String {
    e.payload
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// What `e` closes, if it closes a phase, and with what outcome.
pub fn closes(e: &kordlet_types::Envelope) -> Option<(Closes, &'static str)> {
    let outcome = match e.kind.as_str() {
        "job.succeeded" => "succeeded",
        "job.failed" => "failed",
        "job.blocked" => "blocked",
        "run.completed" => "completed",
        "run.failed" => "failed",
        "run.blocked" => "blocked",
        "run.cancelled" => "cancelled",
        "card.completed" => "completed",
        "card.deleted" => "deleted",
        _ => return None,
    };
    let what = match e.kind.split('.').next() {
        Some("job") => {
            let step_id = data_str(e, "job_id");
            if step_id.is_empty() {
                return None;
            }
            Closes::Step {
                run_id: run_of(e),
                step_id: step_id.to_string(),
            }
        }
        Some("run") => {
            let run_id = run_of(e);
            if run_id.is_empty() {
                return None;
            }
            Closes::Run { run_id }
        }
        _ => {
            let card_id = data_str(e, "card_id");
            if card_id.is_empty() {
                return None;
            }
            Closes::Card {
                card_id: card_id.to_string(),
                run_id: run_of(e),
            }
        }
    };
    Some((what, outcome))
}

/// The episode a journal event closes, if it closes one. `project` is the project of the run or card, which the event
/// does not always carry.
pub fn episode_of(e: &kordlet_types::Envelope, project: &str) -> Option<Episode> {
    let (what, outcome) = closes(e)?;
    let journal = format!("journal:{}", e.seq);
    let (run_id, step_id, stage, refs) = match what {
        Closes::Step { run_id, step_id } => (
            run_id.clone(),
            step_id.clone(),
            data_str(e, "stage").to_string(),
            vec![journal, format!("run:{run_id}"), format!("step:{step_id}")],
        ),
        Closes::Run { run_id } => (
            run_id.clone(),
            String::new(),
            "run".to_string(),
            vec![journal, format!("run:{run_id}")],
        ),
        Closes::Card { card_id, run_id } => {
            let mut refs = vec![journal, format!("card:{card_id}")];
            if !run_id.is_empty() {
                refs.push(format!("run:{run_id}"));
            }
            (run_id, String::new(), "card".to_string(), refs)
        }
    };
    Some(Episode {
        id: format!("E-{}", e.seq),
        project: project.to_string(),
        run_id,
        step_id,
        stage,
        outcome: outcome.to_string(),
        refs,
        at_us: e.ts.0,
    })
}

/// Stores an episode; the same episode again changes nothing. Answers whether it was new.
pub fn record(conn: &Connection, ep: &Episode) -> Result<bool, String> {
    conn.execute(
        "INSERT OR IGNORE INTO episodes(id, project, run_id, step_id, stage, outcome, refs, at_us)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            ep.id,
            ep.project,
            ep.run_id,
            ep.step_id,
            ep.stage,
            ep.outcome,
            json!(ep.refs).to_string(),
            ep.at_us
        ],
    )
    .map(|n| n > 0)
    .map_err(|e| e.to_string())
}

/// The episode writer's watermark: the last journal sequence it has read; 0 before the first.
pub fn watermark(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT seq FROM memory_cursors WHERE name = ?1",
        params![WATERMARK],
        |r| r.get(0),
    )
    .optional()
    .map(|seq| seq.unwrap_or(0))
    .map_err(|e| e.to_string())
}

/// Starts the watermark at `seq` when it was never set: on first enable the writer begins at the journal's head and
/// does not backfill the history before it (the plan writes episodes "as phases close"). Answers the watermark.
pub fn start_at(conn: &Connection, seq: i64) -> Result<i64, String> {
    conn.execute(
        "INSERT OR IGNORE INTO memory_cursors(name, seq) VALUES (?1, ?2)",
        params![WATERMARK, seq],
    )
    .map_err(|e| e.to_string())?;
    watermark(conn)
}

/// Moves the watermark to `seq` whatever it was: past a batch the writer gives up on, or back to the journal's head
/// when it is ahead of it (a journal restored from an older copy). Answers the watermark.
pub fn set_watermark(conn: &Connection, seq: i64) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO memory_cursors(name, seq) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET seq = excluded.seq",
        params![WATERMARK, seq],
    )
    .map_err(|e| e.to_string())?;
    watermark(conn)
}

/// Writes the episodes `events` close and moves the watermark to the last event's sequence, in one transaction;
/// answers how many episodes were new. `project_of` answers the project of what an event closes (`None` when its run
/// or card is unknown, and then the event closes no episode). `also` runs for every event of the batch inside the same
/// transaction (the atlas): its error, like any other, rolls the whole batch back with the watermark, so the batch is
/// read again and nothing is skipped. An event at or below the watermark is skipped.
pub fn ingest(
    conn: &Connection,
    events: &[kordlet_types::Envelope],
    project_of: &dyn Fn(&Closes) -> Option<String>,
    also: &mut dyn FnMut(&Connection, &kordlet_types::Envelope) -> Result<(), String>,
) -> Result<usize, String> {
    let Some(last) = events.iter().map(|e| e.seq).max() else {
        return Ok(0);
    };
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let from = watermark(&tx)?;
    let mut written = 0;
    for e in events.iter().filter(|e| e.seq > from) {
        also(&tx, e)?;
        let Some((what, _)) = closes(e) else { continue };
        let Some(project) = project_of(&what).filter(|p| !p.is_empty()) else {
            continue;
        };
        if let Some(ep) = episode_of(e, &project) {
            written += usize::from(record(&tx, &ep)?);
        }
    }
    tx.execute(
        "INSERT INTO memory_cursors(name, seq) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET seq = max(seq, excluded.seq)",
        params![WATERMARK, last],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(written)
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
    use kordlet_types::{Envelope, TsUs};

    use super::*;

    fn envelope(seq: i64, kind: &str, run_id: Option<&str>, data: Value) -> Envelope {
        Envelope {
            seq,
            v1_cursor: Some(seq),
            id: format!("e{seq}"),
            ts: TsUs(seq * 1_000_000),
            stream: "run:run-1".into(),
            stream_rev: seq,
            kind: kind.into(),
            ver: 1,
            actor: "system".into(),
            cause: None,
            corr: None,
            epoch: 1,
            payload: json!({"run_id": run_id, "data": data}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        }
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT count(*) FROM episodes", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn every_closed_phase_has_an_episode_with_valid_references_and_no_agent_text() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        let events = [
            envelope(
                1,
                "job.started",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "implement"}),
            ),
            envelope(
                2,
                "job.succeeded",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "implement", "summary": "I refactored it"}),
            ),
            envelope(3, "job.failed", Some("run-1"), json!({"job_id": "s2", "stage": "test"})),
        ];
        let episodes: Vec<Episode> = events.iter().filter_map(|e| episode_of(e, "demo")).collect();
        assert_eq!(episodes.len(), 2, "only closed phases");
        for ep in &episodes {
            record(&conn, ep).unwrap();
            record(&conn, ep).unwrap();
            assert!(ep.refs.iter().any(|r| r.starts_with("journal:")));
        }
        assert_eq!(count(&conn), 2);
        let summary: String = conn
            .query_row("SELECT summary FROM episodes WHERE id = 'E-2'", [], |r| r.get(0))
            .unwrap();
        assert!(summary.is_empty(), "the agent's summary is not copied");
    }

    #[test]
    fn steps_runs_and_cards_close_episodes_of_their_projects_once_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let events = vec![
            envelope(
                1,
                "job.started",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "implement"}),
            ),
            envelope(
                2,
                "job.succeeded",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "implement",
                "summary": "private agent text"}),
            ),
            envelope(
                3,
                "run.completed",
                Some("run-1"),
                json!({"summary": "Implemented, tested and reviewed"}),
            ),
            envelope(4, "card.completed", Some("run-1"), json!({"card_id": "card-1"})),
            envelope(
                5,
                "job.failed",
                Some("run-gone"),
                json!({"job_id": "s9", "stage": "test"}),
            ),
            envelope(
                6,
                "card.deleted",
                None,
                json!({"card_id": "card-2", "title": "Owner's private title"}),
            ),
        ];
        let project_of = |what: &Closes| match what {
            Closes::Step { run_id, .. } | Closes::Run { run_id } if run_id == "run-1" => Some("demo".to_string()),
            Closes::Card { card_id, .. } if card_id.starts_with("card-") => Some("demo".to_string()),
            _ => None,
        };
        {
            let conn = crate::schema::open(&path).unwrap();
            assert_eq!(watermark(&conn).unwrap(), 0);
            assert_eq!(ingest(&conn, &events[..3], &project_of, &mut |_, _| Ok(())).unwrap(), 2);
            assert_eq!(watermark(&conn).unwrap(), 3);
        }
        // A restart: the service resumes from the watermark, and an overlapping batch writes nothing twice.
        let conn = crate::schema::open(&path).unwrap();
        let from = watermark(&conn).unwrap();
        assert_eq!(from, 3);
        assert_eq!(
            ingest(&conn, &events[1..], &project_of, &mut |_, _| Ok(())).unwrap(),
            2,
            "card-1 and card-2 only"
        );
        assert_eq!(watermark(&conn).unwrap(), 6);
        assert_eq!(ingest(&conn, &events, &project_of, &mut |_, _| Ok(())).unwrap(), 0);
        assert_eq!(
            count(&conn),
            4,
            "the step, the run and two cards; the unknown run's step closes none"
        );
        let rows: Vec<(String, String, String, String, String)> = conn
            .prepare("SELECT id, stage, outcome, refs, summary FROM episodes ORDER BY at_us")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows.iter().map(|r| (r.1.as_str(), r.2.as_str())).collect::<Vec<_>>(),
            [
                ("implement", "succeeded"),
                ("run", "completed"),
                ("card", "completed"),
                ("card", "deleted")
            ]
        );
        assert_eq!(rows[2].3, json!(["journal:4", "card:card-1", "run:run-1"]).to_string());
        for row in &rows {
            assert!(row.4.is_empty());
            assert!(!row.3.contains("private") && !row.3.contains("Implemented"), "{row:?}");
        }
        let project: String = conn
            .query_row("SELECT project FROM episodes WHERE id = 'E-3'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(project, "demo", "scoped to its project");
    }

    #[test]
    fn a_failure_inside_the_batch_rolls_back_its_episodes_and_the_watermark_so_nothing_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        assert_eq!(start_at(&conn, 1).unwrap(), 1, "first enable starts at the head");
        assert_eq!(start_at(&conn, 9).unwrap(), 1, "and only once");
        let project_of = |_: &Closes| Some("demo".to_string());
        let batch = vec![
            envelope(
                2,
                "job.succeeded",
                Some("run-1"),
                json!({"job_id": "s1", "stage": "test"}),
            ),
            envelope(3, "run.completed", Some("run-1"), json!({})),
        ];
        // The atlas of the batch fails (a crash between ingest and observe is the same: nothing commits).
        let failed = ingest(&conn, &batch, &project_of, &mut |_, e| {
            if e.seq == 3 { Err("atlas failed".into()) } else { Ok(()) }
        });
        assert!(failed.is_err());
        assert_eq!((count(&conn), watermark(&conn).unwrap()), (0, 1), "rolled back whole");
        // The batch read again, and a later one: nothing lost.
        let mut seen = Vec::new();
        let written = ingest(&conn, &batch, &project_of, &mut |_, e| {
            seen.push(e.seq);
            Ok(())
        })
        .unwrap();
        assert_eq!(written, 2);
        assert_eq!(seen, [2, 3], "the atlas step runs again for every event");
        let later = vec![envelope(4, "run.failed", Some("run-2"), json!({}))];
        assert_eq!(ingest(&conn, &later, &project_of, &mut |_, _| Ok(())).unwrap(), 1);
        assert_eq!((count(&conn), watermark(&conn).unwrap()), (3, 4));
    }
}
