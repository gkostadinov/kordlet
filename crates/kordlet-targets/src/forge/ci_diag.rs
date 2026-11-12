//! Diagnosis of failed CI checks: bounded, redacted excerpts of check output and Actions job logs.
//!
//! Everything a check or a log says is untrusted text. It is cleaned before anyone sees it: terminal escapes and control
//! characters go first (so a secret cannot be split by them and rejoined afterwards), then explicit secret values and
//! secret-shaped text, then every URL. Only windows around error lines are kept, and the whole excerpt is bounded.
//! Raw job logs are never persisted.
//!
//! Ported from `scripts/merge_github_pr.py:27-48` (`safe_excerpt`, `error_windows`) and the record shapes of `ci_failed`
//! (`:266-325`).
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

/// The most text the diagnostics of one failure may hold in total.
pub const DIAGNOSTIC_MAX: usize = 12_000;
/// The most text one failed check may add (before its log windows).
pub const SNIPPET_MAX: usize = 4_000;
/// The longest line kept in a window.
pub const LINE_MAX: usize = 1_600;
/// The most raw job-log bytes read for one failure.
pub const LOG_MAX: usize = 20 * 1024 * 1024;
/// The replacement for removed text.
pub const REDACTED: &str = "[redacted]";

/// The values of the environment variables whose names suggest a secret (`TOKEN`, `KEY`, `SECRET`, `PASSWORD`, any
/// case) and that are at least six characters long. The caller passes them to [`safe_excerpt`].
pub fn env_secrets() -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, value)| {
            let upper = name.to_ascii_uppercase();
            ["TOKEN", "KEY", "SECRET", "PASSWORD"].iter().any(|k| upper.contains(k)) && value.chars().count() >= 6
        })
        .map(|(_, value)| value)
        .collect()
}

/// Small, untrusted diagnostic text: control characters and terminal escapes removed, the given secret values and
/// secret-shaped text redacted, every URL replaced by `[URL omitted]`.
pub fn safe_excerpt(text: &str, secrets: &[String]) -> String {
    let mut out = strip_controls(&strip_ansi(text));
    let mut explicit: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| s.chars().count() >= 6)
        .collect();
    explicit.sort_by_key(|s| Reverse(s.chars().count()));
    for secret in explicit {
        out = out.replace(secret, REDACTED);
    }
    let out = kordlet_secrets::redact::redact(&out).into_owned();
    let out = redact_assignments(&out);
    let out = redact_tokens(&out);
    omit_urls(&out)
}

/// The same for raw bytes, which may be anything.
pub fn safe_excerpt_bytes(raw: &[u8], secrets: &[String]) -> String {
    safe_excerpt(&String::from_utf8_lossy(raw), secrets)
}

/// Windows of text around the lines that look like a failure (four lines before, eight after), each line cut to
/// [`LINE_MAX`] characters, at most `maximum` characters in all.
pub fn error_windows(raw: &str, secrets: &[String], maximum: usize) -> String {
    let cleaned = safe_excerpt(raw, secrets).replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = cleaned.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut selected = std::collections::BTreeSet::new();
    for (index, line) in lines.iter().enumerate() {
        if is_error_line(line) {
            let first = index.saturating_sub(4);
            let last = (index + 9).min(lines.len());
            selected.extend(first..last);
        }
    }
    let joined = selected
        .into_iter()
        .map(|i| take_chars(lines[i], LINE_MAX))
        .collect::<Vec<_>>()
        .join("\n");
    take_chars(&joined, maximum)
}

/// [`error_windows`] of raw bytes.
pub fn log_windows(raw: &[u8], secrets: &[String], maximum: usize) -> String {
    error_windows(&String::from_utf8_lossy(raw), secrets, maximum)
}

