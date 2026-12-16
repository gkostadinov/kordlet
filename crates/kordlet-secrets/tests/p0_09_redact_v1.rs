//! Differential test: the Rust redaction layers against v1's `adapters.redact`, `live.scrub` and `config.redact`,
//! through v1's recorded answers (`kordlet_testkit::recorded`, `redaction.*`).
//!
//! The recorded inputs were assembled from fragments that exercise every pattern (keywords, separators, quotes, URLs,
//! token prefixes, PEM markers, multibyte letters and unusual whitespace), so most cases hit a rule's edge.

use kordlet_secrets::redact::{feed_layer, redact_value_v1, worker_layer};
use kordlet_testkit::recorded;
use serde_json::{Value, json};

#[test]
fn the_worker_layer_matches_v1_adapters_redact() {
    for (request, want) in recorded::exchanges("redaction.adapters_redact") {
        assert_eq!(request["fn"], "worker");
        let text = request["text"].as_str().unwrap_or_default();
        let secrets: Vec<&str> = request["secrets"]
            .as_array()
            .map(|s| s.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(
            Value::String(worker_layer(text, &secrets).into_owned()),
            want,
            "input {text:?}"
        );
    }
}

#[test]
fn both_text_layers_match_v1_live_scrub() {
    for (request, want) in recorded::exchanges("redaction.live_scrub") {
        assert_eq!(request["fn"], "feed");
        let text = request["text"].as_str().unwrap_or_default();
        let ours = feed_layer(&worker_layer(text, &[])).into_owned();
        assert_eq!(Value::String(ours), want, "input {text:?}");
    }
}

#[test]
fn event_values_match_v1_config_redact() {
    for (request, want) in recorded::exchanges("redaction.config_redact") {
        assert_eq!(request["fn"], "event");
        assert_eq!(redact_value_v1(&request["value"]), want, "input {}", request["value"]);
    }
}

#[test]
fn v1_limits_on_event_values_hold() {
    let long = json!({ "k".repeat(130): "x".repeat(12_500), "list": (0..120).collect::<Vec<i32>>() });
    let want = recorded::reply("redaction.config_redact_limits", &json!({"fn": "event", "value": long}));
    assert_eq!(redact_value_v1(&long), want);
}
