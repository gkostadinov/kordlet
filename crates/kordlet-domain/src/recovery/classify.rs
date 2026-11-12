//! Failure classification: v1's `classify_failure` (`swarmhub/recovery.py:75-137`), and the Python value semantics
//! the recovery policy relies on.
//!
//! v1's recovery policy reads JSON documents with Python's rules: `1 == 1.0 == True`, `in` on a string is a substring
//! test, `set()` of a dict is its keys, an unhashable value in a set raises `TypeError`, and its digests are
//! `json.dumps(sort_keys=True, separators=(",", ":"))` with ASCII escapes and Python's float `repr`. The port keeps
//! those rules in [`py`], so the decisions (and the fingerprints and failure ids, which are digests) are the same
//! for every input, including malformed ones.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use self::py::{PyError, code, digest, in_strs};

/// v1 `_INFRA` (`recovery.py:34`): failure categories that are infrastructure.
pub const INFRA: [&str; 9] = [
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
/// v1 `_INTEGRITY` (`recovery.py:35-37`).
pub const INTEGRITY: [&str; 13] = [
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
/// v1 `_RETRYABLE_INTEGRITY` (`recovery.py:40-41`): integrity stops a fresh attempt can clear.
pub const RETRYABLE_INTEGRITY: [&str; 7] = [
    "artifact_invalid",
    "artifact_missing",
    "checksum_mismatch",
    "readonly_modified",
    "evidence_modified_source",
    "evidence_unverified",
    "integrity_failure",
];
/// v1 `_AUTHORITY` (`recovery.py:42-44`).
pub const AUTHORITY: [&str; 10] = [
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
/// v1 `_TRANSPORT` (`recovery.py:45`).
pub const TRANSPORT: [&str; 6] = [
    "transport",
    "transport_unavailable",
    "fetch_unavailable",
    "controller_unavailable",
    "timeout",
    "network",
];
/// v1 `_INFRA_REASONS` beyond `_INFRA` and `_TRANSPORT` (`recovery.py:46-48`).
const INFRA_REASON_EXTRA: [&str; 17] = [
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
/// v1 `_PROVIDER_CODES` (`recovery.py:49-50`).
pub const PROVIDER_CODES: [&str; 8] = [
    "model_not_found",
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "rate_limit_error",
    "overloaded_error",
    "api_error",
    "server_error",
];

/// Whether `reason` is in v1's `_INFRA_REASONS`.
pub fn is_infra_reason(reason: &str) -> bool {
    INFRA.contains(&reason) || TRANSPORT.contains(&reason) || INFRA_REASON_EXTRA.contains(&reason)
}

/// What `classify_failure` returns: the failure signature and its fingerprint. Messages, paths and prompts are never
/// part of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Classified {
    /// `success`, `cancelled`, `code`, `integrity`, `authority` or `infrastructure`.
    pub category: String,
    /// The normalized reason code.
    pub reason: String,
    /// The step's `stage` as the document holds it (`null` when absent).
    pub stage: Value,
    /// The worker's failure category when it is a known one, else `unknown`.
    pub failure_kind: String,
    /// The provider's error code when it is a known one, else `unknown`.
    pub provider_code: String,
    /// The integer return codes of the first 30 command receipts (v1 counts a boolean as an integer).
    pub exit_codes: Vec<Value>,
    /// SHA-256 of the signature (every field above) as v1's `_digest`.
    pub fingerprint: String,
}

impl Classified {
    /// The v1 dict.
    pub fn to_v1(&self) -> Value {
        json!({"category": self.category, "reason": self.reason, "stage": self.stage,
            "failure_kind": self.failure_kind, "provider_code": self.provider_code,
            "exit_codes": self.exit_codes, "fingerprint": self.fingerprint})
    }
}

fn get<'v>(map: &'v Map<String, Value>, key: &str) -> Option<&'v Value> {
    map.get(key)
}

fn str_starts(value: Option<&Value>, prefix: &str) -> bool {
    // `str(x).startswith(prefix)`: only a string can start with these prefixes.
    value.and_then(Value::as_str).is_some_and(|s| s.starts_with(prefix))
}

/// [`classify_failure`] of a typed step.
pub fn classify_step(step: &crate::entities::step::Step) -> Result<Classified, PyError> {
    classify_failure(&step.to_v1())
}

/// v1 `classify_failure(job)`: the failure signature of a step document. Raises v1's `ValueError` when the result is
/// not an object, and v1's `TypeError` where Python would (an unhashable `stage`).
pub fn classify_failure(job: &Value) -> Result<Classified, PyError> {
    let Some(job) = job.as_object() else {
        return Err(PyError::attribute("'job' object has no attribute 'get'"));
    };
    let empty = Map::new();
    let result = match job.get("result") {
        None => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => return Err(PyError::value("Recovery requires a normalized result object")),
    };
    let data = match result.get("data") {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };
    let failure = match data.get("failure") {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };
    let mut category = code(failure.get("category"), "unknown");
    let reason_source = if failure.contains_key("reason") {
        failure.get("reason")
    } else {
        result.get("error")
    };
    let mut reason = code(reason_source, "unknown");
    let null = Value::Null;
    let stage = job.get("stage").unwrap_or(&null);
    let status_failed = job.get("status").and_then(Value::as_str) == Some("failed");
    let summary = result.get("summary");
    let set = |c: &str, r: &str| (c.to_string(), r.to_string());
    if result.get("ok") == Some(&Value::Bool(true)) {
        (category, reason) = set("success", "stage_succeeded");
    } else if (reason == "cancelled" || reason == "dependency_cancelled") && status_failed {
        // The worker stopped or its lease ran out. An owner's cancel leaves the step cancelled, not failed.
        (category, reason) = if in_strs(stage, &["merge", "deploy"])? {
            set("authority", "publication_reconciliation_required")
        } else {
            set("infrastructure", "worker_unavailable")
        };
    } else if reason == "cancelled" || reason == "dependency_cancelled" {
        (category, reason) = set("cancelled", "operator_cancelled");
    } else if in_strs(stage, &["implement", "test"])?
        && (reason == "dependency_merge_conflict" || str_starts(summary, "Dependency merge conflict"))
    {
        // Parallel steps changed the same lines. Workers before 2026-10-29 reported this as authority_required.
        (category, reason) = set("code", "dependency_merge_conflict");
    } else if in_strs(stage, &["merge", "deploy"])? {
        (category, reason) = set("authority", "publication_reconciliation_required");
    } else if INTEGRITY.contains(&reason.as_str())
        || category == "integrity"
        || str_starts(summary, "Invalid worker evidence:")
    {
        category = "integrity".to_string();
    } else if AUTHORITY.contains(&reason.as_str())
        || ["authority", "configuration", "policy"].contains(&category.as_str())
        || job.get("dispatch_blocked").is_some_and(crate::entities::run::truthy)
    {
        category = "authority".to_string();
    } else if category == "evidence" {
        // An ambiguous verification error must not be treated as a network retry.
        (category, reason) = if TRANSPORT.contains(&reason.as_str()) {
            set("infrastructure", "evidence_transport")
        } else {
            set("integrity", "evidence_unverified")
        };
    } else if INFRA.contains(&category.as_str()) {
        if reason == "unknown" {
            reason = code(failure.get("category"), "unknown");
        }
        category = "infrastructure".to_string();
    } else if [
        "lease_expired",
        "worker_unavailable",
        "process_start_failed",
        "incomplete_agent_stream",
        "completed_cleanup_failed",
        "timeout",
        "agent_failed",
        "review_verdict_unreadable",
    ]
    .contains(&reason.as_str())
    {
        category = "infrastructure".to_string();
    } else if category == "unknown" && !["unknown", "command_failed", "invalid_plan"].contains(&reason.as_str()) {
        (category, reason) = set("infrastructure", "unclassified_executor_failure");
    } else if ["code", "test", "review", "plan"].contains(&category.as_str())
        || in_strs(stage, &["test", "review"])?
        || reason == "invalid_plan"
    {
        category = "code".to_string();
        reason = if stage.as_str() == Some("plan") {
            "invalid_plan".to_string()
        } else {
            "code_findings".to_string()
        };
    } else {
        (category, reason) = set("infrastructure", "unclassified_executor_failure");
    }
    // Questions, including imported history, never acquire coding authority.
    if stage.as_str() == Some("answer") && category == "code" {
        (category, reason) = set("infrastructure", "answer_generation_failed");
    }
    let mut failure_kind = code(failure.get("category"), "unknown");
    let known_kind = INFRA.contains(&failure_kind.as_str())
        || [
            "evidence",
            "integrity",
            "authority",
            "configuration",
            "policy",
            "code",
            "test",
            "review",
            "plan",
        ]
        .contains(&failure_kind.as_str());
    if !known_kind {
        failure_kind = "unknown".to_string();
    }
    if category == "infrastructure" && !is_infra_reason(&reason) {
        reason = if INFRA.contains(&failure_kind.as_str()) {
            failure_kind.clone()
        } else {
            "unclassified_executor_failure".to_string()
        };
    } else if category == "integrity" && !INTEGRITY.contains(&reason.as_str()) && reason != "evidence_unverified" {
        reason = "integrity_failure".to_string();
    } else if category == "authority"
        && !AUTHORITY.contains(&reason.as_str())
        && reason != "publication_reconciliation_required"
    {
        reason = "authority_required".to_string();
    }
    let exit_codes: Vec<Value> = match data.get("commands") {
        Some(Value::Array(records)) => records
            .iter()
            .take(30)
            .filter_map(|record| record.as_object().and_then(|r| get(r, "returncode")))
            .filter(|rc| rc.is_i64() || rc.is_u64() || rc.is_boolean())
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let provider_code = code(failure.get("provider_code"), "unknown");
    let provider_code = if PROVIDER_CODES.contains(&provider_code.as_str()) {
        provider_code
    } else {
        "unknown".to_string()
    };
    let signature = json!({"category": category, "reason": reason, "stage": stage, "failure_kind": failure_kind,
        "provider_code": provider_code, "exit_codes": exit_codes});
    let fingerprint = digest(&signature);
    Ok(Classified {
        category,
        reason,
        stage: stage.clone(),
        failure_kind,
        provider_code,
        exit_codes,
        fingerprint,
    })
}

/// Python value semantics over JSON, as v1's recovery policy uses them.
pub mod py {
    use std::cmp::Ordering;
    use std::fmt;

    use serde_json::{Number, Value};
    use sha2::{Digest, Sha256};

    /// The exception class v1 raises; the class is part of the decision, the message is context.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PyErrorClass {
        ValueError,
        TypeError,
        AttributeError,
        KeyError,
    }

    /// An exception v1's recovery code would raise.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PyError {
        pub class: PyErrorClass,
        pub message: String,
    }

    impl PyError {
        /// A `ValueError`.
        pub fn value(message: &str) -> PyError {
            PyError {
                class: PyErrorClass::ValueError,
                message: message.to_string(),
            }
        }

        /// A `TypeError`.
        pub fn type_error(message: &str) -> PyError {
            PyError {
                class: PyErrorClass::TypeError,
                message: message.to_string(),
            }
        }

        /// An `AttributeError`.
        pub fn attribute(message: &str) -> PyError {
            PyError {
                class: PyErrorClass::AttributeError,
                message: message.to_string(),
            }
        }

        /// A `KeyError`.
        pub fn key(message: &str) -> PyError {
            PyError {
                class: PyErrorClass::KeyError,
                message: message.to_string(),
            }
        }

        /// The Python class name.
        pub fn class_name(&self) -> &'static str {
            match self.class {
                PyErrorClass::ValueError => "ValueError",
                PyErrorClass::TypeError => "TypeError",
                PyErrorClass::AttributeError => "AttributeError",
                PyErrorClass::KeyError => "KeyError",
            }
        }
    }

    impl fmt::Display for PyError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}: {}", self.class_name(), self.message)
        }
    }

    impl std::error::Error for PyError {}

    fn unhashable() -> PyError {
        PyError::type_error("unhashable type")
    }

    /// Whether Python can hash the value (lists and dicts cannot).
    pub fn hashable(value: &Value) -> bool {
        !matches!(value, Value::Array(_) | Value::Object(_))
    }

    /// `value in {"a", "b"}`: membership in a set of strings, `TypeError` for an unhashable value.
    pub fn in_strs(value: &Value, set: &[&str]) -> Result<bool, PyError> {
        if !hashable(value) {
            return Err(unhashable());
        }
        Ok(value.as_str().is_some_and(|s| set.contains(&s)))
    }

    /// A JSON number or boolean as Python sees it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Real {
        Int(i128),
        Float(f64),
    }

    fn real(value: &Value) -> Option<Real> {
        match value {
            Value::Bool(b) => Some(Real::Int(i128::from(*b))),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(Real::Int(i128::from(i)))
                } else if let Some(u) = n.as_u64() {
                    Some(Real::Int(i128::from(u)))
                } else {
                    n.as_f64().map(Real::Float)
                }
            }
            _ => None,
        }
    }

    fn real_eq(a: Real, b: Real) -> bool {
        match (a, b) {
            (Real::Int(x), Real::Int(y)) => x == y,
            (Real::Float(x), Real::Float(y)) => x == y,
            (Real::Int(i), Real::Float(f)) | (Real::Float(f), Real::Int(i)) => {
                f.fract() == 0.0 && f.abs() < 1.0e30 && (f as i128) == i
            }
        }
    }

    /// Python's `==` on JSON values: numbers and booleans compare by value, containers element by element.
    pub fn eq(a: &Value, b: &Value) -> bool {
        if let (Some(x), Some(y)) = (real(a), real(b)) {
            return real_eq(x, y);
        }
        match (a, b) {
            (Value::Null, Value::Null) => true,
            (Value::String(x), Value::String(y)) => x == y,
            (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq(p, q)),
            (Value::Object(x), Value::Object(y)) => {
                x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| eq(v, w)))
            }
            _ => false,
        }
    }

    /// `eq` with a missing value read as Python's `None`.
    pub fn eq_opt(a: Option<&Value>, b: Option<&Value>) -> bool {
        eq(a.unwrap_or(&Value::Null), b.unwrap_or(&Value::Null))
    }

    /// Python's `item in container` for a JSON container.
    pub fn contains(container: &Value, item: &Value) -> Result<bool, PyError> {
        match container {
            Value::Array(items) => Ok(items.iter().any(|x| eq(x, item))),
            Value::String(text) => match item {
                Value::String(needle) => Ok(text.contains(needle.as_str())),
                _ => Err(PyError::type_error("'in <string>' requires string as left operand")),
            },
            Value::Object(map) => {
                if !hashable(item) {
                    return Err(unhashable());
                }
                Ok(item.as_str().is_some_and(|k| map.contains_key(k)))
            }
            _ => Err(PyError::type_error("argument of type is not iterable")),
        }
    }

    /// The members of Python's `set(value)`.
    pub fn set_of(value: &Value) -> Result<Vec<Value>, PyError> {
        match value {
            Value::Array(items) => {
                if items.iter().any(|x| !hashable(x)) {
                    return Err(unhashable());
                }
                Ok(items.clone())
            }
            Value::String(text) => Ok(text.chars().map(|c| Value::String(c.to_string())).collect()),
            Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
            _ => Err(PyError::type_error("object is not iterable")),
        }
    }

    /// `set(a) <= set(b)`.
    pub fn subset(a: &Value, b: &Value) -> Result<bool, PyError> {
        let a = set_of(a)?;
        let b = set_of(b)?;
        Ok(a.iter().all(|x| b.iter().any(|y| eq(x, y))))
    }

    /// Python truthiness.
    pub fn truthy(value: Option<&Value>) -> bool {
        value.is_some_and(crate::entities::run::truthy)
    }

    /// v1 `_code`: the value when it is a code of 1 to 96 of `[a-zA-Z0-9_.:-]`, else the default.
    pub fn code(value: Option<&Value>, default: &str) -> String {
        match value.and_then(Value::as_str) {
            Some(s) if matches_class(s, 1, 96, |c| c.is_ascii_alphanumeric() || "_.:-".contains(c)) => s.to_string(),
            _ => default.to_string(),
        }
    }

    fn matches_class(s: &str, min: usize, max: usize, ok: impl Fn(char) -> bool) -> bool {
        let n = s.chars().count();
        (min..=max).contains(&n) && s.chars().all(ok)
    }

    /// v1 `_head`: a 40-digit lower-hex commit.
    pub fn head(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .filter(|s| is_hex(s, 40))
            .map(str::to_string)
    }

    /// Whether `s` is exactly `len` lower-hex digits.
    pub fn is_hex(s: &str, len: usize) -> bool {
        s.len() == len && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    }

    /// v1 `_identity`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
    pub fn identity(value: Option<&Value>) -> bool {
        let Some(s) = value.and_then(Value::as_str) else {
            return false;
        };
        let mut chars = s.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphanumeric() => {}
            _ => return false,
        }
        s.chars().count() <= 96 && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    }

    /// The execution identity pattern `[A-Za-z0-9_.:-]{1,256}`.
    pub fn execution_pattern(s: &str) -> bool {
        matches_class(s, 1, 256, |c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
    }

    /// A number as Python holds it: an `int` or a `float`.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum PyNum {
        Int(i64),
        Float(f64),
    }

    impl PyNum {
        /// The JSON value, keeping the type.
        pub fn to_value(self) -> Value {
            match self {
                PyNum::Int(i) => Value::from(i),
                PyNum::Float(f) => Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
            }
        }

        /// The value as a float.
        pub fn as_f64(self) -> f64 {
            match self {
                PyNum::Int(i) => i as f64,
                PyNum::Float(f) => f,
            }
        }

        /// A JSON number (not a boolean) as Python reads it.
        pub fn of(value: &Value) -> Option<PyNum> {
            let Value::Number(n) = value else {
                return None;
            };
            if let Some(i) = n.as_i64() {
                Some(PyNum::Int(i))
            } else {
                n.as_f64().map(PyNum::Float)
            }
        }

        /// `a - b`: an `int` when both are, else a `float`.
        pub fn minus(self, other: PyNum) -> PyNum {
            match (self, other) {
                (PyNum::Int(a), PyNum::Int(b)) => {
                    a.checked_sub(b).map_or(PyNum::Float(a as f64 - b as f64), PyNum::Int)
                }
                (a, b) => PyNum::Float(a.as_f64() - b.as_f64()),
            }
        }

        /// `a + b`.
        pub fn plus(self, other: PyNum) -> PyNum {
            match (self, other) {
                (PyNum::Int(a), PyNum::Int(b)) => {
                    a.checked_add(b).map_or(PyNum::Float(a as f64 + b as f64), PyNum::Int)
                }
                (a, b) => PyNum::Float(a.as_f64() + b.as_f64()),
            }
        }

        /// Python's ordering of two numbers.
        pub fn order(self, other: PyNum) -> Ordering {
            match (self, other) {
                (PyNum::Int(a), PyNum::Int(b)) => a.cmp(&b),
                (a, b) => a.as_f64().partial_cmp(&b.as_f64()).unwrap_or(Ordering::Equal),
            }
        }

        /// `self >= other`.
        pub fn ge(self, other: PyNum) -> bool {
            self.order(other) != Ordering::Less
        }

        /// Python's `max(a, b)`: `b` only when it is strictly greater.
        pub fn max(a: PyNum, b: PyNum) -> PyNum {
            if b.order(a) == Ordering::Greater { b } else { a }
        }

        /// Python's `min(a, b)`: `b` only when it is strictly smaller.
        pub fn min(a: PyNum, b: PyNum) -> PyNum {
            if b.order(a) == Ordering::Less { b } else { a }
        }
    }

    /// v1 `_number(value, name)`: a finite, non-negative int or float that is not a boolean, else `ValueError`.
    pub fn number(value: Option<&Value>, name: &str) -> Result<PyNum, PyError> {
        let invalid = || PyError::value(&format!("Invalid recovery {name}"));
        let n = value.and_then(PyNum::of).ok_or_else(invalid)?;
        if !n.as_f64().is_finite() || n.as_f64() < 0.0 {
            return Err(invalid());
        }
        Ok(n)
    }

    /// Python's `repr(float)`: the shortest round-trip digits, in fixed notation for exponents -4 to 15, else
    /// scientific with a signed exponent of at least two digits.
    pub fn float_repr(f: f64) -> String {
        if f.is_nan() {
            return "NaN".to_string();
        }
        if f.is_infinite() {
            return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
        }
        let sci = format!("{:e}", f.abs());
        let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
        let exp: i32 = exp.parse().unwrap_or(0);
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let sign = if f.is_sign_negative() { "-" } else { "" };
        let decpt = exp + 1;
        let body = if f == 0.0 {
            "0.0".to_string()
        } else if decpt > -4 && decpt <= 16 {
            if decpt <= 0 {
                format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
            } else if (decpt as usize) >= digits.len() {
                format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
            } else {
                format!("{}.{}", &digits[..decpt as usize], &digits[decpt as usize..])
            }
        } else {
            let rest = &digits[1..];
            let mant = if rest.is_empty() {
                digits[..1].to_string()
            } else {
                format!("{}.{}", &digits[..1], rest)
            };
            let e = decpt - 1;
            format!("{mant}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
        };
        format!("{sign}{body}")
    }

    fn number_text(n: &Number) -> String {
        if let Some(i) = n.as_i64() {
            i.to_string()
        } else if let Some(u) = n.as_u64() {
            u.to_string()
        } else {
            float_repr(n.as_f64().unwrap_or(0.0))
        }
    }

    /// Python's `str(value)` for the scalars v1 formats; a container gives text with brackets.
    pub fn str_of(value: &Value) -> String {
        match value {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            Value::Number(n) => number_text(n),
            Value::String(s) => s.clone(),
            Value::Array(_) => format!("[{}]", dumps(value)),
            Value::Object(_) => format!("{{{}}}", dumps(value)),
        }
    }

    fn escape(s: &str, out: &mut String) {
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
                ' '..='~' => out.push(c),
                _ => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
        }
        out.push('"');
    }

    fn dump(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&number_text(n)),
            Value::String(s) => escape(s, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    dump(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    escape(key, out);
                    out.push(':');
                    dump(&map[key], out);
                }
                out.push('}');
            }
        }
    }

    /// `json.dumps(value, sort_keys=True, separators=(",", ":"))`.
    pub fn dumps(value: &Value) -> String {
        let mut out = String::new();
        dump(value, &mut out);
        out
    }

    /// v1 `_digest`: SHA-256 hex of [`dumps`].
    pub fn digest(value: &Value) -> String {
        hex::encode(Sha256::digest(dumps(value).as_bytes()))
    }

    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    fn digits(s: &str) -> Option<i64> {
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }

    /// `datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()` for the forms v1 writes:
    /// `YYYY-MM-DD[THH:MM[:SS[.fff|.ffffff]]][±HH:MM]`. A time without an offset is read as UTC (Python would use the
    /// local zone; v1 always writes an offset). Anything else is v1's `ValueError`.
    pub fn iso_timestamp(text: &str) -> Result<f64, PyError> {
        let invalid = || PyError::value(&format!("Invalid isoformat string: {text:?}"));
        let text = text.replace('Z', "+00:00");
        if !text.is_ascii() || text.len() < 10 {
            return Err(invalid());
        }
        let (date, rest) = text.split_at(10);
        let b = date.as_bytes();
        if b[4] != b'-' || b[7] != b'-' {
            return Err(invalid());
        }
        let year = digits(&date[..4]).ok_or_else(invalid)?;
        let month = digits(&date[5..7]).ok_or_else(invalid)?;
        let day = digits(&date[8..10]).ok_or_else(invalid)?;
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        if year < 1 || !(1..=12).contains(&month) || day < 1 || day > month_days[(month - 1) as usize] {
            return Err(invalid());
        }
        let (mut hour, mut minute, mut second, mut micro, mut offset_s) = (0i64, 0i64, 0i64, 0i64, 0i64);
        if !rest.is_empty() {
            let time = rest.strip_prefix('T').ok_or_else(invalid)?;
            let split = time.find(['+', '-']).unwrap_or(time.len());
            let (clock, zone) = time.split_at(split);
            let (hms, frac) = match clock.split_once('.') {
                Some((hms, frac)) => (hms, Some(frac)),
                None => (clock, None),
            };
            let parts: Vec<&str> = hms.split(':').collect();
            if parts.len() < 2 || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
                return Err(invalid());
            }
            hour = digits(parts[0]).ok_or_else(invalid)?;
            minute = digits(parts[1]).ok_or_else(invalid)?;
            if let Some(s) = parts.get(2) {
                second = digits(s).ok_or_else(invalid)?;
            }
            if let Some(frac) = frac {
                if parts.len() != 3 || !(frac.len() == 3 || frac.len() == 6) {
                    return Err(invalid());
                }
                micro = digits(frac).ok_or_else(invalid)? * if frac.len() == 3 { 1000 } else { 1 };
            }
            if hour > 23 || minute > 59 || second > 59 {
                return Err(invalid());
            }
            if !zone.is_empty() {
                let sign = if zone.starts_with('-') { -1 } else { 1 };
                let parts: Vec<&str> = zone[1..].split(':').collect();
                if parts.len() != 2 || parts.iter().any(|p| p.len() != 2) {
                    return Err(invalid());
                }
                let oh = digits(parts[0]).ok_or_else(invalid)?;
                let om = digits(parts[1]).ok_or_else(invalid)?;
                if oh > 23 || om > 59 {
                    return Err(invalid());
                }
                offset_s = sign * (oh * 3600 + om * 60);
            }
        }
        let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset_s;
        let micros = seconds * 1_000_000 + micro;
        Ok(micros as f64 / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::py::*;
    use super::*;

    fn job(failure: Value) -> Value {
        json!({"id": "job-review", "run_id": "run-fixture", "project": "demo", "stage": "review", "status": "failed",
            "result": {"ok": false, "summary": "Review found an actual layout problem",
                "data": {"git": {"base_commit": "a".repeat(40), "head": "b".repeat(40)}, "failure": failure}}})
    }

    #[test]
    fn normalized_failures_separate_infrastructure_code_authority_and_integrity() {
        // tests/test_recovery.py: test_normalized_failures_separate_infrastructure_code_authority_and_integrity
        let cases = [
            ("network", "transport", "infrastructure"),
            ("runtime", "process_start_failed", "infrastructure"),
            ("dependency", "dependency_tool_missing", "infrastructure"),
            ("dependency", "dependency_scope", "authority"),
            ("dependency", "dependency_lock_changed", "integrity"),
            ("evidence", "transport_unavailable", "infrastructure"),
            ("evidence", "checksum_mismatch", "integrity"),
            ("evidence", "review_evidence_unavailable", "integrity"),
            ("review", "findings", "code"),
            ("context", "identity_mismatch", "integrity"),
            ("context", "invalid_context", "integrity"),
        ];
        for (category, reason, expected) in cases {
            let c = classify_failure(&job(json!({"category": category, "reason": reason}))).unwrap();
            assert_eq!(c.category, expected, "{category}/{reason}");
        }
    }

    #[test]
    fn worker_cancels_retry_but_owner_cancels_do_not() {
        let mut j = json!({"stage": "implement", "status": "failed", "result": {"ok": false, "error": "cancelled",
            "summary": "Job cancelled; any local changes are retained for inspection."}});
        assert_eq!(classify_failure(&j).unwrap().reason, "worker_unavailable");
        j["status"] = json!("cancelled");
        assert_eq!(classify_failure(&j).unwrap().category, "cancelled");
        j["status"] = json!("failed");
        j["stage"] = json!("merge");
        assert_eq!(
            classify_failure(&j).unwrap().reason,
            "publication_reconciliation_required"
        );
    }

    #[test]
    fn a_dependency_merge_conflict_is_a_code_failure_of_implement_and_test() {
        let j = json!({"stage": "test", "status": "failed", "result": {"ok": false, "error": "authority_required",
            "summary": "Dependency merge conflict; requires repair: a.txt",
            "data": {"failure": {"category": "configuration", "reason": "authority_required"}}}});
        let c = classify_failure(&j).unwrap();
        assert_eq!(
            (c.category.as_str(), c.reason.as_str()),
            ("code", "dependency_merge_conflict")
        );
    }

    #[test]
    fn unknown_diagnostics_never_become_reasons_or_provider_codes() {
        let j = job(
            json!({"category": "integrity", "reason": "PRIVATE-credential-shaped-reason",
            "provider_code": "PRIVATE-provider-value"}),
        );
        let c = classify_failure(&j).unwrap();
        assert_eq!(c.reason, "integrity_failure");
        assert!(!c.to_v1().to_string().contains("PRIVATE"));
        let provider = job(json!({"category": "quota", "provider_code": "rate_limit_error"}));
        let c = classify_failure(&provider).unwrap();
        assert_eq!(
            (c.reason.as_str(), c.provider_code.as_str()),
            ("quota", "rate_limit_error")
        );
    }

    #[test]
    fn answers_never_acquire_coding_authority_and_bad_results_raise() {
        let mut j = job(json!({"category": "code", "reason": "finding"}));
        j["stage"] = json!("answer");
        assert_eq!(classify_failure(&j).unwrap().reason, "answer_generation_failed");
        let bad = json!({"stage": "test", "result": "text"});
        assert_eq!(classify_failure(&bad).unwrap_err().class, PyErrorClass::ValueError);
        let unhashable = json!({"stage": ["test"], "result": {"ok": false}});
        assert_eq!(
            classify_failure(&unhashable).unwrap_err().class,
            PyErrorClass::TypeError
        );
        let ok = json!({"stage": ["test"], "result": {"ok": true}});
        assert_eq!(classify_failure(&ok).unwrap().category, "success");
    }

    #[test]
    fn exit_codes_take_the_first_thirty_integer_receipts() {
        let mut commands: Vec<Value> = (0..40).map(|i| json!({"returncode": i})).collect();
        commands[0] = json!({"returncode": true});
        commands[1] = json!({"returncode": 1.5});
        commands[2] = json!("text");
        let j = json!({"stage": "test", "result": {"ok": false, "data": {"commands": commands}}});
        let c = classify_failure(&j).unwrap();
        assert_eq!(c.exit_codes.len(), 28);
        assert_eq!(c.exit_codes[0], json!(true));
        assert_eq!(c.fingerprint.len(), 64);
    }

    #[test]
    fn python_json_and_repr_match_v1() {
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(1234567890123456.0), "1234567890123456.0");
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(0.00001), "1e-05");
        assert_eq!(float_repr(-0.0), "-0.0");
        assert_eq!(float_repr(2.5), "2.5");
        assert_eq!(float_repr(100.0), "100.0");
        assert_eq!(float_repr(1.5e-7), "1.5e-07");
        assert_eq!(float_repr(1.0e22), "1e+22");
        assert_eq!(float_repr(123456789.125), "123456789.125");
        assert_eq!(
            dumps(&json!({"b": [1, 2.0, true, null], "a": "\u{e9}\n\u{7f}\u{1f600}"})),
            concat!(r#"{"a":"\u00e9\n\u007f"#, r#"\ud83d\ude00","b":[1,2.0,true,null]}"#)
        );
        // The digest of v1's signature for a known input (computed with Python's json.dumps and hashlib).
        assert_eq!(
            digest(&json!({"run": "run-1", "job": "job-1", "execution": "job-1:1"})),
            "751be04fe0d8595713d2d0aa07e96636d7c02bd5e8d3d1fea8a03211100ce687"
        );
        assert_eq!(
            digest(&json!({"a": "\u{e9}", "f": 1e16, "g": 0.1})),
            "ce4922f76197c347c65682e36c891ba8d80cd5003e75aedca1027339b795de56"
        );
        assert_eq!(str_of(&json!(3.0)), "3.0");
        assert_eq!(str_of(&json!(true)), "True");
        assert_eq!(str_of(&json!(null)), "None");
    }

    #[test]
    fn python_equality_membership_and_sets() {
        assert!(eq(&json!(1), &json!(1.0)) && eq(&json!(true), &json!(1)) && !eq(&json!("1"), &json!(1)));
        assert!(eq(&json!({"a": [1, false]}), &json!({"a": [1.0, 0]})));
        assert_eq!(contains(&json!("planning"), &json!("plan")), Ok(true));
        assert!(contains(&json!(3), &json!("x")).is_err());
        assert!(contains(&json!("x"), &json!(3)).is_err());
        assert_eq!(contains(&json!({"plan": 1}), &json!("plan")), Ok(true));
        assert_eq!(subset(&json!(["a"]), &json!("abc")), Ok(true));
        assert!(subset(&json!([["a"]]), &json!([])).is_err());
        assert!(in_strs(&json!(["x"]), &["x"]).is_err());
        assert_eq!(
            number(Some(&json!(true)), "x").unwrap_err().class,
            PyErrorClass::ValueError
        );
        assert_eq!(
            number(Some(&json!(-1)), "x").unwrap_err().class,
            PyErrorClass::ValueError
        );
        assert_eq!(number(Some(&json!(2.5)), "x"), Ok(PyNum::Float(2.5)));
        assert_eq!(PyNum::max(PyNum::Int(2), PyNum::Float(2.0)), PyNum::Int(2));
        assert_eq!(PyNum::max(PyNum::Int(0), PyNum::Float(-1.0)), PyNum::Int(0));
        assert!(identity(Some(&json!("worker-1"))) && !identity(Some(&json!("-x"))) && !identity(None));
        assert_eq!(code(Some(&json!("a b")), "unknown"), "unknown");
    }

    #[test]
    fn iso_timestamps_follow_fromisoformat() {
        assert_eq!(iso_timestamp("1970-01-01T00:00:00+00:00"), Ok(0.0));
        assert_eq!(iso_timestamp("1970-01-01T00:00:01Z"), Ok(1.0));
        assert_eq!(
            iso_timestamp("2026-11-12T08:30:00.123456+00:00"),
            Ok(1_794_472_200.123_456)
        );
        assert_eq!(iso_timestamp("2026-11-12T10:30:00.500+02:00"), Ok(1_794_472_200.5));
        assert!(iso_timestamp("yesterday").is_err());
        assert!(iso_timestamp("2026-02-30T00:00:00+00:00").is_err());
        assert!(iso_timestamp("2026-01-01T24:00:00+00:00").is_err());
    }
}
