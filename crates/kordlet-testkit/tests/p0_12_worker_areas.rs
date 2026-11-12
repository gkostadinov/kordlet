//! The seven worker-side oracle areas of P0-12 (`worker worktrees deps runtime release services hub_bridge`).
//!
//! The scenarios themselves are validated, and run against v1, by `p0_05_conformance`. These tests check what only
//! this package promises: that its inventories account for every test function of the v1 files it ports, name no
//! test that does not exist, and describe the capabilities the runner lacks from one closed list that the
//! orchestrator can grep for.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use kordlet_testkit::scenario::{self, Inventory};

const AREAS: &[&str] = &[
    "worker",
    "worktrees",
    "deps",
    "runtime",
    "release",
    "services",
    "hub_bridge",
];

/// The v1 test files of P0-12, as the build plan lists them.
const FILES: &[&str] = &[
    "test_worker",
    "test_worker_runtime",
    "test_worker_paths",
    "test_worker_profiles",
    "test_worker_modes",
    "test_worker_dependencies",
    "test_dependencies",
    "test_dependency_policy_integration",
    "test_job_worktree_retention",
    "test_history_worktrees",
    "test_source_sync",
    "test_managed_worker_projects",
    "test_runtime_preflight",
    "test_runtime_live",
    "test_release",
    "test_service_install",
    "test_windows_console",
    "test_worker_startup_lock",
    "test_hub",
    "test_worker_hub_locks",
    "test_app_projects",
];

/// The runner capabilities an inventory reason may name as `runner gap (<name>)`.
const GAPS: &[&str] = &[
    "cli step",
    "hostile controller",
    "worker state",
    "fixture remote",
    "fixture executables",
    "free space",
    "worker timers",
    "provider environment",
    "controller request log",
    "second code version",
    "restart worker",
    "fault injection",
];

fn root() -> PathBuf {
    kordlet_testkit::pyfunc::repo_root()
}

fn inventories() -> BTreeMap<String, Inventory> {
    AREAS
        .iter()
        .map(|area| {
            let path = root()
                .join("conformance")
                .join("inventory")
                .join(format!("{area}.toml"));
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            let inventory: Inventory =
                toml::from_str(&text).unwrap_or_else(|e| panic!("{}: not an inventory: {e}", path.display()));
            (area.to_string(), inventory)
        })
        .collect()
}

/// The names of the test functions a v1 test file defines.
fn defined_tests(file: &str) -> Vec<String> {
    let path = root().join("tests").join(format!("{file}.py"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    text.lines()
        .filter(|line| line.starts_with(char::is_whitespace))
        .filter_map(|line| line.trim_start().strip_prefix("def test_"))
        .filter_map(|rest| rest.split('(').next())
        .map(|name| format!("test_{name}"))
        .collect()
}

#[test]
fn every_v1_test_of_the_ported_files_is_inventoried_and_no_other_is_named() {
    let inventories = inventories();
    let listed: BTreeSet<&str> = inventories
        .values()
        .flat_map(|inv| inv.tests.iter().map(|t| t.test.as_str()))
        .collect();
    let mut problems = Vec::new();
    let mut defined_all = BTreeSet::new();
    for file in FILES {
        let defined = defined_tests(file);
        assert!(
            !defined.is_empty(),
            "{file}.py defines no test; the file list or the scan is wrong"
        );
        for name in defined {
            let key = format!("tests/{file}.py::{name}");
            if !listed.contains(key.as_str()) {
                problems.push(format!("{key} is in no inventory"));
            }
            defined_all.insert(key);
        }
    }
    for (area, inv) in &inventories {
        for entry in &inv.tests {
            let ported = FILES.iter().any(|f| entry.test.starts_with(&format!("tests/{f}.py::")));
            if ported && !defined_all.contains(&entry.test) {
                problems.push(format!("{area}: `{}` names a test that v1 does not define", entry.test));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_area_has_scenarios_and_each_one_covers_tests_that_exist() {
    let dir = root().join("conformance");
    let mut problems = Vec::new();
    for area in AREAS {
        let scenarios = scenario::load_area(&dir, area).unwrap_or_else(|e| panic!("{e}"));
        if scenarios.is_empty() {
            problems.push(format!("area `{area}` has no scenario"));
        }
        for s in &scenarios {
            for cover in &s.covers {
                let Some((file, function)) = cover.split_once("::") else {
                    problems.push(format!("{}: `{cover}` has no function", s.name));
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(root().join(file)) else {
                    problems.push(format!("{}: `{file}` does not exist", s.name));
                    continue;
                };
                let name = function.rsplit('.').next().unwrap_or(function);
                if !text.contains(&format!("def {name}(")) {
                    problems.push(format!("{}: `{cover}` names a function that does not exist", s.name));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn runner_gaps_in_inventory_reasons_come_from_one_closed_list() {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for (area, inv) in inventories() {
        for entry in &inv.tests {
            let Some(reason) = &entry.dropped else { continue };
            let mut rest = reason.as_str();
            while let Some(at) = rest.find("runner gap (") {
                let after = &rest[at + "runner gap (".len()..];
                let name = after.split(')').next().unwrap_or_default();
                if GAPS.contains(&name) {
                    seen.insert(name.to_string());
                } else {
                    problems.push(format!(
                        "{area}: `{}` names the unknown runner gap `{name}`",
                        entry.test
                    ));
                }
                rest = after;
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // Every gap on the list is used, so the list never keeps a capability nobody asked for.
    let unused: Vec<&&str> = GAPS.iter().filter(|g| !seen.contains(**g)).collect();
    assert!(
        unused.is_empty(),
        "runner gaps that no inventory entry names: {unused:?}"
    );
}

#[test]
fn behaviour_that_needs_a_real_windows_machine_says_so_in_its_inventory_reason() {
    let services = &inventories()["services"];
    let console: Vec<_> = services
        .tests
        .iter()
        .filter(|t| t.test.starts_with("tests/test_windows_console.py::"))
        .collect();
    assert_eq!(console.len(), 3, "the three console tests are inventoried");
    for entry in console {
        let reason = entry.dropped.as_deref().unwrap_or_default();
        assert!(
            reason.starts_with("needs-real-windows:"),
            "{} must be tagged for the real-Windows gate of P3-09",
            entry.test
        );
    }
}
