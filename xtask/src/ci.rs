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

/// The workspace's tests, every test target run even after one fails (`--no-fail-fast`), so a failure names all the
/// failed tests at once. Then each failed target's failed tests run again alone, in the same workspace build (one
/// thread, exact names): when every one of them passes in the binary that failed it, the failures were the full run's
/// (a test that fails beside the others and passes alone) and the step passes, naming them; otherwise it fails, naming
/// them. A run cargo did not end as a test failure (a build error, a kill), a target that stopped before printing its
/// result (a crash), a doc test and a failure the output does not account for fail without a rerun.
fn step_test(root: &Path) -> Result<(), String> {
    let mut full = Command::new(cargo());
    full.args(["test", "--workspace", "--locked", "--no-fail-fast"])
        .current_dir(root);
    let (code, log) = run_tests(&mut full)?;
    if code == Some(0) {
        return Ok(());
    }
    let verdict = recheck(&log, code, |target, kind| {
        let mut alone = Command::new(cargo());
        alone
            .args(["test", "--workspace", "--locked"])
            .args(kind)
            .args(["--", "--exact", "--test-threads=1", "--"])
            .args(&target.tests)
            .current_dir(root);
        run_tests(&mut alone)
    })?;
    match verdict {
        Recheck::Flaky(names) => {
            println!(
                "\nci: flaky: {} failed in the full run and passed when run again alone: {}",
                plural(names.len(), "test"),
                listing(&names)
            );
            Ok(())
        }
        Recheck::Failed(message) => Err(message),
    }
}

/// What the rerun of a failed `cargo test` found.
#[derive(Debug, PartialEq, Eq)]
enum Recheck {
    /// Every failed test passed when run again alone: these names.
    Flaky(Vec<String>),
    /// The step fails with this message.
    Failed(String),
}

/// cargo's exit code when tests failed.
const TESTS_FAILED: i32 = 101;

/// The target kind of cargo's rerun selector, without its package (`--lib`, `--bin x`, `--test x`), which a rerun over
/// the whole workspace selects; `None` for a doc test or a selector of another shape.
fn target_kind(selector: &[String]) -> Option<Vec<String>> {
    let mut kind = Vec::new();
    let mut words = selector.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-p" | "--package" => {
                words.next()?;
            }
            "--lib" => kind.push(word.clone()),
            "--bin" | "--test" | "--example" | "--bench" => {
                kind.push(word.clone());
                kind.push(words.next()?.clone());
            }
            _ => return None,
        }
    }
    (!kind.is_empty()).then_some(kind)
}

/// Decides a failed full run from its exit `code` and `log`, running each failed target's failed tests again with
/// `rerun` (given the target and its kind).
fn recheck(
    log: &TestLog,
    code: Option<i32>,
    mut rerun: impl FnMut(&FailedTarget, &[String]) -> Result<(Option<i32>, TestLog), String>,
) -> Result<Recheck, String> {
    let named: Vec<String> = log.failed.iter().flat_map(|t| t.tests.iter().cloned()).collect();
    let also = if named.is_empty() {
        String::new()
    } else {
        format!("; failed tests: {}", listing(&named))
    };
    if log.failed.is_empty() {
        return Ok(Recheck::Failed(
            "`cargo test` failed before any test target reported a failure (see the output above)".to_string(),
        ));
    }
    if code != Some(TESTS_FAILED) || log.reported != Some(log.failed.len()) {
        let ended = code.map_or("without an exit code".to_string(), |c| format!("with exit code {c}"));
        let counted = log.reported.map_or("no count of failed targets".to_string(), |n| {
            format!("{n} failed targets")
        });
        return Ok(Recheck::Failed(format!(
            "`cargo test` ended {ended} and reported {counted}, but its output named {}{also}",
            plural(log.failed.len(), "failed target")
        )));
    }
    let unchecked: Vec<String> = log
        .failed
        .iter()
        .filter(|t| {
            !t.finished
                || t.binary.is_none()
                || target_kind(&t.selector).is_none()
                || t.tests.iter().any(|n| n.starts_with('-'))
        })
        .map(|t| format!("`{}`", t.selector.join(" ")))
        .collect();
    if !unchecked.is_empty() {
        return Ok(Recheck::Failed(format!(
            "`cargo test` failed: {} cannot be run again alone (it stopped before printing its result, its result does \
             not match the failures it named, or it is a doc test){also}",
            listing(&unchecked)
        )));
    }
    println!(
        "\nci: {} failed in the full run; running each again alone",
        plural(named.len(), "test")
    );
    let mut still: Vec<String> = Vec::new();
    for target in &log.failed {
        let kind = target_kind(&target.selector).unwrap_or_default();
        let (code, alone) = rerun(target, &kind)?;
        // Each test passes on its own `test <name> ... ok` line, printed by the binary that failed it: a rerun that
        // ran something else, a same-named test of another binary, or nothing (a name the filter does not match),
        // proves nothing.
        let failing: Vec<String> = target
            .tests
            .iter()
            .filter(|name| {
                !alone
                    .ok
                    .iter()
                    .any(|(binary, ok)| ok == *name && binary == &target.binary)
            })
            .cloned()
            .collect();
        // A rerun that failed with every named test `ok` failed for another reason: none of them counts as passed.
        still.extend(if failing.is_empty() && code != Some(0) {
            target.tests.clone()
        } else {
            failing
        });
    }
    if still.is_empty() {
        return Ok(Recheck::Flaky(named));
    }
    Ok(Recheck::Failed(format!(
        "`cargo test` failed: {} failed ({}); still failing when run alone: {}",
        plural(named.len(), "test"),
        listing(&named),
        listing(&still)
    )))
}

