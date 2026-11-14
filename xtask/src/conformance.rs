//! `cargo xtask conformance --sut <s> --area <a>`: runs conformance scenarios against a system under test.
//!
//! This crate links no workspace crate, so the runner lives in `kordlet-testkit` and is reached as its integration
//! test `p0_05_conformance`, with the selection passed in the environment:
//!
//! ```text
//! cargo xtask conformance --sut python --area core [--filter <text>] [--jobs <n>] [--keep]
//! cargo xtask conformance --sut rust-controller --area pipeline --drill flip [--seed <n>] [--flags <a,b>]
//! cargo xtask conformance --sut rust --area leases --drill handback [--seed <n>]   # with Rust workers
//! cargo xtask conformance --in-scope        # what `cargo xtask ci` runs
//! cargo xtask conformance --pure <policy>   # the differential property tests of one policy
//! ```
//!
//! `--in-scope` runs every area that has scenarios against every system under test that is built: today the Python
//! oracle. `--pure <policy>` runs the tests named `differential_<policy>` in the workspace (the domain packages add
//! them).
//!
//! `--drill flip` starts each scenario on the Python controller and flips authority to the Rust controller at a step
//! boundary chosen from the seed; `--drill handback` starts on Rust and hands authority back to Python
//! (`kordlet_testkit::rust_controller_sut::Drill`). With `--sut rust-controller` the process workers are v1's Python
//! worker; with `--sut rust` they are the Rust worker, which keeps running across the move. Without `--seed` one is
//! drawn from the clock; it is printed, and a failed scenario's report names the command that replays it.

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::{cargo, repo_root, run_inherit};

/// The systems under test and whether each is built.
const SUTS: &[(&str, bool)] = &[
    ("python", true),
    ("rust-controller", true),
    ("rust-worker", true),
    ("rust", true),
];

/// The areas of build plan section 3.8.
pub const AREAS: &[&str] = &[
    "core",
    "leases",
    "pipeline",
    "recovery",
    "scheduler",
    "board",
    "publication",
    "ci",
    "destination",
    "environments",
    "brainstorm",
    "answers",
    "projects",
    "management",
    "auth",
    "http",
    "brain",
    "live",
    "hub_intake",
    "history",
    "portability",
    "worker",
    "worktrees",
    "deps",
    "runtime",
    "adapters",
    "evidence",
    "private_history",
    "release",
    "services",
    "hub_bridge",
];

const POLICIES: &[&str] = &["recovery", "publication", "eligibility", "destination"];

/// The drills, and the systems under test that have them.
const DRILLS: &[&str] = &["flip", "handback"];
/// `rust-controller` drills with Python workers, `rust` with Rust workers.
const DRILL_SUTS: &[&str] = &["rust-controller", "rust"];

/// An authority drill: which one and its seed.
#[derive(Debug, PartialEq)]
pub struct Drill {
    pub kind: String,
    /// `None` until [`run`] draws one from the clock.
    pub seed: Option<u64>,
}

/// What to run.
#[derive(Debug, PartialEq)]
pub enum Selection {
    Scenarios {
        sut: String,
        area: String,
        filter: Option<String>,
        jobs: Option<u32>,
        keep: bool,
        /// Flags turned on in the Rust controller under test (`all` for every flag).
        flags: Option<String>,
        /// Move authority between the controllers at a step boundary of every scenario.
        drill: Option<Drill>,
    },
    InScope,
    Pure(String),
}

