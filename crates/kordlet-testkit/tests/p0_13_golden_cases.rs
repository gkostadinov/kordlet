//! The golden cases and the follow-ups of the inventories of work package P0-13.
//!
//! `conformance/fixtures/golden/*.json` hold v1's decisions on inputs that no scenario can reach, and
//! `conformance/inventory/FOLLOW_UPS.md` says what the Rust port still owes: the changes to the fake CLIs that the
//! orchestrator must apply (D-n) and the packages that port the tests without a scenario. These tests keep both
//! honest: a golden file must still be what v1 decides, and an inventory reason that promises a follow-up must name
//! something that exists.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use kordlet_testkit::pyfunc::repo_root;
use kordlet_testkit::scenario::{Inventory, python_executable};
use serde_json::Value;

const AREAS: [&str; 4] = ["adapters", "live", "evidence", "private_history"];

fn golden_dir() -> PathBuf {
    repo_root().join("conformance").join("fixtures").join("golden")
}

fn follow_ups() -> String {
    std::fs::read_to_string(repo_root().join("conformance").join("inventory").join("FOLLOW_UPS.md"))
        .expect("conformance/inventory/FOLLOW_UPS.md")
}

/// `(area, test, reason)` of every inventory entry that has no scenario.
fn reasons() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for area in AREAS {
        let text = std::fs::read_to_string(
            repo_root()
                .join("conformance")
                .join("inventory")
                .join(format!("{area}.toml")),
        )
        .unwrap_or_else(|e| panic!("inventory of `{area}`: {e}"));
        let inventory: Inventory = toml::from_str(&text).unwrap_or_else(|e| panic!("inventory of `{area}`: {e}"));
        for entry in inventory.tests {
            if let Some(reason) = entry.dropped {
                out.push((area.to_string(), entry.test, reason));
            }
        }
    }
    out
}

/// The golden files by name.
fn golden_files() -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(golden_dir())
        .expect("golden directory")
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            let name = path.file_stem().expect("stem").to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).expect("golden file");
            out.insert(name, serde_json::from_str(&text).expect("golden file is JSON"));
        }
    }
    out
}

/// The word after `marker` up to the first character that cannot be part of a name or id.
fn word_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let rest = text.split_once(marker)?.1;
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Package ids (`P1-09`) named in a text.
fn package_ids(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut out = BTreeSet::new();
    for i in 0..bytes.len().saturating_sub(4) {
        if bytes[i] == b'P'
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2] == b'-'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            out.insert(text[i..i + 5].to_string());
        }
    }
    out
}