/// A test target that failed: cargo's rerun selector for it (`-p kordlet-domain --lib`), the tests it said failed, the
/// binary it ran (`target/debug/deps/kordlet_domain-1a2b`; none for doc tests), and whether it finished: it printed
/// its `test result:` line and that line counts as many failures as it named (a target that crashed after naming one
/// failure did not).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FailedTarget {
    selector: Vec<String>,
    tests: Vec<String>,
    binary: Option<String>,
    finished: bool,
}

/// What `cargo test`'s merged output says about the run, read line by line. A failed test's name joins the next failed
/// target cargo names, and nothing drops a name once read. Output a test prints (or a child process it starts) that
/// looks like these lines can only add names, targets or a count, which then fail the rerun or the step, or make a
/// target look unfinished, which fails the step.
#[derive(Debug, Default)]
struct TestLog {
    /// The failed tests named since the last failed target.
    pending: Vec<String>,
    /// The binary of the current target, from its `Running` line.
    binary: Option<String>,
    /// The failures the current target's `test result:` line counted, once it printed one.
    result_failed: Option<usize>,
    /// The targets that failed, in order.
    failed: Vec<FailedTarget>,
    /// The tests that passed, with the binary that ran each.
    ok: Vec<(Option<String>, String)>,
    /// cargo's closing count: `error: 2 targets failed:`.
    reported: Option<usize>,
}

