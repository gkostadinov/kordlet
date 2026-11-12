//! Git repositories built from inline file sets, the way v1's tests build theirs (`git init -b main`, a commit, a
//! bare origin). Git runs as a child process with a private, empty configuration so the developer's own settings
//! (signing, hooks, templates) never leak into a fixture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

/// A repository of a scenario fixture.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RepoSpec {
    /// The repository name; a process worker enrolls the project of the same name at this checkout.
    pub name: String,
    #[serde(default = "main_branch")]
    pub branch: String,
    /// Path to content of the first commit.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Further commits on the branch, in order: path to content.
    #[serde(default)]
    pub commits: Vec<BTreeMap<String, String>>,
}

fn main_branch() -> String {
    "main".to_string()
}

/// A failed Git command, with its output.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RepoError(String);

/// A working checkout plus a bare origin it pushes to.
#[derive(Debug)]
pub struct FixtureRepo {
    path: PathBuf,
    origin: PathBuf,
    branch: String,
    head: String,
    config: PathBuf,
}

impl FixtureRepo {
    /// Creates `<dir>/<name>` (the checkout) and `<dir>/<name>.git` (its bare origin).
    pub fn create(dir: &Path, spec: &RepoSpec) -> Result<FixtureRepo, RepoError> {
        if spec.name.is_empty() || spec.name.contains(['/', '\\']) || spec.name.starts_with('.') {
            return Err(RepoError(format!("invalid repository name `{}`", spec.name)));
        }
        std::fs::create_dir_all(dir).map_err(|e| RepoError(e.to_string()))?;
        let config = dir.join(".gitconfig-empty");
        std::fs::write(&config, "").map_err(|e| RepoError(e.to_string()))?;
        let path = dir.join(&spec.name);
        let origin = dir.join(format!("{}.git", spec.name));
        std::fs::create_dir_all(&path).map_err(|e| RepoError(e.to_string()))?;
        let mut repo = FixtureRepo {
            path: path.clone(),
            origin: origin.clone(),
            branch: spec.branch.clone(),
            head: String::new(),
            config,
        };
        repo.git(&path, &["init", "-q", "-b", &spec.branch])?;
        let mut files = spec.files.clone();
        if files.is_empty() {
            files.insert("README.md".to_string(), "fixture\n".to_string());
        }
        repo.commit_files(&path, &files, "Base")?;
        for (i, commit) in spec.commits.iter().enumerate() {
            repo.commit_files(&path, commit, &format!("Change {}", i + 1))?;
        }
        repo.git(
            dir,
            &[
                "clone",
                "-q",
                "--bare",
                &path.to_string_lossy(),
                &origin.to_string_lossy(),
            ],
        )?;
        repo.git(&path, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        repo.git(&path, &["fetch", "-q", "origin"])?;
        repo.head = repo.rev(&path, "HEAD")?;
        Ok(repo)
    }

    /// The working checkout.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bare origin.
    pub fn origin(&self) -> &Path {
        &self.origin
    }

    /// The commit the checkout started at.
    pub fn head(&self) -> &str {
        &self.head
    }

    /// Commits files on a branch of the origin (not in the checkout), as another contributor would: the
    /// destination moves under the scenario. Returns the new head of that branch.
    pub fn advance_destination(
        &mut self,
        branch: Option<&str>,
        files: &BTreeMap<String, String>,
        message: &str,
    ) -> Result<String, RepoError> {
        let branch = branch.unwrap_or(&self.branch).to_string();
        let scratch = self.path.with_extension(format!("move-{}", unique()));
        let parent = self.path.parent().unwrap_or(Path::new("."));
        self.git(
            parent,
            &[
                "clone",
                "-q",
                "-b",
                &branch,
                &self.origin.to_string_lossy(),
                &scratch.to_string_lossy(),
            ],
        )?;
        self.commit_files(&scratch, files, message)?;
        self.git(&scratch, &["push", "-q", "origin", &format!("HEAD:{branch}")])?;
        let head = self.rev(&scratch, "HEAD")?;
        let _ = std::fs::remove_dir_all(&scratch);
        Ok(head)
    }

    fn commit_files(&self, at: &Path, files: &BTreeMap<String, String>, message: &str) -> Result<(), RepoError> {
        for (name, content) in files {
            if name.starts_with('/') || name.split(['/', '\\']).any(|part| part == "..") {
                return Err(RepoError(format!("file `{name}` leaves the repository")));
            }
            let target = at.join(name);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| RepoError(e.to_string()))?;
            }
            std::fs::write(&target, content).map_err(|e| RepoError(e.to_string()))?;
        }
        self.git(at, &["add", "-A"])?;
        self.git(at, &["commit", "-q", "--allow-empty", "-m", message])
    }

    fn rev(&self, at: &Path, what: &str) -> Result<String, RepoError> {
        let out = self
            .command(at, &["rev-parse", what])
            .output()
            .map_err(|e| RepoError(e.to_string()))?;
        if !out.status.success() {
            return Err(RepoError(format!("git rev-parse {what} failed")));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn command(&self, at: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(at)
            .env("GIT_CONFIG_GLOBAL", &self.config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        cmd
    }

    fn git(&self, at: &Path, args: &[&str]) -> Result<(), RepoError> {
        let out = self
            .command(at, args)
            .output()
            .map_err(|e| RepoError(format!("cannot run git: {e}")))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(RepoError(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_has_an_origin_and_a_destination_that_can_move() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut files = BTreeMap::new();
        files.insert("check.py".to_string(), "print('ok')\n".to_string());
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files,
            commits: vec![],
        };
        let mut repo = FixtureRepo::create(dir.path(), &spec).expect("create");
        assert_eq!(repo.head().len(), 40);
        assert!(repo.path().join("check.py").is_file());
        let moved = repo
            .advance_destination(
                None,
                &BTreeMap::from([("other.txt".to_string(), "x".to_string())]),
                "Move",
            )
            .expect("move");
        assert_ne!(moved, repo.head());
        let origin_head = repo.rev(repo.origin(), "main").expect("rev");
        assert_eq!(origin_head, moved);
        assert!(
            FixtureRepo::create(
                dir.path(),
                &RepoSpec {
                    name: "../x".into(),
                    ..spec
                }
            )
            .is_err()
        );
    }
}
