//! From what a driver saw to a [`FailureCode`], and back to v1's `{category, reason}` for a v1 controller.
//!
//! A driver reports a [`DriverSignal`]: a provider's error text, a timeout, a stream that stopped early. A
//! [`FailureMap`] turns it into one code of the closed table of `kordlet-types`. [`V1FailureMap`] is the
//! parity mapping, built on v1's diagnostic (`swarmhub/adapters.py:52-110`: error text unwrapped, redacted,
//! bounded and classified by terms) and v1's tables of reasons and provider codes. The text of an error is never a
//! code parameter: parameters take part in the fingerprint that says "the same failure again", and text varies.

use kordlet_secrets::redact::redact_with;
use kordlet_types::failure::{CODES, V1_REASONS};
use kordlet_types::failure::{from_v1_provider_code, from_v1_reason};
use kordlet_types::{FailureClass, FailureCode};
use serde_json::Value;

/// The longest published diagnostic message, in characters.
pub const MESSAGE_CHARS: usize = 700;
/// The part of a raw error that is read.
const RAW_CHARS: usize = 4000;

/// A bounded, redacted, classified error text (`adapters._diagnostic`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// `authentication`, `quota`, `model`, `sandbox`, `network`, `runtime` or `provider`.
    pub category: &'static str,
    pub message: String,
    /// Where the text came from (`stderr`, `stream`, `isolation`, ...).
    pub source: String,
    /// A recognised provider error code found in the text, if any.
    pub provider_code: Option<&'static str>,
}

const PROVIDER_CODES: [&str; 8] = [
    "model_not_found",
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "rate_limit_error",
    "overloaded_error",
    "api_error",
    "server_error",
];

const CATEGORIES: [(&str, &[&str]); 6] = [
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

/// Removes terminal escape sequences: `ESC [` parameters, intermediates, a final byte.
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

/// Publishes only bounded error fields, never the surrounding provider stream (`adapters._diagnostic`). Some CLI
/// versions wrap the HTTP error JSON inside the message; only its documented message and code fields are read,
/// twice at most. A blank text is `None`.
pub fn diagnose(message: &str, source: &str, secrets: &[&str]) -> Option<Diagnostic> {
    if message.trim().is_empty() {
        return None;
    }
    let mut text = message.to_string();
    let mut provider_code: Option<&'static str> = None;
    for _ in 0..2 {
        let Ok(wrapper) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        let Value::Object(map) = &wrapper else { break };
        let error = match map.get("error") {
            Some(e) => e,
            None => &wrapper,
        };
        let Some(inner) = error.as_object() else { break };
        let Some(inner_message) = inner.get("message").and_then(Value::as_str) else {
            break;
        };
        let code = if inner.contains_key("code") {
            inner.get("code")
        } else {
            inner.get("type")
        };
        if let Some(found) = code
            .and_then(Value::as_str)
            .and_then(|c| PROVIDER_CODES.iter().find(|p| **p == c))
        {
            provider_code = Some(found);
        }
        text = inner_message.to_string();
    }
    let bounded: String = text.chars().take(RAW_CHARS).collect();
    let cleaned = strip_ansi(&bounded);
    let redacted = redact_with(&cleaned, secrets);
    let message: String = redacted
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MESSAGE_CHARS)
        .collect();
    let low = message.to_lowercase();
    let category = CATEGORIES
        .iter()
        .find(|(_, terms)| terms.iter().any(|t| low.contains(t)))
        .map_or("provider", |(name, _)| name);
    Some(Diagnostic {
        category,
        message,
        source: source.to_string(),
        provider_code,
    })
}

/// What a driver saw that ended or endangered a session.
#[derive(Debug, Clone, PartialEq)]
pub enum DriverSignal {
    /// Error text from the provider's stream, stderr or an RPC error.
    Message { text: String, source: String },
    /// The stage's time limit passed.
    Timeout,
    /// The session streamed more than the worker allows.
    OutputLimit,
    /// The stream ended before a final result.
    IncompleteStream,
    /// The process could not be started.
    ProcessStart,
    /// The executable was not found.
    ExecutableMissing,
    /// A provider session could not be resumed.
    ResumeFailed,
    /// The session finished without a usable final answer.
    NoFinalResult,
}

