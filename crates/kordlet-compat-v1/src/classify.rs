//! The v1 result classifier: a v1 job result as a typed failure code or a gate result.
//!
//! [`v1_signature`] is v1's `recovery.classify_failure` (`swarmhub/recovery.py:75-137`), ported exactly, including
//! its fingerprint; a differential property test compares it with v1. [`structured`] is v1's `controller.structured`
//! (`swarmhub/controller.py:49-82`), which reads a plan or review verdict object from a result. [`classify_v1_job`]
//! turns the signature into a [`Classified`]:
//!
//! * a successful step is no failure; a successful review or test step is the gate result `pass`;
//! * a review v1 stopped because the reviewer asked for changes is the gate result `findings`: the gate ran and
//!   judged the work, so it is excluded from failure rates and labels (`ARCHITECTURE.md` 11.3). v1 stores such a
//!   review as `ok: false` with no `error`, no `data.failure` and the verdict's summary in place of the answer (see
//!   `review_rejection`). An unreadable verdict (v1's `review_verdict_unreadable`) is `model.output_invalid`, and a
//!   review whose evidence v1 rejected (`Invalid worker evidence:`) is an integrity failure;
//! * every other signature maps through `kordlet_types::failure` (v1 reasons, then v1 provider codes), and a reason
//!   with no better code is refined from the diagnostic texts the way v1's `attention.cause`
//!   (`swarmhub/attention.py:25-96`) and the adapters' diagnostic categories (`swarmhub/adapters.py:67-105`) read
//!   them. No text goes into a code's parameters, only v1's own codes.

use kordlet_types::failure::{V1Outcome, classify_v1_reason, from_v1_provider_code, from_v1_reason};
use kordlet_types::{FailureClass, FailureCode, GateResult, sha256};
use serde_json::{Map, Value, json};

/// A classified v1 result.
#[derive(Debug, Clone, PartialEq)]
pub struct Classified {
    pub failure: Option<FailureCode>,
    pub gate: Option<GateResult>,
}

const INFRA: &[&str] = &[
    "authentication",
    "quota",
    "model",
    "network",
    "runtime",
    "sandbox",
    "dependency",
    "context",
    "lease",
];
const INTEGRITY: &[&str] = &[
    "checksum_mismatch",
    "source_mismatch",
    "signature_mismatch",
    "reference_mismatch",
    "artifact_missing",
    "artifact_invalid",
    "dependency_lock_changed",
    "readonly_modified",
    "evidence_modified_source",
    "tests_modified_source",
    "invalid_worker_evidence",
    "identity_mismatch",
    "invalid_context",
];
const AUTHORITY: &[&str] = &[
    "scope_denied",
    "permission_denied",
    "dependency_not_authorized",
    "dependency_scope",
    "dependency_hooks_policy",
    "dependency_requirements_policy",
    "dependency_manager_unpinned",
    "dependency_lock_missing",
    "dependency_manifest_invalid",
    "dependency_manifest_limit",
];
const TRANSPORT: &[&str] = &[
    "transport",
    "transport_unavailable",
    "fetch_unavailable",
    "controller_unavailable",
    "timeout",
    "network",
];
const INFRA_REASONS_EXTRA: &[&str] = &[
    "evidence_transport",
    "lease_expired",
    "worker_unavailable",
    "process_start_failed",
    "incomplete_agent_stream",
    "completed_cleanup_failed",
    "agent_failed",
    "disk_full",
    "dependency_tool_missing",
    "dependency_timeout",
    "dependency_install_failed",
    "dependency_install_incomplete",
    "reader_unavailable",
    "context_missing",
    "unclassified_executor_failure",
    "answer_generation_failed",
    "review_verdict_unreadable",
];
const PROVIDER_CODES: &[&str] = &[
    "model_not_found",
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "rate_limit_error",
    "overloaded_error",
    "api_error",
    "server_error",
];
const INFRA_STOPS: &[&str] = &[
    "lease_expired",
    "worker_unavailable",
    "process_start_failed",
    "incomplete_agent_stream",
    "completed_cleanup_failed",
    "timeout",
    "agent_failed",
    "review_verdict_unreadable",
];
const KNOWN_KINDS_EXTRA: &[&str] = &[
    "evidence",
    "integrity",
    "authority",
    "configuration",
    "policy",
    "code",
    "test",
    "review",
    "plan",
];

