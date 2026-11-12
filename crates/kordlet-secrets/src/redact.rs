//! Redaction of secret-shaped text, ported from v1 with its patterns kept exactly.
//!
//! v1 redacts in two layers, and so does v2 (`ARCHITECTURE.md` 10.1):
//!
//! * **Text.** [`worker_layer`] is v1's `adapters.redact`: explicit local secret values, then bearer headers, `sk-`
//!   and JWT tokens, key-shaped assignments, credentials in URLs and URL query strings. [`feed_layer`] is the
//!   second pass v1's live feed adds (`live.scrub`): token and credential assignments, code-host and cloud tokens,
//!   and PEM private-key blocks. [`provider_layer`] adds the provider-key shapes v1 did not know. [`redact`] runs
//!   all three.
//! * **Structured values.** [`redact_value_v1`] is v1's `config.redact` for bounded operational events: values
//!   under keys that name a token, secret, password, authorization or API key become `[redacted]`, strings lose
//!   bearer tokens and `sk-` keys, and sizes are clipped. [`redact_value`] adds [`redact`] on every string.
//!
//! The patterns are regular expressions in v1. They are hand-written matchers here, each following Python `re`
//! semantics for its pattern (leftmost match, greedy repetition with backtracking where it matters, Unicode `\w`,
//! `\s` and `\b`), and a differential test compares them with v1 on generated text.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::borrow::Cow;

use serde_json::{Map, Value};

/// The replacement text.
pub const REDACTED: &str = "[redacted]";
const REDACTED_KEY_BLOCK: &str = "[redacted private key]";

/// Every layer: v1's worker and feed layers, then the provider-key shapes.
pub fn redact(text: &str) -> Cow<'_, str> {
    redact_with(text, &[])
}

/// [`redact`], first replacing explicit secret values (those of at least six characters, longest first).
pub fn redact_with<'a>(text: &'a str, secrets: &[&str]) -> Cow<'a, str> {
    let first = worker_layer(text, secrets);
    let second = chain(first, feed_layer);
    chain(second, provider_layer)
}

fn chain<'a>(text: Cow<'a, str>, layer: fn(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    match text {
        Cow::Borrowed(s) => layer(s),
        Cow::Owned(s) => match layer(&s) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(t) => Cow::Owned(t),
        },
    }
}

/// v1's `adapters.redact(value, secrets)`.
pub fn worker_layer<'a>(text: &'a str, secrets: &[&str]) -> Cow<'a, str> {
    let mut out: Cow<'a, str> = Cow::Borrowed(text);
    let mut explicit: Vec<&str> = secrets.iter().copied().filter(|s| s.chars().count() >= 6).collect();
    explicit.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    for secret in explicit {
        if out.contains(secret) {
            out = Cow::Owned(out.replace(secret, REDACTED));
        }
    }
    for rule in [
        authorization_bearer,
        sk_or_jwt,
        key_assignment,
        url_userinfo,
        bearer,
        url_query,
    ] {
        out = chain_rule(out, rule);
    }
    out
}

/// The extra patterns of v1's `live.scrub`, applied after [`worker_layer`].
pub fn feed_layer(text: &str) -> Cow<'_, str> {
    let mut out = Cow::Borrowed(text);
    for rule in [token_assignment, code_host_tokens, private_key_block] {
        out = chain_rule(out, rule);
    }
    out
}

/// What v1's patterns miss: provider-key shapes it does not know, and assignments to secret-named keys whose name
/// does not start at a word boundary (`refresh_token=...`, `db_password: ...`) or that only the feed layer would
/// have caught.
pub fn provider_layer(text: &str) -> Cow<'_, str> {
    chain_rule(sub(text, provider_shape), secret_name_assignment)
}

/// v1's `config.redact` for operational events, exactly.
pub fn redact_value_v1(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map.iter().take(100) {
                let clipped: String = key.chars().take(120).collect();
                let redacted = if item.is_string() && sensitive_key(key) {
                    Value::String(REDACTED.to_string())
                } else {
                    redact_value_v1(item)
                };
                out.insert(clipped, redacted);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().take(100).map(redact_value_v1).collect()),
        Value::String(s) => {
            let first = sub(s, event_bearer);
            let second = sub(&first, event_sk);
            Value::String(second.chars().take(12000).collect())
        }
        other => other.clone(),
    }
}