impl TestLog {
    fn line(&mut self, line: &str) {
        let line = line.trim();
        // A target starts: `Running unittests src/lib.rs (target/debug/deps/a-1)`, `Running tests/x.rs (...)`,
        // `Doc-tests a`.
        if let Some(rest) = line.strip_prefix("Running ") {
            self.binary = rest
                .rsplit_once(" (")
                .and_then(|(_, path)| path.strip_suffix(')'))
                .map(str::to_string);
            self.result_failed = None;
            return;
        }
        if line.starts_with("Doc-tests ") {
            self.binary = None;
            self.result_failed = None;
            return;
        }
        // `test result: FAILED. 1 passed; 2 failed; 0 ignored; ...`.
        if let Some(rest) = line.strip_prefix("test result: ") {
            self.result_failed = rest
                .split(';')
                .find_map(|part| part.trim().strip_suffix(" failed"))
                .and_then(|n| n.rsplit(' ').next())
                .and_then(|n| n.parse().ok());
            return;
        }
        if let Some(n) = line.strip_prefix("error: ").and_then(|r| {
            r.strip_suffix(" targets failed:")
                .or_else(|| r.strip_suffix(" target failed:"))
        }) {
            self.reported = n.parse().ok();
            return;
        }
        // cargo's line after a failed target: "error: test failed, to rerun pass `-p a --lib`". It may follow, on the
        // same line, the start of a test that killed its binary (`test x ... error: test failed, ...`).
        let hint = [
            "error: test failed, to rerun pass `",
            "error: doctest failed, to rerun pass `",
        ]
        .iter()
        .find_map(|prefix| line.find(prefix).map(|at| (at, &line[at + prefix.len()..])))
        .and_then(|(at, rest)| rest.strip_suffix('`').map(|selector| (at, selector)));
        if let Some((at, selector)) = hint {
            let tests = std::mem::take(&mut self.pending);
            let finished = at == 0 && self.result_failed == Some(tests.len());
            self.failed.push(FailedTarget {
                selector: selector.split_whitespace().map(str::to_string).collect(),
                tests,
                binary: self.binary.take(),
                finished,
            });
            self.result_failed = None;
            return;
        }
        if let Some(rest) = line.strip_prefix("test ") {
            let named = |outcome: &str| {
                let name = rest.strip_suffix(outcome)?;
                Some(name.strip_suffix(" - should panic").unwrap_or(name).to_string())
            };
            if let Some(name) = named(" ... FAILED") {
                self.pending.push(name);
            } else if let Some(name) = named(" ... ok") {
                self.ok.push((self.binary.clone(), name));
            }
        }
    }
}

/// How long the output is still read after `cargo test` exits: a process a test left behind may hold it open.
const OUTPUT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs `cargo test` with its standard output and error merged, printing each line as it comes and reading it; answers
/// its exit code (none when a signal ended it) and what its output said.
fn run_tests(command: &mut Command) -> Result<(Option<i32>, TestLog), String> {
    use std::io::BufRead;
    let shown = crate::describe(command);
    println!("    $ {shown}");
    let (reader, writer) = std::io::pipe().map_err(|e| format!("cannot open a pipe for `{shown}`: {e}"))?;
    let errors = writer
        .try_clone()
        .map_err(|e| format!("cannot open a pipe for `{shown}`: {e}"))?;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(errors)
        .spawn()
        .map_err(|e| format!("cannot start `{shown}`: {e}"))?;
    // The command holds the pipe's write ends until they are replaced; the reader ends when the child's are closed.
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let log = std::sync::Arc::new(std::sync::Mutex::new(TestLog::default()));
    let (done, ended) = std::sync::mpsc::channel();
    let shared = std::sync::Arc::clone(&log);
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(reader);
        let mut buffer = Vec::new();
        let outcome = loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break Ok(()),
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buffer);
                    let line = line.trim_end_matches(['\n', '\r']);
                    println!("{line}");
                    shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .line(line);
                }
                Err(e) => break Err(e.to_string()),
            }
        };
        let _ = done.send(outcome);
    });
    let status = child.wait().map_err(|e| format!("`{shown}` did not finish: {e}"))?;
    match ended.recv_timeout(OUTPUT_GRACE) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("cannot read the output of `{shown}`: {e}")),
        Err(_) => println!(
            "ci: a process `{shown}` started still holds its output open; stopped reading {}s after it exited",
            OUTPUT_GRACE.as_secs()
        ),
    }
    let log = std::mem::take(&mut *log.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    Ok((status.code(), log))
}