/// Driver signal to failure code. A driver may implement it with provider-specific knowledge; every code it returns
/// is in the closed table.
pub trait FailureMap {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode;
}

/// The parity mapping: v1's reasons and provider codes.
#[derive(Debug, Default, Clone, Copy)]
pub struct V1FailureMap;

impl FailureMap for V1FailureMap {
    fn map(&self, signal: &DriverSignal, secrets: &[&str]) -> FailureCode {
        match signal {
            DriverSignal::Message { text, source } => match diagnose(text, source, secrets) {
                // The bounded, redacted text rides along as parameters, so a v1 controller reads the same
                // `data.failure` (`category`, `message`, `source`, `provider_code`) as v1's adapters published.
                Some(d) => {
                    let base = match d.provider_code {
                        Some(code) => from_v1_provider_code(code).with_param("provider_code", code),
                        None => from_v1_reason(d.category),
                    };
                    base.with_param("diagnostic_category", d.category)
                        .with_param("diagnostic_message", d.message)
                        .with_param("diagnostic_source", d.source)
                }
                None => from_v1_reason("unclassified_executor_failure"),
            },
            DriverSignal::Timeout => from_v1_reason("timeout"),
            DriverSignal::OutputLimit => from_v1_reason("output_limit"),
            DriverSignal::IncompleteStream => from_v1_reason("incomplete_agent_stream"),
            DriverSignal::ProcessStart => from_v1_reason("process_start_failed"),
            DriverSignal::ExecutableMissing => from_v1_reason("executable_missing"),
            DriverSignal::ResumeFailed => from_v1_reason("resume_failed"),
            DriverSignal::NoFinalResult => from_v1_reason("agent_failed"),
        }
    }
}

/// v1's failure fields: what a v1 controller reads in a result's `data.failure`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1Failure {
    pub category: String,
    pub reason: String,
}

/// The v1 category a class is reported under when the reason is not itself a category.
fn v1_category(class: FailureClass) -> &'static str {
    match class {
        FailureClass::Auth => "authentication",
        FailureClass::Quota => "quota",
        FailureClass::Model => "model",
        FailureClass::Transient => "network",
        FailureClass::Env | FailureClass::Workspace | FailureClass::Capacity | FailureClass::Resource => "runtime",
        FailureClass::Code | FailureClass::Destination => "code",
        FailureClass::Integrity | FailureClass::Effect => "integrity",
        FailureClass::Policy => "authority",
        FailureClass::Lease => "lease",
        FailureClass::Internal => "runtime",
    }
}

/// v1's categories (the ones a reason may be at the same time).
const V1_CATEGORIES: [&str; 9] = [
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

/// Renders a code as v1's `{category, reason}` while talking to a v1 controller. The reason is the v1 reason the
/// code came from when it carries one (`v1_reason`), else the first v1 reason that maps to the code, else the code
/// name. A code of a class v1 does not know is reported under the nearest category; a controller that classifies by
/// category then treats it as the generic infrastructure failure it is.
pub fn render_v1(code: &FailureCode) -> V1Failure {
    let reason = code
        .params
        .get("v1_reason")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            V1_REASONS
                .iter()
                .find(|(_, class, name)| *class == code.class && *name == code.code)
                .map(|(reason, _, _)| (*reason).to_string())
        })
        .unwrap_or_else(|| code.code.clone());
    let category = if V1_CATEGORIES.contains(&reason.as_str()) {
        reason.clone()
    } else {
        v1_category(code.class).to_string()
    };
    V1Failure { category, reason }
}

