//! The merge helper's data: the validated request, the private receipts and the receipt of a publication.
//!
//! A request comes from the trusted worker (the `KORDLET_*` variables of v1), never from model text. Its identity
//! checks are strict: an exact tested head and base of 40 hexadecimal digits, an `owner/name` repository, a durable run
//! identifier and an enrolled destination branch. Receipts go to a private evidence directory by atomic write.
//!
//! Ported from `scripts/merge_github_pr.py:93-125` (the constructor), `:137-143` (`receipt`) and the receipt shapes of
//! `:327-442`.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ci_diag::CiFailure;
use super::github::MergeBlocked;
use crate::worktree::checkout::is_revision;

/// The receipt of a completed publication.
pub const RESULT_RECEIPT: &str = "merge-result.json";
/// A pull request that waits for its checks.
pub const PENDING_RECEIPT: &str = "merge-pending.json";
/// The diagnosis of failed checks.
pub const CI_FAILED_RECEIPT: &str = "merge-ci-failed.json";
/// A destination that moved before anything was pushed.
pub const MOVED_RECEIPT: &str = "merge-destination-moved.json";
/// How far a publication got.
pub const PROGRESS_RECEIPT: &str = "merge-progress.json";

/// The repository name rule: `owner/name`, no `.` or `..` part.
pub fn repo_ok(repo: &str) -> bool {
    let part_ok = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    match repo.split_once('/') {
        Some((owner, name)) => {
            part_ok(owner) && part_ok(name) && ![owner, name].contains(&".") && ![owner, name].contains(&"..")
        }
        None => false,
    }
}

/// What a publication is asked to do, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSpec {
    pub repo: String,
    /// The exact tested head.
    pub head: String,
    /// The destination head the tests ran against.
    pub base: String,
    pub target: String,
    pub run_id: String,
    pub title: String,
    /// The pull request a pending publication already recorded.
    pub expected_pr: Option<u64>,
    pub ci_autofix: bool,
    /// Push the tested head straight to a non-default enrolled branch.
    pub direct: bool,
    pub default_branch: String,
    /// `codex/kordlet/<run id>`: the only source branch a publication uses.
    pub source: String,
    pub evidence: PathBuf,
    /// Require strict protection on the destination (`--allow-unprotected` turns it off).
    pub require_protection: bool,
}

fn blocked(text: &str) -> MergeBlocked {
    MergeBlocked(text.to_string())
}

impl MergeSpec {
    /// Reads and validates the `KORDLET_*` variables the worker sets for a publication.
    pub fn from_env(env: &BTreeMap<String, String>, require_protection: bool) -> Result<MergeSpec, MergeBlocked> {
        let get = |key: &str| env.get(key).cloned().unwrap_or_default();
        let repo = get("KORDLET_GITHUB_REPO");
        let head = get("KORDLET_EXPECTED_COMMIT");
        let base = get("KORDLET_BASE_COMMIT");
        let target = get("KORDLET_TARGET_BRANCH");
        let run_id = get("KORDLET_RUN_ID");
        let title = env
            .get("KORDLET_TASK_TITLE")
            .map_or("Kordlet implementation", String::as_str)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(180)
            .collect::<String>();
        let pr = get("KORDLET_PUBLICATION_PR_NUMBER");
        let expected_pr = if pr.is_empty() {
            None
        } else if pr.len() <= 12 && !pr.starts_with('0') && pr.chars().all(|c| c.is_ascii_digit()) {
            pr.parse::<u64>().ok()
        } else {
            return Err(blocked("Invalid trusted pending pull request identity"));
        };
        let direct = get("KORDLET_MERGE_METHOD") == "direct";
        let default_branch = get("KORDLET_DEFAULT_BRANCH");
        if direct && (default_branch.is_empty() || default_branch == target || expected_pr.is_some()) {
            return Err(blocked(
                "The default branch and known pull requests are merged only through a pull request",
            ));
        }
        if !repo_ok(&repo) {
            return Err(blocked("A trusted GitHub repository is required"));
        }
        if !is_revision(&head) || !is_revision(&base) {
            return Err(blocked("Exact tested head and base are required"));
        }
        let id_ok = (1..=96).contains(&run_id.len())
            && run_id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if !id_ok {
            return Err(blocked("Invalid durable run identifier"));
        }
        if target.is_empty() {
            return Err(blocked("Invalid enrolled destination branch"));
        }
        let evidence = PathBuf::from(get("KORDLET_EVIDENCE_DIR"));
        let private_dir = evidence.is_absolute()
            && std::fs::symlink_metadata(&evidence).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if !private_dir {
            return Err(blocked("A private worker evidence directory is required"));
        }
        Ok(MergeSpec {
            source: format!("codex/kordlet/{run_id}"),
            repo,
            head,
            base,
            target,
            run_id,
            title,
            expected_pr,
            ci_autofix: get("KORDLET_CI_AUTOFIX") == "1",
            direct,
            default_branch,
            evidence,
            require_protection,
        })
    }

    /// The address of a pull request.
    pub fn pr_url(&self, number: u64) -> String {
        format!("https://github.com/{}/pull/{number}", self.repo)
    }
}

/// The private evidence directory a publication writes its receipts to.
#[derive(Debug, Clone)]
pub struct Evidence {
    dir: PathBuf,
}

