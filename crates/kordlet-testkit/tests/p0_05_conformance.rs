//! The conformance scenarios.
//!
//! `scenarios_are_valid` always runs: every scenario of every area parses and validates, and every area's
//! inventory matches its scenarios. `conformance` runs the scenarios against a system under test only when
//! `KORDLET_CONFORMANCE_SUT` is set; `cargo xtask conformance --sut <s> --area <a>` sets it:
//!
//! * `KORDLET_CONFORMANCE_SUT`: `python` (the v1 oracle), `rust-controller` (the Rust controller with Python
//!   workers), `rust-worker` (v1's controller with Rust workers) or `rust` (both in Rust).
//! * `KORDLET_CONFORMANCE_AREA`: an area, or `all`.
//! * `KORDLET_CONFORMANCE_FILTER`: run only scenarios whose name contains this text.
//! * `KORDLET_CONFORMANCE_JOBS`: scenarios run at the same time (default 4).
//! * `KORDLET_CONFORMANCE_KEEP`: keep each scenario's working directory and print where it is.
//! * `KORDLET_CONFORMANCE_FLAGS`: the flags the Rust controller runs with; `[[flag-only]]` scenarios of the matrix
//!   run only when all of theirs are on.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kordlet_testkit::python_sut::PythonSut;
use kordlet_testkit::rust_controller_sut::{Matrix, RustControllerSut};
use kordlet_testkit::rust_worker_sut::RustWorkerSut;
use kordlet_testkit::scenario::{self, Inventory, RunEnv, ScenarioReport};
use kordlet_testkit::sut::Sut;

fn root() -> PathBuf {
    kordlet_testkit::pyfunc::repo_root()
}

fn conformance_dir() -> PathBuf {
    root().join("conformance")
}

