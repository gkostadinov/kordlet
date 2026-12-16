//! The seven worker-side oracle areas of P0-12 (`worker worktrees deps runtime release services hub_bridge`).
//!
//! The scenarios themselves are validated, and run against v1, by `p0_05_conformance`. These tests check what only
//! this package promises: that its inventories account for every test function of the v1 files it ports, name no
//! test that does not exist, describe the capabilities the runner lacks from one closed list that the orchestrator
//! can grep for, hand every test that belongs to another package's flow over by name, and plant canaries where
//! worker or provider output reaches the API.
//!
//! Work packages may touch only their own paths, so this package could not extend the P0-05 runner. Each gap below
//! is the exact extension P0-05's runner needs; the tests an inventory marks with the gap are what it would unlock.
//! The gaps are listed in the order a runner-extension package should land them (the order is checked), and the
//! `cli step` gap, which the real-Windows gate of P3-09 depends on, carries the closed list of its operations.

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

/// The runner capabilities an inventory reason may name as `runner gap (<name>)`, each with the extension the P0-05
/// runner needs to close it. The order is the backlog of a runner-extension package: each gap is the one that makes the
/// most tests of the inventories portable once the gaps before it are closed (ties: the gap more tests name, then its
/// name), and `the_runner_gap_backlog_is_in_the_order_that_unlocks_the_most_tests` recomputes it. P3-09 needs `cli step`
/// whatever its place, because its `needs-real-windows` scenarios cannot be written without it.
const GAPS: &[(&str, &str)] = &[
    (
        "fixture executables",
        "fixture files with a mode and symlinks, and a per-worker directory of scripted programs on the worker's search \
         path (fake `node`, `npm`, `corepack`, `pnpm`, `gh`), each logging its argv, environment and working directory; \
         it also lets the six managed-project scenarios that now point `github_cli` at the fake-claude binary use a fake \
         `gh` of their own",
    ),
    (
        "cli step",
        "`[[step]] cli = { op, args, stdin }` with the operations of `CLI_OPS`, which the system under test maps to its own \
         command line or library call (`Sut::cli(op, args) -> { exit_code, stdout, stderr, json }`), the outcome saved for \
         `[[expect]]` pointers; a scenario `tags` field (closed set: `needs-real-windows`, `slow`) and a `--tag` filter on \
         `cargo xtask conformance` so P3-09 can run the `needs-real-windows` scenarios on the real machine. Files: \
         `crates/kordlet-testkit/src/{scenario,sut,rust_worker_sut}.rs`, `xtask/src/conformance.rs` and \
         `conformance/SCHEMA.md`",
    ),
    (
        "fixture remote",
        "`remote_url` on `[[fixture.repos]]`: the origin identifies as a canonical github.com repository while an \
         `insteadOf` rule in the runner-owned git configuration of the worker and controller fetches from the local bare \
         origin offline",
    ),
    (
        "hostile controller",
        "a scriptable controller double (`[[controller_script]]`, like `[[router_script]]`) that a process worker connects \
         to instead of the real controller, serving chosen claims, bundles, manifests, malformed bodies, dropped \
         connections and error statuses, and able to cancel at an exact instant",
    ),
    (
        "worker state",
        "`[[fixture.worker_files]]`: files with modes written into a process worker's private state, worktree and \
         managed-source directories before it starts (the worker must still create those directories private itself)",
    ),
    (
        "restart worker",
        "`restart_worker = \"<id>\"` stops a process worker gracefully (so its stop handling runs) and starts it again on \
         the same configuration and private state, and `stop_worker` stops it while it waits for its startup lock",
    ),
    (
        "provider environment",
        "the fake CLIs log the environment they were started with (names, and values masked unless the scenario lists the \
         variable) and a provider turn can `expect_env` and `forbid_env`",
    ),
    (
        "second code version",
        "the runner can start the controller from a second copy of the source tree (`[fixture.release]` with a changed \
         file), so the controller publishes a release that differs from the one its workers run",
    ),
    (
        "worker timers",
        "the worker's own sweeps and timers follow the shared test clock, or `[[step]] sweep = \"<worker>\"` runs them now: \
         retention every ten minutes, disk pressure every minute and managed-project sync every thirty seconds, and for the \
         Rust worker also the step timeout and the startup-lock grace (v1 reads monotonic time for those two, so the Python \
         shim cannot move them). Then the three real-time scenarios (two step timeouts of 30 s and the startup grace of 5 s) \
         advance the clock instead of sleeping and lose their `slow` tag",
    ),
    (
        "fault injection",
        "a fault step in the shim's HTTP relay (`fail_next = { path, when }`) that drops one chosen request or response, \
         and worker-side faults (a timeout, a full disk) triggered through a control file",
    ),
    (
        "free space",
        "a control file, like the clock file, that the worker's free-disk reading follows (honoured by the Python shim \
         and by the Rust worker)",
    ),
    (
        "controller request log",
        "the shim records the path, method and caller role of every request, and `[[expect]] requests = { path, count }` \
         reads that log",
    ),
    (
        "controller state",
        "a step that edits the controller's stored settings between a stop and a restart (`edit_state = { setting, remove }` \
         through the shim's database access)",
    ),
];

