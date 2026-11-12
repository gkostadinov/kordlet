//! Bounded operational facts for read-only questions and concise status replies (v1
//! `swarmhub/question_evidence.py`).
//!
//! Everything here reads the view and builds text: no clock, no I/O. A follow-up question about a run is answered
//! from the controller's own records, packed into a bounded block of facts (`run_facts`), a status text
//! (`status_text`) and a list of the current source cycle's receipts (`current_jobs`).
//!
//! The facts are embedded in prompts as JSON text, and v1 builds that text from Python dicts, so their key order
//! is the order the code inserts keys in. `serde_json::Map` sorts its keys, so this module builds [`ordered::Obj`]
//! values instead and writes them with [`ordered::Json::dumps`], which follows Python's `json.dumps` byte for byte:
//! that keeps the prompts equal to v1's (build plan P1-12).
//!
//! What this module needs from outside the package is behind [`EvidenceHost`]: the trusted-command check of a
//! test step (`_check_evidence`, P1-03), whether a review's verdict parses as approved (`structured`, P1-03) and
//! the delegated CI run of a completion (`resolve_delegate`, P1-08). [`Live`] binds them to the crate's functions
//! as far as they exist.
//!
//! Redaction: v1 passes every text through `adapters.redact` here. The domain cannot name the redaction code (it
//! lives in `kordlet-secrets`, and the domain depends only on `kordlet-types`), so the texts it reads were
//! redacted at ingress before they reached the journal (`ARCHITECTURE.md` 10.1); this module removes control
//! characters and clips, as v1 does after redacting.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::config::Config;
use crate::entities::run::{Run, V1Entity, truthy};
use crate::view::View;

/// An ordered JSON value and Python's `json.dumps`.
pub(crate) mod ordered {
    use serde_json::{Map, Number, Value};

    /// A JSON value whose objects keep the order keys were inserted in.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Json {
        Null,
        Bool(bool),
        Num(Number),
        Str(String),
        Arr(Vec<Json>),
        Obj(Obj),
    }

    /// An insertion-ordered object, as a Python `dict`.
    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct Obj(pub Vec<(String, Json)>);

    impl Obj {
        /// An empty object.
        pub fn new() -> Obj {
            Obj(Vec::new())
        }

        /// The value at `key`.
        pub fn get(&self, key: &str) -> Option<&Json> {
            self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
        }

        /// A mutable reference to the value at `key`.
        pub fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
            self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
        }

        /// `d[key] = value`: replaces in place, or appends.
        pub fn set(&mut self, key: &str, value: impl Into<Json>) {
            let value = value.into();
            match self.get_mut(key) {
                Some(slot) => *slot = value,
                None => self.0.push((key.to_string(), value)),
            }
        }

        /// `d.pop(key, None)`.
        pub fn remove(&mut self, key: &str) -> Option<Json> {
            let at = self.0.iter().position(|(k, _)| k == key)?;
            Some(self.0.remove(at).1)
        }

        /// `d.update(other)`.
        pub fn update(&mut self, other: Obj) {
            for (key, value) in other.0 {
                self.set(&key, value);
            }
        }

        /// Whether the key is present.
        pub fn contains(&self, key: &str) -> bool {
            self.get(key).is_some()
        }

        /// The string at `key`.
        pub fn str(&self, key: &str) -> Option<&str> {
            match self.get(key) {
                Some(Json::Str(s)) => Some(s),
                _ => None,
            }
        }

        /// The object at `key`, or an empty one.
        pub fn obj(&self, key: &str) -> Obj {
            match self.get(key) {
                Some(Json::Obj(o)) => o.clone(),
                _ => Obj::new(),
            }
        }

        /// Whether the object has no keys.
        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }

    impl From<Obj> for Json {
        fn from(value: Obj) -> Json {
            Json::Obj(value)
        }
    }
    impl From<&str> for Json {
        fn from(value: &str) -> Json {
            Json::Str(value.to_string())
        }
    }
    impl From<String> for Json {
        fn from(value: String) -> Json {
            Json::Str(value)
        }
    }
    impl From<bool> for Json {
        fn from(value: bool) -> Json {
            Json::Bool(value)
        }
    }
    impl From<i64> for Json {
        fn from(value: i64) -> Json {
            Json::Num(Number::from(value))
        }
    }
    impl From<usize> for Json {
        fn from(value: usize) -> Json {
            Json::Num(Number::from(value as u64))
        }
    }
    impl From<Vec<Json>> for Json {
        fn from(value: Vec<Json>) -> Json {
            Json::Arr(value)
        }
    }
    impl<T: Into<Json>> From<Option<T>> for Json {
        fn from(value: Option<T>) -> Json {
            value.map_or(Json::Null, Into::into)
        }
    }
    impl From<&Value> for Json {
        /// A plain JSON value: its objects come out in `serde_json`'s sorted order.
        fn from(value: &Value) -> Json {
            match value {
                Value::Null => Json::Null,
                Value::Bool(b) => Json::Bool(*b),
                Value::Number(n) => Json::Num(n.clone()),
                Value::String(s) => Json::Str(s.clone()),
                Value::Array(items) => Json::Arr(items.iter().map(Json::from).collect()),
                Value::Object(map) => Json::Obj(Obj(map.iter().map(|(k, v)| (k.clone(), Json::from(v))).collect())),
            }
        }
    }
    impl From<Value> for Json {
        fn from(value: Value) -> Json {
            Json::from(&value)
        }
    }

    impl Json {
        /// As a plain `serde_json` value (keys sorted).
        pub fn to_value(&self) -> Value {
            match self {
                Json::Null => Value::Null,
                Json::Bool(b) => Value::Bool(*b),
                Json::Num(n) => Value::Number(n.clone()),
                Json::Str(s) => Value::String(s.clone()),
                Json::Arr(items) => Value::Array(items.iter().map(Json::to_value).collect()),
                Json::Obj(o) => Value::Object(
                    o.0.iter()
                        .map(|(k, v)| (k.clone(), v.to_value()))
                        .collect::<Map<_, _>>(),
                ),
            }
        }

        /// Python's `json.dumps(value, ensure_ascii=...)` with the default separators.
        pub fn dumps(&self, ensure_ascii: bool) -> String {
            let mut out = String::new();
            self.write(&mut out, ensure_ascii, false);
            out
        }

        /// Python's `json.dumps(value, sort_keys=True, ensure_ascii=...)`.
        pub fn dumps_sorted(&self, ensure_ascii: bool) -> String {
            let mut out = String::new();
            self.write(&mut out, ensure_ascii, true);
            out
        }

        fn write(&self, out: &mut String, ascii: bool, sort: bool) {
            match self {
                Json::Null => out.push_str("null"),
                Json::Bool(true) => out.push_str("true"),
                Json::Bool(false) => out.push_str("false"),
                Json::Num(n) => out.push_str(&number_text(n)),
                Json::Str(s) => write_string(out, s, ascii),
                Json::Arr(items) => {
                    out.push('[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        item.write(out, ascii, sort);
                    }
                    out.push(']');
                }
                Json::Obj(o) => {
                    out.push('{');
                    let mut entries: Vec<&(String, Json)> = o.0.iter().collect();
                    if sort {
                        entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                    }
                    for (i, (key, value)) in entries.into_iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        write_string(out, key, ascii);
                        out.push_str(": ");
                        value.write(out, ascii, sort);
                    }
                    out.push('}');
                }
            }
        }
    }

    /// Python's `repr(float)`: the shortest text that reads back, `1e-05` and `1e+16` for the extremes.
    pub fn py_float(value: f64) -> String {
        if value.is_nan() {
            return "NaN".into();
        }
        if value.is_infinite() {
            return if value > 0.0 {
                "Infinity".into()
            } else {
                "-Infinity".into()
            };
        }
        let debug = format!("{value:?}");
        match debug.split_once('e') {
            None => debug,
            Some((mantissa, exponent)) => {
                let exponent: i32 = exponent.parse().unwrap_or(0);
                format!(
                    "{mantissa}e{}{:02}",
                    if exponent < 0 { '-' } else { '+' },
                    exponent.abs()
                )
            }
        }
    }

    fn number_text(n: &Number) -> String {
        if let Some(i) = n.as_i64() {
            i.to_string()
        } else if let Some(u) = n.as_u64() {
            u.to_string()
        } else {
            py_float(n.as_f64().unwrap_or(0.0))
        }
    }

    fn write_string(out: &mut String, text: &str, ascii: bool) {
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
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c if ascii && (c as u32) > 0x7e => {
                    // Python escapes 0x7f too only in ensure_ascii mode: it is not ASCII-printable for json.
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
}

use ordered::{Json, Obj};

/// What the facts need from modules outside this package.
pub trait EvidenceHost {
    /// v1 `_check_evidence(job, job.result)` for a successful test step: whether the recorded commands match the
    /// project's trusted commands (P1-03).
    fn check_evidence(&self, view: &dyn View, config: &Config, step: &Value) -> bool;
    /// Whether `structured(result)` parses and its `approved` is `true` (P1-03's `plan::structured`).
    fn review_approved(&self, result: &Value) -> bool;
    /// v1 `ci_recovery.resolve_delegate(c, run)`: the CI-repair run a completion was delegated to, or `None` where
    /// v1 raises (P1-08).
    fn resolve_delegate(&self, view: &dyn View, config: &Config, run: &Value) -> Option<Value>;
}

/// The production binding of [`EvidenceHost`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Live;

impl EvidenceHost for Live {
    fn check_evidence(&self, view: &dyn View, config: &Config, step: &Value) -> bool {
        let _ = (view, config, step);
        todo!("P1-12: wire P1-03's `_check_evidence` (controller.py:1061-1107)")
    }

    fn review_approved(&self, result: &Value) -> bool {
        let Some(result) = result.as_object() else {
            return false;
        };
        crate::plan::structured(result).is_ok_and(|value| value.get("approved") == Some(&Value::Bool(true)))
    }

    fn resolve_delegate(&self, view: &dyn View, config: &Config, run: &Value) -> Option<Value> {
        let _ = (view, config, run);
        todo!("P1-12: wire P1-08's `ci_recovery::resolve_delegate` (swarmhub/ci_recovery.py:523-537)")
    }
}

/// A v1 document as a value, for the read paths below.
fn doc<T: V1Entity>(entity: &T) -> Value {
    entity.to_v1()
}

fn text<'v>(value: &'v Value, key: &str) -> &'v str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn sub<'v>(value: &'v Value, key: &str) -> &'v Value {
    value.get(key).unwrap_or(&Value::Null)
}

fn int_of(value: &Value, key: &str, default: i64) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn is_real_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

/// `_text(value, limit)`: control characters removed, clipped; `None` for a value that is not a string.
pub fn clean(value: Option<&Value>, limit: usize) -> Option<String> {
    let Value::String(s) = value? else {
        return None;
    };
    let kept: String = s
        .chars()
        .filter(|c| {
            let n = *c as u32;
            !(n <= 8 || n == 0x0b || n == 0x0c || (0x0e..=0x1f).contains(&n) || n == 0x7f)
        })
        .take(limit)
        .collect();
    Some(kept)
}

/// `_fields(value, fields, limit)`: the named scalar fields of an object, in the order named.
pub fn fields(value: &Value, names: &[&str], limit: usize) -> Obj {
    let mut out = Obj::new();
    let Some(map) = value.as_object() else {
        return out;
    };
    for name in names {
        match map.get(*name) {
            Some(Value::String(s)) => out.set(name, clean(Some(&Value::String(s.clone())), limit).unwrap_or_default()),
            Some(Value::Bool(b)) => out.set(name, *b),
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    if i.unsigned_abs() <= (1u64 << 53) {
                        out.set(name, i);
                    }
                } else if n.as_u64().is_none() && n.as_f64().is_some_and(f64::is_finite) {
                    out.set(name, Json::Num(n.clone()));
                }
            }
            _ => {}
        }
    }
    out
}

