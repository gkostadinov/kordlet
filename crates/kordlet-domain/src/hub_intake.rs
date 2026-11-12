//! Hub intake: how a snapshot of the agent hub's tasks becomes externally managed cards (`swarmhub/hub_intake.py`).
//!
//! The agent hub stays authoritative. An imported card never creates a run, a lease, a model call, a merge or a
//! deployment, and only an owner-enrolled project mapping admits data. Running the hub's read-only command, the
//! interval and the status record are the poller's (P1-20): it calls [`settings`] for the fixed argv and the bounds,
//! submits each snapshot as `Cmd::ImportHub { body: { "tasks": [...], "agents": [...] } }` and records the counts of
//! the reply with `Cmd::PollerSetting`. The mapping of a task to a project comes from the owner's configuration, read
//! here, never from the body.
//!
//! The origin rows of v1 (`hub_intake_origins`) are entities of kind [`ORIGIN_KIND`], keyed by the hub task id, with
//! v1's columns as the document.
//!
//! This file also holds the text scrubbers the imports share ([`redact_text`], [`config_redact`]): v1's regular
//! expressions, written as matchers, because the domain depends on no regex crate and on no I/O crate.

use std::collections::BTreeMap;

use kordlet_types::{EntityKind, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::card::{self, Card};
use crate::entities::run::truthy;
use crate::projects::support::{
    Draft, Init, casefold, identifier, invalid, parse_iso, py_dumps, sha256_str, v1_timestamp,
};
use crate::reply::Reply;
use crate::view::{View, put};

/// v1's `hub_intake:status`.
pub const STATUS_KEY: &str = "hub_intake:status";
/// Why an imported card cannot be moved or edited here.
pub const EXTERNAL_REASON: &str = "Managed by the original Agent Hub session. Update or finish the task there; Kordlet observes it without launching duplicate work.";
/// The hub task statuses v1 admits.
pub const STATUSES: [&str; 7] = [
    "queued",
    "active",
    "blocked",
    "failed",
    "done",
    "completed",
    "cancelled",
];
/// The stages an agent's first progress line may name.
pub const STAGES: [&str; 4] = ["plan", "implement", "test", "review"];
/// v1's `hub_intake_origins` rows: hub task id to the card it became.
pub const ORIGIN_KIND: EntityKind = EntityKind::new("hub_intake_origin");

/// A refusal of the intake itself: the one reason text v1 shows in the status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeError(pub &'static str);

/// The owner's hub-intake configuration, validated: what the poller runs and the bounds it keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct IntakeSettings {
    /// The fixed argv prefix of the read-only command (no shell; the poller adds `tasks` or `agents`).
    pub command: Vec<String>,
    /// Tasks last updated before this are ignored.
    pub since: TsUs,
    /// Hub project names mapped by the owner to managed projects.
    pub project_map: BTreeMap<String, String>,
    /// The owner's opt-in to map a task's project name to a project by repository or directory name.
    pub auto_map_projects: bool,
    /// Seconds between polls, clamped to 15 to 3600.
    pub interval_s: f64,
    /// Seconds one read may take, clamped to 1 to 25.
    pub timeout_s: f64,
    /// Tasks imported or updated per poll, clamped to 1 to 100.
    pub maximum: usize,
}

const FORBIDDEN_ARGS: [&str; 12] = [
    "transcripts",
    "send",
    "claim",
    "complete",
    "release",
    "task-create",
    "task-update",
    "resource-acquire",
    "resource-release",
    "heartbeat",
    "register",
    "ack",
];

/// `hub_intake._date`: a timezone-aware timestamp of at most 80 characters.
pub fn date(value: Option<&Value>) -> Result<TsUs, Rejection> {
    let bad = || invalid("Invalid hub timestamp");
    let text = value
        .and_then(Value::as_str)
        .filter(|t| t.chars().count() <= 80)
        .ok_or_else(bad)?;
    parse_iso(text).ok_or_else(bad)
}

fn is_finite_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// `hub_intake._settings`: `Ok(None)` when intake is off, the validated settings when it is on, and the status reason
/// `invalid_configuration` for anything else, including a command that names a hub action.
pub fn settings(config: &Config) -> Result<Option<IntakeSettings>, IntakeError> {
    let invalid_configuration = IntakeError("invalid_configuration");
    let empty = json!({});
    let value = config.get("hub_intake").unwrap_or(&empty);
    let Some(map) = value.as_object() else {
        return Err(invalid_configuration);
    };
    match map.get("enabled") {
        None | Some(Value::Bool(_)) => {}
        Some(_) => return Err(invalid_configuration),
    }
    if !map.get("enabled").is_some_and(truthy) {
        return Ok(None);
    }
    let build = || -> Result<IntakeSettings, ()> {
        let command = map.get("command").cloned().unwrap_or(Value::Null);
        crate::projects::validate_commands(&json!([command])).map_err(|_| ())?;
        let argv: Vec<String> = command
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if argv.iter().any(|arg| FORBIDDEN_ARGS.contains(&arg.as_str())) {
            return Err(());
        }
        let since = date(map.get("since")).map_err(|_| ())?;
        let project_map = map.get("project_map").cloned().unwrap_or_else(|| json!({}));
        let auto_map = match map.get("auto_map_projects") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(()),
        };
        let Some(project_map) = project_map.as_object().filter(|m| m.len() <= 100) else {
            return Err(());
        };
        if project_map.is_empty() && !auto_map {
            return Err(());
        }
        let mut mapped = BTreeMap::new();
        for (source, target) in project_map {
            if !(1..=4096).contains(&source.chars().count()) || source.chars().any(|c| (c as u32) < 32) {
                return Err(());
            }
            mapped.insert(
                source.clone(),
                identifier(Some(target), "mapped project").map_err(|_| ())?,
            );
        }
        let number = |key: &str, default: f64| -> Result<f64, ()> {
            match map.get(key) {
                None => Ok(default),
                Some(v) if v.is_boolean() => Err(()),
                Some(v) => is_finite_number(v).ok_or(()),
            }
        };
        let interval = number("interval_s", 30.0)?;
        let timeout = number("timeout_s", 20.0)?;
        let maximum = number("max_tasks_per_poll", 50.0)?;
        Ok(IntakeSettings {
            command: argv,
            since,
            project_map: mapped,
            auto_map_projects: auto_map,
            interval_s: interval.clamp(15.0, 3600.0),
            timeout_s: timeout.clamp(1.0, 25.0),
            maximum: maximum.trunc().clamp(1.0, 100.0) as usize,
        })
    };
    build().map(Some).map_err(|()| invalid_configuration)
}

fn repo_shape(text: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    matches!(text.split_once('/'), Some((a, b)) if part(a) && part(b) && !b.contains('/'))
}

/// Why a task's project did not map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmapped {
    Unmatched,
    Ambiguous,
}

/// `hub_intake._project_target`: maps data only, with explicit mapping first and no fuzzy guesses.
pub fn project_target(
    source: &str,
    settings: &IntakeSettings,
    projects: &BTreeMap<String, Value>,
) -> Result<String, Unmapped> {
    if let Some(target) = settings.project_map.get(source) {
        return if projects.get(target).and_then(|p| p.get("managed")).is_some_and(truthy) {
            Ok(target.clone())
        } else {
            Err(Unmapped::Unmatched)
        };
    }
    if !settings.auto_map_projects {
        return Err(Unmapped::Unmatched);
    }
    if !(1..=4096).contains(&source.chars().count()) || source.chars().any(|c| (c as u32) < 32) {
        return Err(Unmapped::Unmatched);
    }
    // URLs, credentials and query strings are never source identity shortcuts.
    if source.contains("://") || source.chars().any(|c| "?@#".contains(c)) {
        return Err(Unmapped::Unmatched);
    }
    let candidates: Vec<(&String, &str)> = projects
        .iter()
        .filter(|(_, p)| p.get("managed") == Some(&Value::Bool(true)))
        .filter_map(|(id, p)| p.get("github_repo").and_then(Value::as_str).map(|r| (id, r)))
        .filter(|(_, repo)| repo_shape(repo))
        .collect();
    let folded = casefold(source);
    let canonical: Vec<&String> = candidates
        .iter()
        .filter(|(_, repo)| casefold(repo) == folded)
        .map(|(id, _)| *id)
        .collect();
    if !canonical.is_empty() {
        return if canonical.len() == 1 {
            Ok(canonical[0].clone())
        } else {
            Err(Unmapped::Ambiguous)
        };
    }
    if repo_shape(source.trim_end_matches('/')) {
        // A different canonical repository is not a basename alias.
        return Err(Unmapped::Unmatched);
    }
    let normalized = crate::projects::support::posix_normpath(&source.replace('\\', "/"));
    let basename = casefold(normalized.rsplit('/').next().unwrap_or_default());
    let plain = !basename.is_empty()
        && basename != "."
        && basename != ".."
        && basename
            .chars()
            .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '.' | '-'));
    if !plain {
        return Err(Unmapped::Unmatched);
    }
    let matches: Vec<&String> = candidates
        .iter()
        .filter(|(_, repo)| casefold(repo.rsplit('/').next().unwrap_or_default()) == basename)
        .map(|(id, _)| *id)
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => Err(Unmapped::Unmatched),
        _ => Err(Unmapped::Ambiguous),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Text scrubbers.
