//! Episodes (P6-01): one per closed phase, written from journal events as phases close.
//!
//! A step that succeeded, failed or was blocked closes a phase: [`episode_of`] turns the event into an episode with
//! references to the run, the step and the event (its journal sequence), which [`record`] stores. Summaries are
//! filled later by the consolidator; an episode never copies an agent's text from the event.

use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// One closed phase.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    pub id: String,
    pub project: String,
    pub run_id: String,
    pub step_id: String,
    pub stage: String,
    /// `succeeded`, `failed`, `blocked`.
    pub outcome: String,
    /// `journal:<seq>`, `run:<id>`, `step:<id>`.
    pub refs: Vec<String>,
    pub at_us: i64,
}

/// The episode a journal event closes, if it closes one. `project` is the run's project, which the event does not
/// carry.
pub fn episode_of(e: &kordlet_types::Envelope, project: &str) -> Option<Episode> {
    let outcome = match e.kind.as_str() {
        "job.succeeded" => "succeeded",
        "job.failed" => "failed",
        "job.blocked" => "blocked",
        _ => return None,
    };
    let data = e.payload.get("data")?;
    let step_id = data.get("job_id").and_then(Value::as_str)?.to_string();
    let run_id = e
        .payload
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(Episode {
        id: format!("E-{}", e.seq),
        project: project.to_string(),
        stage: data.get("stage").and_then(Value::as_str).unwrap_or("").to_string(),
        outcome: outcome.to_string(),
        refs: vec![
            format!("journal:{}", e.seq),
            format!("run:{run_id}"),
            format!("step:{step_id}"),
        ],
        run_id,
        step_id,
        at_us: e.ts.0,
    })
}

/// Stores an episode; the same episode again changes nothing.
pub fn record(conn: &Connection, ep: &Episode) -> Result<(), String> {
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
    .map(|_| ())
    .map_err(|e| e.to_string())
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

    fn envelope(seq: i64, kind: &str, data: Value) -> Envelope {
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
            payload: json!({"run_id": "run-1", "data": data}),
            payload_sha256: [0; 32],
            prev_hash: [0; 32],
            hash: [0; 32],
        }
    }

    #[test]
    fn every_closed_phase_has_an_episode_with_valid_references_and_no_agent_text() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        let events = [
            envelope(1, "job.started", json!({"job_id": "s1", "stage": "implement"})),
            envelope(
                2,
                "job.succeeded",
                json!({"job_id": "s1", "stage": "implement", "summary": "I refactored it"}),
            ),
            envelope(3, "job.failed", json!({"job_id": "s2", "stage": "test"})),
        ];
        let episodes: Vec<Episode> = events.iter().filter_map(|e| episode_of(e, "demo")).collect();
        assert_eq!(episodes.len(), 2, "only closed phases");
        for ep in &episodes {
            record(&conn, ep).unwrap();
            record(&conn, ep).unwrap();
            assert!(ep.refs.iter().any(|r| r.starts_with("journal:")));
        }
        let n: i64 = conn
            .query_row("SELECT count(*) FROM episodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        let summary: String = conn
            .query_row("SELECT summary FROM episodes WHERE id = 'E-2'", [], |r| r.get(0))
            .unwrap();
        assert!(summary.is_empty(), "the agent's summary is not copied");
    }
}
