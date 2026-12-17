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

pub use kordlet_types::link::idea_branch_ok;
use kordlet_types::link::{PUBLISH_IDEA_BRANCH as IDEA_BRANCH, PUBLISH_IDEA_PULL_REQUEST as IDEA_PULL_REQUEST};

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
/// PR-BRANCH-OCCUPIED-01: a source branch that already holds other work on GitHub (a different head, or a pull
/// request of another run), so nothing was pushed; the controller publishes from the next free name instead.
pub const OCCUPIED_RECEIPT: &str = "merge-branch-occupied.json";
/// NEW-TARGET-BRANCH-01: a destination branch that was missing and now exists at the head of the branch it was created
/// from, as GitHub shows it: `{target_branch, from_branch, commit, observed_at, verified_via}`.
pub const CREATED_RECEIPT: &str = "merge-branch-created.json";
/// NEW-TARGET-BRANCH-01: the variable that names the branch a missing destination is created from (the default
/// branch, which `KORDLET_DEFAULT_BRANCH` names too).
pub const CREATE_TARGET_FROM_ENV: &str = "KORDLET_CREATE_TARGET_FROM";

/// EMPTY-TARGET-PR-01: the variable that asks for a publication that only opens a pull request.
pub const PUBLISH_MODE_ENV: &str = "KORDLET_PUBLISH_MODE";
/// Its one value.
pub const PULL_REQUEST_ONLY: &str = "pull_request_only";
/// IDEAS-01: the variables of an idea's finish publication: the pull request's title and description, and whether
/// the worker merges it once its checks passed (`1`). Its push only fast-forwards the idea branch, so it names no
/// head the push may replace.
pub const PR_TITLE_ENV: &str = "KORDLET_PR_TITLE";
pub const PR_BODY_ENV: &str = "KORDLET_PR_BODY";
pub const PR_AUTO_MERGE_ENV: &str = "KORDLET_PR_AUTO_MERGE";
/// IDEAS-01: the idea branch head the controller recorded for a landing (empty before the first card lands): the
/// branch must be absent while it is empty, and descend from it otherwise.
pub const IDEA_HEAD_ENV: &str = "KORDLET_IDEA_HEAD";
/// PR-BRANCH-NAME-01: the variable that names the publication's source branch.
pub const SOURCE_BRANCH_ENV: &str = "KORDLET_SOURCE_BRANCH";
/// The source branch of a run that stores no readable name.
pub const RUN_SOURCE_PREFIX: &str = "codex/kordlet/";
/// The prefix of a run's readable source branch.
pub const READABLE_SOURCE_PREFIX: &str = "kordlet/";

/// PR-BRANCH-NAME-01: a source branch a publication may push: the run's own `codex/kordlet/<run id>`, or a readable
/// `kordlet/` name of lowercase ASCII words joined by `-` (at most 64 characters), as the controller stores it.
pub fn source_branch_ok(name: &str, run_id: &str) -> bool {
    if name == format!("{RUN_SOURCE_PREFIX}{run_id}") {
        return true;
    }
    let Some(slug) = name.strip_prefix(READABLE_SOURCE_PREFIX) else {
        return false;
    };
    name.len() <= 64
        && !slug.is_empty()
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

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
    /// The source branch of the publication: the run's readable `kordlet/<words>` name when the worker passes it
    /// (`KORDLET_SOURCE_BRANCH`, PR-BRANCH-NAME-01), else `codex/kordlet/<run id>`.
    pub source: String,
    /// EMPTY-TARGET-PR-01: push the tested head to `source` and open (or find) its pull request into `target`, and
    /// merge nothing (`KORDLET_PUBLISH_MODE=pull_request_only`).
    pub pull_request_only: bool,
    /// IDEAS-01: an idea publication (`KORDLET_PUBLISH_MODE` `idea_branch` or `idea_pull_request`).
    pub idea: Option<IdeaPublication>,
    /// NEW-TARGET-BRANCH-01: create the destination at this branch's head (the default branch) when it is missing,
    /// before publishing (`KORDLET_CREATE_TARGET_FROM`); an existing destination is never moved. Only a merge that
    /// starts its publication: never an idea, pull-request-only or resumed one.
    pub create_from: Option<String>,
    pub evidence: PathBuf,
    /// Require strict protection on the destination (`--allow-unprotected` turns it off).
    pub require_protection: bool,
}

fn blocked(text: &str) -> MergeBlocked {
    MergeBlocked(text.to_string())
}