/// Parses the arguments.
pub fn parse_args(args: &[String]) -> Result<Selection, String> {
    let mut sut = None;
    let mut area = None;
    let mut filter = None;
    let mut jobs = None;
    let mut keep = false;
    let mut flags = None;
    let mut in_scope = false;
    let mut pure = None;
    let mut drill = None;
    let mut seed = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--sut" => sut = Some(value("--sut")?),
            "--area" => area = Some(value("--area")?),
            "--filter" => filter = Some(value("--filter")?),
            "--jobs" => {
                jobs = Some(
                    value("--jobs")?
                        .parse::<u32>()
                        .map_err(|_| "--jobs needs a number".to_string())?,
                )
            }
            "--keep" => keep = true,
            "--flags" => flags = Some(value("--flags")?),
            "--in-scope" => in_scope = true,
            "--pure" => pure = Some(value("--pure")?),
            "--drill" => drill = Some(value("--drill")?),
            "--seed" => {
                seed = Some(
                    value("--seed")?
                        .parse::<u64>()
                        .map_err(|_| "--seed needs a non-negative number".to_string())?,
                )
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if (in_scope || pure.is_some()) && (drill.is_some() || seed.is_some()) {
        return Err("--drill and --seed go with --sut, not with --in-scope or --pure".to_string());
    }
    if in_scope {
        return Ok(Selection::InScope);
    }
    if let Some(policy) = pure {
        if !POLICIES.contains(&policy.as_str()) {
            return Err(format!("unknown policy `{policy}`; one of {}", POLICIES.join(", ")));
        }
        return Ok(Selection::Pure(policy));
    }
    let sut = sut.ok_or("--sut is required (python, rust-controller, rust-worker or rust)")?;
    match SUTS.iter().find(|(name, _)| *name == sut) {
        None => return Err(format!("unknown system under test `{sut}`")),
        Some((_, false)) => return Err(format!("system under test `{sut}` is not built yet")),
        Some(_) => {}
    }
    let area = area.unwrap_or_else(|| "all".to_string());
    if area != "all" && !AREAS.contains(&area.as_str()) {
        return Err(format!("unknown area `{area}`"));
    }
    let drill = match (drill, seed) {
        (None, None) => None,
        (None, Some(_)) => return Err("--seed needs --drill".to_string()),
        (Some(kind), seed) => {
            if !DRILLS.contains(&kind.as_str()) {
                return Err(format!("unknown drill `{kind}`; one of {}", DRILLS.join(", ")));
            }
            if !DRILL_SUTS.contains(&sut.as_str()) {
                return Err(format!(
                    "--drill runs with --sut {}; `{sut}` has no drill yet",
                    DRILL_SUTS.join(", ")
                ));
            }
            Some(Drill { kind, seed })
        }
    };
    Ok(Selection::Scenarios {
        sut,
        area,
        filter,
        jobs,
        keep,
        flags,
        drill,
    })
}

/// Runs the selection.
pub fn run(args: &[String]) -> ExitCode {
    let selection = match parse_args(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("conformance: {e}");
            return ExitCode::from(2);
        }
    };
    let root = match repo_root() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("conformance: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = match selection {
        Selection::InScope => in_scope(&root),
        Selection::Pure(policy) => pure(&root, &policy),
        Selection::Scenarios {
            sut,
            area,
            filter,
            jobs,
            keep,
            flags,
            drill,
        } => {
            let drill = drill.map(|d| Drill {
                seed: Some(d.seed.unwrap_or_else(clock_seed)),
                kind: d.kind,
            });
            let options = Options {
                filter: filter.as_deref(),
                jobs,
                keep,
                flags: flags.as_deref(),
                drill: drill.as_ref(),
            };
            scenarios(&root, &sut, &area, &options)
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("conformance: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The areas that have scenarios.
fn areas_with_scenarios(root: &Path) -> Vec<String> {
    AREAS
        .iter()
        .filter(|a| {
            std::fs::read_dir(root.join("conformance").join("scenarios").join(a))
                .map(|mut d| d.any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|x| x == "toml"))))
                .unwrap_or(false)
        })
        .map(|a| a.to_string())
        .collect()
}

fn in_scope(root: &Path) -> Result<(), String> {
    let areas = areas_with_scenarios(root);
    if areas.is_empty() {
        println!("conformance: no scenarios yet");
        return Ok(());
    }
    let matrix = matrix_areas(root);
    for (sut, built) in SUTS {
        if !built {
            continue;
        }
        for area in &areas {
            // `conformance/matrix.toml` lists the areas each system under test runs; without a listing it runs all.
            if matrix.get(*sut).is_some_and(|listed| !listed.iter().any(|a| a == area)) {
                continue;
            }
            scenarios(root, sut, area, &Options::default())?;
        }
    }
    Ok(())
}

/// The areas each system under test runs, from `conformance/matrix.toml` (empty when there is none).
fn matrix_areas(root: &Path) -> std::collections::BTreeMap<String, Vec<String>> {
    let text = std::fs::read_to_string(root.join("conformance").join("matrix.toml")).unwrap_or_default();
    let doc: toml::Table = toml::from_str(&text).unwrap_or_default();
    let mut out = std::collections::BTreeMap::new();
    if let Some(systems) = doc.get("systems").and_then(toml::Value::as_table) {
        for (name, entry) in systems {
            let areas = entry
                .get("areas")
                .and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            out.insert(name.clone(), areas);
        }
    }
    out
}

/// A seed from the clock, for a drill run without `--seed`.
fn clock_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// The options of one scenario run besides the system and the area.
#[derive(Debug, Default)]
struct Options<'a> {
    filter: Option<&'a str>,
    jobs: Option<u32>,
    keep: bool,
    flags: Option<&'a str>,
    drill: Option<&'a Drill>,
}

