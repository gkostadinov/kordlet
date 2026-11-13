//! `cargo xtask ci`: every check a change must pass, cheapest first, stopping at the first failure.
//!
//! The steps are: format; the boundary check; the frozen-surface check; public readiness (the v1 script, then the
//! scanner on the tree and on the commits of the branch); the generated-file drift check; clippy with warnings denied
//! for the host and, through zig, for `x86_64-pc-windows-gnu` and `x86_64-unknown-linux-musl`; `cargo deny`; the
//! tests; the test-count ratchet; and the conformance scenarios and simulator seeds that are in scope. The upgrade
//! drill, the differential property tests and the simulator seeds are ordinary tests, so the `test` step runs them.
//!
//! `--only <step>` and `--skip <step>` select steps by name (both repeat); `--list` prints the names.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use crate::{cargo, frozen, repo_root, run_capture, run_inherit};

/// One check.
struct Step {
    name: &'static str,
    what: &'static str,
    run: fn(&Path) -> Result<(), String>,
}

/// The steps in the order they run.
const STEPS: &[Step] = &[
    Step {
        name: "fmt",
        what: "formatting",
        run: step_fmt,
    },
    Step {
        name: "boundaries",
        what: "crate edges, purity, sockets, SQLite, unsafe and grants",
        run: step_boundaries,
    },
    Step {
        name: "frozen",
        what: "frozen safety surfaces",
        run: step_frozen,
    },
    Step {
        name: "public-ready",
        what: "no private names or paths, in the tree and in the commits",
        run: step_public_ready,
    },
    Step {
        name: "gen",
        what: "generated files have not drifted",
        run: step_gen,
    },
    Step {
        name: "clippy",
        what: "clippy, warnings denied, for the host",
        run: step_clippy,
    },
    Step {
        name: "clippy-windows",
        what: "clippy for x86_64-pc-windows-gnu through zig",
        run: step_clippy_windows,
    },
    Step {
        name: "clippy-musl",
        what: "clippy for x86_64-unknown-linux-musl through zig",
        run: step_clippy_musl,
    },
    Step {
        name: "deny",
        what: "advisories, licences, bans and sources",
        run: step_deny,
    },
    Step {
        name: "test",
        what: "tests of the whole workspace",
        run: step_test,
    },
    Step {
        name: "count-tests",
        what: "the number of tests only rises",
        run: step_count_tests,
    },
    Step {
        name: "conformance",
        what: "conformance scenarios and simulator seeds in scope",
        run: step_conformance,
    },
];

/// A target that is linted through zig: the Rust triple and the matching zig target.
struct Cross {
    triple: &'static str,
    zig_target: &'static str,
}

const WINDOWS_GNU: Cross = Cross {
    triple: "x86_64-pc-windows-gnu",
    zig_target: "x86_64-windows-gnu",
};
const LINUX_MUSL: Cross = Cross {
    triple: "x86_64-unknown-linux-musl",
    zig_target: "x86_64-linux-musl",
};

