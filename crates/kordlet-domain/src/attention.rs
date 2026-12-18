//! Attention: what needs the owner, in plain words, with the exact actions that resolve it (v1
//! `swarmhub/attention.py`).
//!
//! Cards and brainstorm drafts carry an `attention` object so every client shows the fix next to the problem. An
//! action either names an API call (`method`, `path`, `body`; clients add an `idempotency_key`) or a local `client`
//! action.
//!
//! The cause of one stopped step comes from a typed table, `policy/attention.toml`, keyed by failure reason, error
//! and category. v1 matched free-text summaries; those rules stay in the table only as rows marked `compat`, so a
//! step imported from v1 without a typed reason still reads as it did. Everything this module reads comes from the
//! view: it never reads the clock (the time-dependent values, the retry advice and how long a queued step has
//! waited for an agent, are measured against the `now` the caller passes).

use std::collections::{BTreeSet, VecDeque};
use std::sync::OnceLock;

use kordlet_types::TsUs;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::board::card::raw_in;
use crate::board::deps::{Stuck, stuck};
use crate::config::Config;
use crate::entities::run::{Run, V1Entity, truthy};
use crate::entities::step::Step;
use crate::view::View;

/// Small text helpers that follow Python's behaviour, shared by the modules of this package.
pub(crate) mod util {
    use serde_json::{Map, Value};

    /// Python's `str.isspace` for one character (the characters `\s` matches in a `str` pattern).
    pub fn is_space(c: char) -> bool {
        c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
    }

    /// `text[:limit]` by code points.
    pub fn clip(text: &str, limit: usize) -> String {
        text.chars().take(limit).collect()
    }

    /// Python's `str(value or "")` for the JSON values v1 stores: a string stays, a number is written as Python
    /// writes it, anything falsy is empty.
    pub fn py_str(value: Option<&Value>) -> String {
        match value {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f != 0.0) => n.to_string(),
            Some(Value::Bool(true)) => "True".to_string(),
            _ => String::new(),
        }
    }

    /// The string at `key`, or the empty string.
    pub fn text<'v>(value: &'v Value, key: &str) -> &'v str {
        value.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    /// The object at `key`, or an empty object.
    pub fn object<'v>(value: &'v Value, key: &str) -> &'v Map<String, Value> {
        static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
        match value.get(key) {
            Some(Value::Object(map)) => map,
            _ => EMPTY.get_or_init(Map::new),
        }
    }

    /// Python's `str.title()`: each run of letters starts upper case, the rest lower case.
    pub fn title(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut in_word = false;
        for c in text.chars() {
            if c.is_alphabetic() {
                if in_word {
                    out.extend(c.to_lowercase());
                } else {
                    out.extend(c.to_uppercase());
                }
                in_word = true;
            } else {
                out.push(c);
                in_word = false;
            }
        }
        out
    }

    /// Python's `str.capitalize()`.
    pub fn capitalize(text: &str) -> String {
        let mut chars = text.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect(),
            None => String::new(),
        }
    }

    /// A JSON number that is an integer or a finite float and not a boolean, as `isinstance(x, (int, float))` and
    /// not `bool`.
    pub fn number(value: Option<&Value>) -> Option<f64> {
        match value {
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        }
    }
}

use util::{capitalize, clip, is_space, number, object, py_str, text, title};

/// `_first(text, limit)`: whitespace collapsed, v1's "Reviewed tested head ..." lead-in dropped, clipped with an
/// ellipsis.
pub fn first(value: &str, limit: usize) -> String {
    let mut collapsed = String::with_capacity(value.len());
    let mut pending_space = false;
    for c in value.chars() {
        if is_space(c) {
            pending_space = true;
        } else {
            if pending_space && !collapsed.is_empty() {
                collapsed.push(' ');
            }
            pending_space = false;
            collapsed.push(c);
        }
    }
    let stripped = strip_reviewed_lead(&collapsed);
    if stripped.chars().count() <= limit {
        return stripped.to_string();
    }
    let kept: String = stripped.chars().take(limit.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// `^Reviewed (exact )?tested (head|snapshot) [0-9a-f]{7,64}\.\s*` removed from the start.
fn strip_reviewed_lead(text: &str) -> &str {
    let Some(mut rest) = text.strip_prefix("Reviewed ") else {
        return text;
    };
    rest = rest.strip_prefix("exact ").unwrap_or(rest);
    let Some(rest) = rest.strip_prefix("tested ") else {
        return text;
    };
    let Some(rest) = rest.strip_prefix("head ").or_else(|| rest.strip_prefix("snapshot ")) else {
        return text;
    };
    let hex = rest
        .bytes()
        .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        .count()
        .min(64);
    // Greedy up to 64, then back off until a "." follows; at least 7 digits.
    for n in (7..=hex).rev() {
        if let Some(after) = rest[n..].strip_prefix('.') {
            return after.trim_start_matches(is_space);
        }
    }
    text
}

/// What stopped one step.
#[derive(Debug, Clone, PartialEq)]
pub struct Cause {
    /// `findings` means the code needs changes; every other kind is about the machine, account or step.
    pub kind: String,
    /// A short title, or `None` for the fall-through row.
    pub title: Option<String>,
    /// Plain text.
    pub text: String,
}

#[derive(Debug, Deserialize)]
struct Clause {
    #[serde(default)]
    always: bool,
    #[serde(default)]
    reason: Vec<String>,
    #[serde(default)]
    reason_not: Vec<String>,
    #[serde(default)]
    error: Vec<String>,
    #[serde(default)]
    category: Vec<String>,
    #[serde(default)]
    stage: Vec<String>,
    #[serde(default)]
    limit_words: bool,
    #[serde(default)]
    low_contains: Vec<String>,
    #[serde(default)]
    summary_prefix: Option<String>,
    #[serde(default)]
    summary_contains: Option<String>,
    #[serde(default)]
    summary_lower_contains: Vec<String>,
    /// Marks a rule that matches free text (kept for steps imported without a typed reason).
    #[serde(default)]
    #[allow(dead_code)]
    compat: bool,
}

#[derive(Debug, Deserialize)]
struct Row {
    kind: String,
    #[serde(default)]
    title: Option<String>,
    text: String,
    #[serde(default)]
    text_empty: Option<String>,
    when: Vec<Clause>,
}

#[derive(Debug, Deserialize)]
struct Table {
    limit_words: Vec<String>,
    stages: std::collections::BTreeMap<String, String>,
    harnesses: std::collections::BTreeMap<String, String>,
    cause: Vec<Row>,
    recovery_text: std::collections::BTreeMap<String, String>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        toml::from_str(include_str!("../../../policy/attention.toml"))
            .unwrap_or_else(|e| panic!("policy/attention.toml is invalid: {e}"))
    })
}

/// Every cause kind the table can answer, for tests and documentation.
pub fn cause_kinds() -> BTreeSet<String> {
    table().cause.iter().map(|row| row.kind.clone()).collect()
}

/// The label of a stage: `Planning`, `Implementation`, ... .
pub fn stage_label(stage: &str) -> Option<&'static str> {
    table().stages.get(stage).map(String::as_str)
}

/// What the matcher reads from one step.
struct Facts {
    summary: String,
    low: String,
    reason: String,
    category: String,
    error: String,
    stage: String,
    machine: String,
    harness: String,
    seconds: Option<f64>,
    failure_message: String,
    target_branch: String,
}

impl Facts {
    fn of(step: Option<&Step>) -> Facts {
        let doc = step.map(V1Entity::to_v1).unwrap_or(Value::Null);
        let result = Value::Object(object(&doc, "result").clone());
        let data = Value::Object(object(&result, "data").clone());
        let failure = Value::Object(object(&data, "failure").clone());
        let summary = py_str(result.get("summary"));
        let failure_message = py_str(failure.get("message"));
        let machine = [doc.get("machine"), doc.get("worker_id")]
            .into_iter()
            .map(py_str)
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| "the worker".to_string());
        let harness_key = text(&doc, "harness");
        let harness = table()
            .harnesses
            .get(harness_key)
            .or_else(|| table().harnesses.get("other"))
            .cloned()
            .unwrap_or_else(|| "The agent".to_string());
        let error = py_str(result.get("error"));
        let reason = [py_str(failure.get("reason")), error.clone()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        Facts {
            low: format!("{failure_message} {summary}").to_lowercase(),
            summary,
            reason,
            category: py_str(failure.get("category")),
            error,
            stage: text(&doc, "stage").to_string(),
            machine,
            harness,
            seconds: number(data.get("duration_s")),
            failure_message,
            target_branch: text(&doc, "target_branch").to_string(),
        }
    }

    fn clause(&self, clause: &Clause) -> bool {
        let one_of = |wanted: &[String], have: &str| wanted.iter().any(|w| w == have);
        if clause.always {
            return true;
        }
        if !clause.reason.is_empty() && !one_of(&clause.reason, &self.reason) {
            return false;
        }
        if one_of(&clause.reason_not, &self.reason) {
            return false;
        }
        if !clause.error.is_empty() && !one_of(&clause.error, &self.error) {
            return false;
        }
        if !clause.category.is_empty() && !one_of(&clause.category, &self.category) {
            return false;
        }
        if !clause.stage.is_empty() && !one_of(&clause.stage, &self.stage) {
            return false;
        }
        if clause.limit_words && !table().limit_words.iter().any(|w| self.low.contains(w.as_str())) {
            return false;
        }
        if !clause.low_contains.is_empty() && !clause.low_contains.iter().any(|w| self.low.contains(w.as_str())) {
            return false;
        }
        if let Some(prefix) = &clause.summary_prefix
            && !self.summary.starts_with(prefix.as_str())
        {
            return false;
        }
        if let Some(part) = &clause.summary_contains
            && !self.summary.contains(part.as_str())
        {
            return false;
        }
        if !clause.summary_lower_contains.is_empty() {
            let lower = self.summary.to_lowercase();
            if !clause.summary_lower_contains.iter().any(|w| lower.contains(w.as_str())) {
                return false;
            }
        }
        true
    }

    /// The text after "resets": v1's `_RESETS` searched in the failure message, then in the summary.
    fn reset_phrase(&self) -> Option<String> {
        resets(&self.failure_message).or_else(|| resets(&self.summary))
    }

    fn render(&self, template: &str) -> String {
        let after = self
            .seconds
            .map(|s| format!(" after {} s", round_half_even(s)))
            .unwrap_or_default();
        let when = self
            .reset_phrase()
            .map(|w| format!(" The limit resets {}.", w.trim()))
            .unwrap_or_default();
        let target = if self.target_branch.is_empty() {
            "The destination branch".to_string()
        } else {
            self.target_branch.clone()
        };
        let stage_label = stage_label(&self.stage).unwrap_or("The step");
        let values: [(&str, String); 11] = [
            ("machine", self.machine.clone()),
            ("harness", self.harness.clone()),
            ("stage_label", stage_label.to_string()),
            ("after", after),
            ("when", when),
            ("category", self.category.clone()),
            ("category_cap", capitalize(&self.category)),
            ("summary200", first(&self.summary, 200)),
            ("summary320", first(&self.summary, 320)),
            ("target", target),
            ("stage", self.stage.clone()),
        ];
        substitute(template, &values)
    }
}

