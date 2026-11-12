//! `cargo xtask count-tests`: the number of Rust tests per crate may only rise.
//!
//! Each work package records what it added in its own fragment, `tests.d/<package id>.toml`, so two packages never
//! edit one file:
//!
//! ```toml
//! package = "P0-01"
//!
//! [added]
//! xtask = 24
//! kordlet-cli = 4
//! ```
//!
//! The sum over all fragments is the lowest test count a crate may have. The check counts the tests that
//! `cargo test -p <crate> -- --list` reports, unit, integration and documentation tests alike. Python tests are not
//! counted, so retiring the v1 tree never trips the ratchet.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitCode};

use crate::{cargo, cargo_metadata, repo_root, run_capture};

/// What one work package added, per crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub package: String,
    pub added: BTreeMap<String, u64>,
}

/// Runs the ratchet; `--print` prints the current counts in the shape of a fragment instead.
pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("count-tests: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Options {
    print: bool,
    cargo_args: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        print: false,
        cargo_args: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--print" => options.print = true,
            "--" => {
                options.cargo_args.extend(iter.by_ref().cloned());
                break;
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}` (usage: count-tests [--print] [-- <cargo args>])"
                ));
            }
        }
    }
    Ok(options)
}

fn run_inner(args: &[String]) -> Result<ExitCode, String> {
    let options = parse_args(args)?;
    let root = repo_root()?;
    let packages = workspace_packages(&root)?;
    let counts = count_workspace(&root, &packages, &options.cargo_args)?;
    if options.print {
        println!("[added]");
        for (name, count) in &counts {
            println!("{name} = {count}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let fragments = load_fragments(&root.join("tests.d"), &packages)?;
    let problems = check(&fragments, &counts);
    let total: u64 = counts.values().sum();
    if problems.is_empty() {
        println!(
            "count-tests: {total} tests in {} crates, none below its fragments",
            counts.len()
        );
        Ok(ExitCode::SUCCESS)
    } else {
        for problem in &problems {
            eprintln!("count-tests: {problem}");
        }
        Ok(ExitCode::FAILURE)
    }
}

/// The names of the workspace members.
fn workspace_packages(root: &Path) -> Result<Vec<String>, String> {
    let metadata = cargo_metadata(root)?;
    let mut names: Vec<String> = metadata["packages"]
        .as_array()
        .ok_or("`cargo metadata` listed no packages")?
        .iter()
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect();
    names.sort();
    Ok(names)
}

fn count_workspace(root: &Path, packages: &[String], extra: &[String]) -> Result<BTreeMap<String, u64>, String> {
    let mut counts = BTreeMap::new();
    for package in packages {
        let listing = run_capture(
            Command::new(cargo())
                .args(["test", "--package", package, "--locked"])
                .args(extra)
                .args(["--", "--list"])
                .current_dir(root),
        )?;
        counts.insert(package.clone(), parse_list_output(&listing));
    }
    Ok(counts)
}

/// Counts the tests in the output of `cargo test -- --list`: one `name: test` line each. Benchmarks are not tests.
pub fn parse_list_output(output: &str) -> u64 {
    output
        .lines()
        .filter(|line| line.trim_end().ends_with(": test"))
        .count() as u64
}

/// Reads and validates every fragment in `tests.d/`.
pub fn load_fragments(dir: &Path, packages: &[String]) -> Result<Vec<Fragment>, String> {
    let mut paths = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
    };
    for entry in entries {
        let path = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if name == ".gitkeep" {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            return Err(format!(
                "tests.d/{name}: only <package id>.toml fragments belong in tests.d/"
            ));
        }
        paths.push(path);
    }
    paths.sort();
    let mut fragments = Vec::new();
    for path in paths {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        fragments.push(parse_fragment(&stem, &text, packages).map_err(|e| format!("tests.d/{stem}.toml: {e}"))?);
    }
    Ok(fragments)
}

/// Parses one fragment. The file stem must equal the `package` key, and every crate must be a workspace member.
pub fn parse_fragment(stem: &str, text: &str, packages: &[String]) -> Result<Fragment, String> {
    let table: toml::Table = text.parse().map_err(|e| format!("not valid TOML: {e}"))?;
    for key in table.keys() {
        if key != "package" && key != "added" {
            return Err(format!("unknown key `{key}` (expected `package` and `[added]`)"));
        }
    }
    let package = table
        .get("package")
        .and_then(|v| v.as_str())
        .ok_or("missing `package = \"<id>\"`")?;
    if package != stem {
        return Err(format!("`package` is `{package}`, but the file is named for `{stem}`"));
    }
    let mut added = BTreeMap::new();
    let section = match table.get("added") {
        None => {
            return Ok(Fragment {
                package: package.to_string(),
                added,
            });
        }
        Some(value) => value.as_table().ok_or("`added` must be a table of crate = count")?,
    };
    for (name, value) in section {
        if !packages.iter().any(|p| p == name) {
            return Err(format!("`{name}` is not a workspace crate"));
        }
        let count = value
            .as_integer()
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| format!("`{name}` must be a count of zero or more"))?;
        added.insert(name.clone(), count);
    }
    Ok(Fragment {
        package: package.to_string(),
        added,
    })
}

