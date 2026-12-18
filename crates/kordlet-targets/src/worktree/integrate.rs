//! Integration of a verified parent's change into a newer destination, and the checks around a dependency merge
//! an implementation step resolves itself.
//!
//! The change is applied as a patch of the verified delta (`base..head` of the parent's bundle), never as the
//! parent's branch history. A change that applies cleanly needs no agent: `integrate_mechanically` reports it and
//! the trusted tests run next.
//!
//! Ported from `swarmhub/worker.py` `_apply_integration` (`:1208-1254`), `_change_id` (`:1273-1282`),
//! `_integrate_mechanically` (`:1284-1292`) and `_check_merge_resolution` (`:1163-1184`).

use std::path::PathBuf;
use std::time::Duration;

use kordlet_types::failure::FailureCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::bundle::{MAX_BUNDLE, is_sha256, sha256_hex, stash, verify_bundle};
use super::checkout::{Checkout, DEPENDENCY_EXCLUDES, checkout_failed, path_arg, revision, v1_fail};

/// What applying a verified parent's change did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationOutcome {
    pub source_base_commit: String,
    pub source_head: String,
    /// The patch applied without leaving a conflict.
    pub applied: bool,
    /// Files left unmerged, at most 100.
    pub conflicts: Vec<String>,
    /// The verified patch, kept for the agent that resolves a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_path: Option<PathBuf>,
    /// The controller said a clean application needs no agent.
    #[serde(default)]
    pub mechanical: bool,
}

/// The result of a step that needed no agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MechanicalOutcome {
    /// The change is line for line the one already reviewed.
    pub identical: bool,
    pub source_base_commit: String,
    pub source_head: String,
}

impl MechanicalOutcome {
    /// The step result in the shape the controller reads: `ok`, `summary` and `data.integration`.
    pub fn to_value(&self) -> Value {
        let reviewed = if self.identical {
            "The change is line-for-line the one already reviewed. "
        } else {
            ""
        };
        json!({
            "ok": true,
            "summary": format!(
                "The verified change applied cleanly to the newer destination, so no agent was needed. {reviewed}Trusted tests run next."
            ),
            "data": {"integration": {
                "mechanical": true,
                "identical": self.identical,
                "source_base_commit": self.source_base_commit,
                "source_head": self.source_head,
            }},
        })
    }
}

