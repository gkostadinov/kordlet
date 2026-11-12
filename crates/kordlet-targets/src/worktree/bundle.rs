//! Git bundles as the unit a step hands to the next: the artifact source seam, download and digest verification of
//! the bundles a step depends on, the merge of their heads into the new worktree, upload of a step's own result,
//! and the commit that keeps unfinished work.
//!
//! Ported from `swarmhub/worker.py` `_workspace` (bundle part, `:1043-1161`), `_upload_bundle` (`:1186-1206`) and
//! `_keep_unfinished` (`:1256-1271`). The artifact transport is a seam (`ArtifactSource`): the controller client
//! decodes the payload, so a bad encoding is the transport's `artifact_invalid`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::FailureCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::checkout::{
    Checkout, DEPENDENCY_EXCLUDES, Git, JobSpec, MergeResolution, Workspace, identifier, revision, v1_fail,
};

/// A bundle may hold at most 20 MiB; larger assets belong in enrolled artifact storage.
pub const MAX_BUNDLE: usize = 20 * 1024 * 1024;

/// An artifact as the controller serves it, already decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: String,
    pub run_id: String,
    pub project: String,
    pub sha256: String,
    pub suffix: String,
    pub data: Vec<u8>,
}

/// What the controller says about an uploaded artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedArtifact {
    pub id: String,
    pub run_id: String,
    pub sha256: String,
}

/// Where bundles come from and go to. The worker's controller client implements it; tests use a map.
pub trait ArtifactSource {
    /// Downloads an artifact of the job's run.
    fn fetch(&self, id: &str) -> Result<Artifact, FailureCode>;
    /// Uploads a step's own bundle under the job's lease.
    fn upload(&self, job: &JobSpec, name: &str, data: &[u8]) -> Result<UploadedArtifact, FailureCode>;
}

/// The bundle a step uploaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleEvidence {
    pub id: String,
    pub sha256: String,
    pub head: String,
    pub base_commit: String,
}

/// What a step reports about its Git result: where it started, where it ended, and the bundle between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitEvidence {
    pub base_commit: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<BundleEvidence>,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Writes bytes into `<state>/<dir>/<name>` privately and returns the path.
pub(crate) fn stash(state: &Path, dir: &[&str], name: &str, bytes: &[u8]) -> Result<PathBuf, FailureCode> {
    let mut folder = state.to_path_buf();
    folder.extend(dir);
    kordlet_proc::private_dir(&folder).map_err(|e| super::checkout::checkout_failed(&e.to_string()))?;
    let path = folder.join(name);
    kordlet_proc::atomic_write(&path, bytes, true).map_err(|e| super::checkout::checkout_failed(&e.to_string()))?;
    Ok(path)
}

/// Verifies a bundle file against the repository at `cwd` and checks that it carries `head`. A bundle Git refuses is
/// `artifact_invalid`; one that lacks its declared head is `source_mismatch`.
pub(crate) fn verify_bundle(git: &Git, cwd: &Path, bundle: &Path, head: &str, what: &str) -> Result<(), FailureCode> {
    let file = super::checkout::path_arg(bundle);
    if !git.try_git(cwd, &["bundle", "verify", &file])?.ok() {
        return Err(v1_fail("artifact_invalid", &format!("{what} could not be verified")));
    }
    let listed = git.git(cwd, &["bundle", "list-heads", &file])?;
    if !listed.lines().iter().any(|line| line.split(' ').next() == Some(head)) {
        return Err(v1_fail(
            "source_mismatch",
            &format!("{what} does not contain its declared head"),
        ));
    }
    Ok(())
}

