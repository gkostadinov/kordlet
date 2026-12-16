//! `cargo xtask conformance --sut <s> --area <a>`: runs conformance scenarios against a system under test.
//!
//! This crate links no workspace crate, so the runner lives in `kordlet-testkit` and is reached as its integration
//! test `p0_05_conformance`, with the selection passed in the environment:
//!
//! ```text
//! cargo xtask conformance --sut rust --area core [--filter <text>] [--jobs <n>] [--keep] [--flags <a,b>]
//! cargo xtask conformance --in-scope        # what `cargo xtask ci` runs
//! cargo xtask conformance --pure <policy>   # the differential tests of one policy
//! ```
//!
//! The system under test is `rust`: the Rust controller with Rust workers. `--in-scope` runs it on every area that
//! `conformance/matrix.toml` lists for it. `--pure <policy>` runs the tests named `differential_<policy>` in the
//! workspace (the domain packages add them; they replay v1's recorded decisions).

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::{cargo, repo_root, run_inherit};

/// The systems under test and whether each is built.
const SUTS: &[(&str, bool)] = &[("rust", true)];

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
            other => return Err(format!("unknown argument `{other}`")),
        }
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
    let sut = sut.ok_or("--sut is required (rust)")?;
    match SUTS.iter().find(|(name, _)| *name == sut) {
        None => return Err(format!("unknown system under test `{sut}`")),
        Some((_, false)) => return Err(format!("system under test `{sut}` is not built yet")),
        Some(_) => {}
    }
    let area = area.unwrap_or_else(|| "all".to_string());
    if area != "all" && !AREAS.contains(&area.as_str()) {
        return Err(format!("unknown area `{area}`"));
    }
    Ok(Selection::Scenarios {
        sut,
        area,
        filter,
        jobs,
        keep,
        flags,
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
        } => {
            let options = Options {
                filter: filter.as_deref(),
                jobs,
                keep,
                flags: flags.as_deref(),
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

/// The options of one scenario run besides the system and the area.
#[derive(Debug, Default)]
struct Options<'a> {
    filter: Option<&'a str>,
    jobs: Option<u32>,
    keep: bool,
    flags: Option<&'a str>,
}

fn scenarios(root: &Path, sut: &str, area: &str, options: &Options<'_>) -> Result<(), String> {
    let Options {
        filter,
        jobs,
        keep,
        flags,
    } = *options;
    println!(
        "conformance: --sut {sut} --area {area} --flags {}",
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
            parse_args(&args(&["--sut", "rust", "--area", "core", "--keep"])),
            Ok(Selection::Scenarios {
                sut: "rust".into(),
                area: "core".into(),
                filter: None,
                jobs: None,
                keep: true,
                flags: None,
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
        assert!(parse_args(&args(&["--sut", "rust", "--area", "nowhere"])).is_err());
        assert!(parse_args(&args(&["--area", "core"])).is_err());
    }

    // v1 left the repository with its controller and worker: the Rust system is the only one, and the authority
    // drills between v1's controller and the Rust one are gone with it.
    #[test]
    fn the_rust_system_is_the_only_one_and_there_are_no_drills() {
        assert_eq!(SUTS, &[("rust", true)]);
        let Ok(Selection::Scenarios { sut, flags, .. }) = parse_args(&args(&[
            "--sut",
            "rust",
            "--area",
            "pipeline",
            "--flags",
            "waits_stops",
        ])) else {
            panic!("a run of the Rust system with flags parses");
        };
        assert_eq!((sut.as_str(), flags.as_deref()), ("rust", Some("waits_stops")));
        let error = |list: &[&str]| parse_args(&args(list)).unwrap_err();
        for gone in ["python", "rust-controller", "rust-worker"] {
            assert!(
                error(&["--sut", gone, "--area", "core"]).contains("unknown system under test"),
                "{gone}"
            );
        }
        assert!(error(&["--sut", "rust", "--drill", "flip"]).contains("unknown argument `--drill`"));
        assert!(error(&["--sut", "rust", "--seed", "7"]).contains("unknown argument `--seed`"));
        assert!(error(&["--sut", "rust", "--flags"]).contains("needs a value"));
    }

    #[test]
    fn the_matrix_says_which_areas_each_system_runs() {
        let dir = crate::TempDir::new("conformance-matrix");
        dir.write(
            "conformance/matrix.toml",
            "schema = 1\n[systems.rust]\nareas = [\"core\", \"leases\"]\n[systems.other]\nareas = [\"leases\"]\n",
        );
        let areas = matrix_areas(dir.path());
        assert_eq!(areas["rust"], vec!["core".to_string(), "leases".to_string()]);
        assert_eq!(areas["other"], vec!["leases".to_string()]);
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