fn scenarios(root: &Path, sut: &str, area: &str, options: &Options<'_>) -> Result<(), String> {
    let Options {
        filter,
        jobs,
        keep,
        flags,
        drill,
    } = *options;
    let drill_text = drill
        .map(|d| format!(" --drill {} --seed {}", d.kind, d.seed.unwrap_or_default()))
        .unwrap_or_default();
    println!(
        "conformance: --sut {sut} --area {area} --flags {}{drill_text}",
        flags.unwrap_or("none")
    );
    let mut cmd = Command::new(cargo());
    cmd.args([
        "test",
        "--locked",
        "-p",
        "kordlet-testkit",
        "--test",
        "p0_05_conformance",
        "--",
        "conformance",
        "--exact",
        "--nocapture",
    ])
    .current_dir(root)
    .env("KORDLET_CONFORMANCE_SUT", sut)
    .env("KORDLET_CONFORMANCE_AREA", area)
    .env("KORDLET_REPO_ROOT", root);
    if let Some(f) = filter {
        cmd.env("KORDLET_CONFORMANCE_FILTER", f);
    }
    if let Some(j) = jobs {
        cmd.env("KORDLET_CONFORMANCE_JOBS", j.to_string());
    }
    if keep {
        cmd.env("KORDLET_CONFORMANCE_KEEP", "1");
    }
    if let Some(f) = flags {
        cmd.env("KORDLET_CONFORMANCE_FLAGS", f);
    }
    if let Some(d) = drill {
        cmd.env("KORDLET_CONFORMANCE_DRILL", &d.kind);
        if let Some(seed) = d.seed {
            cmd.env("KORDLET_CONFORMANCE_DRILL_SEED", seed.to_string());
        }
    }
    run_inherit(&mut cmd)
}

