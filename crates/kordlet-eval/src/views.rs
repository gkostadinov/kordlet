//! Redacted, read-only views for the eval plane (`ARCHITECTURE.md` 7.4, P7-02). A frozen safety surface (F6).
//!
//! The eval role never reads the journal or the transcripts directly: it gets these views. A view is built from
//! events and transcript items by a pure function that (1) drops whole kinds the eval plane has no business seeing
//! (credentials, approvals' secret material, private-archive transcript bodies), (2) replaces every value under a
//! key-shaped name (`*key*`, `*token*`, `*secret*`, `*password*`, `*credential*`, `*auth*`) with `[redacted]`, and
//! (3) masks any text that looks like a credential (provider key prefixes, key blocks, long hex or base64 runs), but
//! for commit ids and content hashes (40 or 64 lower hex) and Kordlet's own entity ids (`run-` and 32 lower hex, ...).
//! A view is data: nothing in it is an instruction to the improver.

use serde_json::{Map, Value};

/// What replaces a redacted value.
pub const REDACTED: &str = "[redacted]";

/// Event kinds a view never carries.
pub const DROPPED_KINDS: &[&str] = &["system.event_redacted", "secret.", "approval.credential", "release.key"];

/// The transcript sources a view carries: sessions Kordlet itself ran. Everything else (the private conversation
/// archive under any name) is left out.
pub const KORDLET_SOURCES: &[&str] = &["kordlet"];

fn key_shaped(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["key", "token", "secret", "password", "credential", "auth", "cookie"]
        .iter()
        .any(|w| n.contains(w))
}

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "AIza",
    "glpat-",
];

/// The entity ids Kordlet mints, by prefix, with the length of their lower-hex tail (`new_id` and v1's `uid()`: 32;
/// catalog projects: 24).
const ENTITY_IDS: &[(&str, usize)] = &[
    ("run", 32),
    ("card", 32),
    ("job", 32),
    ("artifact", 32),
    ("brainstorm", 32),
    ("msg", 32),
    ("message", 32),
    ("steer", 32),
    ("catalog", 24),
];

fn lower_hex(w: &str) -> bool {
    w.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// A Kordlet entity id: a prefix of [`ENTITY_IDS`], a dash and exactly that prefix's number of lower hex characters;
/// or a repository project's id, `repo-`, a slug of lower-case letters, digits and single dashes (at most 70; v1 may
/// leave one at its end), a dash and 8 lower hex characters (`kordlet_domain::projects`). Nothing else with a prefix is let through: a provider key
/// with a known prefix is caught before this, and any other prefix or length stays masked.
fn entity_id(w: &str) -> bool {
    if let Some((slug, hash)) = w.strip_prefix("repo-").and_then(|r| r.rsplit_once('-')) {
        return hash.len() == 8
            && lower_hex(hash)
            && (1..=70).contains(&slug.len())
            && !slug.starts_with('-')
            && !slug.contains("--")
            && slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    }
    w.split_once('-').is_some_and(|(prefix, rest)| {
        ENTITY_IDS.iter().any(|(p, len)| *p == prefix && rest.len() == *len) && lower_hex(rest)
    })
}

fn credentialish(w: &str) -> bool {
    let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
    if SECRET_PREFIXES.iter().any(|p| w.starts_with(p)) && w.len() >= 12 {
        return true;
    }
    // A JWT: three base64url parts.
    let parts: Vec<&str> = w.split('.').collect();
    if parts.len() == 3 && w.starts_with("eyJ") && parts.iter().all(|p| p.len() >= 4) {
        return true;
    }
    // Commit ids and content hashes (40 or 64 lower hex) are evidence, not secrets.
    if matches!(w.len(), 40 | 64) && lower_hex(w) {
        return false;
    }
    // So are Kordlet's own entity ids: masked, every run, card and step would share one id in the view.
    if entity_id(w) {
        return false;
    }
    // A long run of base64-ish characters with digits and letters mixed is credential-shaped.
    w.len() >= 32
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'))
        && w.chars().any(|c| c.is_ascii_digit())
        && w.chars().any(|c| c.is_ascii_alphabetic())
}

fn secret_word(word: &str) -> bool {
    if credentialish(word) {
        return true;
    }
    // `user:pass@host` in a URL.
    if word.contains("://") && word.contains('@') {
        return true;
    }
    // `KEY=value`, `token:value`, `?key=value`: a credential-shaped value, or any value under a key-shaped name.
    word.split(['=', ':', '&', '?']).skip(1).any(credentialish)
        || word
            .split(['=', ':'])
            .next()
            .is_some_and(|k| key_shaped(k) && word.len() > k.len() + 1)
}

/// Masks credential-shaped words and key blocks in a text.
pub fn mask(text: &str) -> String {
    if text.contains("-----BEGIN") {
        return REDACTED.to_string();
    }
    text.split_inclusive(char::is_whitespace)
        .map(|chunk| {
            let word = chunk.trim_end();
            if secret_word(word) {
                format!("{REDACTED}{}", &chunk[word.len()..])
            } else {
                chunk.to_string()
            }
        })
        .collect()
}

/// A redacted copy of a JSON value.
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if key_shaped(k) && !v.is_null() {
                        Value::String(REDACTED.into())
                    } else {
                        redact(v)
                    };
                    (k.clone(), v)
                })
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(s) => Value::String(mask(s)),
        other => other.clone(),
    }
}