#[test]
fn scenarios_are_valid() {
    let dir = conformance_dir();
    let mut problems = Vec::new();
    for area in scenario::areas(&dir) {
        let scenarios = match scenario::load_area(&dir, &area) {
            Ok(s) => s,
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        for s in &scenarios {
            problems.extend(scenario::validate(s));
        }
        let inventory_path = dir.join("inventory").join(format!("{area}.toml"));
        match std::fs::read_to_string(&inventory_path) {
            Err(_) => problems.push(format!(
                "area `{area}` has no inventory at {}",
                inventory_path.display()
            )),
            Ok(text) => match toml::from_str::<Inventory>(&text) {
                Err(e) => problems.push(format!("{}: {e}", inventory_path.display())),
                Ok(inv) => {
                    if inv.area != area {
                        problems.push(format!("{}: area must be `{area}`", inventory_path.display()));
                    }
                    problems.extend(scenario::check_inventory(&inv, &scenarios));
                }
            },
        }
    }
    assert!(problems.is_empty(), "invalid scenarios:\n{}", problems.join("\n"));
}

#[test]
fn conformance() {
    let Ok(sut_name) = std::env::var("KORDLET_CONFORMANCE_SUT") else {
        eprintln!("KORDLET_CONFORMANCE_SUT is not set; run `cargo xtask conformance --sut <s> --area <a>`");
        return;
    };
    let area = std::env::var("KORDLET_CONFORMANCE_AREA").unwrap_or_else(|_| "all".to_string());
    let filter = std::env::var("KORDLET_CONFORMANCE_FILTER").unwrap_or_default();
    let jobs: usize = std::env::var("KORDLET_CONFORMANCE_JOBS")
        .ok()
        .and_then(|j| j.parse().ok())
        .unwrap_or(4)
        .max(1);
    let dir = conformance_dir();
    let areas = if area == "all" {
        scenario::areas(&dir)
    } else {
        vec![area.clone()]
    };
    let mut scenarios = Vec::new();
    for a in &areas {
        match scenario::load_area(&dir, a) {
            Ok(list) => scenarios.extend(list.into_iter().filter(|s| s.name.contains(filter.as_str()))),
            Err(e) => panic!("{e}"),
        }
    }
    assert!(
        !scenarios.is_empty(),
        "no scenario matches area `{area}` and filter `{filter}`"
    );
    // A scenario whose v1 behaviour is itself the defect is not run against a system that differs on purpose
    // (`conformance/matrix.toml`).
    let matrix = Matrix::load(&root()).unwrap_or_else(|e| panic!("{e}"));
    let flagged = matrix.flagged_for(&sut_name);
    scenarios.retain(|s| match flagged.iter().find(|f| f.scenario == s.name) {
        Some(f) => {
            eprintln!(
                "skip {} (flagged difference, flag `{}`): {}",
                s.name,
                if f.flag.is_empty() { "none yet" } else { &f.flag },
                f.reason
            );
            false
        }
        None => true,
    });
    // With flags on (`cargo xtask conformance --flags`), a scenario whose v1 expectation a flag changes on purpose
    // is reported with the flag's behaviour instead of run against v1's expectation.
    let flags: Vec<String> = std::env::var("KORDLET_CONFORMANCE_FLAGS")
        .unwrap_or_default()
        .split(',')
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .collect();
    let changed = matrix.flag_differences_for(&flags);
    scenarios.retain(|s| match changed.iter().find(|d| d.scenario == s.name) {
        Some(d) => {
            eprintln!("skip {} (changed by flag `{}`): {}", s.name, d.flag, d.reason);
            false
        }
        None => true,
    });
    // A scenario of a behaviour that exists only behind flags runs on a Rust controller with them on, and nowhere else.
    let flag_only = matrix.flag_only_skipped(&sut_name, &flags);
    scenarios.retain(|s| match flag_only.iter().find(|f| f.scenario == s.name) {
        Some(f) => {
            eprintln!(
                "skip {} (needs flags `{}` on a Rust controller): {}",
                s.name,
                f.flags.join(","),
                f.reason
            );
            false
        }
        None => true,
    });
    // A drill runs part of every scenario on v1's controller (the start of a flip, the rest after a handback), which
    // has none of the behaviours a flag-only scenario shows, so a drill skips them all.
    let drill = std::env::var(kordlet_testkit::rust_controller_sut::DRILL_ENV)
        .ok()
        .filter(|d| !d.trim().is_empty());
    if let Some(drill) = drill {
        scenarios.retain(|s| match matrix.flag_only.iter().find(|f| f.scenario == s.name) {
            Some(f) => {
                eprintln!(
                    "skip {} (flag-only: the {drill} drill runs part of it on v1's controller): {}",
                    s.name, f.reason
                );
                false
            }
            None => true,
        });
    }
    let gaps = matrix.gaps_for(&sut_name);
    scenarios.retain(|s| match gaps.iter().find(|g| g.scenario == s.name) {
        Some(g) => {
            eprintln!("skip {} (open parity gap): {}", s.name, g.reason);
            false
        }
        None => true,
    });
    if scenarios.is_empty() {
        eprintln!("every scenario of area `{area}` is skipped for `{sut_name}`");
        return;
    }
    let env = RunEnv {
        repo_root: root(),
        fake_claude: Some(PathBuf::from(env!("CARGO_BIN_EXE_fake-claude"))),
        fake_codex: Some(PathBuf::from(env!("CARGO_BIN_EXE_fake-codex"))),
        keep: std::env::var_os("KORDLET_CONFORMANCE_KEEP").is_some(),
        work_root: None,
    };
    let make = |name: &str| -> Box<dyn Sut + Send> {
        match name {
            "python" => Box::new(PythonSut::new(&root())),
            "rust-controller" => Box::new(RustControllerSut::new(&root())),
            "rust-worker" => Box::new(RustWorkerSut::new(&root())),
            "rust" => Box::new(RustWorkerSut::with_rust_controller(&root())),
            other => panic!("system under test `{other}` is not built yet"),
        }
    };
    make(&sut_name); // fail fast on an unknown name
    // The Rust binaries are built before any scenario runs: a build inside the first scenarios ate into their
    // request time limits.
    if matches!(sut_name.as_str(), "rust-controller" | "rust") {
        kordlet_testkit::rust_controller_sut::prepare(&root()).expect("the controller builds");
    }
    if matches!(sut_name.as_str(), "rust-worker" | "rust") {
        kordlet_testkit::rust_worker_sut::prepare(&root()).expect("the worker builds");
    }
    let queue = Mutex::new(scenarios.iter().collect::<Vec<_>>());
    let reports: Mutex<Vec<ScenarioReport>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(scenarios.len()) {
            scope.spawn(|| {
                while let Some(s) = queue.lock().map(|mut q| q.pop()).ok().flatten() {
                    let mut sut = make(&sut_name);
                    let report = scenario::run_scenario(sut.as_mut(), s, &env);
                    print_report(&report);
                    if let Ok(mut r) = reports.lock() {
                        r.push(report);
                    }
                }
            });
        }
    });
    let reports = reports.into_inner().unwrap_or_default();
    let failed: Vec<&ScenarioReport> = reports.iter().filter(|r| !r.passed()).collect();
    eprintln!(
        "\nconformance --sut {sut_name} --area {area}: {} passed, {} failed",
        reports.len() - failed.len(),
        failed.len()
    );
    assert!(
        failed.is_empty(),
        "failed scenarios: {}",
        failed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    );
}

fn print_report(r: &ScenarioReport) {
    let mut text = format!(
        "{} {} ({:.1}s)",
        if r.passed() { "pass" } else { "FAIL" },
        r.name,
        r.elapsed.as_secs_f32()
    );
    for f in &r.failures {
        text.push_str(&format!("\n    {f}"));
    }
    if let Some(dir) = &r.workdir {
        text.push_str(&format!("\n    kept: {}", display(dir)));
    }
    eprintln!("{text}");
}

fn display(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