fn infra_reason(reason: &str) -> bool {
    INFRA.contains(&reason) || TRANSPORT.contains(&reason) || INFRA_REASONS_EXTRA.contains(&reason)
}

/// v1's `_code`: the value when it is a string of 1 to 96 characters from `[a-zA-Z0-9_.:-]`, else `unknown`.
pub fn code(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s))
            if (1..=96).contains(&s.chars().count())
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c)) =>
        {
            s.clone()
        }
        _ => "unknown".to_string(),
    }
}

/// Whether Python's `str(value).startswith(prefix)` holds for a JSON value whose `str` can start with letters only
/// when it is a string (numbers, `True`/`False`/`None`, lists and dicts never start with these prefixes).
fn starts(value: Option<&Value>, prefix: &str) -> bool {
    matches!(value, Some(Value::String(s)) if s.starts_with(prefix))
}

/// `stage in {...}` with Python's rule that an unhashable stage (a list or a dict) raises `TypeError`.
fn stage_in(stage: &Value, set: &[&str]) -> Result<bool, &'static str> {
    match stage {
        Value::Array(_) | Value::Object(_) => Err("TypeError"),
        Value::String(s) => Ok(set.contains(&s.as_str())),
        _ => Ok(false),
    }
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

/// v1's `recovery.classify_failure(job)`, exactly: the signature `{category, reason, stage, failure_kind,
/// provider_code, exit_codes, fingerprint}`, or the class of the exception v1 raises.
pub fn v1_signature(job: &Value) -> Result<Value, &'static str> {
    let Some(jobm) = job.as_object() else {
        return Err("AttributeError");
    };
    let result = match jobm.get("result") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err("ValueError"),
    };
    let data = obj(result.get("data"));
    let failure = obj(data.get("failure"));
    let mut category = code(failure.get("category"));
    let mut reason = match failure.get("reason") {
        Some(v) => code(Some(v)),
        None => code(result.get("error")),
    };
    let stage = jobm.get("stage").cloned().unwrap_or(Value::Null);
    let summary = result.get("summary");
    let truthy = kordlet_domain::entities::run::truthy;
    let set = |c: &str, r: &str, cat: &mut String, rea: &mut String| {
        *cat = c.to_string();
        *rea = r.to_string();
    };
    if result.get("ok") == Some(&Value::Bool(true)) {
        set("success", "stage_succeeded", &mut category, &mut reason);
    } else if (reason == "cancelled" || reason == "dependency_cancelled")
        && jobm.get("status") == Some(&Value::String("failed".into()))
    {
        if stage_in(&stage, &["merge", "deploy"])? {
            set(
                "authority",
                "publication_reconciliation_required",
                &mut category,
                &mut reason,
            );
        } else {
            set("infrastructure", "worker_unavailable", &mut category, &mut reason);
        }
    } else if reason == "cancelled" || reason == "dependency_cancelled" {
        set("cancelled", "operator_cancelled", &mut category, &mut reason);
    } else if stage_in(&stage, &["implement", "test"])?
        && (reason == "dependency_merge_conflict" || starts(summary, "Dependency merge conflict"))
    {
        set("code", "dependency_merge_conflict", &mut category, &mut reason);
    } else if stage_in(&stage, &["merge", "deploy"])? {
        set(
            "authority",
            "publication_reconciliation_required",
            &mut category,
            &mut reason,
        );
    } else if INTEGRITY.contains(&reason.as_str())
        || category == "integrity"
        || starts(summary, "Invalid worker evidence:")
    {
        category = "integrity".into();
    } else if AUTHORITY.contains(&reason.as_str())
        || ["authority", "configuration", "policy"].contains(&category.as_str())
        || jobm.get("dispatch_blocked").is_some_and(truthy)
    {
        category = "authority".into();
    } else if category == "evidence" {
        if TRANSPORT.contains(&reason.as_str()) {
            set("infrastructure", "evidence_transport", &mut category, &mut reason);
        } else {
            set("integrity", "evidence_unverified", &mut category, &mut reason);
        }
    } else if INFRA.contains(&category.as_str()) {
        let r = if reason != "unknown" {
            reason.clone()
        } else {
            code(failure.get("category"))
        };
        set("infrastructure", &r, &mut category, &mut reason);
    } else if INFRA_STOPS.contains(&reason.as_str()) {
        category = "infrastructure".into();
    } else if category == "unknown" && !["unknown", "command_failed", "invalid_plan"].contains(&reason.as_str()) {
        set(
            "infrastructure",
            "unclassified_executor_failure",
            &mut category,
            &mut reason,
        );
    } else if ["code", "test", "review", "plan"].contains(&category.as_str())
        || stage_in(&stage, &["test", "review"])?
        || reason == "invalid_plan"
    {
        let r = if stage == Value::String("plan".into()) {
            "invalid_plan"
        } else {
            "code_findings"
        };
        set("code", r, &mut category, &mut reason);
    } else {
        set(
            "infrastructure",
            "unclassified_executor_failure",
            &mut category,
            &mut reason,
        );
    }
    if stage == Value::String("answer".into()) && category == "code" {
        set("infrastructure", "answer_generation_failed", &mut category, &mut reason);
    }
    let mut failure_kind = code(failure.get("category"));
    if !(INFRA.contains(&failure_kind.as_str()) || KNOWN_KINDS_EXTRA.contains(&failure_kind.as_str())) {
        failure_kind = "unknown".into();
    }
    if category == "infrastructure" && !infra_reason(&reason) {
        reason = if INFRA.contains(&failure_kind.as_str()) {
            failure_kind.clone()
        } else {
            "unclassified_executor_failure".into()
        };
    } else if category == "integrity" && !(INTEGRITY.contains(&reason.as_str()) || reason == "evidence_unverified") {
        reason = "integrity_failure".into();
    } else if category == "authority"
        && !(AUTHORITY.contains(&reason.as_str()) || reason == "publication_reconciliation_required")
    {
        reason = "authority_required".into();
    }
    let codes: Vec<Value> = match data.get("commands") {
        Some(Value::Array(items)) => items
            .iter()
            .take(30)
            .filter_map(|r| r.as_object()?.get("returncode"))
            .filter(|c| matches!(c, Value::Bool(_)) || c.is_i64() || c.is_u64())
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let provider = code(failure.get("provider_code"));
    let provider = if PROVIDER_CODES.contains(&provider.as_str()) {
        provider
    } else {
        "unknown".into()
    };
    let signature = json!({
        "category": category, "reason": reason, "stage": stage, "failure_kind": failure_kind,
        "provider_code": provider, "exit_codes": codes,
    });
    let digest = hex::encode(sha256(py_dumps(&signature).as_bytes()));
    let mut out = signature;
    if let Value::Object(m) = &mut out {
        m.insert("fingerprint".into(), Value::String(digest));
    }
    Ok(out)
}