/// `1 test`, `3 tests`.
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The first eight items, comma-separated, then how many more.
fn listing(items: &[String]) -> String {
    const SHOWN: usize = 8;
    let mut text = items.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > SHOWN {
        text.push_str(&format!(" and {} more", items.len() - SHOWN));
    }
    text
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

    /// `cargo test --workspace --no-fail-fast` output, standard output and error merged as the step reads them: a
    /// failed unit test, a failed integration test beside a `should panic` one, a passing target, a crashed target
    /// that names no failed test and a failed doc test.
    const FULL_RUN: &str = "\
     Running unittests src/lib.rs (target/debug/deps/a-7bc534db127be6c4)
running 2 tests
test tests::ok_one ... ok
test tests::flaky ... FAILED

failures:

---- tests::flaky stdout ----
thread 'tests::flaky' panicked at a/src/lib.rs:8:26:
grouped

failures:
    tests::flaky

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p a --lib`
     Running tests/it.rs (target/debug/deps/it-2be7210d285f2193)
running 3 tests
test int_ok ... ok
test int_bad ... FAILED
test int_boom - should panic ... FAILED
test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p a --test it`
     Running unittests src/lib.rs (target/debug/deps/b-5e808759946b8fbf)
running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/crash.rs (target/debug/deps/crash-94c5fa4d7b6620e9)
running 1 test
error: test failed, to rerun pass `-p b --test crash`

Caused by:
  process didn't exit successfully: `target/debug/deps/crash-94c5fa4d7b6620e9` (signal: 6, SIGABRT)
   Doc-tests a
running 1 test
test a/src/lib.rs - one (line 1) ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.26s

error: doctest failed, to rerun pass `-p a --doc`
error: 4 targets failed:
    `-p a --lib`
    `-p a --test it`
    `-p b --test crash`
    `-p a --doc`
";

    fn read(text: &str) -> TestLog {
        let mut log = TestLog::default();
        for line in text.lines() {
            log.line(line);
        }
        log
    }

    const A: &str = "target/debug/deps/a-1";
    const NET: &str = "target/debug/deps/net-1";

    /// A failed run of two targets: one unit test failed in `a`'s library, two integration tests in `b`'s `net`.
    const FLAKY: &str = "\
     Running unittests src/lib.rs (target/debug/deps/a-1)
test tests::flaky ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored
error: test failed, to rerun pass `-p a --lib`
     Running tests/net.rs (target/debug/deps/net-1)
test net::canary ... FAILED
test net::grouped - should panic ... FAILED
test result: FAILED. 0 passed; 2 failed; 0 ignored
error: test failed, to rerun pass `-p b --test net`
error: 2 targets failed:
";

    fn target(selector: &str, tests: &[&str], binary: Option<&str>) -> FailedTarget {
        FailedTarget {
            selector: selector.split_whitespace().map(str::to_string).collect(),
            tests: tests.iter().map(|t| t.to_string()).collect(),
            binary: binary.map(str::to_string),
            finished: true,
        }
    }

    fn unfinished(selector: &str, tests: &[&str], binary: Option<&str>) -> FailedTarget {
        FailedTarget {
            finished: false,
            ..target(selector, tests, binary)
        }
    }

    /// A rerun's exit code and output: `binary` ran the `ok` tests, which passed, and the `failed` ones, which failed.
    fn alone(binary: &str, ok: &[&str], failed: &[&str]) -> (Option<i32>, TestLog) {
        let mut text = format!("     Running unittests src/lib.rs ({binary})\n");
        for name in ok {
            text.push_str(&format!("test {name} ... ok\n"));
        }
        for name in failed {
            text.push_str(&format!("test {name} ... FAILED\n"));
        }
        text.push_str(&format!(
            "test result: ok. 0 passed; {} failed; 0 ignored\n",
            failed.len()
        ));
        if !failed.is_empty() {
            text.push_str("error: test failed, to rerun pass `-p a --lib`\nerror: 1 target failed:\n");
        }
        (Some(if failed.is_empty() { 0 } else { TESTS_FAILED }), read(&text))
    }

    /// The names a rerun is asked to run.
    fn asked(target: &FailedTarget) -> Vec<&str> {
        target.tests.iter().map(String::as_str).collect()
    }

    fn reran_in(target: &FailedTarget) -> &str {
        target.binary.as_deref().expect("a binary")
    }

    // TEST-TIME-01: the full run's output names each failed target with the tests it said failed, the binary it ran
    // and whether it finished; a crashed target is unfinished, as is one whose result counts other failures than it
    // named or whose failure line came glued to a test that killed it; passing tests are kept with their binary;
    // cargo's closing count is read; what a test prints can make a target look unfinished but never drops a name.
    #[test]
    fn a_full_runs_output_names_each_failed_target_and_the_tests_it_said_failed() {
        let log = read(FULL_RUN);
        let it = "target/debug/deps/it-2be7210d285f2193";
        assert_eq!(
            log.failed,
            [
                target(
                    "-p a --lib",
                    &["tests::flaky"],
                    Some("target/debug/deps/a-7bc534db127be6c4")
                ),
                target("-p a --test it", &["int_bad", "int_boom"], Some(it)),
                unfinished(
                    "-p b --test crash",
                    &[],
                    Some("target/debug/deps/crash-94c5fa4d7b6620e9")
                ),
                target("-p a --doc", &["a/src/lib.rs - one (line 1)"], None),
            ]
        );
        assert_eq!(log.reported, Some(4));
        assert_eq!(
            log.ok,
            [
                (
                    Some("target/debug/deps/a-7bc534db127be6c4".to_string()),
                    "tests::ok_one".to_string()
                ),
                (Some(it.to_string()), "int_ok".to_string()),
            ]
        );

        let printed = "test x ... FAILED\n     Running tests/other.rs (target/debug/deps/other-1)\n\
                       test result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass `-p a --lib`\n";
        let read_printed = read(printed).failed;
        assert_eq!(read_printed[0].tests, ["x"]);
        assert_ne!(read_printed[0].binary.as_deref(), Some(A));
        let crashed_late = "     Running tests/net.rs (target/debug/deps/net-1)\nrunning 2 tests\n\
                            test net::a ... FAILED\nerror: test failed, to rerun pass `-p b --test net`\n";
        assert_eq!(
            read(crashed_late).failed,
            [unfinished("-p b --test net", &["net::a"], Some(NET))]
        );
        let miscounted = "     Running tests/net.rs (target/debug/deps/net-1)\ntest net::a ... FAILED\n\
                          test result: FAILED. 0 passed; 2 failed\nerror: test failed, to rerun pass `-p b --test net`\n";
        assert_eq!(
            read(miscounted).failed,
            [unfinished("-p b --test net", &["net::a"], Some(NET))]
        );
        let glued = "     Running tests/net.rs (target/debug/deps/net-1)\ntest net::a ... FAILED\n\
                     test net::b ... error: test failed, to rerun pass `-p b --test net`\nerror: 1 target failed:\n";
        let log = read(glued);
        assert_eq!(log.failed, [unfinished("-p b --test net", &["net::a"], Some(NET))]);
        assert_eq!(log.reported, Some(1));

        let kind = |selector: &str| target_kind(&target(selector, &[], None).selector);
        assert_eq!(kind("-p a --lib"), Some(vec!["--lib".to_string()]));
        assert_eq!(
            kind("-p b --test net"),
            Some(vec!["--test".to_string(), "net".to_string()])
        );
        assert_eq!(
            kind("--package c --bin tool"),
            Some(vec!["--bin".to_string(), "tool".to_string()])
        );
        assert_eq!(kind("-p a --doc"), None);
        assert_eq!(kind("-p a"), None);
        assert_eq!(kind("-p b --test"), None);
    }

    // TEST-TIME-01: failed tests that all pass, on their own `ok` lines from the binary that failed them, when run again
    // alone in the same workspace build pass the step, named. A test that fails again, a rerun whose `ok` line for the
    // name came from another binary or never came, a run cargo did not end as a test failure, a count of failed
    // targets the output does not match, a crashed target, a doc test, a name that reads as an option and a run that
    // failed before testing fail it, and all but the first three run nothing again.
    #[test]
    fn failed_tests_that_pass_alone_pass_the_step_and_every_other_failure_fails_it() {
        let flaky = read(FLAKY);
        let mut seen = Vec::new();
        let verdict = recheck(&flaky, Some(TESTS_FAILED), |t, kind| {
            seen.push((t.tests.clone(), kind.to_vec()));
            Ok(alone(reran_in(t), &asked(t), &[]))
        })
        .expect("decided");
        let all = ["tests::flaky", "net::canary", "net::grouped"]
            .map(String::from)
            .to_vec();
        assert_eq!(verdict, Recheck::Flaky(all));
        assert_eq!(
            seen,
            [
                (vec!["tests::flaky".to_string()], vec!["--lib".to_string()]),
                (
                    vec!["net::canary".to_string(), "net::grouped".to_string()],
                    vec!["--test".to_string(), "net".to_string()]
                ),
            ]
        );

        let failed = |verdict: Recheck| match verdict {
            Recheck::Failed(message) => message,
            other => panic!("{other:?}"),
        };
        let again = recheck(&flaky, Some(TESTS_FAILED), |t, _| {
            Ok(if t.tests.len() == 2 {
                alone(NET, &["net::canary"], &["net::grouped"])
            } else {
                alone(A, &asked(t), &[])
            })
        })
        .expect("decided");
        let message = failed(again);
        assert!(
            message.contains("3 tests failed (tests::flaky, net::canary, net::grouped)"),
            "{message}"
        );
        assert!(
            message.ends_with("still failing when run alone: net::grouped"),
            "{message}"
        );

        // Exit 0, but the `ok` line came from another binary (a same-named test), or none came.
        let elsewhere = recheck(&flaky, Some(TESTS_FAILED), |t, _| {
            Ok(if t.tests.len() == 2 {
                alone("target/debug/deps/other-9", &asked(t), &[])
            } else {
                alone(A, &[], &[])
            })
        })
        .expect("decided");
        let message = failed(elsewhere);
        assert!(
            message.ends_with("still failing when run alone: tests::flaky, net::canary, net::grouped"),
            "{message}"
        );

        let never = |_: &FailedTarget, _: &[String]| -> Result<(Option<i32>, TestLog), String> {
            unreachable!("nothing runs again")
        };
        let message = failed(recheck(&flaky, Some(1), never).expect("decided"));
        assert!(message.contains("ended with exit code 1"), "{message}");
        let message = failed(recheck(&flaky, None, never).expect("decided"));
        assert!(message.contains("ended without an exit code"), "{message}");
        let uncounted = read(FLAKY.trim_end_matches("error: 2 targets failed:\n"));
        let message = failed(recheck(&uncounted, Some(TESTS_FAILED), never).expect("decided"));
        assert!(
            message.contains("reported no count of failed targets, but its output named 2"),
            "{message}"
        );
        let message = failed(recheck(&read(FULL_RUN), Some(TESTS_FAILED), never).expect("decided"));
        assert!(
            message.contains("`-p b --test crash`, `-p a --doc` cannot be run again alone"),
            "{message}"
        );
        assert!(
            message.contains("tests::flaky, int_bad, int_boom, a/src/lib.rs - one (line 1)"),
            "{message}"
        );
        let option = read(&FLAKY.replace("test tests::flaky ... FAILED", "test --skip ... FAILED"));
        let message = failed(recheck(&option, Some(TESTS_FAILED), never).expect("decided"));
        assert!(message.contains("`-p a --lib` cannot be run again alone"), "{message}");
        let unbuilt = read("error[E0425]: cannot find value `x`\nerror: could not compile `a`\n");
        let message = failed(recheck(&unbuilt, Some(TESTS_FAILED), never).expect("decided"));
        assert!(
            message.contains("before any test target reported a failure"),
            "{message}"
        );
    }

    // TEST-TIME-01: a test command's standard output and error come through one pipe in order, each line printed and
    // read; the reading ends with the process, or shortly after it when a process it left behind holds the output.
    #[cfg(unix)]
    #[test]
    fn a_test_commands_output_and_errors_are_read_in_order_until_it_exits() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "echo 'test a::b ... FAILED'; echo 'test result: FAILED. 4 passed; 1 failed'; \
             echo 'error: test failed, to rerun pass `-p a --lib`' >&2; echo 'test a::c ... ok'; exit 101",
        ]);
        let (code, log) = run_tests(&mut command).expect("ran");
        assert_eq!(code, Some(TESTS_FAILED));
        assert_eq!(log.failed, [target("-p a --lib", &["a::b"], None)]);
        assert_eq!(log.ok, [(None, "a::c".to_string())]);

        let started = Instant::now();
        let (code, log) =
            run_tests(Command::new("sh").args(["-c", "echo 'test a::d ... ok'; (sleep 60 &) ; exit 0"])).expect("ran");
        assert_eq!(code, Some(0));
        assert_eq!(log.ok, [(None, "a::d".to_string())]);
        assert!(started.elapsed() < OUTPUT_GRACE + std::time::Duration::from_secs(20));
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