/// The first `n` characters of `text`.
pub fn take_chars(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((end, _)) => text[..end].to_string(),
        None => text.to_string(),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `(?i)\b(?:FAILED|FAILURE|panicked|panic|assertion|assert|Traceback|exception|error(?:\b|\[))`.
fn is_error_line(line: &str) -> bool {
    let chars: Vec<char> = line.chars().map(|c| c.to_ascii_lowercase()).collect();
    let starts = |at: usize, word: &str| {
        let w: Vec<char> = word.chars().collect();
        chars.len() >= at + w.len() && chars[at..at + w.len()] == w[..]
    };
    for at in 0..chars.len() {
        if at > 0 && is_word(chars[at - 1]) {
            continue;
        }
        if ["failed", "failure", "panic", "assert", "traceback", "exception"]
            .iter()
            .any(|w| starts(at, w))
        {
            return true;
        }
        if starts(at, "error") {
            match chars.get(at + 5) {
                None => return true,
                Some(&c) if !is_word(c) || c == '[' => return true,
                _ => {}
            }
        }
    }
    false
}

/// `\x1b\[[0-?]*[ -/]*[@-~]`.
fn strip_ansi(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\u{1b}' && chars.get(i + 1) == Some(&'[') {
            let mut j = i + 2;
            while j < chars.len() && ('\u{30}'..='\u{3f}').contains(&chars[j]) {
                j += 1;
            }
            while j < chars.len() && ('\u{20}'..='\u{2f}').contains(&chars[j]) {
                j += 1;
            }
            if j < chars.len() && ('\u{40}'..='\u{7e}').contains(&chars[j]) {
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Removes `[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]`; tab, line feed and carriage return stay.
fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(*c as u32, 0..=8 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f))
        .collect()
}

fn skip_space(chars: &[char], mut at: usize) -> usize {
    while at < chars.len() && chars[at].is_whitespace() {
        at += 1;
    }
    at
}

/// The end of a keyword match at `at` (lower-cased text): `authorization` or a secret-like name followed by `:` or `=`,
/// or `bearer` followed by white space.
fn keyword_end(lower: &[char], at: usize) -> Option<usize> {
    let word = |from: usize, w: &str| -> Option<usize> {
        let w: Vec<char> = w.chars().collect();
        (lower.len() >= from + w.len() && lower[from..from + w.len()] == w[..]).then_some(from + w.len())
    };
    let separator = |from: usize| -> Option<usize> {
        let at = skip_space(lower, from);
        matches!(lower.get(at), Some(':') | Some('=')).then(|| skip_space(lower, at + 1))
    };
    if let Some(end) = word(at, "authorization")
        && let Some(done) = separator(end)
    {
        return Some(done);
    }
    if let Some(end) = word(at, "bearer")
        && lower.get(end).is_some_and(|c| c.is_whitespace())
    {
        return Some(skip_space(lower, end));
    }
    let named = |first: &str, second: &str| -> Option<usize> {
        let mid = word(at, first)?;
        let mid = if matches!(lower.get(mid), Some('_') | Some('-')) {
            mid + 1
        } else {
            mid
        };
        word(mid, second)
    };
    let name_end = named("api", "key")
        .or_else(|| named("access", "token"))
        .or_else(|| word(at, "password"))
        .or_else(|| word(at, "secret"))?;
    separator(name_end)
}

/// `(authorization = | bearer | api key = | ...)\S+` keeps the prefix and redacts the value.
fn redact_assignments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(prefix_end) = keyword_end(&lower, i) {
            let mut end = prefix_end;
            while end < chars.len() && !chars[end].is_whitespace() {
                end += 1;
            }
            if end > prefix_end {
                out.extend(&chars[i..prefix_end]);
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `gh[pousr]_...`, `github_pat_...` and `sk-` keys, wherever they start.
fn redact_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let token_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let rest = &chars[i..];
        let start_len = if rest.starts_with(&['g', 'h'])
            && matches!(rest.get(2), Some('p' | 'o' | 'u' | 's' | 'r'))
            && rest.get(3) == Some(&'_')
        {
            Some((4, 1))
        } else if rest.iter().take(11).collect::<String>() == "github_pat_" {
            Some((11, 1))
        } else if rest.starts_with(&['s', 'k', '-']) {
            Some((3, 12))
        } else {
            None
        };
        if let Some((prefix, minimum)) = start_len {
            let dash = rest.starts_with(&['s', 'k', '-']);
            let mut end = i + prefix;
            while end < chars.len() && (token_char(chars[end]) || (dash && chars[end] == '-')) {
                end += 1;
            }
            if end - (i + prefix) >= minimum {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `https?://[^\s"'<>]+` becomes `[URL omitted]`.
fn omit_urls(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let rest: String = chars[i..].iter().take(8).collect();
        let lower = rest.to_ascii_lowercase();
        let prefix = if lower.starts_with("https://") {
            8
        } else if lower.starts_with("http://") {
            7
        } else {
            0
        };
        if prefix > 0 {
            let mut end = i + prefix;
            while end < chars.len() && !chars[end].is_whitespace() && !matches!(chars[end], '"' | '\'' | '<' | '>') {
                end += 1;
            }
            if end > i + prefix {
                out.push_str("[URL omitted]");
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// The run and job of an Actions job URL of this repository
/// (`https://github.com/<repo>/actions/runs/<run>/job/<job>`, any case, no extra text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionsRef {
    pub run_id: u64,
    pub job_id: u64,
}

/// Reads the canonical job URL of a check, or nothing when it is anything else.
pub fn actions_ref(repo: &str, details_url: &str) -> Option<ActionsRef> {
    let url = details_url.to_ascii_lowercase();
    let prefix = format!("https://github.com/{}/actions/runs/", repo.to_ascii_lowercase());
    let rest = url.strip_prefix(&prefix)?;
    let (run, job) = rest.split_once("/job/")?;
    let id = |text: &str| -> Option<u64> {
        let first = text.chars().next()?;
        (('1'..='9').contains(&first) && text.chars().all(|c| c.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    };
    Some(ActionsRef {
        run_id: id(run)?,
        job_id: id(job)?,
    })
}

/// One failed check as the receipt records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    pub id: u64,
    pub name: String,
    pub conclusion: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<u64>,
}

/// A bounded excerpt of one failed check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub check_id: u64,
    pub text: String,
}

/// The read-only diagnosis of failed CI on a known open pull request (`merge-ci-failed.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CiFailure {
    pub failed: bool,
    pub pr_number: u64,
    pub pr_url: String,
    pub head: String,
    pub target_branch: String,
    pub target_head: String,
    pub source_branch: String,
    pub checks: Vec<CheckRecord>,
    pub diagnostics: Vec<Diagnostic>,
    pub observed_at: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TOKEN: &str = concat!("ghp", "_abcdefghijklmnopqrstuvwxyz0123456789");

    #[test]
    fn an_excerpt_strips_escapes_urls_headers_and_environment_secrets() {
        let secrets = vec!["s3cr3t-value-xyz".to_string()];
        let text = format!(
            "\u{1b}[31mFAILED\u{1b}[0m see https://example.com/log?x=1 Authorization: Bearer abc123 {TOKEN} s3cr3t-value-xyz\u{7}"
        );
        let out = safe_excerpt(&text, &secrets);
        assert!(out.starts_with("FAILED see [URL omitted]"), "{out}");
        for leaked in ["abc123", TOKEN, "s3cr3t-value-xyz", "\u{1b}", "example.com"] {
            assert!(!out.contains(leaked), "{leaked} leaked in {out}");
        }
    }

    #[test]
    fn windows_surround_error_lines_and_are_bounded() {
        let mut lines: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        lines[20] = "thread panicked at src/lib.rs".to_string();
        let out = error_windows(&lines.join("\n"), &[], 12_000);
        assert!(out.starts_with("line 16\n") && out.ends_with("line 28"), "{out}");
        assert!(!out.contains("line 15") && !out.contains("line 29"));
        assert!(error_windows(&lines.join("\n"), &[], 30).chars().count() <= 30);
        assert_eq!(error_windows("all quiet\nno trouble here", &[], 100), "");
    }

    #[test]
    fn a_job_url_is_bound_to_this_repository() {
        let url = "https://github.com/Acme/Demo/actions/runs/12/job/345";
        assert_eq!(
            actions_ref("acme/demo", url),
            Some(ActionsRef {
                run_id: 12,
                job_id: 345
            })
        );
        assert_eq!(actions_ref("acme/other", url), None);
        assert_eq!(
            actions_ref("acme/demo", "https://github.com/acme/demo/actions/runs/012/job/3"),
            None
        );
        assert_eq!(actions_ref("acme/demo", &format!("{url}/x")), None);
    }

    proptest! {
        #[test]
        fn arbitrary_log_bytes_give_bounded_text_without_secret_shapes(
            raw in proptest::collection::vec(any::<u8>(), 0..2048),
            insert in 0usize..2048,
            max in 0usize..3000,
        ) {
            let mut bytes = raw;
            let at = insert.min(bytes.len());
            let planted = format!("\nerror: token={TOKEN} sk-abcdefghijklmnopqrstuv github_pat_AAAA11112222 Bearer zzzzzzzz\n");
            bytes.splice(at..at, planted.into_bytes());
            let out = log_windows(&bytes, &[], max);
            prop_assert!(out.chars().count() <= max);
            prop_assert!(!out.contains(TOKEN) && !out.contains("sk-abcdefghijklmnopqrstuv") && !out.contains("github_pat_"));
            prop_assert!(!out.contains("zzzzzzzz"));
            prop_assert!(!out.chars().any(|c| matches!(c as u32, 0..=8 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f)));
            let _ = safe_excerpt_bytes(&bytes, &[]);
        }
    }
}