fn publication_wait(run: &Value) -> Obj {
    let value = sub(run, "publication_wait");
    if !matches!(
        text(value, "status"),
        "waiting" | "running" | "completed" | "needs_owner"
    ) {
        return Obj::new();
    }
    let mut result = fields(
        value,
        &["status", "job_id", "pr_number", "not_before", "attempt", "limit"],
        120,
    );
    result.set(
        "summary",
        clean(value.get("summary").or(Some(&Value::String(String::new()))), 400),
    );
    result
}

fn ci_recovery(run: &Value) -> Obj {
    let value = sub(run, "ci_recovery");
    if !matches!(
        text(value, "status"),
        "queued" | "running" | "waiting" | "recovered" | "needs_owner"
    ) {
        return Obj::new();
    }
    let mut result = fields(value, &["status", "reason_code", "run_id", "job_id"], 120);
    result.set(
        "summary",
        clean(value.get("summary").or(Some(&Value::String(String::new()))), 400),
    );
    for key in ["attempt", "limit"] {
        if let Some(n) = is_real_int(value.get(key))
            && (0..=1_000_000).contains(&n)
        {
            result.set(key, n);
        }
    }
    if let Some(Value::Bool(b)) = value.get("requires_owner") {
        result.set("requires_owner", *b);
    }
    result
}

fn completion(value: &Value) -> Obj {
    fields(
        value,
        &[
            "action",
            "head",
            "target_branch",
            "test_job_id",
            "review_job_id",
            "merge_job_id",
            "deploy_job_id",
            "via_run_id",
            "source_head",
            "reason",
        ],
        120,
    )
}

fn is_hex40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn repo_shape(value: &str) -> bool {
    let part = |p: &str| {
        (1..=100).contains(&p.len())
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    value
        .split_once('/')
        .is_some_and(|(a, b)| part(a) && part(b) && !b.contains('/'))
}

/// The jobs of a run as documents, in table order.
fn jobs_of(view: &dyn View, run_id: &str) -> Vec<Value> {
    view.steps_of_run(run_id).iter().map(doc).collect()
}

fn delegated_facts(host: &dyn EvidenceHost, view: &dyn View, config: &Config, run: &Value) -> Option<Obj> {
    let child = host.resolve_delegate(view, config, run)?;
    let facts = workflow_facts(host, view, config, &child, true);
    let checks = facts.obj("latest_checks");
    for stage in ["test", "review"] {
        if checks.obj(stage).get("controller_validated") != Some(&Json::Bool(true)) {
            return None;
        }
    }
    let mut out = fields(&child, &["id", "status", "verified_commit"], 120);
    out.set("latest_checks", checks);
    Some(out)
}

fn stage_facts(config: &Config, view: &dyn View, run: &Value, job: &Value) -> Obj {
    let mut result = fields(
        job,
        &["id", "stage", "status", "worker_id", "machine", "harness", "attempt"],
        120,
    );
    let pending = sub(job, "publication_pending");
    let project = text(run, "project");
    let repo = crate::config::effective_projects(view, config)
        .get(project)
        .and_then(|p| p.get("github_repo").and_then(Value::as_str).map(str::to_string))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let context = sub(run, "source_context");
            context.get("github_repo").and_then(Value::as_str).map(str::to_string)
        });
    if pending.is_object() && text(job, "stage") == "merge" {
        let number = pending.get("pr_number").and_then(Value::as_i64);
        let head = text(pending, "head");
        if let (Some(repo), Some(number)) = (repo.as_deref(), number)
            && repo_shape(repo)
            && number > 0
            && number <= i64::from(i32::MAX)
            && text(pending, "pr_url") == format!("https://github.com/{repo}/pull/{number}")
            && is_hex40(head)
            && Some(head) == run.get("verified_commit").and_then(Value::as_str)
            && pending.get("target_branch") == run.get("target_branch")
        {
            result.set(
                "publication_pending",
                fields(
                    pending,
                    &["pending", "pr_number", "pr_url", "head", "target_branch", "phase"],
                    320,
                ),
            );
            result.set(
                "publication_polling",
                fields(sub(job, "publication_polling"), &["polls"], 120),
            );
            if pending.get("pending") == Some(&Value::Bool(true)) && text(job, "status") == "queued" {
                result.set(
                    "execution_state",
                    "waiting_for_github_checks_after_prior_publication_attempt",
                );
            }
        }
    }
    result
}