impl Workspace {
    /// Downloads, verifies and merges the bundles a job depends on into the fresh worktree at `path`.
    ///
    /// Parallel steps can change the same lines. An implementation step resolves that merge itself: the first
    /// conflicting head and the heads after it are recorded in the returned `MergeResolution` for the agent. A
    /// conflict elsewhere, or with an exact commit pinned, is a failure and the merge is aborted.
    pub(crate) fn import_bundles(
        &self,
        job: &JobSpec,
        path: &Path,
        base: &str,
        artifacts: &dyn ArtifactSource,
    ) -> Result<Option<MergeResolution>, FailureCode> {
        let spec = &job.workspace;
        if spec.bundles.len() > 24 {
            return Err(v1_fail("artifact_invalid", "Invalid workspace bundles"));
        }
        let mut imported: Vec<String> = Vec::new();
        let mut resolution: Option<MergeResolution> = None;
        for metadata in &spec.bundles {
            let artifact_id = identifier(&metadata.id, "artifact id")?;
            let head = revision(&metadata.head)?;
            if metadata.base_commit != base {
                return Err(v1_fail(
                    "source_mismatch",
                    "Dependency bundle has a different base commit",
                ));
            }
            if imported.contains(&head) {
                continue;
            }
            let response = artifacts.fetch(&artifact_id)?;
            if !is_sha256(&metadata.sha256) {
                return Err(v1_fail("checksum_mismatch", "Invalid bundle digest"));
            }
            let size_ok = (1..=MAX_BUNDLE).contains(&response.data.len());
            if !size_ok || sha256_hex(&response.data) != metadata.sha256 || response.sha256 != metadata.sha256 {
                return Err(v1_fail(
                    "checksum_mismatch",
                    "Dependency bundle checksum or size mismatch",
                ));
            }
            if response.run_id != job.run_id || response.project != job.project {
                return Err(v1_fail("reference_mismatch", "Dependency bundle is outside this run"));
            }
            let bundle = stash(
                &self.cfg.state,
                &["bundles"],
                &format!("{}.bundle", metadata.sha256),
                &response.data,
            )?;
            verify_bundle(&self.git, path, &bundle, &head, "Dependency bundle")?;
            self.git.git(
                path,
                &["fetch", "--no-tags", &super::checkout::path_arg(&bundle), &head],
            )?;
            if !self.git.is_ancestor(path, base, &head)? {
                return Err(v1_fail(
                    "source_mismatch",
                    "Dependency head does not descend from run base",
                ));
            }
            if let Some(open) = resolution.as_mut() {
                open.remaining.push(head.clone());
                imported.push(head);
                continue;
            }
            let merged = self.git.try_git(path, &["merge", "--no-edit", &head])?;
            if !merged.ok() {
                let conflicts = self
                    .git
                    .try_git(path, &["diff", "--name-only", "--diff-filter=U"])?
                    .text()
                    .to_string();
                if job.stage == "implement" && !conflicts.is_empty() && spec.expected_commit.is_none() {
                    resolution = Some(MergeResolution {
                        head: head.clone(),
                        conflicts: conflicts.lines().take(100).map(str::to_string).collect(),
                        remaining: Vec::new(),
                    });
                    imported.push(head);
                    continue;
                }
                let _ = self.git.try_git(path, &["merge", "--abort"]);
                return Err(v1_fail(
                    "dependency_merge_conflict",
                    &format!(
                        "Dependency merge conflict; requires repair: {}",
                        conflicts.chars().take(1000).collect::<String>()
                    ),
                ));
            }
            imported.push(head);
        }
        Ok(resolution)
    }
}

