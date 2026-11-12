//! `cargo xtask frozen`: frozen safety surfaces.
//!
//! `frozen.d/` holds one fragment per frozen file: `frozen.d/<path with / replaced by __>.sha256`, whose content is
//! the SHA-256 of the file (line endings normalised to LF, so a checkout on any host hashes alike). Parallel packages
//! therefore never meet in one file.
//!
//! * `frozen --update <file>` writes the fragment of one file.
//! * `frozen --check [--base <ref>]` fails when a fragment no longer matches its file, and when a frozen file or a
//!   fragment changed between the merge base with `<ref>` and `HEAD` without a commit trailer `Frozen-Surface: yes`
//!   in `git log <ref>..HEAD`. It reads only git history, so it needs no pull-request metadata. The base defaults to
//!   `$KORDLET_BASE_REF`, then `origin/main`.

use std::path::Path;
use std::process::{Command, ExitCode};

use sha2::{Digest, Sha256};

use crate::{repo_root, run_capture};

const FRAGMENT_DIR: &str = "frozen.d";
const DEFAULT_BASE: &str = "origin/main";
const TRAILER: &str = "Frozen-Surface";

/// Runs the subcommand.
pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problems) => {
            for problem in problems {
                eprintln!("frozen: {problem}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run_inner(args: &[String]) -> Result<(), Vec<String>> {
    let root = repo_root().map_err(|e| vec![e])?;
    let usage = "usage: frozen --check [--base <ref>] | frozen --update <file>";
    match args.first().map(String::as_str) {
        Some("--update") => {
            let [_, file] = args else {
                return Err(vec![usage.to_string()]);
            };
            let fragment = update(&root, file).map_err(|e| vec![e])?;
            println!("frozen: wrote {fragment}");
            Ok(())
        }
        Some("--check") => {
            let base = match args.get(1..) {
                Some([]) => None,
                Some([flag, base]) if flag == "--base" => Some(base.as_str()),
                _ => return Err(vec![usage.to_string()]),
            };
            let base = resolve_base(&root, base).map_err(|e| vec![e])?;
            check(&root, &base)?;
            println!("frozen: fragments match and every change to a frozen surface carries the trailer");
            Ok(())
        }
        _ => Err(vec![usage.to_string()]),
    }
}

/// The fragment file name of a repository path: slashes become `__`.
pub fn fragment_name(path: &str) -> Result<String, String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|s| s == ".." || s.is_empty())
    {
        return Err(format!("`{path}` is not a clean path relative to the repository root"));
    }
    if path.contains("__") {
        return Err(format!(
            "`{path}` contains `__`, which the fragment name uses for `/`; rename the file"
        ));
    }
    if path.starts_with(&format!("{FRAGMENT_DIR}/")) {
        return Err(format!("`{path}` is itself a fragment"));
    }
    Ok(format!("{}.sha256", path.replace('/', "__")))
}

/// The repository path a fragment file name stands for.
pub fn path_of_fragment(name: &str) -> Option<String> {
    name.strip_suffix(".sha256")
        .filter(|stem| !stem.is_empty())
        .map(|stem| stem.replace("__", "/"))
}

/// The SHA-256 of text with line endings normalised to LF, as lower-case hex.
pub fn hash_of(bytes: &[u8]) -> String {
    let mut normalised = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        normalised.push(bytes[i]);
        i += 1;
    }
    Sha256::digest(&normalised).iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes the fragment of one frozen file and returns the fragment's path.
pub fn update(root: &Path, file: &str) -> Result<String, String> {
    let relative = relative_to(root, file);
    let name = fragment_name(&relative)?;
    let bytes = std::fs::read(root.join(&relative)).map_err(|e| format!("cannot read `{relative}`: {e}"))?;
    let dir = root.join(FRAGMENT_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {FRAGMENT_DIR}/: {e}"))?;
    std::fs::write(dir.join(&name), format!("{}\n", hash_of(&bytes)))
        .map_err(|e| format!("cannot write {name}: {e}"))?;
    Ok(format!("{FRAGMENT_DIR}/{name}"))
}

fn relative_to(root: &Path, file: &str) -> String {
    let path = Path::new(file);
    let relative = path.strip_prefix(root).unwrap_or(path);
    crate::slash_path(relative)
}

struct Fragment {
    /// Path of the frozen file.
    file: String,
    /// Path of the fragment itself.
    fragment: String,
    hash: String,
}

fn read_fragments(root: &Path) -> Result<Vec<Fragment>, Vec<String>> {
    let dir = root.join(FRAGMENT_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(vec![format!("cannot read {FRAGMENT_DIR}/: {error}")]),
    };
    let mut fragments = Vec::new();
    let mut problems = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".gitkeep" {
            continue;
        }
        let Some(file) = path_of_fragment(&name) else {
            problems.push(format!(
                "{FRAGMENT_DIR}/{name} is not a fragment (<path with / as __>.sha256)"
            ));
            continue;
        };
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let hash = text.trim().to_string();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            problems.push(format!("{FRAGMENT_DIR}/{name} does not hold a SHA-256"));
            continue;
        }
        fragments.push(Fragment {
            file,
            fragment: format!("{FRAGMENT_DIR}/{name}"),
            hash,
        });
    }
    if problems.is_empty() {
        Ok(fragments)
    } else {
        Err(problems)
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    run_capture(Command::new("git").args(args).current_dir(root))
}

