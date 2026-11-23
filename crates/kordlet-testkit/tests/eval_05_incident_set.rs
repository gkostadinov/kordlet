//! EVAL-05: the incident regression set (the learning gate's G4) is held by what it names.
//!
//! `conformance/incidents.toml` lists the seven incidents of `ARCHITECTURE.md` 7.3, each with what a correct outcome
//! is and how it is held: kit incidents are re-decided on every candidate's kit by the gate
//! (`kordlet_eval::decision::recovery::replay_incidents`); invariant incidents are controller, worker or scorer
//! behaviour no kit reaches, held by the build. This test is the incidents' scenario in the test kit: every Rust test
//! and conformance scenario an incident names exists (each scenario parses, validates and is in an area a system
//! under test runs), every kit case passes on the builtin kit, the set is a frozen surface, and how far the build holds
//! each incident is pinned here, so a change to it (an incident that becomes held, or one that is no longer) is a
//! deliberate edit of the set and of this test.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kordlet_eval::decision::recovery::{Checked, Held, IncidentSet, replay_incidents};
use kordlet_testkit::scenario;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The areas some system under test runs (`conformance/matrix.toml`).
fn matrix_areas() -> BTreeSet<String> {
    let text = std::fs::read_to_string(root().join("conformance/matrix.toml")).unwrap();
    let matrix: toml::Value = toml::from_str(&text).unwrap();
    matrix["systems"]
        .as_table()
        .unwrap()
        .values()
        .flat_map(|s| s["areas"].as_array().unwrap().iter())
        .map(|a| a.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn every_incident_is_held_by_what_it_names_and_the_set_is_frozen() {
    let set = IncidentSet::builtin().expect("the incident set parses");
    let file = std::fs::read_to_string(root().join("conformance/incidents.toml")).unwrap();
    assert_eq!(
        IncidentSet::parse(&file).unwrap(),
        set,
        "the build carries the file in the repository"
    );
    assert!(
        root().join("frozen.d/conformance__incidents.toml.sha256").is_file(),
        "the incident set is a frozen surface"
    );

    // How far the build holds each incident today, and how the gate checks it. Pinned: changing either is a
    // deliberate edit of the set. Every incident is held: a run that collects zero tests and a blocked final message
    // by the worker in parity mode, a silent sandbox denial and an unchanged base with flag `change_required`.
    let pinned: BTreeMap<&str, (Checked, Held)> = [
        ("zero-tests-collected", (Checked::Invariant, Held::Held)),
        ("blocked-final-message", (Checked::Invariant, Held::Held)),
        ("sandbox-denial-without-edits", (Checked::Invariant, Held::Held)),
        ("unchanged-base", (Checked::Invariant, Held::Held)),
        ("mocked-capture-labelled", (Checked::Invariant, Held::Held)),
        ("moved-destination-integrated", (Checked::Kit, Held::Held)),
        ("uncertain-deploy-not-replayed", (Checked::Kit, Held::Held)),
    ]
    .into_iter()
    .collect();
    let actual: BTreeMap<&str, (Checked, Held)> = set
        .incidents
        .iter()
        .map(|i| (i.id.as_str(), (i.checked, i.held)))
        .collect();
    assert_eq!(actual, pinned);

    // What holds the incidents the worker came to hold: each is named by the set (and, below, exists).
    let holding: [(&str, &[&str]); 4] = [
        (
            "zero-tests-collected",
            &[
                "a_test_run_that_collects_zero_tests_fails_the_stage_even_when_it_exits_0",
                "each_known_runners_summary_says_how_many_tests_it_collected",
                "an_implement_step_whose_trusted_check_collected_zero_tests_does_not_finish",
            ],
        ),
        (
            "blocked-final-message",
            &[
                "a_blocked_final_message_is_read_conservatively_and_by_kind",
                "an_implementation_whose_final_message_says_it_was_blocked_is_a_failure",
                "an_implementation_that_changed_its_tree_is_judged_by_test_and_review_not_its_final_message",
            ],
        ),
        (
            "sandbox-denial-without-edits",
            &[
                "an_implementation_whose_final_message_says_it_was_blocked_is_a_failure",
                "with_change_required_an_implementation_that_left_its_base_unchanged_is_a_failure",
            ],
        ),
        (
            "unchanged-base",
            &[
                "with_change_required_an_implementation_that_left_its_base_unchanged_is_a_failure",
                "change_required_rides_on_an_implement_claim_reply_only",
            ],
        ),
    ];
    for (id, tests) in holding {
        let incident = set.incidents.iter().find(|i| i.id == id).unwrap();
        for test in tests {
            assert!(
                incident.tests.iter().any(|t| t.ends_with(&format!("::{test}"))),
                "{id} does not name {test}"
            );
        }
    }
    for id in ["sandbox-denial-without-edits", "unchanged-base"] {
        let incident = set.incidents.iter().find(|i| i.id == id).unwrap();
        assert_eq!(
            incident.scenarios,
            ["worker/an-implementation-that-changed-nothing-is-not-tested-or-reviewed"],
            "{id}"
        );
    }

    let areas = matrix_areas();
    for incident in &set.incidents {
        let id = &incident.id;
        // An incident the build holds, even in part, names what holds it; one it does not hold names nothing.
        let named = incident.tests.len() + incident.scenarios.len();
        match incident.held {
            Held::NotHeld => assert_eq!(named, 0, "{id}: nothing holds it, so nothing is named"),
            Held::Held | Held::Partly => assert!(named > 0, "{id}: names no test or scenario"),
        }
        for test in &incident.tests {
            let (path, name) = test.split_once("::").unwrap_or_else(|| panic!("{id}: {test}"));
            let text = std::fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("{id}: {path}: {e}"));
            assert!(text.contains(&format!("fn {name}(")), "{id}: {path} has no test {name}");
        }
        for named in &incident.scenarios {
            let (area, name) = named.split_once('/').unwrap_or_else(|| panic!("{id}: {named}"));
            let path = root()
                .join("conformance/scenarios")
                .join(area)
                .join(format!("{name}.toml"));
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{id}: {named}: {e}"));
            let s = scenario::parse(&text, &path).unwrap();
            assert_eq!(scenario::validate(&s), Vec::<String>::new(), "{id}: {named}");
            assert!(areas.contains(area), "{id}: no system under test runs area {area}");
        }
    }

    // Every kit case passes on the builtin kit: the incumbent never fails G4.
    let report = replay_incidents(&set, None);
    assert!(report.passed(), "{:?}", report.failed);
    let kit_cases: usize = set
        .incidents
        .iter()
        .filter(|i| i.checked == Checked::Kit)
        .map(|i| i.cases.len())
        .sum();
    assert_eq!(report.cases, kit_cases);
}