impl Checkout {
    /// Bundles what the step committed since the run base and uploads it. Nothing is uploaded when the step added
    /// no commit. History that does not descend from the base is refused, as is a bundle over 20 MiB.
    pub fn upload_bundle(&self, artifacts: &dyn ArtifactSource) -> Result<GitEvidence, FailureCode> {
        let head = self.head()?;
        let mut evidence = GitEvidence {
            base_commit: self.base.clone(),
            head: head.clone(),
            bundle: None,
        };
        if head == self.base {
            return Ok(evidence);
        }
        if !self.git.is_ancestor(&self.path, &self.base, &head)? {
            return Err(v1_fail(
                "source_mismatch",
                "Implementation changed Git history outside its run base",
            ));
        }
        let folder = self.state.join("bundles");
        kordlet_proc::private_dir(&folder).map_err(|e| super::checkout::checkout_failed(&e.to_string()))?;
        let output = folder.join(format!("{}.bundle", self.job.id));
        self.git.git(
            &self.path,
            &[
                "bundle",
                "create",
                &super::checkout::path_arg(&output),
                &format!("{}..HEAD", self.base),
            ],
        )?;
        let raw = std::fs::read(&output).map_err(|e| super::checkout::checkout_failed(&e.to_string()))?;
        if raw.len() > MAX_BUNDLE {
            return Err(v1_fail(
                "artifact_invalid",
                "Git bundle exceeds 20 MiB; use enrolled artifact storage for large assets",
            ));
        }
        let uploaded = artifacts.upload(&self.job, &format!("{}.bundle", self.job.id), &raw)?;
        let digest = sha256_hex(&raw);
        if uploaded.sha256 != digest || uploaded.run_id != self.job.run_id {
            return Err(v1_fail(
                "checksum_mismatch",
                "Controller did not confirm uploaded bundle",
            ));
        }
        evidence.bundle = Some(BundleEvidence {
            id: identifier(&uploaded.id, "artifact id")?,
            sha256: digest,
            head,
            base_commit: self.base.clone(),
        });
        Ok(evidence)
    }

    /// Records what an implementation step finished before it ran out of time, so its retry continues from there.
    ///
    /// Unresolved conflicts and conflict markers are never kept. Returns the evidence of the kept commit, or none
    /// when there was nothing to keep.
    pub fn keep_unfinished(&self, artifacts: &dyn ArtifactSource) -> Result<Option<GitEvidence>, FailureCode> {
        let git = &self.git;
        if git
            .try_git(&self.path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?
            .ok()
            || !git
                .try_git(&self.path, &["diff", "--name-only", "--diff-filter=U"])?
                .text()
                .is_empty()
        {
            return Ok(None);
        }
        let mut add = vec!["add", "--all", "--", "."];
        if self.dependency_enabled {
            add.extend(DEPENDENCY_EXCLUDES);
        }
        git.git(&self.path, &add)?;
        let markers = git.try_git(&self.path, &["grep", "--cached", "-l", "-E", "^(<<<<<<<|>>>>>>>) "])?;
        let staged_clean = git.try_git(&self.path, &["diff", "--cached", "--quiet"])?.ok();
        if markers.ok() || staged_clean {
            return Ok(None);
        }
        git.run(
            &self.path,
            &["commit", "-m", &format!("Kordlet: {} (unfinished)", self.job.id)],
            Duration::from_secs(45),
        )?;
        Ok(Some(self.upload_bundle(artifacts)?))
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! An in-memory artifact source for the tests of this module tree.

    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Default)]
    pub struct MemoryArtifacts {
        pub items: Mutex<BTreeMap<String, Artifact>>,
    }

    impl MemoryArtifacts {
        pub fn put(&self, id: &str, job: &JobSpec, data: Vec<u8>) -> String {
            let sha256 = sha256_hex(&data);
            self.items.lock().unwrap().insert(
                id.to_string(),
                Artifact {
                    id: id.to_string(),
                    run_id: job.run_id.clone(),
                    project: job.project.clone(),
                    sha256: sha256.clone(),
                    suffix: ".bundle".into(),
                    data,
                },
            );
            sha256
        }
    }

    impl ArtifactSource for MemoryArtifacts {
        fn fetch(&self, id: &str) -> Result<Artifact, FailureCode> {
            self.items
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| v1_fail("artifact_missing", id))
        }
        fn upload(&self, job: &JobSpec, name: &str, data: &[u8]) -> Result<UploadedArtifact, FailureCode> {
            let id = format!("art-{name}");
            let sha256 = self.put(&id, job, data.to_vec());
            Ok(UploadedArtifact {
                id,
                run_id: job.run_id.clone(),
                sha256,
            })
        }
    }
}