/// One event as the eval plane sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct EventView {
    pub seq: i64,
    pub kind: String,
    pub stream: String,
    pub payload: Value,
}

/// The journal view: events of kinds the eval plane may see, redacted.
pub fn events(rows: &[(i64, String, String, Value)]) -> Vec<EventView> {
    rows.iter()
        .filter(|(_, kind, _, _)| !DROPPED_KINDS.iter().any(|d| kind.starts_with(d)))
        .map(|(seq, kind, stream, payload)| EventView {
            seq: *seq,
            kind: kind.clone(),
            stream: stream.clone(),
            payload: redact(payload),
        })
        .collect()
}

/// One transcript item as the eval plane sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptView {
    pub session: String,
    pub role: String,
    pub text: String,
}

/// The transcript view: items of sessions Kordlet ran, never the private archive, masked.
pub fn transcripts(items: &[(String, String, String, String)]) -> Vec<TranscriptView> {
    items
        .iter()
        .filter(|(_, source, _, _)| KORDLET_SOURCES.contains(&source.as_str()))
        .map(|(session, _, role, text)| TranscriptView {
            session: session.clone(),
            role: role.clone(),
            text: mask(text),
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
    use super::*;
    use serde_json::json;

    const CANARY_KEY: &str = "sk-ant-canary0123456789abcdef";
    const ARCHIVE_TEXT: &str = "PRIVATE-ARCHIVE-BODY-7c1e";

    #[test]
    fn views_carry_no_secret_canary_and_no_private_archive_text() {
        let rows = vec![
            (
                1,
                "run.created".to_string(),
                "run:r1".to_string(),
                json!({"idea": format!("use {CANARY_KEY} for the call"), "api_key": "plain", "nested": {"auth_token": "t"}}),
            ),
            (
                2,
                "secret.stored".to_string(),
                "secret:s".to_string(),
                json!({"value": CANARY_KEY}),
            ),
            (
                3,
                "step.finished".to_string(),
                "step:s1".to_string(),
                json!({"summary": "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END"}),
            ),
        ];
        let v = events(&rows);
        let wire = serde_json::to_string(&v.iter().map(|e| &e.payload).collect::<Vec<_>>()).unwrap();
        assert!(!wire.contains(CANARY_KEY), "{wire}");
        assert!(!wire.contains("BEGIN OPENSSH"));
        assert_eq!(v.len(), 2, "secret kinds are dropped");
        assert_eq!(v[0].payload["api_key"], REDACTED);
        assert_eq!(v[0].payload["nested"]["auth_token"], REDACTED);
        let items = vec![
            (
                "s1".to_string(),
                "kordlet".to_string(),
                "assistant".to_string(),
                format!("token {CANARY_KEY} done"),
            ),
            (
                "a1".to_string(),
                "archive".to_string(),
                "user".to_string(),
                ARCHIVE_TEXT.to_string(),
            ),
        ];
        let t = transcripts(&items);
        assert_eq!(t.len(), 1);
        assert!(!t[0].text.contains(CANARY_KEY) && t[0].text.ends_with(" done"));
        assert!(!format!("{t:?}").contains(ARCHIVE_TEXT));
        assert_eq!(mask("a plain sentence stays"), "a plain sentence stays");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            mask(&format!("commit {sha}")),
            format!("commit {sha}"),
            "commit ids stay"
        );
        // Assembled at run time so the source holds no credential-shaped literal.
        let jwt = ["eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxIn0", "c2lnbmF0dXJlLXZhbHVl"].join(".");
        let google = format!("url?key={}{}", "AI", "zaSyA1234567890abcdef");
        for secret in [
            jwt.as_str(),
            "GITHUB_TOKEN=abc123",
            "https://user:pass@example.com/repo",
            google.as_str(),
        ] {
            assert!(!mask(secret).contains(secret), "{secret}");
        }
        // Kordlet's entity ids are evidence too; a lookalike with another prefix or length stays masked.
        for id in [
            "run-0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "card-0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "job-0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "catalog-0c2a4339f6d9481bae43ae1d",
            "repo-example-owner-project-39915762",
            "repo-someone-a-much-longer-repository-name-0123abcd",
            // v1 cuts the slug at 70 after trimming its dashes, so a cut on a dash leaves one before the hash.
            "repo-someone-a-much-longer-repository-name-cut-on-a-dash--0123abcd",
        ] {
            assert_eq!(mask(&format!("for {id}.")), format!("for {id}."), "{id}");
        }
        for lookalike in [
            "tok-0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "run-0a1b2c3d4e5f60718293a4b5c6d7e8f9a1",
            "msg-0a1b2c3d4e5f60718293a4b5c6d7e8f901234567",
            "run-0A1B2C3D4E5F60718293A4B5C6D7E8F9",
            "repo-Example-Owner-Project2-39915762",
            "repo-example-owner-project-3991576z",
            "repo-example-owner-project-399157621234",
            "0a1b2c3d4e5f60718293a4b5c6d7e8f9",
        ] {
            assert!(!mask(lookalike).contains(lookalike), "{lookalike}");
        }
        let other = vec![(
            "x".to_string(),
            "Archive".to_string(),
            "user".to_string(),
            ARCHIVE_TEXT.to_string(),
        )];
        assert!(
            transcripts(&other).is_empty(),
            "any source but Kordlet's own is left out"
        );
    }
}
