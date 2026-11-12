//! P1-10: differential tests against v1's own text and path functions.
//!
//! The hand-written matchers of the projects, nodes, hub-intake and session-history modules stand in for Python
//! regular expressions, `shlex`, `pathlib` and `json.dumps`. A generator that favours the interesting tokens feeds
//! each input to v1 (a Python process importing `swarmhub` unmodified) and to the port, and the two answers must be
//! equal. The number of cases is `KORDLET_PYFUNC_CASES` (default 64).
//!
//! The test lives in the test kit's `tests/` and not in `kordlet-domain`, because the domain starts no process and
//! reads no environment, not even in its tests (`cargo xtask check-boundaries`). It exercises the port through the
//! domain's public API only.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use kordlet_domain::hub_intake::{clean_text, config_redact, redact_text};
use kordlet_domain::projects::support::{self, py_dumps};
use kordlet_domain::projects::{
    binding_key, branch_name, directory, normalize_repo, parse_commands, project_id_for, shlex_split,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as RunnerConfig, TestRunner};
use serde_json::{Value, json};

const ORACLE: &str = r#"
import json, posixpath, shlex, sys, tempfile, types
sys.dont_write_bytecode = True
sys.path.insert(0, sys.argv[1])
from pathlib import PurePosixPath, PureWindowsPath
from swarmhub import adapters, config, execution_settings, github_api, hub_intake, management, projects, session_history, usage


def _catalog(cache):
    with tempfile.TemporaryDirectory() as home:
        with open(home + "/models_cache.json", "w", encoding="utf-8") as stream:
            json.dump(cache, stream)
        return execution_settings.read_local_model_catalog({"codex_home": home})


def _hub_settings(value):
    settings = hub_intake._settings(types.SimpleNamespace(config={"hub_intake": value}))
    if settings is None:
        return None
    return {**settings, "since": settings["since"].isoformat(), "interval_s": float(settings["interval_s"]),
            "timeout_s": float(settings["timeout_s"])}


def _hub_agents(rows):
    return {row["id"]: row for row in rows if isinstance(row, dict) and isinstance(row.get("id"), str)}


def _hub_normalize(task, agents, project, previous):
    # `HubIntake.refresh` skips a task for a ValueError, a KeyError or a TypeError alike.
    try:
        return hub_intake.HubIntake._normalize(task, _hub_agents(agents), project, previous)
    except (KeyError, TypeError) as error:
        raise ValueError(repr(error)) from None


def _history_meta(item):
    # The scan skips an item for a ValueError, a TypeError or a KeyError alike.
    try:
        return session_history._metadata(item)
    except (ValueError, TypeError, KeyError):
        return None


def _history_match(projects_by_id, machine, project_path):
    try:
        return session_history._match(projects_by_id, {"machine": machine, "project_path": project_path})
    except (ValueError, TypeError, KeyError):
        return None


class _Store:
    """The two store calls `Management` makes for settings and the one it makes for a worker row."""

    def __init__(self, settings=None, workers=None):
        self.settings = dict(settings or {})
        self.workers = workers or {}
        self.written = {}

    def setting(self, key, default=None):
        return self.settings.get(key, default)

    def set_setting(self, key, value):
        self.written[key] = value

    def get(self, table, row_id):
        assert table == "workers"
        return self.workers.get(row_id)


def _fixed_clock(now_s, action):
    """Runs `action` with `time.time`, `datetime.now` and `store.now` of the management module held at `now_s`."""
    import time
    from datetime import datetime, timezone
    fixed = datetime.fromtimestamp(now_s, timezone.utc)

    class Fixed(datetime):
        @classmethod
        def now(cls, tz=None):
            return fixed

    saved = (management.datetime, management.now, time.time)
    management.datetime, management.now, time.time = Fixed, (lambda: fixed.isoformat()), (lambda: float(now_s))
    try:
        return action()
    finally:
        management.datetime, management.now, time.time = saved


def _save_accounts(observations, previous, now_s):
    store = _Store({"accounts:w1": previous} if previous is not None else {})
    _fixed_clock(now_s, lambda: management.Management.save_accounts(types.SimpleNamespace(store=store), "w1", observations))
    return store.written.get("accounts:w1")


def _save_github(observations, projects_by_id, worker_projects, now_s):
    store = _Store(workers={"w1": {"id": "w1", "projects": worker_projects}})

    def project(project_id):
        if project_id not in projects_by_id:
            raise ValueError("Project is not enrolled")
        return projects_by_id[project_id]

    _fixed_clock(now_s, lambda: management.Management.save_github(types.SimpleNamespace(store=store, project=project), "w1", observations))
    return {key: value for key, value in store.written.items() if key.startswith("github:")}


def _hub_target(source, project_map, auto_map, projects_by_id):
    target, reason = hub_intake._project_target(source, {"project_map": project_map, "auto_map_projects": auto_map}, projects_by_id)
    return [target, reason]

CALLS = {
    "redact": lambda text: adapters.redact(text),
    "config_redact": lambda text: config.redact(text),
    "clean_text": lambda text, limit: hub_intake._text(text, limit),
    "normalize_repo": lambda value: projects.normalize_repo(value),
    "command": lambda value: list(projects._command(value)),
    "directory": lambda machine, path: projects._directory(machine, path),
    "branch_name": lambda value: github_api.branch_name(value),
    "path_key": lambda value: session_history.path_key(value),
    "shlex": lambda line: shlex.split(line),
    "dumps": lambda value: json.dumps(value, sort_keys=True),
    "normpath": lambda path: posixpath.normpath(path),
    "pure_posix": lambda path: str(PurePosixPath(path)),
    "windows": lambda path: [PureWindowsPath(path).is_absolute(), str(PureWindowsPath(path)), len(PureWindowsPath(path).parts)],
    "project_id": lambda repo: projects._project_id(repo),
    "binding_key": lambda machine, path: list(projects._binding_key({"machine": machine, "path": path})),
    "casefold": lambda text: text.casefold(),
    "merge_accounts": lambda previous, incoming, now, freshness: usage.merge_account_observations(
        previous, incoming, now_s=now, freshness_s=freshness),
    "hub_normalize": _hub_normalize,
    "hub_target": _hub_target,
    "hub_settings": _hub_settings,
    "validate_model": lambda value: execution_settings.validate_model(value),
    "validate_profile": lambda harness, profile: execution_settings.validate_profile(harness, profile),
    "catalog": _catalog,
    "publication_scopes": lambda value: management.publication_scopes(value),
    "commands": lambda value: config.commands(value),
    "identifier": lambda value: config.identifier(value, "id"),
    "hub_date": lambda value: hub_intake._date(value).isoformat(),
    "save_accounts": _save_accounts,
    "save_github": _save_github,
    "history_meta": _history_meta,
    "history_match": _history_match,
}