/// The operations of the `cli step` gap: what each one passes to the system under test and what it returns as `json`,
/// with the v1 call the Python oracle maps it to. An inventory reason that names the gap says which operations the
/// scenario needs (`op `service.plan``), and every operation here is needed by at least one entry.
const CLI_OPS: &[(&str, &str)] = &[
    (
        "service.plan",
        "args = the arguments of `scripts.install_service.build_plan` (`kind name source config python platform home uid \
         username`); json = the plan without its two byte strings, plus `content_text` and `runner_text`, the launchd \
         property list parsed as `plist` and the Windows task XML parsed as `task`; an argument the planner refuses is \
         `exit_code` 1 with the exception class as `error`",
    ),
    (
        "service.systemd_arg",
        "args = { value }; json = { quoted } (`scripts.install_service.systemd_arg`)",
    ),
    (
        "service.tunnel",
        "args = the tunnel configuration; json = { command }, or the refusal as `error` (`tunnel_command`)",
    ),
    (
        "service.apply",
        "args = a plan's arguments, `remove`, and a recording service manager (`manager = { fail_on = <n> }` refuses the \
         n-th command); runs `apply` in a temporary home; json = { commands, receipt, modes, files, error }",
    ),
    (
        "service.dry_run",
        "args = the installer's command line without `--install` or `--remove`, run as a subprocess with every \
         service-manager call refused; json = the printed plan, `exit_code` and the listing of the working directory \
         afterwards",
    ),
    (
        "service.runner",
        "args = a plan's arguments and `mode` (`compile`, `closed_descriptors` or `reload_after_75`); the generated runner \
         is written and started as the mode says; json = { exit_code, log_text, marker_text }",
    ),
    (
        "release.install",
        "args = a bundle (`published`, `tampered`, `escaping_path` or `broken_import`) and an install directory holding an \
         old module and local state; json = { previous, version, files, kept, error } (`swarmhub.release.install`)",
    ),
    (
        "release.prune",
        "args = previous installs with modification times and a stale update directory beside an install directory; \
         json = { remaining } (`swarmhub.release.prune`)",
    ),
    (
        "deps.install",
        "args = a checkout and the manifest edits between installs; json = { runs } counting the real installer runs of \
         each call (`swarmhub.dependencies.prepare` with a recording runner)",
    ),
    (
        "worker.config",
        "args = a worker configuration file with relative paths; json = { worktree_dir, state_dir } as loaded \
         (`swarmhub.config.load`)",
    ),
];

/// Tests of P0-12 files whose behaviour belongs to a flow another work package builds. The inventory reason starts
/// with `handoff <package>:` and says what to assert there; the orchestrator adds each one to that package.
const HANDOFFS: &[(&str, &str)] = &[
    (
        "P0-11",
        "tests/test_worker.py::test_a_change_that_still_applies_to_a_moved_destination_needs_no_agent",
    ),
    (
        "P0-11",
        "tests/test_worker.py::test_a_destination_that_already_has_part_of_the_change_is_not_called_identical",
    ),
    (
        "P0-11",
        "tests/test_worker.py::test_a_change_that_conflicts_with_the_moved_destination_gets_an_agent",
    ),
    (
        "P0-13",
        "tests/test_worker_runtime.py::test_review_transport_reason_is_preserved_and_invalid_evidence_stays_integrity",
    ),
    (
        "P0-13",
        "tests/test_worker_profiles.py::test_reviewer_receives_validated_images_for_exact_source_without_checkout_changes",
    ),
    (
        "P0-13",
        "tests/test_worker_profiles.py::test_evidence_answer_uses_owner_model_and_effort_with_same_strict_stage",
    ),
    (
        "P0-13",
        "tests/test_worker_modes.py::test_evidence_ignores_normal_mode_even_invalid_but_keeps_strict_tool_free_flags",
    ),
    (
        "P0-13",
        "tests/test_app_projects.py::test_codex_app_server_thread_joins_the_existing_project",
    ),
];