fn current_receipts(
    host: &dyn EvidenceHost,
    view: &dyn View,
    config: &Config,
    run: &Value,
    jobs: &[Value],
    completed_receipts: bool,
) -> Obj {
    let mut checks = Obj::new();
    for stage in ["test", "review"] {
        let group: Vec<&Value> = jobs.iter().filter(|j| text(j, "stage") == stage).collect();
        let Some(job) = group.last() else {
            continue;
        };
        let mut receipt = fields(job, &["id", "status", "attempt"], 120);
        let data = sub(sub(job, "result"), "data");
        let git = sub(data, "git");
        let head = git.get("head").and_then(Value::as_str);
        if let Some(head) = head.filter(|h| is_hex40(h)) {
            receipt.set("head", head);
        }
        let expected = [text(run, "verified_commit"), text(run, "tested_commit")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let reference_key = if stage == "test" {
            "tested_job_id"
        } else {
            "review_job_id"
        };
        let reference = run.get(reference_key).filter(|v| !v.is_null());
        let reference_ok = reference.is_none() || reference == job.get("id");
        let result = sub(job, "result");
        let validated = text(job, "status") == "succeeded"
            && result.get("ok") == Some(&Value::Bool(true))
            && !expected.is_empty()
            && head == Some(expected)
            && git.get("base_commit") == run.get("base_commit")
            && reference_ok;
        receipt.set("controller_validated", validated);
        if validated && stage == "test" {
            // A completed publication remains historical fact when the owner later changes configured checks.
            if !completed_receipts && !host.check_evidence(view, config, job) {
                receipt.set("controller_validated", false);
                checks.set(stage, receipt);
                continue;
            }
            let commands = data.get("commands").and_then(Value::as_array);
            let all_zero = commands.is_some_and(|c| {
                (1..=64).contains(&c.len())
                    && c.iter()
                        .all(|item| item.is_object() && is_real_int(item.get("returncode")) == Some(0))
            });
            match commands {
                Some(commands) if all_zero => {
                    let mut summary = Obj::new();
                    summary.set("count", commands.len());
                    summary.set(
                        "exit_codes",
                        Json::Arr(
                            commands
                                .iter()
                                .map(|c| Json::from(is_real_int(c.get("returncode")).unwrap_or_default()))
                                .collect(),
                        ),
                    );
                    receipt.set("commands", summary);
                    if completed_receipts {
                        receipt.set("validation_basis", "completed_controller_receipt");
                    }
                }
                _ => receipt.set("controller_validated", false),
            }
        } else if validated {
            if host.review_approved(result) {
                receipt.set("approved", true);
            } else {
                receipt.set("controller_validated", false);
            }
        }
        checks.set(stage, receipt);
    }
    checks
}

fn workflow_facts(
    host: &dyn EvidenceHost,
    view: &dyn View,
    config: &Config,
    run: &Value,
    completed_receipts: bool,
) -> Obj {
    let run_id = text(run, "id");
    let run_cycle = int_of(run, "cycle", 0);
    let jobs: Vec<Value> = jobs_of(view, run_id)
        .into_iter()
        .filter(|job| {
            text(job, "stage") != "answer"
                && text(job, "run_id") == run_id
                && text(job, "project") == text(run, "project")
                && int_of(job, "cycle", 0) == run_cycle
        })
        .collect();
    let mut result = Obj::new();
    result.set(
        "latest_checks",
        current_receipts(host, view, config, run, &jobs, completed_receipts),
    );
    let active: Vec<&Value> = jobs
        .iter()
        .filter(|j| matches!(text(j, "status"), "running" | "queued"))
        .collect();
    if !active.is_empty() {
        let chosen = active
            .iter()
            .find(|j| text(j, "status") == "running")
            .unwrap_or(&active[0]);
        result.set("current_stage", stage_facts(config, view, run, chosen));
    }
    let failed: Vec<&Value> = jobs
        .iter()
        .filter(|j| matches!(text(j, "status"), "failed" | "blocked" | "lost"))
        .collect();
    if let Some(job) = failed.last() {
        let failure = sub(job, "result");
        let mut latest = fields(job, &["id", "stage", "status", "attempt"], 120);
        latest.set(
            "summary",
            clean(Some(&Value::String(text(failure, "summary").to_string())), 400),
        );
        latest.update(fields(
            sub(sub(failure, "data"), "failure"),
            &["category", "reason"],
            120,
        ));
        result.set("latest_failure", latest);
    }
    result
}

/// v1 `linked_actions(c, run)`: the follow-up task and merge requests recorded on a run, one record per child run.
pub fn linked_actions(host: &dyn EvidenceHost, view: &dyn View, config: &Config, run: &Value) -> Vec<Obj> {
    let run_id = text(run, "id");
    let mut order: Vec<String> = Vec::new();
    let mut records: BTreeMap<String, Obj> = BTreeMap::new();
    for message in view.messages_of_run(run_id).iter().map(doc) {
        let action = sub(&message, "action");
        if text(&message, "source") != "controller_action"
            || !action.is_object()
            || !matches!(text(action, "kind"), "task" | "merge")
            || text(action, "source_run_id") != run_id
        {
            continue;
        }
        let mut record = fields(
            action,
            &[
                "kind",
                "status",
                "card_id",
                "run_id",
                "source_run_id",
                "source_head",
                "target_branch",
                "reason",
            ],
            120,
        );
        record.set("message_id", text(&message, "id"));
        let child = view.run(text(action, "run_id")).map(|r| doc(&r));
        match child {
            Some(child)
                if text(&child, "project") == text(run, "project")
                    && text(sub(&child, "continuation"), "source_run_id") == run_id =>
            {
                record.set("child_status", text(&child, "status"));
                record.set(
                    "child_summary",
                    clean(Some(&Value::String(text(&child, "summary").to_string())), 400),
                );
                record.set(
                    "source_context",
                    fields(sub(&child, "source_context"), &["github_repo", "branch"], 120),
                );
                record.update(fields(
                    &child,
                    &["base_commit", "tested_commit", "verified_commit"],
                    120,
                ));
                let mut child_completion = completion(sub(&child, "completion"));
                if child_completion
                    .get("via_run_id")
                    .is_some_and(|v| *v != Json::Null && *v != Json::from(""))
                {
                    child_completion.set("delegation_validated", false);
                    if let Some(delegated) = delegated_facts(host, view, config, &child) {
                        record.set("delegated_run", delegated);
                        child_completion.set("delegation_validated", true);
                    }
                }
                record.set("child_completion", child_completion);
                record.set("ci_recovery", ci_recovery(&child));
                record.set("publication_wait", publication_wait(&child));
                record.update(workflow_facts(host, view, config, &child, false));
            }
            _ if truthy(sub(action, "run_id")) => continue,
            _ => {}
        }
        let key = {
            let k = text(action, "run_id");
            if k.is_empty() {
                text(&message, "id").to_string()
            } else {
                k.to_string()
            }
        };
        let previous = records.remove(&key);
        let count = previous
            .as_ref()
            .and_then(|p| match p.get("request_count") {
                Some(Json::Num(n)) => n.as_i64(),
                _ => None,
            })
            .unwrap_or(0);
        record.set("request_count", count + 1);
        if previous.is_some() {
            // `records.pop(key)` then `records[key] = record` moves the key to the end.
            order.retain(|k| *k != key);
        }
        order.push(key.clone());
        records.insert(key, record);
    }
    order.into_iter().filter_map(|key| records.remove(&key)).collect()
}

fn dumps_len(facts: &Obj) -> usize {
    Json::Obj(facts.clone()).dumps(false).chars().count()
}

fn halve(facts: &mut Obj, key: &str) {
    if let Some(Json::Str(s)) = facts.get_mut(key) {
        let keep = s.chars().count() / 2;
        *s = s.chars().take(keep).collect();
    }
}

fn is_empty_text(value: Option<&Json>) -> bool {
    match value {
        None | Some(Json::Null) => true,
        Some(Json::Str(s)) => s.is_empty(),
        _ => false,
    }
}

/// v1 `run_facts(c, run)`: a bounded block of operational facts about one run, at most 8,000 characters.
pub fn run_facts(host: &dyn EvidenceHost, view: &dyn View, config: &Config, run: &Value) -> Obj {
    let mut facts = fields(
        run,
        &[
            "id",
            "project",
            "status",
            "brain_harness",
            "base_commit",
            "tested_commit",
            "verified_commit",
            "target_branch",
            "completion_action",
        ],
        120,
    );
    facts.set(
        "source_context",
        fields(sub(run, "source_context"), &["github_repo", "branch"], 120),
    );
    let mut completion_obj = completion(sub(run, "completion"));
    if sub(sub(run, "completion"), "health").is_object() {
        completion_obj.set(
            "health",
            fields(
                sub(sub(run, "completion"), "health"),
                &["ok", "revision", "status"],
                120,
            ),
        );
    }
    facts.set("completion", completion_obj);
    facts.set(
        "publication",
        fields(
            sub(run, "publication"),
            &[
                "status",
                "target_branch",
                "source_head",
                "integrated_head",
                "run_id",
                "pr_url",
            ],
            120,
        ),
    );
    facts.set("publication_wait", publication_wait(run));
    facts.set("ci_recovery", ci_recovery(run));
    facts.update(workflow_facts(host, view, config, run, false));
    let via = facts
        .obj("completion")
        .get("via_run_id")
        .is_some_and(|v| *v != Json::Null && *v != Json::from(""));
    if via {
        // A public child id is not authority: resolve the private completion receipt, lineage and exact
        // checked and published source before describing it.
        let mut validated = false;
        if let Some(delegated) = delegated_facts(host, view, config, run) {
            facts.set("delegated_run", delegated);
            validated = true;
        }
        if let Some(Json::Obj(c)) = facts.get_mut("completion") {
            c.set("delegation_validated", validated);
        }
        if !validated {
            facts.set("publication", Obj::new());
        }
    }
    facts.set("idea", clean(Some(&Value::String(text(run, "idea").to_string())), 4000));
    facts.set(
        "summary",
        clean(Some(&Value::String(text(run, "summary").to_string())), 1200),
    );
    let links = linked_actions(host, view, config, run);
    let skip = links.len().saturating_sub(4);
    facts.set(
        "linked_actions",
        Json::Arr(links.into_iter().skip(skip).map(Json::Obj).collect()),
    );
    facts.set("omitted_linked_actions", skip);
    for key in ["idea", "summary"] {
        while dumps_len(&facts) > 8000 && !is_empty_text(facts.get(key)) {
            halve(&mut facts, key);
        }
    }
    let links_len = |facts: &Obj| match facts.get("linked_actions") {
        Some(Json::Arr(items)) => items.len(),
        _ => 0,
    };
    while dumps_len(&facts) > 8000 && links_len(&facts) > 1 {
        if let Some(Json::Arr(items)) = facts.get_mut("linked_actions") {
            items.remove(0);
        }
        let omitted = match facts.get("omitted_linked_actions") {
            Some(Json::Num(n)) => n.as_i64().unwrap_or(0),
            _ => 0,
        };
        facts.set("omitted_linked_actions", omitted + 1);
    }
    if dumps_len(&facts) > 8000 {
        facts.set("idea", "");
        facts.set("summary", "");
        if let Some(Json::Arr(items)) = facts.get_mut("linked_actions") {
            for item in items {
                if let Json::Obj(action) = item {
                    action.remove("child_summary");
                    action.remove("reason");
                }
            }
        }
        // These are descriptions, not revision, check or PR identities.
        let strip = |owner: &mut Obj| {
            for (outer, inner) in [
                ("latest_failure", "summary"),
                ("publication_wait", "summary"),
                ("ci_recovery", "summary"),
            ] {
                if let Some(Json::Obj(o)) = owner.get_mut(outer) {
                    o.remove(inner);
                }
            }
        };
        strip(&mut facts);
        if let Some(Json::Arr(items)) = facts.get_mut("linked_actions") {
            for item in items {
                if let Json::Obj(action) = item {
                    strip(action);
                }
            }
        }
    }
    if dumps_len(&facts) > 8000 {
        // Preserve the latest operational proof when unusually long historical labels exceed the remaining budget.
        // No raw output is a fallback.
        let keep = [
            "id",
            "project",
            "status",
            "source_context",
            "target_branch",
            "verified_commit",
            "completion_action",
            "publication",
            "publication_wait",
            "ci_recovery",
            "delegated_run",
            "latest_checks",
            "current_stage",
            "latest_failure",
        ];
        let mut compact = Obj::new();
        for key in keep {
            if let Some(value) = facts.get(key) {
                compact.set(key, value.clone());
            }
        }
        compact.set(
            "completion",
            facts.get("completion").cloned().unwrap_or(Json::Obj(Obj::new())),
        );
        let action_keys = [
            "kind",
            "status",
            "run_id",
            "child_status",
            "source_context",
            "source_head",
            "target_branch",
            "publication_wait",
            "ci_recovery",
            "current_stage",
            "latest_checks",
            "latest_failure",
            "request_count",
        ];
        let last: Vec<Json> = match facts.get("linked_actions") {
            Some(Json::Arr(items)) => items
                .iter()
                .rev()
                .take(1)
                .map(|item| {
                    let mut slim = Obj::new();
                    if let Json::Obj(action) = item {
                        for key in action_keys {
                            if let Some(value) = action.get(key) {
                                slim.set(key, value.clone());
                            }
                        }
                    }
                    Json::Obj(slim)
                })
                .collect(),
            _ => Vec::new(),
        };
        compact.set("linked_actions", Json::Arr(last));
        compact.set("fact_sections_omitted_for_size", true);
        compact.set(
            "omitted_linked_actions",
            facts
                .get("omitted_linked_actions")
                .cloned()
                .unwrap_or(Json::from(0usize)),
        );
        facts = compact;
    }
    facts
}

/// The counts of the history that `current_jobs` leaves out.
#[derive(Debug, Clone, PartialEq)]
pub struct History {
    pub jobs: usize,
    pub failed_jobs: usize,
    /// Stage name to count, sorted by first appearance as Python's `Counter` lists them.
    pub stages: Vec<(String, usize)>,
    pub prior_attempts: usize,
}

impl History {
    /// `{"jobs", "failed_jobs", "stages", "prior_attempts"}` in v1's key order.
    pub fn to_json(&self) -> Json {
        let mut stages = Obj::new();
        for (stage, count) in &self.stages {
            stages.set(stage, *count);
        }
        let mut out = Obj::new();
        out.set("jobs", self.jobs);
        out.set("failed_jobs", self.failed_jobs);
        out.set("stages", stages);
        out.set("prior_attempts", self.prior_attempts);
        Json::Obj(out)
    }
}

/// v1 `current_jobs(c, run)`: the current source cycle only, with the history counted separately.
pub fn current_jobs(view: &dyn View, run: &Value) -> (Vec<Value>, History) {
    let run_id = text(run, "id");
    let run_cycle = int_of(run, "cycle", 0);
    let jobs = jobs_of(view, run_id);
    let current: Vec<&Value> = jobs
        .iter()
        .filter(|j| text(j, "stage") != "answer" && int_of(j, "cycle", 0) == run_cycle)
        .collect();
    let implement: Vec<&Value> = current
        .iter()
        .filter(|j| text(j, "stage") == "implement")
        .copied()
        .collect();
    let mut selected: Vec<&Value> = implement
        .iter()
        .skip(implement.len().saturating_sub(12))
        .copied()
        .collect();
    for stage in ["plan", "test", "review", "merge", "deploy"] {
        if let Some(last) = current.iter().rfind(|j| text(j, "stage") == stage) {
            selected.push(last);
        }
    }
    let order = |stage: &str| match stage {
        "plan" => 0,
        "implement" => 1,
        "test" => 2,
        "review" => 3,
        "merge" => 4,
        "deploy" => 5,
        _ => 9,
    };
    selected.sort_by(|a, b| {
        (order(text(a, "stage")), text(a, "created_at")).cmp(&(order(text(b, "stage")), text(b, "created_at")))
    });
    let selected_ids: Vec<&str> = selected.iter().map(|j| text(j, "id")).collect();
    let history: Vec<&Value> = jobs
        .iter()
        .filter(|j| text(j, "stage") != "answer" && !selected_ids.contains(&text(j, "id")))
        .collect();
    let mut stages: Vec<(String, usize)> = Vec::new();
    for job in &history {
        let stage = text(job, "stage").to_string();
        match stages.iter_mut().find(|(s, _)| *s == stage) {
            Some((_, n)) => *n += 1,
            None => stages.push((stage, 1)),
        }
    }
    let prior_attempts = jobs
        .iter()
        .filter(|j| text(j, "stage") != "answer")
        .map(|j| j.get("attempt_history").and_then(Value::as_array).map_or(0, Vec::len))
        .sum();
    let history = History {
        jobs: history.len(),
        failed_jobs: history
            .iter()
            .filter(|j| matches!(text(j, "status"), "failed" | "blocked" | "lost"))
            .count(),
        stages,
        prior_attempts,
    };
    let selected: Vec<Value> = selected.into_iter().cloned().collect();
    (selected, history)
}

fn wait_text(value: &Obj) -> Vec<String> {
    let wait = value.obj("publication_wait");
    let phase = value.obj("current_stage");
    let anchor = phase.obj("publication_pending");
    let number_of = |o: &Obj, key: &str| match o.get(key) {
        Some(Json::Num(n)) => n.as_i64(),
        _ => None,
    };
    let number = number_of(&anchor, "pr_number").or_else(|| number_of(&wait, "pr_number"));
    let waiting = matches!(wait.str("status"), Some("waiting" | "running"));
    let Some(number) = number.filter(|n| waiting && *n > 0) else {
        return Vec::new();
    };
    let attempt = number_of(&phase, "attempt").or_else(|| number_of(&wait, "attempt"));
    let prefix = if phase.str("status") == Some("running") {
        "Checking GitHub PR #"
    } else {
        "Waiting for GitHub checks on PR #"
    };
    let mut line = format!("{prefix}{number}");
    if let Some(attempt) = attempt.filter(|a| *a > 0) {
        line.push_str(&format!(" after merge attempt {attempt}"));
    }
    let mut lines = vec![format!("{line}.")];
    if let Some(Json::Obj(checks)) = value.get("latest_checks") {
        for (stage, receipt) in &checks.0 {
            let Json::Obj(receipt) = receipt else { continue };
            if receipt.get("controller_validated") != Some(&Json::Bool(true)) {
                continue;
            }
            if stage == "test" && receipt.get("commands").is_some() {
                let commands = receipt.obj("commands");
                let count = number_of(&commands, "count").unwrap_or(0);
                let codes = match commands.get("exit_codes") {
                    Some(Json::Arr(items)) => items
                        .iter()
                        .map(|c| match c {
                            Json::Num(n) => n.to_string(),
                            _ => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                    _ => String::new(),
                };
                lines.push(format!(
                    "Verified Test: {count} trusted commands passed; exits {codes}."
                ));
            } else if stage == "review" && receipt.get("approved") == Some(&Json::Bool(true)) {
                lines.push(format!(
                    "Verified Review: approved for exact source {}.",
                    receipt.str("head").unwrap_or("unrecorded")
                ));
            }
        }
    }
    lines
}

fn s_or<'a>(obj: &'a Obj, key: &str, default: &'a str) -> &'a str {
    obj.str(key).unwrap_or(default)
}

/// v1 `status_text(c, run, detailed=...)`: what the records say, at most 12,000 characters.
pub fn status_text(host: &dyn EvidenceHost, view: &dyn View, config: &Config, run: &Value, detailed: bool) -> String {
    let facts = run_facts(host, view, config, run);
    let mut lines: Vec<String> = Vec::new();
    let publication = facts.obj("publication");
    let links: Vec<Obj> = match facts.get("linked_actions") {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(|i| if let Json::Obj(o) = i { Some(o.clone()) } else { None })
            .collect(),
        _ => Vec::new(),
    };
    let completion = facts.obj("completion");
    let ci = facts.obj("ci_recovery");
    let delegated = completion.str("via_run_id").is_some_and(|s| !s.is_empty());
    let number_of = |o: &Obj, key: &str| match o.get(key) {
        Some(Json::Num(n)) => n.as_i64(),
        _ => None,
    };
    if delegated {
        if completion.get("delegation_validated") == Some(&Json::Bool(true)) {
            lines.push(format!(
                "CI repair completed and merged into {}{}",
                s_or(&completion, "target_branch", "the recorded target"),
                if completion.str("action") == Some("deploy") {
                    "; the published revision was deployed."
                } else {
                    "."
                }
            ));
            lines.push(format!("Published source: {}", s_or(&completion, "head", "")));
            lines.push(format!(
                "Verified and published by repair run: {}",
                s_or(&facts.obj("delegated_run"), "id", "")
            ));
            lines.push(format!(
                "Original verified source (unchanged): {}",
                s_or(&facts, "verified_commit", "unrecorded")
            ));
            if let Some(url) = publication.str("pr_url").filter(|u| !u.is_empty()) {
                lines.push(format!("GitHub PR: {url}"));
            }
        } else {
            lines.push(
                "CI repair completion needs verification; no confirmed delegated publication proof is available."
                    .to_string(),
            );
        }
    } else if !ci.is_empty() {
        let mut label = match ci.str("status").unwrap_or_default() {
            "queued" => "CI repair queued",
            "running" => "CI repair running",
            "waiting" => "CI repair waiting",
            "recovered" => "CI repair recovered",
            _ => "CI repair needs owner attention",
        }
        .to_string();
        if let Some(attempt) = number_of(&ci, "attempt")
            && number_of(&ci, "limit").unwrap_or(0) > 0
        {
            label.push_str(&format!(
                " (attempt {attempt} of {})",
                number_of(&ci, "limit").unwrap_or(0)
            ));
        }
        lines.push(format!("{label}."));
        if let Some(summary) = ci.str("summary").filter(|s| !s.is_empty()) {
            lines.push(summary.to_string());
        }
        if let Some(id) = ci.str("run_id").filter(|s| !s.is_empty()) {
            lines.push(format!("Repair run: {id}"));
        }
        lines.push("No confirmed CI repair publication is recorded yet.".to_string());
    } else if publication.str("status") == Some("merged") {
        lines.push(format!(
            "Merged into {}.",
            s_or(&publication, "target_branch", "the recorded target")
        ));
        lines.push(format!(
            "Published source: {}",
            s_or(&publication, "integrated_head", "unrecorded")
        ));
        if let Some(url) = publication.str("pr_url").filter(|u| !u.is_empty()) {
            lines.push(format!("GitHub PR: {url}"));
        }
    } else if let Some(latest) = links.last() {
        let kind = if latest.str("kind") == Some("merge") {
            "Merge follow-up"
        } else {
            "Task follow-up"
        };
        let target = latest
            .str("target_branch")
            .filter(|t| !t.is_empty())
            .map(|t| format!(" for {t}"))
            .unwrap_or_default();
        lines.push(format!("{kind}: {}{target}.", s_or(latest, "status", "unrecorded")));
        if let Some(Json::Obj(phase)) = latest.get("current_stage") {
            lines.push(format!(
                "Current linked stage: {} — {}",
                s_or(phase, "stage", "unknown"),
                s_or(phase, "status", "unknown")
            ));
        }
        lines.extend(wait_text(latest));
        if let Some(branch) = latest.obj("source_context").str("branch").filter(|b| !b.is_empty()) {
            lines.push(format!("Linked source branch: {branch}"));
        }
        if let Some(summary) = latest.obj("latest_failure").str("summary").filter(|s| !s.is_empty()) {
            lines.push(format!("Latest linked stage failure: {summary}"));
        }
        if let Some(reason) = latest.str("reason").filter(|r| !r.is_empty()) {
            lines.push(format!("Action status: {reason}"));
        }
        lines.push("No confirmed merge receipt is recorded for this source yet.".to_string());
    } else if matches!(completion.str("action"), Some("merge" | "deploy")) {
        lines.push(format!(
            "Original completion: {}{}",
            completion.str("action").unwrap_or_default(),
            completion
                .str("target_branch")
                .filter(|t| !t.is_empty())
                .map(|t| format!(" into {t}"))
                .unwrap_or_default()
        ));
    }
    if links.is_empty() && ci.is_empty() && !delegated {
        lines.extend(wait_text(&facts));
    }
    let branch = facts
        .obj("source_context")
        .str("branch")
        .map(str::to_string)
        .filter(|b| !b.is_empty());
    if !delegated && let Some(branch) = branch {
        lines.push(format!(
            "{}{branch}",
            if links.is_empty() {
                "Source branch: "
            } else {
                "Original source branch: "
            }
        ));
    }
    if !delegated && let Some(target) = facts.str("target_branch").filter(|t| !t.is_empty()) {
        lines.push(format!("Configured target branch: {target}"));
    }
    if completion.str("action") == Some("verify") {
        lines.push("Original task completion: verified; that historical receipt did not publish changes.".to_string());
    }
    if ci.is_empty() && !delegated {
        lines.push(format!("Original workflow status: {}", text(run, "status")));
        let summary = facts
            .str("summary")
            .filter(|s| !s.is_empty())
            .unwrap_or("No summary recorded.");
        lines.push(format!("Original result: {summary}"));
    }
    if detailed {
        detail_lines(
            view,
            run,
            &facts,
            &completion,
            &publication,
            &links,
            delegated,
            &mut lines,
        );
    }
    let joined = lines.join("\n");
    joined.chars().take(12000).collect()
}

#[allow(clippy::too_many_arguments)]
fn detail_lines(
    view: &dyn View,
    run: &Value,
    facts: &Obj,
    completion: &Obj,
    publication: &Obj,
    links: &[Obj],
    delegated: bool,
    lines: &mut Vec<String>,
) {
    if completion.get("delegation_validated") == Some(&Json::Bool(true)) {
        lines.push(String::new());
        lines.push(format!(
            "Repair run verification receipts for published source {}:",
            s_or(completion, "head", "")
        ));
        if let Some(Json::Obj(checks)) = facts.obj("delegated_run").get("latest_checks") {
            for (stage, receipt) in &checks.0 {
                let Json::Obj(receipt) = receipt else { continue };
                if receipt.get("controller_validated") == Some(&Json::Bool(true)) {
                    lines.push(format!(
                        "- {stage}: {} | source {}",
                        s_or(receipt, "id", ""),
                        s_or(receipt, "head", "")
                    ));
                }
            }
        }
        for stage in ["merge", "deploy"] {
            if let Some(id) = completion.str(&format!("{stage}_job_id")).filter(|s| !s.is_empty()) {
                lines.push(format!("- {stage}: {id}"));
            }
        }
    }
    let (jobs, history) = current_jobs(view, run);
    lines.push(String::new());
    lines.push(format!(
        "{}{}{}",
        if delegated {
            "Original run source cycle "
        } else {
            "Current source cycle "
        },
        int_of(run, "cycle", 0),
        if delegated {
            " receipts (separate from the repair's verification):"
        } else {
            " receipts:"
        }
    ));
    for job in &jobs {
        let result = sub(job, "result");
        let data = sub(result, "data");
        let git = sub(data, "git");
        let worker = job
            .get("worker_id")
            .and_then(Value::as_str)
            .and_then(|id| view.worker(id))
            .map(|w| doc(&w))
            .unwrap_or(Value::Null);
        let mut pieces = vec![format!("{}: {}", text(job, "stage"), text(job, "status"))];
        if let Some(id) = job.get("worker_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            pieces.push(format!("worker {id}"));
        }
        if let Some(h) = job.get("harness").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            pieces.push(format!("harness {h}"));
        }
        let machine = [text(job, "machine"), text(&worker, "machine")]
            .into_iter()
            .find(|s| !s.is_empty());
        if let Some(machine) = machine {
            pieces.push(format!("machine {machine}"));
        }
        if let Some(head) = git.get("head").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            pieces.push(format!("source {head}"));
        }
        if let Some(commands) = data.get("commands").and_then(Value::as_array) {
            let exits: Vec<String> = commands
                .iter()
                .take(30)
                .filter(|c| c.is_object())
                .map(|c| match c.get("returncode") {
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Null) | None => "None".to_string(),
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
                    Some(other) => other.to_string(),
                })
                .collect();
            pieces.push(format!(
                "{} trusted commands; exits {}",
                commands.len(),
                exits.join(",")
            ));
        }
        lines.push(format!("- {}", pieces.join(" | ")));
        if text(job, "stage") != "plan"
            && let Some(summary) = result.get("summary").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            lines.push(format!(
                "  Stage summary (agent description): {}",
                clean(Some(&Value::String(summary.to_string())), 350).unwrap_or_default()
            ));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "Historical receipts omitted: {} jobs, {} failed/blocked jobs, {} prior attempts. Full history remains in Details/events.",
        history.jobs, history.failed_jobs, history.prior_attempts
    ));
    for action in links {
        lines.push(format!(
            "Linked {}: {} | run {}",
            s_or(action, "kind", ""),
            s_or(action, "status", "unknown"),
            action.str("run_id").unwrap_or("not started")
        ));
    }
    if let Some(source) = publication.str("source_head").filter(|s| !s.is_empty()) {
        lines.push(format!("Original verified source included in publication: {source}"));
    }
}

