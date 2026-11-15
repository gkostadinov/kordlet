//! Transcript archive ingestion (P6-06). This file is a frozen safety surface (`frozen.d/`).
//!
//! `kordlet import archive` schedules a job on the machine that hosts the private transcript reader, because the
//! reader listens only on that machine's loopback. The worker reads there, summarises there, and sends only
//! summaries, entities and locators (session key, message order, text offset) to the controller; bodies stay in the
//! archive. The rules here are the ones both sides keep:
//!
//! * the reader is reached on loopback only ([`reader_url_ok`]);
//! * a session is summarised only by a provider on the project's privacy list (default: providers that already ran
//!   that project's work, or a local model); others are skipped and counted ([`may_summarise`]);
//! * a summary that echoes the body (a run of [`ECHO_WORDS`] words copied verbatim) is refused ([`echoes`]);
//! * a frame to the controller carries no body text ([`frame`]): the controller accepts only the closed field set of
//!   [`FRAME_KEYS`], bounded ([`parse_frame`]), and stores it as an episode with its entities ([`store`]). The episode
//!   holds the summary and `archive:` locators; nothing in memory can hold more of a session than its summary.

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

/// Words copied in a row that make a summary an echo of the body.
pub const ECHO_WORDS: usize = 12;
/// The longest summary a frame may carry, in characters.
pub const MAX_SUMMARY: usize = 4_000;
/// The most entities one frame may name.
pub const MAX_ENTITIES: usize = 24;
/// The longest entity name.
pub const MAX_ENTITY: usize = 80;
/// The most locators one frame may carry.
pub const MAX_LOCATORS: usize = 64;
/// The most frames one request may carry.
pub const MAX_FRAMES: usize = 50;
/// The labels a locator may carry: an owner-typed turn, injected context (system reminders, task notifications,
/// injected instructions), or the assistant.
pub const LABELS: [&str; 3] = ["owner", "injected", "assistant"];
/// Every field a frame may have; any other field refuses the frame.
pub const FRAME_KEYS: [&str; 10] = [
    "project",
    "session_key",
    "machine",
    "origin_provider",
    "summariser",
    "summary",
    "entities",
    "locators",
    "owner_turns",
    "updated_at",
];

/// Whether a reader URL is on this machine's loopback: `http://127.0.0.1:<port>/`, `http://[::1]:<port>/` or
/// `http://localhost:<port>/`, nothing else.
pub fn reader_url_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    matches!(host, "127.0.0.1" | "[::1]" | "localhost") && !rest.contains('@')
}

/// Whether a session from `origin_provider` may be summarised by `summariser` for a project whose privacy list is
/// `allowed`: a session whose origin provider is not on a non-empty list is never summarised; otherwise a local model
/// may, and a provider only when it is on the list (an empty list allows only the origin provider itself).
pub fn may_summarise(origin_provider: &str, summariser: &str, allowed: &[String], summariser_is_local: bool) -> bool {
    if !allowed.is_empty() && !allowed.iter().any(|a| a == origin_provider) {
        return false;
    }
    if summariser_is_local {
        return true;
    }
    if allowed.is_empty() {
        return summariser == origin_provider;
    }
    allowed.iter().any(|a| a == summariser)
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(|w| w.to_lowercase()).collect()
}

/// Whether `summary` copies [`ECHO_WORDS`] or more words of `body` in a row.
pub fn echoes(summary: &str, body: &str) -> bool {
    let s = words(summary);
    let b = words(body);
    if s.len() < ECHO_WORDS || b.len() < ECHO_WORDS {
        return false;
    }
    let windows: std::collections::HashSet<&[String]> = b.windows(ECHO_WORDS).collect();
    s.windows(ECHO_WORDS).any(|w| windows.contains(w))
}

/// Where a summary came from in the archive.
#[derive(Debug, Clone, PartialEq)]
pub struct Locator {
    pub session_key: String,
    pub message_order: i64,
    pub text_offset: usize,
    /// One of [`LABELS`].
    pub label: String,
}

impl Locator {
    /// The episode reference: `archive:<session key>:<order>:<offset>:<label>`.
    pub fn reference(&self) -> String {
        format!(
            "archive:{}:{}:{}:{}",
            self.session_key, self.message_order, self.text_offset, self.label
        )
    }
}