/// Python's `json.dumps(value, sort_keys=True, separators=(",", ":"))` (ASCII output).
pub fn py_dumps(value: &Value) -> String {
    let mut out = String::new();
    dump(value, &mut out);
    out
}

fn dump(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                out.push_str(&n.to_string());
            } else {
                out.push_str(&py_float(n.as_f64().unwrap_or(0.0)));
            }
        }
        Value::String(s) => dump_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                dump(v, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                dump_str(k, out);
                out.push(':');
                dump(&map[k], out);
            }
            out.push('}');
        }
    }
}

fn dump_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr(float)`: the shortest round-tripping digits, in exponent form when the exponent is below -4 or at
/// least 16.
pub fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if f.is_sign_negative() { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let point = exp + 1;
        let body = if point <= 0 {
            format!("0.{}{}", "0".repeat(usize::try_from(-point).unwrap_or(0)), digits)
        } else {
            let point = usize::try_from(point).unwrap_or(0);
            if digits.len() <= point {
                format!("{}{}.0", digits, "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        };
        format!("{sign}{body}")
    } else {
        let mut m = digits[..1].to_string();
        if digits.len() > 1 {
            m.push('.');
            m.push_str(&digits[1..]);
        }
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{m}e{esign}{:02}", exp.abs())
    }
}

fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        out.push(&s[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r'
            && let Some((j, '\n')) = chars.peek().copied()
        {
            chars.next();
            end = j + 1;
        }
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn trailing_object(raw: &str) -> Option<Map<String, Value>> {
    let mut text = raw.trim_end_matches(py_isspace);
    if let Some(t) = text.strip_suffix("```") {
        text = t.strip_suffix('\n').unwrap_or(t);
    }
    let text = text.trim_end_matches(py_isspace);
    let mut position = text.len();
    let mut tries = 0;
    while tries < 64 {
        let found = text[..position].rfind('{')?;
        position = found;
        tries += 1;
        let mut stream = serde_json::Deserializer::from_str(&text[found..]).into_iter::<Value>();
        let Some(Ok(value)) = stream.next() else { continue };
        if found + stream.byte_offset() == text.len()
            && let Value::Object(map) = value
            && (map.contains_key("approved") || map.contains_key("tasks"))
        {
            return Some(map);
        }
    }
    None
}