/// Convenience: the facts of a typed run as the text a prompt embeds (`json.dumps(facts, ensure_ascii=False)`).
pub fn facts_text(host: &dyn EvidenceHost, view: &dyn View, config: &Config, run: &Run) -> String {
    Json::Obj(run_facts(host, view, config, &doc(run))).dumps(false)
}

/// A flat map of a facts object, for tests and callers that only read it.
pub fn to_map(facts: &Obj) -> Map<String, Value> {
    match Json::Obj(facts.clone()).to_value() {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::entities::step::Step;
    use crate::view::MemView;

    /// A host whose answers a test sets.
    struct Fake {
        evidence_ok: bool,
        approved: bool,
        delegate: Option<Value>,
    }

    impl EvidenceHost for Fake {
        fn check_evidence(&self, _: &dyn View, _: &Config, _: &Value) -> bool {
            self.evidence_ok
        }
        fn review_approved(&self, _: &Value) -> bool {
            self.approved
        }
        fn resolve_delegate(&self, _: &dyn View, _: &Config, _: &Value) -> Option<Value> {
            self.delegate.clone()
        }
    }

    fn host() -> Fake {
        Fake {
            evidence_ok: true,
            approved: true,
            delegate: None,
        }
    }

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn put_step(view: &mut MemView, doc: Value) {
        view.put(&Step::from_v1(&doc).expect("a step"));
    }

    fn tested_run() -> (MemView, Value) {
        let mut view = MemView::new();
        let run = json!({"id": "run-1", "project": "demo", "status": "completed", "cycle": 0, "idea": "Add a page",
            "summary": "Done", "verified_commit": HEAD, "tested_commit": HEAD, "base_commit": BASE,
            "target_branch": "main", "completion_action": "verify", "completion": {"action": "verify"},
            "source_context": {"github_repo": "acme/demo", "branch": "main"}});
        view.put(&Run::from_v1(&run).expect("a run"));
        put_step(
            &mut view,
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "test", "status": "succeeded",
            "attempt": 1, "created_at": "2026-01-01T00:00:01Z", "result": {"ok": true, "data": {"git": {"head": HEAD, "base_commit": BASE},
                "commands": [{"argv": ["check"], "returncode": 0}, {"argv": ["lint"], "returncode": 0}]}}}),
        );
        put_step(
            &mut view,
            json!({"id": "job-2", "run_id": "run-1", "project": "demo", "stage": "review", "status": "succeeded",
            "attempt": 1, "created_at": "2026-01-01T00:00:02Z", "result": {"ok": true, "summary": "{\"approved\": true}",
                "data": {"git": {"head": HEAD, "base_commit": BASE}}}}),
        );
        (view, run)
    }

    #[test]
    fn dumps_follows_python_json_dumps() {
        let mut o = Obj::new();
        o.set("b", 1usize);
        o.set(
            "a",
            Json::Arr(vec![Json::from("é\n\"\\"), Json::Null, Json::Bool(true)]),
        );
        o.set("c", Json::Num(serde_json::Number::from_f64(1.5).expect("finite")));
        o.set("d", "😀");
        let json = Json::Obj(o);
        assert_eq!(
            json.dumps(true),
            r#"{"b": 1, "a": ["\u00e9\n\"\\", null, true], "c": 1.5, "d": "\ud83d\ude00"}"#
        );
        assert_eq!(
            json.dumps(false),
            "{\"b\": 1, \"a\": [\"é\\n\\\"\\\\\", null, true], \"c\": 1.5, \"d\": \"😀\"}"
        );
        assert!(json.dumps_sorted(false).starts_with("{\"a\":"));
        assert_eq!(ordered::py_float(1e-5), "1e-05");
        assert_eq!(ordered::py_float(1e16), "1e+16");
        assert_eq!(ordered::py_float(1e15), "1000000000000000.0");
        assert_eq!(ordered::py_float(0.0001), "0.0001");
        assert_eq!(Json::from("\u{1}").dumps(true), "\"\\u0001\"");
        assert_eq!(Json::Obj(Obj::new()).dumps(true), "{}");
        let mut o = Obj::new();
        o.set("x", 1usize);
        o.set("y", 2usize);
        o.set("x", 3usize);
        assert_eq!(
            Json::Obj(o).dumps(false),
            "{\"x\": 3, \"y\": 2}",
            "a reassigned key keeps its place"
        );
    }

    #[test]
    fn text_and_fields_follow_v1_rules() {
        assert_eq!(clean(Some(&json!("a\u{0}b\u{7f}c\td")), 3).as_deref(), Some("abc"));
        assert_eq!(clean(Some(&json!(5)), 3), None);
        let value = json!({"s": "xyz", "n": 5, "f": 1.5, "b": true, "big": 1u64 << 60, "none": null, "list": [1]});
        let f = fields(&value, &["s", "n", "f", "b", "big", "none", "list", "missing"], 2);
        assert_eq!(
            Json::Obj(f).dumps(false),
            r#"{"s": "xy", "n": 5, "f": 1.5, "b": true}"#,
            "an integer beyond 2**53, null and a list are dropped"
        );
        assert!(fields(&json!([1]), &["s"], 5).is_empty());
    }

    #[test]
    fn a_tested_run_has_validated_receipts() {
        let (view, run) = tested_run();
        let facts = run_facts(&host(), &view, &Config::default(), &run);
        let map = to_map(&facts);
        assert_eq!(map["latest_checks"]["test"]["controller_validated"], true);
        assert_eq!(
            map["latest_checks"]["test"]["commands"],
            json!({"count": 2, "exit_codes": [0, 0]})
        );
        assert_eq!(map["latest_checks"]["review"]["approved"], true);
        assert_eq!(map["latest_checks"]["review"]["head"], HEAD);
        assert_eq!(map["omitted_linked_actions"], 0);
        assert_eq!(map["completion"], json!({"action": "verify"}));
        // Key order is the order v1 inserts keys in.
        let order: Vec<&str> = facts.0.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            order,
            [
                "id",
                "project",
                "status",
                "base_commit",
                "tested_commit",
                "verified_commit",
                "target_branch",
                "completion_action",
                "source_context",
                "completion",
                "publication",
                "publication_wait",
                "ci_recovery",
                "latest_checks",
                "idea",
                "summary",
                "linked_actions",
                "omitted_linked_actions"
            ]
        );
    }

    #[test]
    fn a_receipt_is_not_trusted_when_the_trusted_commands_do_not_match() {
        let (view, run) = tested_run();
        let stale = Fake {
            evidence_ok: false,
            ..host()
        };
        let map = to_map(&run_facts(&stale, &view, &Config::default(), &run));
        assert_eq!(map["latest_checks"]["test"]["controller_validated"], false);
        assert!(map["latest_checks"]["test"].get("commands").is_none());
        let unapproved = Fake {
            approved: false,
            ..host()
        };
        let map = to_map(&run_facts(&unapproved, &view, &Config::default(), &run));
        assert_eq!(map["latest_checks"]["review"]["controller_validated"], false);
        assert!(map["latest_checks"]["review"].get("approved").is_none());
    }

    #[test]
    fn a_receipt_for_another_head_or_a_failed_command_is_not_validated() {
        let (mut view, mut run) = tested_run();
        run["verified_commit"] = json!("b".repeat(40));
        run["tested_commit"] = json!("b".repeat(40));
        let map = to_map(&run_facts(&host(), &view, &Config::default(), &run));
        assert_eq!(map["latest_checks"]["test"]["controller_validated"], false);
        let (mut other, run) = tested_run();
        put_step(
            &mut other,
            json!({"id": "job-1", "run_id": "run-1", "project": "demo", "stage": "test", "status": "succeeded",
            "attempt": 1, "result": {"ok": true, "data": {"git": {"head": HEAD, "base_commit": BASE},
                "commands": [{"argv": ["check"], "returncode": 1}]}}}),
        );
        let map = to_map(&run_facts(&host(), &other, &Config::default(), &run));
        assert_eq!(map["latest_checks"]["test"]["controller_validated"], false);
        // The owner may point the receipt at one job: another job's receipt does not count.
        let mut pinned = run.clone();
        pinned["tested_job_id"] = json!("job-9");
        view.put_setting("unused", json!(null));
        let (view2, _) = tested_run();
        let map = to_map(&run_facts(&host(), &view2, &Config::default(), &pinned));
        assert_eq!(map["latest_checks"]["test"]["controller_validated"], false);
    }

    #[test]
    fn the_active_stage_and_latest_failure_are_named() {
        let (mut view, run) = tested_run();
        put_step(
            &mut view,
            json!({"id": "job-3", "run_id": "run-1", "project": "demo", "stage": "merge", "status": "queued",
            "attempt": 1, "harness": null, "publication_pending": {"pending": true, "pr_number": 7,
            "pr_url": "https://github.com/acme/demo/pull/7", "head": HEAD, "target_branch": "main", "phase": "polling"},
            "publication_polling": {"polls": 3}}),
        );
        put_step(
            &mut view,
            json!({"id": "job-4", "run_id": "run-1", "project": "demo", "stage": "deploy", "status": "failed",
            "attempt": 2, "result": {"summary": "boom\u{1}", "data": {"failure": {"category": "network", "reason": "reset"}}}}),
        );
        let config = Config::from_v1(&json!({"projects": {"demo": {"github_repo": "acme/demo"}}}));
        let map = to_map(&run_facts(&host(), &view, &config, &run));
        assert_eq!(map["current_stage"]["id"], "job-3");
        assert_eq!(map["current_stage"]["publication_pending"]["pr_number"], 7);
        assert_eq!(map["current_stage"]["publication_polling"], json!({"polls": 3}));
        assert_eq!(
            map["current_stage"]["execution_state"],
            "waiting_for_github_checks_after_prior_publication_attempt"
        );
        assert_eq!(
            map["latest_failure"],
            json!({"id": "job-4", "stage": "deploy", "status": "failed", "attempt": 2, "summary": "boom",
                "category": "network", "reason": "reset"})
        );
        // A pending anchor for another repository is dropped.
        let other = Config::from_v1(&json!({"projects": {"demo": {"github_repo": "acme/other"}}}));
        let map = to_map(&run_facts(&host(), &view, &other, &run));
        assert!(map["current_stage"].get("publication_pending").is_none());
    }

    #[test]
    fn the_facts_stay_within_eight_thousand_characters() {
        let (view, mut run) = tested_run();
        run["idea"] = json!("long idea ".repeat(900));
        run["summary"] = json!("long summary ".repeat(900));
        let facts = run_facts(&host(), &view, &Config::default(), &run);
        let text = Json::Obj(facts.clone()).dumps(false);
        assert!(text.chars().count() <= 8000, "{}", text.chars().count());
        assert!(
            facts.str("idea").is_some_and(|s| !s.is_empty()),
            "halving keeps part of the idea"
        );
        // Unusually long identity labels trigger the compact form.
        run["target_branch"] = json!("x".repeat(100));
        run["project"] = json!("demo");
        let mut big = run.clone();
        big["completion"] = json!({"action": "verify", "reason": "r".repeat(120), "head": "h".repeat(120), "target_branch": "t".repeat(120),
            "test_job_id": "t".repeat(120), "review_job_id": "r".repeat(120), "merge_job_id": "m".repeat(120),
            "deploy_job_id": "d".repeat(120), "via_run_id": "", "source_head": "s".repeat(120)});
        big["publication"] = json!({"status": "x".repeat(120), "pr_url": "u".repeat(120), "source_head": "s".repeat(120),
            "integrated_head": "i".repeat(120), "run_id": "r".repeat(120), "target_branch": "t".repeat(120)});
        let facts = run_facts(&host(), &view, &Config::default(), &big);
        assert!(Json::Obj(facts).dumps(false).chars().count() <= 8000);
    }

    #[test]
    fn linked_actions_group_by_child_run_and_count_requests() {
        let (mut view, run) = tested_run();
        view.put(&Run::from_v1(&json!({"id": "run-2", "project": "demo", "status": "running", "summary": "Working",
            "continuation": {"source_run_id": "run-1"}, "source_context": {"github_repo": "acme/demo", "branch": "feature"},
            "base_commit": BASE})).expect("run"));
        for (id, run_id) in [("msg-1", "run-2"), ("msg-2", "run-2"), ("msg-3", "run-gone")] {
            view.put(
                &crate::entities::message::Message::from_v1(&json!({"id": id, "run_id": "run-1", "role": "assistant",
                "source": "controller_action", "action": {"kind": "merge", "status": "queued", "run_id": run_id,
                    "source_run_id": "run-1", "target_branch": "main"}}))
                .expect("message"),
            );
        }
        view.put(
            &crate::entities::message::Message::from_v1(&json!({"id": "msg-4", "run_id": "run-1", "role": "assistant",
            "source": "controller_action", "action": {"kind": "task", "status": "pending", "source_run_id": "run-1"}}))
            .expect("message"),
        );
        let links = linked_actions(&host(), &view, &Config::default(), &run);
        let kinds: Vec<(Option<&str>, Option<&str>)> =
            links.iter().map(|l| (l.str("run_id"), l.str("message_id"))).collect();
        // `run-gone` names a run that does not resolve, so it is skipped; the task action without a run id is kept
        // under its message id.
        assert_eq!(kinds, [(Some("run-2"), Some("msg-2")), (None, Some("msg-4"))]);
        assert_eq!(links[0].get("request_count"), Some(&Json::from(2usize)));
        assert_eq!(links[0].str("child_status"), Some("running"));
        assert_eq!(links[0].obj("source_context").str("branch"), Some("feature"));
    }

    #[test]
    fn current_jobs_picks_the_current_cycle_and_counts_the_rest() {
        let (mut view, run) = tested_run();
        for n in 0..14 {
            put_step(
                &mut view,
                json!({"id": format!("impl-{n:02}"), "run_id": "run-1", "stage": "implement", "status": "succeeded",
                "cycle": 0, "created_at": format!("2026-01-01T00:00:{n:02}Z")}),
            );
        }
        put_step(
            &mut view,
            json!({"id": "old", "run_id": "run-1", "stage": "plan", "status": "failed", "cycle": 1,
            "attempt_history": [{"reason": "x"}, {"reason": "y"}]}),
        );
        put_step(
            &mut view,
            json!({"id": "answer-1", "run_id": "run-1", "stage": "answer", "status": "succeeded", "cycle": 0}),
        );
        let (jobs, history) = current_jobs(&view, &run);
        let ids: Vec<&str> = jobs.iter().map(|j| text(j, "id")).collect();
        assert_eq!(
            &ids[..2],
            ["impl-02", "impl-03"],
            "the last twelve implement steps, oldest first"
        );
        assert_eq!(ids.len(), 12 + 2, "twelve implement steps, the test and the review");
        assert_eq!(
            history.jobs, 3,
            "the two oldest implement steps and the old plan are history"
        );
        assert_eq!(history.failed_jobs, 1);
        assert_eq!(history.prior_attempts, 2);
        assert_eq!(Json::from(0usize).dumps(false), "0");
        assert_eq!(
            history.to_json().dumps(false),
            r#"{"jobs": 3, "failed_jobs": 1, "stages": {"implement": 2, "plan": 1}, "prior_attempts": 2}"#
        );
    }

    #[test]
    fn status_text_states_what_the_records_say() {
        let (view, run) = tested_run();
        let text = status_text(&host(), &view, &Config::default(), &run, false);
        assert_eq!(
            text,
            "Source branch: main\nConfigured target branch: main\n\
             Original task completion: verified; that historical receipt did not publish changes.\n\
             Original workflow status: completed\nOriginal result: Done"
        );
        let detailed = status_text(&host(), &view, &Config::default(), &run, true);
        assert!(detailed.contains("Current source cycle 0 receipts:"));
        assert!(detailed.contains(
            "- test: succeeded | source 0123456789abcdef0123456789abcdef01234567 | 2 trusted commands; exits 0,0"
        ));
        assert!(detailed.contains("Historical receipts omitted: 0 jobs, 0 failed/blocked jobs, 0 prior attempts."));
    }

    #[test]
    fn a_merged_publication_and_a_repair_are_reported_first() {
        let (view, mut run) = tested_run();
        run["publication"] = json!({"status": "merged", "target_branch": "main", "integrated_head": HEAD, "pr_url": "https://example.com/pr/1"});
        let text = status_text(&host(), &view, &Config::default(), &run, false);
        assert!(text.starts_with("Merged into main.\nPublished source: 0123456789abcdef0123456789abcdef01234567\nGitHub PR: https://example.com/pr/1\n"), "{text}");
        let mut repairing = run.clone();
        repairing["ci_recovery"] =
            json!({"status": "running", "attempt": 1, "limit": 2, "summary": "Fixing", "run_id": "run-9"});
        let text = status_text(&host(), &view, &Config::default(), &repairing, false);
        assert!(text.starts_with("CI repair running (attempt 1 of 2).\nFixing\nRepair run: run-9\nNo confirmed CI repair publication is recorded yet.\n"), "{text}");
        assert!(
            !text.contains("Original workflow status"),
            "a repair replaces the original status lines"
        );
    }

    #[test]
    fn a_delegated_completion_needs_its_receipt() {
        let (mut view, mut run) = tested_run();
        run["completion"] = json!({"action": "merge", "head": "c".repeat(40), "target_branch": "main", "via_run_id": "run-2",
            "reason": "ci_repair"});
        let repair =
            json!({"id": "run-2", "project": "demo", "status": "completed", "verified_commit": "c".repeat(40)});
        view.put(&Run::from_v1(&repair).expect("run"));
        let none = status_text(&host(), &view, &Config::default(), &run, false);
        assert!(
            none.starts_with(
                "CI repair completion needs verification; no confirmed delegated publication proof is available."
            ),
            "{none}"
        );
        // With a child whose own receipts validate, the proof is described.
        let mut child_view = MemView::new();
        let child = json!({"id": "run-2", "project": "demo", "status": "completed", "cycle": 0, "verified_commit": "c".repeat(40),
            "tested_commit": "c".repeat(40), "base_commit": BASE});
        child_view.put(&Run::from_v1(&child).expect("run"));
        child_view.put(&Run::from_v1(&run).expect("run"));
        let head = "c".repeat(40);
        put_step(
            &mut child_view,
            json!({"id": "t-1", "run_id": "run-2", "project": "demo", "stage": "test", "status": "succeeded",
            "result": {"ok": true, "data": {"git": {"head": head, "base_commit": BASE}, "commands": [{"returncode": 0}]}}}),
        );
        put_step(
            &mut child_view,
            json!({"id": "r-1", "run_id": "run-2", "project": "demo", "stage": "review", "status": "succeeded",
            "result": {"ok": true, "data": {"git": {"head": head, "base_commit": BASE}}}}),
        );
        let with = Fake {
            delegate: Some(child),
            ..host()
        };
        let text = status_text(&with, &child_view, &Config::default(), &run, true);
        assert!(text.starts_with(&format!("CI repair completed and merged into main.\nPublished source: {head}\nVerified and published by repair run: run-2\n")), "{text}");
        assert!(
            text.contains("Repair run verification receipts for published source"),
            "{text}"
        );
        assert!(text.contains("- test: t-1 | source "), "{text}");
        assert!(
            text.contains("Original run source cycle 0 receipts (separate from the repair's verification):"),
            "{text}"
        );
    }

    /// The scenario below was run through v1's own `question_evidence` with a stub controller: the facts text and
    /// the detailed status text are the bytes v1 produced.
    #[test]
    fn matches_what_v1_produces_for_the_same_records() {
        let (mut view, run) = tested_run();
        put_step(
            &mut view,
            json!({"id": "job-3", "run_id": "run-1", "project": "demo", "stage": "merge", "status": "queued",
            "attempt": 1, "harness": null, "publication_pending": {"pending": true, "pr_number": 7,
            "pr_url": "https://github.com/acme/demo/pull/7", "head": HEAD, "target_branch": "main", "phase": "polling"},
            "publication_polling": {"polls": 3}}),
        );
        put_step(
            &mut view,
            json!({"id": "job-4", "run_id": "run-1", "project": "demo", "stage": "deploy", "status": "failed",
            "attempt": 2, "worker_id": "w1", "result": {"summary": "boom\u{1}",
            "data": {"failure": {"category": "network", "reason": "reset"}}}}),
        );
        view.put(&crate::entities::worker::Worker::from_v1(&json!({"id": "w1", "machine": "host-b"})).expect("worker"));
        let config = Config::from_v1(&json!({"projects": {"demo": {"github_repo": "acme/demo"}}}));
        let expected_facts = r#"{"id": "run-1", "project": "demo", "status": "completed", "base_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "tested_commit": "0123456789abcdef0123456789abcdef01234567", "verified_commit": "0123456789abcdef0123456789abcdef01234567", "target_branch": "main", "completion_action": "verify", "source_context": {"github_repo": "acme/demo", "branch": "main"}, "completion": {"action": "verify"}, "publication": {}, "publication_wait": {}, "ci_recovery": {}, "latest_checks": {"test": {"id": "job-1", "status": "succeeded", "attempt": 1, "head": "0123456789abcdef0123456789abcdef01234567", "controller_validated": true, "commands": {"count": 2, "exit_codes": [0, 0]}}, "review": {"id": "job-2", "status": "succeeded", "attempt": 1, "head": "0123456789abcdef0123456789abcdef01234567", "controller_validated": true, "approved": true}}, "current_stage": {"id": "job-3", "stage": "merge", "status": "queued", "attempt": 1, "publication_pending": {"pending": true, "pr_number": 7, "pr_url": "https://github.com/acme/demo/pull/7", "head": "0123456789abcdef0123456789abcdef01234567", "target_branch": "main", "phase": "polling"}, "publication_polling": {"polls": 3}, "execution_state": "waiting_for_github_checks_after_prior_publication_attempt"}, "latest_failure": {"id": "job-4", "stage": "deploy", "status": "failed", "attempt": 2, "summary": "boom", "category": "network", "reason": "reset"}, "idea": "Add a page", "summary": "Done", "linked_actions": [], "omitted_linked_actions": 0}"#;
        let typed = Run::from_v1(&run).expect("run");
        assert_eq!(facts_text(&host(), &view, &config, &typed), expected_facts);
        let expected_detailed = "Source branch: main\nConfigured target branch: main\nOriginal task completion: verified; that historical receipt did not publish changes.\nOriginal workflow status: completed\nOriginal result: Done\n\nCurrent source cycle 0 receipts:\n- test: succeeded | source 0123456789abcdef0123456789abcdef01234567 | 2 trusted commands; exits 0,0\n- review: succeeded | source 0123456789abcdef0123456789abcdef01234567\n  Stage summary (agent description): {\"approved\": true}\n- merge: queued\n- deploy: failed | worker w1 | machine host-b\n  Stage summary (agent description): boom\n\nHistorical receipts omitted: 0 jobs, 0 failed/blocked jobs, 0 prior attempts. Full history remains in Details/events.";
        assert_eq!(status_text(&host(), &view, &config, &run, true), expected_detailed);
        let (jobs, history) = current_jobs(&view, &run);
        assert_eq!(
            jobs.iter().map(|j| text(j, "id")).collect::<Vec<_>>(),
            ["job-1", "job-2", "job-3", "job-4"]
        );
        assert_eq!(
            history.to_json().dumps(false),
            r#"{"jobs": 0, "failed_jobs": 0, "stages": {}, "prior_attempts": 0}"#
        );
        // A long idea and summary fit unchanged: 6,669 characters in v1.
        let mut big = run.clone();
        big["idea"] = json!("long idea ".repeat(900));
        big["summary"] = json!("long summary ".repeat(900));
        let facts = run_facts(&host(), &view, &config, &big);
        assert_eq!(Json::Obj(facts.clone()).dumps(false).chars().count(), 6669);
        assert_eq!(facts.str("idea").map(|s| s.chars().count()), Some(4000));
        assert_eq!(facts.str("summary").map(|s| s.chars().count()), Some(1200));
    }

    #[test]
    fn the_live_binding_reads_a_verdict_through_structured() {
        // The one part of `Live` that does not wait on another package: `plan::structured` is a seam of P1-03, so
        // only the shape of an unparsable value is checked here without calling it.
        assert!(!Live.review_approved(&json!("not an object")));
        let _ = Live;
    }
}