/// The frame the worker sends for one summarised session: summary, entities and locators, never body text.
pub fn frame(project: &str, summary: &str, entities: &[String], locators: &[Locator]) -> Value {
    json!({"project": project, "summary": summary, "entities": entities,
        "locators": locators.iter().map(|l| json!({"session_key": l.session_key,
            "message_order": l.message_order, "text_offset": l.text_offset, "label": l.label})).collect::<Vec<_>>()})
}

/// What an ingestion pass did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ingested {
    pub summarised: usize,
    pub skipped_privacy: usize,
    pub refused_echo: usize,
}

/// One session read from the archive (on the worker).
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveSession {
    pub key: String,
    pub project: String,
    pub origin_provider: String,
    pub body: String,
}

/// Summarises sessions newest first with `summarise`, keeping the privacy and echo rules; answers the frames to send.
pub fn ingest(
    sessions: &[ArchiveSession],
    summariser: &str,
    summariser_is_local: bool,
    allowed: &dyn Fn(&str) -> Vec<String>,
    summarise: &mut dyn FnMut(&ArchiveSession) -> (String, Vec<String>),
) -> (Vec<Value>, Ingested) {
    let mut frames = Vec::new();
    let mut stats = Ingested::default();
    for s in sessions {
        if !may_summarise(
            &s.origin_provider,
            summariser,
            &allowed(&s.project),
            summariser_is_local,
        ) {
            stats.skipped_privacy += 1;
            continue;
        }
        let (summary, entities) = summarise(s);
        if echoes(&summary, &s.body) {
            stats.refused_echo += 1;
            continue;
        }
        let locator = Locator {
            session_key: s.key.clone(),
            message_order: 0,
            text_offset: 0,
            label: "owner".into(),
        };
        frames.push(frame(&s.project, &summary, &entities, &[locator]));
        stats.summarised += 1;
    }
    (frames, stats)
}

// ------------------------------------------------------------------------------------------------- the controller

/// Why the controller refused a frame. The texts are fixed: none carries what the frame held.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("an archive frame must be an object of the archive fields only")]
    Fields,
    #[error("an archive frame names an invalid {0}")]
    Invalid(&'static str),
    #[error("an archive frame's summary is empty or too long")]
    Summary,
    #[error("an archive frame has too many entities or an entity that is not a short name")]
    Entities,
    #[error("an archive frame's locators are missing, too many, or point at another session")]
    Locators,
    #[error("an archive frame's project is not the job's project")]
    Project,
}

/// One validated frame, as the controller stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveFrame {
    pub project: String,
    pub session_key: String,
    pub machine: String,
    pub origin_provider: String,
    pub summariser: String,
    pub summary: String,
    pub entities: Vec<String>,
    pub locators: Vec<Locator>,
    pub owner_turns: u32,
    /// The session's last update in the archive, RFC 3339 as the reader gave it.
    pub updated_at: String,
}

fn ident_ok(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
}

/// Whether `s` is an archive session key: 64 lowercase hex characters.
pub fn session_key_ok(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Whether `s` is an entity name a frame may carry: a short name (letters, digits and `._-/#:@ `), never a sentence.
pub fn entity_ok(s: &str) -> bool {
    let n = s.chars().count();
    (1..=MAX_ENTITY).contains(&n)
        && s.split_whitespace().count() <= 4
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '#' | ':' | '@' | ' ' | '+'))
}

fn text<'a>(m: &'a Map<String, Value>, key: &str) -> &'a str {
    m.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Validates a frame from the worker. Only [`FRAME_KEYS`], every string bounded, the session key exact, the locators
