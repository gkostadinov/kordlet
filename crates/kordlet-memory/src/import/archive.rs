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
//! * a frame to the controller carries no body text ([`frame`]).

use serde_json::{Value, json};

/// Words copied in a row that make a summary an echo of the body.
pub const ECHO_WORDS: usize = 12;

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
/// `allowed` (an empty list allows only the origin provider itself and local models).
pub fn may_summarise(origin_provider: &str, summariser: &str, allowed: &[String], summariser_is_local: bool) -> bool {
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
}

/// The frame the worker sends for one summarised session: summary, entities and locators, never body text.
pub fn frame(project: &str, summary: &str, entities: &[String], locators: &[Locator]) -> Value {
    json!({"project": project, "summary": summary, "entities": entities,
        "locators": locators.iter().map(|l| json!({"session_key": l.session_key,
            "message_order": l.message_order, "text_offset": l.text_offset})).collect::<Vec<_>>()})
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
        };
        frames.push(frame(&s.project, &summary, &entities, &[locator]));
        stats.summarised += 1;
    }
    (frames, stats)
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
    }
}