impl Checkout {
    /// Applies a verified parent's delta to this worktree and reports what happened. None when the job has no
    /// integration. Only an implementation step may integrate.
    pub fn apply_integration(
        &self,
        artifacts: &dyn super::bundle::ArtifactSource,
    ) -> Result<Option<IntegrationOutcome>, FailureCode> {
        let Some(integration) = &self.job.workspace.integration else {
            return Ok(None);
        };
        if self.job.stage != "implement" {
            return Err(v1_fail(
                "source_mismatch",
                "Integration is only available to implementation",
            ));
        }
        let base = revision(&integration.base_commit)?;
        let head = revision(&integration.head)?;
        let Some(reference) = &integration.bundle else {
            if head == base {
                return Ok(Some(IntegrationOutcome {
                    source_base_commit: base,
                    source_head: head,
                    applied: true,
                    conflicts: Vec::new(),
                    patch_path: None,
                    mechanical: false,
                }));
            }
            return Err(v1_fail("source_mismatch", "Invalid integration source"));
        };
        if reference.base_commit != base || reference.head != head || !is_sha256(&reference.sha256) {
            return Err(v1_fail("source_mismatch", "Invalid integration source"));
        }
        let response = artifacts.fetch(&super::checkout::identifier(&reference.id, "integration artifact")?)?;
        if response.id != reference.id
            || response.run_id != self.job.run_id
            || response.project != self.job.project
            || response.sha256 != reference.sha256
            || response.suffix != ".bundle"
        {
            return Err(v1_fail("reference_mismatch", "Integration source identity differs"));
        }
        if !(1..=MAX_BUNDLE).contains(&response.data.len()) || sha256_hex(&response.data) != reference.sha256 {
            return Err(v1_fail("checksum_mismatch", "Integration checksum differs"));
        }
        let attempt = self.job.attempt_name()?;
        let inputs = self.state.join("integration-inputs");
        if std::fs::symlink_metadata(&inputs).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(v1_fail("artifact_invalid", "Integration input directory redirects"));
        }
        let directory = inputs.join(&attempt);
        if directory.exists() {
            return Err(checkout_failed("Integration input directory already exists"));
        }
        let bundle = stash(
            &self.state,
            &["integration-inputs", &attempt],
            "source.bundle",
            &response.data,
        )?;
        verify_bundle(&self.git, &self.path, &bundle, &head, "Integration bundle")?;
        self.git
            .git(&self.path, &["fetch", "--no-tags", &path_arg(&bundle), &head])?;
        if !self.git.is_ancestor(&self.path, &base, &head)? {
            return Err(v1_fail("source_mismatch", "Integration source has unrelated history"));
        }
        let patch = directory.join("verified-change.patch");
        self.git.git(
            &self.path,
            &[
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                &format!("--output={}", path_arg(&patch)),
                &base,
                &head,
            ],
        )?;
        let size = std::fs::symlink_metadata(&patch)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        if size.is_none_or(|len| len > MAX_BUNDLE as u64) {
            return Err(v1_fail("artifact_invalid", "Integration patch exceeds limit"));
        }
        let applied = self
            .git
            .try_git(&self.path, &["apply", "--3way", "--index", &path_arg(&patch)])?;
        let conflicts = self
            .git
            .git(&self.path, &["diff", "--name-only", "--diff-filter=U"])?
            .lines();
        Ok(Some(IntegrationOutcome {
            source_base_commit: base,
            source_head: head,
            applied: applied.ok(),
            conflicts: conflicts.into_iter().take(100).collect(),
            patch_path: Some(patch),
            mechanical: integration.mechanical,
        }))
    }

    /// A verified change that applied cleanly to the newer destination needs no agent: tests run next.
    pub fn integrate_mechanically(&self, integration: &IntegrationOutcome) -> Result<MechanicalOutcome, FailureCode> {
        let applied = self.change_id(&["--cached", "HEAD"])?;
        let source = self.change_id(&[&integration.source_base_commit, &integration.source_head])?;
        Ok(MechanicalOutcome {
            identical: applied == source,
            source_base_commit: integration.source_base_commit.clone(),
            source_head: integration.source_head.clone(),
        })
    }

    /// The lines a change adds and removes in each file, wherever in the file they land. Equal ids mean the
    /// destination moved without touching the change itself, so the review of the earlier copy still describes it.
    fn change_id(&self, revisions: &[&str]) -> Result<String, FailureCode> {
        let mut args = vec![
            "diff",
            "-U0",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
        ];
        args.extend(revisions);
        let diff = self.git.run(&self.path, &args, Duration::from_secs(120))?;
        let lines: Vec<&str> = diff
            .stdout
            .lines()
            .filter(|line| !line.starts_with("index "))
            .map(|line| if line.starts_with("@@") { "@@" } else { line })
            .collect();
        Ok(sha256_hex(lines.join("\n").as_bytes()))
    }

    /// Before the snapshot: no conflict marker remains in the files the merge touched. After it (`committed`):
    /// every merged-in step is in the result. Nothing to check when no dependency merge conflicted.
    pub fn check_merge_resolution(&self, committed: bool) -> Result<(), FailureCode> {
        let Some(resolution) = &self.merge_resolution else {
            return Ok(());
        };
        let repair = |detail: String| {
            v1_fail(
                "dependency_merge_conflict",
                &format!("Dependency merge conflict; requires repair: {detail}"),
            )
        };
        if committed {
            let heads = std::iter::once(&resolution.head).chain(resolution.remaining.iter());
            for head in heads {
                if !self.git.is_ancestor(&self.path, head, "HEAD")? {
                    return Err(repair("the result leaves out an earlier step's change".into()));
                }
            }
            return Ok(());
        }
        let unmerged = self
            .git
            .try_git(&self.path, &["diff", "--name-only", "--diff-filter=U"])?
            .lines();
        let mut names: Vec<String> = Vec::new();
        for name in resolution.conflicts.iter().cloned().chain(unmerged) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let mut marked: Vec<String> = Vec::new();
        for name in names {
            let file = self.path.join(&name);
            let Ok(meta) = std::fs::symlink_metadata(&file) else {
                continue;
            };
            if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&file)
                && bytes
                    .split(|b| *b == b'\n')
                    .any(|line| line.starts_with(b"<<<<<<< ") || line.starts_with(b">>>>>>> "))
            {
                marked.push(name);
            }
        }
        if marked.is_empty() {
            return Ok(());
        }
        let text = self.git.redacted(&marked.join(", "));
        Err(repair(format!(
            "conflict markers remain in {}",
            text.chars().take(1000).collect::<String>()
        )))
    }
}