/// v1's `controller.structured(result)`: the plan or verdict object of a result, or the class of the exception v1
/// raises (`ValueError` when there is none).
pub fn structured(result: &Value) -> Result<Map<String, Value>, &'static str> {
    let Some(result) = result.as_object() else {
        return Err("AttributeError");
    };
    if let Some(Value::Object(data)) = result.get("data")
        && (data.contains_key("tasks") || data.contains_key("approved"))
    {
        return Ok(data.clone());
    }
    let raw = match result.get("summary") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err("AttributeError"),
    };
    let mut raw = py_strip(raw).to_string();
    if raw.starts_with("```") {
        let lines = py_splitlines(&raw);
        let inner = if lines.len() > 2 {
            lines[1..lines.len() - 1].join("\n")
        } else {
            String::new()
        };
        raw = py_strip(&inner).to_string();
    }
    let value = match serde_json::from_str::<Value>(&raw) {
        Ok(v) => v,
        Err(_) => Value::Object(trailing_object(&raw).ok_or("ValueError")?),
    };
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("ValueError"),
    }
}

/// Phrases v1's `attention.cause` reads as a usage limit.
const LIMIT_WORDS: &[&str] = &[
    "usage limit",
    "session limit",
    "weekly limit",
    "hit your limit",
    "rate limit",
    "quota",
];

/// The diagnostic categories of v1's adapters, with the terms that select them, in v1's order.
const DIAGNOSTIC_TERMS: &[(&str, &[&str])] = &[
    (
        "authentication",
        &[
            "unauthorized",
            "not logged in",
            "authentication",
            "authenticate",
            "oauth",
            "login required",
            "please log in",
            "invalid api key",
            "401",
            "keychain",
        ],
    ),
    (
        "quota",
        &[
            "rate limit",
            "rate_limit",
            "usage limit",
            "session limit",
            "weekly limit",
            "hit your limit",
            "quota",
            "429",
        ],
    ),
    (
        "model",
        &[
            "model not found",
            "unsupported model",
            "model is not supported",
            "model does not exist",
            "invalid model",
            "model_not_found",
        ],
    ),
    (
        "sandbox",
        &[
            "sandbox",
            "operation not permitted",
            "permission denied",
            "permissiondenied",
        ],
    ),
    (
        "network",
        &[
            "connection",
            "connect error",
            "network",
            "dns",
            "proxy",
            "certificate",
            "tls",
            "stream disconnected",
            "streamdisconnected",
            "timed out",
            "fetch failed",
        ],
    ),
    (
        "runtime",
        &[
            "no such file",
            "not found",
            "dyld",
            "exec format",
            "cannot find module",
            "bad cpu",
            "runtime",
            "fatal",
        ],
    ),
];

fn refine(result: &Map<String, Value>) -> Option<FailureCode> {
    let failure = obj(result.get("data"))
        .get("failure")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let summary = result.get("summary").and_then(Value::as_str).unwrap_or_default();
    let message = format!(
        "{} {summary}",
        failure.get("message").and_then(Value::as_str).unwrap_or_default()
    );
    let low = message.to_lowercase();
    let error = result.get("error").and_then(Value::as_str).unwrap_or_default();
    let reason = failure.get("reason").and_then(Value::as_str).unwrap_or(error);
    let category = failure.get("category").and_then(Value::as_str).unwrap_or_default();
    let pick = |r: &str| Some(from_v1_reason(r));
    if reason == "disk_full" || low.contains("no space left on device") {
        return pick("disk_full");
    }
    if error == "output_limit" {
        return pick("output_limit");
    }
    if error == "timeout" && reason != "lease_expired" {
        return pick("timeout");
    }
    if category == "quota" || (category == "provider" && LIMIT_WORDS.iter().any(|w| low.contains(w))) {
        return pick("quota");
    }
    if summary.starts_with("Hub ") || (reason == "authority_required" && summary.to_lowercase().contains("hub")) {
        return pick("hub_unavailable");
    }
    if reason == "lease_expired" || summary.to_lowercase().contains("lease expired") {
        return pick("lease_expired");
    }
    if low.contains("no final result") {
        return pick("agent_failed");
    }
    for (name, terms) in DIAGNOSTIC_TERMS {
        if terms.iter().any(|t| low.contains(t)) {
            return pick(name);
        }
    }
    None
}