/// all of that session; anything else is refused whole.
pub fn parse_frame(v: &Value) -> Result<ArchiveFrame, FrameError> {
    let m = v.as_object().ok_or(FrameError::Fields)?;
    if m.keys().any(|k| !FRAME_KEYS.contains(&k.as_str())) {
        return Err(FrameError::Fields);
    }
    let project = text(m, "project");
    if !ident_ok(project, 128) {
        return Err(FrameError::Invalid("project"));
    }
    let session_key = text(m, "session_key");
    if !session_key_ok(session_key) {
        return Err(FrameError::Invalid("session key"));
    }
    let machine = text(m, "machine");
    if !ident_ok(machine, 64) {
        return Err(FrameError::Invalid("machine"));
    }
    let origin = text(m, "origin_provider");
    if !ident_ok(origin, 64) {
        return Err(FrameError::Invalid("origin provider"));
    }
    let summariser = text(m, "summariser");
    if !ident_ok(summariser, 64) {
        return Err(FrameError::Invalid("summariser"));
    }
    let summary = text(m, "summary").trim();
    if summary.is_empty() || summary.chars().count() > MAX_SUMMARY {
        return Err(FrameError::Summary);
    }
    let updated_at = text(m, "updated_at");
    if updated_at.len() > 80 || updated_at.chars().any(|c| c.is_control()) {
        return Err(FrameError::Invalid("update time"));
    }
    let entities: Vec<String> = match m.get("entities") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) if a.len() <= MAX_ENTITIES => a
            .iter()
            .map(|e| e.as_str().filter(|s| entity_ok(s)).map(str::to_string))
            .collect::<Option<_>>()
            .ok_or(FrameError::Entities)?,
        Some(_) => return Err(FrameError::Entities),
    };
    let raw = m
        .get("locators")
        .and_then(Value::as_array)
        .filter(|a| (1..=MAX_LOCATORS).contains(&a.len()))
        .ok_or(FrameError::Locators)?;
    let mut locators = Vec::new();
    for l in raw {
        let l = l.as_object().ok_or(FrameError::Locators)?;
        if l.keys()
            .any(|k| !matches!(k.as_str(), "session_key" | "message_order" | "text_offset" | "label"))
            || text(l, "session_key") != session_key
        {
            return Err(FrameError::Locators);
        }
        let order = l
            .get("message_order")
            .and_then(Value::as_i64)
            .filter(|o| (0..=10_000_000).contains(o))
            .ok_or(FrameError::Locators)?;
        let offset = l
            .get("text_offset")
            .and_then(Value::as_u64)
            .filter(|o| *o <= 100_000_000)
            .ok_or(FrameError::Locators)?;
        let label = text(l, "label");
        if !LABELS.contains(&label) {
            return Err(FrameError::Locators);
        }
        locators.push(Locator {
            session_key: session_key.to_string(),
            message_order: order,
            text_offset: offset as usize,
            label: label.to_string(),
        });
    }
    let owner_turns = m
        .get("owner_turns")
        .map_or(Some(0), Value::as_u64)
        .filter(|n| *n <= 1_000_000)
        .ok_or(FrameError::Invalid("owner turn count"))? as u32;
    Ok(ArchiveFrame {
        project: project.to_string(),
        session_key: session_key.to_string(),
        machine: machine.to_string(),
        origin_provider: origin.to_string(),
        summariser: summariser.to_string(),
        summary: summary.to_string(),
        entities,
        locators,
        owner_turns,
        updated_at: updated_at.to_string(),
    })
}

impl ArchiveFrame {
    /// The episode id: one per session and extent (the last message order the summary covered), so a session that
    /// grew is summarised again into a new episode and an episode never changes.
    pub fn episode_id(&self) -> String {
        let last = self.locators.iter().map(|l| l.message_order).max().unwrap_or(0);
        format!("A-{}-{last}", self.session_key)
    }

    fn entity_id(&self, name: &str) -> String {
        format!("mention:{}:{}", self.project, name.to_lowercase())
    }
}

