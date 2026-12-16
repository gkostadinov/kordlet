//! The scenarios of work package P0-10 (leases, pipeline, recovery, scheduler) are complete and consistent.
//!
//! These checks read only files of the repository: the scenario files, the inventories and the recorded definitions of
//! the v1 test files the package ports (`conformance/fixtures/recorded/v1_definitions.jsonl`). They do not start a
//! system under test; `cargo xtask conformance --sut rust --area <area>` runs the scenarios.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use kordlet_testkit::scenario::{self, Inventory};

/// The areas this package fills.
const AREAS: [&str; 4] = ["leases", "pipeline", "recovery", "scheduler"];

/// The v1 test files this package ports.
const FILES: [&str; 14] = [
    "test_controller",
    "test_failover",
    "test_restart_reconciliation",
    "test_retry",
    "test_operator_repair",
    "test_recovery",
    "test_controller_recovery",
    "test_recovery_wait",
    "test_recovery_end_to_end",
    "test_failure_causes",
    "test_scheduler_fallback",
    "test_dispatch_preflight",
    "test_routing",
    "test_plan_transport",
];

fn root() -> PathBuf {
    kordlet_testkit::repo_root()
}

fn inventory(area: &str) -> Inventory {
    let path = root()
        .join("conformance")
        .join("inventory")
        .join(format!("{area}.toml"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The names of the test functions of a v1 test file, in source order (from the recording of v1's definitions).
fn test_functions(file: &str) -> Vec<String> {
    let text = kordlet_testkit::recorded::v1_source(&format!("tests/{file}.py"))
        .unwrap_or_else(|| panic!("tests/{file}.py is not a recorded v1 file"));
    text.lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("def ")?;
            let name = rest.split('(').next()?;
            name.starts_with("test_").then(|| name.to_string())
        })
        .collect()
}

/// Every area that has an inventory, with the tests it lists.
fn all_inventories() -> BTreeMap<String, Inventory> {
    let dir = root().join("conformance").join("inventory");
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(&dir)
        .expect("the inventory directory exists")
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "toml") {
            let text = std::fs::read_to_string(&path).expect("readable inventory");
            let inv: Inventory = toml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            out.insert(inv.area.clone(), inv);
        }
    }
    out
}

#[test]
fn every_test_of_the_ported_files_appears_in_an_inventory() {
    let inventories = all_inventories();
    let listed: BTreeSet<&str> = inventories
        .values()
        .flat_map(|inv| inv.tests.iter().map(|t| t.test.as_str()))
        .collect();
    let mut missing = Vec::new();
    let mut total = 0;
    for file in FILES {
        for name in test_functions(file) {
            total += 1;
            let id = format!("tests/{file}.py::{name}");
            if !listed.contains(id.as_str()) {
                missing.push(id);
            }
        }
    }
    assert!(
        total >= 150,
        "the ported files hold {total} tests; the scan found too few"
    );
    assert!(
        missing.is_empty(),
        "tests without an inventory entry:\n{}",
        missing.join("\n")
    );
}

#[test]
fn tests_that_core_defers_to_these_areas_are_inventoried_there() {
    let inventories = all_inventories();
    let core = inventories.get("core").expect("the core inventory exists");
    let mut problems = Vec::new();
    for entry in &core.tests {
        let Some(reason) = &entry.dropped else { continue };
        for area in AREAS {
            if reason.contains(&format!("`{area}`")) {
                let there = inventories
                    .get(area)
                    .is_some_and(|inv| inv.tests.iter().any(|t| t.test == entry.test));
                if !there {
                    problems.push(format!(
                        "{} is deferred to `{area}` but not inventoried there",
                        entry.test
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn a_dropped_test_gives_a_reason_in_a_sentence() {
    let mut problems = Vec::new();
    for area in AREAS {
        for entry in inventory(area).tests {
            if let Some(reason) = entry.dropped
                && (reason.trim().len() < 40 || !reason.trim_end().ends_with('.'))
            {
                problems.push(format!(
                    "{area}: `{}` needs a reason that is a full sentence",
                    entry.test
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_areas_hold_valid_scenarios_that_cover_what_their_inventories_say() {
    let dir = root().join("conformance");
    for area in AREAS {
        let scenarios = scenario::load_area(&dir, area).unwrap_or_else(|e| panic!("{e}"));
        assert!(!scenarios.is_empty(), "area `{area}` has no scenario");
        let problems: Vec<String> = scenarios
            .iter()
            .flat_map(scenario::validate)
            .chain(scenario::check_inventory(&inventory(area), &scenarios))
            .collect();
        assert!(problems.is_empty(), "area `{area}`:\n{}", problems.join("\n"));
        let inv = inventory(area);
        assert_eq!(inv.area, area);
        let used: BTreeSet<&str> = inv
            .tests
            .iter()
            .flat_map(|t| t.scenarios.iter().map(String::as_str))
            .collect();
        let unlisted: Vec<&str> = scenarios
            .iter()
            .map(|s| s.name.as_str())
            .filter(|n| !used.contains(n))
            .collect();
        // A scenario may draw only on v1 functions that no test exercises directly, but then it names them.
        for name in unlisted {
            let s = scenarios.iter().find(|s| s.name == name).expect("listed");
            assert!(
                s.covers.iter().all(|c| c.starts_with("swarmhub/")),
                "scenario `{name}` covers v1 tests that no inventory entry of `{area}` maps to it"
            );
        }
    }
}

#[test]
fn the_pinned_v1_defaults_each_have_a_scenario() {
    let dir = root().join("conformance");
    let names = |area: &str| -> BTreeSet<String> {
        scenario::load_area(&dir, area)
            .unwrap_or_else(|e| panic!("{e}"))
            .into_iter()
            .map(|s| s.name)
            .collect()
    };
    let pinned = [
        // 90 s lease and its renewal, 45 s freshness, at most 3 attempts per stage.
        ("leases", "a-lease-lasts-ninety-seconds-and-each-heartbeat-renews-it"),
        (
            "leases",
            "a-worker-counts-as-online-for-forty-five-seconds-after-its-last-contact",
        ),
        (
            "leases",
            "a-step-gets-two-attempts-by-default-and-never-more-than-three",
        ),
        // Timeout doubling to 14,400 s, 8 infrastructure retries.
        (
            "recovery",
            "a-step-that-keeps-running-out-of-time-doubles-its-time-up-to-four-hours",
        ),
        ("recovery", "automatic-infrastructure-retries-stop-after-eight"),
        // 6 repairs with ceiling 10, 3 owner repairs per origin.
        ("recovery", "review-findings-get-six-repair-rounds-by-default"),
        ("recovery", "no-repair-limit-goes-past-ten-rounds"),
        ("pipeline", "each-failed-source-gets-three-owner-repairs-and-no-more"),
        // The external scorer: a choice, a low-confidence answer, a timeout, a failed re-validation, and what each claim
        // returns.
        (
            "scheduler",
            "a-typed-choice-is-normalized-and-traced-in-the-route-event",
        ),
        (
            "scheduler",
            "a-low-confidence-or-late-router-answer-leaves-the-choice-to-the-deterministic-rule",
        ),
        (
            "scheduler",
            "a-malformed-or-failed-router-answer-never-routes-and-falls-back-deterministically",
        ),
        (
            "scheduler",
            "a-routed-worker-that-went-offline-during-the-router-call-is-not-leased",
        ),
    ];
    let mut missing = Vec::new();
    for (area, name) in pinned {
        if !names(area).contains(name) {
            missing.push(format!("{area}/{name}"));
        }
    }
    assert!(missing.is_empty(), "pinned defaults without a scenario: {missing:?}");
}
