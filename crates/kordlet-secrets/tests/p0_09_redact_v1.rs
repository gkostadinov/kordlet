//! Differential test: the Rust redaction layers against v1's `adapters.redact`, `live.scrub` and `config.redact`,
//! called through `python3` on the unmodified v1 package of this repository.
//!
//! Inputs are assembled from fragments that exercise every pattern (keywords, separators, quotes, URLs, token
//! prefixes, PEM markers, multibyte letters and unusual whitespace), so most cases hit a rule's edge.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use kordlet_secrets::redact::{feed_layer, redact_value_v1, worker_layer};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use serde_json::{Value, json};

const SHIM: &str = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
from swarmhub import adapters, config, live
for line in sys.stdin:
    req = json.loads(line)
    if req["fn"] == "worker":
        out = adapters.redact(req["text"], tuple(req["secrets"]))
    elif req["fn"] == "feed":
        out = live.scrub(req["text"])
    else:
        out = config.redact(req["value"])
    sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
    sys.stdout.flush()
"#;

struct V1 {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl V1 {
    fn start() -> V1 {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
        let mut child = Command::new(python)
            .args(["-I", "-c", SHIM])
            .arg(root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start python3");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        V1 { child, stdin, stdout }
    }

    fn call(&mut self, request: &Value) -> Value {
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0, "v1 shim exited");
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for V1 {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const FRAGMENTS: &[&str] = &[
    "Authorization",
    "authorization",
    ": ",
    ":",
    "=",
    " = ",
    "Bearer ",
    "bearer",
    "BEARER\t",
    "sk-",
    "ts_live_",
    "ts_test_",
    "eyJ",
    ".",
    "api_key",
    "API-KEY",
    "apikey",
    "password",
    "Secret",
    "access_token",
    "access-token",
    "token",
    "auth",
    "credential",
    "private_key",
    "privatekey",
    "\"",
    "'",
    ",",
    "}",
    " ",
    "\n",
    "\t",
    "\u{a0}",
    "\u{1c}",
    "https://",
    "http://",
    "user",
    "@",
    "/",
    "?",
    "&",
    "gh",
    "p_",
    "github_pat_",
    "AKIA",
    "xoxb-",
    "glpat-",
    concat!("-----BEGIN RSA ", "PRIVATE KEY-----"),
    concat!("-----END RSA ", "PRIVATE KEY-----"),
    concat!("-----BEGIN ", "PRIVATE KEY-----"),
    "-----END ",
    "é",
    "中",
    "-",
    "_",
    "~",
    "+",
    "<",
];

fn text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => proptest::sample::select(FRAGMENTS).prop_map(str::to_string),
        2 => "[A-Za-z0-9_-]{0,24}",
        1 => "[A-Z0-9]{14,18}",
        1 => "[a-z0-9]{18,24}",
    ];
    proptest::collection::vec(piece, 0..24).prop_map(|parts| parts.concat())
}

fn runner(cases: u32) -> TestRunner {
    TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    })
}

fn cases() -> u32 {
    std::env::var("KORDLET_PYFUNC_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(400)
}

#[test]
fn the_worker_layer_matches_v1_adapters_redact() {
    let mut v1 = V1::start();
    let v1 = std::cell::RefCell::new(&mut v1);
    let strategy = (text(), proptest::collection::vec("[a-z0-9 ]{0,10}", 0..3));
    runner(cases())
        .run(&strategy, |(text, secrets)| {
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let want = v1
                .borrow_mut()
                .call(&json!({"fn": "worker", "text": text, "secrets": secrets}));
            prop_assert_eq!(
                Value::String(worker_layer(&text, &refs).into_owned()),
                want,
                "input {:?}",
                text
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn both_text_layers_match_v1_live_scrub() {
    let mut v1 = V1::start();
    let v1 = std::cell::RefCell::new(&mut v1);
    runner(cases())
        .run(&text(), |text| {
            let want = v1.borrow_mut().call(&json!({"fn": "feed", "text": text}));
            let ours = feed_layer(&worker_layer(&text, &[])).into_owned();
            prop_assert_eq!(Value::String(ours), want, "input {:?}", text);
            Ok(())
        })
        .unwrap();
}

#[test]
fn event_values_match_v1_config_redact() {
    let mut v1 = V1::start();
    let v1 = std::cell::RefCell::new(&mut v1);
    let key = prop_oneof![
        proptest::sample::select(
            &[
                "token",
                "x_secret",
                "Password",
                "authorization",
                "api-key",
                "APIKEY",
                "apiXkey",
                "name"
            ][..]
        )
        .prop_map(str::to_string),
        "[a-z_]{1,8}",
    ];
    let leaf = prop_oneof![
        text().prop_map(Value::String),
        any::<i32>().prop_map(Value::from),
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
    ];
    let value = leaf.prop_recursive(3, 24, 6, move |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            proptest::collection::btree_map(key.clone(), inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    });
    runner(cases())
        .run(&value, |value| {
            let want = v1.borrow_mut().call(&json!({"fn": "event", "value": value}));
            prop_assert_eq!(redact_value_v1(&value), want, "input {}", value);
            Ok(())
        })
        .unwrap();
}

#[test]
fn v1_limits_on_event_values_hold() {
    let mut v1 = V1::start();
    let long = json!({ "k".repeat(130): "x".repeat(12_500), "list": (0..120).collect::<Vec<i32>>() });
    assert_eq!(redact_value_v1(&long), v1.call(&json!({"fn": "event", "value": long})));
}