/// DEST-UPDATE-01: the most file names [`Checkout::touched_since`] lists.
pub const TOUCHED_LIMIT: usize = 100;

/// The files changed since a snapshot of the worktree ([`Checkout::touched_since`]): names only, sorted, at most
/// [`TOUCHED_LIMIT`], with how many there are in all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touched {
    pub files: Vec<String>,
    pub total: usize,
    pub truncated: bool,
}

impl Checkout {
    /// DEST-UPDATE-01: a tree of the worktree as it is now (every file but the ignored ones and the dependency
    /// links, as the step's own commit takes them), written through a temporary index, so the worktree's index keeps
    /// its conflict state for the agent. The temporary index starts as a copy of the real one, so Git re-hashes only
    /// the files that changed, not the whole worktree. Taken right after an apply that left conflicts, so
    /// [`Checkout::touched_since`] names the files the agent changed.
    pub fn snapshot_tree(&self) -> Result<String, FailureCode> {
        let index = self.git_dir().join("kordlet-update-snapshot.index");
        let lock = self.git_dir().join("kordlet-update-snapshot.index.lock");
        let clear = || {
            let _ = std::fs::remove_file(&index);
            let _ = std::fs::remove_file(&lock);
        };
        clear();
        let timeout = Duration::from_secs(120);
        let tree = (|| {
            let real = self.git_dir().join("index");
            let copied =
                std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_file()) && std::fs::copy(&real, &index).is_ok();
            if !copied {
                self.git
                    .run_on_index(&self.path, &index, &["read-tree", "HEAD"], timeout)?;
            }
            let mut add = vec!["add", "--all", "--", "."];
            if self.dependency_enabled {
                add.extend(DEPENDENCY_EXCLUDES);
            }
            self.git.run_on_index(&self.path, &index, &add, timeout)?;
            let out = self.git.run_on_index(&self.path, &index, &["write-tree"], timeout)?;
            Ok(out.text().trim().to_string())
        })();
        clear();
        tree
    }

    /// DEST-UPDATE-01: the files whose content differs between a [`Checkout::snapshot_tree`] and `HEAD`: what was
    /// changed after the snapshot, wherever in each file. Names only: no line of the change leaves the worktree.
    pub fn touched_since(&self, tree: &str) -> Result<Touched, FailureCode> {
        let tree = revision(tree)?;
        let out = self.git.run(
            &self.path,
            &["diff", "--name-only", "--no-renames", "-z", &tree, "HEAD"],
            Duration::from_secs(120),
        )?;
        let mut files: Vec<String> = out
            .stdout
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        files.sort();
        files.dedup();
        let total = files.len();
        files.truncate(TOUCHED_LIMIT);
        Ok(Touched {
            truncated: total > files.len(),
            files,
            total,
        })
    }
}