/// The base reference to compare with: the argument, `$KORDLET_BASE_REF`, or `origin/main`. It must exist.
pub fn resolve_base(root: &Path, requested: Option<&str>) -> Result<String, String> {
    let from_env = std::env::var("KORDLET_BASE_REF").ok().filter(|v| !v.is_empty());
    let base = requested
        .map(str::to_string)
        .or(from_env)
        .unwrap_or_else(|| DEFAULT_BASE.to_string());
    let spec = format!("{base}^{{commit}}");
    git(root, &["rev-parse", "--verify", "--quiet", &spec])
        .map(|_| base.clone())
        .map_err(|_| format!("the base `{base}` does not exist here; fetch it or pass --base <ref>"))
}

/// Checks the fragments against the files and the changes since `base` against the commit trailer.
pub fn check(root: &Path, base: &str) -> Result<(), Vec<String>> {
    let fragments = read_fragments(root)?;
    let mut problems = Vec::new();
    for fragment in &fragments {
        match std::fs::read(root.join(&fragment.file)) {
            Err(_) => problems.push(format!(
                "{} names `{}`, which does not exist; remove the fragment in a commit that carries `{TRAILER}: yes`",
                fragment.fragment, fragment.file
            )),
            Ok(bytes) if hash_of(&bytes) != fragment.hash => problems.push(format!(
                "`{}` changed but its fragment is stale; run `cargo xtask frozen --update {}`",
                fragment.file, fragment.file
            )),
            Ok(_) => {}
        }
    }
    let range = format!("{base}...HEAD");
    let diff = git(root, &["diff", "--name-only", "--no-renames", &range]).map_err(|e| vec![e])?;
    let touched: Vec<&str> = diff
        .lines()
        .filter(|path| {
            let is_fragment = path.starts_with(&format!("{FRAGMENT_DIR}/")) && !path.ends_with(".gitkeep");
            is_fragment || fragments.iter().any(|f| f.file == *path)
        })
        .collect();
    if !touched.is_empty() && !has_trailer(root, base).map_err(|e| vec![e])? {
        problems.push(format!(
            "these frozen surfaces changed since `{base}` and no commit carries `{TRAILER}: yes`: {}",
            touched.join(", ")
        ));
    }
    if problems.is_empty() { Ok(()) } else { Err(problems) }
}