fn pure(root: &Path, policy: &str) -> Result<(), String> {
    run_inherit(
        Command::new(cargo())
            .args([
                "test",
                "--locked",
                "--workspace",
                "--",
                &format!("differential_{policy}"),
            ])
            .current_dir(root)
            .env("KORDLET_REPO_ROOT", root),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn arguments_select_scenarios_scope_or_policy() {
        assert_eq!(
            parse_args(&args(&["--sut", "python", "--area", "core", "--keep"])),
            Ok(Selection::Scenarios {
                sut: "python".into(),
                area: "core".into(),
                filter: None,
                jobs: None,
                keep: true,
                flags: None,
                drill: None,
            })
        );
        assert_eq!(parse_args(&args(&["--in-scope"])), Ok(Selection::InScope));
        assert_eq!(
            parse_args(&args(&["--pure", "recovery"])),
            Ok(Selection::Pure("recovery".into()))
        );
        assert!(parse_args(&args(&["--pure", "other"])).is_err());
        assert!(
            parse_args(&args(&["--sut", "other", "--area", "core"]))
                .unwrap_err()
                .contains("unknown system under test")
        );
        assert!(parse_args(&args(&["--sut", "python", "--area", "nowhere"])).is_err());
        assert!(parse_args(&args(&["--area", "core"])).is_err());
    }

    #[test]
    fn a_drill_takes_its_kind_and_seed_and_runs_with_python_or_rust_workers() {
        assert_eq!(
            parse_args(&args(&[
                "--sut",
                "rust-controller",
                "--area",
                "pipeline",
                "--drill",
                "flip",
                "--flags",
                "waits_stops",
            ])),
            Ok(Selection::Scenarios {
                sut: "rust-controller".into(),
                area: "pipeline".into(),
                filter: None,
                jobs: None,
                keep: false,
                flags: Some("waits_stops".into()),
                drill: Some(Drill {
                    kind: "flip".into(),
                    seed: None,
                }),
            })
        );
        let Ok(Selection::Scenarios { drill, .. }) = parse_args(&args(&[
            "--sut",
            "rust-controller",
            "--drill",
            "handback",
            "--seed",
            "42",
        ])) else {
            panic!("a handback drill with a seed parses");
        };
        assert_eq!(
            drill,
            Some(Drill {
                kind: "handback".into(),
                seed: Some(42),
            })
        );
        let error = |list: &[&str]| parse_args(&args(list)).unwrap_err();
        assert!(error(&["--sut", "rust-controller", "--drill", "sideways"]).contains("unknown drill"));
        assert!(error(&["--sut", "python", "--drill", "flip"]).contains("has no drill"));
        assert!(error(&["--sut", "rust-worker", "--drill", "handback"]).contains("has no drill"));
        let Ok(Selection::Scenarios { sut, drill, .. }) =
            parse_args(&args(&["--sut", "rust", "--drill", "handback", "--seed", "7"]))
        else {
            panic!("a handback drill with Rust workers parses");
        };
        assert_eq!(sut, "rust");
        assert_eq!(drill.map(|d| d.kind), Some("handback".to_string()));
        assert!(error(&["--sut", "rust-controller", "--seed", "1"]).contains("--seed needs --drill"));
        assert!(error(&["--sut", "rust-controller", "--drill", "flip", "--seed", "-1"]).contains("--seed"));
        assert!(error(&["--in-scope", "--drill", "flip"]).contains("--drill"));
        assert!(error(&["--sut", "rust-controller", "--drill"]).contains("needs a value"));
    }

    #[test]
    fn the_matrix_says_which_areas_each_system_runs() {
        let dir = crate::TempDir::new("conformance-matrix");
        dir.write(
            "conformance/matrix.toml",
            "schema = 1\n[systems.python]\nareas = [\"core\", \"leases\"]\n[systems.rust-controller]\nareas = [\"leases\"]\n",
        );
        let areas = matrix_areas(dir.path());
        assert_eq!(areas["python"], vec!["core".to_string(), "leases".to_string()]);
        assert_eq!(areas["rust-controller"], vec!["leases".to_string()]);
        assert!(matrix_areas(&dir.path().join("nowhere")).is_empty());
    }

    #[test]
    fn only_areas_with_scenario_files_are_in_scope() {
        let dir = crate::TempDir::new("conformance-scope");
        dir.write("conformance/scenarios/core/a.toml", "");
        dir.write("conformance/scenarios/leases/README.md", "");
        assert_eq!(areas_with_scenarios(dir.path()), vec!["core".to_string()]);
    }
}
