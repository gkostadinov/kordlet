//! Lease fencing, heartbeats and worker progress events, and the helpers the worker-protocol deciders share.
//!
//! The lease token is in the journal only as `Step::lease_token_sha256`, written with the grant. The `lease_state`
//! row lives only while the step is `running` on that attempt (the engine drops it otherwise), so a check that lets
//! a finished or cancelled step through (`allow_cancelled`, the idempotent completion replay of
//! `controller.py:1327-1337`) compares the token against the step document's hash, not the lease row.
//!
//! Deadlines are v1's wall-clock deadlines in unix microseconds: a grant sets `lease_until = now + 90 s` in the
//! `lease_state` row (and once in the step document, where v1 shows it), and a renewal moves only the row. Every
//! check and every expiry reads the row through `View::lease`, so after a restart in parity mode the controller
//! expires exactly what v1 would. A running step without a row (a document that predates the row) falls back to the
//! document's `lease_until`, as v1 reads it.
//!
//! [`Seams`] names every call these deciders make into another package's module. [`Wired`] calls the real seams;
//! tests pass their own. Every seam calls its owner's function (P1-12 wired the last of them); the method
//! documentation names the v1 function each one ports.
//!
//! A running step without a row (imported from v1, or a lost row) gets one on its next heartbeat: the token that
//! passed the check is adopted into a new row, so expiry reads the renewed deadline.

use std::cmp::Ordering;
use std::fmt::Write as _;

use kordlet_types::{EntityDoc, Entropy, LeaseState, NewEvent, TsUs};
use serde_json::{Map, Number, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, LeaseOp, Outbound, Rejection, on_top};
use crate::entities::run::{BlockCause, Run, RunStatus, V1Entity, truthy};
use crate::entities::settings;
use crate::entities::step::{self, Step};
use crate::entities::worker::Worker;
use crate::reply::Reply;
use crate::sched::eligible::Eligibility;
use crate::sched::workspace::WorkspaceDecision;
use crate::view::View;

// ---------------------------------------------------------------------------------------------------------------
// v1 time, tokens and Python-compatible text
// ---------------------------------------------------------------------------------------------------------------

/// v1 `store.now()`: `datetime.now(timezone.utc).isoformat()`, which leaves out the fraction when it is zero.
pub fn v1_now(ts: TsUs) -> String {
    let text = kordlet_types::rfc3339(ts);
    let text = text.strip_suffix('Z').unwrap_or(&text);
    let text = text.strip_suffix(".000000").unwrap_or(text);
    format!("{text}+00:00")
}

/// v1 `time.time()`: epoch seconds as a float.
pub fn v1_time(ts: TsUs) -> f64 {
    ts.0 as f64 / 1e6
}

/// A JSON number of an epoch float (`0` for a value JSON cannot hold).
pub fn float(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::from(0), Value::Number)
}

/// Microseconds of an epoch-seconds float, truncated.
fn us_of(seconds: f64) -> i64 {
    (seconds * 1e6) as i64
}

/// The SHA-256 of a lease token: what the journal and the `lease_state` row hold instead of the token.
pub fn token_sha256(token: &str) -> [u8; 32] {
    kordlet_types::sha256(token.as_bytes())
}

/// Compares without an early exit, as v1's `secrets.compare_digest`.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

const URLSAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// v1 `secrets.token_urlsafe(32)`: 32 random bytes as unpadded base64url (43 characters).
pub fn new_token(entropy: &mut dyn Entropy) -> String {
    let mut bytes = [0u8; 32];
    entropy.fill(&mut bytes);
    let mut out = String::with_capacity(43);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        let sextets = chunk.len() + 1;
        for i in 0..sextets {
            out.push(char::from(URLSAFE[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// v1 `secrets.token_hex(16)`.
pub fn token_hex16(entropy: &mut dyn Entropy) -> String {
    let mut bytes = [0u8; 16];
    entropy.fill(&mut bytes);
    hex::encode(bytes)
}

/// The first `n` characters (Python's `text[:n]`).
pub fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Python's `round(x)` of a float: half to even.
pub fn py_round(x: f64) -> i64 {
    let floor = x.floor();
    let diff = x - floor;
    let rounded = match diff.partial_cmp(&0.5) {
        Some(Ordering::Less) => floor,
        Some(Ordering::Greater) => floor + 1.0,
        _ => {
            if (floor / 2.0).fract() == 0.0 {
                floor
            } else {
                floor + 1.0
            }
        }
    };
    rounded as i64
}

/// Python's `repr(float)` (the shortest round-trip digits; fixed notation for decimal exponents -4 to 15).
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let sci = format!("{f:e}");
    let (sign, sci) = match sci.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", sci.as_str()),
    };
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let n = digits.len() as i32;
    let body = if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = exp + 1;
            if n <= int_len {
                format!("{digits}{}.0", "0".repeat((int_len - n) as usize))
            } else {
                format!("{}.{}", &digits[..int_len as usize], &digits[int_len as usize..])
            }
        } else {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        }
    } else {
        let mut m = digits[..1].to_string();
        if n > 1 {
            m.push('.');
            m.push_str(&digits[1..]);
        }
        let sign_e = if exp < 0 { '-' } else { '+' };
        format!("{m}e{sign_e}{:02}", exp.abs())
    };
    format!("{sign}{body}")
}

fn number_text(n: &Number) -> String {
    if n.is_f64() {
        n.as_f64().map(py_float).unwrap_or_default()
    } else {
        n.to_string()
    }
}

fn json_string(out: &mut String, text: &str, ensure_ascii: bool) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ensure_ascii && !(' '..='~').contains(&c)) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dumps_into(out: &mut String, value: &Value, ensure_ascii: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_text(n)),
        Value::String(s) => json_string(out, s, ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dumps_into(out, item, ensure_ascii);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                json_string(out, key, ensure_ascii);
                out.push_str(": ");
                dumps_into(out, item, ensure_ascii);
            }
            out.push('}');
        }
    }
}

/// Python's `json.dumps(value)` with default separators and `ensure_ascii`. Objects come out in key order, so it is
/// also `json.dumps(value, sort_keys=True)`; v1 hashes that form and measures the length of either.
pub fn py_dumps(value: &Value) -> String {
    let mut out = String::new();
    dumps_into(&mut out, value, true);
    out
}

/// `len(json.dumps(value, ensure_ascii=False))`: the length in characters.
pub fn py_dumps_len_unicode(value: &Value) -> usize {
    let mut out = String::new();
    dumps_into(&mut out, value, false);
    out.chars().count()
}

fn py_repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let code = c as u32;
                let _ = if code < 0x100 {
                    write!(out, "\\x{code:02x}")
                } else {
                    write!(out, "\\u{code:04x}")
                };
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_repr_str(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => py_str(other),
    }
}