#[test]
fn golden_files_are_still_what_v1_decides() {
    let script = golden_dir().join("golden.py");
    let output = Command::new(python_executable())
        .arg(&script)
        .arg("--check")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run golden.py");
    assert!(
        output.status.success(),
        "golden.py --check:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn golden_files_hold_named_cases_with_decisions() {
    let files = golden_files();
    assert_eq!(
        files.keys().map(String::as_str).collect::<Vec<_>>(),
        ["private_history_reference", "quote_guard", "session_links"]
    );
    let mut problems = Vec::new();
    for (name, doc) in &files {
        let consumer = doc["consumer"].as_str().unwrap_or("");
        if package_ids(consumer).len() != 1 || consumer.len() != 5 {
            problems.push(format!("{name}: `consumer` must be one package id"));
        }
        for covered in doc["covers"].as_array().into_iter().flatten() {
            if !covered.as_str().is_some_and(|c| c.starts_with("tests/")) {
                problems.push(format!("{name}: `covers` holds a non-test entry"));
            }
        }
        let groups = doc["groups"].as_array().cloned().unwrap_or_default();
        if groups.is_empty() {
            problems.push(format!("{name}: no groups"));
        }
        for group in groups {
            let function = group["function"].as_str().unwrap_or("");
            if !function.starts_with("swarmhub.") {
                problems.push(format!("{name}: `{function}` is not a v1 function"));
            }
            let cases = group["cases"].as_array().cloned().unwrap_or_default();
            if cases.len() < 8 {
                problems.push(format!("{name}: `{function}` has only {} cases", cases.len()));
            }
            let mut names = BTreeSet::new();
            for case in &cases {
                let label = case["name"].as_str().unwrap_or("");
                if label.is_empty() || !names.insert(label.to_string()) {
                    problems.push(format!(
                        "{name}: `{function}` has an unnamed or repeated case `{label}`"
                    ));
                }
                let expect = &case["expect"];
                let decided = expect.get("value").is_some() != expect.get("raises").is_some();
                if !decided {
                    problems.push(format!("{name}: `{label}` has no single decision"));
                }
            }
        }
    }
    assert!(problems.is_empty(), "golden files:\n{}", problems.join("\n"));
}

#[test]
fn every_golden_file_is_named_by_inventory_entries_and_back() {
    let files = golden_files();
    let reasons = reasons();
    let mut problems = Vec::new();
    for (area, test, reason) in &reasons {
        if !reason.starts_with("GOLDEN ") {
            continue;
        }
        let Some(name) = word_after(reason, "conformance/fixtures/golden/") else {
            problems.push(format!("{area}: `{test}` names no golden file"));
            continue;
        };
        let Some(doc) = files.get(name) else {
            problems.push(format!("{area}: `{test}` names the missing golden file `{name}`"));
            continue;
        };
        let consumer = doc["consumer"].as_str().unwrap_or("?");
        if !reason.contains(consumer) {
            problems.push(format!(
                "{area}: `{test}` must name the consumer `{consumer}` of `{name}`"
            ));
        }
        if !doc["covers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c.as_str() == Some(test.as_str()))
        {
            problems.push(format!("{area}: `{name}` does not list `{test}` under `covers`"));
        }
    }
    for (name, doc) in &files {
        let named_by: BTreeSet<&str> = reasons
            .iter()
            .filter(|(_, _, r)| r.starts_with("GOLDEN ") && word_after(r, "conformance/fixtures/golden/") == Some(name))
            .map(|(_, test, _)| test.as_str())
            .collect();
        if named_by.is_empty() {
            problems.push(format!("`{name}` is named by no inventory entry"));
        }
        // A test the file covers may instead be mapped to a scenario; one with a reason must carry the GOLDEN one.
        for covered in doc["covers"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let listed_elsewhere = reasons.iter().any(|(_, test, _)| test == covered);
            if listed_elsewhere && !named_by.contains(covered) {
                problems.push(format!(
                    "`{name}` covers `{covered}`, whose inventory reason does not name the file"
                ));
            }
        }
    }
    assert!(problems.is_empty(), "golden hand-offs:\n{}", problems.join("\n"));
}

#[test]
fn promised_follow_ups_name_something_that_exists() {
    let doc = follow_ups();
    let mut problems = Vec::new();
    let mut handed_off = 0;
    for (area, test, reason) in reasons() {
        if reason.starts_with("BLOCKED ") {
            match word_after(&reason, "BLOCKED D-") {
                Some(n) if !n.is_empty() && doc.contains(&format!("**D-{n},")) => {}
                _ => problems.push(format!(
                    "{area}: `{test}` is blocked on a change that FOLLOW_UPS.md does not define"
                )),
            }
            match word_after(&reason, "slice F-") {
                Some(n) if !n.is_empty() && doc.contains(&format!("(slice F-{n})")) => {}
                _ => problems.push(format!(
                    "{area}: `{test}` names no follow-up slice that FOLLOW_UPS.md defines"
                )),
            }
        } else if reason.starts_with("HAND-OFF ") {
            handed_off += 1;
            let named = package_ids(reason.split(':').next().unwrap_or(""));
            if named.is_empty() {
                problems.push(format!("{area}: `{test}` is handed off to no package"));
            }
            for package in named {
                if !doc.contains(&package) {
                    problems.push(format!(
                        "{area}: `{test}` is handed to {package}, which FOLLOW_UPS.md never mentions"
                    ));
                }
            }
        }
        // A reason must not claim a conversion that no inventory records.
        if reason.contains("converted with") {
            problems.push(format!("{area}: `{test}` claims a conversion elsewhere"));
        }
    }
    // The blocked entries shrink to none as the follow-up slices land; the hand-offs stay, so their count alone shows
    // that the inventories were read.
    assert!(handed_off >= 30, "only {handed_off} handed-off entries");
    assert!(problems.is_empty(), "follow-ups:\n{}", problems.join("\n"));
}