/// Runs the steps.
pub fn run(args: &[String]) -> ExitCode {
    let selection = match parse_args(args) {
        Ok(Selection::List) => {
            for step in STEPS {
                println!("{:<16} {}", step.name, step.what);
            }
            return ExitCode::SUCCESS;
        }
        Ok(Selection::Run(steps)) => steps,
        Err(error) => {
            eprintln!("ci: {error}");
            return ExitCode::from(2);
        }
    };
    let full_run = selection.len() == STEPS.len();
    let root = match repo_root() {
        Ok(root) => root,
        Err(error) => {
            eprintln!("ci: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut timings = Vec::new();
    for step in selection {
        println!("\n==> {}: {}", step.name, step.what);
        let started = Instant::now();
        let result = (step.run)(&root);
        timings.push((step.name, started.elapsed().as_secs_f32()));
        if let Err(error) = result {
            eprintln!("\nci: step `{}` failed: {error}", step.name);
            summary(&timings);
            return ExitCode::FAILURE;
        }
    }
    summary(&timings);
    println!("ci: green");
    if full_run && let Err(e) = stamp(&root) {
        eprintln!("ci: green, but the pass could not be recorded: {e}");
    }
    ExitCode::SUCCESS
}

/// The directory of pass stamps: one empty file per commit whose full run was green on a clean checkout.
fn stamps(cargo_target: &Path) -> PathBuf {
    cargo_target.join("ci-passed")
}

/// Records that the full run passed on HEAD, when the checkout is clean (so the run tested exactly that commit).
fn stamp(root: &Path) -> Result<(), String> {
    let clean = run_capture(Command::new("git").args(["status", "--porcelain"]).current_dir(root))?;
    if !clean.trim().is_empty() {
        return Ok(());
    }
    let commit = run_capture(Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root))?;
    let dir = stamps(&crate::dist::cargo_target_dir(root));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(commit.trim()), b"").map_err(|e| e.to_string())
}

/// Whether a full `cargo xtask ci` run passed on `commit` on a clean checkout of this machine.
pub fn passed(cargo_target: &Path, commit: &str) -> bool {
    !commit.is_empty() && commit.bytes().all(|b| b.is_ascii_hexdigit()) && stamps(cargo_target).join(commit).is_file()
}

fn summary(timings: &[(&str, f32)]) {
    println!("\nci: steps run");
    for (name, seconds) in timings {
        println!("    {name:<16} {seconds:>7.1}s");
    }
}

enum Selection {
    List,
    Run(Vec<&'static Step>),
}

fn parse_args(args: &[String]) -> Result<Selection, String> {
    let mut only: Vec<String> = Vec::new();
    let mut skip: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--list" => return Ok(Selection::List),
            "--only" => only.push(iter.next().ok_or("--only needs a step name")?.clone()),
            "--skip" => skip.push(iter.next().ok_or("--skip needs a step name")?.clone()),
            other => {
                return Err(format!(
                    "unknown argument `{other}` (usage: ci [--only <step>]... [--skip <step>]... | --list)"
                ));
            }
        }
    }
    for name in only.iter().chain(&skip) {
        if !STEPS.iter().any(|s| s.name == name) {
            let known: Vec<&str> = STEPS.iter().map(|s| s.name).collect();
            return Err(format!("unknown step `{name}` (steps: {})", known.join(", ")));
        }
    }
    Ok(Selection::Run(
        STEPS
            .iter()
            .filter(|s| only.is_empty() || only.iter().any(|o| o == s.name))
            .filter(|s| !skip.iter().any(|k| k == s.name))
            .collect(),
    ))
}

// ------------------------------------------------------------------------------------------------------ steps

/// Runs another subcommand of this binary, so its exit code and output stay its own.
fn this(root: &Path, args: &[&str]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
    run_inherit(Command::new(exe).args(args).current_dir(root))
}

fn step_fmt(root: &Path) -> Result<(), String> {
    run_inherit(
        Command::new(cargo())
            .args(["fmt", "--all", "--check"])
            .current_dir(root),
    )
}

fn step_boundaries(root: &Path) -> Result<(), String> {
    this(root, &["check-boundaries"])
}

fn step_frozen(root: &Path) -> Result<(), String> {
    this(root, &["frozen", "--check"])
}