/// Python's `str(value)` of a JSON value.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => number_text(n),
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python's `str.isalnum() or "_"`: a `\w` character.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Python's `str.isspace()`: a `\s` character.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn redact_bearer(chars: &[char]) -> Vec<char> {
    const WORD: [char; 6] = ['b', 'e', 'a', 'r', 'e', 'r'];
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let head = chars.len() >= i + 6 && (0..6).all(|k| chars[i + k].to_ascii_lowercase() == WORD[k]);
        if head {
            let mut j = i + 6;
            while j < chars.len() && is_space(chars[j]) {
                j += 1;
            }
            let mut k = j;
            while k < chars.len() && (is_word(chars[k]) || ".-+/=".contains(chars[k])) {
                k += 1;
            }
            if j > i + 6 && k > j {
                out.extend_from_slice(&chars[i..j]);
                out.extend("[redacted]".chars());
                i = k;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn redact_keys(chars: &[char]) -> Vec<char> {
    const PREFIXES: [&str; 3] = ["sk-", "ts_live_", "ts_test_"];
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || !is_word(chars[i - 1]);
        if boundary {
            let matched = PREFIXES.iter().find_map(|prefix| {
                let p: Vec<char> = prefix.chars().collect();
                if chars.len() < i + p.len() || chars[i..i + p.len()] != p[..] {
                    return None;
                }
                let start = i + p.len();
                let mut end = start;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || chars[end] == '_' || chars[end] == '-')
                {
                    end += 1;
                }
                (end - start >= 12).then_some(end)
            });
            if let Some(end) = matched {
                out.extend("[redacted]".chars());
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// The string rules of v1 `config.redact`: bearer credentials and provider keys, then a 12,000-character clip.
pub fn redact_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let chars = redact_keys(&redact_bearer(&chars));
    chars.into_iter().take(12_000).collect()
}

/// Whether a key matches v1's `token|secret|password|authorization|api.?key`, ignoring case.
fn secret_key(key: &str) -> bool {
    let lower: Vec<char> = key.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
    let text: String = lower.iter().collect();
    if ["token", "secret", "password", "authorization"]
        .iter()
        .any(|w| text.contains(w))
    {
        return true;
    }
    let at = |i: usize, w: &str| {
        let w: Vec<char> = w.chars().collect();
        lower.len() >= i + w.len() && lower[i..i + w.len()] == w[..]
    };
    (0..lower.len()).any(|i| {
        at(i, "api") && (at(i + 3, "key") || (lower.len() > i + 3 && lower[i + 3] != '\n' && at(i + 4, "key")))
    })
}

/// v1 `config.redact` (`swarmhub/config.py:104-117`): defence in depth for bounded operational events. Objects keep
/// their first 100 keys (in key order: v2's objects are sorted), keys are clipped to 120 characters, a string under
/// a secret-looking key becomes `[redacted]`, lists keep 100 items and strings pass [`redact_text`].
pub fn redact_v1(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .take(100)
                .map(|(key, item)| {
                    let shown = if item.is_string() && secret_key(key) {
                        Value::String("[redacted]".into())
                    } else {
                        redact_v1(item)
                    };
                    (clip(key, 120), shown)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().take(100).map(redact_v1).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// v1 `adapters.redact` and `live.scrub`, ported from their regular expressions
// ---------------------------------------------------------------------------------------------------------------
//
// The crate has no regex engine, so each pattern is a hand-written matcher with Python `re`'s semantics: the
// leftmost match wins, `\w`, `\s` and `\b` are Unicode-aware, greedy runs give back characters until a trailing
// `\b` holds, and `(?i)` folds ASCII letters plus the four non-ASCII letters Python folds onto them (`İ` and `ı`
// onto `i`, `ſ` onto `s`, `K` onto `k`). Known difference: `\w` is Rust's `char::is_alphanumeric` (plus `_`),
// which also accepts combining marks with the Alphabetic property that Python's `str.isalnum` rejects.

/// Whether `c` matches the lowercase ASCII letter `p` under Python's `re.IGNORECASE`.
fn fold_eq(c: char, p: char) -> bool {
    c.to_ascii_lowercase() == p
        || (p == 'i' && (c == '\u{130}' || c == '\u{131}'))
        || (p == 's' && c == '\u{17f}')
        || (p == 'k' && c == '\u{212a}')
}

/// Whether `word` (lowercase ASCII) starts at `at`, ignoring case as `(?i)` does.
fn at_ci(chars: &[char], at: usize, word: &str) -> bool {
    word.chars()
        .enumerate()
        .all(|(k, p)| chars.get(at + k).is_some_and(|&c| fold_eq(c, p)))
}

/// Whether `word` starts at `at`, case-sensitive.
fn at_cs(chars: &[char], at: usize, word: &str) -> bool {
    word.chars().enumerate().all(|(k, p)| chars.get(at + k) == Some(&p))
}

/// Whether `\b` holds before index `at` (the end of the text counts as a non-word character).
fn boundary(chars: &[char], at: usize) -> bool {
    let before = at > 0 && chars.get(at - 1).is_some_and(|&c| is_word(c));
    let after = chars.get(at).is_some_and(|&c| is_word(c));
    before != after
}

/// The end of the maximal run of `class` from `start`.
fn run_end(chars: &[char], start: usize, class: impl Fn(char) -> bool) -> usize {
    let mut end = start;
    while end < chars.len() && class(chars[end]) {
        end += 1;
    }
    end
}

/// `class{min,}\b` from `start`: the greedy run, given back until `\b` holds; `None` when no length works.
fn run_then_boundary(chars: &[char], start: usize, min: usize, class: impl Fn(char) -> bool) -> Option<usize> {
    let end = run_end(chars, start, class);
    (start + min..=end).rev().find(|&p| boundary(chars, p))
}

type Matcher = fn(&[char], usize) -> Option<(usize, String)>;

/// Applies a matcher at every position from left to right, as `re.sub` does: `matcher(chars, i)` returns the end
/// of a match at `i` and the text that replaces it.
fn substitute(chars: &[char], matcher: Matcher) -> Vec<char> {
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some((end, replacement)) = matcher(chars, i)
            && end > i
        {
            out.extend(replacement.chars());
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn text_of(chars: &[char], from: usize, to: usize) -> String {
    chars[from..to].iter().collect()
}

fn is_quote(c: char) -> bool {
    c == '"' || c == '\''
}

/// After a key: `["']?\s*[:=]\s*["']?` then a value run of `[^\s"',}]` of at least `min` characters. Returns where
/// the value starts and ends.
fn assignment(chars: &[char], mut i: usize, min: usize) -> Option<(usize, usize)> {
    if chars.get(i).is_some_and(|&c| is_quote(c)) {
        i += 1;
    }
    i = run_end(chars, i, is_space);
    if !chars.get(i).is_some_and(|&c| c == ':' || c == '=') {
        return None;
    }
    i = run_end(chars, i + 1, is_space);
    if chars.get(i).is_some_and(|&c| is_quote(c)) {
        i += 1;
    }
    let end = run_end(chars, i, |c| !is_space(c) && !is_quote(c) && c != ',' && c != '}');
    (end >= i + min.max(1)).then_some((i, end))
}

/// `(?i)(authorization\s*[:=]\s*bearer\s+)[^\s"']+`.
fn authorization_header(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !at_ci(chars, at, "authorization") {
        return None;
    }
    let mut i = run_end(chars, at + 13, is_space);
    if !chars.get(i).is_some_and(|&c| c == ':' || c == '=') {
        return None;
    }
    i = run_end(chars, i + 1, is_space);
    if !at_ci(chars, i, "bearer") {
        return None;
    }
    let token = run_end(chars, i + 6, is_space);
    if token == i + 6 {
        return None;
    }
    let end = run_end(chars, token, |c| !is_space(c) && !is_quote(c));
    (end > token).then(|| (end, format!("{}[redacted]", text_of(chars, at, token))))
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `\b(?:(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_-]{12,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b`.
fn provider_key(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !boundary(chars, at) {
        return None;
    }
    let replaced = |end: usize| (end, "[redacted]".to_string());
    for prefix in ["sk-", "ts_live_", "ts_test_"] {
        if at_cs(chars, at, prefix)
            && let Some(end) = run_then_boundary(chars, at + prefix.len(), 12, key_char)
        {
            return Some(replaced(end));
        }
    }
    if at_cs(chars, at, "eyJ") {
        let first = run_end(chars, at + 3, key_char);
        if first < at + 11 || chars.get(first) != Some(&'.') {
            return None;
        }
        let second = run_end(chars, first + 1, key_char);
        if second == first + 1 || chars.get(second) != Some(&'.') {
            return None;
        }
        return run_then_boundary(chars, second + 1, 1, key_char).map(replaced);
    }
    None
}

/// `(?i)([\w-]*(?:api[_-]?key|access[_-]?token|password|secret)[\w-]*["']?\s*[:=]\s*["']?)[^\s"',}]+`.
///
/// The key run is maximal (only `["']?\s*[:=]` may follow it), so a match can only start where a run of `[\w-]`
/// starts, and it needs one of the words inside that run: a later start in the same run cannot match either.
fn secret_assignment(chars: &[char], at: usize) -> Option<(usize, String)> {
    let key = |c: char| is_word(c) || c == '-';
    if !chars.get(at).is_some_and(|&c| key(c)) || (at > 0 && key(chars[at - 1])) {
        return None;
    }
    let end = run_end(chars, at, key);
    let word_at = |i: usize| -> bool {
        if at_ci(chars, i, "password") || at_ci(chars, i, "secret") {
            return true;
        }
        [("api", "key"), ("access", "token")].iter().any(|(head, tail)| {
            let j = i + head.len();
            at_ci(chars, i, head)
                && (at_ci(chars, j, tail)
                    || (chars.get(j).is_some_and(|&c| c == '_' || c == '-') && at_ci(chars, j + 1, tail)))
        })
    };
    if !(at..end).any(word_at) {
        return None;
    }
    let (value, value_end) = assignment(chars, end, 1)?;
    Some((value_end, format!("{}[redacted]", text_of(chars, at, value))))
}

/// `https?://`: the length of the scheme at `at`.
fn scheme(chars: &[char], at: usize) -> Option<usize> {
    if at_cs(chars, at, "https://") {
        Some(8)
    } else if at_cs(chars, at, "http://") {
        Some(7)
    } else {
        None
    }
}

/// `(https?://)[^/@\s:]+:[^/@\s]+@`.
fn url_credentials(chars: &[char], at: usize) -> Option<(usize, String)> {
    let start = at + scheme(chars, at)?;
    let user = run_end(chars, start, |c| c != '/' && c != '@' && c != ':' && !is_space(c));
    if user == start || chars.get(user) != Some(&':') {
        return None;
    }
    let password = run_end(chars, user + 1, |c| c != '/' && c != '@' && !is_space(c));
    if password == user + 1 || chars.get(password) != Some(&'@') {
        return None;
    }
    Some((password + 1, format!("{}[redacted]@", text_of(chars, at, start))))
}

/// `(?i)(bearer\s+)[A-Za-z0-9._~+/-]{8,}`.
fn bearer_token(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !at_ci(chars, at, "bearer") {
        return None;
    }
    let token = run_end(chars, at + 6, is_space);
    if token == at + 6 {
        return None;
    }
    let class = |c: char| c.is_ascii_alphanumeric() || "._~+/-\u{130}\u{131}\u{17f}\u{212a}".contains(c);
    let end = run_end(chars, token, class);
    (end >= token + 8).then(|| (end, format!("{}[redacted]", text_of(chars, at, token))))
}

/// `(https?://[^\s"'<>?]+)\?[^\s"'<>]*`.
fn url_query(chars: &[char], at: usize) -> Option<(usize, String)> {
    let start = at + scheme(chars, at)?;
    let plain = |c: char| !is_space(c) && !is_quote(c) && c != '<' && c != '>';
    let path = run_end(chars, start, |c| plain(c) && c != '?');
    if path == start || chars.get(path) != Some(&'?') {
        return None;
    }
    let end = run_end(chars, path + 1, plain);
    Some((end, format!("{}?[redacted]", text_of(chars, at, path))))
}

/// v1 `adapters.redact(value)` (`swarmhub/adapters.py:52-64`) without explicit secrets: authorization headers,
/// provider keys and JWTs, secret assignments, URL credentials, bearer tokens and URL queries, in that order.
pub fn adapters_redact(text: &str) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let matchers: [Matcher; 6] = [
        authorization_header,
        provider_key,
        secret_assignment,
        url_credentials,
        bearer_token,
        url_query,
    ];
    for matcher in matchers {
        chars = substitute(&chars, matcher);
    }
    chars.into_iter().collect()
}

/// `(?i)(\b(?:token|auth|credential|private[_-]?key)[\w-]*["']?\s*[:=]\s*["']?)[^\s"',}]{6,}`.
fn credential_assignment(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !boundary(chars, at) {
        return None;
    }
    let mut word_end = ["token", "auth", "credential"]
        .iter()
        .find(|w| at_ci(chars, at, w))
        .map(|w| at + w.len());
    if word_end.is_none() && at_ci(chars, at, "private") {
        let j = at + 7;
        if at_ci(chars, j, "key") {
            word_end = Some(j + 3);
        } else if chars.get(j).is_some_and(|&c| c == '_' || c == '-') && at_ci(chars, j + 1, "key") {
            word_end = Some(j + 4);
        }
    }
    let end = run_end(chars, word_end?, |c| is_word(c) || c == '-');
    let (value, value_end) = assignment(chars, end, 6)?;
    Some((value_end, format!("{}[redacted]", text_of(chars, at, value))))
}

/// `\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[abpors]-[A-Za-z0-9-]{10,}|
/// glpat-[A-Za-z0-9_-]{20,})\b`.
fn forge_token(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !boundary(chars, at) {
        return None;
    }
    let one_of = |i: usize, set: &str| chars.get(i).is_some_and(|&c| set.contains(c));
    let end = if at_cs(chars, at, "gh") && one_of(at + 2, "pousr") && chars.get(at + 3) == Some(&'_') {
        run_then_boundary(chars, at + 4, 20, |c| c.is_ascii_alphanumeric())
    } else if at_cs(chars, at, "github_pat_") {
        run_then_boundary(chars, at + 11, 20, |c| c.is_ascii_alphanumeric() || c == '_')
    } else if at_cs(chars, at, "AKIA") {
        let fixed = (at + 4..at + 20).all(|i| {
            chars
                .get(i)
                .is_some_and(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        });
        (fixed && boundary(chars, at + 20)).then_some(at + 20)
    } else if at_cs(chars, at, "xox") && one_of(at + 3, "abpors") && chars.get(at + 4) == Some(&'-') {
        run_then_boundary(chars, at + 5, 10, |c| c.is_ascii_alphanumeric() || c == '-')
    } else if at_cs(chars, at, "glpat-") {
        run_then_boundary(chars, at + 6, 20, key_char)
    } else {
        None
    };
    end.map(|end| (end, "[redacted]".to_string()))
}

/// `<head>[A-Z ]*PRIVATE KEY-----` at `at`: where it ends.
fn key_armor(chars: &[char], at: usize, head: &str) -> Option<usize> {
    if !at_cs(chars, at, head) {
        return None;
    }
    let start = at + head.len();
    let end = run_end(chars, start, |c| c.is_ascii_uppercase() || c == ' ');
    let label = end.checked_sub(11).filter(|&l| l >= start)?;
    (at_cs(chars, label, "PRIVATE KEY") && at_cs(chars, end, "-----")).then_some(end + 5)
}

/// `-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|$)`.
fn private_key(chars: &[char], at: usize) -> Option<(usize, String)> {
    let body = key_armor(chars, at, "-----BEGIN ")?;
    let end = (body..=chars.len()).find_map(|k| {
        key_armor(chars, k, "-----END ")
            .or((k == chars.len() || (k + 1 == chars.len() && chars[k] == '\n')).then_some(k))
    })?;
    Some((end, "[redacted private key]".to_string()))
}

/// v1 `live.scrub` (`swarmhub/live.py:20-31`): [`adapters_redact`] of `str(value)`, then the credential
/// assignments, forge and cloud tokens and private keys the live feed also removes.
pub fn scrub(value: &Value) -> String {
    let mut chars: Vec<char> = adapters_redact(&py_str(value)).chars().collect();
    let matchers: [Matcher; 3] = [credential_assignment, forge_token, private_key];
    for matcher in matchers {
        chars = substitute(&chars, matcher);
    }
    chars.into_iter().collect()
}

/// v1 `config.identifier`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`, or `ConfigError(f"Invalid {name}")` (a 400).
pub fn identifier<'v>(value: Option<&'v Value>, name: &str) -> Result<&'v str, Rejection> {
    let text = value.and_then(Value::as_str).unwrap_or_default();
    let mut chars = text.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && text.chars().count() <= 96
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    if ok && value.is_some_and(Value::is_string) {
        Ok(text)
    } else {
        Err(Rejection::BadRequest(format!("Invalid {name}")))
    }
}

/// v1 `session_links.valid_session_id`: `[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}`.
pub fn valid_session_id(value: Option<&Value>) -> bool {
    let Some(text) = value.and_then(Value::as_str) else {
        return false;
    };
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && text.chars().count() <= 160
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// Seconds between `now` and an ISO timestamp, as v1's `datetime.fromisoformat(text).timestamp()`; `None` when the
/// text is not an aware ISO timestamp (v1 raises).
pub fn seconds_since(now: TsUs, iso: &str) -> Option<f64> {
    let at = kordlet_types::parse_rfc3339(&iso.replace('Z', "+00:00"))?;
    Some((now.0 - at.0) as f64 / 1e6)
}

// ---------------------------------------------------------------------------------------------------------------
// Documents as v1's dicts
// ---------------------------------------------------------------------------------------------------------------

/// A typed document as the dict v1 mutates.
pub fn dict<T: V1Entity>(entity: &T) -> Map<String, Value> {
    match entity.to_v1() {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A dict read back as its typed document.
pub fn typed<T: V1Entity + Default>(map: &Map<String, Value>) -> T {
    T::from_v1(&Value::Object(map.clone())).unwrap_or_default()
}

/// A text field of a dict, or the empty string.
pub fn text<'m>(map: &'m Map<String, Value>, key: &str) -> &'m str {
    map.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A number field of a dict as a float, or `default`.
pub fn number(map: &Map<String, Value>, key: &str, default: f64) -> f64 {
    map.get(key).and_then(Value::as_f64).unwrap_or(default)
}

/// A sub-object of a dict (`dict.get(key, {})`), or an empty one.
pub fn object(map: &Map<String, Value>, key: &str) -> Map<String, Value> {
    map.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
}

/// Whether a dict's key holds a truthy value.
pub fn is_set(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_some_and(truthy)
}

/// Every step in v1's table order (`store.all("jobs")`), through the status index.
pub fn all_steps(view: &dyn View) -> Vec<Step> {
    let mut statuses: Vec<String> = step::StepStatus::ALL.iter().map(|s| s.as_str().to_string()).collect();
    statuses.push("lost".into());
    let mut docs: Vec<(u64, usize, Step)> = Vec::new();
    for status in statuses {
        for doc in view.query("step_status", &[kordlet_types::IndexArg::from(status.as_str())]) {
            if let Some(step) = Step::from_doc(&doc) {
                let at = view.ordinal(&step::KIND, &doc.id).unwrap_or(u64::MAX);
                let n = docs.len();
                docs.push((at, n, step));
            }
        }
    }
    docs.sort_by_key(|(at, n, _)| (*at, *n));
    docs.into_iter().map(|(_, _, s)| s).collect()
}

/// Every run in v1's table order (`store.all("runs")`), through the status index.
pub fn all_runs(view: &dyn View) -> Vec<Run> {
    let mut docs: Vec<(u64, usize, Run)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for status in RunStatus::ALL {
        for doc in view.query("run_status", &[kordlet_types::IndexArg::from(status.as_str())]) {
            if seen.insert(doc.id.clone())
                && let Some(run) = Run::from_doc(&doc)
            {
                let at = view.ordinal(&crate::entities::run::KIND, &doc.id).unwrap_or(u64::MAX);
                let n = docs.len();
                docs.push((at, n, run));
            }
        }
    }
    for run in view.nonterminal_runs() {
        if seen.insert(run.id().to_string()) {
            let at = view.ordinal(&crate::entities::run::KIND, run.id()).unwrap_or(u64::MAX);
            let n = docs.len();
            docs.push((at, n, run));
        }
    }
    docs.sort_by_key(|(at, n, _)| (*at, *n));
    docs.into_iter().map(|(_, _, r)| r).collect()
}

/// The step statuses [`all_steps`] lists.
fn listed_step_status(status: &str) -> bool {
    status == "lost" || step::StepStatus::ALL.iter().any(|s| s.as_str() == status)
}

/// The members of [`all_steps`] among `picked` (step documents this view answered), in `all_steps`' order, without
/// reading any other step. `None` when that order cannot be told from the picked documents alone: one of them has no
/// table position in this view (a step created by the decision being built), where `all_steps` orders by the rest of
/// the list. A picked document counts once.
pub fn steps_among(view: &dyn View, picked: impl IntoIterator<Item = EntityDoc>) -> Option<Vec<Step>> {
    let mut out: Vec<(u64, Step)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for doc in picked {
        if !seen.insert(doc.id.clone()) {
            continue;
        }
        let listed = doc
            .doc
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(listed_step_status);
        if !listed {
            continue;
        }
        let Some(step) = Step::from_doc(&doc) else {
            continue;
        };
        out.push((view.ordinal(&step::KIND, &doc.id)?, step));
    }
    out.sort_by_key(|(at, _)| *at);
    Some(out.into_iter().map(|(_, s)| s).collect())
}

/// The members of [`all_steps`] with one status, in `all_steps`' order: one index read instead of every step.
pub fn steps_with_status(view: &dyn View, status: &str) -> Vec<Step> {
    if !listed_step_status(status) {
        return Vec::new();
    }
    let mut docs: Vec<(u64, usize, Step)> = Vec::new();
    for doc in view.query("step_status", &[kordlet_types::IndexArg::from(status)]) {
        if let Some(step) = Step::from_doc(&doc) {
            let at = view.ordinal(&step::KIND, &doc.id).unwrap_or(u64::MAX);
            let n = docs.len();
            docs.push((at, n, step));
        }
    }
    docs.sort_by_key(|(at, n, _)| (*at, *n));
    docs.into_iter().map(|(_, _, s)| s).collect()
}

/// The members of [`all_runs`] among the runs `ids` names, in `all_runs`' order, without reading any other run. `None`
/// when that order cannot be told from these runs alone (one of them has no table position in this view). An id
/// that names no run, or a run `all_runs` does not list, is left out.
pub fn runs_among(view: &dyn View, ids: &[String]) -> Option<Vec<Run>> {
    let mut out: Vec<(u64, Run)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut nonterminal: Option<std::collections::BTreeSet<String>> = None;
    for id in ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let Some(doc) = view.entity(crate::entities::run::KIND, id) else {
            continue;
        };
        let indexed = doc
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| RunStatus::ALL.iter().any(|r| r.as_str() == s));
        // `all_runs` lists a run from the status index when its status is one this binary knows, and otherwise only
        // when `nonterminal_runs` answers it.
        let listed = indexed
            || nonterminal
                .get_or_insert_with(|| view.nonterminal_runs().iter().map(|r| r.id().to_string()).collect())
                .contains(id);
        if !listed {
            continue;
        }
        let Ok(run) = Run::from_v1(&doc) else {
            continue;
        };
        out.push((view.ordinal(&crate::entities::run::KIND, id)?, run));
    }
    out.sort_by_key(|(at, _)| *at);
    Some(out.into_iter().map(|(_, r)| r).collect())
}

/// Where a pass that read only some documents goes on once it must walk the whole table: the members of `all` after
/// `current`, or, should `current` not be among them, every member not yet `done`.
pub fn rest_after<T>(
    all: Vec<T>,
    id: impl Fn(&T) -> &str,
    current: &str,
    done: &std::collections::BTreeSet<String>,
) -> Vec<T> {
    match all.iter().position(|item| id(item) == current) {
        Some(at) => all.into_iter().skip(at + 1).collect(),
        None => all.into_iter().filter(|item| !done.contains(id(item))).collect(),
    }
}

/// Whether `events` change a document of `kind` that `known` does not name: a pass that looks only at some
/// documents must then look at every one, as v1's loop over the whole table would.
pub fn touches_other(events: &[NewEvent], kind: &kordlet_types::EntityKind, known: &dyn Fn(&str) -> bool) -> bool {
    events
        .iter()
        .any(|e| crate::engine::subject(&e.stream, &e.event).is_some_and(|(k, id)| k == *kind && !known(&id)))
}

/// A decision being built the way v1 runs one transaction: every later read sees the earlier writes.
pub struct Work<'c, 'a> {
    pub ctx: &'c mut Ctx<'a>,
    pub events: Vec<NewEvent>,
}

impl<'c, 'a> Work<'c, 'a> {
    /// Nothing written yet.
    pub fn new(ctx: &'c mut Ctx<'a>) -> Self {
        Work {
            ctx,
            events: Vec::new(),
        }
    }

    /// Runs `f` on the state as the events written so far leave it.
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
        on_top(self.ctx, &self.events, f)
    }

    /// Runs a part that writes events, and keeps them.
    pub fn part(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> Vec<NewEvent>) {
        let events = self.with(f);
        self.events.extend(events);
    }

    /// The step as it is now.
    pub fn step(&mut self, id: &str) -> Option<Step> {
        self.with(|c| c.view.step(id))
    }

    /// The run as it is now.
    pub fn run(&mut self, id: &str) -> Option<Run> {
        self.with(|c| c.view.run(id))
    }

    /// A setting as it is now.
    pub fn setting(&mut self, key: &str) -> Option<Value> {
        self.with(|c| c.view.setting(key))
    }

    /// v1's `store.put(table, row)` of a mutated dict: the difference against the document as it is now.
    pub fn put<T: V1Entity + Default>(&mut self, id: &str, after: &Map<String, Value>) {
        let before = self.with(|c| current::<T>(c.view, id));
        if let Some(event) = crate::view::put(before.as_ref(), &typed::<T>(after)) {
            self.events.push(event);
        }
    }

    /// v1's `store.set_setting(key, data)`.
    pub fn set_setting(&mut self, key: &str, data: Value) {
        self.events.push(settings::put(key, data));
    }

    /// v1's `store.event(kind, data, run_id)`.
    pub fn event(&mut self, kind: &str, data: Map<String, Value>, run_id: Option<&str>) {
        self.events.extend(crate::view::v1_event(kind, data, run_id));
    }
}

fn current<T: V1Entity>(view: &dyn View, id: &str) -> Option<T> {
    let doc = crate::view::doc_from_view(view, &T::KIND, id)?;
    T::from_v1(&doc.doc).ok()
}

/// A JSON object from pairs.
pub fn obj<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// A view that has seen the worker
// ---------------------------------------------------------------------------------------------------------------

/// The base view, except that one worker's last contact is the one this decision records (`LeaseOp::Seen`), which
/// the overlay does not fold: v1 reads `workers.last_seen` right after it wrote it.
pub struct SeenView<'v> {
    pub base: &'v dyn View,
    pub worker: String,
    pub at: TsUs,
}

impl View for SeenView<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        self.base.run(id)
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.base.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        self.base.steps_of_run(run_id)
    }
    fn card(&self, id: &str) -> Option<crate::entities::card::Card> {
        self.base.card(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        self.base.worker(id)
    }
    fn workers(&self) -> Vec<Worker> {
        self.base.workers()
    }
    fn node(&self, id: &str) -> Option<crate::entities::node::Node> {
        self.base.node(id)
    }
    fn project(&self, id: &str) -> Option<crate::entities::project::Project> {
        self.base.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.base.setting(key)
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.base.queued_steps()
    }
    fn running_steps(&self) -> Vec<Step> {
        self.base.running_steps()
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.base.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<crate::entities::message::Message> {
        self.base.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
        self.base.idem(scope, key)
    }
    fn entity(&self, kind: kordlet_types::EntityKind, id: &str) -> Option<Value> {
        self.base.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[kordlet_types::IndexArg]) -> Vec<kordlet_types::EntityDoc> {
        self.base.query(index, args)
    }
    fn lease(&self, step_id: &str) -> Option<LeaseState> {
        self.base.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        if worker_id == self.worker {
            Some(self.at)
        } else {
            self.base.worker_seen(worker_id)
        }
    }
    fn volatile(&self, kind: kordlet_types::EntityKind, id: &str, key: &str) -> Option<Value> {
        self.base.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &kordlet_types::EntityKind, id: &str) -> Option<u64> {
        self.base.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<kordlet_types::IndexSpec> {
        self.base.index_spec(name)
    }
}

/// Runs `f` with a context whose view has seen `worker` at `ctx.now`.
pub fn seen<R>(ctx: &mut Ctx<'_>, worker: &str, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
    let view = SeenView {
        base: ctx.view,
        worker: worker.to_string(),
        at: ctx.now,
    };
    let mut layered = Ctx {
        view: &view,
        now: ctx.now,
        config: ctx.config,
        flags: ctx.flags,
        prompts: ctx.prompts,
        entropy: &mut *ctx.entropy,
    };
    f(&mut layered)
}

/// The `LeaseOp::Seen` of a worker contact.
pub fn seen_op(worker: &str, now: TsUs) -> LeaseOp {
    LeaseOp::Seen {
        worker: worker.to_string(),
        at: now,
        telemetry: "{}".to_string(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Seams into other packages
// ---------------------------------------------------------------------------------------------------------------

/// Why a validation in the completion chain refused a result.
#[derive(Debug, Clone, PartialEq)]
pub enum Invalid {
    /// v1 raised `ValueError`, `KeyError` or `TypeError`: the result becomes `Invalid worker evidence: <text>`. The
    /// text is Python's `str(exc)` (a `KeyError` shows its quotes).
    Evidence(String),
    /// v1 raised anything else (`PermissionError`): the whole request is refused.
    Refused(Rejection),
}

impl Invalid {
    /// How v1's `except (ValueError, KeyError, TypeError)` sees a rejection of another seam.
    pub fn of(rejection: Rejection) -> Invalid {
        match rejection {
            Rejection::BadRequest(text) | Rejection::Conflict(text) => Invalid::Evidence(text),
            Rejection::NotFound => Invalid::Evidence("'Unknown record'".into()),
            other => Invalid::Refused(other),
        }
    }
}

/// What the brainstorm manager's `validate_response` raised (`controller.py:1386-1399`).
#[derive(Debug, Clone, PartialEq)]
pub struct BrainstormInvalid {
    /// `ResponseFormatError`: the structured response could not be read at all.
    pub format: bool,
}

/// Every call the worker-protocol deciders make into another package's module. The default bodies call the real
/// seams (wired by P1-12); tests implement the trait with fakes.
pub trait Seams {
    /// P1-05 `sched::eligible::eligible`.
    fn eligible(&self, view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Eligibility {
        crate::sched::eligible::eligible(view, step, worker, config, now)
    }
    /// P1-05 `sched::workspace::workspace` (v1 `_workspace(job, run)`; it does not depend on a worker).
    fn workspace(&self, view: &dyn View, config: &Config, step: &Step) -> WorkspaceDecision {
        crate::sched::workspace::workspace_of(view, config, step)
    }
    /// P1-05 `sched::fallback::fallback_unavailable_harness`: v1 `_fallback_unavailable_harness(job, run, workers)`
    /// (`controller.py:551-589`) over every worker, as the claim passes them.
    fn fallback_harness(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
        let workers = ctx.view.workers();
        crate::sched::fallback::fallback_unavailable_harness(ctx.view, ctx.config, ctx.now, step, run, &workers)
            .map(|change| change.events)
            .unwrap_or_default()
    }
    /// P1-05 `sched::fallback::take_free_harness`: v1 `_take_free_harness(job, run, caller, workers, jobs)`
    /// (`controller.py:1006-1024`); of the jobs v1 passes, `_eligible` reads only the running ones.
    fn take_free_harness(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step, caller: &Worker) -> Vec<NewEvent> {
        let workers = ctx.view.workers();
        let running = ctx.view.running_steps();
        crate::sched::fallback::take_free_harness(ctx.view, ctx.config, ctx.now, step, run, caller, &workers, &running)
            .map(|change| change.events)
            .unwrap_or_default()
    }
    /// P1-07 `publication::authority::authority_at`: v1 `_publication_authority`, whose publisher freshness reads
    /// the controller clock `now`.
    #[allow(clippy::too_many_arguments)]
    fn publication_authority(
        &self,
        view: &dyn View,
        config: &Config,
        run: &Run,
        step: &Step,
        require_available: bool,
        now: TsUs,
    ) -> Result<Value, Rejection> {
        crate::publication::authority::authority_at(view, config, run, step, require_available, false, now)
    }
    /// P1-07 `publication::validate::validate_at`: v1 `_publication_validate` at the controller clock `now`.
    #[allow(clippy::too_many_arguments)]
    fn publication_validate(
        &self,
        view: &dyn View,
        config: &Config,
        run: &Run,
        step: &Step,
        result: &Map<String, Value>,
        now: TsUs,
    ) -> Result<Value, Rejection> {
        crate::publication::validate::validate_at(view, config, run, step, result, false, now)
    }
    /// P1-07 `publication::pending::wait`.
    fn publication_wait(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Result<Decision, Rejection> {
        crate::publication::pending::wait(ctx, run, step, None, false)
    }
    /// P1-07 `publication::pending::stop`.
    fn publication_stop(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step, summary: &str) -> Vec<NewEvent> {
        crate::publication::pending::stop(ctx, run, step, summary)
    }
    /// P1-03 `pipeline::check_evidence`: v1 `_check_evidence` (`controller.py:1061-1107`). `now` is the clock its
    /// publisher-freshness check reads.
    fn check_evidence(
        &self,
        view: &dyn View,
        config: &Config,
        step: &Step,
        result: &Map<String, Value>,
        now: TsUs,
    ) -> Result<(), Invalid> {
        crate::pipeline::check_evidence(view, config, step, result, now).map_err(Invalid::Evidence)
    }
    /// P1-03 `pipeline::validate_git`: v1 `_validate_git` (`controller.py:1257-1303`).
    fn validate_git(
        &self,
        view: &dyn View,
        config: &Config,
        step: &Step,
        result: &Map<String, Value>,
    ) -> Result<(), Invalid> {
        crate::pipeline::validate_git(view, config, step, result).map_err(Invalid::Evidence)
    }
    /// P1-03 `plan::structured`.
    fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
        crate::plan::structured(result)
    }
    /// P1-03 `plan::validate_plan`.
    fn validate_plan(&self, plan: &Map<String, Value>, allowed: &[String]) -> Result<(), Rejection> {
        crate::plan::validate_plan(plan, allowed).map(|_| ())
    }
    /// P1-03 `pipeline::advance`.
    fn advance(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
        crate::pipeline::advance(ctx, run, step)
    }
    /// P1-03 `failure_routing::on_failure`.
    fn on_failure(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
        crate::failure_routing::on_failure(ctx, run, step)
    }
    /// P1-03 `operator::retry_step`.
    fn retry_step(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step, reason: &str) -> Vec<NewEvent> {
        crate::operator::retry_step(ctx, run, step, reason)
    }
    /// P1-03 `pipeline::finish_run`.
    fn finish_run(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        status: RunStatus,
        summary: &str,
        cause: Option<BlockCause>,
    ) -> Vec<NewEvent> {
        crate::pipeline::finish_run(ctx, run, status, summary, cause)
    }
    /// P1-04 `recovery::wrapper::recover_failure`.
    fn recover_failure(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Option<Vec<NewEvent>> {
        crate::recovery::wrapper::recover_failure(ctx, run, step)
    }
    /// P1-04 `recovery::wrapper::refresh_queue`.
    fn refresh_recovery_queue(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        crate::recovery::wrapper::refresh_queue(ctx)
    }
    /// P1-04 `recovery::wrapper::succeeded`: v1 `_recovery_succeeded` (`controller.py:2009-2031`).
    fn recovery_succeeded(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
        crate::recovery::wrapper::succeeded(ctx.view, run, step, ctx.now)
    }
    /// P1-08 `ci_recovery::validate_controller` (`swarmhub/ci_recovery.py:137-152`).
    #[allow(clippy::too_many_arguments)]
    fn ci_validate_failure(
        &self,
        view: &dyn View,
        config: &Config,
        run: &Run,
        step: &Step,
        result: &Map<String, Value>,
        now: TsUs,
    ) -> Result<(), Invalid> {
        crate::ci_recovery::validate_controller(view, config, run, step, result, now, &crate::ci_recovery::SEAMS)
            .map(|_| ())
            .map_err(Invalid::of)
    }
    /// P1-08 `destination::validate_destination` (`swarmhub/ci_recovery.py:291-312`).
    #[allow(clippy::too_many_arguments)]
    fn ci_validate_destination(
        &self,
        view: &dyn View,
        config: &Config,
        run: &Run,
        step: &Step,
        result: &Map<String, Value>,
        now: TsUs,
    ) -> Result<(), Invalid> {
        crate::destination::validate_destination(view, config, run, step, result, now)
            .map(|_| ())
            .map_err(Invalid::of)
    }
    /// P1-08 `ci_recovery::handle_failure` (`swarmhub/ci_recovery.py:214-288`); an error rolls back its writes.
    fn ci_handle_failure(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Result<Vec<NewEvent>, Rejection> {
        crate::ci_recovery::handle_failure(ctx, run, step)
    }
    /// P1-08 `destination::handle_moved` with the step's own receipt (`swarmhub/ci_recovery.py:349-422`); an error
    /// rolls back its writes.
    fn ci_handle_destination_moved(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        step: &Step,
    ) -> Result<Vec<NewEvent>, Rejection> {
        crate::destination::handle_moved(ctx, run, step, None, false)
    }
    /// P1-08 `ci_recovery::tick`.
    fn ci_tick(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        crate::ci_recovery::tick(ctx)
    }
    /// P1-08 `environments::failed`.
    fn deploy_failed(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step, lost: bool) -> Vec<NewEvent> {
        crate::environments::failed(ctx, run, step, lost)
    }
    /// P1-08 `environments::settings`: v1 `environments.settings(project, name)`.
    fn environment_settings(&self, project: &Value, environment: &str) -> Result<Map<String, Value>, Rejection> {
        match crate::environments::settings(project, Some(environment))? {
            Value::Object(values) => Ok(values),
            _ => Ok(Map::new()),
        }
    }
    /// P1-09 `brainstorm::failure`.
    fn brainstorm_failure(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
        crate::brainstorm::failure(ctx, run, step)
    }
    /// P1-09 `brainstorm::validate_response` against the run's draft: v1
    /// `manager.validate_response(manager._raw(run["brainstorm_id"]), result)` (`controller.py:1374-1379`). A run
    /// without a readable draft is v1's `KeyError`, which is not a format error.
    fn brainstorm_validate(
        &self,
        view: &dyn View,
        run: &Run,
        result: &Map<String, Value>,
    ) -> Result<(), BrainstormInvalid> {
        let run_doc = run.to_v1();
        let draft = run_doc
            .get("brainstorm_id")
            .and_then(Value::as_str)
            .filter(|id| crate::board::card::identifier(id, "brainstorm id").is_ok())
            .and_then(|id| view.entity(crate::entities::brainstorm::KIND, id));
        let Some(Value::Object(draft)) = draft else {
            return Err(BrainstormInvalid { format: false });
        };
        crate::brainstorm::validate_response(&draft, result)
            .map(|_| ())
            .map_err(|error| BrainstormInvalid {
                format: error.is_format(),
            })
    }
    /// P1-09 `answers::answer_message`.
    fn answer_message(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        step: &Step,
        text: &str,
        status: &str,
        source: &str,
    ) -> Vec<NewEvent> {
        crate::answers::answer_message(ctx, run, step, text, status, source)
    }
    /// P1-09 `answers::settle_unavailable`.
    fn settle_unavailable_answers(&self, ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
        crate::answers::settle_unavailable(ctx, None)
    }
    /// P1-10 `nodes::save_accounts`: v1 `Management.save_accounts` (`swarmhub/management.py:152-211`).
    fn save_accounts(
        &self,
        ctx: &mut Ctx<'_>,
        worker_id: &str,
        observations: &Value,
    ) -> Result<Vec<NewEvent>, Rejection> {
        crate::nodes::save_accounts(ctx, worker_id, observations)
    }
    /// P1-10 `exec_settings::effective_profile`: v1 `execution_settings.effective_profile`.
    fn effective_profile(
        &self,
        view: &dyn View,
        config: &Config,
        worker_id: &str,
        harness: &str,
    ) -> Result<Value, Rejection> {
        let _ = config;
        crate::exec_settings::effective_profile(view, worker_id, harness).map(Value::Object)
    }
    /// P1-10 `exec_settings::validate_profile`: v1 `execution_settings.validate_profile`.
    fn validate_profile(&self, harness: &str, profile: &Value) -> Result<Value, Rejection> {
        crate::exec_settings::validate_profile(harness, profile).map(Value::Object)
    }
    /// v1 `review_evidence.recorded_context` (`swarmhub/review_evidence.py:42-87`) over the run's steps, oldest
    /// first: [`crate::complete::recorded_context`].
    fn recorded_context(&self, view: &dyn View, steps: &[Step]) -> Value {
        crate::complete::recorded_context(view, steps)
    }
    /// v1 `adapters.redact` of a dispatch refusal (`controller.py:688`): [`adapters_redact`].
    fn redact_message(&self, text: &str) -> String {
        adapters_redact(text)
    }
    /// v1 `release.version()`, echoed by every heartbeat: the release digest the controller serves. Until the
    /// configuration carries it as a typed field it is the v1 configuration key `release`, `null` when absent. This
    /// is a placeholder for P3-02's release service: under it, v1 workers receive no release to follow (in parity
    /// mode the facade of P1-16 echoes each worker's own version on the release route, so none self-updates).
    fn release_version(&self, config: &Config) -> Value {
        config.get("release").cloned().unwrap_or(Value::Null)
    }
}

/// The real seams.
pub struct Wired;

impl Seams for Wired {}

// ---------------------------------------------------------------------------------------------------------------
// The lease check
// ---------------------------------------------------------------------------------------------------------------

/// The status text of a step, also one this binary does not know (v1's `lost`).
pub fn status_of(step: &Step) -> String {
    match step.status() {
        Some(status) => status.as_str().to_string(),
        None => step
            .ext
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// The live lease row of the step's current attempt.
fn current_lease(view: &dyn View, step: &Step) -> Option<LeaseState> {
    view.lease(step.id()).filter(|l| l.attempt == step.attempt())
}

/// The deadline of a step's lease in unix microseconds: the `lease_state` row of its attempt, else the document's
/// `lease_until` (v1 `job.get("lease_until") or 0`).
pub fn deadline_us(view: &dyn View, step: &Step) -> i64 {
    match current_lease(view, step) {
        Some(lease) => i64::try_from(lease.lease_until_us).unwrap_or(i64::MAX),
        None => step.lease_until.get().and_then(Number::as_f64).map_or(0, us_of),
    }
}

/// The stages whose work stays inside the workspace: a partition grace may keep them alive past a lost beat. A stage
/// with an effect outside the workspace (merge, deploy, publication) never gets one.
pub fn confined(stage: &str) -> bool {
    matches!(
        stage,
        "plan" | "implement" | "review" | "test" | "brainstorm" | "answer"
    )
}

/// The extra time a step's lease holds past its deadline with `PartitionGrace` (`ARCHITECTURE.md` 4.9): the
/// `partition_grace_s` its grant carries plus 120 s, in microseconds; zero for a step without one.
pub fn grace_us(step: &Step) -> i64 {
    step.ext
        .get("partition_grace_s")
        .and_then(Value::as_i64)
        .filter(|g| *g > 0)
        .map_or(0, |g| (g + 120).saturating_mul(1_000_000))
}

/// The longest a phase's attempt stays `suspended` while its worker's machine sleeps (`Slots`, `ARCHITECTURE.md`
/// 4.9 "Laptop sleeps"), in seconds; zero for a phase with an effect outside the workspace (merge, deploy, a
/// publication), which is never suspended. An answer is short: the owner waits for it, so a sleeping machine gives
/// it back soon.
pub fn suspend_limit_s(stage: &str) -> u64 {
    match stage {
        "implement" => 1_800,
        "plan" | "brainstorm" | "review" | "test" => 900,
        "answer" => 300,
        _ => 0,
    }
}

/// The step field a `Slots` grant writes with the phase's [`suspend_limit_s`], only for a worker that measures its
/// sleep; the worker reads it from its claim.
pub const SUSPEND_LIMIT_FIELD: &str = "suspend_limit_s";

/// How long a step's lease may be held `suspended` past its deadline: the `suspend_limit_s` its grant carries plus
/// 120 s (so the worker, which keeps working at most the limit past its deadline and only for time it measured
/// asleep, always stops first), in microseconds; zero for a step without one.
pub fn suspend_us(step: &Step) -> i64 {
    step.ext
        .get(SUSPEND_LIMIT_FIELD)
        .and_then(Value::as_i64)
        .filter(|g| *g > 0)
        .map_or(0, |g| (g + 120).saturating_mul(1_000_000))
}

/// Whether the suspension of `step` still holds: its worker has not beaten since the deadline (it may be asleep), or
/// its last beat still held the step. A worker that beat after the deadline without the step (it restarted, or gave
/// the job up) lets it expire at once, so a crash never waits out the limit.
fn suspension_holds(view: &dyn View, step: &Step, deadline: i64) -> bool {
    let Some(worker) = step.worker_id.as_deref() else {
        return true;
    };
    let beat_at = view
        .volatile(crate::command::link::LINK, worker, "beat")
        .and_then(|b| b.get("at").and_then(Value::as_i64));
    match beat_at {
        Some(at) if at > deadline => view
            .volatile(crate::command::link::LINK, worker, crate::command::link::HELD)
            .and_then(|h| h.get("jobs").cloned())
            .and_then(|j| j.as_array().cloned())
            .is_some_and(|jobs| jobs.iter().any(|j| j.as_str() == Some(step.id()))),
        _ => true,
    }
}

/// How long past its deadline a running step's lease is held before it expires: its partition grace, or its
/// suspension while that holds ([`suspension_holds`]), whichever is longer.
pub fn hold_us(view: &dyn View, step: &Step) -> i64 {
    let suspend = suspend_us(step);
    let suspend = if suspend > 0 && suspension_holds(view, step, deadline_us(view, step)) {
        suspend
    } else {
        0
    };
    grace_us(step).max(suspend)
}

/// The state of a running step's attempt at `now`: `running` before its deadline, `disconnected` past it within its
/// partition grace (same token, fence still current), `suspended` past that within its suspension (`Slots`: the
/// worker's machine may be asleep; same token, fence still current), `expired` after.
pub fn attempt_state(view: &dyn View, step: &Step, now: TsUs) -> &'static str {
    let deadline = deadline_us(view, step);
    if now.0 < deadline {
        "running"
    } else if now.0 < deadline.saturating_add(grace_us(step)) {
        "disconnected"
    } else if now.0 < deadline.saturating_add(hold_us(view, step)) {
        "suspended"
    } else {
        "expired"
    }
}

/// Whether `token` is the step's current token: the row of its attempt, else the hash the grant wrote into the
/// document, else (a document with neither) v1's `compare_digest(job.get("lease_token") or "", token)`.
pub fn token_matches(view: &dyn View, step: &Step, token: &str) -> bool {
    let given = token_sha256(token);
    if let Some(lease) = current_lease(view, step) {
        return same_bytes(&lease.token_hash, &given);
    }
    if let Some(stored) = step.lease_token_sha256.get().and_then(|h| hex::decode(h).ok()) {
        return same_bytes(&stored, &given);
    }
    let plain = step.lease_token.as_deref().unwrap_or_default();
    same_bytes(&token_sha256(plain), &given)
}

/// v1 `_lease` (`controller.py:446-454`): the step that `worker_id` holds with `token` on a live lease, or the
/// rejection v1 answers. `allow_cancelled` lets a completion on a cancelled step through to its acknowledgement.
pub fn check(
    view: &dyn View,
    worker_id: &str,
    job_id: &str,
    token: &str,
    now: TsUs,
    allow_cancelled: bool,
) -> Result<Step, Rejection> {
    let foreign = || Rejection::Forbidden("Job lease does not belong to worker".to_string());
    let step = view.step(job_id).ok_or_else(foreign)?;
    if step.worker_id.as_deref() != Some(worker_id) || !token_matches(view, &step, token) {
        return Err(foreign());
    }
    let status = status_of(&step);
    if status != "running" && !(allow_cancelled && status == "cancelled") {
        return Err(Rejection::Conflict(
            "Job is no longer running; inspect its recorded outcome".to_string(),
        ));
    }
    // Within a partition grace the attempt is disconnected, and within a suspension suspended, not expired: the same
    // token reconnects. After it, every state change is refused.
    if status == "running" && deadline_us(view, &step).saturating_add(hold_us(view, &step)) <= now.0 {
        return Err(Rejection::Conflict(
            "Job lease expired; former ownership cannot be renewed or completed".to_string(),
        ));
    }
    Ok(step)
}

/// [`check`] of a v1 request body: `job_id` and `lease_token` must be strings (v1 looks up `body.get("job_id", "")`
/// and refuses a token that is not a string as a foreign lease).
pub fn check_body(
    view: &dyn View,
    worker_id: &str,
    body: &Map<String, Value>,
    now: TsUs,
    allow_cancelled: bool,
) -> Result<Step, Rejection> {
    let job_id = body.get("job_id").and_then(Value::as_str).unwrap_or_default();
    let Some(token) = body.get("lease_token").and_then(Value::as_str) else {
        return Err(Rejection::Forbidden("Job lease does not belong to worker".to_string()));
    };
    check(view, worker_id, job_id, token, now, allow_cancelled)
}

/// v1 `live.pending_steer` (`swarmhub/live.py:104-105`): the steering a running step still has to deliver.
pub fn pending_steer(step: &Map<String, Value>) -> Value {
    if text(step, "status") != "running" {
        return Value::Array(Vec::new());
    }
    let pending = step
        .get("steering")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|s| s.get("status").and_then(Value::as_str) == Some("pending"))
        .map(|s| {
            let mut picked: Map<String, Value> = ["id", "text", "mode", "created_at"]
                .iter()
                .map(|k| (k.to_string(), s.get(*k).cloned().unwrap_or(Value::Null)))
                .collect();
            // A steer's files, only when it has some: the worker fetches them before it delivers the steer.
            if let Some(files) = s.get("attachments") {
                picked.insert("attachments".into(), files.clone());
            }
            Value::Object(picked)
        })
        .collect();
    Value::Array(pending)
}

/// v1 `live.settle_steering` (`swarmhub/live.py:140-144`): steering that never reached the agent is marked
/// undelivered when its step finishes.
pub fn settle_steering(step: &mut Map<String, Value>) {
    if let Some(Value::Array(items)) = step.get_mut("steering") {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            if item.get("status").and_then(Value::as_str) == Some("pending") {
                item.insert("status".into(), Value::from("rejected"));
                item.insert(
                    "reason".into(),
                    Value::from("The agent finished before this message was delivered"),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Heartbeat
// ---------------------------------------------------------------------------------------------------------------

/// v1 `heartbeat` (`controller.py:456-481`): renews without an event (`LeaseOp::Renew`, `LeaseOp::Seen`).
pub fn heartbeat(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    heartbeat_with(ctx, worker_id, body, &Wired)
}

pub(crate) fn heartbeat_with(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    body: &Map<String, Value>,
    seams: &dyn Seams,
) -> Result<Decision, Rejection> {
    let now = ctx.now;
    let worker = ctx
        .view
        .worker(worker_id)
        .ok_or_else(|| Rejection::BadRequest("Register worker first".to_string()))?;
    let mut leases = vec![seen_op(worker_id, now)];
    let mut work = Work::new(ctx);
    if let Some(accounts) = body.get("accounts") {
        let events = work.with(|c| seams.save_accounts(c, worker_id, accounts))?;
        work.events.extend(events);
    }
    if let Some(github) = body.get("github") {
        let events = work.with(|c| save_github(c, worker_id, github))?;
        work.events.extend(events);
    }
    let mut result = obj([
        ("ok", Value::Bool(true)),
        ("release", seams.release_version(work.ctx.config)),
    ]);
    if let Some(Value::Object(update)) = body.get("update") {
        let kept: Map<String, Value> = update
            .iter()
            .take(6)
            .filter(|(k, _)| ["status", "version", "reason", "at"].contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), Value::String(clip(&py_str(v), 300))))
            .collect();
        let mut after = dict(&worker);
        after.insert("update".into(), Value::Object(kept));
        work.put::<Worker>(worker_id, &after);
    }
    if body.get("job_id").is_some_and(truthy) {
        let step = work.with(|c| check_body(c.view, worker_id, body, now, true))?;
        let status = status_of(&step);
        result.insert("cancelled".into(), Value::Bool(status == "cancelled"));
        // RESTART-STEP-01: the owner restarted this attempt on the current settings; its worker stops it and keeps
        // its work. Only then is the field there, so every other answer stays v1's.
        if crate::failure_routing::restart_pending(&Value::Object(dict(&step))) {
            result.insert(kordlet_types::link::RESTART_KEY.into(), Value::Bool(true));
        }
        if status == "running" {
            let until = now.0 + work.ctx.config.lease_seconds * 1_000_000;
            let lease_until_us = u64::try_from(until).unwrap_or(0);
            let last_beat_us = u64::try_from(now.0).unwrap_or(0);
            let has_row = work.with(|c| current_lease(c.view, &step)).is_some();
            if has_row {
                leases.push(LeaseOp::Renew {
                    step: step.id().to_string(),
                    attempt: step.attempt(),
                    lease_until_us,
                    last_beat_us,
                });
            } else {
                // A running step without a row (imported from v1, or a lost row) passed the check on its document's
                // token: adopt that token into a new row, or the renewal would move nothing and expiry would fence
                // a worker that keeps beating.
                let token = body.get("lease_token").and_then(Value::as_str).unwrap_or_default();
                leases.push(LeaseOp::Put(LeaseState {
                    step: step.id().to_string(),
                    attempt: step.attempt(),
                    token_hash: token_sha256(token).to_vec(),
                    lease_until_us,
                    last_beat_us,
                }));
            }
            result.insert("lease_until".into(), float(v1_time(TsUs(until))));
            result.insert("steer".into(), pending_steer(&dict(&step)));
        }
    }
    // Rust workers retaining the legacy wire protocol report and receive owner-requested checks just like link v2.
    let (computer_use_events, handled) =
        work.with(|ctx| crate::command::link::computer_use_absorb(ctx, worker_id, &Value::Object(body.clone())));
    work.events.extend(computer_use_events);
    if let Some(revision) = crate::command::system::pending_computer_use_check(work.ctx.view, worker_id, handled, now) {
        result.insert(
            kordlet_types::link::COMPUTER_USE_CHECK_KEY.into(),
            serde_json::json!(revision),
        );
    }
    let mut decision = Decision::events(work.events);
    decision.leases = leases;
    decision.reply = Reply::V1(Value::Object(result));
    Ok(decision)
}

/// v1 `Management.save_github` (`swarmhub/management.py:213-238`): the worker's GitHub branch metadata of its own
/// projects, one setting `github:<project>` each.
pub fn save_github(ctx: &mut Ctx<'_>, worker_id: &str, observations: &Value) -> Result<Vec<NewEvent>, Rejection> {
    let bad = |text: &str| Rejection::BadRequest(text.to_string());
    let worker = ctx.view.worker(worker_id);
    let (Some(worker), Some(items)) = (worker, observations.as_object()) else {
        return Err(bad("Invalid GitHub observations"));
    };
    if items.len() > 8 {
        return Err(bad("Invalid GitHub observations"));
    }
    let projects: Vec<String> = worker.projects.get().cloned().unwrap_or_default();
    let mut events = Vec::new();
    for (project_id, item) in items {
        let Some(item) = item.as_object() else {
            return Err(Rejection::Forbidden(
                "GitHub observation is outside worker project scope".into(),
            ));
        };
        if !projects.contains(project_id) {
            return Err(Rejection::Forbidden(
                "GitHub observation is outside worker project scope".into(),
            ));
        }
        let project = crate::config::effective_project(ctx.view, ctx.config, project_id)?;
        // v1 compares `item.get("repo")` with `project.get("github_repo")`: an absent key reads as `None`.
        let null = Value::Null;
        if item.get("repo").unwrap_or(&null) != dict(&project).get("github_repo").unwrap_or(&null) {
            return Err(Rejection::Forbidden(
                "GitHub observation is outside worker project scope".into(),
            ));
        }
        let default = item.get("default_branch").and_then(Value::as_str);
        let branches = item.get("branches").and_then(Value::as_array);
        let (Some(default), Some(branches)) = (default, branches) else {
            return Err(bad("Invalid GitHub branch metadata"));
        };
        if !(1..=240).contains(&default.chars().count()) || branches.len() > 500 {
            return Err(bad("Invalid GitHub branch metadata"));
        }
        let observed = item.get("observed_at").and_then(Value::as_str);
        let age = observed.and_then(|o| seconds_since(ctx.now, o));
        if !age.is_some_and(|a| (-60.0..=3600.0).contains(&a)) {
            return Err(bad("Invalid GitHub observation time"));
        }
        let mut clean = Vec::new();
        for branch in branches {
            let name = branch.get("name").and_then(Value::as_str);
            let protected = branch.get("protected").and_then(Value::as_bool);
            let (Some(name), Some(protected)) = (name, protected) else {
                return Err(bad("Invalid branch"));
            };
            if !(1..=240).contains(&name.chars().count()) || name.chars().any(|c| (c as u32) < 32) {
                return Err(bad("Invalid branch"));
            }
            clean.push(Value::Object(obj([
                ("name", Value::from(name)),
                ("protected", Value::Bool(protected)),
            ])));
        }
        let record = obj([
            ("repo", item.get("repo").cloned().unwrap_or(Value::Null)),
            ("default_branch", Value::from(default)),
            ("branches", Value::Array(clean)),
            ("observed_at", Value::from(observed.unwrap_or_default())),
            ("worker_id", Value::from(worker_id)),
            ("source", Value::from("worker_github_api")),
            ("truncated", Value::Bool(item.get("truncated").is_some_and(truthy))),
        ]);
        events.push(settings::put(&format!("github:{project_id}"), Value::Object(record)));
    }
    Ok(events)
}

// ---------------------------------------------------------------------------------------------------------------
// Worker progress events
// ---------------------------------------------------------------------------------------------------------------

/// The progress kinds v1 records (`controller.py:2510`); anything else is `progress`.
pub const PROGRESS_KINDS: [&str; 6] = [
    "progress",
    "session.started",
    "command.started",
    "command.completed",
    "reservation",
    "artifact.created",
];

/// v1 `worker_event` (`controller.py:2506-2532`).
pub fn worker_event(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let now = ctx.now;
    let step = check_body(ctx.view, worker_id, body, now, true)?;
    let kind = match body.get("kind") {
        None => "progress",
        Some(Value::String(k)) if PROGRESS_KINDS.contains(&k.as_str()) => k.as_str(),
        Some(_) => "progress",
    };
    let empty = Value::Object(Map::new());
    let data = body.get("data").unwrap_or(&empty);
    let Some(data_map) = data.as_object() else {
        return Err(Rejection::BadRequest("Progress event too large".to_string()));
    };
    if py_dumps(data).chars().count() > 12_000 {
        return Err(Rejection::BadRequest("Progress event too large".to_string()));
    }
    let mut work = Work::new(ctx);
    let mut payload = match redact_v1(data) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    payload.insert("job_id".into(), Value::from(step.id()));
    payload.insert("worker_id".into(), Value::from(worker_id));
    work.event(&format!("worker.{kind}"), payload, Some(step.run_id()));
    let mut job = dict(&step);
    if kind == "session.started" {
        let session = data_map.get("session_id");
        if valid_session_id(session) && job.get("session_id") != session {
            job.insert("session_id".into(), session.cloned().unwrap_or(Value::Null));
        }
        if is_set(&job, "brainstorm_followup_id") && !is_set(&job, "provider_started_at") {
            job.insert("provider_started_at".into(), Value::from(v1_now(now)));
        }
        if step.stage() != "answer" {
            if step.stage() == "brainstorm" && !is_set(&job, "provider_started_at") {
                job.insert("provider_started_at".into(), Value::from(v1_now(now)));
            }
            work.put::<Step>(step.id(), &job);
            if let Some(run) = work.run(step.run_id()) {
                let mut run_doc = dict(&run);
                let mut metrics = object(&run_doc, "metrics");
                if !metrics.contains_key("first_session_latency_ms") {
                    let created = text(&run_doc, "created_at").to_string();
                    let elapsed = seconds_since(now, &created)
                        .ok_or_else(|| Rejection::BadRequest(format!("Invalid isoformat string: '{created}'")))?;
                    metrics.insert(
                        "first_session_latency_ms".into(),
                        Value::from(py_round(elapsed * 1000.0)),
                    );
                    run_doc.insert("metrics".into(), Value::Object(metrics));
                    work.put::<Run>(run.id(), &run_doc);
                }
            }
        }
        work.put::<Step>(step.id(), &job);
    }
    let mut decision = Decision::events(work.events);
    decision.reply = Reply::V1(Value::Object(obj([("ok", Value::Bool(true))])));
    Ok(decision)
}

/// v1 `live.record` (`swarmhub/live.py:108-137`): a worker's transcript batch under its lease (`check` with
/// `allow_cancelled`), steering settled to `applied` or `rejected` with `job.steer_updated`, and the reply
/// `{ok, cancelled, steer}`.
///
/// The transcript rows live in `transcript.db`, which has its own writer, so the cleaned entries leave as one
/// [`Outbound::Service`] item for the service named [`TRANSCRIPT_SERVICE`]: `{"op": "upsert", "job_id", "run_id",
/// "entries"}`. Its consumer (the owner of `transcript.db`) upserts them by `(job_id, entry id)`.
pub fn transcript(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let now = ctx.now;
    let step = check_body(ctx.view, worker_id, body, now, true)?;
    let raw = body.get("entries").cloned().unwrap_or(Value::Array(Vec::new()));
    let mut entries = clean_entries(&raw, Some(worker_id), now)?;
    let mut job = dict(&step);
    let mut changed = false;
    if let Some(Value::Array(steering)) = job.get_mut("steering") {
        let mut by_id: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        for (n, item) in steering.iter().enumerate() {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_string(), n);
            }
        }
        for entry in &mut entries {
            let Some(&n) = entry
                .get("steer_id")
                .and_then(Value::as_str)
                .and_then(|id| by_id.get(id))
            else {
                continue;
            };
            let Some(item) = steering[n].as_object_mut().filter(|i| !i.is_empty()) else {
                continue;
            };
            let field = |item: &Map<String, Value>, key: &str| item.get(key).cloned().unwrap_or(Value::Null);
            let status = text(item, "status").to_string();
            if text(entry, "kind") == "user" && status == "pending" {
                item.insert("status".into(), Value::from("applied"));
                item.insert("applied_at".into(), Value::from(v1_now(now)));
                let shown = entry
                    .get("text")
                    .filter(|t| truthy(t))
                    .cloned()
                    .unwrap_or_else(|| field(item, "text"));
                entry.insert("status".into(), Value::from("applied"));
                entry.insert("text".into(), shown);
                entry.insert("mode".into(), field(item, "mode"));
                changed = true;
            } else if text(entry, "status") == "error" && status == "pending" {
                let reason = entry
                    .get("text")
                    .filter(|t| truthy(t))
                    .map_or("Steering unavailable".to_string(), py_str);
                item.insert("status".into(), Value::from("rejected"));
                item.insert("reason".into(), Value::from(clip(&reason, 400)));
                // Keep the owner's bubble and show why it was not delivered.
                entry.insert("kind".into(), Value::from("user"));
                entry.insert("text".into(), field(item, "text"));
                entry.insert("status".into(), Value::from("rejected"));
                entry.insert("reason".into(), field(item, "reason"));
                entry.insert("mode".into(), field(item, "mode"));
                entry.remove("output");
                changed = true;
            } else if status == "rejected" {
                entry.insert("kind".into(), Value::from("user"));
                entry.insert("text".into(), field(item, "text"));
                entry.insert("reason".into(), field(item, "reason"));
            }
            entry.insert("id".into(), Value::from(format!("steer-{}", text(item, "id"))));
            entry.insert("status".into(), field(item, "status"));
            entry.insert("mode".into(), field(item, "mode"));
            if let Some(files) = item.get("attachments") {
                entry.insert("attachments".into(), files.clone());
            }
        }
    }
    let mut work = Work::new(ctx);
    let mut outbox = Vec::new();
    if !entries.is_empty() {
        outbox.push(Outbound::Service {
            service: TRANSCRIPT_SERVICE.to_string(),
            payload: Value::Object(obj([
                ("op", Value::from("upsert")),
                ("job_id", Value::from(step.id())),
                ("run_id", Value::from(step.run_id())),
                (
                    "entries",
                    Value::Array(entries.into_iter().map(Value::Object).collect()),
                ),
            ])),
        });
    }
    if changed {
        work.put::<Step>(step.id(), &job);
        let public: Vec<Value> = job
            .get("steering")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .map(|item| {
                let picked: Map<String, Value> = [
                    "id",
                    "text",
                    "mode",
                    "status",
                    "created_at",
                    "applied_at",
                    "reason",
                    "attachments",
                ]
                .iter()
                .filter_map(|k| item.get(*k).map(|v| ((*k).to_string(), v.clone())))
                .collect();
                Value::Object(picked)
            })
            .collect();
        work.event(
            "job.steer_updated",
            obj([("job_id", Value::from(step.id())), ("steering", Value::Array(public))]),
            Some(step.run_id()),
        );
    }
    let mut decision = Decision::events(work.events);
    decision.outbox = outbox;
    let mut reply = obj([
        ("ok", Value::Bool(true)),
        ("cancelled", Value::Bool(status_of(&step) == "cancelled")),
        ("steer", pending_steer(&job)),
    ]);
    // RESTART-STEP-01: as in a heartbeat's answer, and only when the owner restarted the attempt.
    if crate::failure_routing::restart_pending(&Value::Object(job)) {
        reply.insert(kordlet_types::link::RESTART_KEY.into(), Value::Bool(true));
    }
    decision.reply = Reply::V1(Value::Object(reply));
    Ok(decision)
}

/// The controller service that owns `transcript.db`: [`transcript`] sends it `op: "upsert"` and a completion sends
/// it `op: "settle"` (v1 `live.settle_transcript`, `swarmhub/live.py:147-152`).
pub const TRANSCRIPT_SERVICE: &str = "transcript";

/// v1 `live.KINDS`.
const ENTRY_KINDS: [&str; 9] = [
    "message",
    "reasoning",
    "tool",
    "todo",
    "command",
    "user",
    "system",
    "result",
    "error",
];

/// `re.fullmatch(r"[A-Za-z0-9_.:-]{1,<max>}", text)`.
fn entry_token(text: &str, max: usize) -> bool {
    let n = text.chars().count();
    (1..=max).contains(&n) && text.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// `re.fullmatch(r"https://[A-Za-z0-9.-]+(/[A-Za-z0-9._~:/?#\[\]@!$&'()*+,;=%-]*)?", text)`.
fn entry_url(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("https://") else {
        return false;
    };
    let host = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
        .unwrap_or(rest.len());
    if host == 0 {
        return false;
    }
    let path = &rest[host..];
    path.is_empty()
        || (path.starts_with('/')
            && path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._~:/?#[]@!$&'()*+,;=%-".contains(c)))
}

/// A JSON integer that is not a boolean (Python `isinstance(v, int) and not isinstance(v, bool)`).
fn is_int(value: &Value) -> bool {
    value.as_number().is_some_and(|n| n.is_i64() || n.is_u64())
}

/// v1 `live._clip`: `scrub(value)[:limit]`, `None` for `None`.
fn scrub_clip(value: Option<&Value>, limit: usize) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::from(clip(&scrub(v), limit)),
    }
}

/// v1 `live.clean_entries` (`swarmhub/live.py:46-93`): at most 200 entries, each bounded and scrubbed, unknown
/// fields dropped; a later entry with the same id replaces an earlier one in its place. Objects in `usage` are
/// read in key order (v2's objects are sorted), so of more than 20 usage keys v1 may keep others.
pub fn clean_entries(
    entries: &Value,
    worker_id: Option<&str>,
    now: TsUs,
) -> Result<Vec<Map<String, Value>>, Rejection> {
    let bad = |text: &str| Rejection::BadRequest(text.to_string());
    let Some(entries) = entries.as_array().filter(|e| e.len() <= 200) else {
        return Err(bad("Transcript batches contain at most 200 entries"));
    };
    let mut cleaned: Vec<Map<String, Value>> = Vec::new();
    let mut place: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for raw in entries {
        let Some(raw) = raw.as_object() else {
            return Err(bad("Transcript entries must be objects"));
        };
        let id = raw.get("id").and_then(Value::as_str).filter(|id| entry_token(id, 120));
        let kind = raw
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| ENTRY_KINDS.contains(k));
        let (Some(id), Some(kind)) = (id, kind) else {
            return Err(bad("Transcript entry requires a valid id and kind"));
        };
        let ts = match raw.get("ts") {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(v1_time(now)),
            _ => v1_time(now),
        };
        let mut entry = obj([
            ("id", Value::from(id)),
            ("kind", Value::from(kind)),
            ("ts", float(ts)),
            ("updated_at", Value::from(v1_now(now))),
        ]);
        if let Some(worker) = worker_id.filter(|w| !w.is_empty()) {
            entry.insert("worker_id".into(), Value::from(worker));
        }
        for (key, limit) in [("text", 16_000), ("output", 8000)] {
            if raw.get(key).is_some_and(|v| !v.is_null()) {
                entry.insert(key.into(), scrub_clip(raw.get(key), limit));
            }
        }
        if let Some(turn) = raw.get("turn").filter(|t| is_int(t)) {
            let n = turn.as_i64().unwrap_or(i64::MAX);
            entry.insert("turn".into(), Value::from(n.clamp(0, 99)));
        }
        if let Some(status) = raw.get("status").and_then(Value::as_str)
            && ["running", "ok", "error", "pending", "applied", "rejected"].contains(&status)
        {
            entry.insert("status".into(), Value::from(status));
        }
        if let Some(code) = raw.get("exit_code").filter(|c| is_int(c)) {
            entry.insert("exit_code".into(), code.clone());
        }
        if let Some(tool) = raw.get("tool").and_then(Value::as_object) {
            let kept: Map<String, Value> = [("name", 120), ("title", 400), ("input", 4000)]
                .iter()
                .filter(|(k, _)| tool.get(*k).is_some_and(|v| !v.is_null()))
                .map(|(k, n)| ((*k).to_string(), scrub_clip(tool.get(*k), *n)))
                .collect();
            entry.insert("tool".into(), Value::Object(kept));
        }
        if let Some(files) = raw.get("files").and_then(Value::as_array) {
            let kept: Vec<Value> = files
                .iter()
                .take(50)
                .filter_map(Value::as_object)
                .filter(|f| f.get("path").is_some_and(truthy))
                .map(|f| {
                    let change = f.get("change").map_or("update".to_string(), py_str);
                    Value::Object(obj([
                        ("path", scrub_clip(f.get("path"), 400)),
                        ("change", Value::from(clip(&change, 16))),
                    ]))
                })
                .collect();
            entry.insert("files".into(), Value::Array(kept));
        }
        if let Some(items) = raw.get("items").and_then(Value::as_array) {
            let kept: Vec<Value> = items
                .iter()
                .take(50)
                .filter_map(Value::as_object)
                .map(|i| {
                    Value::Object(obj([
                        ("text", scrub_clip(i.get("text"), 400)),
                        ("done", Value::Bool(i.get("done").is_some_and(truthy))),
                    ]))
                })
                .collect();
            entry.insert("items".into(), Value::Array(kept));
        }
        if let Some(usage) = raw.get("usage").and_then(Value::as_object) {
            let kept: Map<String, Value> = usage
                .iter()
                .take(20)
                .filter(|(_, v)| v.is_number())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            entry.insert("usage".into(), Value::Object(kept));
        }
        if let Some(steer) = raw.get("steer_id").and_then(Value::as_str) {
            entry.insert("steer_id".into(), Value::from(clip(steer, 120)));
        }
        if let Some(mode) = raw.get("mode").and_then(Value::as_str) {
            entry.insert("mode".into(), Value::from(clip(mode, 16)));
        }
        if let Some(session) = raw.get("session_id").and_then(Value::as_str)
            && entry_token(session, 160)
        {
            entry.insert("session_id".into(), Value::from(session));
        }
        if let Some(url) = raw.get("url").and_then(Value::as_str) {
            let url = clip(url, 500);
            if entry_url(&url) {
                entry.insert("url".into(), Value::from(url));
            }
        }
        match place.get(id) {
            Some(&n) => cleaned[n] = entry,
            None => {
                place.insert(id.to_string(), cleaned.len());
                cleaned.push(entry);
            }
        }
    }
    Ok(cleaned)
}

/// The parts of v1's `steer_block_reason` (`swarmhub/live.py`) that the job document answers, in v1's order and
/// wording; the last check, a read of the live transcript, stays with the route. `limit` is the steering cap in force
/// ([`crate::config::steer_limit`]: v1's 10 unless `SteerLimit` lets the configuration set it).
fn steer_block_on_document(job: &Map<String, Value>, limit: usize) -> Option<String> {
    const STEERABLE: [&str; 4] = ["implement", "plan", "review", "answer"];
    if job.get("status").and_then(Value::as_str) != Some("running") {
        return Some("The agent is not running".into());
    }
    let stage = job.get("stage").and_then(Value::as_str).unwrap_or("");
    if !STEERABLE.contains(&stage) || !job.get("harness").is_some_and(truthy) {
        return Some("Trusted command stages cannot be steered".into());
    }
    if job.get("evidence_only").is_some_and(truthy) {
        return Some("Context-only answers cannot be steered".into());
    }
    let live = job
        .get("steering")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| matches!(s.get("status").and_then(Value::as_str), Some("pending" | "applied")))
        .count();
    if live >= limit {
        return Some(crate::config::steer_limit_reason(limit));
    }
    None
}

/// v1 `live.steer` (`swarmhub/live.py:169-196`): appends to the running step's `steering`, writes the owner's
/// message and emits `job.steer`; idempotent on `idempotency_key`.
///
/// v1's block reason (`steer_block_reason`) ends with a read of the live transcript, which a `View` does not offer,
/// so the route makes that check before it submits this command; the checks the job document answers are made
/// again here (see [`steer_block_on_document`]). The owner's bubble in the transcript leaves
/// as one [`Outbound::Service`] item for [`TRANSCRIPT_SERVICE`]. The reply is `{"steer": <the item as the owner
/// sees it>}`.
pub fn steer(ctx: &mut Ctx<'_>, job_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let bad = |m: &str| Err(Rejection::BadRequest(m.to_string()));
    let steering_text = match body.get("text") {
        Some(Value::String(t)) if (1..=8000).contains(&t.trim().chars().count()) => t.trim().to_string(),
        _ => return bad("Steering text must contain 1\u{2013}8000 characters"),
    };
    let mode = match body.get("mode") {
        None => "queue".to_string(),
        Some(Value::String(m)) if m == "queue" || m == "interrupt" => m.clone(),
        Some(_) => return bad("Steering mode must be queue or interrupt"),
    };
    let key = match body.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(k)) if (1..=160).contains(&k.chars().count()) => Some(k.clone()),
        Some(_) => return bad("Invalid idempotency_key"),
    };
    let step = ctx.view.step(job_id).ok_or(Rejection::NotFound)?;
    let mut job = dict(&step);
    let public = |item: &Map<String, Value>| {
        let picked: Map<String, Value> = [
            "id",
            "text",
            "mode",
            "status",
            "created_at",
            "applied_at",
            "reason",
            "attachments",
        ]
        .iter()
        .filter_map(|k| item.get(*k).map(|v| ((*k).to_string(), v.clone())))
        .collect();
        Value::Object(picked)
    };
    if let Some(key) = &key
        && let Some(prior) = job
            .get("steering")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .find(|s| s.get("key").and_then(Value::as_str) == Some(key.as_str()))
    {
        return Ok(Decision::reply(Reply::V1(Value::Object(obj([(
            "steer",
            public(prior),
        )])))));
    }
    // v1 checks the block reason inside its lock. The route checked it on a snapshot, so the parts that the job
    // document answers are checked again here, against the state this decision commits on: a job that finished
    // meanwhile, or a concurrent steer that reached the limit, is refused instead of left pending for good.
    let limit = crate::config::steer_limit(ctx.flags, ctx.config);
    if let Some(reason) = steer_block_on_document(&job, limit) {
        return Err(Rejection::Conflict(reason));
    }
    // The steer's files: the card's own, at most four (`board::card::steer_attachments`); none keeps today's shapes.
    let files = crate::board::card::steer_attachments(ctx.view, &job, body.get("attachments"))?;
    let with_files = |mut map: Map<String, Value>| {
        if !files.is_empty() {
            map.insert("attachments".into(), Value::Array(files.clone()));
        }
        map
    };
    let now = ctx.now;
    let steer_id = kordlet_types::new_id("steer", now, ctx.entropy);
    let message_id = kordlet_types::new_id("msg", now, ctx.entropy);
    let created = v1_now(now);
    let item = with_files(obj([
        ("id", Value::from(steer_id.as_str())),
        ("text", Value::from(steering_text.as_str())),
        ("mode", Value::from(mode.as_str())),
        ("status", Value::from("pending")),
        ("created_at", Value::from(created.as_str())),
        ("key", key.map_or(Value::Null, Value::from)),
    ]));
    let mut steering = match job.remove("steering") {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    };
    steering.push(Value::Object(item.clone()));
    job.insert("steering".into(), Value::Array(steering));
    let run_id = step.run_id().to_string();
    let mut work = Work::new(ctx);
    work.put::<Step>(step.id(), &job);
    work.events.push(crate::view::fields_set(
        crate::entities::message::KIND,
        &message_id,
        with_files(obj([
            ("id", Value::from(message_id.as_str())),
            ("run_id", Value::from(run_id.as_str())),
            ("role", Value::from("user")),
            ("text", Value::from(steering_text.as_str())),
            ("created_at", Value::from(created.as_str())),
            ("kind", Value::from("steer")),
            ("job_id", Value::from(job_id)),
            ("steer_id", Value::from(steer_id.as_str())),
            ("mode", Value::from(mode.as_str())),
        ])),
        vec![],
    ));
    work.event(
        "job.steer",
        obj([
            ("job_id", Value::from(job_id)),
            ("steer_id", Value::from(steer_id.as_str())),
            ("mode", Value::from(mode.as_str())),
        ]),
        Some(&run_id),
    );
    let outbox = vec![Outbound::Service {
        service: TRANSCRIPT_SERVICE.to_string(),
        payload: Value::Object(obj([
            ("op", Value::from("upsert")),
            ("job_id", Value::from(job_id)),
            ("run_id", Value::from(run_id.as_str())),
            (
                "entries",
                Value::Array(vec![Value::Object(with_files(obj([
                    ("id", Value::from(format!("steer-{steer_id}"))),
                    ("kind", Value::from("user")),
                    ("ts", float(v1_time(now))),
                    ("text", Value::from(steering_text.as_str())),
                    ("steer_id", Value::from(steer_id.as_str())),
                    ("status", Value::from("pending")),
                    ("mode", Value::from(mode.as_str())),
                    ("updated_at", Value::from(created.as_str())),
                ])))]),
            ),
        ])),
    }];
    let mut decision = Decision::events(work.events);
    decision.outbox = outbox;
    decision.reply = Reply::V1(Value::Object(obj([("steer", public(&item))])));
    Ok(decision)
}

// ---------------------------------------------------------------------------------------------------------------
// Test support shared by the worker-protocol modules
// ---------------------------------------------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod testing {
    use std::cell::RefCell;

    use kordlet_types::{Entropy, Flags, LeaseState, NewEvent, TsUs};
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::engine::{Ctx, Decision, Rejection};
    use crate::entities::run::Run;
    use crate::entities::step::Step;
    use crate::entities::worker::Worker;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::{MemView, fields_set};

    /// 2023-11-14T22:13:20Z.
    pub const T0: i64 = 1_700_000_000_000_000;

    pub struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    /// Seeded test entropy: a counter, so tokens and ids are reproducible.
    pub struct Counter(pub u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    /// A view, a configuration and a manual clock.
    pub struct World {
        pub view: MemView,
        pub config: Config,
        pub flags: Flags,
        pub entropy: Counter,
        pub now: TsUs,
    }

    impl World {
        pub fn new() -> World {
            World {
                view: MemView::new(),
                config: Config::from_v1(&json!({"projects": {"demo": {"max_attempts": 2}}})),
                flags: Flags::none(),
                entropy: Counter(0),
                now: TsUs(T0),
            }
        }

        pub fn ctx(&mut self) -> Ctx<'_> {
            Ctx {
                view: &self.view,
                now: self.now,
                config: &self.config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            }
        }

        /// Advances the manual clock.
        pub fn advance(&mut self, seconds: f64) {
            self.now = TsUs(self.now.0 + (seconds * 1e6) as i64);
        }

        /// Commits a decision as the writer does: events folded, lease and liveness rows written.
        pub fn commit(&mut self, decision: &Decision) {
            self.view.apply_events(&decision.events);
            for op in &decision.leases {
                match op {
                    LeaseOp::Put(lease) => {
                        self.view.leases.insert(lease.step.clone(), lease.clone());
                    }
                    LeaseOp::Renew {
                        step,
                        attempt,
                        lease_until_us,
                        last_beat_us,
                    } => {
                        if let Some(lease) = self.view.leases.get_mut(step)
                            && lease.attempt == *attempt
                        {
                            lease.lease_until_us = *lease_until_us;
                            lease.last_beat_us = *last_beat_us;
                        }
                    }
                    LeaseOp::Drop { step, attempt } => {
                        if self.view.leases.get(step).is_some_and(|l| l.attempt == *attempt) {
                            self.view.leases.remove(step);
                        }
                    }
                    LeaseOp::Seen { worker, at, .. } => {
                        self.view.seen.insert(worker.clone(), *at);
                    }
                }
            }
        }

        pub fn put_run(&mut self, doc: Value) {
            self.view.put(&Run::from_v1(&doc).unwrap());
        }

        pub fn put_step(&mut self, doc: Value) {
            self.view.put(&Step::from_v1(&doc).unwrap());
        }

        pub fn put_worker(&mut self, id: &str) {
            let doc = json!({"id": id, "machine": "host-a", "harnesses": ["codex", "claude"], "projects": ["demo"],
                "capacity": 1, "registered_at": "2023-11-14T22:00:00+00:00"});
            self.view.put(&Worker::from_v1(&doc).unwrap());
            self.view.seen.insert(id.to_string(), self.now);
        }

        /// A running step held by `worker` with `token` until `now + 90 s`.
        pub fn running(&mut self, id: &str, worker: &str, token: &str) {
            let until = self.now.0 + 90_000_000;
            self.put_step(
                json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "implement",
                "status": "running", "attempt": 1, "max_attempts": 2, "worker_id": worker, "lease_token": null,
                "lease_token_sha256": hex::encode(token_sha256(token)), "lease_until": until as f64 / 1e6,
                "started_at": "2023-11-14T22:10:00+00:00", "depends_on": [], "result": {}, "harness": "codex"}),
            );
            self.view.leases.insert(
                id.to_string(),
                LeaseState {
                    step: id.to_string(),
                    attempt: 1,
                    token_hash: token_sha256(token).to_vec(),
                    lease_until_us: until as u64,
                    last_beat_us: self.now.0 as u64,
                },
            );
        }

        /// A running run of project `demo`.
        pub fn run_1(&mut self) {
            self.put_run(
                json!({"id": "run-1", "project": "demo", "status": "implementing", "cycle": 0,
                "created_at": "2023-11-14T22:00:00+00:00", "summary": "s"}),
            );
        }
    }

    pub fn body(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// The v1 kinds of a decision's events, field changes as `<kind>.fields_set`.
    pub fn kinds(decision: &Decision) -> Vec<String> {
        decision
            .events
            .iter()
            .map(|e| e.event.kind_name().to_string())
            .collect()
    }

    fn mark(name: &str) -> Vec<NewEvent> {
        vec![crate::entities::settings::put(&format!("fake:{name}"), json!(true))]
    }

    /// Seams with simple, observable behaviour. Every call is logged.
    #[derive(Default)]
    pub struct Fake {
        pub calls: RefCell<Vec<String>>,
        /// `recover_failure` handles the failure.
        pub recovers: bool,
        /// `workspace` refuses every step.
        pub refuse_workspace: bool,
        /// `check_evidence` refuses.
        pub bad_evidence: Option<Invalid>,
        /// `brainstorm_validate` refuses.
        pub brainstorm_invalid: Option<BrainstormInvalid>,
        /// `ci_handle_failure` refuses.
        pub ci_refuses: bool,
        /// `publication_authority` refuses.
        pub authority_refuses: bool,
        /// More events a handled `recover_failure` writes, each time.
        pub recover_writes: Vec<NewEvent>,
        /// The model and effort `effective_profile` adds to every profile.
        pub profile: Option<Value>,
    }

    impl Fake {
        pub fn log(&self, call: &str) {
            self.calls.borrow_mut().push(call.to_string());
        }
        pub fn called(&self, prefix: &str) -> bool {
            self.calls.borrow().iter().any(|c| c.starts_with(prefix))
        }
    }

    impl Seams for Fake {
        fn eligible(&self, view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> Eligibility {
            let fresh = view
                .worker_seen(worker.id())
                .is_some_and(|at| now.0 - at.0 <= config.fresh_seconds * 1_000_000);
            let harness = step.harness.as_deref();
            let serves = harness.is_none_or(|h| worker.harnesses.get().is_some_and(|hs| hs.iter().any(|x| x == h)));
            let busy = view
                .running_steps()
                .iter()
                .any(|s| s.worker_id.as_deref() == Some(worker.id()));
            if fresh && serves && !busy {
                Eligibility::Eligible { preferred: true }
            } else {
                Eligibility::Ineligible { reason: "fake".into() }
            }
        }
        fn workspace(&self, _: &dyn View, _: &Config, step: &Step) -> WorkspaceDecision {
            self.log(&format!("workspace:{}", step.id()));
            if self.refuse_workspace {
                WorkspaceDecision::Refused("Recovery source differs from its original dispatch".into())
            } else {
                WorkspaceDecision::Ready(json!({"base_commit": null, "bundles": [], "expected_commit": null}))
            }
        }
        fn fallback_harness(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Vec<NewEvent> {
            self.log(&format!("fallback:{}", step.id()));
            Vec::new()
        }
        fn take_free_harness(&self, _: &mut Ctx<'_>, _: &Run, step: &Step, _: &Worker) -> Vec<NewEvent> {
            self.log(&format!("take_free:{}", step.id()));
            Vec::new()
        }
        fn publication_authority(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Run,
            _: &Step,
            available: bool,
            _: TsUs,
        ) -> Result<Value, Rejection> {
            self.log(&format!("authority:{available}"));
            if self.authority_refuses {
                Err(Rejection::BadRequest("changed".into()))
            } else {
                Ok(json!({"repo": "acme/demo"}))
            }
        }
        fn publication_validate(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Run,
            _: &Step,
            _: &Map<String, Value>,
            _: TsUs,
        ) -> Result<Value, Rejection> {
            self.log("publication_validate");
            Ok(Value::Null)
        }
        fn publication_wait(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Result<Decision, Rejection> {
            self.log(&format!("publication_wait:{}", step.id()));
            Ok(Decision::events(mark("wait")))
        }
        fn publication_stop(&self, _: &mut Ctx<'_>, _: &Run, step: &Step, summary: &str) -> Vec<NewEvent> {
            self.log(&format!("publication_stop:{}:{summary}", step.id()));
            mark("stop")
        }
        fn check_evidence(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Step,
            _: &Map<String, Value>,
            _: TsUs,
        ) -> Result<(), Invalid> {
            self.log("check_evidence");
            self.bad_evidence.clone().map_or(Ok(()), Err)
        }
        fn validate_git(&self, _: &dyn View, _: &Config, _: &Step, _: &Map<String, Value>) -> Result<(), Invalid> {
            self.log("validate_git");
            Ok(())
        }
        fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
            let summary = result.get("summary").and_then(Value::as_str).unwrap_or_default();
            serde_json::from_str::<Value>(summary)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .ok_or_else(|| Rejection::BadRequest("Expected a JSON object from the agent".into()))
        }
        fn validate_plan(&self, plan: &Map<String, Value>, _: &[String]) -> Result<(), Rejection> {
            match plan.get("tasks").and_then(Value::as_array) {
                Some(tasks) if !tasks.is_empty() && tasks.len() <= 12 => Ok(()),
                _ => Err(Rejection::BadRequest(
                    "Planner must return between 1 and 12 tasks".into(),
                )),
            }
        }
        fn advance(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Vec<NewEvent> {
            self.log(&format!("advance:{}", step.id()));
            mark(&format!("advance:{}", step.id()))
        }
        fn on_failure(&self, ctx: &mut Ctx<'_>, run: &Run, step: &Step) -> Vec<NewEvent> {
            self.log(&format!("on_failure:{}", step.id()));
            if step.stage() == "brainstorm" {
                return self.retry_step(ctx, run, step, "failure");
            }
            mark(&format!("failure:{}", step.id()))
        }
        fn retry_step(&self, _: &mut Ctx<'_>, _: &Run, step: &Step, reason: &str) -> Vec<NewEvent> {
            self.log(&format!("retry:{}:{reason}", step.id()));
            vec![fields_set(
                crate::entities::step::KIND,
                step.id(),
                body(json!({"status": "queued", "worker_id": null, "lease_until": null})),
                vec![],
            )]
        }
        fn finish_run(
            &self,
            _: &mut Ctx<'_>,
            run: &Run,
            status: RunStatus,
            summary: &str,
            cause: Option<BlockCause>,
        ) -> Vec<NewEvent> {
            self.log(&format!("finish:{}:{:?}", status.as_str(), cause));
            vec![fields_set(
                crate::entities::run::KIND,
                run.id(),
                body(json!({"status": status.as_str(), "summary": summary})),
                vec![],
            )]
        }
        fn recover_failure(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Option<Vec<NewEvent>> {
            self.log(&format!("recover_failure:{}", step.id()));
            self.recovers.then(|| {
                let mut events = mark("recovered");
                events.extend(self.recover_writes.iter().cloned());
                events
            })
        }
        fn refresh_recovery_queue(&self, _: &mut Ctx<'_>) -> Vec<NewEvent> {
            self.log("refresh_queue");
            Vec::new()
        }
        fn recovery_succeeded(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Vec<NewEvent> {
            self.log(&format!("recovery_succeeded:{}", step.id()));
            Vec::new()
        }
        fn ci_validate_failure(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Run,
            _: &Step,
            _: &Map<String, Value>,
            _: TsUs,
        ) -> Result<(), Invalid> {
            self.log("ci_validate");
            Ok(())
        }
        fn ci_validate_destination(
            &self,
            _: &dyn View,
            _: &Config,
            _: &Run,
            _: &Step,
            _: &Map<String, Value>,
            _: TsUs,
        ) -> Result<(), Invalid> {
            self.log("ci_validate_destination");
            Ok(())
        }
        fn ci_handle_failure(&self, _: &mut Ctx<'_>, _: &Run, _: &Step) -> Result<Vec<NewEvent>, Rejection> {
            self.log("ci_handle_failure");
            if self.ci_refuses {
                Err(Rejection::BadRequest("no checkpoint".into()))
            } else {
                Ok(mark("ci_repair"))
            }
        }
        fn ci_handle_destination_moved(&self, _: &mut Ctx<'_>, _: &Run, _: &Step) -> Result<Vec<NewEvent>, Rejection> {
            self.log("ci_destination_moved");
            Ok(mark("destination"))
        }
        fn ci_tick(&self, _: &mut Ctx<'_>) -> Vec<NewEvent> {
            self.log("ci_tick");
            Vec::new()
        }
        fn deploy_failed(&self, _: &mut Ctx<'_>, _: &Run, step: &Step, lost: bool) -> Vec<NewEvent> {
            self.log(&format!("deploy_failed:{}:{lost}", step.id()));
            mark("deploy_failed")
        }
        fn environment_settings(&self, _: &Value, environment: &str) -> Result<Map<String, Value>, Rejection> {
            Ok(body(
                json!({"deploy_commands": [["deploy", environment]], "health_url": "https://example.com/health",
                "health_commit_field": "commit", "auto_deploy": false}),
            ))
        }
        fn brainstorm_failure(&self, _: &mut Ctx<'_>, _: &Run, step: &Step) -> Vec<NewEvent> {
            self.log(&format!("brainstorm_failure:{}", step.id()));
            mark("brainstorm_failure")
        }
        fn brainstorm_validate(&self, _: &dyn View, _: &Run, _: &Map<String, Value>) -> Result<(), BrainstormInvalid> {
            self.brainstorm_invalid.clone().map_or(Ok(()), Err)
        }
        fn answer_message(
            &self,
            _: &mut Ctx<'_>,
            _: &Run,
            step: &Step,
            text: &str,
            status: &str,
            source: &str,
        ) -> Vec<NewEvent> {
            self.log(&format!("answer:{}:{status}:{source}:{text}", step.id()));
            mark(&format!("answer:{}", step.id()))
        }
        fn settle_unavailable_answers(&self, _: &mut Ctx<'_>) -> Vec<NewEvent> {
            self.log("settle_unavailable");
            Vec::new()
        }
        fn save_accounts(
            &self,
            _: &mut Ctx<'_>,
            worker_id: &str,
            observations: &Value,
        ) -> Result<Vec<NewEvent>, Rejection> {
            if !observations.is_array() {
                return Err(Rejection::BadRequest("Invalid account observations".into()));
            }
            Ok(vec![crate::entities::settings::put(
                &format!("accounts:{worker_id}"),
                observations.clone(),
            )])
        }
        fn effective_profile(&self, _: &dyn View, _: &Config, _: &str, harness: &str) -> Result<Value, Rejection> {
            let mut profile = json!({"harness": harness, "permission_mode": "default"});
            if let (Some(Value::Object(extra)), Value::Object(map)) = (&self.profile, &mut profile) {
                map.extend(extra.clone());
            }
            Ok(profile)
        }
        fn validate_profile(&self, harness: &str, profile: &Value) -> Result<Value, Rejection> {
            if profile.get("model").is_some_and(|m| m == "bad") {
                return Err(Rejection::BadRequest(format!("Invalid {harness} model")));
            }
            Ok(profile.clone())
        }
        fn recorded_context(&self, _: &dyn View, steps: &[Step]) -> Value {
            Value::Array(steps.iter().map(|s| json!({"id": s.id()})).collect())
        }
        fn redact_message(&self, text: &str) -> String {
            text.to_string()
        }
        fn release_version(&self, _: &Config) -> Value {
            json!("release-1")
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::testing::*;
    use super::*;

    #[test]
    fn v1_timestamps_match_python_isoformat() {
        assert_eq!(v1_now(TsUs(T0)), "2023-11-14T22:13:20+00:00");
        assert_eq!(v1_now(TsUs(T0 + 5)), "2023-11-14T22:13:20.000005+00:00");
        assert_eq!(v1_time(TsUs(T0 + 500_000)), 1_700_000_000.5);
        assert_eq!(seconds_since(TsUs(T0), "2023-11-14T22:13:10Z"), Some(10.0));
        assert_eq!(
            seconds_since(TsUs(T0), "2023-11-14T22:13:10"),
            None,
            "naive times raise in v1"
        );
    }

    #[test]
    fn python_json_dumps_is_reproduced() {
        let value =
            json!({"b": [1, 2.5, null, true], "a": "é\"\\\n\u{7f}😀", "c": {"x": 1e16, "y": 1e-5, "z": 0.0001}});
        assert_eq!(
            py_dumps(&value),
            r#"{"a": "@u00e9\"\\\n@u007f@ud83d@ude00", "b": [1, 2.5, null, true], "c": {"x": 1e+16, "y": 1e-05, "z": 0.0001}}"#.replace('@', "\\")
        );
        assert_eq!(py_dumps_len_unicode(&json!(["é"])), 5);
        for (f, text) in [
            (1.0, "1.0"),
            (100000000000000.0, "100000000000000.0"),
            (1234.5678, "1234.5678"),
            (-0.5, "-0.5"),
            (1.5e-7, "1.5e-07"),
            (1.7e300, "1.7e+300"),
            (1_700_000_090.25, "1700000090.25"),
        ] {
            assert_eq!(py_float(f), text);
        }
    }

    #[test]
    fn python_str_and_round_are_reproduced() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!("x")), "x");
        assert_eq!(py_str(&json!({"a": [1, "it's"]})), r#"{'a': [1, "it's"]}"#);
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(3.5), 4);
        assert_eq!(py_round(-2.5), -2);
        assert_eq!(py_round(2.6), 3);
    }

    #[test]
    fn redaction_follows_v1_config_redact() {
        let value = json!({"api_key": "plain", "apiXkey": "plain", "my_token": "t", "nested": {"Password": "p", "n": 5},
            "note": "use Bearer abc.def-123 and sk-abcdefghijklmnop or xsk-abcdefghijklmnop",
            "token_count": 5});
        let red = redact_v1(&value);
        assert_eq!(red["api_key"], "[redacted]");
        assert_eq!(red["apiXkey"], "[redacted]");
        assert_eq!(red["my_token"], "[redacted]");
        assert_eq!(red["nested"]["Password"], "[redacted]");
        assert_eq!(red["nested"]["n"], 5);
        assert_eq!(red["token_count"], 5, "only strings are replaced");
        assert_eq!(
            red["note"],
            "use Bearer [redacted] and [redacted] or xsk-abcdefghijklmnop"
        );
        assert_eq!(redact_text("sk-short"), "sk-short");
        assert_eq!(redact_text(&"x".repeat(13_000)).len(), 12_000);
        let long: Map<String, Value> = (0..150).map(|i| (format!("k{i:03}"), json!(i))).collect();
        assert_eq!(redact_v1(&Value::Object(long)).as_object().map(Map::len), Some(100));
    }

    #[test]
    fn tokens_are_urlsafe_and_43_characters() {
        let mut entropy = Counter(0);
        let token = new_token(&mut entropy);
        assert_eq!(token.len(), 43);
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(token_hex16(&mut entropy).len(), 32);
        assert_eq!(identifier(Some(&json!("worker-1")), "worker id"), Ok("worker-1"));
        assert_eq!(
            identifier(Some(&json!("-x")), "worker id"),
            Err(Rejection::BadRequest("Invalid worker id".into()))
        );
        assert!(identifier(Some(&json!(5)), "machine").is_err());
        assert!(valid_session_id(Some(&json!("sess:1"))));
        assert!(!valid_session_id(Some(&json!(":x"))));
    }

    fn world() -> World {
        let mut w = World::new();
        w.run_1();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        w.running("job-1", "worker-1", "tok-1");
        w
    }

    #[test]
    fn the_lease_check_answers_as_v1() {
        let w = world();
        let now = w.now;
        assert!(check(&w.view, "worker-1", "job-1", "tok-1", now, false).is_ok());
        let foreign = Err(Rejection::Forbidden("Job lease does not belong to worker".into()));
        assert_eq!(check(&w.view, "worker-2", "job-1", "tok-1", now, false), foreign);
        assert_eq!(check(&w.view, "worker-1", "job-1", "tok-2", now, false), foreign);
        assert_eq!(check(&w.view, "worker-1", "job-x", "tok-1", now, false), foreign);
        let expired = check(&w.view, "worker-1", "job-1", "tok-1", TsUs(now.0 + 90_000_000), false);
        assert_eq!(
            expired,
            Err(Rejection::Conflict(
                "Job lease expired; former ownership cannot be renewed or completed".into()
            ))
        );
        assert_eq!(
            check_body(
                &w.view,
                "worker-1",
                &body(json!({"job_id": "job-1", "lease_token": 7})),
                now,
                false
            ),
            foreign
        );
    }

    #[test]
    fn a_cancelled_step_passes_only_with_allow_cancelled_and_by_the_document_hash() {
        let mut w = world();
        w.view.leases.clear();
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "status": "cancelled", "worker_id": "worker-1",
            "attempt": 1, "lease_token_sha256": hex::encode(token_sha256("tok-1"))}),
        );
        let now = w.now;
        assert!(check(&w.view, "worker-1", "job-1", "tok-1", now, true).is_ok());
        assert_eq!(
            check(&w.view, "worker-1", "job-1", "tok-1", now, false),
            Err(Rejection::Conflict(
                "Job is no longer running; inspect its recorded outcome".into()
            ))
        );
        assert!(check(&w.view, "worker-1", "job-1", "nope", now, true).is_err());
    }

    #[test]
    fn a_legacy_heartbeat_keeps_computer_use_and_delivers_only_a_pending_owner_request() {
        let mut w = world();
        let now_s = w.now.0 / 1_000_000;
        w.view.put_setting(
            crate::command::system::COMPUTER_USE_CHECK_REQUESTS,
            json!({"worker-1": {"rev": 2, "at": w.now.0}}),
        );
        let b = body(
            json!({"computer_use": {"codex": {"level": "browser", "verified_at": now_s,
            "checked_at": now_s, "reason": null}}, "computer_use_check": 1}),
        );
        let decision = heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["computer_use_check"], 2);
        w.commit(&decision);
        assert_eq!(
            dict(&w.view.worker("worker-1").unwrap())["computer_use"]["codex"]["level"],
            "browser"
        );
        let ack = body(json!({"computer_use_check": 2, "update": {"status": "current"}}));
        let decision = heartbeat_with(&mut w.ctx(), "worker-1", &ack, &Fake::default()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert!(reply.get("computer_use_check").is_none());
        w.commit(&decision);
        let doc = dict(&w.view.worker("worker-1").unwrap());
        assert_eq!(doc["computer_use_handled"], 2);
        assert_eq!(
            doc["computer_use"]["codex"]["level"], "browser",
            "an update keeps the report"
        );
    }

    #[test]
    fn a_renewal_appends_no_event_and_moves_the_deadline() {
        let mut w = world();
        w.advance(60.0);
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1"}));
        let decision = heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()).unwrap();
        assert!(decision.events.is_empty(), "{decision:?}");
        let until = w.now.0 + 90_000_000;
        assert!(decision.leases.contains(&LeaseOp::Renew {
            step: "job-1".into(),
            attempt: 1,
            lease_until_us: until as u64,
            last_beat_us: w.now.0 as u64
        }));
        assert!(matches!(decision.leases[0], LeaseOp::Seen { .. }));
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["release"], "release-1");
        assert_eq!(reply["cancelled"], false);
        assert_eq!(reply["lease_until"], json!(until as f64 / 1e6));
        assert_eq!(reply["steer"], json!([]));
        w.commit(&decision);
        // 89 s after the renewal the old deadline would have passed, the new one has not.
        w.advance(89.0);
        assert!(check(&w.view, "worker-1", "job-1", "tok-1", w.now, false).is_ok());
    }

    #[test]
    fn a_heartbeat_reports_cancellation_and_pending_steering() {
        let mut w = world();
        let mut step = w.view.step("job-1").unwrap();
        step.steering.set(vec![
            json!({"id": "s1", "text": "go", "mode": "steer", "created_at": "t", "status": "pending"}),
            json!({"id": "s2", "text": "old", "mode": "steer", "created_at": "t", "status": "applied"}),
        ]);
        w.view.put(&step);
        let b = body(
            json!({"job_id": "job-1", "lease_token": "tok-1", "update": {"status": "ready", "x": 1, "version": 7}}),
        );
        let decision = heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(
            reply["steer"],
            json!([{"id": "s1", "text": "go", "mode": "steer", "created_at": "t"}])
        );
        w.commit(&decision);
        assert_eq!(
            w.view.worker("worker-1").and_then(|wk| wk.update.get().cloned()),
            Some(body(json!({"status": "ready", "version": "7"})))
        );
        w.put_step(
            json!({"id": "job-1", "run_id": "run-1", "status": "cancelled", "worker_id": "worker-1",
            "attempt": 1, "lease_token_sha256": hex::encode(token_sha256("tok-1"))}),
        );
        let decision = heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()).unwrap();
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["cancelled"], true);
        assert!(reply.get("lease_until").is_none());
        assert!(!decision.leases.iter().any(|l| matches!(l, LeaseOp::Renew { .. })));
    }

    #[test]
    fn heartbeats_refuse_unknown_workers_and_stale_leases() {
        let mut w = world();
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1"}));
        assert_eq!(
            heartbeat_with(&mut w.ctx(), "worker-9", &b, &Fake::default()),
            Err(Rejection::BadRequest("Register worker first".into()))
        );
        w.advance(91.0);
        assert!(matches!(
            heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()),
            Err(Rejection::Conflict(_))
        ));
        let bad = body(json!({"accounts": {"not": "a list"}}));
        assert!(heartbeat_with(&mut w.ctx(), "worker-1", &bad, &Fake::default()).is_err());
    }

    #[test]
    fn github_observations_are_scoped_to_the_workers_projects() {
        let mut w = world();
        w.config = Config::from_v1(&json!({"projects": {"demo": {"github_repo": "acme/demo"}}}));
        let observed = "2023-11-14T22:13:00+00:00";
        let good = json!({"demo": {"repo": "acme/demo", "default_branch": "main", "observed_at": observed,
            "branches": [{"name": "main", "protected": true}]}});
        let events = save_github(&mut w.ctx(), "worker-1", &good).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stream, "settings:github:demo");
        let outside = json!({"other": {"repo": "acme/demo"}});
        assert!(matches!(
            save_github(&mut w.ctx(), "worker-1", &outside),
            Err(Rejection::Forbidden(_))
        ));
        let wrong_repo = json!({"demo": {"repo": "acme/other"}});
        assert!(matches!(
            save_github(&mut w.ctx(), "worker-1", &wrong_repo),
            Err(Rejection::Forbidden(_))
        ));
        let stale = json!({"demo": {"repo": "acme/demo", "default_branch": "main", "observed_at": "2023-11-14T20:00:00+00:00", "branches": []}});
        assert_eq!(
            save_github(&mut w.ctx(), "worker-1", &stale),
            Err(Rejection::BadRequest("Invalid GitHub observation time".into()))
        );
        let bad_branch = json!({"demo": {"repo": "acme/demo", "default_branch": "main", "observed_at": observed,
            "branches": [{"name": "a\u{1}", "protected": true}]}});
        assert_eq!(
            save_github(&mut w.ctx(), "worker-1", &bad_branch),
            Err(Rejection::BadRequest("Invalid branch".into()))
        );
        // v1 reads an absent `github_repo` as `None`, equal to an observation's `"repo": null`.
        w.config = Config::from_v1(&json!({"projects": {"demo": {}}}));
        let unset = json!({"demo": {"repo": null, "default_branch": "main", "observed_at": observed, "branches": []}});
        assert_eq!(save_github(&mut w.ctx(), "worker-1", &unset).map(|e| e.len()), Ok(1));
    }

    #[test]
    fn worker_events_are_redacted_and_record_the_session() {
        let mut w = world();
        let b = body(
            json!({"job_id": "job-1", "lease_token": "tok-1", "kind": "session.started",
            "data": {"session_id": "sess-1", "api_key": "secret-value"}}),
        );
        let decision = worker_event(&mut w.ctx(), "worker-1", &b).unwrap();
        assert_eq!(
            kinds(&decision),
            ["worker.session.started", "step.fields_set", "run.fields_set"]
        );
        let payload = decision.events[0].event.payload();
        assert!(!payload.to_string().contains("secret-value"));
        w.commit(&decision);
        assert_eq!(
            w.view
                .step("job-1")
                .and_then(|s| s.session_id.get().cloned())
                .as_deref(),
            Some("sess-1")
        );
        let metrics = w.view.run("run-1").and_then(|r| r.metrics.get().cloned()).unwrap();
        assert_eq!(metrics["first_session_latency_ms"], json!(800_000));
        let odd = body(json!({"job_id": "job-1", "lease_token": "tok-1", "kind": "exploded"}));
        let decision = worker_event(&mut w.ctx(), "worker-1", &odd).unwrap();
        assert_eq!(kinds(&decision), ["worker.progress"]);
        let big = body(json!({"job_id": "job-1", "lease_token": "tok-1", "data": {"x": "y".repeat(12_000)}}));
        assert_eq!(
            worker_event(&mut w.ctx(), "worker-1", &big),
            Err(Rejection::BadRequest("Progress event too large".into()))
        );
    }

    #[test]
    fn steering_left_pending_is_settled_as_undelivered() {
        let mut job = body(json!({"steering": [{"status": "pending"}, {"status": "applied"}]}));
        settle_steering(&mut job);
        assert_eq!(job["steering"][0]["status"], "rejected");
        assert_eq!(job["steering"][1]["status"], "applied");
    }

    proptest! {
        // No sequence of renewals, waits and foreign tokens lets anyone but the holder renew, and nothing renews
        // after the deadline.
        #[test]
        fn only_the_holder_renews_and_only_before_the_deadline(
            steps in prop::collection::vec((0u8..3, 0u32..120), 1..20),
        ) {
            let mut w = world();
            let mut deadline = w.now.0 + 90_000_000;
            for (who, wait) in steps {
                w.advance(f64::from(wait));
                let (worker, token) = match who {
                    0 => ("worker-1", "tok-1"),
                    1 => ("worker-2", "tok-1"),
                    _ => ("worker-1", "tok-x"),
                };
                let b = body(json!({"job_id": "job-1", "lease_token": token}));
                let result = heartbeat_with(&mut w.ctx(), worker, &b, &Fake::default());
                let live = w.now.0 < deadline;
                match result {
                    Ok(decision) => {
                        prop_assert!(who == 0 && live);
                        prop_assert!(decision.events.is_empty());
                        w.commit(&decision);
                        deadline = w.now.0 + 90_000_000;
                    }
                    Err(_) => prop_assert!(who != 0 || !live),
                }
            }
        }
    }
    /// `adapters.redact` of each input, captured from v1 (`swarmhub/adapters.py:52-64`). Credential shapes are
    /// spelled as `{..}` placeholders ([`expand`]) so the source holds no key- or URL-shaped literal.
    const V1_REDACT: &str = r#"[
        ["Authorization: Bearer abc.def-ghi", "Authorization: Bearer [redacted]"],
        ["authorization = bearer   'quoted'", "authorization = bearer   'quoted'"],
        ["AUTHORİZATION:bearer x", "AUTHORİZATION:bearer [redacted]"],
        ["key {SK}abcdefghijklmnop and {SK}short", "key [redacted] and {SK}short"],
        ["{SK}abcdefghijkl-", "[redacted]-"],
        ["x{SK}abcdefghijklmnop", "x{SK}abcdefghijklmnop"],
        ["{SK}abcdefghijklmnoé", "{SK}abcdefghijklmnoé"],
        ["{TSL}ABCDEFGHIJKL_9 {TST}123456789012", "[redacted] [redacted]"],
        ["jwt {EYJ}hbGciOiJIUzI1.{EYJ}zdWIiOiIx.c2lnbmF0dXJl end", "jwt [redacted] end"],
        ["{EYJ}abc.def.ghi", "{EYJ}abc.def.ghi"],
        ["api_key=supersecret, other", "api_key=[redacted], other"],
        ["my-API-KEY: \"value123\" next", "my-API-KEY: \"[redacted]\" next"],
        ["password = 'hunter2'", "password = '[redacted]'"],
        ["db_password:", "db_password:"],
        ["access-token=tok next accessToken=x", "access-token=[redacted] next accessToken=[redacted]"],
        ["ſecret=abc", "ſecret=[redacted]"],
        ["apikey=1 api-key=2 apixkey=3", "apikey=[redacted] api-key=[redacted] apixkey=3"],
        ["https{CS}user:pass@host.example/path", "https{CS}[redacted]@host.example/path"],
        ["http{CS}user@host.example", "http{CS}user@host.example"],
        ["Bearer abcdefgh1234 and bearer short", "Bearer [redacted] and bearer short"],
        ["bearer\tabcdefghıjkl", "bearer\t[redacted]"],
        ["see https{CS}host.example/a?token=1&b=2 now", "see https{CS}host.example/a?[redacted] now"],
        ["https{CS}host.example/?", "https{CS}host.example/?[redacted]"],
        ["plain text with nothing", "plain text with nothing"],
        ["multiple: api_key=a password=b secret=c", "multiple: api_key=[redacted] password=[redacted] secret=[redacted]"],
        ["x='https{CS}u:p@h.example/p?q=1'", "x='https{CS}[redacted]@h.example/p?[redacted]'"]
    ]"#;

    /// `live.scrub` of each input, captured from v1 (`swarmhub/live.py:20-31`), spelled as [`V1_REDACT`].
    const V1_SCRUB: &str = r#"[
        ["Authorization: Bearer abc.def-ghi", "Authorization: [redacted] [redacted]"],
        ["authorization = bearer   'quoted'", "authorization = [redacted]   'quoted'"],
        ["AUTHORİZATION:bearer x", "AUTHORİZATION:[redacted] [redacted]"],
        ["key {SK}abcdefghijklmnop and {SK}short", "key [redacted] and {SK}short"],
        ["{SK}abcdefghijkl-", "[redacted]-"],
        ["x{SK}abcdefghijklmnop", "x{SK}abcdefghijklmnop"],
        ["{SK}abcdefghijklmnoé", "{SK}abcdefghijklmnoé"],
        ["{TSL}ABCDEFGHIJKL_9 {TST}123456789012", "[redacted] [redacted]"],
        ["jwt {EYJ}hbGciOiJIUzI1.{EYJ}zdWIiOiIx.c2lnbmF0dXJl end", "jwt [redacted] end"],
        ["{EYJ}abc.def.ghi", "{EYJ}abc.def.ghi"],
        ["api_key=supersecret, other", "api_key=[redacted], other"],
        ["my-API-KEY: \"value123\" next", "my-API-KEY: \"[redacted]\" next"],
        ["password = 'hunter2'", "password = '[redacted]'"],
        ["db_password:", "db_password:"],
        ["access-token=tok next accessToken=x", "access-token=[redacted] next accessToken=[redacted]"],
        ["ſecret=abc", "ſecret=[redacted]"],
        ["apikey=1 api-key=2 apixkey=3", "apikey=[redacted] api-key=[redacted] apixkey=3"],
        ["https{CS}user:pass@host.example/path", "https{CS}[redacted]@host.example/path"],
        ["http{CS}user@host.example", "http{CS}user@host.example"],
        ["Bearer abcdefgh1234 and bearer short", "Bearer [redacted] and bearer short"],
        ["bearer\tabcdefghıjkl", "bearer\t[redacted]"],
        ["see https{CS}host.example/a?token=1&b=2 now", "see https{CS}host.example/a?[redacted] now"],
        ["https{CS}host.example/?", "https{CS}host.example/?[redacted]"],
        ["plain text with nothing", "plain text with nothing"],
        ["multiple: api_key=a password=b secret=c", "multiple: api_key=[redacted] password=[redacted] secret=[redacted]"],
        ["x='https{CS}u:p@h.example/p?q=1'", "x='https{CS}[redacted]@h.example/p?[redacted]'"],
        ["token=abcdef12345 short token=abc", "token=[redacted] short token=abc"],
        ["Auth_header: \"abcdefgh\"", "Auth_header: \"[redacted]\""],
        ["my-credential=1234567", "my-credential=[redacted]"],
        ["private_key=ABCDEFGH privatekey: 12345678 private-Key=xxxxxx", "private_key=[redacted] privatekey: [redacted] private-Key=[redacted]"],
        ["{GHP}abcdefghijklmnopqrstuvwxyz0123 {GHP}short", "[redacted] {GHP}short"],
        ["{GHPAT}ABCDEFGHIJKLMNOPQRSTUV_xyz", "[redacted]"],
        ["{AKIA}ABCDEFGHIJKLMNOP {AKIA}ABCDEFGHIJKLMNOPQ", "[redacted] {AKIA}ABCDEFGHIJKLMNOPQ"],
        ["{XOXB}1234567890-abc {XOXB}123", "[redacted] {XOXB}123"],
        ["{GLPAT}abcdefghijklmnopqrst-", "[redacted]-"],
        ["-----BEGIN RSA {PK}-----\nMIIabc\n-----END RSA {PK}-----\nafter", "[redacted private key]\nafter"],
        ["-----BEGIN {PK}-----\nunterminated\n", "[redacted private key]\n"],
        ["-----BEGIN {PK}-----tail", "[redacted private key]"],
        ["authtoken = abcdefgh", "authtoken = [redacted]"],
        ["x_token=abcdefgh", "x_token=abcdefgh"]
    ]"#;

    /// The text a placeholder of [`V1_REDACT`] and [`V1_SCRUB`] stands for.
    fn expand(text: &str) -> String {
        const PLACEHOLDERS: [(&str, &str); 11] = [
            ("{CS}", "://"),
            ("{GHPAT}", "github_pat_"),
            ("{GHP}", "ghp_"),
            ("{TSL}", "ts_live_"),
            ("{TST}", "ts_test_"),
            ("{SK}", "sk-"),
            ("{AKIA}", "AKIA"),
            ("{XOXB}", "xoxb-"),
            ("{GLPAT}", "glpat-"),
            ("{EYJ}", "eyJ"),
            ("{PK}", "PRIVATE KEY"),
        ];
        PLACEHOLDERS
            .iter()
            .fold(text.to_string(), |acc, (from, to)| acc.replace(from, to))
    }

    fn pairs(table: &str) -> Vec<(String, String)> {
        let rows: Vec<(String, String)> = serde_json::from_str(table).expect("table");
        rows.into_iter().map(|(i, o)| (expand(&i), expand(&o))).collect()
    }

    #[test]
    fn adapters_redact_matches_v1_on_its_table() {
        for (input, expected) in pairs(V1_REDACT) {
            assert_eq!(adapters_redact(&input), expected, "input {input:?}");
        }
    }

    #[test]
    fn only_confined_phases_get_a_partition_grace_and_it_holds_the_attempt_disconnected() {
        assert!(confined("implement") && confined("test"));
        assert!(!confined("merge") && !confined("deploy"));
        let mut step = Step::from_v1(&json!({"id": "s1", "status": "running", "attempt": 1})).unwrap();
        assert_eq!(grace_us(&step), 0);
        step.ext.insert("partition_grace_s".into(), json!(1200));
        assert_eq!(grace_us(&step), 1_320_000_000);
        let mut view = crate::view::MemView::new();
        view.put(&step);
        view.leases.insert(
            "s1".into(),
            LeaseState {
                step: "s1".into(),
                attempt: 1,
                token_hash: vec![],
                lease_until_us: 1_000_000_000,
                last_beat_us: 0,
            },
        );
        assert_eq!(attempt_state(&view, &step, TsUs(999_000_000)), "running");
        assert_eq!(attempt_state(&view, &step, TsUs(2_000_000_000)), "disconnected");
        assert_eq!(attempt_state(&view, &step, TsUs(2_400_000_000)), "expired");
    }

    // `Slots`: each workspace-confined phase has its own suspension limit, an effect phase none; a step's suspension
    // holds past its partition grace and a report from the same token is still accepted within it.
    #[test]
    fn suspension_limits_follow_the_phase_and_hold_past_the_partition_grace() {
        assert_eq!(suspend_limit_s("implement"), 1_800);
        assert_eq!(suspend_limit_s("review"), 900);
        assert_eq!(suspend_limit_s("answer"), 300);
        assert_eq!((suspend_limit_s("merge"), suspend_limit_s("deploy")), (0, 0));
        let mut step = Step::from_v1(
            &json!({"id": "s1", "status": "running", "attempt": 1, "worker_id": "w1",
            "lease_token_sha256": hex::encode(token_sha256("tok"))}),
        )
        .unwrap();
        step.ext.insert("partition_grace_s".into(), json!(1200));
        step.ext.insert(SUSPEND_LIMIT_FIELD.into(), json!(1800));
        assert_eq!(suspend_us(&step), 1_920_000_000);
        let mut view = crate::view::MemView::new();
        view.put(&step);
        view.leases.insert(
            "s1".into(),
            LeaseState {
                step: "s1".into(),
                attempt: 1,
                token_hash: token_sha256("tok").to_vec(),
                lease_until_us: 1_000_000_000,
                last_beat_us: 0,
            },
        );
        assert_eq!(attempt_state(&view, &step, TsUs(2_000_000_000)), "disconnected");
        assert_eq!(attempt_state(&view, &step, TsUs(2_500_000_000)), "suspended");
        assert!(check(&view, "w1", "s1", "tok", TsUs(2_500_000_000), false).is_ok());
        assert_eq!(attempt_state(&view, &step, TsUs(3_000_000_000)), "expired");
        assert!(check(&view, "w1", "s1", "tok", TsUs(3_000_000_000), false).is_err());
    }

    #[test]
    fn live_scrub_matches_v1_on_its_table() {
        for (input, expected) in pairs(V1_SCRUB) {
            assert_eq!(scrub(&Value::from(input.as_str())), expected, "input {input:?}");
        }
        // `scrub(str(value))`: a non-string is rendered as Python's `str` first.
        assert_eq!(scrub(&json!(7)), "7");
        assert_eq!(scrub(&Value::Null), "None");
    }

    proptest! {
        #[test]
        fn redaction_never_panics_and_is_stable_on_clean_text(text in "[a-z :=_./-]{0,80}") {
            let _ = scrub(&Value::from(text.as_str()));
            if !text.contains(':') && !text.contains('=') && !text.contains("/") {
                prop_assert_eq!(adapters_redact(&text), text);
            }
        }
    }

    #[test]
    fn redact_v1_keeps_the_first_100_keys_in_key_order() {
        // v1 keeps the first 100 in insertion order; v2's objects are sorted, so it keeps the 100 smallest keys.
        // Results with more than 100 keys therefore hash differently from v1 (a flagged difference).
        let map: Map<String, Value> = (0..150).rev().map(|n| (format!("k{n:03}"), json!(n))).collect();
        let red = redact_v1(&Value::Object(map));
        let keys: Vec<&String> = red.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 100);
        assert_eq!(keys.first().map(|k| k.as_str()), Some("k000"));
        assert_eq!(keys.last().map(|k| k.as_str()), Some("k099"));
    }

    #[test]
    fn transcript_entries_are_cleaned_as_v1_cleans_them() {
        let raw = json!([{"id": "e1", "kind": "tool", "ts": 5, "text": "api_key=abc", "output": null, "turn": 150,
            "status": "ok", "exit_code": 2, "tool": {"name": "Bash", "title": null, "input": "password=x"},
            "files": [{"path": "a.rs"}, {"path": ""}, "x", {"path": "b", "change": null}],
            "items": [{"text": "do", "done": 1}, {"done": 0}], "usage": {"in": 3, "out": 1.5, "bad": "x", "b": true},
            "steer_id": "s".repeat(130), "mode": "interruptxxxxxxxxx", "session_id": "sess-1",
            "url": "https://example.com/a?b=1"}]);
        let cleaned = clean_entries(&raw, Some("worker-1"), TsUs(T0)).unwrap();
        // Captured from v1 `live.clean_entries` with the clock at T0.
        let expected = json!({"exit_code": 2, "files": [{"change": "update", "path": "a.rs"},
            {"change": "None", "path": "b"}], "id": "e1", "items": [{"done": true, "text": "do"},
            {"done": false, "text": null}], "kind": "tool", "mode": "interruptxxxxxxx", "session_id": "sess-1",
            "status": "ok", "steer_id": "s".repeat(120), "text": "api_key=[redacted]",
            "tool": {"input": "password=[redacted]", "name": "Bash"}, "ts": 5.0, "turn": 99,
            "updated_at": "2023-11-14T22:13:20+00:00", "url": "https://example.com/a?b=1",
            "usage": {"in": 3, "out": 1.5}, "worker_id": "worker-1"});
        assert_eq!(Value::Object(cleaned[0].clone()), expected);
        // A later entry with the same id replaces the earlier one in its place.
        let raw = json!([{"id": "e1", "kind": "tool"}, {"id": "e2", "kind": "message", "turn": -3,
            "url": "http://example.com", "session_id": "bad id"}, {"id": "e1", "kind": "message", "text": 7}]);
        let cleaned = clean_entries(&raw, Some("worker-1"), TsUs(T0)).unwrap();
        assert_eq!(cleaned.len(), 2);
        assert_eq!(cleaned[0]["kind"], "message");
        assert_eq!(cleaned[0]["text"], "7");
        assert_eq!(cleaned[0]["ts"], json!(1_700_000_000.0));
        assert_eq!(cleaned[1]["turn"], 0);
        assert!(cleaned[1].get("url").is_none() && cleaned[1].get("session_id").is_none());
        for (bad, text) in [
            (json!({}), "Transcript batches contain at most 200 entries"),
            (
                Value::Array(vec![json!({"id": "x", "kind": "message"}); 201]),
                "Transcript batches contain at most 200 entries",
            ),
            (json!(["x"]), "Transcript entries must be objects"),
            (
                json!([{"id": "bad id", "kind": "message"}]),
                "Transcript entry requires a valid id and kind",
            ),
            (
                json!([{"id": "x", "kind": "shout"}]),
                "Transcript entry requires a valid id and kind",
            ),
        ] {
            assert_eq!(
                clean_entries(&bad, None, TsUs(T0)),
                Err(Rejection::BadRequest(text.into()))
            );
        }
    }

    fn with_steering(w: &mut World) {
        let mut step = w.view.step("job-1").unwrap();
        step.ext.insert(
            "steering".into(),
            json!([{"id": "s1", "text": "use tabs", "mode": "queue", "status": "pending", "created_at": "t"},
                {"id": "s2", "text": "stop", "mode": "interrupt", "status": "pending", "created_at": "t"},
                {"id": "s3", "text": "old", "mode": "queue", "status": "rejected", "reason": "late", "created_at": "t"}]),
        );
        w.view.put(&step);
    }

    #[test]
    fn a_transcript_batch_settles_steering_and_goes_to_the_transcript_store() {
        let mut w = world();
        with_steering(&mut w);
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1", "entries": [
            {"id": "u1", "kind": "user", "steer_id": "s1"},
            {"id": "x2", "kind": "system", "status": "error", "steer_id": "s2", "text": "busy", "output": "o"},
            {"id": "x3", "kind": "message", "steer_id": "s3"},
            {"id": "m4", "kind": "message", "text": "token=abcdefgh"}]}));
        let decision = transcript(&mut w.ctx(), "worker-1", &b).unwrap();
        assert!(kinds(&decision).contains(&"job.steer_updated".to_string()));
        let [Outbound::Service { service, payload }] = &decision.outbox[..] else {
            panic!("{decision:?}")
        };
        assert_eq!(service, TRANSCRIPT_SERVICE);
        assert_eq!(payload["op"], "upsert");
        assert_eq!(payload["run_id"], "run-1");
        let entries = payload["entries"].as_array().unwrap();
        assert_eq!(entries[0]["id"], "steer-s1");
        assert_eq!(entries[0]["status"], "applied");
        assert_eq!(entries[0]["text"], "use tabs");
        assert_eq!(entries[1]["id"], "steer-s2");
        assert_eq!(entries[1]["kind"], "user");
        assert_eq!(entries[1]["status"], "rejected");
        assert_eq!(entries[1]["reason"], "busy");
        assert!(entries[1].get("output").is_none());
        assert_eq!(entries[2]["kind"], "user");
        assert_eq!(entries[2]["reason"], "late");
        assert_eq!(entries[3]["text"], "token=[redacted]");
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["cancelled"], false);
        assert_eq!(reply["steer"], json!([]));
        w.commit(&decision);
        let steering = w.view.step("job-1").unwrap().to_v1()["steering"].clone();
        assert_eq!(steering[0]["status"], "applied");
        assert_eq!(steering[0]["applied_at"], "2023-11-14T22:13:20+00:00");
        assert_eq!(steering[1]["status"], "rejected");
        // A batch that settles nothing writes nothing and still answers the pending steering.
        let mut w = world();
        with_steering(&mut w);
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1"}));
        let decision = transcript(&mut w.ctx(), "worker-1", &b).unwrap();
        assert!(decision.events.is_empty() && decision.outbox.is_empty());
        let Reply::V1(reply) = &decision.reply else { panic!() };
        assert_eq!(reply["steer"].as_array().map(Vec::len), Some(2));
        // Under someone else's lease the batch is refused.
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1", "entries": []}));
        assert!(matches!(
            transcript(&mut w.ctx(), "worker-2", &b),
            Err(Rejection::Forbidden(_))
        ));
    }

    #[test]
    fn a_heartbeat_adopts_an_imported_lease_that_has_no_row() {
        let mut w = world();
        // A step imported from v1: the deadline is only in the document.
        w.view.leases.clear();
        let b = body(json!({"job_id": "job-1", "lease_token": "tok-1"}));
        for _ in 0..4 {
            w.advance(60.0);
            let decision = heartbeat_with(&mut w.ctx(), "worker-1", &b, &Fake::default()).unwrap();
            w.commit(&decision);
            assert!(w.view.lease("job-1").is_some(), "the renewal wrote a row");
            assert!(crate::expiry::recover_with(&mut w.ctx(), &Fake::default()).is_empty());
        }
        // 240 s after the document's deadline the worker still holds a live lease.
        assert!(check(&w.view, "worker-1", "job-1", "tok-1", w.now, false).is_ok());
        assert_eq!(
            w.view.lease("job-1").unwrap().token_hash,
            token_sha256("tok-1").to_vec()
        );
    }

    fn worker_submission(cmd: crate::command::worker::Cmd) -> crate::engine::Submission {
        crate::engine::Submission::new(
            crate::engine::Command::Worker(cmd),
            crate::engine::Actor::new("worker-1"),
        )
    }

    #[test]
    fn worker_commands_decide_end_to_end_without_unwired_seams() {
        use crate::command::worker::Cmd;
        let mut w = world();
        // A progress event.
        let event = Cmd::Event {
            worker_id: "worker-1".into(),
            body: body(
                json!({"job_id": "job-1", "lease_token": "tok-1", "kind": "command.started",
                "data": {"argv": ["ls"], "api_token": "tok-1"}}),
            ),
        };
        let decision = crate::engine::decide(&mut w.ctx(), worker_submission(event)).unwrap();
        assert!(
            kinds(&decision).iter().any(|k| k.contains("worker.command.started")),
            "{decision:?}"
        );
        assert!(!format!("{decision:?}").contains("tok-1"));
        w.commit(&decision);
        // A transcript batch.
        let batch = Cmd::Transcript {
            worker_id: "worker-1".into(),
            body: body(json!({"job_id": "job-1", "lease_token": "tok-1", "entries": [{"id": "a", "kind": "message"}]})),
        };
        let decision = crate::engine::decide(&mut w.ctx(), worker_submission(batch)).unwrap();
        assert_eq!(decision.outbox.len(), 1);
        // An artifact upload.
        let upload = Cmd::UploadArtifactMeta {
            worker_id: "worker-1".into(),
            body: crate::complete::artifact_body(
                &body(json!({"job_id": "job-1", "lease_token": "tok-1", "name": "notes.txt", "data": "aGk="})),
                Some(b"hi"),
            ),
        };
        let decision = crate::engine::decide(&mut w.ctx(), worker_submission(upload)).unwrap();
        assert!(
            kinds(&decision).iter().any(|k| k.contains("artifact.created")),
            "{decision:?}"
        );
        w.commit(&decision);
        // A completion of a cancelled step is acknowledged.
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc["status"] = json!("cancelled");
        w.put_step(doc);
        let complete = Cmd::Complete {
            worker_id: "worker-1".into(),
            body: body(json!({"job_id": "job-1", "lease_token": "tok-1", "result": {"ok": true, "summary": "done"}})),
        };
        let decision = crate::engine::decide(&mut w.ctx(), worker_submission(complete)).unwrap();
        assert_eq!(decision.reply, Reply::V1(json!({"ok": true, "cancelled": true})));
        assert!(
            kinds(&decision).iter().any(|k| k.contains("job.cancel_acknowledged")),
            "{decision:?}"
        );
    }

    #[test]
    fn the_writer_refuses_a_steer_that_the_snapshot_let_through() {
        let running = |extra: Value| {
            let mut job = body(json!({"status": "running", "stage": "implement", "harness": "codex"}));
            if let Value::Object(more) = extra {
                job.extend(more);
            }
            job
        };
        assert_eq!(steer_block_on_document(&running(json!({})), 10), None);
        let finished = body(json!({"status": "done", "stage": "implement", "harness": "codex"}));
        assert_eq!(
            steer_block_on_document(&finished, 10).as_deref(),
            Some("The agent is not running")
        );
        let full: Vec<Value> = (0..10)
            .map(|i| json!({"status": if i % 2 == 0 { "pending" } else { "applied" }}))
            .collect();
        assert_eq!(
            steer_block_on_document(&running(json!({"steering": full.clone()})), 10).as_deref(),
            Some("This agent already received the maximum of 10 steering messages")
        );
        // `SteerLimit`: a configured cap above 10 lets the eleventh through and refuses at its own count.
        assert_eq!(
            steer_block_on_document(&running(json!({"steering": full.clone()})), 12),
            None
        );
        let twelve: Vec<Value> = (0..12).map(|_| json!({"status": "applied"})).collect();
        assert_eq!(
            steer_block_on_document(&running(json!({"steering": twelve})), 12).as_deref(),
            Some("This agent already received the maximum of 12 steering messages")
        );
        let settled: Vec<Value> = (0..10).map(|_| json!({"status": "rejected"})).collect();
        assert_eq!(
            steer_block_on_document(&running(json!({"steering": settled})), 10),
            None
        );
        assert_eq!(
            steer_block_on_document(&running(json!({"stage": "test"})), 10).as_deref(),
            Some("Trusted command stages cannot be steered")
        );
        assert_eq!(
            steer_block_on_document(&running(json!({"evidence_only": true})), 10).as_deref(),
            Some("Context-only answers cannot be steered")
        );
    }

    // `SteerLimit` off: the eleventh steer is refused with v1's text whatever the configuration says. On, the
    // configured cap applies to the writer's own check.
    #[test]
    fn the_steer_cap_is_v1s_unless_steer_limit_lets_the_configuration_raise_it() {
        let steer_n = |w: &mut World, n: usize| {
            let body = body(json!({"text": format!("note {n}")}));
            crate::lease::steer(&mut w.ctx(), "job-1", &body)
        };
        let fill = |w: &mut World| {
            w.running("job-1", "worker-1", "tok-1");
            let mut job = dict(&w.view.step("job-1").unwrap());
            job.insert("harness".into(), json!("codex"));
            job.insert(
                "steering".into(),
                Value::Array((0..10).map(|_| json!({"status": "applied"})).collect()),
            );
            w.view.put(&Step::from_v1(&Value::Object(job)).unwrap());
        };
        let mut off = World::new();
        off.config.v1.insert("steer_limit".into(), json!(12));
        fill(&mut off);
        assert_eq!(
            steer_n(&mut off, 11).err(),
            Some(Rejection::Conflict(
                "This agent already received the maximum of 10 steering messages".into()
            ))
        );
        let mut on = World::new();
        on.flags = kordlet_types::Flags::from_iter([kordlet_types::Flag::SteerLimit]);
        on.config.v1.insert("steer_limit".into(), json!(12));
        fill(&mut on);
        for n in 11..=12 {
            let decision = steer_n(&mut on, n).expect("under the configured cap");
            on.commit(&decision);
        }
        assert_eq!(
            steer_n(&mut on, 13).err(),
            Some(Rejection::Conflict(
                "This agent already received the maximum of 12 steering messages".into()
            ))
        );
    }
}