fn unclassified(code: &FailureCode) -> bool {
    code.class == FailureClass::Internal && code.code == "unclassified"
}

/// A review step v1 stopped because its reviewer asked for changes.
///
/// v1 overwrites a rejected review's result with `{ok: false, summary: <the verdict's summary>}` and keeps the other
/// fields (`swarmhub/controller.py:1402-1403`): no `error`, no verdict object, no `data.failure`. An unreadable verdict
/// always carries `error: review_verdict_unreadable` (`controller.py:1398-1400`), a worker's own failure carries an
/// `error` or a `data.failure`, and evidence v1 rejected has a summary starting `Invalid worker evidence:`
/// (`controller.py:1411-1413`), which [`v1_signature`] reads as integrity. v1's `attention.cause` reads every other
/// stopped review as findings (`swarmhub/attention.py:90-93`). A result still holding a verdict object (one v1 had not
/// processed) is findings only when the verdict is `approved: false`.
fn review_rejection(stage: &str, result: &Map<String, Value>) -> Option<Classified> {
    if stage != "review" || result.get("ok") != Some(&Value::Bool(false)) || result.contains_key("error") {
        return None;
    }
    if obj(result.get("data")).contains_key("failure") || starts(result.get("summary"), "Invalid worker evidence:") {
        return None;
    }
    let findings = Classified {
        failure: None,
        gate: Some(GateResult::Findings),
    };
    match structured(&Value::Object(result.clone())) {
        Ok(verdict) if verdict.contains_key("approved") => Some(match verdict.get("approved") {
            Some(Value::Bool(false)) => findings,
            _ => Classified {
                failure: Some(from_v1_reason("review_verdict_unreadable").with_phase(stage)),
                gate: None,
            },
        }),
        _ => Some(findings),
    }
}

/// Classifies a v1 job (its `result`, `stage`, `status` and `dispatch_blocked`).
pub fn classify_v1_job(job: &Value) -> Classified {
    let stage = job.get("stage").and_then(Value::as_str).unwrap_or_default();
    let result = obj(job.get("result"));
    if let Some(gate) = review_rejection(stage, &result) {
        return gate;
    }
    let signature = match v1_signature(job) {
        Ok(s) => s,
        Err(class) => {
            return Classified {
                failure: Some(FailureCode::unclassified().with_param("v1_error", class)),
                gate: None,
            };
        }
    };
    let category = signature["category"].as_str().unwrap_or_default();
    let reason = signature["reason"].as_str().unwrap_or_default();
    let gate_stage = matches!(stage, "review" | "test");
    if category == "success" {
        return Classified {
            failure: None,
            gate: gate_stage.then_some(GateResult::Pass),
        };
    }
    if reason == "code_findings" {
        return match classify_v1_reason(reason, stage) {
            V1Outcome::Gate(g) => Classified {
                failure: None,
                gate: Some(g),
            },
            V1Outcome::Failure(f) => Classified {
                failure: Some(f.with_phase(stage)),
                gate: gate_stage.then_some(GateResult::Findings),
            },
        };
    }
    let kind = signature["failure_kind"].as_str().unwrap_or("unknown");
    let generic = matches!(reason, "agent_failed" | "unclassified_executor_failure");
    let mut failure = if generic && INFRA.contains(&kind) {
        // The worker named the infrastructure category; it says more than the generic stop.
        from_v1_reason(kind)
    } else {
        from_v1_reason(reason)
    };
    if unclassified(&failure) {
        let provider = signature["provider_code"].as_str().unwrap_or("unknown");
        if provider != "unknown" {
            failure = from_v1_provider_code(provider);
        } else if let Some(refined) = refine(&result) {
            failure = refined;
        }
    }
    let mut failure = failure.with_param("v1_category", category);
    if !stage.is_empty() {
        failure = failure.with_phase(stage);
    }
    if reason == "publication_reconciliation_required" {
        failure = failure.with_effect_possible(true);
    }
    failure.refresh_fingerprint();
    Classified {
        failure: Some(failure),
        gate: None,
    }
}