/// Compares the counts with the sum of the fragments; one message per crate that is below its minimum.
pub fn check(fragments: &[Fragment], counts: &BTreeMap<String, u64>) -> Vec<String> {
    let mut required: BTreeMap<&str, (u64, Vec<String>)> = BTreeMap::new();
    for fragment in fragments {
        for (name, added) in &fragment.added {
            let entry = required.entry(name).or_default();
            entry.0 += added;
            entry.1.push(format!("{}: {added}", fragment.package));
        }
    }
    let mut problems = Vec::new();
    for (name, (need, from)) in required {
        let have = counts.get(name).copied().unwrap_or(0);
        if have < need {
            problems.push(format!(
                "{name} has {have} tests but the fragments in tests.d/ add up to {need} ({}); tests may only be added",
                from.join(", ")
            ));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn fragment(package: &str, added: &[(&str, u64)]) -> Fragment {
        Fragment {
            package: package.to_string(),
            added: added.iter().map(|(n, c)| (n.to_string(), *c)).collect(),
        }
    }

    fn counts(list: &[(&str, u64)]) -> BTreeMap<String, u64> {
        list.iter().map(|(n, c)| (n.to_string(), *c)).collect()
    }

    #[test]
    fn counts_tests_and_ignores_benchmarks_and_summaries() {
        let output = "tests::one: test\ntests::two: test\nfast: benchmark\n\n2 tests, 1 benchmarks\n";
        assert_eq!(parse_list_output(output), 2);
        assert_eq!(parse_list_output("\n0 tests, 0 benchmarks\n"), 0);
    }

    #[test]
    fn removing_a_test_below_a_fragments_count_fails() {
        let fragments = [fragment("P0-02", &[("kordlet-types", 5)])];
        let problems = check(&fragments, &counts(&[("kordlet-types", 4)]));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("kordlet-types has 4 tests"), "{problems:?}");
        assert!(problems[0].contains("P0-02: 5"), "{problems:?}");
    }

    #[test]
    fn a_count_at_or_above_the_fragments_passes() {
        let fragments = [fragment("P0-02", &[("kordlet-types", 5)])];
        assert!(check(&fragments, &counts(&[("kordlet-types", 5)])).is_empty());
        assert!(check(&fragments, &counts(&[("kordlet-types", 9)])).is_empty());
    }

    #[test]
    fn fragments_of_different_packages_add_up() {
        let fragments = [fragment("P0-01", &[("xtask", 3)]), fragment("P0-04", &[("xtask", 2)])];
        assert!(check(&fragments, &counts(&[("xtask", 5)])).is_empty());
        assert_eq!(check(&fragments, &counts(&[("xtask", 4)])).len(), 1);
    }

    #[test]
    fn a_crate_that_lost_all_its_tests_is_reported() {
        let fragments = [fragment("P0-01", &[("xtask", 1)])];
        assert_eq!(check(&fragments, &BTreeMap::new()).len(), 1);
    }

    #[test]
    fn a_fragment_must_be_named_for_its_package() {
        let packages = names(&["xtask"]);
        let error = parse_fragment("P0-02", "package = \"P0-01\"\n", &packages).unwrap_err();
        assert!(error.contains("named for"), "{error}");
        let ok = parse_fragment("P0-01", "package = \"P0-01\"\n[added]\nxtask = 2\n", &packages).unwrap();
        assert_eq!(ok.added["xtask"], 2);
    }

    #[test]
    fn a_fragment_may_only_name_workspace_crates_and_counts() {
        let packages = names(&["xtask"]);
        assert!(parse_fragment("P0-01", "package = \"P0-01\"\n[added]\nother = 1\n", &packages).is_err());
        assert!(parse_fragment("P0-01", "package = \"P0-01\"\n[added]\nxtask = -1\n", &packages).is_err());
        assert!(parse_fragment("P0-01", "package = \"P0-01\"\nextra = 1\n", &packages).is_err());
        assert!(parse_fragment("P0-01", "[added]\nxtask = 1\n", &packages).is_err());
    }

    #[test]
    fn two_packages_never_touch_the_same_fragment_file() {
        let dir = TempDir::new("tests-d");
        dir.write("tests.d/P0-01.toml", "package = \"P0-01\"\n[added]\nxtask = 1\n");
        dir.write("tests.d/P0-02.toml", "package = \"P0-02\"\n[added]\nxtask = 2\n");
        dir.write("tests.d/.gitkeep", "");
        let loaded = load_fragments(&dir.path().join("tests.d"), &names(&["xtask"])).unwrap();
        let packages: Vec<&str> = loaded.iter().map(|f| f.package.as_str()).collect();
        assert_eq!(packages, ["P0-01", "P0-02"]);
        // A second file claiming the same package is impossible: the package is the file name.
        dir.write("tests.d/shared.toml", "package = \"P0-01\"\n");
        assert!(load_fragments(&dir.path().join("tests.d"), &names(&["xtask"])).is_err());
    }

    #[test]
    fn only_fragments_belong_in_the_directory() {
        let dir = TempDir::new("tests-d-other");
        dir.write("tests.d/notes.txt", "x");
        assert!(load_fragments(&dir.path().join("tests.d"), &names(&["xtask"])).is_err());
    }

    #[test]
    fn a_missing_directory_means_no_fragments() {
        let dir = TempDir::new("tests-d-missing");
        assert!(
            load_fragments(&dir.path().join("tests.d"), &names(&["xtask"]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_fragments_of_this_repository_are_valid() {
        let root = repo_root().expect("the tests run inside the repository");
        let packages = workspace_packages(&root).expect("cargo metadata works in the repository");
        load_fragments(&root.join("tests.d"), &packages).expect("every fragment parses");
    }

    #[test]
    fn arguments_are_checked() {
        assert!(parse_args(&names(&["--print", "--", "--features", "x"])).unwrap().print);
        assert_eq!(
            parse_args(&names(&["--", "--features", "x"])).unwrap().cargo_args,
            ["--features", "x"]
        );
        assert!(parse_args(&names(&["--nope"])).is_err());
    }
}