/// [`redact_value_v1`], and every string also passes [`redact`].
pub fn redact_value(value: &Value) -> Value {
    fn deep(value: Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, deep(v))).collect()),
            Value::Array(items) => Value::Array(items.into_iter().map(deep).collect()),
            Value::String(s) => match redact(&s) {
                Cow::Borrowed(_) => Value::String(s),
                Cow::Owned(t) => Value::String(t),
            },
            other => other,
        }
    }
    deep(redact_value_v1(value))
}

/// `re.search(r"token|secret|password|authorization|api.?key", key, re.I)`.
fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if ["token", "secret", "password", "authorization"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return true;
    }
    let chars: Vec<char> = lower.chars().collect();
    (0..chars.len()).any(|i| {
        if !starts(&chars, i, "api") {
            return false;
        }
        starts(&chars, i + 3, "key") || (chars.get(i + 3).is_some_and(|c| *c != '\n') && starts(&chars, i + 4, "key"))
    })
}

fn starts(chars: &[char], at: usize, word: &str) -> bool {
    let mut i = at;
    for w in word.chars() {
        match chars.get(i) {
            Some(c) if *c == w => i += 1,
            _ => return false,
        }
    }
    true
}

// ------------------------------------------------------------------------------------------------------- engine

/// A match of one rule at a position: the text from the start up to `keep` bytes is kept, the rest up to `end` is
/// replaced by `with`.
struct Hit {
    keep: usize,
    end: usize,
    with: &'static str,
}

/// A rule tries to match at a byte offset (on a character boundary). On failure it may name the next offset worth
/// trying, when it knows no match can start before it.
type Rule = fn(&str, usize) -> Result<Hit, Option<usize>>;

fn chain_rule(text: Cow<'_, str>, rule: Rule) -> Cow<'_, str> {
    match text {
        Cow::Borrowed(s) => sub(s, rule),
        Cow::Owned(s) => match sub(&s, rule) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(t) => Cow::Owned(t),
        },
    }
}