for line in sys.stdin:
    request = json.loads(line)
    try:
        answer = {"value": CALLS[request["fn"]](*request["args"])}
    except Exception as error:
        answer = {"raises": "ValueError" if isinstance(error, ValueError) else type(error).__name__}
    print(json.dumps(answer), flush=True)
"#;

struct Oracle {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Oracle {
    fn start() -> Oracle {
        let root = kordlet_testkit::pyfunc::repo_root();
        let python = kordlet_testkit::scenario::python_executable();
        let mut child = Command::new(python)
            .args(["-B", "-c", ORACLE])
            .arg(&root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start python");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Oracle { child, stdin, stdout }
    }

    fn call(&mut self, function: &str, args: Value) -> Value {
        writeln!(self.stdin, "{}", json!({"fn": function, "args": args})).expect("send");
        self.stdin.flush().expect("flush");
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).expect("read") > 0, "the oracle exited");
        serde_json::from_str(&line).expect("an answer")
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn rust_answer<T: serde::Serialize, E>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({"value": value}),
        Err(_) => json!({"raises": "ValueError"}),
    }
}

fn differential(function: &str, strategy: impl Strategy<Value = Vec<Value>>, port: impl Fn(&[Value]) -> Value) {
    let cases = std::env::var("KORDLET_PYFUNC_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(64);
    let oracle = std::cell::RefCell::new(Oracle::start());
    let mut runner = TestRunner::new(RunnerConfig {
        cases,
        failure_persistence: None,
        ..RunnerConfig::default()
    });
    let outcome = runner.run(&strategy, |args| {
        let v1 = oracle.borrow_mut().call(function, Value::Array(args.clone()));
        let rust = port(&args);
        prop_assert_eq!(v1, rust, "{} on {:?}", function, args);
        Ok(())
    });
    if let Err(failure) = outcome {
        panic!("differential test of {function} failed: {failure}");
    }
}

fn pieces(parts: &'static [&'static str]) -> BoxedStrategy<String> {
    prop::collection::vec(
        prop_oneof![
            prop::sample::select(parts.to_vec()).prop_map(str::to_string),
            "[a-zA-Z0-9_.-]{1,6}"
        ],
        0..9,
    )
    .prop_map(|v| v.concat())
    .boxed()
}

const SECRETISH: &[&str] = &[
    " ",
    "  ",
    "\n",
    "Bearer ",
    "bearer ",
    "Authorization: ",
    "authorization=",
    "sk-abcdefghijklmnop",
    "sk-abcdefghijkl-",
    "ts_live_abcdefghijklm",
    "eyJabcdefghijkl.abc.def",
    "eyJabcdefghijkl.abc.def-",
    "password: ",
    "api_key=",
    "ApiKey: ",
    "secret-token = ",
    "access-token:",
    "x-api-key",
    "\"",
    "'",
    "=",
    ":",
    ",",
    "}",
    "https://user:pass@host.example/path",
    "http://h/p?q=1&r=2",
    "https://h?",
    "-----BEGIN PRIVATE KEY-----",
    "-----END PRIVATE KEY-----",
    "-----BEGIN RSA PRIVATE KEY-----",
    "\u{1b}[31m",
    "\u{1b}[",
    "\u{0}",
    "\u{7}",
    "é",
    "ß",
    "\u{3000}",
];