/// Replaces `{name}` placeholders from `values`; any other brace stays.
fn substitute(template: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        match tail.find('}') {
            Some(close) => {
                let name = &tail[..close];
                match values.iter().find(|(key, _)| *key == name) {
                    Some((_, value)) => out.push_str(value),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &tail[close + 1..];
            }
            None => {
                out.push('{');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Python's `round(x)` (half to even) of a non-negative duration.
fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let diff = value - floor;
    let rounded = if (diff - 0.5).abs() < f64::EPSILON {
        if (floor as i64) % 2 == 0 { floor } else { floor + 1.0 }
    } else {
        value.round()
    };
    rounded as i64
}

/// v1 `_RESETS.search(text)`: the phrase after "reset" or "resets" in a usage-limit message, such as `3pm
/// (Europe/Berlin)`. The pattern is
/// `\bresets? (?:at |on )?([^.;·()\n]{1,40}?(?: ?\([^)\n]{1,40}\))?)(?=$|[.;·)\n]|\s+[A-Z])` ignoring case.
pub fn resets(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    // Python's `re.I` compares character by character through the simple lowercase mapping, plus the letters
    // that case-fold together (`s`/`ſ`, `i`/`ı`), so a length-changing full mapping elsewhere in the text does
    // not stop "Resets" from matching.
    let fold = |c: char| -> char {
        match c.to_lowercase().next().unwrap_or(c) {
            'ſ' => 's',
            'ı' => 'i',
            lower => lower,
        }
    };
    let literal = |at: usize, word: &str| -> bool {
        let w: Vec<char> = word.chars().collect();
        at + w.len() <= n && chars[at..at + w.len()].iter().zip(&w).all(|(c, l)| fold(*c) == *l)
    };
    let excluded = |c: char| matches!(c, '.' | ';' | '·' | '(' | ')' | '\n');
    // `[A-Z]` under `re.I` on a str: the 52 ASCII letters and `İ`, `ı`, `ſ` and the Kelvin sign, no other letters.
    let upper_class = |c: char| c.is_ascii_alphabetic() || matches!(c, '\u{130}' | '\u{131}' | '\u{17f}' | '\u{212a}');
    let lookahead = |at: usize| -> bool {
        if at >= n {
            return true;
        }
        let c = chars[at];
        if matches!(c, '.' | ';' | '·' | ')' | '\n') {
            return true;
        }
        if is_space(c) {
            let mut j = at;
            while j < n && is_space(chars[j]) {
                j += 1;
            }
            return j < n && upper_class(chars[j]);
        }
        false
    };
    for start in 0..n {
        if !literal(start, "reset") || (start > 0 && is_word(chars[start - 1])) {
            continue;
        }
        let mut after_word = start + 5;
        if after_word < n && fold(chars[after_word]) == 's' {
            // `resets?` is greedy: try with the `s` first, then without.
            if after_word + 1 < n && chars[after_word + 1] == ' ' {
                after_word += 1;
            }
        }
        if after_word >= n || chars[after_word] != ' ' {
            continue;
        }
        let body = after_word + 1;
        let mut bodies = Vec::new();
        for skip in [3usize, 0] {
            if skip == 3 {
                if literal(body, "at ") || literal(body, "on ") {
                    bodies.push(body + 3);
                }
            } else {
                bodies.push(body);
            }
        }
        for begin in bodies {
            for len in 1..=40usize {
                if begin + len > n || excluded(chars[begin + len - 1]) {
                    break;
                }
                let end = begin + len;
                // Greedy optional ` ?\([^)\n]{1,40}\)`: with it first, then without it.
                let mut options = Vec::new();
                let mut p = end;
                if p < n && chars[p] == ' ' {
                    p += 1;
                }
                if p < n && chars[p] == '(' {
                    let mut q = p + 1;
                    let mut inner = 0;
                    while q < n && chars[q] != ')' && chars[q] != '\n' && inner < 40 {
                        q += 1;
                        inner += 1;
                    }
                    if inner >= 1 && q < n && chars[q] == ')' {
                        options.push(q + 1);
                    }
                }
                options.push(end);
                for stop in options {
                    if lookahead(stop) {
                        return Some(chars[begin..stop].iter().collect());
                    }
                }
            }
        }
    }
    None
}

/// v1 `cause(job)`: what stopped one job.
pub fn cause(step: Option<&Step>) -> Cause {
    let facts = Facts::of(step);
    let table = table();
    for row in &table.cause {
        if row.when.iter().any(|clause| facts.clause(clause)) {
            let mut text = facts.render(&row.text);
            if let Some(empty) = &row.text_empty {
                let wanted = if row.text.contains("{summary320}") { 320 } else { 200 };
                if first(&facts.summary, wanted).is_empty() {
                    text = empty.clone();
                }
            }
            return Cause {
                kind: row.kind.clone(),
                title: row.title.as_ref().map(|t| facts.render(t)),
                text,
            };
        }
    }
    Cause {
        kind: "other".to_string(),
        title: None,
        text: "This step did not finish.".to_string(),
    }
}

/// v1 `explain(job)`: the plain-language cause for a failed or blocked job.
pub fn explain(step: Option<&Step>) -> String {
    cause(step).text
}

/// v1 `_recovery_text(run)`.
fn recovery_text(run: &Run) -> String {
    let recovery = run.recovery.get().cloned().unwrap_or(Value::Null);
    let code = text(&recovery, "reason_code");
    let Some(template) = table().recovery_text.get(code) else {
        return String::new();
    };
    let mut values = vec![("amount", String::new()), ("detail", String::new())];
    if code == "cost_budget_exhausted" {
        let spent = number(recovery.get("observed_cost_usd"));
        let limit = number(recovery.get("cost_limit_usd"));
        values[0].1 = match (spent, limit) {
            (Some(spent), Some(limit)) => format!("about ${spent:.2} of its ${} cost limit", python_g(limit)),
            _ => "its cost limit".to_string(),
        };
    }
    if code == "recovery_configuration_or_checkpoint_invalid" {
        let detail = py_str(recovery.get("detail"));
        if !detail.is_empty() {
            values[1].1 = format!(" ({})", detail.trim_end_matches('.'));
        }
    }
    substitute(template, &values)
}

/// Python's `format(x, "g")`: six significant digits, no trailing zeros.
fn python_g(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e6 {
        return format!("{}", value as i64);
    }
    let text = format!("{value:.5e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-5..6).contains(&exponent) {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!(
            "{mantissa}e{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        );
    }
    let decimals = (5 - exponent).max(0) as usize;
    let fixed = format!("{value:.decimals$}");
    if fixed.contains('.') {
        fixed.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        fixed
    }
}

/// Where a stage's steps stand, for the status line under the title (v1 `_progress`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    pub total: usize,
    pub stopped: usize,
    pub finished: usize,
    pub running: usize,
    pub waiting: usize,
}

fn cycle_of(step: &Step) -> i64 {
    step.cycle.value_or(0)
}

/// A step's status as attention reads it: a parked step (`WaitsStops`) is v1's blocked step with its wait, so the
/// owner sees the same notice.
fn status_of(step: &Step) -> String {
    blocked_if_parked(step.doc_status().unwrap_or_default())
}

fn blocked_if_parked(status: String) -> String {
    if status == "parked" {
        "blocked".to_string()
    } else {
        status
    }
}

fn progress(run: &Run, jobs: &[Step], stage: &str, stopped: &[Step]) -> Progress {
    let run_cycle = run.cycle.value_or(0);
    let same: Vec<&Step> = jobs
        .iter()
        .filter(|j| j.stage() == stage && cycle_of(j) == run_cycle && status_of(j) != "superseded")
        .collect();
    let stopped_ids: BTreeSet<&str> = stopped.iter().map(Step::id).collect();
    Progress {
        total: same.len(),
        stopped: same.iter().filter(|j| stopped_ids.contains(j.id())).count(),
        finished: same.iter().filter(|j| status_of(j) == "succeeded").count(),
        running: same.iter().filter(|j| status_of(j) == "running").count(),
        waiting: same
            .iter()
            .filter(|j| {
                matches!(status_of(j).as_str(), "queued" | "cancelled")
                    && j.attempt() == 0
                    && !stopped_ids.contains(j.id())
            })
            .count(),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn step_title(step: &Step) -> String {
    let own = step.title.as_deref().unwrap_or_default();
    if own.is_empty() {
        stage_label(step.stage()).unwrap_or("Step").to_string()
    } else {
        own.to_string()
    }
}

fn step_machine(step: &Step) -> String {
    [step.machine.as_deref(), step.worker_id.as_deref()]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// v1's `job.get("machine") or job.get("worker_id")` as a value: the first truthy one, else the last operand as the
/// document holds it, which is `null` for a step with neither (a missing or `null` worker id).
fn step_machine_value(step: &Step) -> Value {
    match step.machine.as_deref().filter(|s| !s.is_empty()) {
        Some(machine) => json!(machine),
        None => match &step.worker_id {
            crate::entities::run::Field::Value(worker) => json!(worker),
            _ => Value::Null,
        },
    }
}

/// Technical details: what each stopped step reported and what recovery decided (v1 `_detail`).
fn detail(run: &Run, stopped: &[Step]) -> String {
    let mut lines = Vec::new();
    for job in stopped {
        let result = Value::Object(job.result.get().cloned().unwrap_or_default());
        let data = object(&result, "data");
        let failure_reason = data
            .get("failure")
            .and_then(|f| f.get("reason"))
            .map(|r| py_str(Some(r)))
            .unwrap_or_default();
        let what = [py_str(result.get("error")), failure_reason, status_of(job)]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let attempt = format!("attempt {}", job.attempt());
        let where_ = [
            step_machine(job),
            job.harness.as_deref().unwrap_or_default().to_string(),
            attempt,
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        lines.push(format!("{}: {what} ({where_})", step_title(job)));
    }
    let recovery = run.recovery.get().cloned().unwrap_or(Value::Null);
    let code = text(&recovery, "reason_code");
    if !code.is_empty() {
        let summary = text(&recovery, "summary");
        lines.push(format!(
            "Recovery: {code}{}",
            if summary.is_empty() {
                String::new()
            } else {
                format!(" — {summary}")
            }
        ));
    } else if let Some(summary) = run.summary.as_deref().filter(|s| !s.is_empty()) {
        lines.push(first(summary, 1000));
    }
    lines.join("\n")
}

/// Every stopped step of the current cycle, the one retry advice names first (v1 `_stopped`).
fn stopped_steps(run: &Run, jobs: &[Step], failed: Option<&Step>) -> Vec<Step> {
    let cycle = run.cycle.value_or(0);
    let mut stopped: Vec<Step> = jobs
        .iter()
        .filter(|j| {
            matches!(status_of(j).as_str(), "failed" | "blocked" | "lost")
                && j.stage() != "answer"
                && cycle_of(j) == cycle
        })
        .cloned()
        .collect();
    let failed_id = failed.map(Step::id).unwrap_or_default().to_string();
    stopped.sort_by(|a, b| {
        let ka = (
            a.id() != failed_id,
            a.completed_at.as_deref().unwrap_or_default().to_string(),
        );
        let kb = (
            b.id() != failed_id,
            b.completed_at.as_deref().unwrap_or_default().to_string(),
        );
        ka.cmp(&kb)
    });
    if stopped.is_empty() {
        failed.cloned().into_iter().collect()
    } else {
        stopped
    }
}

/// An earlier task that will not finish as it stands, and the card that waits on it directly.
struct Held {
    /// The earlier task, with its Trash state applied.
    card: Value,
    why: Stuck,
    /// The card whose `depends_on_cards` names it: the one shown, or one between them in the chain.
    waiter: Value,
}

/// The earlier task, direct or further up the chain, that will not finish as it stands, so nothing ever starts this
/// one (v1 `_held_prerequisite`, which looks for Trash and a paused restore; a cancelled run is not v1's).
fn held_prerequisite(view: &dyn View, card: &Value) -> Option<Held> {
    let own = text(card, "id").to_string();
    let mut seen: BTreeSet<String> = BTreeSet::from([own.clone()]);
    let mut queue: VecDeque<(String, Value)> = string_list(card.get("depends_on_cards"))
        .into_iter()
        .map(|id| (id, card.clone()))
        .collect();
    while let Some((card_id, waiter)) = queue.pop_front() {
        if !seen.insert(card_id.clone()) {
            continue;
        }
        let Ok(prior) = raw_in(view, &card_id) else {
            continue;
        };
        if let Some(why) = stuck(view, &prior) {
            return Some(Held {
                card: Value::Object(prior),
                why,
                waiter,
            });
        }
        let prior = Value::Object(prior);
        if text(&prior, "lane") != "done" {
            queue.extend(
                string_list(prior.get("depends_on_cards"))
                    .into_iter()
                    .map(|id| (id, prior.clone())),
            );
        }
    }
    None
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

fn waiting(view: &dyn View, card: &Value) -> Value {
    let delete = json!({"id": "delete", "label": "Delete task", "client": "delete-task", "danger": true});
    let Some(Held {
        card: held,
        why,
        waiter,
    }) = held_prerequisite(view, card)
    else {
        return json!({"level": "info", "title": "Waiting for earlier tasks",
            "explanation": "This task starts when the tasks it depends on are done.",
            "actions": [{"id": "edit", "label": "Edit task", "client": "edit-task"}]});
    };
    let title = first(text(&held, "title"), 120);
    let held_id = text(&held, "id");
    let path = format!("/api/v1/cards/{held_id}");
    let direct = text(&waiter, "id") == text(card, "id");
    let builds = if direct {
        "This task builds on "
    } else {
        "This task waits on a task that builds on "
    };
    if why == Stuck::Paused {
        return json!({"level": "warning", "title": "An earlier task is paused",
            "explanation": format!("{builds}“{title}”, which came back from Trash paused, so it can't start. Restart that task to continue."),
            "actions": [{"id": "restart-prerequisite", "label": "Restart the earlier task", "primary": true, "method": "POST",
                "path": format!("{path}/move"), "body": {"lane": "plan"}}, delete]});
    }
    // Going on without it: the card that names it stops waiting and builds on its target branch as that is now.
    let base = match waiter
        .get("target_branch")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
    {
        Some(branch) => format!("`{branch}`"),
        None => "its project's branch".to_string(),
    };
    let (label, start) = if direct {
        (
            "Start without waiting".to_string(),
            format!(
                "Start without waiting builds it on {base} as it is now, without anything that task left unmerged."
            ),
        )
    } else {
        let name = first(text(&waiter, "title"), 60);
        (
            format!("Start “{name}” without waiting"),
            format!(
                "Starting “{name}” without waiting builds it on {base} as it is now, without anything that task left unmerged."
            ),
        )
    };
    let skip = json!({"id": "start-without-waiting", "label": label, "primary": true, "method": "POST",
        "path": format!("/api/v1/cards/{}/start-without-waiting", text(&waiter, "id")), "body": {"prerequisite": held_id},
        "confirm": format!("Kordlet stops waiting for “{title}” and plans the task from {base} as it is now. Anything “{title}” left unmerged is not included, and the link can't be put back."),
        "success": format!("No longer waits for “{title}”")});
    if why == Stuck::Trash {
        return json!({"level": "warning", "title": "An earlier task is in Trash",
            "explanation": format!("{builds}“{title}”, which is in Trash, so it can't start. {start} You can also restore that task and restart it, or delete this one too."),
            "actions": [skip, {"id": "restore-prerequisite", "label": "Restore the earlier task", "method": "POST",
                "path": format!("{path}/restore"), "body": {}, "success": "Restored paused; restart it to continue"}, delete]});
    }
    json!({"level": "warning", "title": "An earlier task was cancelled",
        "explanation": format!("{builds}“{title}”, which was cancelled, so it can't start. {start}"),
        "actions": [skip, delete]})
}

/// A step that has waited past the rehome window for an agent no online machine of its project runs: without this
/// the card would only read as queued, however long it waits.
fn unserved(waiting: &crate::sched::fallback::Unserved) -> Value {
    let agent = crate::sched::fallback::agent_label(&waiting.harness);
    let stage = stage_label(&waiting.stage)
        .map(str::to_lowercase)
        .unwrap_or_else(|| "next".to_string());
    let minutes = (waiting.waited_s / 60.0).floor() as i64;
    let lift = if waiting.pinned {
        format!("Start {agent} on a machine that works on this project, or choose another agent for this task.")
    } else {
        format!(
            "Start {agent} on a machine that works on this project, or allow another agent those machines run in Edit project."
        )
    };
    let mut actions = vec![primary(
        client(action("open-machines", "Check machines"), "open-machines"),
        true,
    )];
    if waiting.pinned {
        actions.push(client(action("edit", "Edit task"), "edit-task"));
    }
    json!({"level": "warning", "title": format!("No online machine runs {agent}"),
        "explanation": format!("No online machine runs {agent} for this project, so the {stage} step has waited {minutes} minutes. {lift}"),
        "job_id": waiting.step_id,
        "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>()})
}

/// COMPUTER-USE-REQUEST-01: what the card's computer use needs from the owner, from the public card's `computer_use`:
/// a step no machine covers (`waiting.reason` `no_coverage`, or the machines it was kept off), app approvals a step
/// waits for, or a request waiting for the owner's approval. `None` when nothing waits.
fn computer_use(card: &Value) -> Option<Value> {
    let cu = card.get("computer_use")?;
    let waiting = cu.get("waiting").filter(|w| w.is_object());
    if let Some(waiting) = waiting {
        let message = first(text(waiting, "message"), 320);
        let job_id = waiting.get("job_id").cloned().unwrap_or(Value::Null);
        let names = string_list(waiting.get("names")).join(", ");
        return Some(match text(waiting, "reason") {
            "apps_pending" => json!({"level": "warning", "title": "Waiting for your approval to use apps",
                "explanation": format!("{message}. Approve or decline in Approvals; the step starts once they are settled."),
                "job_id": job_id,
                "actions": [Value::Object(primary(client(action("open-approvals", "Review approvals"), "open-approvals"), true))]}),
            "app_declined" => json!({"level": "warning",
                "title": if names.is_empty() { "You declined an app".to_string() } else { format!("You declined {names}") },
                "explanation": format!("{message}, but no other machine can take it yet. Allow the app on a machine in Machines, or change what the task asks for in Edit task."),
                "job_id": job_id,
                "actions": [Value::Object(primary(client(action("open-machines", "Check machines"), "open-machines"), true)),
                    Value::Object(client(action("edit", "Edit task"), "edit-task"))]}),
            "cannot_settle" => json!({"level": "warning", "title": "No machine can approve what this task lists",
                "explanation": format!("{message}, and no other machine can take it. Change what the task asks for in Edit task, or check the agents in Machines."),
                "job_id": job_id,
                "actions": [Value::Object(primary(client(action("open-machines", "Check machines"), "open-machines"), true)),
                    Value::Object(client(action("edit", "Edit task"), "edit-task"))]}),
            _ => json!({"level": "warning", "title": "No machine can use the computer for this task",
                "explanation": message,
                "job_id": job_id,
                "actions": [Value::Object(primary(client(action("open-machines", "Check machines"), "open-machines"), true))]}),
        });
    }
    let pending = cu.get("pending").filter(|p| p.is_object())?;
    let level = match text(pending, "level") {
        "desktop" => "Desktop",
        "browser" => "Browser",
        _ => "no",
    };
    Some(json!({"level": "info", "title": "Computer use waits for your approval",
        "explanation": format!("{} asked for {level} computer use for this task. Nothing uses the computer until you approve it in Approvals.",
            first(text(pending, "requested_by"), 80)),
        "actions": [Value::Object(primary(client(action("open-approvals", "Review approvals"), "open-approvals"), true))]}))
}

/// v1 `ci_recovery.stopped_by_moved_destination(run, job)`: a merge that stopped, before anything was pushed,
/// because its destination had moved. Pure, so it is kept here as v1 keeps the call.
pub fn stopped_by_moved_destination(run: &Run, job: &Step) -> bool {
    let result = Value::Object(job.result.get().cloned().unwrap_or_default());
    let status = status_of(job);
    let run_status = blocked_if_parked(run.doc_status().unwrap_or_default());
    let linked = run.ci_recovery.get().cloned().unwrap_or(Value::Null);
    // DEST-UPDATE-01: an update waiting its turn carries the merge forward too.
    let linked_active = matches!(text(&linked, "status"), "queued" | "running" | "waiting");
    job.stage() == "merge"
        && matches!(status.as_str(), "failed" | "blocked")
        && cycle_of(job) == run.cycle.value_or(0)
        && !job.publication_pending.get().is_some_and(truthy)
        && matches!(run_status.as_str(), "failed" | "blocked")
        && !linked_active
        && (text(&result, "error") == "destination_changed"
            || py_str(result.get("summary")).contains("Destination changed; integrate and retest"))
}

fn action(id: &str, label: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("id".into(), json!(id));
    map.insert("label".into(), json!(label));
    map
}

fn call(mut map: Map<String, Value>, path: &str, body: Value) -> Map<String, Value> {
    map.insert("method".into(), json!("POST"));
    map.insert("path".into(), json!(path));
    map.insert("body".into(), body);
    map
}

/// DEST-UPDATE-VIEW-01: the action that opens a linked task's own card (`card_id`), never primary; `None` when the
/// linked run or its card is not in the view.
fn open_linked(view: &dyn View, linked: &Value, updating: bool) -> Option<Map<String, Value>> {
    let card_id = view
        .run(text(linked, "run_id"))
        .map(|r| r.to_v1())
        .map(|r| text(&r, "card_id").to_string())
        .filter(|id| !id.is_empty())?;
    let label = if updating {
        "Open the update task"
    } else {
        "Open the CI repair task"
    };
    let mut open = client(action("open-linked", label), "open-linked-task");
    open.insert("card_id".into(), json!(card_id));
    Some(open)
}

/// DEST-UPDATE-01: a card whose merge found its branch moved while another update or merge into that branch was in
/// flight. It waits its turn, so the two updates do not go stale on each other; nothing waits on the owner. The
/// first action opens the task it waits for.
fn waiting_for_merge(view: &dyn View, card: &Value, run: &Run, linked: &Value) -> Value {
    let target = [
        text(linked, "target_branch"),
        text(card, "target_branch"),
        text(&run.to_v1(), "target_branch"),
    ]
    .into_iter()
    .find(|t| !t.is_empty())
    .unwrap_or("The target branch")
    .to_string();
    let ahead = linked.get("waiting_for").cloned().unwrap_or(Value::Null);
    let title = first(text(&ahead, "title"), 120);
    let others = linked.get("waiting_before").and_then(Value::as_u64).unwrap_or(0);
    let named = if title.is_empty() {
        "another change".to_string()
    } else {
        format!("'{title}'")
    };
    let lead = if ahead.get("in_flight") == Some(&json!(true)) {
        format!("{named} is merging into {target} first")
    } else {
        format!("{named} is brought up to date with {target} first")
    };
    let more = match others {
        0 => String::new(),
        1 => ", and 1 other waiting change goes before this one".to_string(),
        n => format!(", and {n} other waiting changes go before this one"),
    };
    let explanation = format!(
        "{target} moved on after this change passed its tests and review. {lead}{more}. Then an agent brings this \
         change up to date with {target} as it is then, in a linked task, and fresh tests and review run there before \
         it merges. One change is brought up to date at a time per branch, so the updates do not go stale on each \
         other; you can bring it up to date now instead."
    );
    let mut actions = Vec::new();
    let card_id = text(&ahead, "card_id");
    if !card_id.is_empty() && view.card(card_id).is_some() {
        let mut open = client(action("open-linked", "Open the task ahead"), "open-linked-task");
        open.insert("card_id".into(), json!(card_id));
        actions.push(open);
    }
    // The owner may bring it up to date now instead: that skips the queue.
    let merge_run = text(linked, "merge_run_id");
    let merge_job = text(linked, "merge_job_id");
    if !merge_run.is_empty() && !merge_job.is_empty() {
        actions.push(call(
            action("update-destination", "Bring up to date and merge"),
            &format!("/api/v1/runs/{merge_run}/update-destination"),
            json!({"job_id": merge_job}),
        ));
    }
    actions.push(client(action("open-agents", "See what the agent did"), "open-agents"));
    json!({"level": "info", "title": "Waiting for another merge", "explanation": explanation, "actions": actions})
}

fn client(mut map: Map<String, Value>, name: &str) -> Map<String, Value> {
    map.insert("client".into(), json!(name));
    map
}

fn primary(mut map: Map<String, Value>, on: bool) -> Map<String, Value> {
    map.insert("primary".into(), json!(on));
    map
}

/// v1 `for_card(c, card, run)`: attention for a board card; `None` when nothing needs the owner.
///
/// `card` is the public card (with `available_transitions`, `status`, `read_only`); `retry_advice` is v1's
/// `c.retry_advice(run)`, the seam of `operator::retry_advice`, computed once by the caller.
pub fn for_card(
    view: &dyn View,
    config: &Config,
    card: &Value,
    run: Option<&Run>,
    now: TsUs,
    retry_advice: &dyn Fn(&dyn View, &Config, &Run, TsUs) -> Value,
) -> Option<Value> {
    if truthy(card.get("deleted_at").unwrap_or(&Value::Null)) || truthy(card.get("read_only").unwrap_or(&Value::Null)) {
        return None;
    }
    let card_path = format!("/api/v1/cards/{}", text(card, "id"));
    let pending: Vec<&Value> = run
        .and_then(|r| r.approvals.get())
        .map(|list| list.iter().filter(|a| text(a, "status") == "pending").collect())
        .unwrap_or_default();
    if let (Some(run), Some(approval)) = (run, pending.first()) {
        let environment = text(approval, "environment");
        let path = format!("/api/v1/runs/{}/approvals/{}", run.id(), text(approval, "id"));
        let head = match approval.get("head") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "None".to_string(),
            Some(other) => other.to_string(),
        };
        return Some(
            json!({"level": "warning", "title": format!("{} deploy is waiting for you", title(environment)),
            "explanation": format!("Staging is healthy. Approve to deploy `{}` to {environment}.", clip(&head, 12)),
            "actions": [
                primary(call(action("approve", &format!("Approve {environment} deploy")), &path, json!({"decision": "approve"})), true),
                call(action("decline", "Decline"), &path, json!({"decision": "reject"}))]}),
        );
    }
    let linked = run.and_then(|r| r.ci_recovery.get().cloned()).unwrap_or(Value::Null);
    let run_status = blocked_if_parked(run.and_then(|r| r.doc_status()).unwrap_or_default());
    if let Some(run) = run
        && run_status == "blocked"
        && text(&linked, "status") == "waiting"
        && text(&linked, "reason_code") == crate::destination::WAITING_REASON
    {
        return Some(waiting_for_merge(view, card, run, &linked));
    }
    if let Some(run) = run
        && run_status == "blocked"
        && matches!(text(&linked, "status"), "queued" | "running")
    {
        // A linked task carries this one forward; nothing waits on the owner.
        let updating = text(&linked, "reason_code") == "destination_update";
        let summary = [
            py_str(linked.get("summary")),
            run.summary.as_deref().unwrap_or_default().to_string(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        // DEST-UPDATE-VIEW-01: say what the linked task does and open it; "See what the agent did" alone led to the
        // stopped merge, whose record ends "nothing was published".
        let explanation = if updating {
            let named = [text(card, "target_branch"), text(&run.to_v1(), "target_branch")]
                .into_iter()
                .find(|t| !t.is_empty())
                .map(str::to_string);
            let (lead, newer) = match named {
                Some(branch) => (branch.clone(), branch),
                None => ("The target branch".to_string(), "target branch".to_string()),
            };
            format!(
                "{lead} moved on after this change passed its tests and review, so an agent is merging the newer \
                 {newer} in and fixing any conflicts in a linked task. Fresh tests and review run there, then it \
                 merges."
            )
        } else {
            first(&summary, 320)
        };
        let mut actions = Vec::new();
        if let Some(open) = open_linked(view, &linked, updating) {
            actions.push(open);
        }
        actions.push(client(action("open-agents", "See what the agent did"), "open-agents"));
        return Some(json!({"level": "info",
            "title": if updating { "Bringing the change up to date" } else { "Repairing failed CI" },
            "explanation": explanation,
            "actions": actions}));
    }
    if let Some(run) = run
        && run_status == "blocked"
        && text(&linked, "status") == "needs_owner"
        && !matches!(linked.get("run_id"), None | Some(Value::Null))
        && text(&linked, "run_id") != run.id()
        && matches!(
            text(&linked, "reason_code"),
            "destination_update_stopped" | "ci_repair_stopped" | "ci_existing_repair"
        )
    {
        // The linked task's own card shows its stop and the action that continues it.
        let updating = text(&linked, "reason_code") == "destination_update_stopped";
        let mut actions = Vec::new();
        if let Some(open) = open_linked(view, &linked, updating) {
            actions.push(open);
        }
        actions.push(client(action("open-agents", "See what the agent did"), "open-agents"));
        return Some(json!({"level": "info",
            "title": if updating { "The update task stopped" } else { "The CI repair task stopped" },
            "explanation": format!("A linked task carries this change forward; its own card says why it stopped and how to continue it. {}",
                first(text(&linked, "summary"), 320)),
            "actions": actions}));
    }
    let Some(run) = run.filter(|_| matches!(run_status.as_str(), "blocked" | "failed")) else {
        if text(card, "status") == "waiting_dependencies" {
            return Some(waiting(view, card));
        }
        return run
            .and_then(|run| crate::sched::fallback::unserved_step(view, config, now, run.id()))
            .map(|waiting| unserved(&waiting))
            .or_else(|| computer_use(card));
    };
    let jobs = view.steps_of_run(run.id());
    let advice = retry_advice(view, config, run, now);
    let advice_job_id = text(&advice, "job_id").to_string();
    let recovery_job_id = text(run.recovery.get().unwrap_or(&Value::Null), "job_id").to_string();
    let failed: Option<Step> = [advice_job_id.as_str(), recovery_job_id.as_str()]
        .into_iter()
        .find(|id| !id.is_empty())
        .and_then(|id| view.step(id))
        .or_else(|| {
            let mut newest: Vec<&Step> = jobs
                .iter()
                .filter(|j| matches!(status_of(j).as_str(), "failed" | "blocked" | "lost"))
                .collect();
            newest.sort_by(|a, b| {
                b.completed_at
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(a.completed_at.as_deref().unwrap_or_default())
            });
            newest.first().map(|s| (*s).clone())
        });
    let stage = failed
        .as_ref()
        .map(|f| f.stage().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(card, "lane").to_string());
    let stopped = stopped_steps(run, &jobs, failed.as_ref());
    let causes: Vec<(Cause, &Step)> = stopped.iter().map(|job| (cause(Some(job)), job)).collect();
    let kinds: BTreeSet<&str> = causes.iter().map(|(c, _)| c.kind.as_str()).collect();
    let shared = if kinds.len() == 1 {
        causes.first().filter(|(c, _)| c.title.is_some())
    } else {
        None
    };
    let progress = progress(run, &jobs, &stage, &stopped);
    let stage_name = stage_label(&stage)
        .map(str::to_lowercase)
        .unwrap_or_else(|| "task".to_string());
    let mut explanation = if causes.len() > 1 {
        let finished = progress.finished;
        format!(
            "{} of {} {stage_name} steps stopped. {}.",
            causes.len(),
            progress.total,
            if finished > 0 {
                format!(
                    "{finished} finished and {} kept",
                    if finished == 1 { "is" } else { "are" }
                )
            } else {
                "None finished yet".to_string()
            }
        )
    } else if let (Some((c, step)), true) = (causes.first(), progress.total > 1) {
        format!("“{}” stopped. {}", first(&step_title(step), 90), c.text)
    } else if let Some((c, _)) = causes.first() {
        c.text.clone()
    } else {
        first(run.summary.as_deref().unwrap_or_default(), 320)
    };
    // What happens to the rest of the stage, so a paused task with running steps reads as what it is.
    let mut after = Vec::new();
    if progress.running > 0 {
        after.push(plural(
            progress.running,
            "other step is still running and finishes on its own",
            "other steps are still running and finish on their own",
        ));
    }
    if progress.waiting > 0 {
        let available = advice.get("available").is_some_and(truthy);
        after.push(format!(
            "{} started yet{}",
            plural(progress.waiting, "step hasn't", "steps haven't"),
            if available { " and start when you retry" } else { "" }
        ));
    }
    let rest = after.join("; ");
    let mut merges: Vec<&Step> = jobs
        .iter()
        .filter(|j| j.stage() == "merge" && cycle_of(j) == run.cycle.value_or(0))
        .collect();
    merges.sort_by(|a, b| {
        a.created_at
            .as_deref()
            .unwrap_or_default()
            .cmp(b.created_at.as_deref().unwrap_or_default())
    });
    let moved_job = merges.last().filter(|j| stopped_by_moved_destination(run, j));
    let moved = moved_job.is_some();
    let rest_sentence = {
        let mut chars = rest.chars();
        match chars.next() {
            Some(c) if !rest.is_empty() => format!("{}{}.", c.to_uppercase().collect::<String>(), chars.as_str()),
            _ => String::new(),
        }
    };
    let recovery = if moved { String::new() } else { recovery_text(run) };
    explanation = [explanation, recovery, rest_sentence]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut actions: Vec<Map<String, Value>> = Vec::new();
    if let Some(job) = moved_job {
        actions.push(primary(
            call(
                action("update-destination", "Bring up to date and merge"),
                &format!("/api/v1/runs/{}/update-destination", run.id()),
                json!({"job_id": job.id()}),
            ),
            true,
        ));
    }
    // Findings need a fix, not the same check again, so fixing them is the suggested step.
    let repairable = failed.as_ref().is_some_and(|f| {
        matches!(f.stage(), "test" | "review")
            && matches!(status_of(f).as_str(), "failed" | "blocked")
            && f.attempt() >= 1
            && cause(Some(f)).kind == "findings"
            && cycle_of(f) == run.cycle.value_or(0)
            && !jobs
                .iter()
                .any(|j| matches!(status_of(j).as_str(), "running" | "queued") && j.stage() != "answer")
    });
    if let (true, Some(f)) = (repairable, failed.as_ref()) {
        let label = if f.stage() == "review" {
            "Fix the review findings"
        } else {
            "Fix the failing tests"
        };
        let mut fix = primary(
            call(
                action("repair", label),
                &format!("/api/v1/runs/{}/repair", run.id()),
                json!({"job_id": f.id()}),
            ),
            actions.is_empty(),
        );
        fix.insert(
            "input".into(),
            json!({"name": "instructions", "label": "Anything the agent should know? (optional)", "multiline": true}),
        );
        actions.push(fix);
    }
    if advice.get("available").is_some_and(truthy) {
        let count = advice
            .get("job_ids")
            .and_then(Value::as_array)
            .filter(|ids| !ids.is_empty())
            .map(Vec::len)
            .unwrap_or(1);
        let label = if count > 1 {
            format!("Retry {count} stopped steps")
        } else if progress.total > 1 {
            "Retry this step".to_string()
        } else {
            format!(
                "Retry {}",
                stage_label(text(&advice, "stage"))
                    .map(str::to_lowercase)
                    .unwrap_or_else(|| "stage".to_string())
            )
        };
        actions.push(primary(
            call(
                action("retry", &label),
                &format!("/api/v1/runs/{}/retry", run.id()),
                json!({"job_id": advice.get("job_id").cloned().unwrap_or(Value::Null)}),
            ),
            !repairable && !moved,
        ));
    }
    if kinds.contains("disk")
        || ["authentication", "model", "runtime", "sandbox"]
            .iter()
            .any(|k| kinds.contains(k))
    {
        actions.push(client(action("open-machines", "Check machines"), "open-machines"));
    }
    let has_primary = actions.iter().any(|a| a.get("primary") == Some(&json!(true)));
    actions.push(primary(
        client(action("open-agents", "See what the agent did"), "open-agents"),
        !has_primary,
    ));
    // Starting over discards finished steps, so it is never the suggested next step.
    if string_list(card.get("available_transitions"))
        .iter()
        .any(|t| t == "plan")
    {
        let mut restart = call(
            action("restart", "Start over with a new plan"),
            &format!("{card_path}/move"),
            json!({"lane": "plan"}),
        );
        restart.insert(
            "confirm".into(),
            json!("Kordlet plans this task again from scratch, discarding the steps that already finished. Earlier attempts stay in the history."),
        );
        actions.push(restart);
    }
    actions.push(client(action("edit", "Edit task"), "edit-task"));
    let unavailable = !advice.get("available").is_some_and(truthy);
    if unavailable && !moved {
        // v1 tests the reason's truthiness before it strips the full stop, so a reason of "." still says so.
        let raw_reason = text(&advice, "reason");
        let reason = raw_reason.trim_end_matches('.').to_string();
        if !raw_reason.is_empty() {
            if reason == "Wait for active jobs to finish" {
                explanation.push_str(" Retry becomes available when the running steps finish.");
            } else {
                explanation.push_str(&format!(" Retry isn't available: {reason}."));
            }
        }
    }
    let mut delete = client(action("delete", "Delete task"), "delete-task");
    delete.insert("danger".into(), json!(true));
    actions.push(delete);
    let headline = if let Some((c, _)) = shared {
        c.title.clone().unwrap_or_default()
    } else if causes.len() > 1 {
        format!("{} steps stopped", causes.len())
    } else if progress.total > 1 {
        format!("1 of {} steps stopped", progress.total)
    } else {
        let name = stage_label(&stage).unwrap_or("This task");
        format!("{name}{}", if run_status == "blocked" { " stopped" } else { " failed" })
    };
    let detail_text = {
        let d = detail(run, &stopped);
        if d.is_empty() {
            first(run.summary.as_deref().unwrap_or_default(), 2000)
        } else {
            d
        }
    };
    let mut attention = Map::new();
    attention.insert("level".into(), json!("error"));
    attention.insert("title".into(), json!(headline));
    attention.insert("explanation".into(), json!(explanation));
    attention.insert("detail".into(), json!(detail_text));
    attention.insert(
        "job_id".into(),
        failed.as_ref().map(|f| json!(f.id())).unwrap_or(Value::Null),
    );
    attention.insert(
        "actions".into(),
        Value::Array(actions.into_iter().map(Value::Object).collect()),
    );
    if progress.total > 1 {
        attention.insert(
            "progress".into(),
            json!({"total": progress.total, "stopped": progress.stopped, "finished": progress.finished,
                "running": progress.running, "waiting": progress.waiting}),
        );
    }
    if causes.len() > 1 {
        let items: Vec<Value> = causes
            .iter()
            .map(|(c, job)| {
                json!({"job_id": job.id(), "stage": job.stage(), "step": step_title(job), "machine": step_machine_value(job),
                    "title": c.title, "text": c.text})
            })
            .collect();
        attention.insert("causes".into(), Value::Array(items));
    }
    Some(Value::Object(attention))
}

/// IDEAS-01: the one attention item of an idea whose card stopped (`needs_owner`): retry the card, finish the idea
/// without it, or re-plan the rest, each through `POST /api/v1/brainstorms/<id>/idea`; for its stopped finish card
/// (`stopped.finish`), retry it, re-plan the rest or abandon the idea. An idea of one card made on its own has no
/// re-plan. `None` for any other idea, and while the brainstorm re-plans.
pub fn for_idea(public: &Value) -> Option<Value> {
    let idea = public.get("idea").filter(|i| i.is_object())?;
    let path = format!("/api/v1/brainstorms/{}/idea", text(public, "id"));
    if text(idea, "status") != "needs_owner" || truthy(idea.get("replanning").unwrap_or(&Value::Null)) {
        return None;
    }
    let stopped = idea.get("stopped").filter(|s| s.is_object())?;
    let title = clip(text(stopped, "title"), 120);
    // Why it stopped, and for the idea's pull request what the owner can do about it before choosing.
    let (why, look) = match text(stopped, "because") {
        "trash" => ("was moved to Trash", ""),
        "cancelled" => ("was cancelled", ""),
        "checks_failed" => (
            "has a pull request whose required checks fail, and Kordlet does not fix them automatically (the idea's auto-fix is off or its restarts ran out)",
            " Fix the checks on the idea branch or turn the idea's auto-fix on before you retry.",
        ),
        "not_merged" => (
            "has a pull request whose checks passed, but Kordlet could not merge it",
            " Look at the pull request on GitHub (a merge check may not hold, such as branch protection or a moved target) before you retry.",
        ),
        "checks_pending" => (
            "has a pull request whose required checks have been pending for a day",
            " Check on GitHub why they do not finish; the idea goes on by itself once they do.",
        ),
        _ => ("stopped and has no automatic recovery left", ""),
    };
    // The idea of one card made on its own has no plan to re-plan, and without its card it closes.
    let one_card = text(object_value(public, "origin"), "source") == crate::brainstorm::ORIGIN_CARD;
    let retry = primary(
        call(action("retry", "Retry the card"), &path, json!({"action": "retry"})),
        true,
    );
    let without = |label: &str| {
        call(
            action("finish_without", label),
            &path,
            json!({"action": "finish_without"}),
        )
    };
    let replan = || call(action("replan", "Re-plan the rest"), &path, json!({"action": "replan"}));
    // The finish card is the idea's pull request: it is retried, or the idea is re-planned or abandoned, never
    // finished without (the controller refuses that).
    if truthy(stopped.get("finish").unwrap_or(&Value::Null)) {
        let mut abandon = call(
            action("abandon", "Abandon the idea"),
            &path,
            json!({"action": "abandon"}),
        );
        abandon.insert("danger".into(), json!(true));
        let (actions, explanation) = if one_card {
            (
                vec![retry, abandon],
                format!("“{title}” {why}.{look} Retry it or abandon the idea; the idea waits until you choose."),
            )
        } else {
            (
                vec![retry, replan(), abandon],
                format!(
                    "“{title}” {why}.{look} Retry it, re-plan the rest or abandon the idea; the idea waits until you choose."
                ),
            )
        };
        return Some(
            json!({"level": "error", "title": "The finish card of this idea needs you",
            "explanation": explanation,
            "card_id": stopped.get("card_id").cloned().unwrap_or(Value::Null),
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>()}),
        );
    }
    let (actions, explanation) = if one_card {
        (
            vec![retry, without("Close the idea")],
            format!("“{title}” {why}. Retry it or close the idea; the idea waits until you choose."),
        )
    } else {
        (
            vec![retry, without("Finish without it"), replan()],
            format!(
                "“{title}” {why}. Retry it, finish the idea without it, or re-plan what is left; the idea waits until you choose."
            ),
        )
    };
    Some(json!({"level": "error", "title": "A card of this idea needs you",
        "explanation": explanation,
        "card_id": stopped.get("card_id").cloned().unwrap_or(Value::Null),
        "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>()}))
}

/// v1 `for_draft(manager, draft, public)`: attention for a brainstorm draft, from its public projection. `job` is
/// the failed round the projection's `retry.job_id` names.
pub fn for_draft(view: &dyn View, public: &Value) -> Option<Value> {
    if truthy(public.get("deleted_at").unwrap_or(&Value::Null)) {
        return None;
    }
    if let Some(item) = for_idea(public) {
        return Some(item);
    }
    if text(public, "status") == "committed" {
        return None;
    }
    let path = format!("/api/v1/brainstorms/{}", text(public, "id"));
    let revision = public.get("revision").cloned().unwrap_or(Value::Null);
    let retry = object(public, "retry");
    let retry_available = retry.get("available").is_some_and(truthy);
    if text(public, "status") == "blocked" {
        let job = retry.get("job_id").and_then(Value::as_str).and_then(|id| view.step(id));
        let mut actions: Vec<Map<String, Value>> = Vec::new();
        if retry_available {
            actions.push(primary(
                call(
                    action("retry", "Retry this round"),
                    &format!("{path}/retry"),
                    json!({"revision": revision}),
                ),
                true,
            ));
        }
        actions.push(primary(
            client(action("reply", "Send a new message"), "focus-composer"),
            actions.is_empty(),
        ));
        let mut delete = client(action("delete", "Delete brainstorm"), "delete-brainstorm");
        delete.insert("danger".into(), json!(true));
        actions.push(delete);
        let reason = py_str(retry.get("reason"));
        let base = if job.is_some() {
            explain(job.as_ref())
        } else {
            "The planning round did not finish.".to_string()
        };
        // v1 tests `actions[0]["id"] == "retry"`, which is the same as `retry.available` here.
        let explanation = if !reason.is_empty() && !retry_available {
            format!("{base} Retry isn't available: {reason}.")
        } else {
            base
        };
        return Some(
            json!({"level": "error", "title": "The last planning round failed", "explanation": explanation,
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>()}),
        );
    }
    let answers = object(public, "answers");
    let questions = public
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let unanswered = questions
        .iter()
        .filter(|q| q.get("required").is_some_and(truthy) && !answers.get(text(q, "id")).is_some_and(truthy))
        .count();
    let active = matches!(text(object_value(public, "active_job"), "status"), "queued" | "running");
    if active {
        return Some(
            json!({"level": "info", "title": "The lead agent is working on this round",
            "explanation": "Its reply appears here when it finishes.", "actions": []}),
        );
    }
    if unanswered > 0 {
        let s = if unanswered == 1 { "" } else { "s" };
        return Some(json!({"level": "warning",
            "title": format!("{unanswered} question{s} need{} your answer", if unanswered == 1 { "s" } else { "" }),
            "explanation": "Answer them to let the lead agent finish the plan.",
            "actions": [primary(client(action("answer", &format!("Answer {unanswered} question{s}")), "scroll-questions"), true)]}));
    }
    let tasks = object_value(public, "plan")
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let s = if tasks == 1 { "" } else { "s" };
    if public.get("can_commit").is_some_and(truthy) {
        return Some(json!({"level": "info", "title": format!("Plan ready: {tasks} task{s}"),
            "explanation": "Review or edit the plan, then add it to To do. Nothing runs before you do.",
            "actions": [primary(call(action("commit", &format!("Add {tasks} task{s} to To do")), &format!("{path}/commit"),
                    json!({"revision": revision})), true),
                client(action("edit-plan", "Edit plan"), "edit-plan")]}));
    }
    let blocked = py_str(public.get("commit_blocked_reason"));
    if !blocked.is_empty() {
        return Some(
            json!({"level": "info", "title": "Not ready to add yet", "explanation": format!("{blocked}."),
            "actions": [primary(client(action("reply", "Reply to the lead agent"), "focus-composer"), true)]}),
        );
    }
    None
}

fn object_value<'v>(value: &'v Value, key: &str) -> &'v Value {
    value.get(key).filter(|v| v.is_object()).unwrap_or(&Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::step::Step;
    use crate::view::MemView;

    fn step(doc: Value) -> Step {
        Step::from_v1(&doc).expect("a step document")
    }

    fn failed(result: Value, extra: Value) -> Step {
        let mut doc = json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed", "attempt": 1,
            "machine": "host-a", "harness": "codex", "result": result});
        if let (Some(base), Some(more)) = (doc.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        step(doc)
    }

    #[test]
    fn the_table_answers_every_v1_cause_kind() {
        let kinds = cause_kinds();
        for kind in [
            "disk",
            "output",
            "timeout",
            "quota",
            "hub",
            "authentication",
            "model",
            "network",
            "runtime",
            "sandbox",
            "lease",
            "cancelled",
            "agent",
            "dependency",
            "other",
            "destination",
            "findings",
            "plan",
        ] {
            assert!(kinds.contains(kind), "the table has no row for `{kind}`");
        }
        assert_eq!(kinds.len(), 18, "{kinds:?}");
    }

    #[test]
    fn typed_reasons_and_categories_pick_the_row() {
        let c = cause(Some(&failed(
            json!({"summary": "x", "data": {"failure": {"reason": "disk_full"}}}),
            json!({}),
        )));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref()),
            ("disk", Some("host-a ran out of disk space"))
        );
        assert!(
            c.text
                .starts_with("host-a ran out of disk space while preparing this step")
        );
        let c = cause(Some(&failed(
            json!({"error": "output_limit", "data": {"duration_s": 12.5}}),
            json!({}),
        )));
        assert_eq!(c.kind, "output");
        assert_eq!(c.title.as_deref(), Some("Codex was cut off on host-a"));
        assert!(c.text.contains("stopped Codex after 12 s because"), "{}", c.text);
        let c = cause(Some(&failed(
            json!({"error": "timeout", "data": {"duration_s": 1800}}),
            json!({"stage": "review"}),
        )));
        assert_eq!(c.title.as_deref(), Some("Review ran out of time"));
        assert!(
            c.text.contains("within the step's time limit after 1800 s."),
            "{}",
            c.text
        );
        // A lease that expired is a lease, not a timeout.
        let c = cause(Some(&failed(
            json!({"error": "timeout", "data": {"failure": {"reason": "lease_expired"}}}),
            json!({}),
        )));
        assert_eq!(c.kind, "lease");
        for (category, kind) in [
            ("authentication", "authentication"),
            ("model", "model"),
            ("network", "network"),
            ("runtime", "runtime"),
            ("sandbox", "sandbox"),
            ("dependency", "dependency"),
        ] {
            let c = cause(Some(&failed(
                json!({"summary": "boom", "data": {"failure": {"category": category}}}),
                json!({}),
            )));
            assert_eq!(c.kind, kind);
        }
        let c = cause(Some(&failed(
            json!({"summary": "boom", "data": {"failure": {"category": "network"}}}),
            json!({}),
        )));
        assert_eq!(c.title.as_deref(), Some("Network problem on host-a"));
        assert!(c.text.ends_with("not because of the code: boom"));
    }

    #[test]
    fn the_quota_row_reads_the_reset_time() {
        let message = "You've hit your usage limit. Your limit resets 3pm (Europe/Berlin). Try later";
        let c = cause(Some(&failed(
            json!({"summary": "stopped", "data": {"failure": {"category": "quota", "message": message}}}),
            json!({}),
        )));
        assert_eq!(c.kind, "quota");
        assert!(
            c.text
                .contains("Nothing is wrong with the code. The limit resets 3pm (Europe/Berlin). Retrying now"),
            "{}",
            c.text
        );
        // A provider error that names a limit is a quota stop too; one that does not is not.
        let c = cause(Some(&failed(
            json!({"summary": "Rate limit exceeded", "data": {"failure": {"category": "provider"}}}),
            json!({}),
        )));
        assert_eq!(c.kind, "quota");
        let c = cause(Some(&failed(
            json!({"summary": "bad gateway", "data": {"failure": {"category": "provider"}}}),
            json!({}),
        )));
        assert_eq!(c.kind, "other");
    }

    #[test]
    fn reset_phrases_follow_the_pattern() {
        assert_eq!(
            resets("limit resets 3pm (Europe/Berlin)."),
            Some("3pm (Europe/Berlin)".into())
        );
        assert_eq!(resets("Resets at 9:00 AM; try then"), Some("9:00".into()));
        assert_eq!(resets("resets at 5 pm."), Some("5".into()));
        assert_eq!(resets("reset  twice"), Some(" twice".into()));
        assert_eq!(
            resets("resets 3pm (Europe/Berlin) and more"),
            Some("3pm (Europe/Berlin)".into())
        );
        assert_eq!(resets("it resets on Friday"), Some("Friday".into()));
        assert_eq!(resets("limit reset tomorrow. Bye"), Some("tomorrow".into()));
        assert_eq!(resets("no phrase here"), None);
        assert_eq!(resets("presets 3pm"), None, "a word boundary is required before reset");
    }

    /// Where Python's `re.I` and Rust's Unicode helpers differ (values produced by v1's own pattern).
    #[test]
    fn reset_phrases_match_pythons_ignore_case_rules() {
        // `[A-Z]` under `re.I` is the ASCII letters and four more; "ü" and "É" do not start a new sentence.
        assert_eq!(resets("resets 3pm über. x"), Some("3pm über".into()));
        assert_eq!(resets("resets 3pm Éclair. x"), Some("3pm Éclair".into()));
        assert_eq!(resets("resets 3pm İx alles."), Some("3pm".into()));
        assert_eq!(resets("resets 3pm ıx alles."), Some("3pm".into()));
        assert_eq!(resets("resets 3pm ſx alles."), Some("3pm".into()));
        assert_eq!(resets("resets 3pm \u{212a}x alles."), Some("3pm".into()));
        // A character whose full lowercase mapping is longer elsewhere in the text does not stop "Resets" matching.
        assert_eq!(resets("İstanbul limit Resets 3pm. later"), Some("3pm".into()));
        assert_eq!(resets("RESETS 5pm."), Some("5pm".into()));
        assert_eq!(resets("reſets 3pm. later"), Some("3pm".into()), "ſ folds to s");
    }

    #[test]
    fn compatibility_rows_read_steps_imported_without_a_typed_reason() {
        let c = cause(Some(&failed(
            json!({"summary": "write failed: No space left on device"}),
            json!({}),
        )));
        assert_eq!(c.kind, "disk");
        let c = cause(Some(&failed(json!({"summary": "Hub lock busy"}), json!({}))));
        assert_eq!(c.kind, "hub");
        let c = cause(Some(&failed(
            json!({"summary": "agent ended: no final result"}),
            json!({}),
        )));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref()),
            ("agent", Some("Codex stopped without finishing"))
        );
        let c = cause(Some(&failed(
            json!({"summary": "Interrupted: cancelled by owner"}),
            json!({}),
        )));
        assert_eq!(c.kind, "cancelled");
        let c = cause(Some(&failed(json!({"summary": "Worker lease expired"}), json!({}))));
        assert_eq!(c.kind, "lease");
    }

    #[test]
    fn stage_rows_cover_review_test_merge_and_the_fall_through() {
        let review = |result| cause(Some(&failed(result, json!({"stage": "review"}))));
        let c = review(json!({"summary": "Reviewed exact tested head 0123456789abcdef. Missing null check."}));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref()),
            ("findings", Some("Review asked for changes"))
        );
        assert_eq!(c.text, "The independent review asked for changes: Missing null check.");
        let c = review(json!({"summary": "Invalid worker evidence: nope"}));
        assert_eq!(c.title.as_deref(), Some("Couldn't read the review's verdict"));
        let c = review(json!({"data": {"failure": {"reason": "review_verdict_unreadable"}}}));
        assert_eq!(c.kind, "agent");
        let c = cause(Some(&failed(json!({"summary": "2 failed"}), json!({"stage": "test"}))));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref()),
            ("findings", Some("Tests failed"))
        );
        let c = cause(Some(&failed(
            json!({"summary": "x", "data": {"failure": {"category": "configuration"}}}),
            json!({"stage": "test"}),
        )));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref(), c.text.as_str()),
            ("other", Some("Tests couldn't run"), "x")
        );
        let merge = failed(
            json!({"error": "destination_changed"}),
            json!({"stage": "merge", "target_branch": "release"}),
        );
        let c = cause(Some(&merge));
        assert_eq!(
            (c.kind.as_str(), c.title.as_deref()),
            ("destination", Some("release moved before the merge"))
        );
        let c = cause(Some(&failed(
            json!({"error": "invalid_plan", "summary": ""}),
            json!({"stage": "plan"}),
        )));
        assert_eq!(c.kind, "plan");
        assert_eq!(c.text, "The planner's task list wasn't valid: no details.");
        let c = cause(Some(&failed(json!({}), json!({}))));
        assert_eq!(
            (c.kind.as_str(), c.title, c.text.as_str()),
            ("other", None, "This step did not finish.")
        );
        assert_eq!(cause(None).kind, "other");
        assert_eq!(explain(None), "This step did not finish.");
    }

    #[test]
    fn first_collapses_clips_and_drops_the_reviewed_lead_in() {
        assert_eq!(first("  a \n\t b  ", 50), "a b");
        assert_eq!(first("Reviewed tested snapshot abcdef0123. Fine", 50), "Fine");
        assert_eq!(
            first("Reviewed tested head abc. Fine", 50),
            "Reviewed tested head abc. Fine"
        );
        assert_eq!(first("abcdefghij", 5), "abcd…");
        assert_eq!(first("abc def ghi", 8), "abc def…");
        assert_eq!(first("", 5), "");
    }

    fn base_view() -> MemView {
        let mut view = MemView::new();
        view.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "status": "blocked", "cycle": 0,
            "summary": "Stopped", "card_id": "card-1"}),
            )
            .expect("a run"),
        );
        view
    }

    fn advice(_: &dyn View, _: &Config, _: &Run, _: TsUs) -> Value {
        json!({"available": true, "job_id": "job-1", "stage": "implement"})
    }

    #[test]
    fn a_blocked_card_gets_retry_as_the_suggested_step_and_never_start_over() {
        let mut view = base_view();
        view.put(&failed(
            json!({"summary": "ran out", "error": "timeout"}),
            json!({"cycle": 0}),
        ));
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "implement", "available_transitions": ["plan"]});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(attention["level"], "error");
        assert_eq!(attention["title"], "Implementation ran out of time");
        let actions = attention["actions"].as_array().expect("actions");
        let ids: Vec<&str> = actions.iter().map(|a| a["id"].as_str().unwrap_or_default()).collect();
        assert_eq!(ids, ["retry", "open-agents", "restart", "edit", "delete"]);
        let marked: Vec<&str> = actions
            .iter()
            .filter(|a| a["primary"] == json!(true))
            .map(|a| a["id"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(marked, ["retry"], "exactly one primary action, and not the restart");
        assert_eq!(actions[2]["body"], json!({"lane": "plan"}));
        assert!(actions[2].get("primary").is_none());
        assert_eq!(attention["job_id"], "job-1");
        assert!(
            attention["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("Implementation: timeout (host-a, codex, attempt 1)")
        );
    }

    #[test]
    fn without_retry_the_open_agents_action_is_the_primary_one() {
        let mut view = base_view();
        view.put(&failed(json!({"summary": "ran out", "error": "timeout"}), json!({})));
        let run = view.run("run-1").expect("run");
        let none = |_: &dyn View, _: &Config, _: &Run, _: TsUs| json!({"available": false, "reason": "Wait for active jobs to finish"});
        let card = json!({"id": "card-1", "lane": "implement"});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &none).expect("attention");
        let actions = attention["actions"].as_array().expect("actions");
        assert!(actions.iter().all(|a| a["id"] != "retry"));
        let open = actions.iter().find(|a| a["id"] == "open-agents").expect("open-agents");
        assert_eq!(open["primary"], true);
        assert!(
            attention["explanation"]
                .as_str()
                .unwrap_or_default()
                .ends_with("Retry becomes available when the running steps finish.")
        );
    }

    #[test]
    fn findings_make_the_fix_the_primary_action() {
        let mut view = base_view();
        view.put(&failed(
            json!({"summary": "2 failed"}),
            json!({"stage": "test", "cycle": 0}),
        ));
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "test"});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        let actions = attention["actions"].as_array().expect("actions");
        assert_eq!(actions[0]["id"], "repair");
        assert_eq!(actions[0]["label"], "Fix the failing tests");
        assert_eq!(actions[0]["primary"], true);
        assert_eq!(actions[1]["id"], "retry");
        assert_eq!(actions[1]["primary"], false);
        assert_eq!(attention["title"], "Tests failed");
    }

    #[test]
    fn a_moved_destination_offers_the_update_first() {
        let mut view = base_view();
        view.put(&failed(
            json!({"error": "destination_changed"}),
            json!({"stage": "merge", "cycle": 0}),
        ));
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "merge"});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        let actions = attention["actions"].as_array().expect("actions");
        assert_eq!(actions[0]["id"], "update-destination");
        assert_eq!(actions[0]["path"], "/api/v1/runs/run-1/update-destination");
        assert_eq!(actions[0]["primary"], true);
        assert_eq!(actions[1]["primary"], false);
    }

    #[test]
    fn several_stopped_steps_are_counted_and_listed() {
        let mut view = base_view();
        for (id, machine) in [("job-1", "host-a"), ("job-2", "host-b")] {
            let mut doc = json!({"id": id, "run_id": "run-1", "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0,
                "machine": machine, "harness": "claude", "result": {"summary": "boom", "data": {"failure": {"category": "network"}}}});
            doc["completed_at"] = json!(format!("2026-01-01T00:00:0{}Z", if id == "job-1" { 1 } else { 2 }));
            view.put(&step(doc));
        }
        view.put(&step(json!({"id": "job-3", "run_id": "run-1", "stage": "implement", "status": "succeeded", "cycle": 0, "attempt": 1})));
        view.put(&step(json!({"id": "job-4", "run_id": "run-1", "stage": "implement", "status": "queued", "cycle": 0, "attempt": 0})));
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "implement"});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(
            attention["title"], "Network problem on host-a",
            "one shared kind with a title keeps its own wording"
        );
        assert!(
            attention["explanation"]
                .as_str()
                .unwrap_or_default()
                .starts_with("2 of 4 implementation steps stopped. 1 finished and is kept.")
        );
        assert!(
            attention["explanation"]
                .as_str()
                .unwrap_or_default()
                .contains("1 step hasn't started yet and start when you retry.")
        );
        assert_eq!(
            attention["progress"],
            json!({"total": 4, "stopped": 2, "finished": 1, "running": 0, "waiting": 1})
        );
        assert_eq!(attention["causes"].as_array().map(Vec::len), Some(2));
    }

    /// v1 gives `machine: None` for a step with neither a machine nor a worker, and says "Retry isn't available: ."
    /// for a reason that is only a full stop (it tests the reason before it strips the stop).
    #[test]
    fn a_cause_without_a_machine_is_null_and_a_lone_full_stop_reason_is_still_said() {
        let mut view = base_view();
        for (id, at) in [("job-1", "01"), ("job-2", "02")] {
            view.put(&step(
                json!({"id": id, "run_id": "run-1", "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0,
                "harness": "claude", "completed_at": format!("2026-01-01T00:00:{at}Z"), "worker_id": null,
                "result": {"summary": "boom", "data": {"failure": {"category": "network"}}}}),
            ));
        }
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "implement"});
        let dot = |_: &dyn View, _: &Config, _: &Run, _: TsUs| json!({"available": false, "reason": "."});
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &dot).expect("attention");
        for cause in attention["causes"].as_array().expect("causes") {
            assert!(cause["machine"].is_null(), "{cause}");
        }
        assert!(
            attention["explanation"]
                .as_str()
                .unwrap_or_default()
                .ends_with(" Retry isn't available: ."),
            "{}",
            attention["explanation"]
        );
        // A named worker still names the cause, and a machine wins over it.
        view.put(&step(
            json!({"id": "job-1", "run_id": "run-1", "stage": "implement", "status": "failed", "attempt": 1, "cycle": 0,
            "harness": "claude", "completed_at": "2026-01-01T00:00:01Z", "worker_id": "worker-1",
            "result": {"summary": "boom", "data": {"failure": {"category": "network"}}}}),
        ));
        let attention = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &dot).expect("attention");
        let machines: Vec<Value> = attention["causes"]
            .as_array()
            .expect("causes")
            .iter()
            .map(|c| c["machine"].clone())
            .collect();
        assert!(
            machines.contains(&json!("worker-1")) && machines.contains(&Value::Null),
            "{machines:?}"
        );
    }

    /// A card with one step cut off while its siblings still run: the cause is the worker's, not the agent's last
    /// words, and the explanation says what happens to the rest of the stage.
    #[test]
    fn one_stopped_step_beside_running_ones_says_what_happens_next() {
        let mut view = MemView::new();
        view.put(
            &Run::from_v1(
                &json!({"id": "run-1", "project": "demo", "status": "blocked", "cycle": 0,
                "recovery": {"reason_code": "recovery_target_unavailable", "job_id": "job-clip",
                    "summary": "No authorized worker became available for recovery"}}),
            )
            .expect("a run"),
        );
        view.put(&step(
            json!({"id": "job-clip", "run_id": "run-1", "stage": "implement", "title": "clip",
            "status": "blocked", "attempt": 1, "cycle": 0, "machine": "win", "harness": "claude",
            "result": {"ok": false, "error": "output_limit",
                "summary": "I'll inspect the current tests, then send the parent exact test cases.",
                "data": {"duration_s": 72.8}}}),
        ));
        for (id, status, attempt) in [
            ("job-wire", "running", 1),
            ("job-engine", "queued", 0),
            ("job-docs", "queued", 0),
        ] {
            view.put(&step(
                json!({"id": id, "run_id": "run-1", "stage": "implement", "title": id,
                "status": status, "attempt": attempt, "cycle": 0}),
            ));
        }
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1", "lane": "implement", "available_transitions": ["plan"]});
        let advice = |_: &dyn View, _: &Config, _: &Run, _: TsUs| json!({"available": true, "job_id": "job-clip", "stage": "implement"});
        let a = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "Claude was cut off on win");
        let explanation = a["explanation"].as_str().unwrap_or_default();
        assert!(
            explanation.starts_with("“clip” stopped. The worker on win stopped Claude after 73 s"),
            "{explanation}"
        );
        assert!(
            !explanation.contains("send the parent"),
            "the agent's last words are not the cause"
        );
        assert!(explanation.contains("1 other step is still running"), "{explanation}");
        assert!(
            explanation.contains("2 steps haven't started yet and start when you retry"),
            "{explanation}"
        );
        assert_eq!(
            a["progress"],
            json!({"total": 4, "stopped": 1, "finished": 0, "running": 1, "waiting": 2})
        );
        let actions = a["actions"].as_array().expect("actions");
        let retry = actions.iter().find(|x| x["id"] == "retry").expect("retry");
        assert_eq!(
            (retry["label"].as_str(), retry["primary"].as_bool()),
            (Some("Retry this step"), Some(true))
        );
        assert_eq!(retry["body"], json!({"job_id": "job-clip"}));
        let restart = actions.iter().find(|x| x["id"] == "restart").expect("restart");
        assert!(restart.get("primary").is_none_or(|p| p == &json!(false)));
        assert!(
            a["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("clip: output_limit (win, claude, attempt 1)"),
            "{}",
            a["detail"]
        );
        assert!(
            a["explanation"]
                .as_str()
                .unwrap_or_default()
                .contains("Kordlet tried to hand the step")
        );
    }

    #[test]
    fn pending_approvals_and_linked_repairs_come_before_the_failure() {
        let mut view = MemView::new();
        view.put(&Run::from_v1(&json!({"id": "run-1", "status": "blocked",
            "approvals": [{"id": "approval-1", "status": "pending", "environment": "production", "head": "0123456789abcdef"}]})).expect("run"));
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1"});
        let a = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "Production deploy is waiting for you");
        assert_eq!(
            a["explanation"],
            "Staging is healthy. Approve to deploy `0123456789ab` to production."
        );
        assert_eq!(a["actions"][0]["body"], json!({"decision": "approve"}));
        assert_eq!(a["actions"][1]["body"], json!({"decision": "reject"}));
        let mut view = MemView::new();
        view.put(
            &Run::from_v1(&json!({"id": "run-2", "status": "blocked", "summary": "S",
            "ci_recovery": {"status": "running", "reason_code": "destination_update", "summary": "Rebasing"}}))
            .expect("run"),
        );
        let run = view.run("run-2").expect("run");
        let a = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(
            (a["level"].as_str(), a["title"].as_str()),
            (Some("info"), Some("Bringing the change up to date"))
        );
        assert_eq!(
            a["explanation"],
            "The target branch moved on after this change passed its tests and review, so an agent is merging the \
             newer target branch in and fixing any conflicts in a linked task. Fresh tests and review run there, \
             then it merges."
        );
        // DEST-UPDATE-VIEW-01: the notice names the branch and opens the update task's own card, never as primary.
        view.put(&Run::from_v1(&json!({"id": "run-3", "status": "running", "card_id": "card-update"})).expect("run"));
        view.put(
            &Run::from_v1(
                &json!({"id": "run-4", "status": "blocked", "summary": "S", "target_branch": "releases/v1.8.0",
                "ci_recovery": {"status": "running", "reason_code": "destination_update", "run_id": "run-3"}}),
            )
            .expect("run"),
        );
        let run = view.run("run-4").expect("run");
        let a = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert!(
            a["explanation"]
                .as_str()
                .unwrap()
                .starts_with("releases/v1.8.0 moved on after this change passed its tests and review"),
            "{a}"
        );
        assert_eq!(
            a["actions"][0],
            json!({"id": "open-linked", "label": "Open the update task", "client": "open-linked-task",
                "card_id": "card-update"})
        );
        assert_eq!(a["actions"][1]["id"], "open-agents");
        assert!(
            a["actions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|x| x.get("primary").is_none())
        );
        let run = view.run("run-2").expect("run");
        // Nothing for a card in Trash or a read-only one.
        let trashed = json!({"id": "card-1", "deleted_at": "2026-01-01T00:00:00Z"});
        assert!(for_card(&view, &Config::default(), &trashed, Some(&run), TsUs(0), &advice).is_none());
    }

    // DEST-UPDATE-01: a card whose merge found its branch moved while another change merged into it waits its turn.
    // The notice names the change ahead and the branch, says what happens then, and opens the task ahead; nothing is
    // primary, nothing waits on the owner, and the stopped merge offers no "Bring up to date and merge" meanwhile.
    #[test]
    fn a_card_waiting_for_another_merge_names_it_and_opens_it() {
        let mut view = MemView::new();
        view.put(&crate::entities::card::Card::from_v1(&json!({"id": "card-b", "title": "Other task"})).expect("card"));
        view.put(
            &Run::from_v1(&json!({"id": "run-1", "status": "blocked", "summary": "S", "target_branch": "release",
                "ci_recovery": {"status": "waiting", "reason_code": "destination_update_waiting",
                    "target_branch": "releases/v1.8.0", "waiting_before": 1,
                    "merge_run_id": "run-1", "merge_job_id": "job-merge",
                    "waiting_for": {"run_id": "run-b", "card_id": "card-b", "title": "Other task", "in_flight": true}}}))
            .expect("run"),
        );
        let run = view.run("run-1").expect("run");
        let card = json!({"id": "card-1"});
        let a = for_card(&view, &Config::default(), &card, Some(&run), TsUs(0), &advice).expect("attention");
        assert_eq!(
            (a["level"].as_str(), a["title"].as_str()),
            (Some("info"), Some("Waiting for another merge"))
        );
        assert_eq!(
            a["explanation"],
            "releases/v1.8.0 moved on after this change passed its tests and review. 'Other task' is merging into \
             releases/v1.8.0 first, and 1 other waiting change goes before this one. Then an agent brings this change \
             up to date with releases/v1.8.0 as it is then, in a linked task, and fresh tests and review run there \
             before it merges. One change is brought up to date at a time per branch, so the updates do not go stale \
             on each other; you can bring it up to date now instead."
        );
        assert_eq!(
            a["actions"][0],
            json!({"id": "open-linked", "label": "Open the task ahead", "client": "open-linked-task", "card_id": "card-b"})
        );
        // The owner can skip the queue.
        assert_eq!(
            a["actions"][1],
            json!({"id": "update-destination", "label": "Bring up to date and merge", "method": "POST",
                   "path": "/api/v1/runs/run-1/update-destination", "body": {"job_id": "job-merge"}})
        );
        assert_eq!(a["actions"][2]["id"], "open-agents");
        assert!(
            a["actions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|x| x.get("primary").is_none())
        );
        let job = Step::from_v1(
            &json!({"id": "job-merge", "run_id": "run-1", "stage": "merge", "status": "failed",
            "cycle": 0, "result": {"ok": false, "error": "destination_changed"}}),
        )
        .expect("step");
        assert!(!stopped_by_moved_destination(&run, &job));
    }

    #[test]
    fn a_waiting_card_names_the_held_prerequisite() {
        let mut view = MemView::new();
        view.put(
            &crate::entities::card::Card::from_v1(&json!({"id": "card-a", "title": "Earlier", "lane": "plan",
            "deleted_at": "2026-01-01T00:00:00Z"}))
            .expect("card"),
        );
        view.put(
            &crate::entities::card::Card::from_v1(&json!({"id": "card-b", "title": "Middle", "lane": "plan",
            "depends_on_cards": ["card-a"]}))
            .expect("card"),
        );
        let card = json!({"id": "card-c", "status": "waiting_dependencies", "depends_on_cards": ["card-b"]});
        let a = for_card(&view, &Config::default(), &card, None, TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "An earlier task is in Trash");
        assert!(
            a["explanation"]
                .as_str()
                .unwrap_or_default()
                .starts_with("This task waits on a task that builds on “Earlier”")
        );
        // The task between them is the one that goes on without it; restoring the earlier task is the other way.
        assert_eq!(
            (a["actions"][0]["id"].as_str(), a["actions"][0]["label"].as_str()),
            (Some("start-without-waiting"), Some("Start “Middle” without waiting"))
        );
        assert_eq!(a["actions"][0]["path"], "/api/v1/cards/card-b/start-without-waiting");
        assert_eq!(a["actions"][0]["body"], json!({"prerequisite": "card-a"}));
        assert_eq!(a["actions"][0]["primary"], true);
        assert_eq!(a["actions"][1]["path"], "/api/v1/cards/card-a/restore");
        assert!(a["actions"][1].get("primary").is_none());
        // An empty chain just waits.
        let plain = json!({"id": "card-d", "status": "waiting_dependencies", "depends_on_cards": ["card-missing"]});
        let a = for_card(&view, &Config::default(), &plain, None, TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "Waiting for earlier tasks");
        assert!(
            for_card(
                &view,
                &Config::default(),
                &json!({"id": "card-e", "status": "ready"}),
                None,
                TsUs(0),
                &advice
            )
            .is_none()
        );
    }

    #[test]
    fn a_waiting_card_whose_earlier_task_was_cancelled_offers_to_start_without_waiting() {
        let mut view = MemView::new();
        let put_card = |view: &mut MemView, doc: Value| {
            view.put(&crate::entities::card::Card::from_v1(&doc).expect("card"));
        };
        let put_run = |view: &mut MemView, id: &str, status: &str| {
            view.put(&Run::from_v1(&json!({"id": id, "project": "demo", "status": status})).expect("run"));
        };
        put_card(
            &mut view,
            json!({"id": "card-a", "title": "Earlier", "lane": "implement", "run_id": "run-a"}),
        );
        put_run(&mut view, "run-a", "cancelled");
        let card = json!({"id": "card-c", "title": "Later", "status": "waiting_dependencies", "target_branch": "main",
            "depends_on_cards": ["card-a"]});
        let a = for_card(&view, &Config::default(), &card, None, TsUs(0), &advice).expect("attention");
        assert_eq!(
            (a["level"].as_str(), a["title"].as_str()),
            (Some("warning"), Some("An earlier task was cancelled"))
        );
        assert_eq!(
            a["explanation"],
            "This task builds on “Earlier”, which was cancelled, so it can't start. Start without waiting builds it on \
             `main` as it is now, without anything that task left unmerged."
        );
        let start = &a["actions"][0];
        assert_eq!(
            (start["id"].as_str(), start["label"].as_str(), start["method"].as_str()),
            (
                Some("start-without-waiting"),
                Some("Start without waiting"),
                Some("POST")
            )
        );
        assert_eq!(start["path"], "/api/v1/cards/card-c/start-without-waiting");
        assert_eq!(start["body"], json!({"prerequisite": "card-a"}));
        assert_eq!(start["primary"], true);
        assert!(
            start["confirm"]
                .as_str()
                .unwrap_or_default()
                .contains("can't be put back")
        );
        assert_eq!(a["actions"][1]["id"], "delete");
        assert_eq!(a["actions"].as_array().map(Vec::len), Some(2));
        // Without a target branch the card builds on its project's branch.
        let mut loose = card.clone();
        loose["target_branch"] = Value::Null;
        let a = for_card(&view, &Config::default(), &loose, None, TsUs(0), &advice).expect("attention");
        assert!(
            a["explanation"]
                .as_str()
                .unwrap_or_default()
                .contains("on its project's branch as it is now")
        );
        // A Done card is not held, whatever its run says; nor is one whose run goes on.
        put_card(
            &mut view,
            json!({"id": "card-a", "title": "Earlier", "lane": "done", "run_id": "run-a"}),
        );
        let a = for_card(&view, &Config::default(), &card, None, TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "Waiting for earlier tasks");
        put_card(
            &mut view,
            json!({"id": "card-a", "title": "Earlier", "lane": "implement", "run_id": "run-a"}),
        );
        put_run(&mut view, "run-a", "implementing");
        let a = for_card(&view, &Config::default(), &card, None, TsUs(0), &advice).expect("attention");
        assert_eq!(a["title"], "Waiting for earlier tasks");
    }

    #[test]
    fn recovery_texts_come_from_the_table() {
        let run = |recovery: Value| Run::from_v1(&json!({"id": "run-1", "recovery": recovery})).expect("run");
        assert_eq!(
            recovery_text(&run(json!({"reason_code": "elapsed_budget_exhausted"}))),
            "Automatic recovery ran out of its time budget, so it stopped retrying."
        );
        assert_eq!(
            recovery_text(&run(
                json!({"reason_code": "cost_budget_exhausted", "observed_cost_usd": 1.234, "cost_limit_usd": 5})
            )),
            "This task's agents have used about $1.23 of its $5 cost limit (pay-per-use API charges), so automatic recovery stopped."
        );
        assert_eq!(
            recovery_text(&run(json!({"reason_code": "cost_budget_exhausted"}))),
            "This task's agents have used its cost limit (pay-per-use API charges), so automatic recovery stopped."
        );
        assert_eq!(
            recovery_text(&run(
                json!({"reason_code": "recovery_configuration_or_checkpoint_invalid", "detail": "bad bundle."})
            )),
            "Automatic recovery couldn't check this step's saved progress (bad bundle), so it stopped instead of retrying."
        );
        assert_eq!(
            recovery_text(&run(
                json!({"reason_code": "recovery_configuration_or_checkpoint_invalid"})
            )),
            "Automatic recovery couldn't check this step's saved progress, so it stopped instead of retrying."
        );
        assert_eq!(recovery_text(&run(json!({"reason_code": "unknown"}))), "");
        assert_eq!(python_g(5.0), "5");
        assert_eq!(python_g(2.5), "2.5");
        assert_eq!(python_g(0.0001), "0.0001");
        assert_eq!(python_g(1234567.0), "1.23457e+06");
    }

    fn draft(extra: Value) -> Value {
        let mut base = json!({"id": "brainstorm-1", "status": "needs_answers", "revision": 3, "questions": [], "answers": {},
            "plan": null, "can_commit": false, "commit_blocked_reason": null, "retry": {"available": false, "job_id": null}});
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        base
    }

    #[test]
    fn a_draft_shows_its_state_and_the_one_action_that_moves_it() {
        let view = MemView::new();
        let q = |id: &str, required: bool| json!({"id": id, "required": required});
        let a = for_draft(
            &view,
            &draft(json!({"questions": [q("a", true), q("b", true), q("c", false)], "answers": {"a": "x"}})),
        )
        .expect("attention");
        assert_eq!(a["title"], "1 question needs your answer");
        assert_eq!(a["actions"][0]["label"], "Answer 1 question");
        let a = for_draft(&view, &draft(json!({"questions": [q("a", true), q("b", true)]}))).expect("attention");
        assert_eq!(a["title"], "2 questions need your answer");
        let a = for_draft(
            &view,
            &draft(json!({"status": "thinking", "active_job": {"status": "running"}})),
        )
        .expect("attention");
        assert_eq!(a["title"], "The lead agent is working on this round");
        let ready =
            draft(json!({"status": "ready", "can_commit": true, "plan": {"tasks": [{"id": "a"}, {"id": "b"}]}}));
        let a = for_draft(&view, &ready).expect("attention");
        assert_eq!(a["title"], "Plan ready: 2 tasks");
        assert_eq!(a["actions"][0]["path"], "/api/v1/brainstorms/brainstorm-1/commit");
        assert_eq!(a["actions"][0]["body"], json!({"revision": 3}));
        let a = for_draft(
            &view,
            &draft(json!({"commit_blocked_reason": "Ask the main brain for a task plan first"})),
        )
        .expect("attention");
        assert_eq!(a["explanation"], "Ask the main brain for a task plan first.");
        assert!(for_draft(&view, &draft(json!({}))).is_none());
        assert!(for_draft(&view, &draft(json!({"status": "committed"}))).is_none());
        assert!(
            for_draft(
                &view,
                &draft(json!({"deleted_at": "2026-01-01T00:00:00Z", "status": "blocked"}))
            )
            .is_none()
        );
    }

    #[test]
    fn a_blocked_draft_explains_the_failed_round_and_offers_retry_when_it_can() {
        let mut view = MemView::new();
        view.put(&failed(
            json!({"summary": "ran out", "error": "timeout"}),
            json!({"id": "job-9", "stage": "brainstorm"}),
        ));
        let blocked = |retry: Value| draft(json!({"status": "blocked", "retry": retry}));
        let a = for_draft(&view, &blocked(json!({"available": true, "job_id": "job-9"}))).expect("attention");
        assert_eq!(a["title"], "The last planning round failed");
        assert_eq!(a["actions"][0]["id"], "retry");
        assert_eq!(a["actions"][0]["primary"], true);
        assert_eq!(a["actions"][1]["primary"], false);
        assert_eq!(a["actions"][2]["danger"], true);
        let a = for_draft(
            &view,
            &blocked(json!({"available": false, "job_id": "job-9", "reason": "No failed planning round is available"})),
        )
        .expect("attention");
        assert_eq!(a["actions"][0]["id"], "reply");
        assert_eq!(a["actions"][0]["primary"], true);
        assert!(
            a["explanation"]
                .as_str()
                .unwrap_or_default()
                .ends_with("Retry isn't available: No failed planning round is available.")
        );
        let a = for_draft(&view, &blocked(json!({"available": false, "job_id": null}))).expect("attention");
        assert_eq!(a["explanation"], "The planning round did not finish.");
    }

    // A running task whose queued step waits past the rehome window for an agent no online machine runs says so,
    // instead of reading as queued forever; before the window, nothing needs the owner.
    #[test]
    fn a_step_waiting_for_an_agent_no_machine_runs_needs_the_owner() {
        let at = 1_800_000_000;
        let mut view = MemView::new();
        view.put(
            &Run::from_v1(&json!({"id": "run-1", "project": "demo", "status": "planning", "card_id": "card-1"}))
                .expect("a run"),
        );
        view.put(&step(
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "plan",
            "status": "queued", "harness": "paseo", "requirements": {},
            "created_at": crate::sched::fallback::v1_now(TsUs::from_secs(at))}),
        ));
        let worker = |seen: i64| {
            crate::entities::worker::Worker::from_v1(&json!({"id": "codex-node", "machine": "host-a",
                "harnesses": ["codex"], "projects": ["demo"], "last_seen": seen}))
            .expect("a worker")
        };
        view.put(&worker(at + 599));
        let card = json!({"id": "card-1", "lane": "plan", "status": "planning"});
        let run = view.run("run-1").expect("run");
        let config = Config::default();
        assert!(for_card(&view, &config, &card, Some(&run), TsUs::from_secs(at + 599), &advice).is_none());
        view.put(&worker(at + 600));
        let a = for_card(&view, &config, &card, Some(&run), TsUs::from_secs(at + 600), &advice).expect("attention");
        assert_eq!(a["level"], "warning");
        assert_eq!(a["title"], "No online machine runs Paseo");
        assert_eq!(
            a["explanation"],
            "No online machine runs Paseo for this project, so the planning step has waited 10 minutes. Start Paseo \
             on a machine that works on this project, or allow another agent those machines run in Edit project."
        );
        assert_eq!(a["job_id"], "job-1");
        assert_eq!(a["actions"][0]["client"], "open-machines");
    }

    #[test]
    fn titles_and_text_helpers_follow_python() {
        assert_eq!(title("production"), "Production");
        assert_eq!(title("my-env 2nd"), "My-Env 2Nd");
        assert_eq!(capitalize("nETWORK"), "Network");
        assert_eq!(py_str(Some(&json!(0))), "");
        assert_eq!(py_str(Some(&json!(7))), "7");
        assert_eq!(clip("héllo", 3), "hél");
        assert_eq!(round_half_even(2.5), 2);
        assert_eq!(round_half_even(3.5), 4);
        assert_eq!(round_half_even(12.5), 12);
        assert_eq!(round_half_even(1799.6), 1800);
    }

    // COMPUTER-USE-REQUEST-01: a card whose computer use waits shows why and where the owner acts: no machine covers
    // it (Machines), app approvals wait (Approvals), an app was declined or an agent cannot settle the lists (Machines
    // and Edit task), or the request itself waits for the owner's approval. Nothing waiting, nothing shown.
    #[test]
    fn a_cards_computer_use_wait_is_shown_with_where_the_owner_acts() {
        let view = MemView::new();
        let none = |_: &dyn View, _: &Config, _: &Run, _: TsUs| json!({"available": false});
        let shown = |cu: Value| {
            let card = json!({"id": "card-1", "lane": "plan", "computer_use": cu});
            for_card(&view, &Config::default(), &card, None, TsUs(0), &none)
        };
        let waiting = |reason: &str, names: Value| {
            json!({"state": "pending", "pending": null, "waiting": {"reason": reason, "names": names,
                "message": "Waiting for your approval to use Safari on host-a", "job_id": "job-1"}})
        };
        let first_action = |a: &Value| a["actions"][0]["client"].clone();
        let a = shown(waiting("no_coverage", json!([]))).unwrap();
        assert_eq!(
            (&a["title"], &a["job_id"], first_action(&a)),
            (
                &json!("No machine can use the computer for this task"),
                &json!("job-1"),
                json!("open-machines")
            )
        );
        let a = shown(waiting("apps_pending", json!(["Safari"]))).unwrap();
        assert_eq!(
            (&a["title"], first_action(&a)),
            (&json!("Waiting for your approval to use apps"), json!("open-approvals"))
        );
        assert!(
            a["explanation"]
                .as_str()
                .unwrap()
                .starts_with("Waiting for your approval to use Safari on host-a.")
        );
        let a = shown(waiting("app_declined", json!(["Safari"]))).unwrap();
        assert_eq!(
            (&a["title"], first_action(&a), &a["actions"][1]["client"]),
            (
                &json!("You declined Safari"),
                json!("open-machines"),
                &json!("edit-task")
            )
        );
        let a = shown(waiting("cannot_settle", json!(["example.com"]))).unwrap();
        assert_eq!(a["title"], json!("No machine can approve what this task lists"));
        let a = shown(json!({"state": "pending", "waiting": null,
            "pending": {"level": "desktop", "requested_by": "brain:b"}}))
        .unwrap();
        assert_eq!(
            (&a["level"], &a["title"], first_action(&a)),
            (
                &json!("info"),
                &json!("Computer use waits for your approval"),
                json!("open-approvals")
            )
        );
        assert!(
            a["explanation"]
                .as_str()
                .unwrap()
                .starts_with("brain:b asked for Desktop computer use")
        );
        assert_eq!(
            shown(json!({"state": "in_force", "waiting": null, "pending": null})),
            None
        );
        assert_eq!(shown(Value::Null), None);
    }

    // IDEAS-FIX-04 (4): the attention item of an idea whose finish card waits on its pull request names the real
    // reason and what to look at, as the hub and the phone do, not "no automatic recovery left".
    #[test]
    fn a_stopped_finish_card_names_why_its_pull_request_waits() {
        let item = |because: &str| {
            let public = json!({"id": "draft-1", "origin": {"source": "brainstorm"}, "idea": {"status": "needs_owner",
                "stopped": {"card_id": "card-9", "title": "Finish: Add login", "because": because, "finish": true}}});
            let item = for_idea(&public).expect("an attention item");
            text(&item, "explanation").to_string()
        };
        for (because, why, look) in [
            ("checks_failed", "required checks fail", "turn the idea's auto-fix on"),
            (
                "not_merged",
                "Kordlet could not merge it",
                "Look at the pull request on GitHub",
            ),
            ("checks_pending", "pending for a day", "goes on by itself once they do"),
        ] {
            let said = item(because);
            assert!(said.contains(why) && said.contains(look), "{because}: {said}");
            assert!(!said.contains("no automatic recovery left"), "{because}: {said}");
            assert!(said.ends_with("Retry it, re-plan the rest or abandon the idea; the idea waits until you choose."));
        }
        assert!(item("failed").contains("stopped and has no automatic recovery left"));
    }
}