/// Whether `code` is in the closed table (a code outside it never leaves a driver).
pub fn in_table(code: &FailureCode) -> bool {
    CODES
        .iter()
        .any(|(class, name)| *class == code.class && *name == code.code)
        || code.full_code() == "internal.unclassified"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(text: &str) -> String {
        V1FailureMap
            .map(
                &DriverSignal::Message {
                    text: text.into(),
                    source: "stderr".into(),
                },
                &[],
            )
            .full_code()
    }

    #[test]
    fn error_text_is_classified_like_v1() {
        assert_eq!(map("Please log in again (401)"), "auth.login_expired");
        assert_eq!(map("You hit your limit, resets at 5pm"), "quota.window_exhausted");
        assert_eq!(map("model not found: x"), "model.not_available_on_account");
        assert_eq!(
            map("tls handshake: certificate expired"),
            "transient.network_unreachable"
        );
        assert_eq!(map("operation not permitted"), "env.sandbox_denied");
        assert_eq!(map("something odd"), "internal.unclassified");
        assert_eq!(map("   "), "internal.unclassified");
    }

    #[test]
    fn a_wrapped_provider_error_keeps_only_its_documented_fields() {
        let wrapped = r#"{"error":{"type":"overloaded_error","message":"Overloaded","request_id":"r-1"}}"#;
        let d = diagnose(wrapped, "stream", &[]).unwrap();
        assert_eq!(
            (d.provider_code, d.message.as_str(), d.category),
            (Some("overloaded_error"), "Overloaded", "provider")
        );
        assert_eq!(map(wrapped), "transient.provider_overloaded");
        let twice =
            serde_json::to_string(&serde_json::json!({"error": {"code": "rate_limit_error", "message": wrapped}}))
                .unwrap();
        assert_eq!(
            diagnose(&twice, "stream", &[]).unwrap().provider_code,
            Some("overloaded_error")
        );
    }

    #[test]
    fn the_diagnostic_is_redacted_bounded_and_clean() {
        let secret = "hunter2-hunter2";
        let text = format!("\u{1b}[31mfatal\u{1b}[0m: token {secret} {}", "x".repeat(2000));
        let d = diagnose(&text, "stderr", &[secret]).unwrap();
        assert!(!d.message.contains(secret) && !d.message.contains('\u{1b}'));
        assert!(d.message.chars().count() <= MESSAGE_CHARS);
        let key = format!("sk-{}", "b".repeat(30));
        assert!(
            !diagnose(&format!("bad key {key}"), "stderr", &[])
                .unwrap()
                .message
                .contains(&key)
        );
    }

    #[test]
    fn every_signal_maps_into_the_closed_table() {
        for signal in [
            DriverSignal::Timeout,
            DriverSignal::OutputLimit,
            DriverSignal::IncompleteStream,
            DriverSignal::ProcessStart,
            DriverSignal::ExecutableMissing,
            DriverSignal::ResumeFailed,
            DriverSignal::NoFinalResult,
        ] {
            let code = V1FailureMap.map(&signal, &[]);
            assert!(in_table(&code) && code.is_known(), "{signal:?} -> {}", code.full_code());
            assert_ne!(code.full_code(), "internal.unclassified", "{signal:?}");
        }
    }

    #[test]
    fn a_v1_reason_survives_the_round_trip() {
        for (reason, _, _) in V1_REASONS {
            let code = from_v1_reason(reason);
            assert_eq!(&render_v1(&code).reason, reason);
        }
        let quota = render_v1(&from_v1_reason("quota"));
        assert_eq!((quota.category.as_str(), quota.reason.as_str()), ("quota", "quota"));
        let timeout = render_v1(&from_v1_reason("timeout"));
        assert_eq!(timeout.category, "network");
        // A code made without a v1 reason still renders, by the first reason that maps to it.
        let fresh = FailureCode::new(FailureClass::Auth, "login_expired").unwrap();
        assert_eq!(
            render_v1(&fresh),
            V1Failure {
                category: "authentication".into(),
                reason: "authentication".into()
            }
        );
    }

    // SANDBOX-NETNS-REVIEW-01: the helper's line when a node that attests a namespace of each session's own cannot
    // make one is a sandbox failure whose message names the cause, so the job's card says what refused it.
    #[test]
    fn a_refused_session_namespace_is_a_sandbox_failure_naming_its_cause() {
        let cause = kordlet_proc::sandbox::linux::netns_reason(0, 28, Some(true), None, Some(63_000));
        let line = format!(
            "kordlet sandbox-exec: sandbox setup failed: {}",
            kordlet_proc::sandbox::linux::netns_refusal(&cause)
        );
        let said = diagnose(&line, "stderr", &[]).unwrap();
        assert_eq!(said.category, "sandbox", "{said:?}");
        assert!(said.message.ends_with(&cause), "{said:?}");
        assert!(said.message.contains("user namespace limit is reached"), "{said:?}");
    }
}