// ---------------------------------------------------------------------------------------------------------------

const REDACTED: &str = "[redacted]";

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_wordish(c: char) -> bool {
    is_word(c) || c == '-'
}

fn matches_ci(chars: &[char], at: usize, word: &str) -> bool {
    word.chars()
        .enumerate()
        .all(|(i, w)| chars.get(at + i).is_some_and(|c| c.to_ascii_lowercase() == w))
}

fn matches_cs(chars: &[char], at: usize, word: &str) -> bool {
    word.chars().enumerate().all(|(i, w)| chars.get(at + i) == Some(&w))
}

fn skip_while(chars: &[char], mut at: usize, keep: impl Fn(char) -> bool) -> usize {
    while chars.get(at).is_some_and(|c| keep(*c)) {
        at += 1;
    }
    at
}

/// `re.sub`: replaces every non-overlapping match, scanning left to right.
fn sub(text: &str, matcher: impl Fn(&[char], usize) -> Option<(usize, String)>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        match matcher(&chars, i) {
            Some((end, replacement)) if end > i => {
                out.push_str(&replacement);
                i = end;
            }
            _ => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    out
}

fn kept(chars: &[char], from: usize, to: usize) -> String {
    let mut text: String = chars[from..to].iter().collect();
    text.push_str(REDACTED);
    text
}

fn boundary(chars: &[char], end: usize) -> bool {
    let before = end
        .checked_sub(1)
        .and_then(|i| chars.get(i))
        .is_some_and(|c| is_word(*c));
    let after = chars.get(end).is_some_and(|c| is_word(*c));
    before != after
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// `(?i)(authorization\s*[:=]\s*bearer\s+)[^\s"']+`
fn authorization_bearer(chars: &[char], i: usize) -> Option<(usize, String)> {
    if !matches_ci(chars, i, "authorization") {
        return None;
    }
    let mut j = skip_while(chars, i + 13, char::is_whitespace);
    if !matches!(chars.get(j), Some(':' | '=')) {
        return None;
    }
    j = skip_while(chars, j + 1, char::is_whitespace);
    if !matches_ci(chars, j, "bearer") {
        return None;
    }
    let after_word = j + 6;
    let group_end = skip_while(chars, after_word, char::is_whitespace);
    if group_end == after_word {
        return None;
    }
    let end = skip_while(chars, group_end, |c| !c.is_whitespace() && c != '"' && c != '\'');
    (end > group_end).then(|| (end, kept(chars, i, group_end)))
}

/// `\b(?:(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_-]{12,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b`
fn sk_or_jwt(chars: &[char], i: usize) -> Option<(usize, String)> {
    if i > 0 && is_word(chars[i - 1]) {
        return None;
    }
    for prefix in ["sk-", "ts_live_", "ts_test_"] {
        if matches_cs(chars, i, prefix) {
            let start = i + prefix.len();
            let run = skip_while(chars, start, token_char) - start;
            for length in (12..=run).rev() {
                if boundary(chars, start + length) {
                    return Some((start + length, REDACTED.to_string()));
                }
            }
            return None;
        }
    }
    if matches_cs(chars, i, "eyJ") {
        let start = i + 3;
        let first = skip_while(chars, start, token_char);
        if first - start < 8 || chars.get(first) != Some(&'.') {
            return None;
        }
        let second_start = first + 1;
        let second = skip_while(chars, second_start, token_char);
        if second == second_start || chars.get(second) != Some(&'.') {
            return None;
        }
        let third_start = second + 1;
        let third = skip_while(chars, third_start, token_char);
        for end in (third_start + 1..=third).rev() {
            if boundary(chars, end) {
                return Some((end, REDACTED.to_string()));
            }
        }
    }
    None
}

/// `(?i)([\w-]*(?:api[_-]?key|access[_-]?token|password|secret)[\w-]*["']?\s*[:=]\s*["']?)[^\s"',}]+`
fn key_assignment(chars: &[char], i: usize) -> Option<(usize, String)> {
    if !is_wordish(chars[i]) || (i > 0 && is_wordish(chars[i - 1])) {
        return None;
    }
    let run_end = skip_while(chars, i, is_wordish);
    let sep = |p: usize| chars.get(p).is_some_and(|c| matches!(c, '_' | '-'));
    let keyword_at = |p: usize| -> bool {
        let with_separator = |word: &str, second: &str| {
            matches_ci(chars, p, word) && {
                let mut q = p + word.len();
                if sep(q) {
                    q += 1;
                }
                matches_ci(chars, q, second) && q + second.len() <= run_end
            }
        };
        (matches_ci(chars, p, "password") && p + 8 <= run_end)
            || (matches_ci(chars, p, "secret") && p + 6 <= run_end)
            || with_separator("api", "key")
            || with_separator("access", "token")
    };
    if !(i..run_end).any(keyword_at) {
        return None;
    }
    let quote = |p: usize| chars.get(p).is_some_and(|c| *c == '"' || *c == '\'');
    let mut j = run_end;
    if quote(j) {
        j += 1;
    }
    j = skip_while(chars, j, char::is_whitespace);
    if !matches!(chars.get(j), Some(':' | '=')) {
        return None;
    }
    j = skip_while(chars, j + 1, char::is_whitespace);
    if quote(j) {
        j += 1;
    }
    let value_end = skip_while(chars, j, |c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | '}'));
    (value_end > j).then(|| (value_end, kept(chars, i, j)))
}

fn scheme_end(chars: &[char], i: usize) -> Option<usize> {
    if !matches_cs(chars, i, "http") {
        return None;
    }
    let mut j = i + 4;
    if chars.get(j) == Some(&'s') {
        j += 1;
    }
    matches_cs(chars, j, "://").then_some(j + 3)
}

/// `(https?://)[^/@\s:]+:[^/@\s]+@` replaced by `\1[redacted]@`
fn url_userinfo(chars: &[char], i: usize) -> Option<(usize, String)> {
    let start = scheme_end(chars, i)?;
    let user_end = skip_while(chars, start, |c| !matches!(c, '/' | '@' | ':') && !c.is_whitespace());
    if user_end == start || chars.get(user_end) != Some(&':') {
        return None;
    }
    let pass_start = user_end + 1;
    let pass_end = skip_while(chars, pass_start, |c| !matches!(c, '/' | '@') && !c.is_whitespace());
    if pass_end == pass_start || chars.get(pass_end) != Some(&'@') {
        return None;
    }
    let mut text: String = chars[i..start].iter().collect();
    text.push_str("[redacted]@");
    Some((pass_end + 1, text))
}

/// `(?i)(bearer\s+)[A-Za-z0-9._~+/-]{8,}` replaced by `\1[redacted]`
fn bearer(chars: &[char], i: usize) -> Option<(usize, String)> {
    if !matches_ci(chars, i, "bearer") {
        return None;
    }
    let group_end = skip_while(chars, i + 6, char::is_whitespace);
    if group_end == i + 6 {
        return None;
    }
    let end = skip_while(chars, group_end, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '-')
    });
    (end - group_end >= 8).then(|| (end, kept(chars, i, group_end)))
}

