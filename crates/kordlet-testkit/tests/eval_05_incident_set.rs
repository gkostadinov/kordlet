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
    // deliberate edit of the set.
    let pinned: BTreeMap<&str, (Checked, Held)> = [
        ("zero-tests-collected", (Checked::Invariant, Held::Partly)),
        ("blocked-final-message", (Checked::Invariant, Held::NotHeld)),
        ("sandbox-denial-without-edits", (Checked::Invariant, Held::Partly)),
        ("unchanged-base", (Checked::Invariant, Held::Partly)),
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
