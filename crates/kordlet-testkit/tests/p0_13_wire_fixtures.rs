//! The golden wire fixtures and the inventories of the oracle scenarios of work package P0-13.
//!
//! `conformance/fixtures/wire/<cli>/<cli-version>/*.jsonl` hold the provider transcripts the fake CLIs replay, one
//! JSON object per line, with a `VERSION` file that names the CLI version they were checked against. A fixture is
//! the recorded `lines` of one provider turn of a scenario, so the scenario replays it through v1's mappers and
//! asserts what comes out; nothing in a fixture is private text.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kordlet_testkit::pyfunc::repo_root;
use kordlet_testkit::scenario::{self, Inventory};

const AREAS: [&str; 4] = ["adapters", "live", "evidence", "private_history"];

/// The v1 test files this package ports.
const PORTED: [&str; 16] = [
    "test_adapters",
    "test_adapter_job_env",
    "test_native_sessions",
    "test_session_links",
    "test_live_api",
    "test_live_worker",
    "test_live_end_to_end",
    "test_worker_evidence",
    "test_context_capability",
    "test_review_evidence",
    "test_review_evidence_flow",
    "test_question_evidence",
    "test_answer_retry",
    "test_private_history",
    "test_worker_private_history",
    "test_usage",
];

fn wire_dir() -> PathBuf {
    repo_root().join("conformance").join("fixtures").join("wire")
}

/// Every `(cli, version directory, fixture file)` under the wire fixture tree.
fn fixtures() -> Vec<(String, PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for cli in ["claude", "codex"] {
        let Ok(versions) = std::fs::read_dir(wire_dir().join(cli)) else {
            continue;
        };
        for version in versions.filter_map(Result::ok).filter(|v| v.path().is_dir()) {
            let Ok(files) = std::fs::read_dir(version.path()) else {
                continue;
            };
            for file in files.filter_map(Result::ok) {
                if file.path().extension().is_some_and(|e| e == "jsonl") {
                    out.push((cli.to_string(), version.path(), file.path()));
                }
            }
        }
    }
    out.sort();
    out
}

fn lines_of(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn wire_fixtures_are_versioned_json_lines() {
    let mut problems = Vec::new();
    for cli in ["claude", "codex"] {
        let versions: Vec<PathBuf> = std::fs::read_dir(wire_dir().join(cli))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        if versions.is_empty() {
            problems.push(format!("no fixture version directory for `{cli}`"));
        }
        for dir in versions {
            let version = std::fs::read_to_string(dir.join("VERSION")).unwrap_or_default();
            let field = |key: &str| {
                version
                    .lines()
                    .find_map(|l| l.strip_prefix(&format!("{key} = ")))
                    .map(str::to_string)
            };
            if field("cli").as_deref() != Some(cli) {
                problems.push(format!("{}: VERSION must say `cli = {cli}`", dir.display()));
            }
            let dir_name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !field("version").is_some_and(|v| v.contains(&dir_name)) {
                problems.push(format!("{}: VERSION `version` must name `{dir_name}`", dir.display()));
            }
            let listed: BTreeSet<String> = field("files")
                .unwrap_or_default()
                .split(", ")
                .filter(|f| !f.is_empty())
                .map(str::to_string)
                .collect();
            let present: BTreeSet<String> = std::fs::read_dir(&dir)
                .map(|d| {
                    d.filter_map(Result::ok)
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| n.ends_with(".jsonl"))
                        .collect()
                })
                .unwrap_or_default();
            if listed != present {
                problems.push(format!(
                    "{}: VERSION `files` differs from the fixtures present",
                    dir.display()
                ));
            }
        }
    }
    for (_, _, file) in fixtures() {
        let lines = lines_of(&file);
        if lines.is_empty() {
            problems.push(format!("{}: is empty", file.display()));
        }
        for (i, line) in lines.iter().enumerate() {
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(v) if v.is_object() => {}
                _ => problems.push(format!("{}: line {} is not a JSON object", file.display(), i + 1)),
            }
        }
    }
    assert!(problems.is_empty(), "wire fixtures:\n{}", problems.join("\n"));
}

#[test]
fn every_wire_fixture_is_the_recorded_turn_of_a_scenario() {
    let dir = repo_root().join("conformance");
    let mut turns: Vec<(String, Vec<String>)> = Vec::new();
    for area in AREAS {
        for s in scenario::load_area(&dir, area).expect("scenarios load") {
            for p in s.provider_script {
                turns.push((p.cli, p.lines));
            }
        }
    }
    let mut problems = Vec::new();
    for (cli, _, file) in fixtures() {
        let lines = lines_of(&file);
        if !turns.iter().any(|(c, l)| *c == cli && *l == lines) {
            problems.push(format!(
                "{} is not the `lines` of any {cli} provider turn of the adapters, live, evidence or private_history scenarios",
                file.display()
            ));
        }
    }
    assert!(problems.is_empty(), "wire fixtures:\n{}", problems.join("\n"));
    assert!(
        fixtures().len() >= 12,
        "the golden set shrank to {} fixtures",
        fixtures().len()
    );
}

#[test]
fn fixtures_hold_no_home_paths_or_real_session_ids() {
    let mut problems = Vec::new();
    for (_, _, file) in fixtures() {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for marker in ["/Users/", "/home/", "C:\\Users", "@users.noreply"] {
            if text.contains(marker) {
                problems.push(format!("{}: contains `{marker}`", file.display()));
            }
        }
        // Session ids and working directories are placeholders the fake CLI fills in.
        if text.contains("session_id\": \"") && !text.contains("${session_id}") {
            problems.push(format!("{}: names a literal session id", file.display()));
        }
    }
    assert!(problems.is_empty(), "wire fixtures:\n{}", problems.join("\n"));
}

#[test]
fn inventories_account_for_every_test_function_of_the_ported_files() {
    let root = repo_root();
    let mut listed: BTreeSet<String> = BTreeSet::new();
    for area in AREAS {
        let text = std::fs::read_to_string(root.join("conformance").join("inventory").join(format!("{area}.toml")))
            .unwrap_or_else(|e| panic!("inventory of `{area}`: {e}"));
        let inventory: Inventory = toml::from_str(&text).unwrap_or_else(|e| panic!("inventory of `{area}`: {e}"));
        listed.extend(inventory.tests.into_iter().map(|t| t.test));
    }
    let mut missing = Vec::new();
    for file in PORTED {
        let text = std::fs::read_to_string(root.join("tests").join(format!("{file}.py")))
            .unwrap_or_else(|e| panic!("tests/{file}.py: {e}"));
        let names: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("def test"))
            .filter_map(|rest| rest.split('(').next())
            .collect();
        assert!(!names.is_empty(), "tests/{file}.py has no test functions");
        for name in names {
            let id = format!("tests/{file}.py::test{name}");
            if !listed.contains(&id) {
                missing.push(id);
            }
        }
    }
    assert!(
        missing.is_empty(),
        "test functions no inventory lists:\n{}",
        missing.join("\n")
    );
}