/// The tests, in any inventory, that need a real Windows machine; P3-09 runs their scenarios there or checks the
/// behaviour by hand, as each reason says. Every inventory is scanned for the `needs-real-windows:` prefix, so a test
/// tagged anywhere is in the set the gate receives.
const NEEDS_REAL_WINDOWS: &[&str] = &[
    "tests/test_dependencies.py::test_windows_npm_uses_installed_node_cli_without_cmd_shell",
    "tests/test_runtime_preflight.py::test_windows_npm_cmd_resolves_to_selected_node_and_fixed_js_without_shell",
    "tests/test_runtime_preflight.py::test_absolute_manager_command_cannot_silently_replace_a_different_cli",
    "tests/test_service_install.py::test_windows_task_uses_interactive_least_privilege_and_quoted_argv",
    "tests/test_service_install.py::test_windows_identity_uses_actual_sid_instead_of_ssh_workgroup_environment",
    "tests/test_service_install.py::test_runner_keeps_log_descriptor_and_replaces_missing_windows_streams",
    "tests/test_windows_console.py::test_every_process_spawn_hides_its_console",
    "tests/test_windows_console.py::test_shared_runner_combines_process_group_and_no_window",
    "tests/test_windows_console.py::test_python_children_start_with_the_console_interpreter",
];

/// Areas that must plant a canary in a scenario, because worker or provider output reaches the API there.
const CANARY_AREAS: &[&str] = &["worker", "worktrees", "deps", "runtime", "release", "hub_bridge"];