fn step_public_ready(root: &Path) -> Result<(), String> {
    // The v1 script stays in force until the v1 tree is retired.
    let script = root.join("scripts").join("check_public_ready.py");
    if script.is_file() {
        let python = ["python3", "python"]
            .into_iter()
            .find(|p| {
                Command::new(p)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .ok_or("python3 is needed for scripts/check_public_ready.py")?;
        run_inherit(Command::new(python).arg(&script).current_dir(root))?;
    }
    this(root, &["public-ready"])?;
    let base = frozen::resolve_base(root, None)?;
    this(root, &["public-ready", "--history", &format!("{base}..HEAD")])
}

fn step_gen(root: &Path) -> Result<(), String> {
    this(root, &["gen", "--check"])
}

fn step_clippy(root: &Path) -> Result<(), String> {
    run_inherit(
        Command::new(cargo())
            .args([
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ])
            .current_dir(root),
    )
}

fn step_clippy_windows(root: &Path) -> Result<(), String> {
    clippy_through_zig(root, &WINDOWS_GNU)
}

fn step_clippy_musl(root: &Path) -> Result<(), String> {
    clippy_through_zig(root, &LINUX_MUSL)
}

fn step_deny(root: &Path) -> Result<(), String> {
    run_inherit(
        Command::new(cargo())
            .args(["deny", "--locked", "check"])
            .current_dir(root),
    )
}

fn step_test(root: &Path) -> Result<(), String> {
    run_inherit(
        Command::new(cargo())
            .args(["test", "--workspace", "--locked"])
            .current_dir(root),
    )
}

fn step_count_tests(root: &Path) -> Result<(), String> {
    this(root, &["count-tests"])
}

fn step_conformance(root: &Path) -> Result<(), String> {
    this(root, &["conformance", "--in-scope"])
}

// ------------------------------------------------------------------------------------------- clippy through zig

/// The environment name that the `cc` crate reads for a target: the triple with underscores.
pub fn cc_env_name(tool: &str, triple: &str) -> String {
    format!("{tool}_{}", triple.replace('-', "_"))
}

/// The wrapper script that runs one zig tool for a target. `cargo-zigbuild zig` translates the arguments that the
/// `cc` crate adds (such as `--target=<triple>`) into what zig accepts.
pub fn wrapper_script(tool: &str, zig_target: Option<&str>) -> String {
    // Compilers get a target and the flags that the zigbuild wrappers use; the archiver takes no flags of its own.
    let flags = match zig_target {
        Some(target) => format!(" -g -fno-sanitize=all -target {target}"),
        None => String::new(),
    };
    format!("#!/bin/sh\nexec cargo-zigbuild zig {tool} --{flags} \"$@\"\n")
}

/// Writes the compiler, C++ compiler and archiver wrappers for a target and returns the environment that points the
/// build scripts of dependencies (SQLite, ring) at them.
fn write_wrappers(dir: &Path, cross: &Cross) -> Result<Vec<(String, PathBuf)>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let scripts = [
        (
            "CC",
            format!("cc-{}.sh", cross.triple),
            wrapper_script("cc", Some(cross.zig_target)),
        ),
        (
            "CXX",
            format!("cxx-{}.sh", cross.triple),
            wrapper_script("c++", Some(cross.zig_target)),
        ),
        ("AR", format!("ar-{}.sh", cross.triple), wrapper_script("ar", None)),
    ];
    let mut env = Vec::new();
    for (tool, file, text) in scripts {
        let path = dir.join(&file);
        std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        make_executable(&path)?;
        env.push((cc_env_name(tool, cross.triple), path));
    }
    Ok(env)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("cannot make {} executable: {e}", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn target_dir(root: &Path) -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => root.join("target"),
    }
}

fn clippy_through_zig(root: &Path, cross: &Cross) -> Result<(), String> {
    if !cfg!(unix) {
        println!(
            "    skipped: the zig wrappers need a POSIX shell; this host lints its own target in the `clippy` step"
        );
        return Ok(());
    }
    for (tool, hint) in [
        ("zig", "brew install zig"),
        ("cargo-zigbuild", "cargo install --locked cargo-zigbuild"),
    ] {
        let version_flag = if tool == "zig" { "version" } else { "--version" };
        if run_capture(Command::new(tool).arg(version_flag)).is_err() {
            return Err(format!(
                "`{tool}` is needed to lint {} (try `{hint}`), or skip this step with --skip",
                cross.triple
            ));
        }
    }
    let libdir = run_capture(Command::new("rustc").args(["--print", "target-libdir", "--target", cross.triple]))?;
    if !Path::new(libdir.trim()).is_dir() {
        return Err(format!(
            "the target {0} is not installed (try `rustup target add {0}`)",
            cross.triple
        ));
    }
    let wrappers = write_wrappers(&target_dir(root).join("xtask-zig"), cross)?;
    let mut command = Command::new(cargo());
    command
        .args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--locked",
            "--target",
            cross.triple,
            "--",
            "-D",
            "warnings",
        ])
        .current_dir(root);
    for (name, path) in &wrappers {
        command.env(name, path);
    }
    run_inherit(&mut command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn names(selection: Selection) -> Vec<&'static str> {
        match selection {
            Selection::Run(steps) => steps.iter().map(|s| s.name).collect(),
            Selection::List => Vec::new(),
        }
    }

    fn position(name: &str) -> usize {
        STEPS
            .iter()
            .position(|s| s.name == name)
            .unwrap_or_else(|| panic!("no step {name}"))
    }

    #[test]
    fn step_names_are_unique() {
        let mut seen: Vec<&str> = STEPS.iter().map(|s| s.name).collect();
        seen.sort();
        let count = seen.len();
        seen.dedup();
        assert_eq!(seen.len(), count);
    }

    #[test]
    fn the_cheap_checks_run_before_the_expensive_ones() {
        assert!(position("fmt") < position("boundaries"));
        assert!(position("boundaries") < position("clippy"));
        assert!(position("frozen") < position("clippy"));
        assert!(position("public-ready") < position("clippy"));
        assert!(position("clippy") < position("test"));
        assert!(position("test") < position("count-tests"));
    }

    #[test]
    fn every_check_the_trusted_command_names_is_a_step() {
        for name in [
            "fmt",
            "boundaries",
            "frozen",
            "public-ready",
            "gen",
            "clippy",
            "clippy-windows",
            "clippy-musl",
            "deny",
            "test",
            "count-tests",
            "conformance",
        ] {
            assert!(STEPS.iter().any(|s| s.name == name), "missing step {name}");
        }
    }

    #[test]
    fn all_steps_run_by_default() {
        let all = names(parse_args(&[]).unwrap());
        assert_eq!(all.len(), STEPS.len());
    }

    #[test]
    fn steps_can_be_selected_and_skipped() {
        let only = names(parse_args(&args(&["--only", "test", "--only", "fmt"])).unwrap());
        assert_eq!(only, ["fmt", "test"]);
        let skipped = names(parse_args(&args(&["--skip", "clippy-windows", "--skip", "clippy-musl"])).unwrap());
        assert_eq!(skipped.len(), STEPS.len() - 2);
        assert!(!skipped.contains(&"clippy-musl"));
    }

    #[test]
    fn unknown_steps_and_arguments_are_refused() {
        assert!(parse_args(&args(&["--only", "nope"])).is_err());
        assert!(parse_args(&args(&["--skip"])).is_err());
        assert!(parse_args(&args(&["--wat"])).is_err());
    }

    #[test]
    fn the_cc_crate_reads_the_triple_with_underscores() {
        assert_eq!(cc_env_name("CC", "x86_64-pc-windows-gnu"), "CC_x86_64_pc_windows_gnu");
        assert_eq!(
            cc_env_name("AR", "x86_64-unknown-linux-musl"),
            "AR_x86_64_unknown_linux_musl"
        );
    }

    #[test]
    fn wrappers_name_the_zig_target() {
        let cc = wrapper_script("cc", Some("x86_64-windows-gnu"));
        assert!(cc.starts_with("#!/bin/sh\n"));
        assert!(cc.contains("zig cc -- "));
        assert!(cc.contains("-target x86_64-windows-gnu"));
        assert!(cc.ends_with("\"$@\"\n"));
        // The archiver must not receive compiler flags.
        let ar = wrapper_script("ar", None);
        assert!(
            !ar.contains("-target") && !ar.contains("-g ") && !ar.contains("sanitize"),
            "{ar}"
        );
        assert!(ar.contains("zig ar -- \"$@\""), "{ar}");
    }

    #[test]
    fn wrappers_are_written_and_the_environment_points_at_them() {
        let dir = TempDir::new("ci-zig");
        let env = write_wrappers(dir.path(), &LINUX_MUSL).unwrap();
        let names: Vec<&str> = env.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "CC_x86_64_unknown_linux_musl",
                "CXX_x86_64_unknown_linux_musl",
                "AR_x86_64_unknown_linux_musl"
            ]
        );
        for (_, path) in &env {
            assert!(path.is_file(), "{}", path.display());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(path).unwrap().permissions().mode();
                assert_ne!(mode & 0o100, 0, "{} is not executable", path.display());
            }
        }
    }

    #[test]
    fn the_two_cross_targets_are_the_ones_the_plan_names() {
        assert_eq!(WINDOWS_GNU.triple, "x86_64-pc-windows-gnu");
        assert_eq!(LINUX_MUSL.triple, "x86_64-unknown-linux-musl");
    }
}
