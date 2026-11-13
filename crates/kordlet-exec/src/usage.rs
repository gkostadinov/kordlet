//! Usage readers: how much of an account's windows is used (`ARCHITECTURE.md` 4.5, P5-02).
//!
//! In order of trust: what the provider reports (the Claude stream's rate-limit events; the Codex rate-limit call on
//! the already-open app-server connection; response headers the broker captures for metered accounts; a configured
//! `usage_command`), then local accounting between readings, and rejections, which are authoritative. Each reader
//! turns what it got into [`Reading`]s, one per window; a value the source does not give stays unknown. Ported from
//! `swarmhub/usage.py:54-150, 204-344`.

use serde_json::Value;

/// Usage of a session.
#[derive(Debug, Clone)]
pub struct UsageReport;

/// One window's reading.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// `five_hour`, `seven_day`, `rpm`, `tpm`, `credits`.
    pub window: String,
    pub utilization_pct: Option<f64>,
    /// Unix seconds.
    pub reset_at: Option<i64>,
    /// `provider`, `headers`, `command`, `rejection`.
    pub source: &'static str,
}

fn pct(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|p| p.is_finite())
}

/// The window a period of `minutes` is.
fn window_of_minutes(minutes: i64) -> String {
    match minutes {
        300 => "five_hour".into(),
        10_080 => "seven_day".into(),
        1 => "rpm".into(),
        m => format!("{m}m"),
    }
}

/// A Claude stream rate-limit event: `{"type": "rate_limit_event", "rate_limit_info": {"rateLimitType":
/// "five_hour", "utilization": 0.82, "resetsAt": <unix s>, "status": "allowed_warning" | "rejected"}}`. A
/// `rejected` status is an exhausted window: 100% until the reset.
pub fn from_claude_event(event: &Value) -> Option<Reading> {
    if event.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = event.get("rate_limit_info")?;
    let window = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .unwrap_or("five_hour")
        .to_string();
    let rejected = info.get("status").and_then(Value::as_str) == Some("rejected");
    let utilization = if rejected {
        Some(100.0)
    } else {
        pct(info.get("utilization")).map(|u| if u <= 1.0 { u * 100.0 } else { u })
    };
    Some(Reading {
        window,
        utilization_pct: utilization,
        reset_at: info.get("resetsAt").and_then(Value::as_i64),
        source: if rejected { "rejection" } else { "provider" },
    })
}

/// The Codex rate-limit answer on the open app-server connection: `{"rate_limits": {"primary": {"used_percent",
/// "window_minutes", "resets_in_seconds"}, "secondary": {...}}}`.
pub fn from_codex_rate_limits(answer: &Value, now_s: i64) -> Vec<Reading> {
    let Some(limits) = answer.get("rate_limits") else {
        return Vec::new();
    };
    ["primary", "secondary"]
        .iter()
        .filter_map(|k| limits.get(*k))
        .map(|w| Reading {
            window: window_of_minutes(w.get("window_minutes").and_then(Value::as_i64).unwrap_or(300)),
            utilization_pct: pct(w.get("used_percent")),
            reset_at: w.get("resets_in_seconds").and_then(Value::as_i64).map(|s| now_s + s),
            source: "provider",
        })
        .collect()
}

/// Response headers of a metered API (the broker captures them): Anthropic's `anthropic-ratelimit-requests-limit`,
/// `-remaining`, `-reset` (RFC 3339), or OpenAI-style `x-ratelimit-limit-requests`, `x-ratelimit-remaining-requests`.
pub fn from_headers(headers: &[(String, String)]) -> Vec<Reading> {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
    };
    let num = |name: &str| get(name).and_then(|v| v.parse::<f64>().ok());
    let mut out = Vec::new();
    for (limit, remaining, reset) in [
        (
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
        ),
        ("x-ratelimit-limit-requests", "x-ratelimit-remaining-requests", ""),
    ] {
        if let (Some(l), Some(r)) = (num(limit), num(remaining))
            && l > 0.0
        {
            out.push(Reading {
                window: "rpm".into(),
                utilization_pct: Some(((l - r) / l * 100.0).clamp(0.0, 100.0)),
                reset_at: get(reset)
                    .and_then(|t| kordlet_types::parse_rfc3339(&t))
                    .map(|t| t.0.div_euclid(kordlet_types::TsUs::SECOND)),
                source: "headers",
            });
        }
    }
    out
}

/// A configured `usage_command`'s output: `{"windows": [{"name", "utilization_pct", "reset_at"}]}`.
pub fn from_command(output: &str) -> Vec<Reading> {
    let Ok(v) = serde_json::from_str::<Value>(output) else {
        return Vec::new();
    };
    v.get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(Reading {
                window: w.get("name")?.as_str()?.to_string(),
                utilization_pct: pct(w.get("utilization_pct")).filter(|p| (0.0..=100.0).contains(p)),
                reset_at: w.get("reset_at").and_then(Value::as_i64),
                source: "command",
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn provider_readings_become_windows_and_a_rejection_is_full_until_the_reset() {
        let warn = json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "five_hour",
            "utilization": 0.82, "resetsAt": 1_800_000_000, "status": "allowed_warning"}});
        let r = from_claude_event(&warn).unwrap();
        assert_eq!(
            (r.window.as_str(), r.reset_at, r.source),
            ("five_hour", Some(1_800_000_000), "provider")
        );
        assert!((r.utilization_pct.unwrap() - 82.0).abs() < 1e-9);
        let rejected = json!({"type": "rate_limit_event", "rate_limit_info": {"rateLimitType": "seven_day",
            "status": "rejected", "resetsAt": 1_800_100_000}});
        let r = from_claude_event(&rejected).unwrap();
        assert_eq!((r.utilization_pct, r.source), (Some(100.0), "rejection"));
        assert!(from_claude_event(&json!({"type": "assistant"})).is_none());
        let codex = json!({"rate_limits": {"primary": {"used_percent": 42.0, "window_minutes": 300,
            "resets_in_seconds": 600}, "secondary": {"used_percent": 7.5, "window_minutes": 10080}}});
        let rs = from_codex_rate_limits(&codex, 1000);
        assert_eq!(rs[0].window, "five_hour");
        assert_eq!(rs[0].reset_at, Some(1600));
        assert_eq!(
            (rs[1].window.as_str(), rs[1].reset_at),
            ("seven_day", None),
            "unknown stays unknown"
        );
    }

    #[test]
    fn headers_and_a_usage_command_are_read_and_garbage_is_ignored() {
        let h = vec![
            ("Anthropic-Ratelimit-Requests-Limit".to_string(), "50".to_string()),
            ("anthropic-ratelimit-requests-remaining".to_string(), "40".to_string()),
            (
                "anthropic-ratelimit-requests-reset".to_string(),
                "2027-01-15T08:00:00Z".to_string(),
            ),
        ];
        let rs = from_headers(&h);
        assert_eq!(rs.len(), 1);
        assert!((rs[0].utilization_pct.unwrap() - 20.0).abs() < 1e-9);
        assert!(rs[0].reset_at.is_some());
        let cmd = from_command(
            r#"{"windows": [{"name": "credits", "utilization_pct": 12.5}, {"name": "x", "utilization_pct": 400}]}"#,
        );
        assert_eq!(cmd[0].utilization_pct, Some(12.5));
        assert_eq!(cmd[1].utilization_pct, None, "an impossible value is unknown");
        assert!(from_command("not json").is_empty());
    }
}