/// Whether a commit of `base..HEAD` carries the trailer `Frozen-Surface: yes`.
fn has_trailer(root: &Path, base: &str) -> Result<bool, String> {
    let range = format!("{base}..HEAD");
    let format = format!("--format=%(trailers:key={TRAILER},valueonly)");
    let values = git(root, &["log", &format, &range])?;
    Ok(values.lines().any(|line| line.trim().eq_ignore_ascii_case("yes")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir);
        run_capture(&mut command).unwrap_or_else(|e| panic!("{e}"))
    }

    /// A repository on `main` with one frozen file and its fragment.
    fn repo_with_frozen_file() -> TempDir {
        let dir = TempDir::new("frozen");
        git_ok(dir.path(), &["init", "--quiet", "-b", "main"]);
        dir.write("crates/demo/src/guard.rs", "const LIMIT: u32 = 1;\n");
        dir.write("crates/demo/src/other.rs", "const X: u32 = 1;\n");
        dir.write("frozen.d/.gitkeep", "");
        update(dir.path(), "crates/demo/src/guard.rs").unwrap();
        git_ok(dir.path(), &["add", "-A"]);
        git_ok(dir.path(), &["commit", "--quiet", "-m", "Add the guard"]);
        git_ok(dir.path(), &["checkout", "--quiet", "-b", "feature"]);
        dir
    }

    fn commit(dir: &TempDir, message: &[&str]) {
        git_ok(dir.path(), &["add", "-A"]);
        let mut args = vec!["commit", "--quiet"];
        for paragraph in message {
            args.extend(["-m", paragraph]);
        }
        git_ok(dir.path(), &args);
    }

    #[test]
    fn an_edited_frozen_file_without_the_trailer_fails_and_passes_with_it() {
        let dir = repo_with_frozen_file();
        dir.write("crates/demo/src/guard.rs", "const LIMIT: u32 = 2;\n");
        update(dir.path(), "crates/demo/src/guard.rs").unwrap();
        commit(&dir, &["Raise the limit"]);

        let problems = check(dir.path(), "main").unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("crates/demo/src/guard.rs"), "{problems:?}");
        assert!(problems[0].contains("Frozen-Surface: yes"), "{problems:?}");

        git_ok(
            dir.path(),
            &[
                "commit",
                "--quiet",
                "--amend",
                "-m",
                "Raise the limit",
                "-m",
                "Frozen-Surface: yes",
            ],
        );
        check(dir.path(), "main").expect("the trailer allows the change");
    }

    #[test]
    fn a_trailer_that_says_no_does_not_count() {
        let dir = repo_with_frozen_file();
        dir.write("crates/demo/src/guard.rs", "const LIMIT: u32 = 3;\n");
        update(dir.path(), "crates/demo/src/guard.rs").unwrap();
        commit(&dir, &["Raise the limit", "Frozen-Surface: no"]);
        assert!(check(dir.path(), "main").is_err());
    }

    #[test]
    fn a_stale_fragment_fails() {
        let dir = repo_with_frozen_file();
        dir.write("crates/demo/src/guard.rs", "const LIMIT: u32 = 9;\n");
        let problems = check(dir.path(), "main").unwrap_err();
        assert!(problems.iter().any(|p| p.contains("stale")), "{problems:?}");
    }

    #[test]
    fn a_missing_frozen_file_fails() {
        let dir = repo_with_frozen_file();
        std::fs::remove_file(dir.path().join("crates/demo/src/guard.rs")).unwrap();
        let problems = check(dir.path(), "main").unwrap_err();
        assert!(problems.iter().any(|p| p.contains("does not exist")), "{problems:?}");
    }

    #[test]
    fn edits_to_files_that_are_not_frozen_need_no_trailer() {
        let dir = repo_with_frozen_file();
        dir.write("crates/demo/src/other.rs", "const X: u32 = 2;\n");
        commit(&dir, &["Change something else"]);
        check(dir.path(), "main").expect("only frozen files need the trailer");
    }

    #[test]
    fn freezing_a_new_file_needs_the_trailer() {
        let dir = repo_with_frozen_file();
        update(dir.path(), "crates/demo/src/other.rs").unwrap();
        commit(&dir, &["Freeze the other file"]);
        assert!(check(dir.path(), "main").is_err());
        git_ok(
            dir.path(),
            &[
                "commit",
                "--quiet",
                "--amend",
                "-m",
                "Freeze the other file",
                "-m",
                "Frozen-Surface: yes",
            ],
        );
        check(dir.path(), "main").expect("the trailer allows it");
    }

    #[test]
    fn dropping_a_fragment_needs_the_trailer() {
        let dir = repo_with_frozen_file();
        std::fs::remove_file(dir.path().join("frozen.d/crates__demo__src__guard.rs.sha256")).unwrap();
        commit(&dir, &["Unfreeze the guard"]);
        assert!(check(dir.path(), "main").is_err());
    }

    #[test]
    fn a_branch_without_changes_passes() {
        let dir = repo_with_frozen_file();
        check(dir.path(), "main").expect("nothing changed");
    }

    #[test]
    fn an_unknown_base_is_an_error() {
        let dir = repo_with_frozen_file();
        let error = resolve_base(dir.path(), Some("origin/nowhere")).unwrap_err();
        assert!(error.contains("origin/nowhere"), "{error}");
        assert_eq!(resolve_base(dir.path(), Some("main")).unwrap(), "main");
    }

    #[test]
    fn fragment_names_map_one_path_to_one_file_and_back() {
        let a = fragment_name("crates/demo/src/guard.rs").unwrap();
        let b = fragment_name("crates/demo/src/other.rs").unwrap();
        assert_eq!(a, "crates__demo__src__guard.rs.sha256");
        assert_ne!(a, b);
        assert_eq!(path_of_fragment(&a).as_deref(), Some("crates/demo/src/guard.rs"));
    }

    #[test]
    fn unsuitable_paths_are_refused() {
        for bad in [
            "",
            "/etc/passwd",
            "a/../b.rs",
            "a\\b.rs",
            "a//b.rs",
            "a/b__c.rs",
            "frozen.d/x.sha256",
        ] {
            assert!(fragment_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn line_endings_do_not_change_the_hash() {
        assert_eq!(hash_of(b"a\nb\n"), hash_of(b"a\r\nb\r\n"));
        assert_ne!(hash_of(b"a\nb\n"), hash_of(b"a\nc\n"));
        assert_eq!(hash_of(b"").len(), 64);
    }

    #[test]
    fn update_accepts_an_absolute_path_inside_the_repository() {
        let dir = repo_with_frozen_file();
        let absolute = dir.path().join("crates").join("demo").join("src").join("other.rs");
        let fragment = update(dir.path(), &absolute.to_string_lossy()).unwrap();
        assert_eq!(fragment, "frozen.d/crates__demo__src__other.rs.sha256");
    }

    #[test]
    fn update_refuses_a_file_that_does_not_exist() {
        let dir = repo_with_frozen_file();
        assert!(update(dir.path(), "crates/demo/src/missing.rs").is_err());
    }
}