impl Evidence {
    pub fn new(dir: &Path) -> Evidence {
        Evidence { dir: dir.to_path_buf() }
    }

    /// Writes one receipt (owner-only, atomically, flushed to disk).
    pub fn write(&self, name: &str, value: &Value) -> Result<(), MergeBlocked> {
        let bytes = serde_json::to_vec(value).map_err(|_| blocked("The receipt could not be encoded"))?;
        kordlet_proc::atomic_write(&self.dir.join(name), &bytes, true)
            .map_err(|_| blocked("The private evidence receipt could not be written"))
    }

    /// Removes the pending receipt once the publication is final (a symlink there is left alone).
    pub fn clear_pending(&self) {
        let path = self.dir.join(PENDING_RECEIPT);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Reads a receipt, when it is a small regular file.
    pub fn read(&self, name: &str, max: u64) -> Option<Value> {
        let path = self.dir.join(name);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > max {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }
}

/// The proof of a completed publication: the destination holds a commit whose tree is the tested head's tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReceipt {
    pub merged: bool,
    pub target_branch: String,
    pub head: String,
    /// `direct_push` for a push without a pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub merge_commit: String,
    /// The tree of the tested head.
    pub tree: String,
    /// The tree of the commit the destination now holds, as the forge reports it.
    pub merged_tree: String,
}

impl MergeReceipt {
    /// The tree-equality proof: what was merged is exactly what was tested.
    pub fn tree_equal(&self) -> bool {
        !self.tree.is_empty() && self.tree == self.merged_tree
    }

    /// The receipt in v1's shape (`merge-result.json`).
    pub fn to_v1(&self) -> Value {
        let mut value = json!({
            "merged": self.merged, "target_branch": self.target_branch, "head": self.head,
            "merge_commit": self.merge_commit, "tree": self.tree,
        });
        if let Some(method) = &self.method {
            value["method"] = json!(method);
        }
        if let (Some(number), Some(url)) = (self.pr_number, &self.pr_url) {
            value["pr_number"] = json!(number);
            value["pr_url"] = json!(url);
        }
        value
    }
}

/// An exact open pull request that waits for its normal checks or reviews (`merge-pending.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPublication {
    pub pending: bool,
    pub pr_number: u64,
    pub pr_url: String,
    pub head: String,
    pub target_branch: String,
    pub phase: String,
}

/// How a publication ended without a block.
#[derive(Debug, Clone, PartialEq)]
pub enum Publication {
    /// The dry run checked the destination and changed nothing.
    DryRun(Value),
    Merged(MergeReceipt),
    Pending(PendingPublication),
    CiFailed(CiFailure),
}

/// What `publish` is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishOptions {
    pub dry_run: bool,
    /// How long to wait for a pull request to become mergeable (0 to 3600 s).
    pub wait: std::time::Duration,
    /// Record an exact open pull request that waits on checks instead of failing when the wait ends.
    pub defer_pending: bool,
}

impl Default for PublishOptions {
    fn default() -> Self {
        PublishOptions {
            dry_run: false,
            wait: std::time::Duration::from_secs(600),
            defer_pending: false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";

    pub(crate) fn env(dir: &Path) -> BTreeMap<String, String> {
        [
            ("KORDLET_GITHUB_REPO", "acme/demo"),
            ("KORDLET_EXPECTED_COMMIT", HEAD),
            ("KORDLET_BASE_COMMIT", BASE),
            ("KORDLET_TARGET_BRANCH", "main"),
            ("KORDLET_RUN_ID", "run-1"),
            ("KORDLET_EVIDENCE_DIR", &dir.to_string_lossy()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn a_request_needs_exact_identities_and_a_private_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let spec = MergeSpec::from_env(&env(dir.path()), true).expect("valid");
        assert_eq!(spec.source, "codex/kordlet/run-1");
        for (key, value) in [
            ("KORDLET_GITHUB_REPO", "acme/../demo"),
            ("KORDLET_EXPECTED_COMMIT", "abc"),
            ("KORDLET_RUN_ID", "-bad"),
            ("KORDLET_EVIDENCE_DIR", "relative"),
            ("KORDLET_PUBLICATION_PR_NUMBER", "012"),
            ("KORDLET_MERGE_METHOD", "direct"),
        ] {
            let mut bad = env(dir.path());
            bad.insert(key.to_string(), value.to_string());
            assert!(MergeSpec::from_env(&bad, true).is_err(), "{key}={value} was accepted");
        }
    }

    #[test]
    fn a_receipt_proves_the_tree_and_keeps_v1_s_shape() {
        let receipt = MergeReceipt {
            merged: true,
            target_branch: "main".into(),
            head: HEAD.into(),
            method: None,
            pr_number: Some(7),
            pr_url: Some("https://github.com/acme/demo/pull/7".into()),
            merge_commit: BASE.into(),
            tree: "t".repeat(40),
            merged_tree: "t".repeat(40),
        };
        assert!(receipt.tree_equal());
        let v1 = receipt.to_v1();
        assert_eq!(v1["pr_number"], 7);
        assert!(v1.get("merged_tree").is_none() && v1.get("method").is_none());
        let different = MergeReceipt {
            merged_tree: "u".repeat(40),
            ..receipt
        };
        assert!(!different.tree_equal());
    }
}