/// `re.sub` for one rule: leftmost matches, left to right, without overlap.
fn sub(text: &str, rule: Rule) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while at <= text.len() {
        match rule(text, at) {
            Ok(hit) => {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                buf.push_str(&text[copied..at + hit.keep]);
                buf.push_str(hit.with);
                copied = hit.end;
                at = if hit.end > at { hit.end } else { next_char(text, at) };
            }
            Err(Some(next)) if next > at => at = next,
            Err(_) => at = next_char(text, at),
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied.min(text.len())..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn next_char(text: &str, at: usize) -> usize {
    match text[at..].chars().next() {
        Some(c) => at + c.len_utf8(),
        None => text.len() + 1,
    }
}

fn char_at(text: &str, at: usize) -> Option<char> {
    text.get(at..).and_then(|s| s.chars().next())
}

fn char_before(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

/// Python's `\w` on `str`.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Python's `\s` on `str`.
fn is_space(c: char) -> bool {
    crate::slots::is_py_space(c)
}

fn word_or_dash(c: char) -> bool {
    is_word(c) || c == '-'
}

/// `\b` at a byte offset.
fn boundary(text: &str, at: usize) -> bool {
    char_before(text, at).is_some_and(is_word) != char_at(text, at).is_some_and(is_word)
}

/// The end of the run of characters satisfying `class` from `at`.
fn run(text: &str, at: usize, class: impl Fn(char) -> bool) -> usize {
    let mut end = at;
    for c in text[at..].chars() {
        if !class(c) {
            break;
        }
        end += c.len_utf8();
    }
    end
}

/// The end of a literal at `at`, matched exactly or ignoring ASCII case.
fn literal(text: &str, at: usize, word: &str, ignore_case: bool) -> Option<usize> {
    let rest = text.get(at..)?;
    let head = rest.get(..word.len())?;
    let same = if ignore_case {
        head.eq_ignore_ascii_case(word)
    } else {
        head == word
    };
    same.then_some(at + word.len())
}

/// A greedy run of `class` of at least `min` characters, followed by `\b`, backtracking as `re` does.
fn run_then_boundary(text: &str, at: usize, min: usize, class: impl Fn(char) -> bool) -> Option<usize> {
    let end = run(text, at, class);
    let mut ends: Vec<usize> = text[at..end].char_indices().map(|(i, _)| at + i).skip(1).collect();
    ends.push(end);
    // `ends[k]` is the end after k + 1 characters.
    (min.max(1)..=ends.len())
        .rev()
        .map(|n| ends[n - 1])
        .find(|e| boundary(text, *e))
}

/// The number of characters between two offsets.
fn chars_between(text: &str, from: usize, to: usize) -> usize {
    text[from..to].chars().count()
}

/// `["']?\s*[:=]\s*["']?` then `[^\s"',}]{min,}`: the offset where the value starts and where it ends.
fn assignment_tail(text: &str, at: usize, min: usize) -> Option<(usize, usize)> {
    let mut i = at;
    if matches!(char_at(text, i), Some('"' | '\'')) {
        i += 1;
    }
    i = run(text, i, is_space);
    if !matches!(char_at(text, i), Some(':' | '=')) {
        return None;
    }
    i = run(text, i + 1, is_space);
    if matches!(char_at(text, i), Some('"' | '\'')) {
        i += 1;
    }
    let end = run(text, i, |c| !is_space(c) && !matches!(c, '"' | '\'' | ',' | '}'));
    (chars_between(text, i, end) >= min).then_some((i, end))
}

// ------------------------------------------------------------------------------------------- v1 worker layer

/// `(?i)(authorization\s*[:=]\s*bearer\s+)[^\s"']+` -> `\1[redacted]`.
fn authorization_bearer(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let mut i = literal(text, at, "authorization", true).ok_or(None)?;
    i = run(text, i, is_space);
    if !matches!(char_at(text, i), Some(':' | '=')) {
        return Err(None);
    }
    i = run(text, i + 1, is_space);
    i = literal(text, i, "bearer", true).ok_or(None)?;
    let value = run(text, i, is_space);
    if value == i {
        return Err(None);
    }
    let end = run(text, value, |c| !is_space(c) && !matches!(c, '"' | '\''));
    if end == value {
        return Err(None);
    }
    Ok(Hit {
        keep: value - at,
        end,
        with: REDACTED,
    })
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// `\b(?:(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_-]{12,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b`.
fn sk_or_jwt(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    if !boundary(text, at) {
        return Err(None);
    }
    for prefix in ["sk-", "ts_live_", "ts_test_"] {
        if let Some(i) = literal(text, at, prefix, false)
            && let Some(end) = run_then_boundary(text, i, 12, token_char)
        {
            return Ok(Hit {
                keep: 0,
                end,
                with: REDACTED,
            });
        }
    }
    let i = literal(text, at, "eyJ", false).ok_or(None)?;
    let first = run(text, i, token_char);
    if chars_between(text, i, first) < 8 || char_at(text, first) != Some('.') {
        return Err(None);
    }
    let second = run(text, first + 1, token_char);
    if second == first + 1 || char_at(text, second) != Some('.') {
        return Err(None);
    }
    let end = run_then_boundary(text, second + 1, 1, token_char).ok_or(None)?;
    Ok(Hit {
        keep: 0,
        end,
        with: REDACTED,
    })
}

/// `(?i)([\w-]*(?:api[_-]?key|access[_-]?token|password|secret)[\w-]*["']?\s*[:=]\s*["']?)[^\s"',}]+`.
fn key_assignment(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    match char_at(text, at) {
        Some(c) if word_or_dash(c) => {}
        _ => return Err(None),
    }
    // A match can start inside a run only where it could start at the run's beginning, and the earliest wins.
    if char_before(text, at).is_some_and(word_or_dash) {
        return Err(None);
    }
    let end = run(text, at, word_or_dash);
    let word = text[at..end].to_ascii_lowercase();
    let named = ["password", "secret"].iter().any(|w| word.contains(w))
        || optional_separator(&word, "api", "key")
        || optional_separator(&word, "access", "token");
    if !named {
        return Err(Some(end));
    }
    match assignment_tail(text, end, 1) {
        Some((value, value_end)) => Ok(Hit {
            keep: value - at,
            end: value_end,
            with: REDACTED,
        }),
        None => Err(Some(end)),
    }
}

/// Whether `a[_-]?b` occurs in an ASCII-lowered word.
fn optional_separator(word: &str, a: &str, b: &str) -> bool {
    word.match_indices(a).any(|(i, _)| {
        let rest = &word[i + a.len()..];
        rest.starts_with(b) || ((rest.starts_with('_') || rest.starts_with('-')) && rest[1..].starts_with(b))
    })
}

fn http_scheme(text: &str, at: usize) -> Option<usize> {
    let i = literal(text, at, "http", false)?;
    if let Some(j) = literal(text, i, "s://", false) {
        return Some(j);
    }
    literal(text, i, "://", false)
}

/// `(https?://)[^/@\s:]+:[^/@\s]+@` -> `\1[redacted]@`.
fn url_userinfo(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let start = http_scheme(text, at).ok_or(None)?;
    let user = run(text, start, |c| !matches!(c, '/' | '@' | ':') && !is_space(c));
    if user == start || char_at(text, user) != Some(':') {
        return Err(None);
    }
    let pass = run(text, user + 1, |c| !matches!(c, '/' | '@') && !is_space(c));
    if pass == user + 1 || char_at(text, pass) != Some('@') {
        return Err(None);
    }
    Ok(Hit {
        keep: start - at,
        end: pass + 1,
        with: "[redacted]@",
    })
}

/// `(?i)(bearer\s+)[A-Za-z0-9._~+/-]{8,}` -> `\1[redacted]`.
fn bearer(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let i = literal(text, at, "bearer", true).ok_or(None)?;
    let value = run(text, i, is_space);
    if value == i {
        return Err(None);
    }
    let end = run(text, value, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '-')
    });
    if end - value < 8 {
        return Err(None);
    }
    Ok(Hit {
        keep: value - at,
        end,
        with: REDACTED,
    })
}

/// `(https?://[^\s"'<>?]+)\?[^\s"'<>]*` -> `\1?[redacted]`.
fn url_query(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let start = http_scheme(text, at).ok_or(None)?;
    let path = run(text, start, |c| {
        !is_space(c) && !matches!(c, '"' | '\'' | '<' | '>' | '?')
    });
    if path == start || char_at(text, path) != Some('?') {
        return Err(None);
    }
    let end = run(text, path + 1, |c| !is_space(c) && !matches!(c, '"' | '\'' | '<' | '>'));
    Ok(Hit {
        keep: path - at,
        end,
        with: "?[redacted]",
    })
}

// --------------------------------------------------------------------------------------------- v1 feed layer

/// `(?i)(\b(?:token|auth|credential|private[_-]?key)[\w-]*["']?\s*[:=]\s*["']?)[^\s"',}]{6,}`.
fn token_assignment(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    if !boundary(text, at) {
        return Err(None);
    }
    let named = [
        "token",
        "auth",
        "credential",
        "privatekey",
        "private_key",
        "private-key",
    ]
    .iter()
    .any(|w| literal(text, at, w, true).is_some());
    if !named {
        return Err(None);
    }
    let end = run(text, at, word_or_dash);
    let (value, value_end) = assignment_tail(text, end, 6).ok_or(None)?;
    Ok(Hit {
        keep: value - at,
        end: value_end,
        with: REDACTED,
    })
}

/// `\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[abpors]-[A-Za-z0-9-]{10,}|
/// glpat-[A-Za-z0-9_-]{20,})\b`.
fn code_host_tokens(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    if !boundary(text, at) {
        return Err(None);
    }
    let hit = |end| {
        Ok(Hit {
            keep: 0,
            end,
            with: REDACTED,
        })
    };
    if let Some(i) = literal(text, at, "gh", false)
        && matches!(char_at(text, i), Some('p' | 'o' | 'u' | 's' | 'r'))
        && char_at(text, i + 1) == Some('_')
        && let Some(end) = run_then_boundary(text, i + 2, 20, |c| c.is_ascii_alphanumeric())
    {
        return hit(end);
    }
    if let Some(i) = literal(text, at, "github_pat_", false)
        && let Some(end) = run_then_boundary(text, i, 20, |c| c.is_ascii_alphanumeric() || c == '_')
    {
        return hit(end);
    }
    if let Some(i) = literal(text, at, "AKIA", false) {
        let end = run(text, i, |c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if end - i >= 16 && boundary(text, i + 16) {
            return hit(i + 16);
        }
    }
    if let Some(i) = literal(text, at, "xox", false)
        && matches!(char_at(text, i), Some('a' | 'b' | 'p' | 'o' | 'r' | 's'))
        && char_at(text, i + 1) == Some('-')
        && let Some(end) = run_then_boundary(text, i + 2, 10, |c| c.is_ascii_alphanumeric() || c == '-')
    {
        return hit(end);
    }
    if let Some(i) = literal(text, at, "glpat-", false)
        && let Some(end) = run_then_boundary(text, i, 20, token_char)
    {
        return hit(end);
    }
    Err(None)
}

/// `-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|$)` -> `[redacted private key]`.
fn private_key_block(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let body = pem_marker(text, at, "-----BEGIN ").ok_or(None)?;
    let ends_with_newline = text.ends_with('\n');
    let mut q = body;
    loop {
        if let Some(end) = pem_marker(text, q, "-----END ") {
            return Ok(Hit {
                keep: 0,
                end,
                with: REDACTED_KEY_BLOCK,
            });
        }
        if q == text.len() || (ends_with_newline && q + 1 == text.len()) {
            return Ok(Hit {
                keep: 0,
                end: q,
                with: REDACTED_KEY_BLOCK,
            });
        }
        q = next_char(text, q);
    }
}

/// `<head>[A-Z ]*PRIVATE KEY-----` at `at`: the end of the marker.
fn pem_marker(text: &str, at: usize, head: &str) -> Option<usize> {
    let i = literal(text, at, head, false)?;
    let label = run(text, i, |c| c.is_ascii_uppercase() || c == ' ');
    if !text[i..label].ends_with("PRIVATE KEY") {
        return None;
    }
    literal(text, label, "-----", false)
}

// ------------------------------------------------------------------------------------------- v1 event layer

/// `(?i)(bearer\s+)[\w.\-+/=]+` -> `\1[redacted]` (`config.redact`).
fn event_bearer(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    let i = literal(text, at, "bearer", true).ok_or(None)?;
    let value = run(text, i, is_space);
    if value == i {
        return Err(None);
    }
    let end = run(text, value, |c| is_word(c) || matches!(c, '.' | '-' | '+' | '/' | '='));
    if end == value {
        return Err(None);
    }
    Ok(Hit {
        keep: value - at,
        end,
        with: REDACTED,
    })
}

/// `\b(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_\-]{12,}` -> `[redacted]` (`config.redact`; no closing `\b`).
fn event_sk(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    if !boundary(text, at) {
        return Err(None);
    }
    for prefix in ["sk-", "ts_live_", "ts_test_"] {
        if let Some(i) = literal(text, at, prefix, false) {
            let end = run(text, i, token_char);
            if end - i >= 12 {
                return Ok(Hit {
                    keep: 0,
                    end,
                    with: REDACTED,
                });
            }
        }
    }
    Err(None)
}

// ------------------------------------------------------------------------------------------ provider shapes

/// A `[\w-]` run naming a secret, then an assignment of a value of at least eight characters that is not a plain
/// number (so `max_tokens: 100000000` stays readable).
fn secret_name_assignment(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    match char_at(text, at) {
        Some(c) if word_or_dash(c) => {}
        _ => return Err(None),
    }
    if char_before(text, at).is_some_and(word_or_dash) {
        return Err(None);
    }
    let end = run(text, at, word_or_dash);
    let word = text[at..end].to_ascii_lowercase();
    let named = ["token", "secret", "password", "passwd", "credential"]
        .iter()
        .any(|w| word.contains(w))
        || optional_separator(&word, "api", "key")
        || optional_separator(&word, "private", "key");
    if !named {
        return Err(Some(end));
    }
    match assignment_tail(text, end, 8) {
        Some((value, value_end)) if !text[value..value_end].bytes().all(|b| b.is_ascii_digit()) => Ok(Hit {
            keep: value - at,
            end: value_end,
            with: REDACTED,
        }),
        _ => Err(Some(end)),
    }
}

struct KeyShape {
    prefix: &'static str,
    body: fn(char) -> bool,
    min: usize,
    exact: bool,
}

fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}
fn upper_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

/// Shapes v1 does not redact: temporary cloud keys, browser API keys, payment, package-registry and model-hub
/// tokens, and provider keys whose body is too short for v1's `sk-` rule.
const KEY_SHAPES: &[KeyShape] = &[
    KeyShape {
        prefix: "ASIA",
        body: upper_digit,
        min: 16,
        exact: true,
    },
    KeyShape {
        prefix: "AIza",
        body: token_char,
        min: 35,
        exact: true,
    },
    KeyShape {
        prefix: "sk_live_",
        body: alnum,
        min: 24,
        exact: false,
    },
    KeyShape {
        prefix: "rk_live_",
        body: alnum,
        min: 24,
        exact: false,
    },
    KeyShape {
        prefix: "sk_test_",
        body: alnum,
        min: 24,
        exact: false,
    },
    KeyShape {
        prefix: "npm_",
        body: alnum,
        min: 36,
        exact: true,
    },
    KeyShape {
        prefix: "hf_",
        body: alnum,
        min: 34,
        exact: false,
    },
    KeyShape {
        prefix: "pypi-",
        body: token_char,
        min: 50,
        exact: false,
    },
    KeyShape {
        prefix: "sk-ant-",
        body: token_char,
        min: 8,
        exact: false,
    },
];

fn provider_shape(text: &str, at: usize) -> Result<Hit, Option<usize>> {
    if char_before(text, at).is_some_and(is_word) {
        return Err(None);
    }
    for shape in KEY_SHAPES {
        let Some(i) = literal(text, at, shape.prefix, false) else {
            continue;
        };
        let end = run(text, i, shape.body);
        let len = end - i;
        let closed = !char_at(text, end).is_some_and(is_word);
        if shape.exact {
            if len == shape.min && closed {
                return Ok(Hit {
                    keep: 0,
                    end,
                    with: REDACTED,
                });
            }
        } else if len >= shape.min {
            return Ok(Hit {
                keep: 0,
                end,
                with: REDACTED,
            });
        }
    }
    Err(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn j(parts: &[&str]) -> String {
        parts.concat()
    }

    #[test]
    fn plain_text_is_borrowed() {
        assert!(matches!(redact("nothing to see here"), Cow::Borrowed(_)));
        assert!(matches!(redact(""), Cow::Borrowed(_)));
    }

    #[test]
    fn explicit_secrets_go_first_and_longest_first() {
        assert_eq!(
            worker_layer("abcdef and abcdefgh and abc", &["abc", "abcdef", "abcdefgh"]),
            "[redacted] and [redacted] and abc"
        );
    }

    #[test]
    fn v1_worker_patterns() {
        let cases = [
            ("Authorization: Bearer abc.def", "Authorization: Bearer [redacted]"),
            ("authorization=bearer   x", "authorization=bearer   [redacted]"),
            (&j(&["key s", "k-", "abcdefghijkl"]), "key [redacted]"),
            (&j(&["xs", "k-", "abcdefghijkl"]), &j(&["xs", "k-", "abcdefghijkl"])),
            (&j(&["s", "k-abcdefghijk-"]), &j(&["s", "k-abcdefghijk-"])),
            (&j(&["s", "k-abcdefghijkl-", " x"]), "[redacted]- x"),
            (&j(&["e", "yJabcdefgh.x.y z"]), "[redacted] z"),
            ("API_KEY=hunter2", "API_KEY=[redacted]"),
            ("\"client_secret\": \"abc\"", "\"client_secret\": \"[redacted]\""),
            ("my-access-token : 'v'", "my-access-token : '[redacted]'"),
            ("password=", "password="),
            ("password = \"\"", "password = \"\""),
            ("https://user:pw@example.com/x", "https://[redacted]@example.com/x"),
            ("bearer abcdefgh", "bearer [redacted]"),
            ("bearer abcdefg", "bearer abcdefg"),
            (
                "see https://example.com/a?b=c&d=e now",
                "see https://example.com/a?[redacted] now",
            ),
            ("http://example.com/?", "http://example.com/?[redacted]"),
        ];
        for (input, want) in cases {
            assert_eq!(worker_layer(input, &[]), want, "{input}");
        }
    }

    #[test]
    fn v1_feed_patterns() {
        let cases = [
            ("token=abcdef", "token=[redacted]"),
            ("token=abcde", "token=abcde"),
            ("x-auth-header: 'abcdefg'", "x-auth-header: '[redacted]'"),
            ("mytoken=abcdefgh", "mytoken=abcdefgh"),
            ("Private-Key: abcdefgh", "Private-Key: [redacted]"),
            (&j(&["g", "hp_", &"a".repeat(20)]), "[redacted]"),
            (
                &j(&["g", "hp_", &"a".repeat(20), "_"]),
                &j(&["g", "hp_", &"a".repeat(20), "_"]),
            ),
            (&j(&["A", "KIA", "ABCDEFGHIJKLMNOP"]), "[redacted]"),
            (
                &j(&["A", "KIA", "ABCDEFGHIJKLMNOPQ"]),
                &j(&["A", "KIA", "ABCDEFGHIJKLMNOPQ"]),
            ),
            (&j(&["xo", "xb-", "1234567890-", " x"]), "[redacted]- x"),
            (&j(&["gl", "pat-", &"a".repeat(20)]), "[redacted]"),
            (
                &j(&[
                    "a\n-----BEGIN RSA ",
                    "PRIVATE KEY-----\nbody\n-----END RSA ",
                    "PRIVATE KEY-----\nb",
                ]),
                "a\n[redacted private key]\nb",
            ),
            (
                &j(&["-----BEGIN ", "PRIVATE KEY-----\nbody\n"]),
                "[redacted private key]\n",
            ),
            (&j(&["-----BEGIN ", "PRIVATE KEY-----body"]), "[redacted private key]"),
            ("-----BEGIN PUBLIC KEY-----body", "-----BEGIN PUBLIC KEY-----body"),
        ];
        for (input, want) in cases {
            assert_eq!(feed_layer(input), want, "{input:?}");
        }
    }

    #[test]
    fn provider_shapes() {
        let cases = [
            j(&["A", "SIA", "ABCDEFGHIJKLMNOP"]),
            j(&["AI", "za", &"Qw3-".repeat(8), "Qw3"]),
            j(&["s", "k_live_", &"a".repeat(24)]),
            j(&["n", "pm_", &"a".repeat(36)]),
            j(&["h", "f_", &"a".repeat(34)]),
            j(&["s", "k-ant-", "api03-abcdef"]),
        ];
        for key in cases {
            assert_eq!(redact(&format!("key {key} end")), "key [redacted] end", "{key}");
        }
        assert_eq!(redact("an npm_short token"), "an npm_short token");
        assert_eq!(redact("refresh_token=abcdefgh1"), "refresh_token=[redacted]");
        assert_eq!(redact("db_password: 'abcdefgh'"), "db_password: '[redacted]'");
        assert_eq!(redact("max_tokens: 1000000000"), "max_tokens: 1000000000");
        assert_eq!(redact("input_tokens=320"), "input_tokens=320");
    }

    #[test]
    fn redaction_is_idempotent_on_its_output() {
        let text = j(&[
            "Authorization: Bearer abcdefghij token=abcdef s",
            "k-",
            "abcdefghijklmnop",
        ]);
        let once = redact(&text).into_owned();
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn v1_event_values() {
        let long_key = "k".repeat(130);
        let value = json!({
            "access_token": "abc",
            "token_count": 5,
            "Api-Key": "x",
            "apikey": "x",
            "nested": {"password": "p", "list": ["Bearer abc.def", j(&["s", "k-", "abcdefghijkl"])]},
            long_key.clone(): "v",
            "text": "a".repeat(12_010),
        });
        let out = redact_value_v1(&value);
        assert_eq!(out["access_token"], "[redacted]");
        assert_eq!(out["token_count"], 5, "only strings are replaced");
        assert_eq!(out["Api-Key"], "[redacted]");
        assert_eq!(out["apikey"], "[redacted]");
        assert_eq!(out["nested"]["password"], "[redacted]");
        assert_eq!(out["nested"]["list"], json!(["Bearer [redacted]", "[redacted]"]));
        assert_eq!(out[&"k".repeat(120)], "v");
        assert_eq!(out["text"].as_str().unwrap().len(), 12_000);
        let many: Vec<Value> = (0..150).map(Value::from).collect();
        assert_eq!(redact_value_v1(&Value::Array(many)).as_array().unwrap().len(), 100);
    }

    #[test]
    fn event_values_also_lose_feed_and_provider_shapes() {
        let key = j(&["g", "hp_", &"a".repeat(30)]);
        let out = redact_value(&json!({"note": format!("pushed with {key}")}));
        assert_eq!(out["note"], "pushed with [redacted]");
    }

    #[test]
    fn long_runs_stay_fast() {
        let text = "a".repeat(200_000) + " password=x " + &"b-".repeat(100_000);
        let start = std::time::Instant::now();
        let out = redact(&text);
        assert!(out.contains("password=[redacted]"));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn multibyte_text_is_handled_on_character_boundaries() {
        assert_eq!(redact("é password=ü€ 中"), "é password=[redacted] 中");
        assert_eq!(redact("ébearer abcdefgh"), "ébearer [redacted]");
    }
}