#[test]
fn credential_redaction_agrees_with_v1() {
    differential(
        "redact",
        pieces(SECRETISH).prop_map(|t| vec![json!(t)]),
        |a| json!({"value": redact_text(a[0].as_str().unwrap_or_default())}),
    );
    differential(
        "config_redact",
        pieces(SECRETISH).prop_map(|t| vec![json!(t)]),
        |a| json!({"value": config_redact(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn untrusted_text_cleaning_agrees_with_v1() {
    differential(
        "clean_text",
        (pieces(SECRETISH), 1usize..400).prop_map(|(t, l)| vec![json!(t), json!(l)]),
        |a| json!({"value": clean_text(Some(&a[0]), a[1].as_u64().unwrap_or(1) as usize)}),
    );
}

#[test]
fn repository_names_agree_with_v1() {
    let name = pieces(&[".", "..", "-", "_", " ", "\n", "/", ".git", "?q=1", "#f", ":443", "@"]);
    let prefix = prop::sample::select(vec![
        "",
        "https://github.com/",
        "https://GitHub.com/",
        "git@github.com:",
        "github.com/",
        "http://github.com/",
        "https://x.example/",
        "https://u@github.com/",
        "https://github.com:80/",
        "https://github.com./",
    ]);
    differential(
        "normalize_repo",
        (prefix, name.clone(), name).prop_map(|(p, a, b)| vec![json!(format!("{p}{a}/{b}"))]),
        |a| rust_answer(normalize_repo(&a[0])),
    );
    differential(
        "project_id",
        "[A-Za-z0-9_.-]{1,12}/[A-Za-z0-9_.-]{1,12}".prop_map(|r| vec![json!(r)]),
        |a| json!({"value": project_id_for(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn verification_commands_agree_with_v1() {
    let line = pieces(&[
        " ", "  ", "\"", "'", "\\", "&&", ";", "|", ">", "$HOME", "python", "python3", "npm test", "-x", "A=b", "--",
        "\n", "\r\n", "\t", "\u{85}", "é", "''", "\"\"",
    ]);
    differential("command", line.clone().prop_map(|t| vec![json!(t)]), |a| {
        rust_answer(parse_commands(Some(&a[0])).map(|(t, c)| json!([t, c])))
    });
    differential("shlex", line.prop_map(|t| vec![json!(t)]), |a| {
        rust_answer(shlex_split(a[0].as_str().unwrap_or_default()))
    });
}

const PATH_TOKENS: &[&str] = &["/", "//", "///", "\\", ".", "..", "a", "b c", "x"];
const DIRECTORY_TOKENS: &[&str] = &[
    "/", "//", "\\", "..", ".", "home", "user", "?", "*", "|", "<", "\n", " ", "x", "@", "a b",
];

/// An optional drive or scheme prefix, then components. A drive-like component in the middle is left out:
/// Python 3.13 and later parse it differently from 3.12, and no project directory has one. A UNC path is left
/// out for the same reason.
fn paths(tokens: &'static [&'static str]) -> BoxedStrategy<String> {
    let prefix = prop::sample::select(vec![
        "",
        "",
        "C:",
        "c:",
        "C:\\",
        "C:/",
        "d:/",
        "\\",
        "/",
        "x://",
        "file:///",
        "https://u:p@h.example/",
        "ftp:",
    ]);
    (prefix, pieces(tokens))
        .prop_map(|(prefix, tail)| format!("{prefix}{tail}"))
        .prop_filter("a UNC path differs between Python versions", |p| {
            !p.replace('/', "\\").starts_with("\\\\")
        })
        .boxed()
}

#[test]
fn branch_names_and_history_directories_agree_with_v1() {
    differential(
        "branch_name",
        pieces(&[
            "/", ".", "..", ".lock", "@{", "@", "-", "~", "^", ":", "?", "*", "[", "\\", " ", "//", "feature",
        ])
        .prop_map(|t| vec![json!(t)]),
        |a| rust_answer(branch_name(&a[0])),
    );
    differential(
        "directory",
        paths(DIRECTORY_TOKENS).prop_map(|p| vec![json!("host-a"), json!(p)]),
        |a| rust_answer(directory(&a[0], &a[1])),
    );
    differential(
        "binding_key",
        paths(PATH_TOKENS).prop_map(|p| vec![json!("host-a"), json!(p)]),
        |a| {
            let (machine, path) = binding_key(&json!({"machine": a[0], "path": a[1]}));
            json!({"value": [machine, path]})
        },
    );
}

#[test]
fn path_normalisation_agrees_with_pathlib_and_posixpath() {
    let path = paths(PATH_TOKENS);
    differential(
        "normpath",
        path.clone().prop_map(|p| vec![json!(p)]),
        |a| json!({"value": support::posix_normpath(a[0].as_str().unwrap_or_default())}),
    );
    differential(
        "pure_posix",
        path.clone().prop_map(|p| vec![json!(p)]),
        |a| json!({"value": support::posix_pure(a[0].as_str().unwrap_or_default())}),
    );
    differential("windows", path.clone().prop_map(|p| vec![json!(p)]), |a| {
        let parsed = support::WinPath::parse(a[0].as_str().unwrap_or_default());
        json!({"value": [parsed.is_absolute(), parsed.render(), parsed.parts_len()]})
    });
    differential("path_key", path.prop_map(|p| vec![json!(p)]), |a| {
        rust_answer(kordlet_domain::session_history::path_key(&a[0]))
    });
}

#[test]
fn json_text_agrees_with_python_dumps() {
    // A double between 2^50 and 2^51 with a fraction of .25 or .75 has two equally close shortest spellings, which
    // Python and Rust break differently (see `py_float_repr`); those are left out.
    let floats = prop_oneof![
        prop::num::f64::NORMAL.prop_filter("an exact tie between two shortest spellings", |f| {
            !(1.1259e15..2.2518e15).contains(&f.abs())
        }),
        prop::num::f64::SUBNORMAL,
        prop::num::f64::ZERO,
        (-1.0e6f64..1.0e6),
    ]
    .prop_map(|f| json!(f));
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        floats,
        "(?s).{0,10}".prop_map(Value::String),
    ];
    let value = leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map("(?s).{0,5}", inner, 0..4).prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    });
    differential(
        "dumps",
        value.prop_map(|v| vec![v]),
        |a| json!({"value": py_dumps(&a[0])}),
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The deciders' own pure parts: case folding, timestamps, account merging, hub-intake normalisation and mapping,
// execution-settings validators, publication scopes and command arrays.
// ---------------------------------------------------------------------------------------------------------------

use kordlet_domain::config::Config;
use kordlet_domain::exec_settings;
use kordlet_domain::hub_intake::{self, IntakeSettings, Unmapped};
use kordlet_domain::nodes::publication_scopes;
use kordlet_domain::projects::validate_commands;
use kordlet_domain::session_history;
use kordlet_domain::usage::merge_account_observations_for;
use kordlet_types::{TsUs, rfc3339};

/// A bounded arbitrary JSON value that favours the shapes the validators look at.
fn arb_json() -> BoxedStrategy<Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-3i64..200).prop_map(|n| json!(n)),
        prop::sample::select(vec![0.5f64, 1.0, 99.5, 100.5, -1.0, 1e12, 1e13]).prop_map(|f| json!(f)),
        prop::sample::select(vec!["", "a", "codex", "claude", "x y", "é", "task-1", "demo"]).prop_map(|t| json!(t)),
    ];
    leaf.prop_recursive(3, 20, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map("[a-z_]{1,6}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
    .boxed()
}

/// A timestamp text in the shapes a hub, an archive or a worker writes, and the near misses around them.
fn timestamp() -> BoxedStrategy<Value> {
    let valid = (
        1_700_000_000i64..1_900_000_000,
        prop_oneof![Just(0i64), 0i64..1_000_000],
        0usize..12,
    )
        .prop_map(|(secs, micros, style)| {
            let base = rfc3339(TsUs(secs * 1_000_000 + micros));
            let whole = base.split('.').next().unwrap_or_default().to_string();
            json!(match style {
                0 => base,
                1 => format!("{whole}Z"),
                2 => base.replace('Z', "+00:00"),
                3 => base.replace('Z', "+05:30"),
                4 => base.replace('Z', "-08:00"),
                5 => base.trim_end_matches('Z').to_string(),
                6 => format!(" {base}"),
                7 => format!("{base} "),
                8 => base.replace('T', " "),
                9 => base.replace('Z', "z"),
                10 => base.replace('T', "t"),
                _ => format!("{whole}+00:00"),
            })
        });
    prop_oneof![
        8 => valid,
        1 => prop::sample::select(vec![
            Value::Null, json!(5), json!(""), json!("never"), json!("2026-13-01T00:00:00Z"), json!("2026-02-30T00:00:00Z"),
            json!("x".repeat(81)), json!("2026-01-01"),
        ]),
    ]
    .boxed()
}

const FOLD_TOKENS: &[&str] = &[
    "A", "z", "Z", "ß", "ẞ", "ſ", "K", "İ", "ı", "Σ", "ς", "σ", "ﬁ", "ﬃ", "ﬅ", "µ", "ǰ", "ŉ", "ΐ", "և", "Ꭰ", "ꭰ", "ᲀ",
    "ẛ", "ᾳ", "ᾼ", "ΑΣ", " ", "/", "demo", "SwarmHub", "Kordlet",
];

#[test]
fn case_folding_agrees_with_python_casefold() {
    differential(
        "casefold",
        pieces(FOLD_TOKENS).prop_map(|t| vec![json!(t)]),
        |a| json!({"value": support::casefold(a[0].as_str().unwrap_or_default())}),
    );
}

#[test]
fn timestamps_agree_with_python() {
    differential("hub_date", timestamp().prop_map(|t| vec![t]), |a| {
        rust_answer(hub_intake::date(Some(&a[0])).map(support::v1_timestamp))
    });
}

#[test]
fn identifiers_and_command_arrays_agree_with_the_configuration_loader() {
    let word = prop::sample::select(vec![
        json!("a"),
        json!("A1"),
        json!("a.b_c-d"),
        json!("-a"),
        json!(".a"),
        json!(""),
        json!("a b"),
        json!("é"),
        json!("a\n"),
        json!("x".repeat(96)),
        json!("x".repeat(97)),
        json!(5),
        Value::Null,
    ]);
    differential("identifier", word.prop_map(|v| vec![v]), |a| {
        rust_answer(support::identifier(Some(&a[0]), "id"))
    });
    let argv = prop::collection::vec(
        prop_oneof![prop::sample::select(vec![
            json!("run"),
            json!("--flag"),
            json!(""),
            json!("a\u{0}b"),
            json!(5),
            Value::Null,
            json!("é"),
            json!("x".repeat(8192)),
            json!("x".repeat(8193)),
        ]),],
        0..4,
    );
    let command = prop_oneof![
        8 => argv.prop_map(Value::from),
        1 => Just(json!("not a list")),
    ];
    differential(
        "commands",
        prop::collection::vec(command, 0..4).prop_map(|c| vec![Value::Array(c)]),
        |a| rust_answer(validate_commands(&a[0]).map(|()| a[0].clone())),
    );
    differential("commands", arb_json().prop_map(|v| vec![v]), |a| {
        rust_answer(validate_commands(&a[0]).map(|()| a[0].clone()))
    });
}

fn observation() -> BoxedStrategy<Value> {
    // The merge's clock is `NOW`, in whole seconds; every time is an offset from it.
    let when = (-3_600i64..300).prop_map(|offset| {
        let text = rfc3339(TsUs((NOW + offset) * 1_000_000));
        json!(text.replace(".000000Z", "+00:00"))
    });
    let limit = prop_oneof![
        4 => (prop_oneof![Just(Value::Null), (-100i64..2_000).prop_map(|o| json!(NOW + o)), Just(json!(true))], 0u8..101)
            .prop_map(|(reset, used)| json!({"name": "five_hour", "used_percent": used, "reset_at": reset, "window_minutes": 300})),
        1 => Just(json!("not a limit")),
    ];
    (
        prop::sample::select(vec!["codex", "claude", "claude", "other"]),
        prop::sample::select(vec!["available", "available", "unavailable", "unknown"]),
        when,
        prop_oneof![
            4 => prop::collection::vec(limit, 1..3).prop_map(Value::Array),
            1 => Just(json!([])),
            1 => Just(Value::Null),
        ],
        prop::sample::select(vec![
            None,
            Some("collection_disabled"),
            Some("login_required"),
            Some("executor_disabled"),
            Some("account_reader_unavailable"),
        ]),
        prop::sample::select(vec![None, Some("harness_stream"), Some("configured_reader")]),
    )
        .prop_map(|(provider, availability, observed, limits, reason, source)| {
            let mut item =
                json!({"provider": provider, "availability": availability, "observed_at": observed, "limits": limits});
            if let Some(reason) = reason {
                item["reason"] = json!(reason);
            }
            if let Some(source) = source {
                item["source"] = json!(source);
            }
            item
        })
        .boxed()
}

/// The merge's "now": a whole second, so both languages print the same instants.
const NOW: i64 = 1_800_000_000;

#[test]
fn account_observations_merge_as_v1_merges_them() {
    let list = prop_oneof![
        8 => prop::collection::vec(observation(), 0..5).prop_map(Value::Array),
        1 => Just(Value::Null),
        1 => Just(json!("x")),
    ];
    differential(
        "merge_accounts",
        (list.clone(), list, prop::sample::select(vec![900.0f64, 60.0, 5.0e5]))
            .prop_map(|(previous, incoming, fresh)| vec![previous, incoming, json!(NOW), json!(fresh)]),
        |a| {
            let merged =
                merge_account_observations_for(&a[0], &a[1], TsUs(NOW * 1_000_000), a[3].as_f64().unwrap_or(900.0));
            json!({"value": merged})
        },
    );
}

const HUB_TEXT: &[&str] = &[
    "Stage: plan\n",
    "Stage: test",
    "Stage: review\nmore",
    "Stage: Plan",
    "Stage:  plan",
    " Stage: plan",
    "\n",
    "\r\n",
    "\u{1b}[31m",
    "Bearer abcdefghijklmnop",
    "sk-abcdefghijkl",
    "-----BEGIN PRIVATE KEY-----",
    "-----END PRIVATE KEY-----",
    "\u{7}",
    "é",
    " ",
    "x",
    "work",
];

fn hub_task() -> BoxedStrategy<Value> {
    let reference = prop::sample::select(vec![
        json!("agent-1"),
        json!("agent-2"),
        json!("kordlet-1"),
        json!("https://example.com/a"),
        json!("bad ref"),
        json!(""),
        json!(5),
        Value::Null,
    ]);
    let status = prop::sample::select(vec![
        json!("queued"),
        json!("active"),
        json!("blocked"),
        json!("failed"),
        json!("done"),
        json!("completed"),
        json!("cancelled"),
        json!("weird"),
        json!(3),
    ]);
    let text = prop_oneof![8 => pieces(HUB_TEXT).prop_map(|t| json!(t)), 1 => Just(Value::Null), 1 => Just(json!(7))];
    let project = prop::sample::select(vec![
        json!("demo"),
        json!("SwarmHub"),
        json!("KORDLET"),
        json!("ſwarmhub"),
        json!("Straße"),
        json!(5),
        Value::Null,
    ]);
    let origin = prop::sample::select(vec![
        None,
        Some(json!({"source": "swarmhub"})),
        Some(json!("kordlet")),
        Some(json!({"source": "agent_hub"})),
        Some(json!(5)),
        Some(json!({"source": ["x"]})),
    ]);
    let claim = prop::sample::select(vec![
        None,
        Some(json!({"machine": "host-a"})),
        Some(json!({"machine": ""})),
        Some(json!(3)),
    ]);
    let id = prop::sample::select(vec![
        json!("task-abc"),
        json!("task-1"),
        json!("t-1"),
        json!(""),
        json!(5),
    ]);
    (
        (id, status, timestamp(), timestamp(), text.clone()),
        (text.clone(), text, reference.clone(), reference, project),
        (origin, claim),
    )
        .prop_map(
            |(
                (id, status, created, updated, title),
                (description, note, owner, created_by, project),
                (origin, claim),
            )| {
                let mut task = json!({"id": id, "status": status, "created_at": created, "title": title,
                    "description": description, "note": note, "owner": owner, "created_by": created_by,
                    "project": project});
                if !updated.is_null() {
                    task["updated_at"] = updated;
                }
                if let Some(origin) = origin {
                    task["origin"] = origin;
                }
                if let Some(claim) = claim {
                    task["claim"] = claim;
                }
                task
            },
        )
        .boxed()
}

fn hub_agents() -> BoxedStrategy<Value> {
    let tool = prop::sample::select(vec![
        json!("codex"),
        json!("claude"),
        json!("claude-code"),
        json!("codex-subagent"),
        json!("kordlet-worker"),
        json!("SwarmHub"),
        json!(""),
        json!(3),
        Value::Null,
    ]);
    let row = (
        prop::sample::select(vec![json!("agent-1"), json!("agent-2"), json!("kordlet-1"), json!(5)]),
        tool,
        prop::sample::select(vec![json!("host-a"), json!("bad machine"), Value::Null]),
        prop::sample::select(vec![
            json!("thread-1"),
            json!("https://example.com/t"),
            json!(""),
            Value::Null,
        ]),
    )
        .prop_map(|(id, tool, machine, thread)| json!({"id": id, "tool": tool, "machine": machine, "thread": thread}));
    prop::collection::vec(prop_oneof![9 => row, 1 => Just(json!("not a row"))], 0..4)
        .prop_map(Value::Array)
        .boxed()
}

#[test]
fn a_hub_task_becomes_the_card_v1_makes() {
    let previous = prop::sample::select(vec![
        Value::Null,
        json!({"external_stage": "plan"}),
        json!({"external_stage": "review"}),
        json!({"external_stage": "weird"}),
        json!({}),
    ]);
    differential(
        "hub_normalize",
        (hub_task(), hub_agents(), previous)
            .prop_map(|(task, agents, previous)| vec![task, agents, json!("demo"), previous]),
        |a| {
            let agents: std::collections::BTreeMap<String, Value> = a[1]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row.is_object())
                        .filter_map(|row| Some((row.get("id")?.as_str()?.to_string(), row.clone())))
                        .collect()
                })
                .unwrap_or_default();
            let previous = (!a[3].is_null()).then(|| a[3].clone());
            let task = a[0].as_object().cloned().unwrap_or_default();
            rust_answer(
                hub_intake::normalize(&task, &agents, "demo", previous.as_ref()).map(|card| card.map(Value::Object)),
            )
        },
    );
}

#[test]
fn a_hub_project_maps_as_v1_maps_it() {
    let source = pieces(&[
        "demo",
        "Demo",
        "DEMO",
        "owner/demo",
        "Owner/Demo",
        "owner/Demo/",
        "other/demo",
        "/home/user/demo",
        "/home/user/Demo/",
        "C:\\x\\demo",
        "https://example.com/o/demo",
        "a@b",
        "x?y",
        "..",
        ".",
        "/",
        "\\",
        "ſ",
        "ß",
        "straße",
        "STRASSE",
        "Straße",
        "demo.git",
        "other",
        "\u{1}",
    ]);
    let repo = prop::sample::select(vec![
        json!("owner/demo"),
        json!("Owner/Demo"),
        json!("owner/other"),
        json!("o/demo"),
        json!("owner/strasse"),
        json!("bad repo"),
        json!(5),
        Value::Null,
    ]);
    let project = (
        prop::sample::select(vec![json!(true), json!(true), json!(false), json!(1), Value::Null]),
        repo,
    )
        .prop_map(|(managed, repo)| json!({"managed": managed, "github_repo": repo}));
    let projects = prop::collection::btree_map(
        prop::sample::select(vec!["demo", "alpha", "beta", "gamma"]).prop_map(str::to_string),
        project,
        0..4,
    );
    let map = prop::collection::btree_map(
        prop::sample::select(vec!["Straße", "demo", "owner/demo", "/home/user/demo"]).prop_map(str::to_string),
        prop::sample::select(vec!["demo", "alpha", "beta", "missing"]).prop_map(str::to_string),
        0..3,
    );
    differential(
        "hub_target",
        (source, map, any::<bool>(), projects)
            .prop_map(|(source, map, auto, projects)| vec![json!(source), json!(map), json!(auto), json!(projects)]),
        |a| {
            let settings = IntakeSettings {
                command: vec!["hub".to_string()],
                since: TsUs(0),
                project_map: a[1]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
                auto_map_projects: a[2].as_bool().unwrap_or(false),
                interval_s: 30.0,
                timeout_s: 20.0,
                maximum: 50,
            };
            let projects = a[3]
                .as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let (target, reason) =
                match hub_intake::project_target(a[0].as_str().unwrap_or_default(), &settings, &projects) {
                    Ok(target) => (json!(target), Value::Null),
                    Err(Unmapped::Unmatched) => (Value::Null, json!("unmatched")),
                    Err(Unmapped::Ambiguous) => (Value::Null, json!("ambiguous")),
                };
            json!({"value": [target, reason]})
        },
    );
}

#[test]
fn the_hub_intake_configuration_is_validated_as_v1_validates_it() {
    let number = prop::sample::select(vec![
        json!(0),
        json!(1),
        json!(14.5),
        json!(30),
        json!(3601),
        json!(99),
        json!(1000),
        json!(true),
        json!("30"),
        Value::Null,
    ]);
    let command = prop::sample::select(vec![
        json!(["hub"]),
        json!(["hub", "--read"]),
        json!(["hub", "send"]),
        json!(["claim"]),
        json!([]),
        json!([""]),
        json!("hub"),
        Value::Null,
    ]);
    let map = prop::sample::select(vec![
        json!({}),
        json!({"/home/user/demo": "demo"}),
        json!({"a": "bad id!"}),
        json!({"": "demo"}),
        json!([]),
        Value::Null,
    ]);
    let since = prop::sample::select(vec![
        json!("2026-01-01T00:00:00Z"),
        json!("2026-01-01T00:00:00"),
        json!("soon"),
        Value::Null,
    ]);
    let flag = prop::sample::select(vec![Some(json!(true)), Some(json!(false)), Some(json!(1)), None]);
    differential(
        "hub_settings",
        (
            flag.clone(),
            command,
            since,
            map,
            flag,
            (number.clone(), number.clone(), number),
        )
            .prop_map(|(enabled, command, since, map, auto, (interval, timeout, maximum))| {
                let mut value = json!({"command": command, "since": since, "project_map": map,
                    "interval_s": interval, "timeout_s": timeout, "max_tasks_per_poll": maximum});
                if let Some(enabled) = enabled {
                    value["enabled"] = enabled;
                }
                if let Some(auto) = auto {
                    value["auto_map_projects"] = auto;
                }
                vec![value]
            }),
        |a| {
            let config = Config::from_v1(&json!({"hub_intake": a[0]}));
            match hub_intake::settings(&config) {
                Ok(None) => json!({"value": null}),
                Ok(Some(s)) => json!({"value": {
                    "command": s.command, "since": support::v1_timestamp(s.since), "project_map": s.project_map,
                    "auto_map_projects": s.auto_map_projects, "interval_s": s.interval_s, "timeout_s": s.timeout_s,
                    "maximum": s.maximum}}),
                Err(_) => json!({"raises": "ValueError"}),
            }
        },
    );
}

const MODEL_TOKENS: &[&str] = &[
    "gpt-5",
    "o3",
    "a/b",
    "a//b",
    "../x",
    "./x",
    "x:y",
    "http://x",
    "-x",
    "A_b.c",
    "é",
    " ",
    "x/",
    "/x",
    "\n",
    "5.1-codex",
    "claude-opus-4",
    "a:b/c-d",
];

#[test]
fn execution_settings_validators_agree_with_v1() {
    let model = prop_oneof![
        8 => pieces(MODEL_TOKENS).prop_map(|t| json!(t)),
        1 => Just(Value::Null),
        1 => Just(json!(5)),
        1 => Just(json!("x".repeat(161))),
        1 => Just(json!("x".repeat(160))),
    ];
    differential("validate_model", model.clone().prop_map(|m| vec![m]), |a| {
        rust_answer(exec_settings::validate_model(&a[0]))
    });
    let harness = prop::sample::select(vec!["codex", "claude", "other"]);
    let mode = prop::sample::select(vec![
        json!("full_access"),
        json!("workspace_write"),
        json!("read_only"),
        json!("bypass_permissions"),
        json!("accept_edits"),
        json!("default"),
        json!("plan"),
        Value::Null,
        json!(3),
    ]);
    let effort = prop::sample::select(vec![
        json!("none"),
        json!("low"),
        json!("max"),
        json!("ultra"),
        json!("xhigh"),
        json!("huge"),
        Value::Null,
        json!(1),
    ]);
    let profile = (
        prop::option::of(mode),
        prop::option::of(model),
        prop::option::of(effort),
        any::<bool>(),
    )
        .prop_map(|(mode, model, effort, extra)| {
            let mut profile = serde_json::Map::new();
            for (key, value) in [
                ("permission_mode", mode),
                ("model", model),
                ("reasoning_effort", effort),
            ] {
                if let Some(value) = value {
                    profile.insert(key.to_string(), value);
                }
            }
            if extra {
                profile.insert("unknown".to_string(), json!(1));
            }
            Value::Object(profile)
        });
    differential(
        "validate_profile",
        (harness, prop_oneof![9 => profile, 1 => Just(json!([]))]).prop_map(|(h, p)| vec![json!(h), p]),
        |a| rust_answer(exec_settings::validate_profile(a[0].as_str().unwrap_or_default(), &a[1]).map(Value::Object)),
    );
}

#[test]
fn the_model_catalog_is_read_as_v1_reads_it() {
    let label = prop::sample::select(vec![
        json!("GPT Five"),
        json!(""),
        json!("tab\tinside"),
        json!("zero\u{200b}width"),
        json!("nb\u{a0}space"),
        json!("private\u{e000}use"),
        json!("é ü"),
        json!("x".repeat(160)),
        json!("x".repeat(161)),
        json!(5),
        Value::Null,
    ]);
    let efforts = prop::collection::vec(
        prop::sample::select(vec![
            json!({"effort": "low"}),
            json!({"effort": "high"}),
            json!({"effort": "low"}),
            json!({"effort": "ultra"}),
            json!({"effort": "huge"}),
            json!({"effort": 3}),
            json!("low"),
        ]),
        0..4,
    );
    let item = (
        prop_oneof![6 => pieces(MODEL_TOKENS).prop_map(|t| json!(t)), 1 => Just(Value::Null), 1 => Just(json!(5))],
        label,
        prop_oneof![3 => efforts.prop_map(Value::Array), 1 => Just(json!("levels"))],
        prop::sample::select(vec![json!("low"), json!("high"), json!("huge"), Value::Null]),
        prop::sample::select(vec![json!("list"), json!("hide"), json!("other"), Value::Null]),
    )
        .prop_map(|(slug, label, levels, default, visibility)| {
            json!({"slug": slug, "display_name": label, "supported_reasoning_levels": levels,
                "default_reasoning_level": default, "visibility": visibility})
        });
    let rows = prop::collection::vec(prop_oneof![9 => item, 1 => Just(json!("not an item"))], 0..6);
    let fetched = prop::sample::select(vec![
        json!("2026-01-01T00:00:00Z"),
        json!(""),
        json!("tab\t"),
        json!("x".repeat(81)),
        json!(5),
    ]);
    let cache = prop_oneof![
        9 => (rows, fetched).prop_map(|(rows, fetched)| json!({"models": rows, "fetched_at": fetched})),
        1 => Just(json!({"models": "none"})),
        1 => Just(json!([])),
    ];
    differential(
        "catalog",
        cache.prop_map(|c| vec![c]),
        |a| json!({"value": exec_settings::catalog_from_cache(Some(&a[0]))}),
    );
}

#[test]
fn publication_scopes_agree_with_v1() {
    let repo = prop::sample::select(vec![
        json!("owner/demo"),
        json!("Owner/Demo"),
        json!("owner/demo.git"),
        json!("https://github.com/owner/demo"),
        json!("bad"),
        json!(""),
        json!(5),
        json!(format!("{}/{}", "a".repeat(100), "b".repeat(100))),
        json!(format!("{}/{}", "a".repeat(100), "b".repeat(101))),
    ]);
    let branches = prop_oneof![
        4 => prop::collection::vec(
            prop::sample::select(vec![json!("main"), json!("dev"), json!("main"), json!("bad name"), json!("a..b"), json!(5), json!("")]),
            0..4,
        ).prop_map(Value::Array),
        1 => Just(Value::Null),
    ];
    let policy = prop::sample::select(vec![
        json!("pull_request"),
        json!("protected_pr"),
        json!("push"),
        Value::Null,
    ]);
    let scope = (repo, branches, policy, any::<bool>()).prop_map(|(repo, branches, policy, extra)| {
        let mut scope = json!({"repo": repo, "branches": branches, "policy": policy});
        if extra {
            scope["extra"] = json!(1);
        }
        scope
    });
    let list = prop_oneof![
        9 => prop::collection::vec(scope, 0..4).prop_map(Value::Array),
        1 => Just(json!({})),
    ];
    differential("publication_scopes", list.prop_map(|l| vec![l]), |a| {
        rust_answer(publication_scopes(&a[0]).map(Value::Array))
    });
}

const PATH_PIECES: &[&str] = &[
    "/",
    "/home/user/demo",
    "/home/user/demo/sub",
    "/home/user/other",
    "/worker-state/",
    "/KordletWorktrees/",
    "/.config/kordlet/",
    "/managed-sources/",
    "C:\\Users\\Person\\demo",
    "C:\\Users\\Person\\DEMO\\sub",
    "c:/users/person",
    "..",
    ".",
    "\\",
    "\n",
    "x",
    "ß",
];

#[test]
fn an_archive_listing_item_becomes_the_metadata_v1_makes() {
    let hex = prop::sample::select(vec![
        json!("a".repeat(64)),
        json!("0f".repeat(32)),
        json!("A".repeat(64)),
        json!("abc"),
        json!(5),
    ]);
    let source = prop::sample::select(vec![
        json!("sess-1"),
        json!("sess:subagent:2"),
        json!("a.b_c:d-e"),
        json!("-bad"),
        json!(""),
        json!("x".repeat(160)),
        json!("x".repeat(161)),
        json!(7),
    ]);
    let title = prop_oneof![
        6 => pieces(SECRETISH).prop_map(|t| json!(t)),
        1 => Just(Value::Null),
        1 => Just(json!(0)),
        1 => Just(json!(12)),
        1 => Just(json!(true)),
        1 => Just(json!([1, "a"])),
        1 => Just(json!({"k": "v"})),
        1 => Just(json!("x".repeat(400))),
    ];
    let count = prop::sample::select(vec![
        json!(1),
        json!(5),
        json!(0),
        json!(-1),
        json!(true),
        json!(2.0),
        Value::Null,
        json!("3"),
    ]);
    let state = prop::sample::select(vec![
        None,
        Some(json!("started")),
        Some(json!("completed")),
        Some(json!("")),
        Some(json!("y".repeat(60))),
        Some(json!(3)),
    ]);
    let machine = prop::sample::select(vec![
        json!("host-a"),
        json!("Host-A"),
        json!("x".repeat(65)),
        json!(""),
        json!(5),
    ]);
    let provider = prop::sample::select(vec![json!("codex"), json!("claude"), json!("other"), Value::Null]);
    let optional_time = prop_oneof![3 => timestamp().prop_map(Some), 1 => Just(None)];
    differential(
        "history_meta",
        (
            (
                provider,
                machine,
                hex,
                source,
                pieces(PATH_PIECES).prop_map(|p| json!(p)),
            ),
            (title, count, state),
            (timestamp(), timestamp(), optional_time),
        )
            .prop_map(
                |((provider, machine, key, source, project), (title, count, state), (updated, last, first))| {
                    let mut item = json!({"provider": provider, "machine": machine, "session_key": key,
                    "source_session_id": source, "project": project, "title": title, "message_count": count,
                    "updated_at": updated, "last_message_at": last});
                    if let Some(state) = state {
                        item["last_observed_turn_state"] = state;
                    }
                    if let Some(first) = first {
                        item["first_message_at"] = first;
                    }
                    vec![item]
                },
            ),
        |a| json!({"value": session_history::metadata(&a[0]).map_or(Value::Null, |m| json!(m))}),
    );
}

#[test]
fn a_session_matches_a_project_directory_as_v1_matches_it() {
    let path = pieces(PATH_PIECES);
    // A binding path is validated when it is stored, so only valid directories are generated for the bindings.
    let binding = (
        prop::sample::select(vec!["host-a", "host-b"]),
        prop::sample::select(vec![
            "/home/user/demo",
            "/home/user/demo/sub",
            "/home/user/other",
            "/",
            "/home/user/Straße",
            "C:\\Users\\Person\\demo",
            "C:\\Users\\Person\\DEMO\\sub",
            "c:/users/person",
        ]),
        prop::sample::select(vec![json!(true), json!(false), json!(1), Value::Null]),
    )
        .prop_map(|(machine, path, subtree)| json!({"machine": machine, "path": path, "subtree": subtree}));
    let project = prop::collection::vec(binding, 0..3).prop_map(|b| json!({"history_directories": b}));
    let projects = prop::collection::btree_map(
        prop::sample::select(vec!["demo", "alpha", "beta"]).prop_map(str::to_string),
        project,
        0..4,
    );
    differential(
        "history_match",
        (projects, prop::sample::select(vec!["host-a", "host-b"]), path)
            .prop_map(|(projects, machine, path)| vec![json!(projects), json!(machine), json!(path)]),
        |a| {
            let projects = a[0]
                .as_object()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            json!({"value": session_history::match_project(
                &projects, a[1].as_str().unwrap_or_default(), a[2].as_str().unwrap_or_default())})
        },
    );
}

use kordlet_domain::engine::{Ctx, Rejection};
use kordlet_domain::entities::worker::Worker;
use kordlet_domain::nodes;
use kordlet_domain::prompts::{PromptKey, PromptVars, Prompts, Rendered};
use kordlet_domain::view::MemView;
use kordlet_types::events::fields::FieldsSet;
use kordlet_types::{Entropy, Event, Flags, NewEvent};

struct NoKit;

impl Prompts for NoKit {
    fn render(&self, _: PromptKey, _: &PromptVars) -> Rendered {
        Rendered {
            text: String::new(),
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

struct Counter(u8);

impl Entropy for Counter {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
    }
}

/// The Python exception class v1 raises for a refusal.
fn refusal_class(rejection: &Rejection) -> &'static str {
    match rejection {
        Rejection::BadRequest(_) => "ValueError",
        Rejection::Forbidden(_) => "PermissionError",
        Rejection::NotFound => "KeyError",
        Rejection::Conflict(_) | Rejection::RateLimited => "Conflict",
    }
}

/// The `data` of the setting `key` that `events` write, if they write it.
fn written_setting(events: &[NewEvent], key: &str) -> Option<Value> {
    events.iter().find_map(|event| match &event.event {
        Event::Fields(FieldsSet { kind, id, set, .. }) if kind.as_str() == "settings" && id == key => {
            set.get("data").cloned()
        }
        _ => None,
    })
}

/// `offset` seconds from `NOW`, spelled as a worker spells it.
fn at(offset: i64, style: u8) -> Value {
    let text = rfc3339(TsUs((NOW + offset) * 1_000_000));
    json!(match style % 3 {
        0 => text,
        1 => text.replace(".000000Z", "+00:00"),
        _ => text.replace(".000000Z", "Z"),
    })
}

#[test]
fn a_workers_account_report_is_validated_and_merged_as_v1_does() {
    let limit = prop_oneof![
        6 => (
            prop::sample::select(vec![json!(0), json!(55.5), json!(100), json!(100.5), json!(-1), json!(true), json!("5"), Value::Null]),
            prop::sample::select(vec![Value::Null, json!(0), json!(NOW + 600), json!(-1), json!(1.0e13), json!(true), json!("x")]),
            prop::sample::select(vec![Value::Null, json!(1), json!(300), json!(0), json!(1.0e9), json!(false)]),
            prop::sample::select(vec![
                Some(json!("five_hour")),
                Some(json!("Bearer abcdefghijklmnop")),
                Some(json!("x".repeat(150))),
                Some(json!(5)),
                None,
            ]),
        ).prop_map(|(used, reset, minutes, name)| {
            let mut limit = json!({"used_percent": used, "reset_at": reset, "window_minutes": minutes});
            if let Some(name) = name {
                limit["name"] = name;
            }
            limit
        }),
        1 => Just(json!("not a limit")),
    ];
    let item = (
        (
            prop::sample::select(vec!["codex", "claude", "claude", "other"]),
            prop::sample::select(vec!["available", "unavailable", "unavailable", "unknown"]),
            prop_oneof![8 => (-4_000i64..120, 0u8..3).prop_map(|(o, s)| Some(at(o, s))), 1 => Just(None), 1 => Just(Some(json!(5)))],
        ),
        (
            prop_oneof![3 => prop::collection::vec(limit, 0..4), 1 => Just(Vec::new())],
            prop::sample::select(vec![None, Some(json!("collection_disabled")), Some(json!("token sk-abcdefghijkl leaked")), Some(json!(7))]),
            prop::sample::select(vec![None, Some(json!("harness_stream")), Some(json!("configured_reader")), Some(json!("other"))]),
        ),
        (
            prop::sample::select(vec![None, Some(-10i64), Some(0), Some(500), Some(901)]),
            prop::sample::select(vec![None, Some(-100i64), Some(0), Some(30)]),
            prop::sample::select(vec![
                None,
                Some(json!("acct-0123456789abcdef")),
                Some(json!("acct-0123456789ABCDEF")),
                Some(json!("acct-short")),
                Some(json!(5)),
            ]),
        ),
    )
        .prop_map(
            |((provider, availability, observed), (limits, reason, source), (fresh, last, account))| {
                let mut item = json!({"provider": provider, "availability": availability, "limits": limits});
                let base = match &observed {
                    Some(Value::String(text)) => rfc3339_offset(text),
                    _ => None,
                };
                if let Some(observed) = observed {
                    item["observed_at"] = observed;
                }
                if let Some(reason) = reason {
                    item["reason"] = reason;
                }
                if let Some(source) = source {
                    item["source"] = source;
                }
                if let (Some(delta), Some(base)) = (fresh, base) {
                    item["fresh_until"] = at(base + delta, 0);
                }
                if let (Some(delta), Some(base)) = (last, base) {
                    item["last_observed_at"] = at(base + delta, 0);
                }
                if let Some(account) = account {
                    item["account_ref"] = account;
                }
                item
            },
        );
    let report = prop_oneof![
        9 => prop::collection::vec(item, 0..4).prop_map(Value::Array),
        1 => Just(json!("not a list")),
    ];
    let previous = prop_oneof![
        3 => Just(Value::Null),
        3 => prop::collection::vec(observation(), 0..3).prop_map(Value::Array),
    ];
    differential(
        "save_accounts",
        (report, previous).prop_map(|(report, previous)| vec![report, previous, json!(NOW)]),
        |a| {
            let mut view = MemView::new();
            if !a[1].is_null() {
                view.put_setting("accounts:w1", a[1].clone());
            }
            let config = Config::default();
            let flags = Flags::none();
            let mut entropy = Counter(0);
            let mut ctx = Ctx {
                view: &view,
                now: TsUs(NOW * 1_000_000),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut entropy,
            };
            match nodes::save_accounts(&mut ctx, "w1", &a[0]) {
                Ok(events) => {
                    json!({"value": written_setting(&events, "accounts:w1").or_else(|| Some(a[1].clone()).filter(|p| !p.is_null()))})
                }
                Err(rejection) => json!({"raises": refusal_class(&rejection)}),
            }
        },
    );
}

/// The offset from `NOW` of a timestamp text this file wrote with [`at`].
fn rfc3339_offset(text: &str) -> Option<i64> {
    let parsed = kordlet_types::parse_rfc3339(text)?;
    Some(parsed.0 / 1_000_000 - NOW)
}

#[test]
fn a_workers_branch_report_is_validated_as_v1_does() {
    let branch = prop_oneof![
        8 => (
            prop::sample::select(vec![json!("main"), json!("dev"), json!(""), json!("a\nb"), json!("x".repeat(240)), json!("x".repeat(241)), json!(5)]),
            prop::sample::select(vec![json!(true), json!(false), json!(1), Value::Null]),
        ).prop_map(|(name, protected)| json!({"name": name, "protected": protected})),
        1 => Just(json!("branch")),
    ];
    let observation = (
        prop::sample::select(vec![json!("owner/demo"), json!("owner/other"), Value::Null, json!(5)]),
        prop::sample::select(vec![json!("main"), json!(""), json!("x".repeat(241)), json!(5)]),
        prop_oneof![8 => prop::collection::vec(branch, 0..4).prop_map(Value::Array), 1 => Just(Value::Null)],
        prop_oneof![8 => (-4_000i64..120, 0u8..3).prop_map(|(o, s)| at(o, s)), 1 => Just(Value::Null), 1 => Just(json!("soon"))],
        prop::sample::select(vec![json!(true), json!(false), Value::Null, json!(1)]),
        any::<bool>(),
    )
        .prop_map(|(repo, default, branches, observed, truncated, with_repo)| {
            let mut item = json!({"default_branch": default, "branches": branches, "observed_at": observed,
                "truncated": truncated});
            if with_repo {
                item["repo"] = repo;
            }
            item
        });
    let report = prop_oneof![
        8 => prop::collection::btree_map(
            prop::sample::select(vec!["demo", "other", "missing"]).prop_map(str::to_string),
            prop_oneof![9 => observation, 1 => Just(json!("not an object"))],
            0..3,
        ).prop_map(|m| json!(m)),
        1 => Just(json!([])),
    ];
    let projects = prop::sample::select(vec![
        json!({"demo": {"github_repo": "owner/demo"}, "other": {"github_repo": "owner/other"}}),
        json!({"demo": {"github_repo": "owner/demo"}}),
        json!({"demo": {}, "other": {"github_repo": "owner/other"}}),
    ]);
    let worker_projects = prop::sample::select(vec![
        json!(["demo"]),
        json!(["demo", "other"]),
        json!(["demo", "other", "missing"]),
        json!([]),
    ]);
    differential(
        "save_github",
        (report, projects, worker_projects)
            .prop_map(|(report, projects, worker_projects)| vec![report, projects, worker_projects, json!(NOW)]),
        |a| {
            let mut view = MemView::new();
            view.put(&Worker::from_v1(&json!({"id": "w1", "projects": a[2]})).expect("a worker"));
            let config = Config::from_v1(&json!({"projects": a[1]}));
            let flags = Flags::none();
            let mut entropy = Counter(0);
            let mut ctx = Ctx {
                view: &view,
                now: TsUs(NOW * 1_000_000),
                config: &config,
                flags: &flags,
                prompts: &NoKit,
                entropy: &mut entropy,
            };
            match nodes::save_github(&mut ctx, "w1", &a[0]) {
                Ok(events) => {
                    let mut written = serde_json::Map::new();
                    for project in ["demo", "other", "missing"] {
                        let key = format!("github:{project}");
                        if let Some(value) = written_setting(&events, &key) {
                            written.insert(key, value);
                        }
                    }
                    json!({"value": written})
                }
                Err(rejection) => json!({"raises": refusal_class(&rejection)}),
            }
        },
    );
}