/// `(https?://[^\s"'<>?]+)\?[^\s"'<>]*` replaced by `\1?[redacted]`
fn url_query(chars: &[char], i: usize) -> Option<(usize, String)> {
    let start = scheme_end(chars, i)?;
    let host_end = skip_while(chars, start, |c| {
        !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>' | '?')
    });
    if host_end == start || chars.get(host_end) != Some(&'?') {
        return None;
    }
    let end = skip_while(chars, host_end + 1, |c| {
        !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>')
    });
    let mut text: String = chars[i..=host_end].iter().collect();
    text.push_str(REDACTED);
    Some((end, text))
}

/// v1's `adapters.redact(value)`: bearer headers, `sk-` and JWT tokens, key assignments, credentials in URLs and
/// URL query strings are replaced by `[redacted]`.
pub fn redact_text(text: &str) -> String {
    let text = sub(text, authorization_bearer);
    let text = sub(&text, sk_or_jwt);
    let text = sub(&text, key_assignment);
    let text = sub(&text, url_userinfo);
    let text = sub(&text, bearer);
    sub(&text, url_query)
}

/// `(?i)(bearer\s+)[\w.\-+/=]+` of v1's `config.redact`.
fn config_bearer(chars: &[char], i: usize) -> Option<(usize, String)> {
    if !matches_ci(chars, i, "bearer") {
        return None;
    }
    let group_end = skip_while(chars, i + 6, char::is_whitespace);
    if group_end == i + 6 {
        return None;
    }
    let end = skip_while(chars, group_end, |c| {
        is_word(c) || matches!(c, '.' | '-' | '+' | '/' | '=')
    });
    (end > group_end).then(|| (end, kept(chars, i, group_end)))
}

/// `\b(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_\-]{12,}` of v1's `config.redact`.
fn config_key(chars: &[char], i: usize) -> Option<(usize, String)> {
    if i > 0 && is_word(chars[i - 1]) {
        return None;
    }
    ["sk-", "ts_live_", "ts_test_"]
        .iter()
        .find(|p| matches_cs(chars, i, p))
        .and_then(|prefix| {
            let start = i + prefix.len();
            let end = skip_while(chars, start, token_char);
            (end - start >= 12).then(|| (end, REDACTED.to_string()))
        })
}

/// v1's `config.redact` for a string: bearer tokens and `sk-` keys replaced, at most 12,000 characters.
pub fn config_redact(text: &str) -> String {
    let text = sub(text, config_bearer);
    sub(&text, config_key).chars().take(12000).collect()
}

/// `hub_intake._text`: an untrusted text, bounded, without terminal control sequences, control characters, private
/// keys or credentials.
pub fn clean_text(value: Option<&Value>, limit: usize) -> String {
    let Some(text) = value.and_then(Value::as_str) else {
        return String::new();
    };
    let chars: Vec<char> = text.chars().take(limit * 2).collect();
    // ANSI CSI sequences: ESC [ parameters intermediates final.
    let mut stripped = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\u{1b}' && chars.get(i + 1) == Some(&'[') {
            let params = skip_while(&chars, i + 2, |c| ('\u{30}'..='\u{3f}').contains(&c));
            let inter = skip_while(&chars, params, |c| ('\u{20}'..='\u{2f}').contains(&c));
            if chars.get(inter).is_some_and(|c| ('\u{40}'..='\u{7e}').contains(c)) {
                i = inter + 1;
                continue;
            }
        }
        stripped.push(chars[i]);
        i += 1;
    }
    let controlless: String = stripped
        .chars()
        .filter(|c| !matches!(*c as u32, 0..=8 | 0x0b..=0x1f | 0x7f))
        .collect();
    let scrubbed = private_keys(&controlless);
    redact_text(&scrubbed).chars().take(limit).collect()
}