fn root() -> PathBuf {
    kordlet_testkit::repo_root()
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

/// The names of the test functions a v1 test file defines (from the recording of v1's definitions).
fn defined_tests(file: &str) -> Vec<String> {
    let text = kordlet_testkit::recorded::v1_source(&format!("tests/{file}.py"))
        .unwrap_or_else(|| panic!("tests/{file}.py is not a recorded v1 file"));
    text.lines()
        .filter(|line| line.starts_with(char::is_whitespace))
        .filter_map(|line| line.trim_start().strip_prefix("def test_"))
        .filter_map(|rest| rest.split('(').next())
        .map(|name| format!("test_{name}"))
        .collect()
}

/// The runner gaps a reason names, as `runner gap (<name>)`, in order of appearance.
fn gaps_named(reason: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = reason;
    while let Some(at) = rest.find("runner gap (") {
        let after = &rest[at + "runner gap (".len()..];
        found.push(after.split(')').next().unwrap_or_default());
        rest = after;
    }
    found
}

/// The `cli step` operations a reason names, written `; op `<name>`` or `; ops `<name>`, `<name>``.
fn ops_named(reason: &str) -> Vec<&str> {
    let Some(at) = ["; ops `", "; op `"]
        .iter()
        .find_map(|marker| reason.find(marker).map(|at| at + marker.len() - 1))
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut rest = &reason[at..];
    while let Some(after) = rest.strip_prefix('`') {
        let Some(end) = after.find('`') else { break };
        found.push(&after[..end]);
        rest = after[end + 1..].strip_prefix(", ").unwrap_or_default();
    }
    found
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
                let Some(text) = kordlet_testkit::recorded::v1_source(file) else {
                    problems.push(format!("{}: `{file}` is not a recorded v1 file", s.name));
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
            for name in gaps_named(reason) {
                if GAPS.iter().any(|(gap, _)| *gap == name) {
                    seen.insert(name.to_string());
                } else {
                    problems.push(format!(
                        "{area}: `{}` names the unknown runner gap `{name}`",
                        entry.test
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // Every gap on the list is used, so the list never keeps a capability nobody asked for.
    let unused: Vec<&str> = GAPS
        .iter()
        .map(|(gap, _)| *gap)
        .filter(|gap| !seen.contains(*gap))
        .collect();
    assert!(
        unused.is_empty(),
        "runner gaps that no inventory entry names: {unused:?}"
    );
}

#[test]
fn the_runner_gap_backlog_is_in_the_order_that_unlocks_the_most_tests() {
    // A dropped test waits for every gap its reason names. Land the gaps one by one, each time the one that makes the
    // most waiting tests portable (ties: the gap more tests name, then the name), and the order is the backlog.
    let all = inventories();
    let waiting: Vec<BTreeSet<&str>> = all
        .values()
        .flat_map(|inv| inv.tests.iter())
        .filter_map(|t| t.dropped.as_deref())
        .map(|reason| gaps_named(reason).into_iter().collect::<BTreeSet<_>>())
        .filter(|gaps| !gaps.is_empty())
        .collect();
    let named_by = |gap: &str| waiting.iter().filter(|gaps| gaps.contains(gap)).count();
    let mut closed: BTreeSet<&str> = BTreeSet::new();
    let mut remaining: Vec<&str> = GAPS.iter().map(|(gap, _)| *gap).collect();
    let mut order = Vec::new();
    while !remaining.is_empty() {
        let unlocked = |gap: &str| {
            waiting
                .iter()
                .filter(|gaps| gaps.contains(gap) && gaps.iter().all(|g| *g == gap || closed.contains(g)))
                .count()
        };
        let best = remaining
            .iter()
            .copied()
            .max_by(|a, b| {
                (unlocked(a), named_by(a))
                    .cmp(&(unlocked(b), named_by(b)))
                    .then_with(|| b.cmp(a))
            })
            .expect("a gap remains");
        let line = format!("{best} ({} tests when its turn comes)", unlocked(best));
        closed.insert(best);
        remaining.retain(|gap| *gap != best);
        order.push((best, line));
    }
    let expected: Vec<&str> = order.iter().map(|(gap, _)| *gap).collect();
    let listed: Vec<&str> = GAPS.iter().map(|(gap, _)| *gap).collect();
    assert_eq!(
        listed,
        expected,
        "list GAPS in this order:\n{}",
        order
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn every_cli_step_entry_names_the_operations_it_needs_and_every_operation_is_needed() {
    let known: BTreeSet<&str> = CLI_OPS.iter().map(|(op, _)| *op).collect();
    let mut used = BTreeSet::new();
    let mut problems = Vec::new();
    for (area, inv) in inventories() {
        for entry in &inv.tests {
            let Some(reason) = entry.dropped.as_deref() else {
                continue;
            };
            if !gaps_named(reason).contains(&"cli step") {
                continue;
            }
            let ops = ops_named(reason);
            if ops.is_empty() {
                problems.push(format!(
                    "{area}: `{}` names the cli step gap but no operation",
                    entry.test
                ));
            }
            for op in ops {
                if known.contains(op) {
                    used.insert(op.to_string());
                } else {
                    problems.push(format!("{area}: `{}` names the unknown operation `{op}`", entry.test));
                }
            }
        }
    }
    for op in known.iter().filter(|op| !used.contains(**op)) {
        problems.push(format!("operation `{op}` is needed by no inventory entry"));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn behaviour_that_needs_a_real_windows_machine_says_so_in_its_inventory_reason() {
    // Every inventory is scanned, so a test tagged outside the services area is in the set P3-09 receives too.
    let all = inventories();
    let mut tagged = BTreeSet::new();
    let mut problems = Vec::new();
    for (area, inv) in &all {
        for entry in &inv.tests {
            let reason = entry.dropped.as_deref().unwrap_or_default();
            if reason.starts_with("needs-real-windows:") {
                tagged.insert(entry.test.as_str());
            } else if entry.scenarios.is_empty()
                && (entry.test.to_lowercase().contains("windows") || reason.to_lowercase().contains("windows"))
            {
                problems.push(format!(
                    "{area}: `{}` is about Windows and has no scenario, so its reason has to start with `needs-real-windows:`",
                    entry.test
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let expected: BTreeSet<&str> = NEEDS_REAL_WINDOWS.iter().copied().collect();
    assert_eq!(
        tagged, expected,
        "the tests tagged for the real-Windows gate of P3-09 changed"
    );
    let console = all["services"]
        .tests
        .iter()
        .filter(|t| t.test.starts_with("tests/test_windows_console.py::"))
        .count();
    assert_eq!(console, 3, "the three console tests are inventoried");
}

#[test]
fn every_service_definition_test_says_what_its_scenario_will_assert() {
    // The runner has no CLI step yet, so these behaviours have no scenario. Each entry carries the assertions a scenario
    // will make once the step exists, so that porting them is mechanical and nothing is rediscovered from v1.
    let services = &inventories()["services"];
    let mut problems = Vec::new();
    for entry in services
        .tests
        .iter()
        .filter(|t| t.test.starts_with("tests/test_service_install.py::"))
    {
        let reason = entry.dropped.as_deref().unwrap_or_default();
        let sid_only = entry
            .test
            .ends_with("test_windows_identity_uses_actual_sid_instead_of_ssh_workgroup_environment");
        if sid_only {
            continue;
        }
        if !reason.contains("runner gap (cli step)") || !reason.contains("port as:") {
            problems.push(format!(
                "{}: name the cli step gap and what the scenario will assert (`port as:`)",
                entry.test
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn handoffs_name_their_package_and_are_exactly_the_listed_tests() {
    let mut found = BTreeSet::new();
    let mut problems = Vec::new();
    for (area, inv) in inventories() {
        for entry in &inv.tests {
            let Some(reason) = entry.dropped.as_deref().and_then(|r| r.strip_prefix("handoff ")) else {
                continue;
            };
            let package = reason.split(':').next().unwrap_or_default();
            if !reason.contains("To assert:") && !reason.contains("fixture remote") {
                problems.push(format!(
                    "{area}: `{}` hands off without saying what to assert",
                    entry.test
                ));
            }
            found.insert((package.to_string(), entry.test.clone()));
        }
    }
    let listed: BTreeSet<(String, String)> = HANDOFFS
        .iter()
        .map(|(package, test)| (package.to_string(), test.to_string()))
        .collect();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert_eq!(found, listed, "the handoff list and the inventories disagree");
}

#[test]
fn no_test_is_dropped_on_the_assumption_that_another_package_covers_it() {
    let all = inventories();
    let mut problems = Vec::new();
    for (area, inv) in &all {
        for entry in &inv.tests {
            let Some(reason) = &entry.dropped else { continue };
            if reason.contains("owns that flow") || reason.contains("owns this flow") {
                problems.push(format!(
                    "{area}: `{}` is left to a package that is not named by a handoff",
                    entry.test
                ));
            }
            // "converted in area X" is a claim about X's inventory in this package, and X must back it.
            if let Some(rest) = reason.strip_prefix("converted in area `") {
                let other = rest.split('`').next().unwrap_or_default();
                let covered = all.get(other).is_some_and(|inv| {
                    inv.tests
                        .iter()
                        .any(|t| t.test == entry.test && !t.scenarios.is_empty())
                });
                if !covered {
                    problems.push(format!(
                        "{area}: `{}` says it is converted in area `{other}`, whose inventory does not cover it",
                        entry.test
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn two_inventories_never_disagree_about_one_test() {
    // Area `core` (P0-05) also lists tests of test_worker.py. When one inventory covers a test and another drops it
    // for a runner gap, the dropping reason has to name the covering area so the count of gaps stays honest.
    let mut all = inventories();
    let core_path = root().join("conformance").join("inventory").join("core.toml");
    let core: Inventory =
        toml::from_str(&std::fs::read_to_string(&core_path).expect("core inventory")).expect("core inventory parses");
    all.insert("core".to_string(), core);
    let mut by_test: BTreeMap<&str, Vec<(&str, &scenario::InventoryEntry)>> = BTreeMap::new();
    for (area, inv) in &all {
        for entry in &inv.tests {
            by_test
                .entry(entry.test.as_str())
                .or_default()
                .push((area.as_str(), entry));
        }
    }
    let mut problems = Vec::new();
    for (test, entries) in by_test {
        for (area, entry) in &entries {
            let Some(reason) = &entry.dropped else { continue };
            if !reason.starts_with("runner gap (") {
                continue;
            }
            for (other, covering) in &entries {
                if !covering.scenarios.is_empty() && !reason.contains(&format!("area `{other}`")) {
                    problems.push(format!(
                        "`{test}`: area `{area}` drops it for a runner gap but area `{other}` covers it with {:?}; \
                         say why the gap still holds",
                        covering.scenarios
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn areas_where_worker_or_provider_output_reaches_the_api_plant_a_canary() {
    let dir = root().join("conformance");
    let mut problems = Vec::new();
    for area in CANARY_AREAS {
        let scenarios = scenario::load_area(&dir, area).unwrap_or_else(|e| panic!("{e}"));
        if !scenarios.iter().any(|s| !s.forbidden_strings.is_empty()) {
            problems.push(format!("area `{area}` has no scenario with forbidden strings"));
        }
        for s in &scenarios {
            for canary in &s.forbidden_strings {
                if canary.len() < 8 {
                    problems.push(format!("{}: canary `{canary}` is too short to be unique", s.name));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