/// Stores a frame as an episode (summary, entity references, `archive:` locators) with its entities in the project's
/// scope. Answers whether it was new; the same frame again changes nothing.
pub fn store(conn: &Connection, frame: &ArchiveFrame, at_us: i64) -> Result<bool, String> {
    let id = frame.episode_id();
    let mut refs: Vec<String> = vec![
        format!("archive_session:{}", frame.session_key),
        format!("machine:{}", frame.machine),
        format!("origin_provider:{}", frame.origin_provider),
        format!("summariser:{}", frame.summariser),
    ];
    refs.extend(frame.locators.iter().map(Locator::reference));
    refs.extend(frame.entities.iter().map(|e| format!("entity:{}", frame.entity_id(e))));
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let added = tx
        .execute(
            "INSERT OR IGNORE INTO episodes(id, project, run_id, step_id, stage, outcome, summary, refs, at_us)
             VALUES (?1, ?2, NULL, NULL, 'archive', 'imported', ?3, ?4, ?5)",
            params![id, frame.project, frame.summary, json!(refs).to_string(), at_us],
        )
        .map_err(|e| e.to_string())?;
    for name in &frame.entities {
        tx.execute(
            "INSERT OR IGNORE INTO entities(id, kind, name, scope, links) VALUES (?1, 'mention', ?2, ?3, '[]')",
            params![frame.entity_id(name), name, format!("project:{}", frame.project)],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(added == 1)
}

/// What one request of frames did on the controller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Received {
    pub stored: usize,
    pub unchanged: usize,
    pub refused: usize,
}

/// Validates and stores a request's frames for `project` (the job's own project: a frame for another is refused).
pub fn receive(conn: &Connection, project: &str, frames: &[Value], at_us: i64) -> Result<Received, String> {
    let mut out = Received::default();
    for f in frames.iter().take(MAX_FRAMES) {
        match parse_frame(f).and_then(|f| {
            if f.project == project {
                Ok(f)
            } else {
                Err(FrameError::Project)
            }
        }) {
            Ok(frame) => {
                if store(conn, &frame, at_us)? {
                    out.stored += 1;
                } else {
                    out.unchanged += 1;
                }
            }
            Err(_) => out.refused += 1,
        }
    }
    out.refused += frames.len().saturating_sub(MAX_FRAMES);
    Ok(out)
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

    const CANARY: &str = "CANARY-body-7f3a";

    #[test]
    fn only_a_loopback_reader_is_reached() {
        assert!(reader_url_ok("http://127.0.0.1:8785/api/sessions"));
        assert!(reader_url_ok("http://localhost:8785/"));
        for bad in [
            "https://127.0.0.1:8785/",
            "http://192.0.2.5:8785/",
            "http://evil.example/",
            "http://127.0.0.1@evil:80/",
        ] {
            assert!(!reader_url_ok(bad), "{bad}");
        }
    }

    #[test]
    fn privacy_skips_are_counted_echoes_are_refused_and_no_frame_carries_body_text() {
        let sessions = vec![
            ArchiveSession {
                key: "s1".into(),
                project: "demo".into(),
                origin_provider: "claude-code".into(),
                body: format!("the owner asked to add a CSV export to the reports page and keep it small {CANARY}"),
            },
            ArchiveSession {
                key: "s2".into(),
                project: "private".into(),
                origin_provider: "codex".into(),
                body: "a codex session".into(),
            },
            ArchiveSession {
                key: "s3".into(),
                project: "demo".into(),
                origin_provider: "claude-code".into(),
                body: "one two three four five six seven eight nine ten eleven twelve thirteen".into(),
            },
        ];
        // The demo project lets Claude Code see its sessions; the private one only Codex.
        let allowed = |p: &str| {
            if p == "demo" {
                vec!["claude-code".to_string()]
            } else {
                vec!["codex".to_string()]
            }
        };
        let mut summarise = |s: &ArchiveSession| {
            if s.key == "s3" {
                (s.body.clone(), vec![])
            } else {
                (
                    "Owner wanted a small CSV export.".to_string(),
                    vec!["reports".to_string()],
                )
            }
        };
        let (frames, stats) = ingest(&sessions, "claude-code", false, &allowed, &mut summarise);
        assert_eq!(
            stats,
            Ingested {
                summarised: 1,
                skipped_privacy: 1,
                refused_echo: 1
            }
        );
        let wire = serde_json::to_string(&frames).unwrap();
        assert!(!wire.contains(CANARY), "no body text leaves the worker");
        assert!(wire.contains("\"session_key\":\"s1\""));
        assert!(
            may_summarise("codex", "local", &[], true),
            "a local model may summarise anything"
        );
        assert!(!may_summarise("codex", "claude-code", &[], false));
        // A session whose origin provider is not on the project's list is skipped, whoever would summarise it.
        let claude_only = vec!["claude".to_string()];
        assert!(!may_summarise("codex", "local", &claude_only, true));
        assert!(!may_summarise("codex", "claude", &claude_only, false));
        assert!(may_summarise("claude", "claude", &claude_only, false));
    }

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn good(n: u8) -> Value {
        json!({"project": "demo", "session_key": key(n), "machine": "macbook", "origin_provider": "claude",
            "summariser": "local", "summary": "The owner chose a smaller CSV export for the reports page.",
            "entities": ["reports page", "csv-export"], "owner_turns": 2, "updated_at": "2026-11-01T10:00:00Z",
            "locators": [{"session_key": key(n), "message_order": 3, "text_offset": 0, "label": "owner"},
                         {"session_key": key(n), "message_order": 9, "text_offset": 4096, "label": "assistant"}]})
    }

    #[test]
    fn a_frame_is_the_closed_field_set_bounded_and_of_one_session() {
        let f = parse_frame(&good(1)).unwrap();
        assert_eq!(f.episode_id(), format!("A-{}-9", key(1)));
        assert_eq!(f.owner_turns, 2);
        let with = |k: &str, v: Value| {
            let mut g = good(1);
            g[k] = v;
            parse_frame(&g)
        };
        // A body field, a transcript, or any other key refuses the frame whole.
        for extra in ["body", "text", "messages", "excerpt"] {
            assert_eq!(with(extra, json!(CANARY)), Err(FrameError::Fields), "{extra}");
        }
        assert_eq!(with("summary", json!("")), Err(FrameError::Summary));
        assert_eq!(
            with("summary", json!("x".repeat(MAX_SUMMARY + 1))),
            Err(FrameError::Summary)
        );
        assert_eq!(
            with("session_key", json!("s1")),
            Err(FrameError::Invalid("session key"))
        );
        // An entity that is a sentence of the body is not a name.
        assert_eq!(
            with(
                "entities",
                json!([format!("the owner asked to add a CSV export {CANARY}")])
            ),
            Err(FrameError::Entities)
        );
        assert_eq!(
            with("entities", json!(vec!["a"; MAX_ENTITIES + 1])),
            Err(FrameError::Entities)
        );
        // A locator of another session, with a text field, or with an unknown label.
        let loc = |l: Value| with("locators", json!([l]));
        assert_eq!(
            loc(json!({"session_key": key(2), "message_order": 1, "text_offset": 0, "label": "owner"})),
            Err(FrameError::Locators)
        );
        assert_eq!(
            loc(json!({"session_key": key(1), "message_order": 1, "text_offset": 0, "label": "owner", "text": "x"})),
            Err(FrameError::Locators)
        );
        assert_eq!(
            loc(json!({"session_key": key(1), "message_order": 1, "text_offset": 0, "label": "human"})),
            Err(FrameError::Locators)
        );
        assert_eq!(with("locators", json!([])), Err(FrameError::Locators));
    }

    #[test]
    fn frames_become_episodes_with_locators_and_entities_once() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::schema::open(&dir.path().join("memory.db")).unwrap();
        let mut other = good(2);
        other["project"] = json!("elsewhere");
        let got = receive(&conn, "demo", &[good(1), good(1), other, json!({"body": CANARY})], 7).unwrap();
        assert_eq!(
            got,
            Received {
                stored: 1,
                unchanged: 1,
                refused: 2
            }
        );
        let (summary, refs, stage): (String, String, String) = conn
            .query_row(
                "SELECT summary, refs, stage FROM episodes WHERE id = ?1",
                [format!("A-{}-9", key(1))],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(stage, "archive");
        assert!(summary.contains("smaller CSV export"));
        let refs: Vec<String> = serde_json::from_str(&refs).unwrap();
        assert!(refs.contains(&format!("archive:{}:3:0:owner", key(1))), "{refs:?}");
        assert!(refs.contains(&format!("archive:{}:9:4096:assistant", key(1))));
        assert!(refs.contains(&"entity:mention:demo:csv-export".to_string()));
        let scope: String = conn
            .query_row(
                "SELECT scope FROM entities WHERE id = 'mention:demo:reports page'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scope, "project:demo");
    }

    #[test]
    fn no_body_text_reaches_memory_or_its_exports() {
        // A worker that misbehaves sends body text in every shape the controller might keep: as an extra field, as
        // a locator field, as an entity. Each frame is refused whole; the database file and the knowledge export hold
        // no trace of it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let conn = crate::schema::open(&path).unwrap();
        let body = format!("{CANARY} the full message text of a private session");
        let mut a = good(3);
        a["transcript"] = json!(body);
        let mut b = good(4);
        b["locators"][0]["text"] = json!(body);
        let mut c = good(5);
        c["entities"] = json!([body]);
        let got = receive(&conn, "demo", &[a, b, c, good(6)], 1).unwrap();
        assert_eq!((got.stored, got.refused), (1, 3));
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").ok();
        drop(conn);
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(
                !bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()),
                "no body text in memory"
            );
        }
        let mem = crate::facts::Memory::new(crate::schema::open(&path).unwrap());
        let out = tempfile::tempdir().unwrap();
        let written = crate::export::export(&mem, out.path(), &crate::acl::Scope::Project("demo".into()), 2).unwrap();
        for name in written {
            let text = std::fs::read_to_string(out.path().join(name)).unwrap();
            assert!(!text.contains(CANARY), "no body text in an export");
        }
    }
}