/// Classifies a v1 result reported by a step of `stage`; the step is taken as `failed` (an owner's cancel leaves a
/// step `cancelled`, which only [`classify_v1_job`] can see).
pub fn classify_v1(result: &Value, stage: &str) -> Classified {
    classify_v1_job(&json!({"result": result, "stage": stage, "status": "failed"}))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
pub fn service(deps: &kordlet_controller::ServiceDeps) -> Option<kordlet_controller::ServiceHandle> {
    let _ = deps;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(c: &Classified) -> Option<String> {
        c.failure.as_ref().map(FailureCode::full_code)
    }

    #[test]
    fn a_review_with_a_readable_rejection_is_findings_not_a_failure() {
        let result = json!({"ok": false, "summary": "{\"approved\": false, \"summary\": \"fix it\"}"});
        let c = classify_v1(&result, "review");
        assert_eq!(
            c,
            Classified {
                failure: None,
                gate: Some(GateResult::Findings)
            }
        );
        let fenced =
            json!({"ok": false, "summary": "Notes first.\n```json\n{\"approved\": false, \"summary\": \"x\"}\n```"});
        assert_eq!(classify_v1(&fenced, "review").gate, Some(GateResult::Findings));
    }

    #[test]
    fn a_rejection_as_v1_stores_it_is_findings() {
        // controller.py:1402-1403: the verdict's summary replaces the result's summary; no error, no verdict object.
        let stored = json!({"ok": false, "summary": "Handle the empty list",
                            "data": {"git": {"base_commit": "a", "head": "a"}}});
        assert_eq!(
            classify_v1(&stored, "review"),
            Classified {
                failure: None,
                gate: Some(GateResult::Findings)
            }
        );
        let bare = json!({"ok": false, "summary": "I could not decide"});
        assert_eq!(classify_v1(&bare, "review").gate, Some(GateResult::Findings));
    }

    #[test]
    fn an_unreadable_verdict_is_invalid_model_output() {
        let c = classify_v1(
            &json!({"ok": false, "error": "review_verdict_unreadable", "summary": "x",
                    "data": {"failure": {"category": "response_format", "reason": "review_verdict_unreadable"}}}),
            "review",
        );
        assert_eq!(full(&c).as_deref(), Some("model.output_invalid"));
        assert_eq!(c.gate, None);
        let unprocessed = json!({"ok": false, "summary": "{\"approved\": \"maybe\"}"});
        assert_eq!(
            full(&classify_v1(&unprocessed, "review")).as_deref(),
            Some("model.output_invalid")
        );
    }

    #[test]
    fn invalid_worker_evidence_in_a_review_is_integrity() {
        let c = classify_v1(
            &json!({"ok": false, "summary": "Invalid worker evidence: Expected a JSON object from the agent"}),
            "review",
        );
        let f = c.failure.expect("a failure, not findings");
        assert_eq!(f.class, FailureClass::Integrity, "{}", f.full_code());
        assert_eq!(c.gate, None);
    }

    #[test]
    fn a_review_worker_failure_is_not_findings() {
        let c = classify_v1(
            &json!({"ok": false, "summary": "Stopped",
                    "data": {"failure": {"category": "network", "message": "stream disconnected"}}}),
            "review",
        );
        assert!(c.failure.is_some());
        assert_ne!(c.gate, Some(GateResult::Findings));
    }

    #[test]
    fn success_is_no_failure_and_a_passing_gate_passes() {
        assert_eq!(classify_v1(&json!({"ok": true}), "test").gate, Some(GateResult::Pass));
        assert_eq!(
            classify_v1(&json!({"ok": true}), "implement"),
            Classified {
                failure: None,
                gate: None
            }
        );
    }

    #[test]
    fn a_worker_cancel_is_not_an_owner_cancel() {
        let worker = classify_v1(&json!({"ok": false, "error": "cancelled"}), "implement");
        assert_eq!(full(&worker).as_deref(), Some("capacity.node_offline"));
        let owner = classify_v1_job(&json!({"stage": "implement", "status": "cancelled",
                                             "result": {"ok": false, "error": "cancelled"}}));
        assert_eq!(full(&owner).as_deref(), Some("policy.operator_cancelled"));
        let publish = classify_v1(&json!({"ok": false, "error": "cancelled"}), "merge");
        let f = publish.failure.unwrap();
        assert_eq!(f.full_code(), "effect.outcome_unknown");
        assert!(f.effect_possible);
    }

    #[test]
    fn failed_tests_are_a_code_failure_and_findings() {
        let c = classify_v1(
            &json!({"ok": false, "error": "command_failed", "summary": "2 failed"}),
            "test",
        );
        assert_eq!(full(&c).as_deref(), Some("code.tests_failed"));
        assert_eq!(c.gate, Some(GateResult::Findings));
    }

    #[test]
    fn diagnostics_refine_unclassified_failures() {
        let quota = json!({"ok": false, "error": "agent_failed",
                           "data": {"failure": {"category": "quota", "message": "You hit your limit"}}});
        assert_eq!(
            full(&classify_v1(&quota, "implement")).as_deref(),
            Some("quota.window_exhausted")
        );
        let provider =
            json!({"ok": false, "data": {"failure": {"category": "provider", "provider_code": "overloaded_error"}}});
        assert_eq!(
            full(&classify_v1(&provider, "implement")).as_deref(),
            Some("transient.provider_overloaded")
        );
        let disk = json!({"ok": false, "summary": "write failed: No space left on device"});
        assert_eq!(
            full(&classify_v1(&disk, "implement")).as_deref(),
            Some("workspace.disk_full")
        );
        let auth = json!({"ok": false, "data": {"failure": {"category": "provider", "message": "Not logged in"}}});
        assert_eq!(full(&classify_v1(&auth, "plan")).as_deref(), Some("auth.login_expired"));
    }

    #[test]
    fn python_json_and_floats_are_reproduced() {
        let bs = '\\';
        let accented: String = [char::from_u32(0xe9).unwrap(), '\n'].iter().collect();
        assert_eq!(
            py_dumps(&json!({"b": [1, true, null], "a": accented})),
            format!("{{\"a\":\"{bs}u00e9{bs}n\",\"b\":[1,true,null]}}")
        );
        let emoji = char::from_u32(0x1F600).unwrap().to_string();
        assert_eq!(py_dumps(&json!(emoji)), format!("\"{bs}ud83d{bs}ude00\""));
        for (f, text) in [
            (1.0, "1.0"),
            (0.5, "0.5"),
            (1e16, "1e+16"),
            (1.5e-7, "1.5e-07"),
            (123456.789, "123456.789"),
            (0.0001, "0.0001"),
            (1e15, "1000000000000000.0"),
            (-2.5, "-2.5"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
        ] {
            assert_eq!(py_float(f), text, "{f}");
        }
    }

    #[test]
    fn structured_reads_plans_and_verdicts() {
        assert_eq!(
            structured(&json!({"data": {"approved": true}}))
                .unwrap()
                .get("approved"),
            Some(&json!(true))
        );
        assert_eq!(
            structured(&json!({"summary": "```json\n{\"tasks\": []}\n```"}))
                .unwrap()
                .get("tasks"),
            Some(&json!([]))
        );
        assert!(structured(&json!({"summary": "nothing"})).is_err());
        assert_eq!(structured(&json!({"summary": 3})), Err("AttributeError"));
        assert_eq!(structured(&json!({"summary": "[1]"})), Err("ValueError"));
        assert_eq!(py_splitlines("a\r\nb\rc\n"), vec!["a", "b", "c"]);
    }

    #[test]
    fn the_signature_raises_like_v1() {
        assert_eq!(v1_signature(&json!({"result": 3})), Err("ValueError"));
        assert_eq!(
            v1_signature(&json!({"stage": ["x"], "result": {"ok": false}})),
            Err("TypeError")
        );
        let s = v1_signature(&json!({"stage": "implement", "result": {"ok": false, "error": "timeout"}})).unwrap();
        assert_eq!(s["category"], json!("infrastructure"));
        assert_eq!(s["reason"], json!("timeout"));
        assert_eq!(s["fingerprint"].as_str().map(str::len), Some(64));
    }
}