/// IDEAS-01: what an idea publication does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdeaPublication {
    /// Land the tested head in the idea branch (`target`): create it, fast-forward it, or merge onto its moved head.
    /// `recorded` is the head the controller recorded for the idea: `None` lands only on an absent branch, a head
    /// only on a branch that descends from it, so a branch of another publication that took the name is never used.
    Branch { recorded: Option<String> },
    /// Fast-forward the idea branch (`source`) to the tested head (never replace it), open or update its pull request
    /// into `target`, and, with `auto_merge`, merge it (squash) once its checks passed and every merge check holds.
    PullRequest {
        title: String,
        body: String,
        auto_merge: bool,
    },
}

/// One line of at most `limit` characters, without control characters.
fn one_line(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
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
        let mode = get(PUBLISH_MODE_ENV);
        let pull_request_only = match mode.as_str() {
            "" | IDEA_BRANCH | IDEA_PULL_REQUEST => false,
            PULL_REQUEST_ONLY => true,
            _ => return Err(blocked("Unknown publication mode")),
        };
        let idea = match mode.as_str() {
            IDEA_BRANCH => {
                let recorded = Some(get(IDEA_HEAD_ENV)).filter(|h| !h.is_empty());
                if recorded.as_deref().is_some_and(|h| !is_revision(h)) {
                    return Err(blocked("Invalid recorded idea branch head"));
                }
                Some(IdeaPublication::Branch { recorded })
            }
            IDEA_PULL_REQUEST => {
                let title = one_line(&get(PR_TITLE_ENV), 200);
                let body: String = get(PR_BODY_ENV).chars().take(16_000).collect();
                if title.is_empty() || body.trim().is_empty() {
                    return Err(blocked("An idea pull request needs its title and description"));
                }
                Some(IdeaPublication::PullRequest {
                    title,
                    body,
                    auto_merge: get(PR_AUTO_MERGE_ENV) == "1",
                })
            }
            _ => None,
        };
        if idea.is_some() && (direct || expected_pr.is_some()) {
            return Err(blocked(
                "An idea publication never pushes directly or resumes a pending one",
            ));
        }
        if matches!(idea, Some(IdeaPublication::Branch { .. }))
            && (!idea_branch_ok(&target) || (!default_branch.is_empty() && default_branch == target))
        {
            return Err(blocked(
                "An idea branch publication needs an idea branch other than the default branch",
            ));
        }
        if pull_request_only && direct {
            return Err(blocked(
                "A pull-request-only publication never pushes to its destination",
            ));
        }
        let create_from = Some(get(CREATE_TARGET_FROM_ENV)).filter(|b| !b.is_empty());
        if let Some(from) = &create_from
            && (idea.is_some()
                || pull_request_only
                || expected_pr.is_some()
                || *from != default_branch
                || *from == target
                || super::github::branch_name(from).is_none())
        {
            return Err(blocked(
                "A destination branch is created only from the default branch, by a merge that starts its publication",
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
        let idea_pull_request = matches!(idea, Some(IdeaPublication::PullRequest { .. }));
        let source = match get(SOURCE_BRANCH_ENV).as_str() {
            "" if !idea_pull_request => format!("{RUN_SOURCE_PREFIX}{run_id}"),
            name if idea_pull_request && idea_branch_ok(name) => name.to_string(),
            name if !idea_pull_request && source_branch_ok(name, &run_id) => name.to_string(),
            _ => return Err(blocked("Invalid publication source branch")),
        };
        if source == target {
            return Err(blocked("Invalid publication source branch"));
        }
        let evidence = PathBuf::from(get("KORDLET_EVIDENCE_DIR"));
        let private_dir = evidence.is_absolute()
            && std::fs::symlink_metadata(&evidence).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if !private_dir {
            return Err(blocked("A private worker evidence directory is required"));
        }
        Ok(MergeSpec {
            source,
            pull_request_only,
            idea,
            create_from,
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

/// EMPTY-TARGET-PR-01: the proof of a publication that only opened a pull request: GitHub holds an open, unmerged pull
/// request of the source branch at the tested head into the destination, and nothing was merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestReceipt {
    pub pull_request_opened: bool,
    pub merged: bool,
    pub method: String,
    pub target_branch: String,
    pub head: String,
    pub source_branch: String,
    pub pr_number: u64,
    pub pr_url: String,
}

impl PullRequestReceipt {
    /// The receipt the worker reports (`merge-result.json`).
    pub fn to_v1(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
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
    /// EMPTY-TARGET-PR-01: the pull request is open and nothing was merged.
    Opened(PullRequestReceipt),
    Pending(PendingPublication),
    CiFailed(CiFailure),
    /// IDEAS-01: the tested head landed in the idea branch (`direct_push`, also `created`, or `idea_merge`), or the
    /// idea's pull request is open and not merged yet (`idea_pull_request`): the receipt in its v1 shape.
    Idea(Value),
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

    // PR-BRANCH-NAME-01 and EMPTY-TARGET-PR-01: the worker names the source branch and asks for a pull request only;
    // anything else it might pass is refused before anything is pushed.
    #[test]
    fn a_request_names_its_source_branch_and_may_only_open_a_pull_request() {
        let dir = tempfile::tempdir().expect("dir");
        let with = |pairs: &[(&str, &str)]| {
            let mut env = env(dir.path());
            for (k, v) in pairs {
                env.insert(k.to_string(), v.to_string());
            }
            MergeSpec::from_env(&env, true)
        };
        let spec = with(&[]).expect("valid");
        assert!(!spec.pull_request_only);
        let named = with(&[
            (SOURCE_BRANCH_ENV, "kordlet/fix-the-parser-2"),
            (PUBLISH_MODE_ENV, PULL_REQUEST_ONLY),
        ])
        .expect("valid");
        assert_eq!(named.source, "kordlet/fix-the-parser-2");
        assert!(named.pull_request_only);
        assert_eq!(
            with(&[(SOURCE_BRANCH_ENV, "codex/kordlet/run-1")])
                .expect("valid")
                .source,
            "codex/kordlet/run-1"
        );
        for bad in [
            "codex/kordlet/run-2",
            "kordlet/Fix",
            "kordlet/fix--it",
            "kordlet/fix/it",
            "kordlet/-fix",
            "main",
            "refs/heads/kordlet/fix",
        ] {
            assert!(with(&[(SOURCE_BRANCH_ENV, bad)]).is_err(), "{bad}");
        }
        assert!(with(&[(PUBLISH_MODE_ENV, "merge")]).is_err());
        assert!(
            with(&[
                (PUBLISH_MODE_ENV, PULL_REQUEST_ONLY),
                ("KORDLET_MERGE_METHOD", "direct"),
                ("KORDLET_DEFAULT_BRANCH", "trunk")
            ])
            .is_err()
        );
        let receipt = PullRequestReceipt {
            pull_request_opened: true,
            merged: false,
            method: PULL_REQUEST_ONLY.into(),
            target_branch: "main".into(),
            head: HEAD.into(),
            source_branch: "kordlet/fix".into(),
            pr_number: 3,
            pr_url: "https://github.com/acme/demo/pull/3".into(),
        };
        let v1 = receipt.to_v1();
        assert_eq!(
            (
                v1["pull_request_opened"].clone(),
                v1["merged"].clone(),
                v1["method"].clone()
            ),
            (json!(true), json!(false), json!("pull_request_only"))
        );
        assert_eq!(v1["source_branch"], "kordlet/fix");
    }

    // NEW-TARGET-BRANCH-01: a missing destination is created only from the default branch the request also names,
    // by a merge that starts its publication.
    #[test]
    fn a_destination_is_created_only_from_the_named_default_branch_by_a_starting_merge() {
        let dir = tempfile::tempdir().expect("dir");
        let with = |pairs: &[(&str, &str)]| {
            let mut env = env(dir.path());
            env.insert("KORDLET_TARGET_BRANCH".into(), "releases/v1.8.0".into());
            for (k, v) in pairs {
                env.insert(k.to_string(), v.to_string());
            }
            MergeSpec::from_env(&env, true)
        };
        assert_eq!(with(&[]).expect("valid").create_from, None);
        let create = [(CREATE_TARGET_FROM_ENV, "main"), ("KORDLET_DEFAULT_BRANCH", "main")];
        assert_eq!(with(&create).expect("valid").create_from.as_deref(), Some("main"));
        for extra in [
            vec![("KORDLET_DEFAULT_BRANCH", "trunk")],
            vec![
                (CREATE_TARGET_FROM_ENV, "releases/v1.8.0"),
                ("KORDLET_DEFAULT_BRANCH", "releases/v1.8.0"),
            ],
            vec![(PUBLISH_MODE_ENV, PULL_REQUEST_ONLY)],
            vec![("KORDLET_PUBLICATION_PR_NUMBER", "12")],
        ] {
            let mut pairs = create.to_vec();
            pairs.extend(extra.iter().copied());
            assert!(with(&pairs).is_err(), "{extra:?} was accepted");
        }
        assert!(
            with(&[(CREATE_TARGET_FROM_ENV, "main")]).is_err(),
            "the default branch must be named"
        );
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
