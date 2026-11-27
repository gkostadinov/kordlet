//! Repository tasks. `cargo xtask ci` is the trusted command: a change is done when it is green.
//!
//! ```text
//! cargo xtask ci [--only <step>]... [--skip <step>]...
//! cargo xtask count-tests [--print] [-- <cargo test arguments>]
//! cargo xtask check-boundaries
//! cargo xtask frozen --check [--base <ref>]
//! cargo xtask frozen --update <file>
//! cargo xtask public-ready [--history <rev-range>] [--stdin] [--denylist <path>]
//! cargo xtask gen [--check]
//! cargo xtask dist
//! cargo xtask conformance --sut <python|rust-controller|rust-worker|rust> --area <area>
//! cargo xtask card --plan <file> --package <id>
//! cargo xtask demo [--out <dir>] [--open]
//! ```
//!
//! This crate depends on `serde_json`, `toml` and `sha2` only. It never links the workspace it checks: schemas come
//! from running a dump binary, and the checks read manifests and sources as text.

mod boundaries;
mod card;
mod ci;
mod conformance;
mod count_tests;
mod demo;
mod dist;
mod frozen;
mod r#gen;
mod public_ready;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("ci") => ci::run(rest),
        Some("count-tests") => count_tests::run(rest),
        Some("check-boundaries") => boundaries::run(rest),
        Some("frozen") => frozen::run(rest),
        Some("public-ready") => public_ready::run(rest),
        Some("gen") => r#gen::run(rest),
        Some("dist") => dist::run(rest),
        Some("conformance") => conformance::run(rest),
        Some("card") => card::run(rest),
        Some("demo") => demo::run(rest),
        Some("--help" | "-h" | "help") | None => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("xtask: unknown command `{other}`\n\n{}", usage());
            ExitCode::from(2)
        }
    }
}

fn usage() -> &'static str {
    "usage: cargo xtask <command>\n\
     \n\
     commands:\n\
     \x20 ci                 run every check a change must pass\n\
     \x20 count-tests        the number of tests per crate may only rise\n\
     \x20 check-boundaries   crate edges, purity, sockets, SQLite, unsafe and grants\n\
     \x20 frozen             --check | --update <file>: frozen safety surfaces\n\
     \x20 public-ready       scan for private names and paths [--history <range>] [--stdin]\n\
     \x20 gen                generate schemas and types [--check]\n\
     \x20 dist               build the release artifacts\n\
     \x20 conformance        --sut <s> --area <a>: run conformance scenarios\n\
     \x20 card               --plan <file> --package <id>: print card text\n\
     \x20 demo               capture the README's screenshots and video from a seeded demo [--open]"
}

/// The repository root: the nearest directory above the working directory whose `Cargo.toml` declares the workspace.
pub(crate) fn repo_root() -> Result<PathBuf, String> {
    let start = std::env::current_dir().map_err(|e| format!("cannot read the working directory: {e}"))?;
    let mut dir: &Path = &start;
    loop {
        let manifest = dir.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest)
            && text.contains("[workspace]")
            && dir.join("xtask").is_dir()
        {
            return Ok(dir.to_path_buf());
        }
        dir = dir
            .parent()
            .ok_or("not inside the repository: no workspace Cargo.toml above the working directory")?;
    }
}

/// The `cargo` executable that is running this task.
pub(crate) fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

/// The output of `cargo metadata --no-deps` for the workspace: its members and what each one declares.
pub(crate) fn cargo_metadata(root: &Path) -> Result<serde_json::Value, String> {
    let text = run_capture(
        Command::new(cargo())
            .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
            .current_dir(root),
    )?;
    serde_json::from_str(&text).map_err(|e| format!("cannot read the output of `cargo metadata`: {e}"))
}

/// Runs a program with inherited output; an error names the command and how it ended.
pub(crate) fn run_inherit(command: &mut Command) -> Result<(), String> {
    let shown = describe(command);
    println!("    $ {shown}");
    let status = command
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cannot start `{shown}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{shown}` failed ({status})"))
    }
}

/// Runs a program and returns its standard output; standard error is kept for the error message.
pub(crate) fn run_capture(command: &mut Command) -> Result<String, String> {
    let shown = describe(command);
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot start `{shown}`: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("`{shown}` failed ({}): {}", output.status, stderr.trim()))
    }
}

fn describe(command: &Command) -> String {
    let mut parts = vec![command.get_program().to_string_lossy().into_owned()];
    parts.extend(command.get_args().map(|a| a.to_string_lossy().into_owned()));
    parts.join(" ")
}

/// A relative path with forward slashes, whatever the host separator is.
pub(crate) fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// A directory that is removed when dropped, for tests that build a repository or a workspace on disk.
#[cfg(test)]
pub(crate) struct TempDir(PathBuf);

#[cfg(test)]
impl TempDir {
    pub(crate) fn new(tag: &str) -> TempDir {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("xtask-{tag}-{}-{n}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create a temporary directory");
        TempDir(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Writes a file, creating its directories.
    pub(crate) fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("create directories");
        std::fs::write(path, text).expect("write a file");
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_root_has_the_workspace_manifest() {
        let root = repo_root().expect("the tests run inside the repository");
        assert!(root.join("xtask").join("Cargo.toml").is_file());
    }

    #[test]
    fn slash_path_uses_forward_slashes() {
        let path = Path::new("crates").join("kordlet-types").join("src").join("lib.rs");
        assert_eq!(slash_path(&path), "crates/kordlet-types/src/lib.rs");
    }

    #[test]
    fn temporary_directories_are_distinct_and_removed() {
        let first = TempDir::new("main");
        let second = TempDir::new("main");
        assert_ne!(first.path(), second.path());
        let kept = first.path().to_path_buf();
        first.write("a/b.txt", "x");
        assert!(kept.join("a").join("b.txt").is_file());
        drop(first);
        assert!(!kept.exists());
    }
}