/// `-----BEGIN [^-]*PRIVATE KEY-----.*?(?:-----END [^-]*PRIVATE KEY-----|$)` replaced by a marker.
fn private_keys(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if matches_cs(&chars, i, "-----BEGIN ") {
            let label_end = skip_while(&chars, i + 11, |c| c != '-');
            let header = "PRIVATE KEY-----";
            // `[^-]*` must be followed by PRIVATE KEY-----: try each split of the label, longest first.
            let label_start = i + 11;
            let split = (label_start..=label_end)
                .rev()
                .find(|p| matches_cs(&chars, *p, header) && p + header.chars().count() <= chars.len());
            if let Some(p) = split {
                let body = p + header.chars().count();
                let mut end = chars.len();
                let mut k = body;
                let mut closed = false;
                while k < chars.len() {
                    if matches_cs(&chars, k, "-----END ") {
                        let l_end = skip_while(&chars, k + 9, |c| c != '-');
                        if let Some(q) = (k + 9..=l_end).rev().find(|q| matches_cs(&chars, *q, header)) {
                            end = q + header.chars().count();
                            closed = true;
                            break;
                        }
                    }
                    k += 1;
                }
                if !closed && chars.last() == Some(&'\n') && end > body {
                    end -= 1;
                }
                out.push_str("[redacted private key]");
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `hub_intake._ref`: a bounded reference that is not a URL.
fn reference(value: Option<&Value>, limit: usize) -> Option<String> {
    let text = value?.as_str()?;
    let ok = (1..=limit).contains(&text.chars().count())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '-'));
    (ok && !text.starts_with("http:") && !text.starts_with("https:")).then(|| text.to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Cards.
// ---------------------------------------------------------------------------------------------------------------

/// `task_management.apply_lifecycle` for a card that has no jobs: the Trash state in `task_lifecycle:<id>` is merged
/// into the card. Imported cards never run jobs, so no cancellation is ever pending.
pub fn apply_lifecycle(view: &dyn View, mut card: Map<String, Value>) -> Map<String, Value> {
    let id = card.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let Some(state) = view.setting(&format!("task_lifecycle:{id}")).filter(truthy) else {
        return card;
    };
    let get = |key: &str| state.get(key).cloned().unwrap_or(Value::Null);
    card.insert("deleted_at".to_string(), get("deleted_at"));
    card.insert("restored_at".to_string(), get("restored_at"));
    card.insert(
        "restore_paused".to_string(),
        state.get("restore_paused").cloned().unwrap_or(json!(false)),
    );
    let pending: Vec<String> = state
        .get("active_job_ids")
        .map(crate::projects::support::strings)
        .unwrap_or_default();
    let mut ids = pending.clone();
    ids.sort();
    ids.dedup();
    let status = if !ids.is_empty() {
        "cancellation_requested"
    } else if truthy(&get("deleted_at")) {
        "hidden"
    } else {
        "restored"
    };
    card.insert("deletion".to_string(), json!({"status": status, "active_job_ids": ids}));
    if truthy(&get("deleted_at")) || state.get("restore_paused").is_some_and(truthy) {
        card.insert("autopilot".to_string(), json!(false));
    }
    card
}

/// `board._put(card)`: the lifecycle applied, `updated_at` set, the row replaced.
pub fn put_card(draft: &mut Draft<'_>, card: Map<String, Value>) {
    let mut card = apply_lifecycle(draft.view(), card);
    card.insert("updated_at".to_string(), json!(v1_timestamp(draft.now)));
    let id = card.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let before: Option<Card> = draft.view().card(&id);
    if let Ok(after) = Card::from_v1(&Value::Object(card))
        && let Some(event) = put(before.as_ref(), &after)
    {
        draft.emit(vec![event]);
    }
}

fn normalize_error() -> Rejection {
    invalid("Unknown hub task shape")
}

/// `HubIntake._normalize`: one hub task as an externally managed card, or `None` for Kordlet's own work.
///
/// `previous` is the card this task already became, so a known stage does not regress when a note carries no marker.
/// Only the first line of the note, exactly `Stage: plan|implement|test|review`, names a stage.
pub fn normalize(
    task: &Map<String, Value>,
    agents: &BTreeMap<String, Value>,
    project: &str,
    previous: Option<&Value>,
) -> Result<Option<Map<String, Value>>, Rejection> {
    let task_id = identifier(task.get("id"), "hub task")?;
    let status = task
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| STATUSES.contains(s));
    let (true, Some(source_status)) = (task_id.starts_with("task-"), status) else {
        return Err(normalize_error());
    };
    let source_updated = date(task.get("updated_at").or_else(|| task.get("created_at")))?;
    let created = date(task.get("created_at"))?;
    let agent_id = reference(
        task.get("owner")
            .filter(|v| truthy(v))
            .or_else(|| task.get("created_by")),
        160,
    );
    let agent = agent_id
        .as_ref()
        .and_then(|id| agents.get(id))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let creator_id = reference(task.get("created_by"), 160);
    let creator_tool = creator_id
        .as_ref()
        .and_then(|id| agents.get(id))
        .and_then(|a| a.get("tool"))
        .map(|t| crate::projects::support::py_str(t).to_lowercase())
        .unwrap_or_default();
    let source = match task.get("origin") {
        Some(Value::Object(origin)) => origin.get("source").cloned().unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => json!({}),
    };
    let tool = clean_text(agent.get("tool"), 80);
    let own = |text: &str| text.starts_with("swarmhub") || text.starts_with("kordlet");
    let project_name = casefold(&crate::projects::support::py_str(
        task.get("project").unwrap_or(&json!("")),
    ));
    if own(&creator_tool)
        || creator_id.as_deref().unwrap_or_default().starts_with("kordlet-")
        || own(&tool.to_lowercase())
        || agent_id.as_deref().unwrap_or_default().starts_with("kordlet-")
        || project_name == "swarmhub"
        || project_name == "kordlet"
        || matches!(source.as_str(), Some("swarmhub" | "kordlet"))
    {
        return Ok(None);
    }
    let mut progress = clean_text(task.get("note").or(Some(&json!(""))), 4000);
    let (first, rest) = match progress.split_once('\n') {
        Some((first, rest)) => (first.to_string(), rest.to_string()),
        None => (progress.clone(), String::new()),
    };
    let marker = STAGES.iter().find(|stage| first == format!("Stage: {stage}")).copied();
    let mut stage: Option<String> = marker.map(str::to_string);
    if marker.is_some() {
        progress = rest;
    }
    let before_stage = previous
        .and_then(|p| p.get("external_stage"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let (lane, card_status): (String, String);
    match source_status {
        "queued" => {
            lane = "backlog".into();
            card_status = "idle".into();
            stage = None;
        }
        "done" | "completed" => {
            lane = "done".into();
            card_status = "externally_reported".into();
            stage = stage.or(before_stage);
        }
        "active" => {
            let chosen = stage.or(before_stage).unwrap_or_else(|| "implement".to_string());
            // v1 indexes a table of the four stages here, so an earlier card that holds anything else fails.
            card_status = match chosen.as_str() {
                "plan" => "planning",
                "implement" => "implementing",
                "test" => "testing",
                "review" => "reviewing",
                _ => return Err(normalize_error()),
            }
            .to_string();
            lane = chosen.clone();
            stage = Some(chosen);
        }
        other => {
            let chosen = stage.or(before_stage).unwrap_or_else(|| "implement".to_string());
            lane = chosen.clone();
            card_status = other.to_string();
            stage = Some(chosen);
        }
    }
    let claim = task
        .get("claim")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let machine = reference(
        claim
            .get("machine")
            .filter(|v| truthy(v))
            .or_else(|| agent.get("machine")),
        160,
    );
    let origin = json!({"source": "agent_hub", "task_id": task_id, "agent_id": agent_id, "machine": machine,
        "tool": if tool.is_empty() { Value::Null } else { json!(tool) },
        "thread_id": reference(agent.get("thread"), 200),
        "task_reference": format!("tasks/{task_id}/task.json"),
        "task_show_argv": ["task-show", "--task", task_id]});
    let harness = match tool.as_str() {
        "codex" | "codex-subagent" => Some("codex"),
        "claude" | "claude-code" | "claude-subagent" => Some("claude"),
        _ => None,
    };
    let title = clean_text(task.get("title"), 240);
    let title = title.trim();
    let reported = v1_timestamp(source_updated);
    let summary_lead = if lane == "done" {
        "Externally reported completion; Kordlet has not verified this work. "
    } else {
        "External Agent Hub progress; managed by the original session. "
    };
    let mut card = Map::new();
    for (key, value) in [
        ("project", json!(project)),
        (
            "title",
            json!(if title.is_empty() {
                "External Agent Hub task"
            } else {
                title
            }),
        ),
        ("description", json!(clean_text(task.get("description"), 12000))),
        ("lane", json!(lane)),
        ("status", json!(card_status)),
        ("assignee", harness.map_or_else(|| json!({}), |h| json!({"harness": h}))),
        ("autopilot", json!(false)),
        ("run_id", Value::Null),
        ("target_branch", Value::Null),
        ("completion_action", json!("verify")),
        ("revision", json!(0)),
        ("origin", origin),
        ("managed_externally", json!(true)),
        ("read_only", json!(true)),
        ("external_status", json!(source_status)),
        ("external_stage", stage.as_ref().map_or(Value::Null, |s| json!(s))),
        ("external_progress", json!(progress)),
        ("external_reported_at", json!(reported)),
        (
            "summary",
            json!(format!(
                "{summary_lead}{}",
                progress.chars().take(3000).collect::<String>()
            )),
        ),
        ("created_at", json!(v1_timestamp(created))),
        ("created_by", json!("agent_hub_intake")),
        ("terminal_permissions", json!({"merge": false, "deploy": false})),
    ] {
        card.insert(key.to_string(), value);
    }
    if lane == "done" {
        card.insert(
            "completion".to_string(),
            json!({"action": "externally_reported", "verified": false, "reported_at": reported}),
        );
    }
    Ok(Some(card))
}

fn same_text(a: &Value, b: &str) -> bool {
    a.as_str() == Some(b)
}

/// `HubIntake.refresh`, the part after the reads: one hub snapshot in one decision. The tasks and agents come in the
/// body (`{"tasks": [...], "agents": [...]}`); the mapping, the `since` bound and the per-poll budget come from the
/// owner's configuration. Unchanged tasks write nothing, a task never moves a card to another project, and an older
/// snapshot never moves a card backwards.
///
/// Answers `{"imported", "updated", "skipped", "unmatched", "ambiguous"}`, which the poller records as its status.
pub fn import(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let settings = match settings(ctx.config) {
        Ok(Some(settings)) => settings,
        Ok(None) => return Err(invalid("disabled")),
        Err(IntakeError(reason)) => return Err(invalid(reason)),
    };
    let (Some(Value::Array(tasks)), Some(Value::Array(agent_rows))) = (body.get("tasks"), body.get("agents")) else {
        return Err(invalid("invalid_response"));
    };
    let agents: BTreeMap<String, Value> = agent_rows
        .iter()
        .filter_map(|row| Some((row.get("id")?.as_str()?.to_string(), row.clone())))
        .filter(|(_, row)| row.is_object())
        .collect();
    let mut d = Draft::new(ctx, Init::Projects);
    let projects = d.projects.clone();
    let (mut unmatched, mut ambiguous) = (0_i64, 0_i64);
    let mut candidates: Vec<(&Map<String, Value>, String)> = Vec::new();
    for task in tasks {
        let Some(task) = task
            .as_object()
            .filter(|t| t.get("project").is_some_and(Value::is_string))
        else {
            continue;
        };
        let Ok(updated) = date(task.get("updated_at").or_else(|| task.get("created_at"))) else {
            continue;
        };
        if updated < settings.since {
            continue;
        }
        match project_target(task["project"].as_str().unwrap_or_default(), &settings, &projects) {
            Ok(target) => candidates.push((task, target)),
            Err(Unmapped::Ambiguous) => ambiguous += 1,
            Err(Unmapped::Unmatched) => unmatched += 1,
        }
    }
    // Oldest first prevents a busy stream of new tasks starving history; unchanged rows do not consume the budget.
    let order = |task: &Map<String, Value>| {
        task.get("updated_at")
            .or_else(|| task.get("created_at"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    candidates.sort_by_key(|(task, _)| order(task));
    let (mut imported, mut updated, mut skipped) = (0_i64, 0_i64, 0_i64);
    for (task, project) in &candidates {
        if (imported + updated) as usize >= settings.maximum {
            break;
        }
        if !projects.get(project).and_then(|p| p.get("managed")).is_some_and(truthy) {
            skipped += 1;
            continue;
        }
        let Ok(task_id) = identifier(task.get("id"), "hub task") else {
            skipped += 1;
            continue;
        };
        let origin = d.view().entity(ORIGIN_KIND, &task_id);
        let previous = match &origin {
            Some(row) => match row
                .get("card_id")
                .and_then(Value::as_str)
                .and_then(|id| d.view().card(id))
            {
                Some(card) => Some(apply_lifecycle(
                    d.view(),
                    card.to_v1().as_object().cloned().unwrap_or_default(),
                )),
                None => {
                    skipped += 1;
                    continue;
                }
            },
            None => None,
        };
        let previous_value = previous.clone().map(Value::Object);
        let Ok(Some(mut card)) = normalize(task, &agents, project, previous_value.as_ref()) else {
            skipped += 1;
            continue;
        };
        if let Some(row) = &origin {
            let stale = match (
                date(card.get("external_reported_at")),
                date(row.get("source_updated_at")),
            ) {
                (Ok(new), Ok(old)) => new < old,
                _ => true,
            };
            if !same_text(&row["project"], project) || stale {
                skipped += 1;
                continue;
            }
        }
        let fingerprint = sha256_str(&py_dumps(&Value::Object(card.clone())));
        if origin
            .as_ref()
            .is_some_and(|row| same_text(&row["fingerprint"], &fingerprint))
        {
            continue;
        }
        let card_id = match &origin {
            Some(row) => row["card_id"].as_str().unwrap_or_default().to_string(),
            None => new_id("card", ctx.now, ctx.entropy),
        };
        card.insert("id".to_string(), json!(card_id));
        put_card(&mut d, card.clone());
        let stamp = v1_timestamp(ctx.now);
        let reported = card["external_reported_at"].clone();
        let mut set = Map::new();
        set.insert("source_updated_at".to_string(), reported);
        set.insert("fingerprint".to_string(), json!(fingerprint));
        if origin.is_none() {
            set.insert("task_id".to_string(), json!(task_id));
            set.insert("card_id".to_string(), json!(card_id));
            set.insert("project".to_string(), json!(project));
            set.insert("imported_at".to_string(), json!(stamp));
        }
        d.field_change(ORIGIN_KIND, &task_id, set, Vec::new());
        let data = json!({"card_id": card_id, "task_id": task_id, "lane": card["lane"],
            "external_status": card["external_status"], "verified": false});
        d.event(
            if origin.is_some() {
                "card.external_updated"
            } else {
                "card.external_imported"
            },
            data.as_object().cloned().unwrap_or_default(),
            None,
        );
        if origin.is_some() {
            updated += 1;
        } else {
            imported += 1;
        }
    }
    let reply = json!({"imported": imported, "updated": updated, "skipped": skipped, "unmatched": unmatched,
        "ambiguous": ambiguous});
    Ok(Decision {
        events: d.into_events(),
        reply: Reply::V1(reply),
        ..Decision::empty()
    })
}

/// The card kind, re-exported for the facade's mutation guard.
pub const CARD_KIND: EntityKind = card::KIND;

#[cfg(test)]
mod tests {
    use kordlet_types::TsUs;
    use serde_json::json;

    use super::*;
    use crate::command::system::Cmd;
    use crate::engine::Command;
    use crate::projects::testing::{START, World};

    fn stamp(seconds: i64) -> String {
        v1_timestamp(TsUs(START + seconds * 1_000_000))
    }

    struct Hub {
        world: World,
        at: i64,
        task: Value,
        agent: Value,
        tasks: Vec<Value>,
        agents: Vec<Value>,
        config: Value,
    }

    impl Hub {
        fn new() -> Hub {
            let task = json!({"id": "task-approved-1", "title": "Approved external feature",
                "description": "Human-authorized existing work", "project": "/original/source",
                "created_by": "direct-codex", "owner": "direct-codex", "created_at": stamp(0), "updated_at": stamp(0),
                "status": "active", "note": "Stage: plan\nInspecting the approved source",
                "claim": {"machine": "original-machine"}});
            let agent = json!({"id": "direct-codex", "machine": "original-machine", "tool": "codex",
                "thread": "original-chat-123", "heartbeat_at": stamp(0)});
            let config = json!({"projects": {
                "approved": {"managed": true, "authorization": "Observe approved existing external work",
                    "completion_action": "verify"},
                "fixture": {"authorization": "Separate operator fixture"}},
                "hub_intake": {"enabled": true, "command": ["read-only-hub"], "project_map": {"/original/source": "approved"},
                    "since": stamp(-60), "interval_s": 30, "timeout_s": 3}});
            Hub {
                world: World::new(config.clone()),
                at: 0,
                tasks: vec![task.clone()],
                agents: vec![agent.clone()],
                task,
                agent,
                config,
            }
        }

        fn reconfigure(&mut self, edit: impl FnOnce(&mut Value)) {
            edit(&mut self.config);
            self.world.config = Config::from_v1(&self.config);
        }

        fn sync(&mut self) {
            if let Some(first) = self.tasks.first_mut() {
                *first = self.task.clone();
            }
            if let Some(first) = self.agents.first_mut() {
                *first = self.agent.clone();
            }
        }

        fn run(&mut self) -> Result<Decision, Rejection> {
            self.sync();
            let body = obj(json!({"tasks": self.tasks, "agents": self.agents}));
            self.world.run(Command::System(Cmd::ImportHub { body }))
        }

        fn refresh(&mut self) -> Value {
            match self.run().expect("imported").reply {
                Reply::V1(value) => value,
                other => panic!("{other:?}"),
            }
        }

        fn advance(&mut self, status: &str, note: &str) -> Value {
            self.at += 1;
            self.task["status"] = json!(status);
            self.task["note"] = json!(note);
            self.task["updated_at"] = json!(stamp(self.at));
            self.refresh()
        }

        fn cards(&self) -> Vec<Value> {
            self.world.view.docs_of(&card::KIND).map(|d| d.doc.clone()).collect()
        }

        fn card(&self) -> Value {
            self.cards().into_iter().next().expect("a card")
        }
    }

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("an object")
    }

    #[test]
    fn a_hub_task_becomes_an_externally_managed_card_without_launching_work() {
        let mut hub = Hub::new();
        let result = hub.refresh();
        assert_eq!(result["imported"], json!(1));
        let card = hub.card();
        assert_eq!(
            (card["lane"].clone(), card["status"].clone()),
            (json!("plan"), json!("planning"))
        );
        assert_eq!(card["external_progress"], json!("Inspecting the approved source"));
        assert_eq!(card["assignee"], json!({"harness": "codex"}));
        assert_eq!(card["managed_externally"], json!(true));
        assert_eq!(card["read_only"], json!(true));
        assert_eq!(card["autopilot"], json!(false));
        assert_eq!(card["run_id"], json!(null));
        assert_eq!(card["project"], json!("approved"));
        assert_eq!(
            card["origin"],
            json!({"source": "agent_hub", "task_id": "task-approved-1", "agent_id": "direct-codex",
                "machine": "original-machine", "tool": "codex", "thread_id": "original-chat-123",
                "task_reference": "tasks/task-approved-1/task.json", "task_show_argv": ["task-show", "--task", "task-approved-1"]})
        );
        assert_eq!(card["terminal_permissions"], json!({"merge": false, "deploy": false}));
        assert_eq!(card["created_by"], json!("agent_hub_intake"));
        assert_eq!(card["external_reported_at"], json!(stamp(0)));
        assert!(card["id"].as_str().is_some_and(|id| id.starts_with("card-")));
        assert!(hub.world.view.nonterminal_runs().is_empty() && hub.world.view.queued_steps().is_empty());
        let origin = hub
            .world
            .view
            .entity(ORIGIN_KIND, "task-approved-1")
            .expect("an origin row");
        assert_eq!(origin["card_id"], card["id"]);
        assert_eq!(origin["project"], json!("approved"));
        assert_eq!(origin["source_updated_at"], json!(stamp(0)));
        assert_eq!(origin["fingerprint"].as_str().map(str::len), Some(64));
    }

    #[test]
    fn an_active_task_whose_card_remembers_an_unknown_stage_is_refused_as_v1_refuses_it() {
        // v1 looks the status text up in a table of the four stages, so anything else raises and the task is skipped.
        let task = obj(json!({"id": "task-1", "status": "active", "created_at": "2026-01-01T00:00:00Z"}));
        let none = BTreeMap::new();
        for stage in ["plan", "implement", "test", "review"] {
            let previous = json!({"external_stage": stage});
            assert!(normalize(&task, &none, "demo", Some(&previous)).is_ok(), "{stage}");
        }
        let previous = json!({"external_stage": "weird"});
        assert!(normalize(&task, &none, "demo", Some(&previous)).is_err());
        // A blocked task does not look the stage up: it keeps whatever the card held.
        let blocked = obj(json!({"id": "task-1", "status": "blocked", "created_at": "2026-01-01T00:00:00Z"}));
        let card = normalize(&blocked, &none, "demo", Some(&previous))
            .expect("accepted")
            .expect("a card");
        assert_eq!(card["lane"], json!("weird"));
    }

    #[test]
    fn the_stage_comes_only_from_the_exact_first_line() {
        let mut hub = Hub::new();
        hub.refresh();
        let original = hub.card()["id"].clone();
        for (stage, expected) in [
            ("implement", "implementing"),
            ("test", "testing"),
            ("review", "reviewing"),
        ] {
            hub.advance("active", &format!("Stage: {stage}\nRecorded external progress"));
            let card = hub.card();
            assert_eq!(
                (card["lane"].clone(), card["status"].clone()),
                (json!(stage), json!(expected))
            );
            assert_eq!(card["id"], original);
        }
        for ambiguous in [
            "Testing the feature",
            "stage: test\nNot the convention",
            " Stage: test\nLeading space",
            "Progress\nStage: review",
            "Stage: test now",
        ] {
            hub.advance("active", ambiguous);
            assert_eq!(hub.card()["lane"], json!("review"), "{ambiguous}");
            assert_eq!(hub.card()["external_progress"], json!(ambiguous));
        }
    }

    #[test]
    fn a_first_unknown_active_stage_defaults_to_work_and_a_known_stage_does_not_regress() {
        let mut hub = Hub::new();
        hub.task["note"] = json!("Working on the authorized task");
        hub.refresh();
        assert_eq!(hub.card()["lane"], json!("implement"));
        hub.advance("active", "Stage: test\nRunning checks");
        hub.advance("active", "Checks still running; no new stage marker");
        assert_eq!(
            (hub.card()["lane"].clone(), hub.card()["status"].clone()),
            (json!("test"), json!("testing"))
        );
        hub.advance("active", "Stage: review\nIndependent review");
        hub.advance("active", "Review update without marker");
        assert_eq!(hub.card()["lane"], json!("review"));
    }

    #[test]
    fn a_task_with_a_malformed_timestamp_cannot_abort_a_healthy_import() {
        let mut hub = Hub::new();
        let mut broken = hub.task.clone();
        broken["id"] = json!("task-invalid-time");
        broken["updated_at"] = json!("not a time");
        hub.tasks.insert(0, broken);
        hub.agents.push(json!({"id": "other", "tool": "codex"}));
        // The healthy task is the second row now; `sync` only refreshes the first.
        hub.tasks[1] = hub.task.clone();
        let body = obj(json!({"tasks": hub.tasks, "agents": hub.agents}));
        let Reply::V1(result) = hub
            .world
            .run(Command::System(Cmd::ImportHub { body }))
            .expect("imported")
            .reply
        else {
            panic!("a v1 reply")
        };
        assert_eq!(result["imported"], json!(1));
        assert_eq!(hub.card()["origin"]["task_id"], json!("task-approved-1"));
    }

    #[test]
    fn queued_failed_blocked_and_completed_tasks_have_truthful_distinct_states() {
        let mut hub = Hub::new();
        hub.advance("queued", "Waiting for its original agent");
        assert_eq!(
            (hub.card()["lane"].clone(), hub.card()["status"].clone()),
            (json!("backlog"), json!("idle"))
        );
        assert_eq!(hub.card()["external_stage"], json!(null));
        hub.advance("active", "Stage: test\nTesting");
        hub.advance("blocked", "Waiting for original operator input");
        assert_eq!(
            (hub.card()["lane"].clone(), hub.card()["status"].clone()),
            (json!("test"), json!("blocked"))
        );
        hub.advance("failed", "External test failed");
        assert_eq!(
            (hub.card()["lane"].clone(), hub.card()["status"].clone()),
            (json!("test"), json!("failed"))
        );
        hub.advance("cancelled", "Dropped");
        assert_eq!(hub.card()["status"], json!("cancelled"));
        hub.advance("done", "External agent reports all checks passed");
        let card = hub.card();
        assert_eq!(
            (card["lane"].clone(), card["status"].clone()),
            (json!("done"), json!("externally_reported"))
        );
        assert_eq!(card["completion"]["action"], json!("externally_reported"));
        assert_eq!(card["completion"]["verified"], json!(false));
        assert!(
            card["summary"]
                .as_str()
                .unwrap_or_default()
                .contains("Kordlet has not verified")
        );
        assert!(card["completion"].get("head").is_none());
        assert_eq!(
            card["external_stage"],
            json!("test"),
            "a finished task keeps the stage it last reported"
        );
        assert!(hub.world.view.queued_steps().is_empty());
    }

    #[test]
    fn an_unchanged_poll_adds_no_events_and_the_origin_survives_a_restart() {
        let mut hub = Hub::new();
        hub.refresh();
        let first = hub.card();
        let unchanged = hub.run().expect("polled");
        assert!(unchanged.events.is_empty());
        assert_eq!(
            unchanged.reply,
            Reply::V1(json!({"imported": 0, "updated": 0, "skipped": 0, "unmatched": 0, "ambiguous": 0}))
        );
        // A restart keeps every row in the journal; a fresh decider sees the same origin.
        hub.reconfigure(|_| {});
        let result = hub.refresh();
        assert_eq!(
            (result["imported"].clone(), result["updated"].clone()),
            (json!(0), json!(0))
        );
        assert_eq!(hub.card()["id"], first["id"]);
    }

    #[test]
    fn a_stale_source_snapshot_cannot_move_a_card_backwards() {
        let mut hub = Hub::new();
        hub.refresh();
        let original_time = hub.task["updated_at"].clone();
        hub.advance("active", "Stage: review\nReviewing");
        let newer = hub.card();
        hub.task["updated_at"] = original_time;
        hub.task["note"] = json!("Stage: plan\nStale view");
        let result = hub.refresh();
        assert_eq!(result["skipped"], json!(1));
        assert_eq!(hub.card(), newer);
    }

    #[test]
    fn since_unknown_projects_unmanaged_targets_and_kordlets_own_tasks_are_excluded() {
        let mut hub = Hub::new();
        let mut old = hub.task.clone();
        old["id"] = json!("task-old");
        old["updated_at"] = json!(stamp(-86_400));
        let mut unknown = hub.task.clone();
        unknown["id"] = json!("task-unknown");
        unknown["project"] = json!("/not-enrolled");
        let mut own = hub.task.clone();
        own["id"] = json!("task-own");
        own["owner"] = json!("kordlet-worker");
        hub.tasks.extend([old, unknown, own]);
        hub.agents
            .push(json!({"id": "kordlet-worker", "tool": "swarmhub", "machine": "machine"}));
        let result = hub.refresh();
        assert_eq!(hub.cards().len(), 1);
        assert_eq!(result["unmatched"], json!(1));
        assert_eq!(result["skipped"], json!(1), "Kordlet's own task is skipped, not mapped");
        // A mapping to an unmanaged project admits nothing, and never moves the existing card.
        hub.reconfigure(|c| c["hub_intake"]["project_map"]["/original/source"] = json!("fixture"));
        let moved = hub.advance("active", "Stage: implement\nShould not switch project");
        assert_eq!(moved["unmatched"], json!(3));
        assert_eq!(hub.cards().len(), 1);
        assert_eq!(hub.card()["project"], json!("approved"));
    }

    fn auto(hub: &mut Hub, repo: &str) {
        hub.reconfigure(|c| {
            c["projects"]["approved"]["github_repo"] = json!(repo);
            c["hub_intake"]["project_map"] = json!({});
            c["hub_intake"]["auto_map_projects"] = json!(true);
        });
    }

    fn single(hub: &mut Hub, id: &str, project: &str) -> Value {
        let mut task = hub.task.clone();
        task["id"] = json!(id);
        task["project"] = json!(project);
        hub.tasks = vec![task];
        let body = obj(json!({"tasks": hub.tasks, "agents": hub.agents}));
        match hub
            .world
            .run(Command::System(Cmd::ImportHub { body }))
            .expect("imported")
            .reply
        {
            Reply::V1(value) => value,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn automatic_mapping_supports_a_unique_plain_name_windows_and_posix_paths_and_the_canonical_repository() {
        let mut hub = Hub::new();
        auto(&mut hub, "owner/Gadget");
        for (index, source) in [
            "Gadget",
            "C:\\Users\\user\\Development\\Gadget",
            "/home/user/code/Gadget/",
            "owner/Gadget",
        ]
        .iter()
        .enumerate()
        {
            let result = single(&mut hub, &format!("task-auto-{index}"), source);
            assert_eq!(result["imported"], json!(1), "{source}");
        }
        assert_eq!(hub.cards().len(), 4);
        assert!(hub.cards().iter().all(|c| c["project"] == json!("approved")));
        assert!(hub.world.view.nonterminal_runs().is_empty() && hub.world.view.queued_steps().is_empty());
    }

    #[test]
    fn automatic_mapping_is_opt_in_ambiguous_names_skip_and_the_exact_map_wins() {
        let mut hub = Hub::new();
        auto(&mut hub, "first/Gadget");
        hub.reconfigure(|c| {
            c["projects"]["second"] =
                json!({"managed": true, "github_repo": "second/Gadget", "authorization": "Observe only"});
        });
        let ambiguous = single(&mut hub, "task-1", "/code/Gadget");
        assert_eq!(ambiguous["ambiguous"], json!(1));
        assert!(hub.cards().is_empty());
        assert_eq!(single(&mut hub, "task-2", "first/Gadget")["imported"], json!(1));
        hub.reconfigure(|c| c["hub_intake"]["project_map"] = json!({"/code/Gadget": "second"}));
        assert_eq!(
            single(&mut hub, "task-explicit-map", "/code/Gadget")["imported"],
            json!(1)
        );
        let mapped = hub
            .cards()
            .into_iter()
            .find(|c| c["origin"]["task_id"] == json!("task-explicit-map"))
            .expect("a card");
        assert_eq!(mapped["project"], json!("second"));
        // Without the opt-in, nothing maps by name.
        hub.reconfigure(|c| {
            c["hub_intake"]["auto_map_projects"] = json!(false);
        });
        assert_eq!(single(&mut hub, "task-3", "first/Gadget")["unmatched"], json!(1));
    }

    #[test]
    fn automatic_mapping_never_matches_another_owners_repository_or_a_credential_url() {
        let mut hub = Hub::new();
        auto(&mut hub, "owner/Gadget");
        for source in [
            "other/Gadget",
            "https://github.com/owner/Gadget",
            "https://user:password@example.invalid/Gadget",
            "Unknown",
            "a?b",
            "a#b",
            "x@y",
        ] {
            let result = single(&mut hub, "task-x", source);
            assert_eq!(result["unmatched"], json!(1), "{source}");
        }
        assert!(hub.cards().is_empty());
    }

    #[test]
    fn missing_agent_metadata_is_unknown_without_fabricating_a_harness_or_links() {
        let mut hub = Hub::new();
        hub.agents.clear();
        let body = obj(json!({"tasks": hub.tasks, "agents": []}));
        hub.world
            .run(Command::System(Cmd::ImportHub { body }))
            .expect("imported");
        let card = hub.card();
        assert_eq!(card["assignee"], json!({}));
        assert_eq!(card["origin"]["tool"], json!(null));
        assert_eq!(card["origin"]["thread_id"], json!(null));
        assert!(card["origin"].get("thread_url").is_none());
        assert_eq!(card["origin"]["machine"], json!("original-machine"));
    }

    #[test]
    fn credentials_control_sequences_and_untrusted_execution_fields_are_not_imported() {
        let mut hub = Hub::new();
        hub.task["note"] =
            json!("Stage: implement\nBearer abcdefghijklmnop API_KEY=private-fixture-value\u{0}\u{1b}[31m");
        hub.task["authorization"] = json!("private authorization never copied");
        hub.task["autopilot"] = json!(true);
        hub.task["external_plan"] = json!({"tasks": [{"prompt": "Never execute"}]});
        hub.task["target_branch"] = json!("main");
        hub.agent["thread"] = json!("https://user:credential@example.invalid/path?token=sensitive");
        hub.refresh();
        let serialized = json!(hub.cards()).to_string();
        for value in [
            "abcdefghijklmnop",
            "private-fixture-value",
            "private authorization",
            "Never execute",
            "credential@example",
            "sensitive",
        ] {
            assert!(!serialized.contains(value), "{value}");
        }
        let card = hub.card();
        assert_eq!(card["autopilot"], json!(false));
        assert_eq!(card["target_branch"], json!(null));
        assert_eq!(card["origin"]["thread_id"], json!(null));
        assert!(
            card["external_progress"]
                .as_str()
                .unwrap_or_default()
                .contains("Bearer [redacted]")
        );
        assert!(
            card["external_progress"]
                .as_str()
                .unwrap_or_default()
                .contains("API_KEY=[redacted]")
        );
        assert!(!serialized.contains('\u{1b}') && !serialized.contains("\\u0000"));
    }

    #[test]
    fn a_disabled_or_invalid_intake_admits_nothing() {
        let mut hub = Hub::new();
        let cases = [
            json!({"enabled": false}),
            json!({"enabled": true}),
            json!({"enabled": "yes"}),
            json!({"enabled": true, "command": ["hub", "transcripts"], "project_map": {"/a": "approved"}, "since": stamp(0)}),
            json!({"enabled": true, "command": [], "project_map": {"/a": "approved"}, "since": stamp(0)}),
            json!({"enabled": true, "command": ["hub"], "since": stamp(0)}),
            json!({"enabled": true, "command": ["hub"], "project_map": {"/a": "bad id"}, "since": stamp(0)}),
            json!({"enabled": true, "command": ["hub"], "project_map": {"/a": "approved"}, "since": "yesterday"}),
            json!({"enabled": true, "command": ["hub"], "project_map": {"/a": "approved"}, "since": stamp(0), "interval_s": true}),
        ];
        for settings in cases {
            hub.reconfigure(|c| c["hub_intake"] = settings.clone());
            let result = hub.run();
            assert!(matches!(result, Err(Rejection::BadRequest(_))), "{settings}");
        }
        assert!(hub.cards().is_empty());
        hub.reconfigure(|c| c["hub_intake"] = json!({"enabled": false}));
        assert_eq!(hub.run().map(|_| ()), Err(Rejection::BadRequest("disabled".into())));
        hub.reconfigure(|c| c["hub_intake"] = json!({"enabled": true, "command": ["hub"], "since": stamp(0)}));
        assert_eq!(
            hub.run().map(|_| ()),
            Err(Rejection::BadRequest("invalid_configuration".into()))
        );
    }

    #[test]
    fn the_settings_are_clamped_as_v1_clamps_them() {
        let config = Config::from_v1(&json!({"hub_intake": {"enabled": true, "command": ["hub", "--fixed"],
            "project_map": {"/a": "approved"}, "since": stamp(0), "interval_s": 1, "timeout_s": 999,
            "max_tasks_per_poll": 5000.7}}));
        let settings = settings(&config).expect("valid").expect("enabled");
        assert_eq!(settings.command, ["hub", "--fixed"]);
        assert_eq!(
            (settings.interval_s, settings.timeout_s, settings.maximum),
            (15.0, 25.0, 100)
        );
        assert_eq!(settings.since, TsUs(START));
        assert!(!settings.auto_map_projects);
        let defaults = Config::from_v1(
            &json!({"hub_intake": {"enabled": true, "command": ["hub"], "auto_map_projects": true,
            "since": stamp(0)}}),
        );
        let defaults = super::settings(&defaults).expect("valid").expect("enabled");
        assert_eq!(
            (defaults.interval_s, defaults.timeout_s, defaults.maximum),
            (30.0, 20.0, 50)
        );
        assert_eq!(super::settings(&Config::default()), Ok(None));
        let low = Config::from_v1(
            &json!({"hub_intake": {"enabled": true, "command": ["hub"], "auto_map_projects": true,
            "since": stamp(0), "timeout_s": 0, "max_tasks_per_poll": 0}}),
        );
        let low = super::settings(&low).expect("valid").expect("enabled");
        assert_eq!((low.timeout_s, low.maximum), (1.0, 1));
    }

    #[test]
    fn the_per_poll_budget_eventually_admits_every_changed_task() {
        let mut hub = Hub::new();
        hub.reconfigure(|c| c["hub_intake"]["max_tasks_per_poll"] = json!(1));
        let mut second = hub.task.clone();
        second["id"] = json!("task-approved-2");
        hub.tasks.push(second);
        assert_eq!(hub.refresh()["imported"], json!(1));
        assert_eq!(hub.refresh()["imported"], json!(1));
        assert_eq!(hub.cards().len(), 2);
        assert_eq!(hub.refresh()["imported"], json!(0));
    }

    #[test]
    fn a_card_in_trash_keeps_its_lifecycle_when_the_hub_updates_it() {
        let mut hub = Hub::new();
        hub.refresh();
        let id = hub.card()["id"].as_str().expect("an id").to_string();
        hub.world.view.put_setting(
            &format!("task_lifecycle:{id}"),
            json!({"deleted_at": stamp(5), "restore_paused": false, "active_job_ids": []}),
        );
        hub.task["autopilot"] = json!(true);
        hub.advance("active", "Stage: test\nChecking");
        let card = hub.card();
        assert_eq!(card["deleted_at"], json!(stamp(5)));
        assert_eq!(card["deletion"], json!({"status": "hidden", "active_job_ids": []}));
        assert_eq!(card["autopilot"], json!(false));
        assert_eq!(card["lane"], json!("test"));
        assert_eq!(
            card["updated_at"],
            json!(stamp(0)),
            "the card is stamped with the controller clock"
        );
    }

    #[test]
    fn text_scrubbing_removes_terminal_sequences_control_characters_and_private_keys() {
        assert_eq!(
            clean_text(Some(&json!("a\u{1b}[31mred\u{1b}[0m\u{0}\u{7}\u{b}b\tc\nd")), 100),
            "aredb\tc\nd"
        );
        assert_eq!(clean_text(Some(&json!(7)), 10), "");
        assert_eq!(clean_text(None, 10), "");
        assert_eq!(clean_text(Some(&json!("x".repeat(500))), 40).chars().count(), 40);
        let key = "before -----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJB\n-----END RSA PRIVATE KEY----- after";
        assert_eq!(
            clean_text(Some(&json!(key)), 500),
            "before [redacted private key] after"
        );
        let open = "x -----BEGIN PRIVATE KEY-----\nabc";
        assert_eq!(clean_text(Some(&json!(open)), 500), "x [redacted private key]");
        assert_eq!(
            clean_text(Some(&json!("-----BEGIN CERTIFICATE-----\nabc")), 500),
            "-----BEGIN CERTIFICATE-----\nabc"
        );
    }

    #[test]
    fn the_credential_patterns_match_what_v1_redacts() {
        let cases = [
            (
                "Authorization: Bearer abc.def-ghi123",
                "Authorization: Bearer [redacted]",
            ),
            ("authorization = bearer 'xyz'", "authorization = bearer 'xyz'"),
            ("key sk-abcdefghijklmnopqrstuvwx end", "key [redacted] end"),
            ("short sk-abc end", "short sk-abc end"),
            ("xsk-abcdefghijklmnopqrstuvwx", "xsk-abcdefghijklmnopqrstuvwx"),
            ("ts_live_abcdefghijklm0 ts_test_abcdefghijklm1", "[redacted] [redacted]"),
            ("jwt eyJhbGciOiJI.payload.signature end", "jwt [redacted] end"),
            ("eyJshort.a.b", "eyJshort.a.b"),
            ("password: hunter2, next", "password: [redacted], next"),
            ("{\"api_key\": \"abc123\"}", "{\"api_key\": \"[redacted]\"}"),
            (
                "db_password=abc secret-token = xyz",
                "db_password=[redacted] secret-token = [redacted]",
            ),
            ("ACCESS-TOKEN:value", "ACCESS-TOKEN:[redacted]"),
            ("passwords are fine", "passwords are fine"),
            (
                "see https://user:pass@host.example/path now",
                "see https://[redacted]@host.example/path now",
            ),
            (
                "see https://host/path?token=abc&x=1 now",
                "see https://host/path?[redacted] now",
            ),
            ("see http://host/path now", "see http://host/path now"),
            ("Bearer abcdefgh1", "Bearer [redacted]"),
            ("Bearer short", "Bearer short"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_text(input), expected, "{input}");
        }
        assert_eq!(
            config_redact("Bearer abc+/=.def tail sk-abcdefghijklmnopqr"),
            "Bearer [redacted] tail [redacted]"
        );
        assert_eq!(config_redact("Bearer ab"), "Bearer [redacted]");
        assert_eq!(config_redact(&"y".repeat(13_000)).chars().count(), 12_000);
    }

    #[test]
    fn a_token_that_ends_in_a_dash_is_cut_before_it_as_the_word_boundary_requires() {
        // `\b` after `[A-Za-z0-9_-]{12,}` fails after a dash, so the match gives back the dash.
        assert_eq!(redact_text("sk-abcdefghijkl- tail"), "[redacted]- tail");
        assert_eq!(redact_text("sk-abcdefghijklm tail"), "[redacted] tail");
    }
}

#[cfg(test)]
mod property_tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::projects::testing::arb_json;

    proptest! {
        #[test]
        fn scrubbing_never_panics_and_bounds_its_output(text in "(?s).{0,300}", limit in 1usize..200) {
            let _ = redact_text(&text);
            let _ = config_redact(&text);
            let cleaned = clean_text(Some(&json!(text)), limit);
            prop_assert!(cleaned.chars().count() <= limit);
            prop_assert!(!cleaned.chars().any(|c| matches!(c as u32, 0..=8 | 0x0b..=0x1f | 0x7f)));
        }

        #[test]
        fn a_planted_bearer_token_after_a_space_never_survives_plain_text(
            prefix in "[a-z ]{0,20}", token in "[A-Za-z0-9]{12,30}", suffix in "[a-z ]{0,20}"
        ) {
            let text = format!("{prefix} Bearer {token} {suffix}");
            prop_assert!(!redact_text(&text).contains(&token));
            prop_assert!(!config_redact(&text).contains(&token));
        }

        #[test]
        fn a_task_of_any_shape_normalises_or_is_refused_without_panicking(task in arb_json(), agents in arb_json()) {
            let Some(task) = task.as_object() else { return Ok(()) };
            let agents: std::collections::BTreeMap<String, Value> = agents
                .as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            if let Ok(Some(card)) = normalize(task, &agents, "demo", None) {
                prop_assert_eq!(card["autopilot"].clone(), json!(false));
                prop_assert_eq!(card["read_only"].clone(), json!(true));
                prop_assert_eq!(card["run_id"].clone(), Value::Null);
                prop_assert!(card["summary"].as_str().is_some());
            }
        }
    }
}
