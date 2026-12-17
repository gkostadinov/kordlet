//! The merge stage: what a worker enforces before it publishes a verified result, and how it confirms the publication.
//!
//! Before anything touches a remote, the worker's own enrollment and the controller's must agree: the enrolled commands,
//! the merge policy and repository, the destination branch, a pending publication's identity, and whether a direct push
//! to a non-default branch is enrolled in both. A publication then runs through the GitHub adapter
//! (`kordlet_targets::forge`), and the worker re-reads what GitHub says with its own read credential before it reports a
//! merge: a helper's receipt alone proves nothing. A destination that moved before anything was pushed is reported as
//! `destination_changed` once GitHub confirms it, so the controller can integrate the newer destination and retest.
//!
//! A step of a card without a target branch only opens a pull request (EMPTY-TARGET-PR-01, `publish_mode`
//! `pull_request_only`): its destination is a branch the local enrollment syncs from rather than a merge branch, the
//! tested head goes to the run's own source branch (`publication_branch`, PR-BRANCH-NAME-01, else
//! `codex/kordlet/<run id>`), and the worker reports it only once GitHub shows that pull request open and unmerged.
//!
//! A card of an idea lands in its idea branch (IDEAS-01, `publish_mode` `idea_branch`): no pull request, the branch is
//! created, fast-forwarded or merged onto, and GitHub must show the result. The idea's finish step (`idea_pull_request`)
//! pushes the idea branch, opens its one pull request and, when the idea's auto-merge is on, merges it itself once its
//! checks passed; GitHub's own auto-merge is never turned on. An idea branch is never a default, merge or source branch
//! of either enrollment; it is a working branch like a run's own source branch.
//!
//! Ported from `swarmhub/worker.py:1396-1452` (enrollment checks), `:1463-1516` and `:1517-1590` (the helper's
//! environment, the receipts and their independent confirmation) and `:1617-1650` (`_destination_moved`).
//!
//! The stage needs facts a job does not carry (the worker's local enrollment, the verified checkout, the private
//! evidence directory, the commands runner and a health probe). The worker's startup supplies them once through
//! [`install_host`]; until then the stage fails closed. A project without a GitHub repository keeps v1's path: the
//! enrolled commands run through the host and must leave a bounded merge receipt.
//!
//! Differences from v1: the enrolled helper command is not executed (the native adapter replaces it, but the enrollment
//! must still list the same commands on both sides, and the flags it carries, `--allow-unprotected`, `--defer-pending`
//! and `--wait-seconds`, are read from it, and the wait options also from the command the worker's registry enrolls
//! for an `@adapter:` merge command, see [`adapter_commands`]); the independent re-verification of failed check rows that
//! `swarmhub/ci_recovery.py` does is limited to re-reading the exact open pull request.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kordlet_targets::deploy::HealthGet;
use kordlet_targets::forge::github::{
    Forge, Gh, GitHubForge, GitHubReader, MergeBlocked, ReadError, branch_name, quote,
};
use kordlet_targets::forge::merge::{
    CREATE_TARGET_FROM_ENV, CREATED_RECEIPT, Evidence, IDEA_HEAD_ENV, MOVED_RECEIPT, MergeSpec, OCCUPIED_RECEIPT,
    PR_AUTO_MERGE_ENV, PR_BODY_ENV, PR_TITLE_ENV, PUBLISH_MODE_ENV, PULL_REQUEST_ONLY, Publication, PublishOptions,
    RESULT_RECEIPT, RUN_SOURCE_PREFIX, SOURCE_BRANCH_ENV, idea_branch_ok, source_branch_ok,
};
use kordlet_types::link::{
    BRANCH_CREATED_KEY, CREATE_TARGET_FROM_KEY, IDEA_MERGE_METHOD, PUBLISH_IDEA_BRANCH, PUBLISH_IDEA_PULL_REQUEST,
};
use serde_json::{Map, Value, json};

use crate::run_loop::{Job, JobCtx, JobResult};

/// What a stage needs from the worker around it.
pub trait StageHost: Send + Sync {
    /// The worker's own enrollment of the job's project.
    fn local_enrollment(&self, job: &Job) -> Option<Value>;
    /// The verified checkout of the job.
    fn workspace(&self, job: &Job) -> Option<PathBuf>;
    /// The job's private evidence directory.
    fn evidence_dir(&self, job: &Job) -> std::io::Result<PathBuf>;
    /// Runs enrolled trusted commands (the sandboxed command runner) and reports how they ended.
    fn run_commands(
        &self,
        job: &Job,
        stage: &str,
        commands: &[Vec<String>],
        emit: &dyn Fn(&str, Value),
    ) -> CommandsOutcome;
    /// Secret values that never appear in a result.
    fn secrets(&self) -> Vec<String> {
        Vec::new()
    }
    /// The `gh` and Git runner for a checkout.
    fn gh(&self, workdir: &Path) -> Gh {
        Gh::new(workdir)
    }
    /// The health request.
    fn health_probe(&self) -> Arc<dyn HealthGet>;
    /// This node's identifier, which an environment's `health_from` may name.
    fn node_id(&self) -> String;
}

/// How a run of enrolled commands ended.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandsOutcome {
    pub ok: bool,
    /// The error class of a failure (`command_failed`, `timeout`, ...).
    pub error: Option<String>,
    pub summary: String,
    /// One record per command that ran.
    pub commands: Vec<Value>,
}

static HOST: OnceLock<Arc<dyn StageHost>> = OnceLock::new();

/// Supplies the facts the merge and deploy stages need. Only the first call counts.
pub fn install_host(host: Arc<dyn StageHost>) {
    let _ = HOST.set(host);
}

pub(crate) fn host() -> Option<Arc<dyn StageHost>> {
    HOST.get().cloned()
}

/// A job the worker refuses before it acts, with the v1 failure reason and category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub text: String,
    pub reason: &'static str,
    pub category: &'static str,
}

impl Refusal {
    pub(crate) fn new(text: &str) -> Refusal {
        Refusal {
            text: text.to_string(),
            reason: "authority_required",
            category: "configuration",
        }
    }

    pub(crate) fn integrity(text: &str, reason: &'static str) -> Refusal {
        Refusal {
            text: text.to_string(),
            reason,
            category: "integrity",
        }
    }

    /// The result of a job the worker would not run (v1's `_failure_result`).
    pub fn to_result(&self) -> JobResult {
        let mut extra = Map::new();
        extra.insert("error".into(), json!(self.reason));
        extra.insert(
            "data".into(),
            json!({"failure": {"category": self.category, "reason": self.reason, "repair_code": false}}),
        );
        JobResult {
            ok: false,
            summary: self.text.chars().take(2000).collect(),
            extra,
        }
    }
}

pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// The commands of one stage, when both enrollments list the same non-empty set.
pub(crate) fn enrolled_commands(local: &Value, remote: &Value, key: &str) -> Result<Vec<Vec<String>>, Refusal> {
    let mismatch = || Refusal::new("Controller commands do not exactly match the local project enrollment");
    let list = local
        .get(key)
        .and_then(Value::as_array)
        .filter(|l| !l.is_empty())
        .ok_or_else(mismatch)?;
    if remote.get(key) != local.get(key) {
        return Err(mismatch());
    }
    list.iter()
        .map(|argv| {
            argv.as_array()
                .and_then(|a| {
                    a.iter()
                        .map(|s| s.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .filter(|a| !a.is_empty())
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(mismatch)
}

/// What the enrollment checks decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub commands: Vec<Vec<String>>,
    pub target: String,
    pub head: String,
    pub base: String,
    /// The repository when the policy publishes through GitHub.
    pub repo: Option<String>,
    pub protected_policy: bool,
    pub direct: bool,
    pub default_branch: Option<String>,
    /// The pull request an earlier poll recorded.
    pub anchor: Option<u64>,
    /// The enrolled helper command's flags.
    pub flags: HelperFlags,
    /// EMPTY-TARGET-PR-01: open the pull request and merge nothing.
    pub pull_request_only: bool,
    /// PR-BRANCH-NAME-01: the run's readable source branch, when the controller named one.
    pub source: Option<String>,
    /// IDEAS-01: an idea publication.
    pub idea: Option<IdeaPlan>,
    /// NEW-TARGET-BRANCH-01: the branch (the default branch) a missing destination is created from first.
    pub create_from: Option<String>,
}

/// IDEAS-01: what an idea publication may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdeaPlan {
    /// `idea_branch` or `idea_pull_request`.
    pub mode: &'static str,
    /// The finish pull request's title and description (empty for `idea_branch`).
    pub title: String,
    pub body: String,
    /// Merge the finish pull request once its checks passed.
    pub auto_merge: bool,
    /// The idea branch head the controller recorded for a landing (`None` before the first card lands).
    pub recorded: Option<String>,
}

impl Plan {
    /// The source branch the publication pushes: the named one, else `codex/kordlet/<run id>`.
    fn source_branch(&self, job: &Value) -> String {
        self.source
            .clone()
            .unwrap_or_else(|| format!("{RUN_SOURCE_PREFIX}{}", text(job, "run_id").unwrap_or_default()))
    }
}

/// The flags of the enrolled helper command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HelperFlags {
    pub dry_run: bool,
    pub allow_unprotected: bool,
    pub defer_pending: bool,
    pub wait_seconds: Option<u64>,
}

impl HelperFlags {
    fn read(commands: &[Vec<String>]) -> HelperFlags {
        let mut flags = HelperFlags::default();
        for argv in commands {
            let mut parts = argv.iter();
            while let Some(part) = parts.next() {
                match part.as_str() {
                    "--dry-run" => flags.dry_run = true,
                    "--allow-unprotected" => flags.allow_unprotected = true,
                    "--defer-pending" => flags.defer_pending = true,
                    "--wait-seconds" => flags.wait_seconds = parts.next().and_then(|n| n.parse().ok()),
                    other => {
                        if let Some(n) = other.strip_prefix("--wait-seconds=") {
                            flags.wait_seconds = n.parse().ok();
                        }
                    }
                }
            }
        }
        flags
    }
}

/// The commands this worker's registry enrolls for the `@adapter:<name>` merge commands, such as the publication
/// grant's command a managed project's fixed `@adapter:github-merge` stands for. Only their wait options are read, and
/// only together (`--defer-pending`, with its `--wait-seconds`): then the merge opens the pull request and hands it to
/// the controller, which polls it every two minutes for up to three hours, where the adapter alone waited ten minutes
/// for its checks and then failed. An idea publication keeps the adapter's own handling, since the controller never
/// resumes a pending one, and a grant never loosens the protection the enrollment requires or turns a merge into a dry
/// run.
fn adapter_commands(commands: &[Vec<String>], local: &Value) -> Vec<Vec<String>> {
    commands
        .iter()
        .filter(|argv| argv.first().is_some_and(|a| a.starts_with("@adapter:")))
        .filter_map(|argv| crate::execute::command_stage::expand_command(argv, local).ok())
        .collect()
}

/// The enrollment checks of a merge job: the worker's enrollment and the controller's must agree.
pub fn enforce(job: &Value, local: &Value) -> Result<Plan, Refusal> {
    let remote = job.get("project_config").unwrap_or(&Value::Null);
    let commands = enrolled_commands(local, remote, "merge_commands")?;
    let target = job.get("target_branch").and_then(Value::as_str);
    let policy = |v: &Value| v.get("merge_policy").and_then(Value::as_str).map(str::to_string);
    let (local_policy, remote_policy) = (policy(local), policy(remote));
    if [&local_policy, &remote_policy]
        .iter()
        .any(|p| p.as_deref() == Some("never"))
    {
        return Err(Refusal::new("This project's isolation policy forbids merging"));
    }
    let is_pr = |p: &Option<String>| matches!(p.as_deref(), Some("protected_pr" | "pull_request"));
    let protected = is_pr(&local_policy) || is_pr(&remote_policy);
    let repo = text(local, "github_repo").filter(|r| !r.is_empty());
    if protected && (local_policy != remote_policy || repo.is_none() || repo != text(remote, "github_repo")) {
        return Err(Refusal::new(
            "Protected PR policy and repository must match both enrollments",
        ));
    }
    let enabled = |v: &Value| truthy(v.get("merge_enabled")) || truthy(v.get("auto_merge"));
    // EMPTY-TARGET-PR-01: a pull-request-only step merges nothing, so its destination need not be a merge branch: it
    // must be a branch the local enrollment syncs from (its default or a source branch), of a GitHub repository whose
    // pull request policy both enrollments share.
    let (pull_request_only, idea_mode) = match job.get("publish_mode") {
        None | Some(Value::Null) => (false, None),
        Some(Value::String(mode)) if mode == PULL_REQUEST_ONLY => (true, None),
        Some(Value::String(mode)) if mode == PUBLISH_IDEA_BRANCH => (false, Some(PUBLISH_IDEA_BRANCH)),
        Some(Value::String(mode)) if mode == PUBLISH_IDEA_PULL_REQUEST => (false, Some(PUBLISH_IDEA_PULL_REQUEST)),
        Some(_) => return Err(Refusal::new("Unknown publication mode")),
    };
    // IDEAS-01: an idea publishes through GitHub only, never resumes a pending pull request, and the finish pull
    // request merges only into an enrolled merge branch.
    let auto_merge = job.get("pr_auto_merge") == Some(&Value::Bool(true));
    if idea_mode.is_some() && (!protected || truthy(job.get("publication_pending"))) {
        return Err(Refusal::new(
            "An idea publication needs the same GitHub repository and pull request policy in both enrollments",
        ));
    }
    if pull_request_only && !protected {
        return Err(Refusal::new(
            "A pull request publication needs the same GitHub repository and pull request policy in both enrollments",
        ));
    }
    let source_branches = || -> Vec<&str> {
        let sync = local.get("source_sync").unwrap_or(&Value::Null);
        let mut list: Vec<&str> = sync
            .get("branches")
            .and_then(Value::as_array)
            .map(|b| b.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        list.extend(text(sync, "default_branch"));
        list.extend(text(local, "default_branch"));
        list
    };
    let merge_branch = |target: &str| {
        local
            .get("merge_branches")
            .and_then(Value::as_array)
            .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(target)))
    };
    // An idea branch is a working branch: never a default, merge or source branch of either enrollment, and one of
    // the project's live idea branches the controller sent with the step.
    let live_ideas = remote.get("idea_branches").and_then(Value::as_object);
    let listed = |name: &str| {
        live_ideas
            .and_then(|ideas| ideas.get(name))
            .is_some_and(|entry| !matches!(text(entry, "status"), Some("closed" | "merged")))
    };
    let idea_branch = |name: &str| {
        idea_branch_ok(name)
            && !merge_branch(name)
            && !source_branches().contains(&name)
            && text(remote, "default_branch") != Some(name)
            && text(remote, "base_ref") != Some(name)
            && listed(name)
    };
    let enrolled_branch = |target: &str| match idea_mode {
        Some(PUBLISH_IDEA_BRANCH) => idea_branch(target),
        Some(_) if !auto_merge => source_branches().contains(&target) || merge_branch(target),
        _ if pull_request_only => source_branches().contains(&target),
        _ => merge_branch(target),
    };
    let target = match target {
        Some(t)
            if enabled(local)
                && enabled(remote)
                && enrolled_branch(t)
                && !t.starts_with('-')
                && branch_name(t).is_some() =>
        {
            t
        }
        _ => return Err(Refusal::new("Merge destination is not authorized in local enrollment")),
    };
    let workspace = job.get("workspace").unwrap_or(&Value::Null);
    let head = text(workspace, "expected_commit").unwrap_or_default();
    let mut anchor = None;
    if let Some(pending) = job.get("publication_pending").filter(|v| !v.is_null()) {
        let number = pending
            .get("pr_number")
            .and_then(Value::as_u64)
            .filter(|n| (1..10u64.pow(12)).contains(n));
        let url = repo
            .zip(number)
            .map(|(r, n)| format!("https://github.com/{r}/pull/{n}"));
        let exact = pending.get("pending") == Some(&Value::Bool(true))
            && matches!(text(pending, "phase"), Some("waiting_checks" | "reconciling"))
            && text(pending, "head") == Some(head)
            && text(pending, "target_branch") == Some(target)
            && url.is_some()
            && text(pending, "pr_url") == url.as_deref();
        if !exact {
            return Err(Refusal::integrity(
                "Pending publication identity differs from the verified job",
                "reference_mismatch",
            ));
        }
        anchor = number;
    }
    // PR-BRANCH-NAME-01: the run's readable source branch, when the controller names one, in the only shape it stores.
    let run_id = text(job, "run_id").unwrap_or_default();
    let source = match job.get("publication_branch") {
        None | Some(Value::Null) if idea_mode != Some(PUBLISH_IDEA_PULL_REQUEST) => None,
        Some(Value::String(name)) if idea_mode == Some(PUBLISH_IDEA_PULL_REQUEST) => {
            if !idea_branch(name) || name == target {
                return Err(Refusal::integrity(
                    "Publication source branch is not a branch this run may publish from",
                    "reference_mismatch",
                ));
            }
            Some(name.clone())
        }
        Some(Value::String(name)) if idea_mode.is_none() && source_branch_ok(name, run_id) && name != target => {
            Some(name.clone())
        }
        _ => {
            return Err(Refusal::integrity(
                "Publication source branch is not a branch this run may publish from",
                "reference_mismatch",
            ));
        }
    };
    // NEW-TARGET-BRANCH-01: a merge that starts its publication may create its missing destination, a merge branch of
    // the local enrollment, from the default branch both enrollments name. A poll of a pending publication resumes
    // the pull request into the branch its first attempt created, so it creates nothing.
    let create_from = match job.get(CREATE_TARGET_FROM_KEY) {
        None | Some(Value::Null) => None,
        Some(_) if truthy(job.get("publication_pending")) => None,
        Some(Value::String(from)) => {
            let sync_default = local.get("source_sync").and_then(|s| text(s, "default_branch"));
            let local_default = text(local, "default_branch").or(sync_default);
            let authorized = idea_mode.is_none()
                && !pull_request_only
                && protected
                && merge_branch(target)
                && from != target
                && branch_name(from).is_some()
                && local_default == Some(from.as_str())
                && sync_default.is_none_or(|d| d == from)
                && text(remote, "default_branch") == Some(from.as_str());
            if !authorized {
                return Err(Refusal::new(
                    "Creating the destination branch is not authorized for this publication",
                ));
            }
            Some(from.clone())
        }
        Some(_) => {
            return Err(Refusal::new(
                "Creating the destination branch is not authorized for this publication",
            ));
        }
    };
    // Both enrollments must allow pushing straight to a non-default branch; a known PR keeps its PR flow.
    let default_branch = text(local, "default_branch");
    let idea = match idea_mode {
        None => None,
        Some(mode) => {
            // The finish push only fast-forwards the idea branch: an `idea_lease` an earlier controller named is
            // not read.
            let request = job.get("pull_request").unwrap_or(&Value::Null);
            let sha = |v: &str| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit());
            // A landing names the idea branch head the controller recorded (`null` before the first card lands).
            let recorded = match (mode, job.get("idea_head")) {
                (PUBLISH_IDEA_BRANCH, Some(Value::Null)) => None,
                (PUBLISH_IDEA_BRANCH, Some(Value::String(head))) if sha(head) => Some(head.to_ascii_lowercase()),
                (PUBLISH_IDEA_PULL_REQUEST, None | Some(Value::Null)) => None,
                _ => {
                    return Err(Refusal::integrity(
                        "A landing in an idea branch needs the idea's recorded head",
                        "reference_mismatch",
                    ));
                }
            };
            let idea = IdeaPlan {
                mode,
                title: text(request, "title").unwrap_or_default().to_string(),
                body: text(request, "body").unwrap_or_default().to_string(),
                auto_merge,
                recorded,
            };
            if mode == PUBLISH_IDEA_PULL_REQUEST && (idea.title.trim().is_empty() || idea.body.trim().is_empty()) {
                return Err(Refusal::new("An idea pull request needs its title and description"));
            }
            Some(idea)
        }
    };
    let direct = !pull_request_only
        && idea.is_none()
        && local.get("direct_push") == Some(&Value::Bool(true))
        && remote.get("direct_push") == Some(&Value::Bool(true))
        && default_branch.is_some()
        && default_branch == text(remote, "default_branch")
        && Some(target) != default_branch
        && !truthy(job.get("publication_pending"));
    let mut flags = HelperFlags::read(&commands);
    let granted = HelperFlags::read(&adapter_commands(&commands, local));
    if idea.is_none() && granted.defer_pending {
        flags.defer_pending = true;
        flags.wait_seconds = flags.wait_seconds.or(granted.wait_seconds);
    }
    Ok(Plan {
        flags,
        commands,
        target: target.to_string(),
        head: head.to_string(),
        base: text(workspace, "base_commit").unwrap_or_default().to_string(),
        repo: repo.map(str::to_string),
        protected_policy: protected,
        direct,
        default_branch: default_branch.map(str::to_string),
        anchor,
        pull_request_only,
        source,
        idea,
        create_from,
    })
}

/// The `KORDLET_*` variables of the publication, built by the worker and never by model text.
fn helper_env(job: &Value, local: &Value, plan: &Plan, evidence: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        env.insert(k.to_string(), v);
    };
    put("KORDLET_RUN_ID", text(job, "run_id").unwrap_or_default().to_string());
    put("KORDLET_EVIDENCE_DIR", evidence.to_string_lossy().into_owned());
    put("KORDLET_EXPECTED_COMMIT", plan.head.clone());
    put("KORDLET_BASE_COMMIT", plan.base.clone());
    put("KORDLET_TARGET_BRANCH", plan.target.clone());
    put("KORDLET_GITHUB_REPO", plan.repo.clone().unwrap_or_default());
    put(
        "KORDLET_TASK_TITLE",
        text(job, "publication_title")
            .unwrap_or("Kordlet implementation")
            .to_string(),
    );
    let autofix =
        job.get("ci_autofix") == Some(&Value::Bool(true)) && local.get("ci_autofix") != Some(&Value::Bool(false));
    put("KORDLET_CI_AUTOFIX", if autofix { "1" } else { "0" }.to_string());
    if let Some(number) = plan.anchor {
        put("KORDLET_PUBLICATION_PR_NUMBER", number.to_string());
    }
    if plan.pull_request_only {
        put(PUBLISH_MODE_ENV, PULL_REQUEST_ONLY.to_string());
    }
    if let Some(source) = &plan.source {
        put(SOURCE_BRANCH_ENV, source.clone());
    }
    if let Some(idea) = &plan.idea {
        put(PUBLISH_MODE_ENV, idea.mode.to_string());
        put(
            "KORDLET_DEFAULT_BRANCH",
            plan.default_branch.clone().unwrap_or_default(),
        );
        if idea.mode == PUBLISH_IDEA_PULL_REQUEST {
            put(PR_TITLE_ENV, idea.title.clone());
            put(PR_BODY_ENV, idea.body.clone());
            put(PR_AUTO_MERGE_ENV, if idea.auto_merge { "1" } else { "0" }.to_string());
        } else {
            put(IDEA_HEAD_ENV, idea.recorded.clone().unwrap_or_default());
        }
    }
    if let Some(from) = &plan.create_from {
        put(CREATE_TARGET_FROM_ENV, from.clone());
        put("KORDLET_DEFAULT_BRANCH", from.clone());
    }
    if plan.direct {
        put("KORDLET_MERGE_METHOD", "direct".to_string());
        put(
            "KORDLET_DEFAULT_BRANCH",
            plan.default_branch.clone().unwrap_or_default(),
        );
    }
    env
}

/// NEW-TARGET-BRANCH-01: adds the receipt of a destination the publication created (`data.branch_created`), when the
/// adapter recorded one for exactly this destination and its source branch, so the controller records the branch as
/// created and runs into it start from it. A receipt of anything else is dropped.
fn report_created_branch(plan: &Plan, evidence_dir: &Path, out: &mut JobResult) {
    let Some(from) = &plan.create_from else {
        return;
    };
    let Some(receipt) = Evidence::new(evidence_dir).read(CREATED_RECEIPT, 4096) else {
        return;
    };
    let commit = text(&receipt, "commit").unwrap_or_default();
    let exact = text(&receipt, "target_branch") == Some(plan.target.as_str())
        && text(&receipt, "from_branch") == Some(from.as_str())
        && text(&receipt, "verified_via") == Some("github_api")
        && commit.len() == 40
        && commit.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && receipt.get("observed_at").is_some_and(Value::is_f64);
    if !exact {
        return;
    }
    if let Some(Value::Object(data)) = out.extra.get_mut("data") {
        data.insert(
            BRANCH_CREATED_KEY.into(),
            json!({"target_branch": plan.target, "from_branch": from, "commit": commit,
                   "observed_at": receipt["observed_at"], "verified_via": "github_api"}),
        );
    }
}

fn failure_extra(category: &str, reason: &str) -> Value {
    json!({"category": category, "reason": reason})
}

fn result(ok: bool, summary: &str, error: Option<&str>, data: Value) -> JobResult {
    let mut extra = Map::new();
    if let Some(error) = error {
        extra.insert("error".into(), json!(error));
    }
    extra.insert("data".into(), data);
    JobResult {
        ok,
        summary: summary.to_string(),
        extra,
    }
}

fn merge_command_record(plan: &Plan, returncode: i32, error: Option<&str>) -> Value {
    json!({"argv": plan.commands.first(), "returncode": returncode, "error": error})
}

fn read_error(error: ReadError) -> Refusal {
    Refusal::integrity(&error.to_string(), "reference_mismatch")
}

/// Runs a merge job: the checks, the publication and its confirmation.
pub fn execute(host: &dyn StageHost, job: &Job, emit: &dyn Fn(&str, Value)) -> JobResult {
    run_checked(host, job, emit).unwrap_or_else(|refusal| refusal.to_result())
}

fn run_checked(host: &dyn StageHost, job: &Job, emit: &dyn Fn(&str, Value)) -> Result<JobResult, Refusal> {
    let local = host
        .local_enrollment(job)
        .ok_or_else(|| Refusal::new("Merge destination is not authorized in local enrollment"))?;
    let plan = enforce(&job.spec, &local)?;
    let workdir = host
        .workspace(job)
        .ok_or_else(|| Refusal::new("The verified source is not available on this worker"))?;
    let evidence_dir = host
        .evidence_dir(job)
        .map_err(|_| Refusal::integrity("Evidence output may not redirect to a symlink", "artifact_invalid"))?;
    emit(
        "command.started",
        json!({"stage": "merge", "index": 1, "count": plan.commands.len()}),
    );
    let Some(repo) = plan.repo.clone() else {
        return other_merge(host, job, &plan, &local, &evidence_dir, emit);
    };
    let env = helper_env(&job.spec, &local, &plan, &evidence_dir);
    let gh = host.gh(&workdir);
    let require_protection = plan.protected_policy && !plan.flags.allow_unprotected;
    let published = MergeSpec::from_env(&env, require_protection)
        .and_then(|spec| GitHubForge::new(spec, gh.clone(), &workdir))
        .map(|forge| forge.with_secrets(host.secrets()))
        .and_then(|forge| {
            forge.publish(PublishOptions {
                dry_run: plan.flags.dry_run,
                wait: Duration::from_secs(plan.flags.wait_seconds.unwrap_or(600).min(3600)),
                defer_pending: plan.flags.defer_pending,
            })
        });
    let reader = GitHubReader::new(gh, &repo);
    let code = i32::from(published.is_err());
    emit(
        "command.completed",
        json!({"stage": "merge", "index": 1, "returncode": code}),
    );
    let mut out = confirmed(&plan, job, &local, &reader, &evidence_dir, &repo, published)?;
    report_created_branch(&plan, &evidence_dir, &mut out);
    Ok(out)
}

/// What the publication's outcome is, once GitHub confirms it to the worker's own read credential.
fn confirmed(
    plan: &Plan,
    job: &Job,
    local: &Value,
    reader: &GitHubReader,
    evidence_dir: &Path,
    repo: &str,
    published: Result<Publication, MergeBlocked>,
) -> Result<JobResult, Refusal> {
    match published {
        Err(blocked) => Ok(blocked_result(plan, &blocked, &job.spec, reader, evidence_dir, repo)),
        Ok(Publication::DryRun(value)) => Ok(result(
            true,
            &format!("Trusted merge adapter completed for {}.", plan.target),
            None,
            json!({"commands": [merge_command_record(plan, 0, None)], "merge": value}),
        )),
        Ok(Publication::Opened(receipt)) => {
            if !plan.pull_request_only {
                return Err(Refusal::integrity(
                    "A pull request was opened for a step that merges; inspect publication",
                    "artifact_invalid",
                ));
            }
            // A helper receipt alone proves nothing: GitHub must show the exact open pull request.
            let source = plan.source_branch(&job.spec);
            let verified = reader
                .opened_pull_request(receipt.pr_number, &plan.target, &plan.head, &source)
                .map_err(read_error)?;
            let mut opened = receipt.to_v1();
            merge_into(&mut opened, verified);
            Ok(result(
                true,
                &format!(
                    "Pull request #{} opened from {source} into {}; nothing was merged.",
                    receipt.pr_number, plan.target
                ),
                None,
                json!({"commands": [merge_command_record(plan, 0, None)], "merge": opened}),
            ))
        }
        Ok(Publication::Idea(receipt)) => idea_receipt(plan, &job.spec, reader, receipt),
        Ok(Publication::Merged(_)) if plan.idea.as_ref().is_some_and(|i| i.mode == PUBLISH_IDEA_BRANCH) => {
            Err(Refusal::integrity(
                "A card of an idea must land in its idea branch; inspect publication",
                "artifact_invalid",
            ))
        }
        Ok(_) if plan.pull_request_only => Err(Refusal::integrity(
            "A pull request publication must only open its pull request; inspect publication",
            "artifact_invalid",
        )),
        Ok(Publication::Merged(receipt)) => {
            let mut merged = receipt.to_v1();
            if receipt.method.as_deref() == Some("direct_push") {
                if !plan.direct {
                    return Err(Refusal::integrity(
                        "Direct publication is not enrolled for this destination",
                        "artifact_invalid",
                    ));
                }
                // Re-read the destination with the worker's own read credential: it must contain the tested head.
                let verified = reader.pushed_branch(&plan.target, &plan.head).map_err(read_error)?;
                merge_into(&mut merged, verified);
            } else if plan.idea.as_ref().is_some_and(|i| i.mode == PUBLISH_IDEA_PULL_REQUEST) {
                // IDEAS-01: the idea's pull request, merged from its idea branch: re-read it.
                let number = receipt.pr_number.unwrap_or(0);
                let source = plan.source_branch(&job.spec);
                let verified = reader
                    .merged_idea_pull_request(number, &plan.target, &plan.head, &source)
                    .map_err(read_error)?;
                merge_into(&mut merged, verified);
            } else if plan.protected_policy {
                // A helper receipt alone cannot prove a remote merge: re-read the pull request.
                let number = receipt.pr_number.unwrap_or(0);
                let verified = reader
                    .merged_pull_request(number, &plan.target, &plan.head)
                    .map_err(read_error)?;
                merge_into(&mut merged, verified);
            }
            Ok(result(
                true,
                &format!("Trusted merge adapter completed for {}.", plan.target),
                None,
                json!({"commands": [merge_command_record(plan, 0, None)], "merge": merged}),
            ))
        }
        Ok(Publication::Pending(pending)) => {
            confirm_open_pr(
                reader,
                pending.pr_number,
                plan,
                "GitHub did not confirm the exact open pending pull request",
            )?;
            let mut data = json!({"commands": [merge_command_record(plan, 0, None)],
                "failure": failure_extra("publication", "checks_pending")});
            data["publication_pending"] = serde_json::to_value(&pending).unwrap_or(Value::Null);
            Ok(result(
                false,
                "Pull request is waiting for normal repository checks or reviews; the verified result has not been marked merged.",
                Some("publication_pending"),
                data,
            ))
        }
        Ok(Publication::CiFailed(failure)) => {
            let enrolled = job.spec.get("ci_autofix") == Some(&Value::Bool(true))
                && local.get("ci_autofix") != Some(&Value::Bool(false))
                && plan.protected_policy;
            if !enrolled {
                return Err(Refusal::integrity(
                    "CI recovery is not enrolled or its receipt is invalid",
                    "artifact_invalid",
                ));
            }
            confirm_open_pr(
                reader,
                failure.pr_number,
                plan,
                "CI changed with an unverified source or destination; reconcile publication",
            )?;
            // The controller repairs CI only from a receipt GitHub confirmed for the tested checkpoint
            // (`ci_recovery::validate_controller`): the failure read through the GitHub API, and the tested source.
            let mut data = json!({"commands": [merge_command_record(plan, 0, None)],
                "git": {"base_commit": plan.base, "head": plan.head},
                "failure": failure_extra("publication", "ci_failed")});
            data["ci_failure"] = serde_json::to_value(&failure).unwrap_or(Value::Null);
            data["ci_failure"]["verified_via"] = json!("github_api");
            Ok(result(
                false,
                "GitHub confirmed failed CI on the exact open PR; bounded diagnosis is recorded for enrolled recovery.",
                Some("ci_failed"),
                data,
            ))
        }
    }
}

/// IDEAS-01: an idea receipt holds only once GitHub, read with the worker's own credential, shows it: the idea branch
/// at the tested head or at a merge commit of its old head and the tested head, or the finish pull request open from
/// the tested head of the idea branch.
fn idea_receipt(plan: &Plan, job: &Value, reader: &GitHubReader, receipt: Value) -> Result<JobResult, Refusal> {
    let invalid = || {
        Refusal::integrity(
            "The idea publication receipt does not match the job",
            "artifact_invalid",
        )
    };
    let idea = plan.idea.as_ref().ok_or_else(invalid)?;
    let method = text(&receipt, "method").unwrap_or_default().to_string();
    if text(&receipt, "head") != Some(plan.head.as_str()) || text(&receipt, "target_branch") != Some(&plan.target) {
        return Err(invalid());
    }
    let mut checked = receipt.clone();
    let summary = match (idea.mode, method.as_str()) {
        (PUBLISH_IDEA_BRANCH, "direct_push") => {
            let verified = reader.pushed_branch(&plan.target, &plan.head).map_err(read_error)?;
            merge_into(&mut checked, verified);
            format!("The verified card landed in the idea branch {}.", plan.target)
        }
        (PUBLISH_IDEA_BRANCH, IDEA_MERGE_METHOD) => {
            let merge = text(&receipt, "merge_commit").unwrap_or_default();
            let base = text(&receipt, "base_head").unwrap_or_default();
            let verified = reader
                .idea_merged(&plan.target, merge, base, &plan.head)
                .map_err(read_error)?;
            merge_into(&mut checked, verified);
            format!(
                "The verified card was merged into the idea branch {} at {merge}.",
                plan.target
            )
        }
        (PUBLISH_IDEA_PULL_REQUEST, PUBLISH_IDEA_PULL_REQUEST) => {
            let number = receipt.get("pr_number").and_then(Value::as_u64).unwrap_or(0);
            let source = plan.source_branch(job);
            let verified = reader
                .opened_pull_request(number, &plan.target, &plan.head, &source)
                .map_err(read_error)?;
            merge_into(&mut checked, verified);
            checked["method"] = json!(PUBLISH_IDEA_PULL_REQUEST);
            format!(
                "Pull request #{number} is open from {source} into {} (checks {}).",
                plan.target,
                text(&receipt, "checks").unwrap_or("pending")
            )
        }
        _ => return Err(invalid()),
    };
    Ok(result(
        true,
        &summary,
        None,
        json!({"commands": [merge_command_record(plan, 0, None)], "merge": checked}),
    ))
}

fn merge_into(merged: &mut Value, verified: Value) {
    if let (Some(target), Value::Object(extra)) = (merged.as_object_mut(), verified) {
        target.extend(extra);
        target.insert("verified_via".into(), json!("github_api"));
    }
}

/// GitHub confirms the pull request is open, unmerged, from the exact tested head into the destination.
fn confirm_open_pr(reader: &GitHubReader, number: u64, plan: &Plan, message: &str) -> Result<(), Refusal> {
    let row = reader
        .read(&format!("/pulls/{number}"))
        .map_err(|_| Refusal::integrity(message, "reference_mismatch"))?;
    let open = row.get("merged") == Some(&Value::Bool(false))
        && row.pointer("/state").and_then(Value::as_str) == Some("open")
        && row.pointer("/head/sha").and_then(Value::as_str) == Some(plan.head.as_str())
        && row.pointer("/base/ref").and_then(Value::as_str) == Some(plan.target.as_str());
    if open {
        Ok(())
    } else {
        Err(Refusal::integrity(message, "reference_mismatch"))
    }
}

fn blocked_result(
    plan: &Plan,
    blocked: &MergeBlocked,
    job: &Value,
    reader: &GitHubReader,
    evidence_dir: &Path,
    repo: &str,
) -> JobResult {
    let mut out = result(
        false,
        &format!("Merge command 1 failed.\n{}", blocked.0),
        Some("command_failed"),
        json!({"commands": [merge_command_record(plan, 1, Some("command_failed"))]}),
    );
    destination_moved(plan, job, reader, evidence_dir, repo, &mut out);
    branch_occupied(plan, job, reader, evidence_dir, &mut out);
    idea_pull_request(plan, job, reader, repo, &mut out);
    out
}

/// IDEAS-01: a finish publication that stopped reports what GitHub shows to the worker's own read credential
/// (`data.idea_pull_request`): the idea branch's open pull request into the destination, so the controller records the
/// pull request it may have opened before it stopped and follows it, and (IDEAS-FIX-05) `head`, the tested head, when
/// the idea branch is at it (the publication pushed it, or found it there, before it stopped), so the controller
/// records the head the branch moved to.
fn idea_pull_request(plan: &Plan, job: &Value, reader: &GitHubReader, repo: &str, out: &mut JobResult) {
    if !plan.idea.as_ref().is_some_and(|i| i.mode == PUBLISH_IDEA_PULL_REQUEST) {
        return;
    }
    let source = plan.source_branch(job);
    let mut shown = json!({"source_branch": source, "target_branch": plan.target, "verified_via": "github_api"});
    let at_head = reader.branch_at(&source, &plan.head).unwrap_or(false);
    if at_head {
        shown["head"] = json!(plan.head);
    }
    let pull_request = open_idea_pull_request(plan, &source, reader, repo);
    if let Some((number, url)) = &pull_request {
        shown["pr_number"] = json!(number);
        shown["pr_url"] = url.clone();
        shown["state"] = json!("open");
    }
    if !at_head && pull_request.is_none() {
        return;
    }
    if let Some(Value::Object(data)) = out.extra.get_mut("data") {
        data.insert("idea_pull_request".into(), shown);
    }
}

/// The idea branch's one open pull request into the destination, as GitHub shows it: its number and address.
fn open_idea_pull_request(plan: &Plan, source: &str, reader: &GitHubReader, repo: &str) -> Option<(u64, Value)> {
    let owner = repo.split('/').next().unwrap_or_default();
    let query = format!(
        "state=open&head={}&base={}",
        quote(&format!("{owner}:{source}"), ""),
        quote(&plan.target, "")
    );
    let rows = reader.read(&format!("/pulls?{query}")).ok()?;
    let [row] = rows.as_array().map(Vec::as_slice).unwrap_or_default() else {
        return None;
    };
    let number = row.get("number").and_then(Value::as_u64).unwrap_or(0);
    let shown = reader.idea_pull_request_state(number, &plan.target, source).ok()?;
    (shown.get("state").and_then(Value::as_str) == Some("open"))
        .then(|| (number, shown.get("pr_url").cloned().unwrap_or(Value::Null)))
}

/// PR-BRANCH-OCCUPIED-01: the failure code of a publication whose source branch already holds other work.
pub const BRANCH_OCCUPIED: &str = "publication_branch_occupied";

/// PR-BRANCH-OCCUPIED-01: reports a source branch that already holds other work on GitHub (another head, or a pull
/// request of another run), once GitHub confirms it with the worker's own read credential. Nothing was pushed, so the
/// controller may publish from the next free name instead.
fn branch_occupied(plan: &Plan, job: &Value, reader: &GitHubReader, evidence_dir: &Path, out: &mut JobResult) {
    let source = plan.source_branch(job);
    let Some(recorded) = Evidence::new(evidence_dir).read(OCCUPIED_RECEIPT, 4096) else {
        return;
    };
    let exact = text(&recorded, "source_branch") == Some(source.as_str())
        && text(&recorded, "head") == Some(plan.head.as_str())
        && text(&recorded, "target_branch") == Some(plan.target.as_str());
    if !exact || truthy(job.get("publication_pending")) {
        return;
    }
    let by = recorded.get("occupied_by").cloned().unwrap_or(Value::Null);
    let confirmed = match by.get("pr_number").and_then(Value::as_u64) {
        Some(number) => reader.read(&format!("/pulls/{number}")).is_ok_and(|row| {
            row.pointer("/head/ref").and_then(Value::as_str) == Some(source.as_str())
                && row.pointer("/head/sha").and_then(Value::as_str) != Some(plan.head.as_str())
        }),
        None => reader
            .read(&format!("/git/ref/heads/{}", quote(&source, "/")))
            .is_ok_and(|row| {
                row.pointer("/object/sha")
                    .and_then(Value::as_str)
                    .is_some_and(|sha| !sha.is_empty() && sha != plan.head)
            }),
    };
    if !confirmed {
        return;
    }
    out.extra.insert("error".into(), json!(BRANCH_OCCUPIED));
    out.summary = format!(
        "The branch {source} already holds other work on GitHub, so nothing was pushed; Kordlet publishes from a new branch instead."
    );
    if let Some(Value::Object(data)) = out.extra.get_mut("data") {
        data.insert(
            BRANCH_OCCUPIED.into(),
            json!({"source_branch": source, "head": plan.head, "target_branch": plan.target, "occupied_by": by,
                   "verified_via": "github_api"}),
        );
        data.insert("failure".into(), failure_extra("publication", BRANCH_OCCUPIED));
    }
}

/// Reports a destination that moved before anything was published, once GitHub confirms it.
fn destination_moved(
    plan: &Plan,
    job: &Value,
    reader: &GitHubReader,
    evidence_dir: &Path,
    repo: &str,
    out: &mut JobResult,
) {
    let source = plan.source_branch(job);
    let Some(recorded) = Evidence::new(evidence_dir).read(MOVED_RECEIPT, 4096) else {
        return;
    };
    let exact = text(&recorded, "target_branch") == Some(plan.target.as_str())
        && text(&recorded, "source_branch") == Some(source.as_str())
        && text(&recorded, "head") == Some(plan.head.as_str())
        && text(&recorded, "tested_base") == Some(plan.base.as_str());
    if !exact || truthy(job.get("publication_pending")) {
        return;
    }
    let owner = repo.split('/').next().unwrap_or_default();
    let query = format!(
        "state=all&head={}&base={}",
        quote(&format!("{owner}:{source}"), ""),
        quote(&plan.target, "")
    );
    let (Ok(branch), Ok(pulls)) = (
        reader.read(&format!("/branches/{}", quote(&plan.target, ""))),
        reader.read(&format!("/pulls?{query}")),
    ) else {
        return;
    };
    let current = branch.pointer("/commit/sha").and_then(Value::as_str);
    // IDEAS-01: the idea's finish publication opens its pull request before it may merge, so its own open pull
    // request (from the idea branch at the tested head) may exist; any other publication has none yet.
    let finish = plan.idea.as_ref().is_some_and(|i| i.mode == PUBLISH_IDEA_PULL_REQUEST);
    let own_pull_request = |rows: &Value| {
        rows.as_array().is_some_and(|rows| {
            rows.len() <= 1
                && rows.iter().all(|row| {
                    row.pointer("/state").and_then(Value::as_str) == Some("open")
                        && row.get("merged_at").is_none_or(Value::is_null)
                        && row.pointer("/head/ref").and_then(Value::as_str) == Some(source.as_str())
                        && row.pointer("/head/sha").and_then(Value::as_str) == Some(plan.head.as_str())
                })
        })
    };
    let valid = branch.get("name").and_then(Value::as_str) == Some(plan.target.as_str())
        && current
            .is_some_and(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        && current != Some(plan.base.as_str())
        && (pulls == json!([]) || (finish && own_pull_request(&pulls)));
    if !valid {
        return;
    }
    out.extra.insert("error".into(), json!("destination_changed"));
    out.summary = format!(
        "{} moved on after this change was tested, so nothing was published.",
        plan.target
    );
    // When GitHub was read (v1 `time.time()`): the controller takes the receipt only with exactly these four fields
    // and an observation at most ten minutes old, and parks the run as unverifiable evidence otherwise.
    let observed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    if let Some(Value::Object(data)) = out.extra.get_mut("data") {
        data.insert(
            "destination".into(),
            json!({"target_branch": plan.target, "target_head": current, "observed_at": observed_at,
                   "verified_via": "github_api"}),
        );
        data.insert("failure".into(), failure_extra("publication", "destination_changed"));
    }
}

/// A project without a GitHub repository: the enrolled commands run and must leave a bounded merge receipt.
fn other_merge(
    host: &dyn StageHost,
    job: &Job,
    plan: &Plan,
    local: &Value,
    evidence_dir: &Path,
    emit: &dyn Fn(&str, Value),
) -> Result<JobResult, Refusal> {
    let outcome = host.run_commands(job, "merge", &plan.commands, emit);
    let mut data = json!({"commands": outcome.commands});
    if !outcome.ok {
        return Ok(result(
            false,
            &outcome.summary,
            Some(outcome.error.as_deref().unwrap_or("command_failed")),
            data,
        ));
    }
    let invalid = || Refusal::new("Trusted merge adapter did not provide a bounded merge receipt");
    let merged = Evidence::new(evidence_dir)
        .read(RESULT_RECEIPT, 16_384)
        .ok_or_else(invalid)?;
    if merged.get("merged") != Some(&Value::Bool(true))
        || text(&merged, "target_branch") != Some(plan.target.as_str())
        || text(&merged, "head") != Some(plan.head.as_str())
    {
        return Err(Refusal::new(
            "Merge receipt does not match exact verified source and destination",
        ));
    }
    if merged.get("method").is_some() || truthy(local.get("github_repo")) {
        return Err(Refusal::integrity(
            "Direct publication is not enrolled for this destination",
            "artifact_invalid",
        ));
    }
    data["merge"] = merged;
    Ok(result(
        true,
        &format!("Trusted merge adapter completed for {}.", plan.target),
        None,
        data,
    ))
}

/// Registration point: runs a job of this stage kind.
pub fn run(job: &Job, ctx: &mut JobCtx) -> JobResult {
    match host() {
        Some(host) => execute(host.as_ref(), job, &|kind, data| ctx.emit(kind, data)),
        None => JobResult::failure(
            "The merge stage needs the worker's enrollment and checkout, which are not installed",
            "authority_required",
        ),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::cell::RefCell;

    #[cfg(unix)]
    use kordlet_testkit::fake_endpoint::ForgeServer;
    #[cfg(unix)]
    use kordlet_testkit::fixture_repo::{FixtureRepo, RepoSpec};

    use super::*;

    const REPO: &str = "acme/demo";

    #[cfg(unix)]
    fn vcs(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(at)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("the version control tool runs");
        assert!(out.status.success(), "{args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[cfg(unix)]
    struct TestHost {
        checkout: PathBuf,
        origin: PathBuf,
        evidence: PathBuf,
        gh: PathBuf,
    }

    #[cfg(unix)]
    impl StageHost for TestHost {
        fn local_enrollment(&self, job: &Job) -> Option<Value> {
            // A managed enrollment (one with an adapter registry) is the one the job's project carries.
            let managed = job
                .spec
                .get("project_config")
                .filter(|c| c.get("command_adapters").is_some());
            Some(managed.cloned().unwrap_or_else(local))
        }
        fn workspace(&self, _: &Job) -> Option<PathBuf> {
            Some(self.checkout.clone())
        }
        fn evidence_dir(&self, _: &Job) -> std::io::Result<PathBuf> {
            Ok(self.evidence.clone())
        }
        fn run_commands(&self, _: &Job, _: &str, _: &[Vec<String>], _: &dyn Fn(&str, Value)) -> CommandsOutcome {
            panic!("the GitHub path runs no enrolled command");
        }
        fn gh(&self, workdir: &Path) -> Gh {
            let redirect = format!(
                "url.{}.insteadOf=https://github.com/{REPO}.git",
                self.origin.to_string_lossy()
            );
            Gh::new(workdir).with_program(&self.gh).with_git_config(vec![redirect])
        }
        fn health_probe(&self) -> Arc<dyn HealthGet> {
            panic!("no health probe in a merge");
        }
        fn node_id(&self) -> String {
            "worker-1".into()
        }
    }

    fn local() -> Value {
        json!({"merge_commands": [["kordlet-merge", "--allow-unprotected"]], "merge_policy": "pull_request",
               "github_repo": REPO, "merge_enabled": true, "merge_branches": ["main", "release"],
               "direct_push": true, "default_branch": "main"})
    }

    fn job(head: &str, base: &str, target: &str, extra: Value) -> Value {
        let mut job = json!({"id": "job-1", "lease_token": "t", "stage": "merge", "run_id": "run-1", "target_branch": target,
            "workspace": {"expected_commit": head, "base_commit": base}, "publication_title": "Change",
            "project_config": local()});
        job.as_object_mut()
            .expect("object")
            .extend(extra.as_object().cloned().unwrap_or_default());
        job
    }

    #[test]
    fn the_worker_refuses_a_job_its_enrollment_does_not_authorize() {
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let ok = job(&head, &base, "main", json!({}));
        let plan = enforce(&ok, &local()).expect("authorized");
        assert!(plan.flags.allow_unprotected && !plan.direct && plan.repo.as_deref() == Some(REPO));
        let direct = enforce(&job(&head, &base, "release", json!({})), &local()).expect("authorized");
        assert!(direct.direct, "a non-default enrolled branch takes a direct push");
        let with = |local: Value, job: &Value| enforce(job, &local).expect_err("refused").text;
        let mut never = local();
        never["merge_policy"] = json!("never");
        assert!(with(never, &ok).contains("forbids merging"));
        let mut other_repo = ok.clone();
        other_repo["project_config"]["github_repo"] = json!("acme/other");
        assert!(with(local(), &other_repo).contains("must match both enrollments"));
        assert!(with(local(), &job(&head, &base, "staging", json!({}))).contains("not authorized"));
        let mut changed = ok.clone();
        changed["project_config"]["merge_commands"] = json!([["other"]]);
        assert!(with(local(), &changed).contains("do not exactly match"));
        let pending = json!({"publication_pending": {"pending": true, "phase": "waiting_checks", "pr_number": 7,
            "head": head, "target_branch": "main", "pr_url": "https://github.com/acme/demo/pull/8"}});
        assert!(with(local(), &job(&head, &base, "main", pending)).contains("Pending publication identity"));
        let right = json!({"publication_pending": {"pending": true, "phase": "waiting_checks", "pr_number": 7,
            "head": head, "target_branch": "main", "pr_url": "https://github.com/acme/demo/pull/7"}});
        let anchored = enforce(&job(&head, &base, "main", right), &local()).expect("exact anchor");
        assert_eq!((anchored.anchor, anchored.direct), (Some(7), false));
    }

    // EMPTY-TARGET-PR-01 and PR-BRANCH-NAME-01: a pull-request-only step may target a branch the enrollment syncs
    // from, needs the GitHub pull request policy, never pushes directly, and names its source branch only in the shape
    // the controller stores.
    #[test]
    fn a_pull_request_only_step_targets_a_source_branch_and_names_its_own_branch() {
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let mut enrolled = local();
        enrolled["source_sync"] = json!({"branches": ["main", "develop"], "default_branch": "main"});
        let pr = |target: &str, extra: Value| {
            let mut job = job(&head, &base, target, json!({"publish_mode": "pull_request_only"}));
            job["project_config"] = enrolled.clone();
            job.as_object_mut()
                .expect("object")
                .extend(extra.as_object().cloned().unwrap_or_default());
            job
        };
        let plan = enforce(
            &pr("develop", json!({"publication_branch": "kordlet/fix-it"})),
            &enrolled,
        )
        .expect("ok");
        assert!(plan.pull_request_only && !plan.direct);
        assert_eq!(plan.source.as_deref(), Some("kordlet/fix-it"));
        let env = helper_env(&pr("develop", json!({})), &enrolled, &plan, Path::new("/evidence"));
        assert_eq!(env.get(PUBLISH_MODE_ENV).map(String::as_str), Some(PULL_REQUEST_ONLY));
        assert_eq!(env.get(SOURCE_BRANCH_ENV).map(String::as_str), Some("kordlet/fix-it"));
        assert!(!env.contains_key("KORDLET_MERGE_METHOD"));
        // "release" is a merge branch, not a branch the project syncs from.
        let refused = |job: &Value, local: &Value| enforce(job, local).expect_err("refused").text;
        assert!(refused(&pr("release", json!({})), &enrolled).contains("not authorized"));
        let mut unmanaged = enrolled.clone();
        unmanaged["merge_policy"] = json!("direct");
        let mut unmanaged_job = pr("develop", json!({}));
        unmanaged_job["project_config"] = unmanaged.clone();
        assert!(refused(&unmanaged_job, &unmanaged).contains("pull request policy"));
        assert!(refused(&pr("develop", json!({"publish_mode": "merge_now"})), &enrolled).contains("Unknown"));
        for bad in ["kordlet/Fix", "codex/kordlet/run-2", "main", "kordlet/a--b"] {
            let text = refused(&pr("develop", json!({"publication_branch": bad})), &enrolled);
            assert!(text.contains("source branch"), "{bad}: {text}");
        }
        // A merge step keeps its merge branches, and may name its readable branch too.
        let merging = enforce(
            &job(&head, &base, "main", json!({"publication_branch": "kordlet/fix-it"})),
            &local(),
        )
        .expect("ok");
        assert!(!merging.pull_request_only);
        assert_eq!(merging.source_branch(&json!({"run_id": "run-1"})), "kordlet/fix-it");
        let plain = enforce(&job(&head, &base, "main", json!({})), &local()).expect("ok");
        assert_eq!(plain.source_branch(&json!({"run_id": "run-1"})), "codex/kordlet/run-1");
    }

    #[cfg(unix)]
    #[test]
    fn a_pull_request_only_step_opens_the_named_branch_and_reports_it_unmerged() {
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": false}}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let mut spec = job(
            &head,
            &base,
            "main",
            json!({"publish_mode": "pull_request_only", "publication_branch": "kordlet/add-b"}),
        );
        spec["project_config"]["source_sync"] = json!({"branches": ["main"], "default_branch": "main"});
        let opened = execute(&host, &Job::from_claim(spec).expect("a claimed job"), &|_, _| {});
        assert!(opened.ok, "{}", opened.summary);
        assert_eq!(
            opened.summary,
            "Pull request #1 opened from kordlet/add-b into main; nothing was merged."
        );
        let proof = &opened.extra["data"]["merge"];
        assert_eq!(
            (
                proof["pull_request_opened"].clone(),
                proof["merged"].clone(),
                proof["verified_via"].clone()
            ),
            (json!(true), json!(false), json!("github_api"))
        );
        assert_eq!(
            (
                proof["source_branch"].clone(),
                proof["target_branch"].clone(),
                proof["pr_number"].clone()
            ),
            (json!("kordlet/add-b"), json!("main"), json!(1))
        );
        assert_eq!(vcs(repo.origin(), &["rev-parse", "refs/heads/kordlet/add-b"]), head);
        assert_eq!(
            vcs(repo.origin(), &["rev-parse", "refs/heads/main"]),
            base,
            "nothing was merged"
        );
    }

    // PR-BRANCH-OCCUPIED-01: a source branch that already holds another head is reported as occupied, confirmed by
    // the worker's own read of GitHub, and is never pushed over.
    #[cfg(unix)]
    #[test]
    fn an_occupied_source_branch_is_confirmed_and_reported_without_a_push() {
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        vcs(
            repo.path(),
            &["push", "-q", "origin", &format!("{base}:refs/heads/kordlet/add-b")],
        );
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": false}}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let mut spec = job(
            &head,
            &base,
            "main",
            json!({"publish_mode": "pull_request_only", "publication_branch": "kordlet/add-b"}),
        );
        spec["project_config"]["source_sync"] = json!({"branches": ["main"], "default_branch": "main"});
        let refused = execute(&host, &Job::from_claim(spec).expect("a claimed job"), &|_, _| {});
        assert!(!refused.ok);
        assert_eq!(refused.extra["error"], json!(BRANCH_OCCUPIED), "{}", refused.summary);
        let occupied = &refused.extra["data"][BRANCH_OCCUPIED];
        assert_eq!(
            (
                occupied["source_branch"].clone(),
                occupied["head"].clone(),
                occupied["verified_via"].clone()
            ),
            (json!("kordlet/add-b"), json!(head), json!("github_api"))
        );
        assert_eq!(occupied["occupied_by"]["branch_head"], json!(base));
        assert_eq!(
            refused.extra["data"]["failure"],
            json!({"category": "publication", "reason": BRANCH_OCCUPIED})
        );
        assert_eq!(
            vcs(repo.origin(), &["rev-parse", "refs/heads/kordlet/add-b"]),
            base,
            "never pushed over"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_is_confirmed_by_the_worker_and_a_moved_destination_is_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let mut repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        vcs(repo.path(), &["push", "-q", "origin", "main:release"]);
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": false}}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let events = RefCell::new(Vec::new());
        let emit = |kind: &str, _: Value| events.borrow_mut().push(kind.to_string());
        let claim = |value: Value| Job::from_claim(value).expect("a claimed job");

        let merged = execute(&host, &claim(job(&head, &base, "main", json!({}))), &emit);
        assert!(merged.ok, "{}", merged.summary);
        assert_eq!(merged.extra["data"]["merge"]["verified_via"], "github_api");
        assert_eq!(merged.extra["data"]["merge"]["pr_number"], 1);
        assert_eq!(events.borrow().as_slice(), ["command.started", "command.completed"]);

        // The destination moves; a second tested head is not published and the move is reported.
        let files = [("c.txt".to_string(), "3".to_string())].into();
        let newer = repo
            .advance_destination(Some("release"), &files, "newer")
            .expect("moves");
        let moved = execute(
            &host,
            &claim(job(&head, &base, "release", json!({"run_id": "run-2"}))),
            &emit,
        );
        assert!(!moved.ok);
        assert_eq!(moved.extra["error"], "destination_changed", "{}", moved.summary);
        assert_eq!(moved.extra["data"]["destination"]["target_head"], newer);
        // The receipt the controller accepts: exactly these four fields, read just now.
        let destination = moved.extra["data"]["destination"].as_object().unwrap();
        let mut keys: Vec<&str> = destination.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["observed_at", "target_branch", "target_head", "verified_via"]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let observed = destination["observed_at"].as_f64().expect("seconds since the epoch");
        assert!((now - 60.0..=now).contains(&observed), "{observed} vs {now}");
    }

    /// NEW-TARGET-BRANCH-01: the test enrollment, with two release branches enrolled before they exist.
    fn releasing() -> Value {
        let mut enrolled = local();
        enrolled["merge_branches"] = json!(["main", "release", "releases/v1.8.0", "releases/v1.9.0"]);
        enrolled["source_sync"] = json!({"branches": ["main", "release", "releases/v1.8.0"], "default_branch": "main"});
        enrolled
    }

    // NEW-TARGET-BRANCH-01: only a merge that starts its publication into a merge branch of the local enrollment may
    // create it, and only from the default branch both enrollments name; a poll of a pending publication creates
    // nothing.
    #[test]
    fn creating_a_missing_destination_is_authorized_only_for_a_starting_merge_from_the_default_branch() {
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let make = |target: &str, extra: Value| {
            let mut job = job(&head, &base, target, extra);
            job["project_config"] = releasing();
            job
        };
        let create = json!({CREATE_TARGET_FROM_KEY: "main"});
        let ok = make("releases/v1.8.0", create.clone());
        let plan = enforce(&ok, &releasing()).expect("authorized");
        assert_eq!(plan.create_from.as_deref(), Some("main"));
        assert!(
            plan.direct,
            "an enrolled non-default branch still takes the direct push"
        );
        let env = helper_env(&ok, &releasing(), &plan, Path::new("/private/evidence"));
        assert_eq!(
            (
                env[CREATE_TARGET_FROM_ENV].as_str(),
                env["KORDLET_DEFAULT_BRANCH"].as_str()
            ),
            ("main", "main")
        );
        assert_eq!(
            enforce(&make("releases/v1.8.0", json!({})), &releasing())
                .expect("authorized")
                .create_from,
            None
        );
        let refused = |job: &Value| enforce(job, &releasing()).expect_err("refused").text;
        let not_authorized = "Creating the destination branch is not authorized for this publication";
        assert_eq!(
            refused(&make("releases/v1.8.0", json!({CREATE_TARGET_FROM_KEY: "release"}))),
            not_authorized
        );
        assert_eq!(
            refused(&make("main", create.clone())),
            not_authorized,
            "never the default branch itself"
        );
        assert_eq!(
            refused(&make("releases/v1.8.0", json!({CREATE_TARGET_FROM_KEY: true}))),
            not_authorized
        );
        let mut other_default = ok.clone();
        other_default["project_config"]["default_branch"] = json!("trunk");
        assert_eq!(refused(&other_default), not_authorized);
        let mut pull_request_only = make("releases/v1.8.0", create.clone());
        pull_request_only["publish_mode"] = json!(PULL_REQUEST_ONLY);
        assert_eq!(refused(&pull_request_only), not_authorized);
        let mut finish = make(
            "releases/v1.8.0",
            json!({CREATE_TARGET_FROM_KEY: "main", "publish_mode": PUBLISH_IDEA_PULL_REQUEST,
                   "publication_branch": "kordlet/add-login",
                   "pull_request": {"title": "Add login", "body": "Adds the login page."}}),
        );
        finish["project_config"]["idea_branches"] = json!({"kordlet/add-login": {}});
        assert_eq!(refused(&finish), not_authorized);
        let mut verify_only = releasing();
        verify_only["merge_policy"] = json!("never");
        assert!(enforce(&ok, &verify_only).is_err());
        let url = format!("https://github.com/{REPO}/pull/4");
        let pending = make(
            "releases/v1.8.0",
            json!({CREATE_TARGET_FROM_KEY: "main", "publication_pending": {"pending": true, "phase": "waiting_checks",
                   "head": head, "target_branch": "releases/v1.8.0", "pr_number": 4, "pr_url": url}}),
        );
        assert_eq!(enforce(&pending, &releasing()).expect("a poll").create_from, None);
    }

    // NEW-TARGET-BRANCH-01: a direct push into a release branch that does not exist creates it at the default branch's
    // head and then fast-forwards it to the tested head, with no pull request; when the default branch moved past the
    // tested base, the branch is created there and reported as a moved destination. Both carry the creation receipt.
    #[cfg(unix)]
    #[test]
    fn a_direct_push_creates_the_missing_branch_then_fast_forwards_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let mut repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": false}}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let (checkout, bare) = (repo.path().to_path_buf(), repo.origin().to_path_buf());
        let host = |evidence: &str| {
            let evidence = dir.path().join(evidence);
            std::fs::create_dir_all(&evidence).expect("evidence");
            TestHost {
                checkout: checkout.clone(),
                origin: bare.clone(),
                evidence,
                gh: forge.gh().to_path_buf(),
            }
        };
        let mut enrollment = releasing();
        enrollment["command_adapters"] = json!({});
        let claim = |target: &str, run: &str| {
            let mut job = job(
                &head,
                &base,
                target,
                json!({"run_id": run, CREATE_TARGET_FROM_KEY: "main"}),
            );
            job["project_config"] = enrollment.clone();
            Job::from_claim(job).expect("a claimed job")
        };
        let emit = |_: &str, _: Value| {};
        let origin = |branch: &str| vcs(&bare, &["rev-parse", &format!("refs/heads/{branch}")]);

        let pushed = execute(&host("evidence-1"), &claim("releases/v1.8.0", "run-1"), &emit);
        assert!(pushed.ok, "{}", pushed.summary);
        let data = &pushed.extra["data"];
        assert_eq!(
            (data["merge"]["method"].clone(), data["merge"]["verified_via"].clone()),
            (json!("direct_push"), json!("github_api"))
        );
        let created = data[BRANCH_CREATED_KEY].as_object().expect("the creation receipt");
        let mut keys: Vec<&str> = created.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["commit", "from_branch", "observed_at", "target_branch", "verified_via"]
        );
        assert_eq!(
            (
                created["target_branch"].clone(),
                created["from_branch"].clone(),
                created["commit"].clone()
            ),
            (json!("releases/v1.8.0"), json!("main"), json!(base))
        );
        assert_eq!(origin("releases/v1.8.0"), head, "fast-forwarded to the tested head");
        assert_eq!(origin("main"), base, "the default branch is untouched");
        let mutations: Vec<String> = forge
            .mutations()
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert_eq!(mutations, ["POST /repos/acme/demo/git/refs"], "no pull request");

        let files = [("c.txt".to_string(), "3".to_string())].into();
        let newer = repo.advance_destination(Some("main"), &files, "newer").expect("moves");
        let moved = execute(&host("evidence-2"), &claim("releases/v1.9.0", "run-2"), &emit);
        assert!(!moved.ok);
        assert_eq!(moved.extra["error"], "destination_changed", "{}", moved.summary);
        let data = &moved.extra["data"];
        assert_eq!(data["destination"]["target_head"], json!(newer));
        assert_eq!(data[BRANCH_CREATED_KEY]["commit"], json!(newer));
        assert_eq!(origin("releases/v1.9.0"), newer, "created, and not pushed over");
    }

    // MANAGED-MERGE-WAIT-01: a managed project's fixed adapter takes its wait options from the command the worker's
    // publication grant enrolls for it, so a pull request whose checks are still queued goes back to the controller to
    // poll at once, instead of holding the worker ten minutes and failing; the poll after the checks pass merges it.
    // An idea publication and the grant's other options keep what the enrollment decides.
    #[cfg(unix)]
    #[test]
    fn a_managed_merge_hands_running_checks_to_the_controller() {
        let grant = json!([
            "@python",
            "/opt/merge_github_pr.py",
            "--allow-unprotected",
            "--defer-pending",
            "--wait-seconds",
            "0"
        ]);
        let managed = json!({"merge_commands": [["@adapter:github-merge"]], "merge_policy": "pull_request",
            "github_repo": REPO, "merge_enabled": true, "merge_branches": ["main"], "default_branch": "main",
            "command_adapters": {"github-merge": grant}});
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut plain = job(&a, &b, "main", json!({}));
        plain["project_config"] = managed.clone();
        let plan = enforce(&plain, &managed).expect("authorized");
        assert_eq!(
            plan.flags,
            HelperFlags {
                defer_pending: true,
                wait_seconds: Some(0),
                ..HelperFlags::default()
            },
            "only the wait options come from the grant"
        );
        let mut finish = job(
            &a,
            &b,
            "main",
            json!({"publish_mode": "idea_pull_request", "publication_branch": "kordlet/add-login",
                   "pull_request": {"title": "Add login", "body": "Adds the login page."}}),
        );
        finish["project_config"] = managed.clone();
        finish["project_config"]["idea_branches"] = json!({"kordlet/add-login": {}});
        let idea = enforce(&finish, &managed).expect("the finish step");
        assert_eq!(
            idea.flags,
            HelperFlags::default(),
            "an idea publication keeps its own wait"
        );

        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let protection = json!({"required_status_checks": {"strict": true, "contexts": ["CI"]},
            "enforce_admins": {"enabled": true}, "allow_force_pushes": {"enabled": false}});
        let check = |status: &str, conclusion: Value| json!([{"id": 5, "name": "CI", "head_sha": head, "status": status, "conclusion": conclusion}]);
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": true, "protection": protection}},
            "pull_defaults": {"mergeable": false, "mergeable_state": "blocked"},
            "checks": {head.clone(): check("queued", Value::Null)}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let emit = |_: &str, _: Value| {};
        let managed_job = |extra: Value| {
            let mut job = job(&head, &base, "main", extra);
            job["project_config"] = managed.clone();
            Job::from_claim(job).expect("a claimed job")
        };

        let started = std::time::Instant::now();
        let pending = execute(&host, &managed_job(json!({})), &emit);
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the step does not wait for the checks itself"
        );
        assert!(!pending.ok);
        assert_eq!(pending.extra["error"], "publication_pending", "{}", pending.summary);
        let data = &pending.extra["data"];
        assert_eq!(data["publication_pending"]["phase"], "waiting_checks");
        assert_eq!(data["publication_pending"]["pr_number"], 1);
        // The record the controller matches against the enrolled command: the adapter, never the grant's argv.
        assert_eq!(
            data["commands"],
            json!([{"argv": ["@adapter:github-merge"], "returncode": 0, "error": null}])
        );
        assert!(
            forge.mutations().iter().all(|m| !m.path.ends_with("/merge")),
            "nothing is merged yet"
        );

        let mut pulls = forge.state()["repos"][REPO]["pulls"].clone();
        pulls[0]["mergeable"] = json!(true);
        pulls[0]["mergeable_state"] = json!("clean");
        forge
            .patch(&json!({"repos": {REPO: {"pulls": pulls,
                "checks": {head.clone(): check("completed", json!("success"))}}}}))
            .expect("the checks pass");
        let poll = managed_job(json!({"publication_pending": data["publication_pending"].clone()}));
        let merged = execute(&host, &poll, &emit);
        assert!(merged.ok, "{}", merged.summary);
        assert_eq!(merged.extra["data"]["merge"]["pr_number"], 1);
        assert_eq!(merged.extra["data"]["merge"]["verified_via"], "github_api");
    }

    // CI-RECEIPT-01: a managed merge whose pull request's checks fail reports the receipt the controller repairs CI
    // from: the failure confirmed through the GitHub API and the tested checkpoint, so CI auto-fix starts instead of
    // the card stopping for the owner with "CI recovery requires independent worker verification".
    #[test]
    fn failed_checks_of_a_managed_merge_are_reported_for_ci_auto_fix() {
        let grant = json!([
            "@python",
            "/opt/merge_github_pr.py",
            "--allow-unprotected",
            "--defer-pending",
            "--wait-seconds",
            "0"
        ]);
        let managed = json!({"merge_commands": [["@adapter:github-merge"]], "merge_policy": "pull_request",
            "github_repo": REPO, "merge_enabled": true, "merge_branches": ["main"], "default_branch": "main",
            "command_adapters": {"github-merge": grant}});
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let protection = json!({"required_status_checks": {"strict": true, "contexts": ["CI"]},
            "enforce_admins": {"enabled": true}, "allow_force_pushes": {"enabled": false}});
        let check = |status: &str, conclusion: Value| json!([{"id": 5, "name": "CI", "head_sha": head, "status": status, "conclusion": conclusion}]);
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": true, "protection": protection}},
            "pull_defaults": {"mergeable": false, "mergeable_state": "blocked"},
            "checks": {head.clone(): check("queued", Value::Null)}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let emit = |_: &str, _: Value| {};
        let managed_job = |extra: Value| {
            let mut job = job(&head, &base, "main", extra);
            job["project_config"] = managed.clone();
            job["ci_autofix"] = json!(true);
            Job::from_claim(job).expect("a claimed job")
        };
        let pending = execute(&host, &managed_job(json!({})), &emit);
        assert_eq!(pending.extra["error"], "publication_pending", "{}", pending.summary);
        forge
            .patch(&json!({"repos": {REPO: {"checks": {head.clone(): check("completed", json!("failure"))}}}}))
            .expect("the checks fail");
        let poll = managed_job(json!({"publication_pending": pending.extra["data"]["publication_pending"].clone()}));
        let failed = execute(&host, &poll, &emit);
        assert!(!failed.ok);
        assert_eq!(failed.extra["error"], "ci_failed", "{}", failed.summary);
        let data = &failed.extra["data"];
        assert_eq!(data["ci_failure"]["verified_via"], "github_api");
        assert_eq!(data["ci_failure"]["pr_number"], 1);
        assert_eq!(data["ci_failure"]["head"], head.as_str());
        assert_eq!(data["git"], json!({"base_commit": base, "head": head}));
        assert_eq!(
            data["commands"],
            json!([{"argv": ["@adapter:github-merge"], "returncode": 0, "error": null}])
        );
        assert!(
            forge.mutations().iter().all(|m| !m.path.ends_with("/merge")),
            "nothing is merged"
        );
    }

    // IDEAS-01: an idea publication needs GitHub in both enrollments. A card lands only in an idea branch that is no
    // default, merge or source branch, and pushes nothing directly; the finish step opens its pull request from such a
    // branch with the reviewed title and description, into a merge branch when it auto-merges.
    #[test]
    fn an_idea_publication_keeps_to_working_branches_and_github() {
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let landing = |target: &str| {
            let mut job = job(
                &head,
                &base,
                target,
                json!({"publish_mode": "idea_branch", "idea_head": null}),
            );
            job["project_config"]["idea_branches"] = json!({target: {}});
            job
        };
        let plan = enforce(&landing("kordlet/add-login"), &local()).expect("an idea branch");
        assert_eq!(plan.idea.as_ref().map(|i| i.mode), Some(PUBLISH_IDEA_BRANCH));
        assert!(!plan.direct);
        let env = helper_env(&landing("kordlet/add-login"), &local(), &plan, Path::new("/evidence"));
        assert_eq!(env.get(PUBLISH_MODE_ENV).map(String::as_str), Some(PUBLISH_IDEA_BRANCH));
        assert_eq!(env.get("KORDLET_DEFAULT_BRANCH").map(String::as_str), Some("main"));
        assert!(!env.contains_key("KORDLET_MERGE_METHOD") && !env.contains_key(PR_TITLE_ENV));
        let refused = |job: &Value, local: &Value| enforce(job, local).expect_err("refused").text;
        for bad in ["main", "release", "kordlet/Add", "kordlet/a--b", "-kordlet/x"] {
            assert!(refused(&landing(bad), &local()).contains("not authorized"), "{bad}");
        }
        let mut synced = local();
        synced["source_sync"] = json!({"branches": ["kordlet/develop"], "default_branch": "main"});
        let mut synced_job = landing("kordlet/develop");
        synced_job["project_config"] = synced.clone();
        assert!(refused(&synced_job, &synced).contains("not authorized"));
        let mut direct = local();
        direct["merge_policy"] = json!("direct");
        let mut direct_job = landing("kordlet/add-login");
        direct_job["project_config"] = direct.clone();
        assert!(refused(&direct_job, &direct).contains("GitHub repository"));
        // IDEAS-FIX-01 (1): only a live idea branch of the project, and only with the head the controller recorded.
        let mut not_live = landing("kordlet/add-login");
        not_live["project_config"]["idea_branches"] = json!({"kordlet/other": {}});
        assert!(refused(&not_live, &local()).contains("not authorized"));
        let mut unnamed = landing("kordlet/add-login");
        unnamed.as_object_mut().unwrap().remove("idea_head");
        assert!(refused(&unnamed, &local()).contains("recorded head"));
        let mut recorded = landing("kordlet/add-login");
        recorded["idea_head"] = json!(base);
        let plan = enforce(&recorded, &local()).expect("a recorded head");
        let env = helper_env(&recorded, &local(), &plan, Path::new("/evidence"));
        assert_eq!(env.get(IDEA_HEAD_ENV), Some(&base));

        let finish = |target: &str, extra: Value| {
            let mut job = job(
                &head,
                &base,
                target,
                json!({"publish_mode": "idea_pull_request", "publication_branch": "kordlet/add-login",
                       "pull_request": {"title": "Add login", "body": "Adds the login page."},
                       "ci_autofix": true, "pr_auto_merge": true}),
            );
            job["project_config"]["idea_branches"] = json!({"kordlet/add-login": {}});
            job.as_object_mut()
                .expect("object")
                .extend(extra.as_object().cloned().unwrap_or_default());
            job
        };
        let plan = enforce(&finish("main", json!({})), &local()).expect("the finish step");
        let idea = plan.idea.clone().expect("an idea plan");
        assert_eq!((idea.mode, idea.auto_merge), (PUBLISH_IDEA_PULL_REQUEST, true));
        let env = helper_env(&finish("main", json!({})), &local(), &plan, Path::new("/evidence"));
        for (key, value) in [
            (PUBLISH_MODE_ENV, PUBLISH_IDEA_PULL_REQUEST),
            (SOURCE_BRANCH_ENV, "kordlet/add-login"),
            (PR_TITLE_ENV, "Add login"),
            (PR_BODY_ENV, "Adds the login page."),
            (PR_AUTO_MERGE_ENV, "1"),
            ("KORDLET_CI_AUTOFIX", "1"),
        ] {
            assert_eq!(env.get(key).map(String::as_str), Some(value), "{key}");
        }
        // Auto-merge needs a merge branch; without it a branch the project syncs from will do.
        let mut develop = local();
        develop["source_sync"] = json!({"branches": ["develop"], "default_branch": "main"});
        develop["idea_branches"] = json!({"kordlet/add-login": {}});
        let mut onto_develop = finish("develop", json!({}));
        onto_develop["project_config"] = develop.clone();
        assert!(refused(&onto_develop, &develop).contains("not authorized"));
        onto_develop["pr_auto_merge"] = json!(false);
        assert!(enforce(&onto_develop, &develop).is_ok());
        for bad in [
            json!("release"),
            json!("main"),
            Value::Null,
            json!("codex/kordlet/run-1"),
        ] {
            let text = refused(&finish("main", json!({"publication_branch": bad})), &local());
            assert!(text.contains("source branch"), "{bad}: {text}");
        }
        assert!(
            refused(
                &finish("main", json!({"pull_request": {"title": " ", "body": "x"}})),
                &local()
            )
            .contains("title")
        );
        // IDEAS-FIX-04 (1b): the finish push only fast-forwards, so an earlier controller's `idea_lease` is not read
        // and no head the push may replace reaches the helper.
        for old in [json!(base), json!("nope")] {
            let job = finish("main", json!({"idea_lease": old}));
            let plan = enforce(&job, &local()).expect("the lease is ignored");
            let env = helper_env(&job, &local(), &plan, Path::new("/evidence"));
            assert!(!env.contains_key("KORDLET_IDEA_LEASE"), "{env:?}");
        }
    }

    // IDEAS-FIX-02 (1): a closed or merged idea's branch takes no publication: no landing, no finish publication.
    #[test]
    fn a_closed_or_merged_ideas_branch_takes_no_publication() {
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let entry = |status: &str| {
            json!({"kordlet/add-login": {"draft_id": "draft-1", "target_branch": "main", "head": base,
                "status": status}})
        };
        let finish = |status: &str, extra: Value| {
            let mut job = job(
                &head,
                &base,
                "main",
                json!({"publish_mode": "idea_pull_request", "publication_branch": "kordlet/add-login",
                       "pull_request": {"title": "Add login", "body": "Adds the login page."},
                       "pr_auto_merge": false}),
            );
            job["project_config"]["idea_branches"] = entry(status);
            job.as_object_mut()
                .expect("object")
                .extend(extra.as_object().cloned().unwrap_or_default());
            job
        };
        let refused = |job: &Value| enforce(job, &local()).expect_err("refused").text;
        for status in ["closed", "merged"] {
            assert!(
                refused(&finish(status, json!({}))).contains("source branch"),
                "{status}"
            );
            let mut landing = job(
                &head,
                &base,
                "kordlet/add-login",
                json!({"publish_mode": "idea_branch", "idea_head": base}),
            );
            landing["project_config"]["idea_branches"] = entry(status);
            assert!(refused(&landing).contains("not authorized"), "{status}");
        }
        // A live idea's branch takes every publication, as before.
        assert!(enforce(&finish("pr_open", json!({})), &local()).is_ok());
    }

    // IDEAS-01: through the fake forge, a card creates its idea branch, a later one is merged onto the moved branch
    // (GitHub shows the merge commit and its two parents), a conflicting one is reported as a moved destination, and
    // the finish step opens the idea's pull request and reports it open with its checks.
    #[cfg(unix)]
    #[test]
    fn idea_cards_land_in_their_branch_and_the_finish_step_opens_one_pull_request() {
        const IDEA: &str = "kordlet/add-login";
        let dir = tempfile::tempdir().expect("temp dir");
        let spec = RepoSpec {
            name: "demo".into(),
            branch: "main".into(),
            files: [("a.txt".to_string(), "one".to_string())].into(),
            commits: Vec::new(),
        };
        let repo = FixtureRepo::create(dir.path(), &spec).expect("fixture repository");
        let base = repo.head().to_string();
        std::fs::write(repo.path().join("b.txt"), "two").expect("write");
        vcs(repo.path(), &["add", "-A"]);
        vcs(repo.path(), &["commit", "-q", "-m", "change"]);
        let head = vcs(repo.path(), &["rev-parse", "HEAD"]);
        let evidence = dir.path().join("evidence");
        std::fs::create_dir_all(&evidence).expect("evidence");
        let model = json!({"default_branch": "main", "bare": repo.origin(), "pulls": [],
            "branches": {"main": {"sha": base, "protected": false}}});
        let forge =
            ForgeServer::start(&dir.path().join("forge"), &json!({"repos": {REPO: model}})).expect("forge starts");
        let host = TestHost {
            checkout: repo.path().to_path_buf(),
            origin: repo.origin().to_path_buf(),
            evidence,
            gh: forge.gh().to_path_buf(),
        };
        let move_idea = |file: &str, text: &str| {
            let at = repo.path();
            vcs(at, &["checkout", "-q", "--detach", &base]);
            std::fs::write(at.join(file), text).expect("write");
            vcs(at, &["add", "-A"]);
            vcs(at, &["commit", "-q", "-m", "another card"]);
            let side = vcs(at, &["rev-parse", "HEAD"]);
            vcs(
                at,
                &["push", "-q", "--force", "origin", &format!("{side}:refs/heads/{IDEA}")],
            );
            vcs(at, &["checkout", "-q", "--detach", &head]);
            side
        };
        let land = |recorded: Option<&str>| {
            let mut spec = job(
                &head,
                &base,
                IDEA,
                json!({"publish_mode": "idea_branch", "idea_head": recorded}),
            );
            spec["project_config"]["idea_branches"] = json!({IDEA: {}});
            execute(&host, &Job::from_claim(spec).expect("a claimed job"), &|_, _| {})
        };
        let created = land(None);
        assert!(created.ok, "{}", created.summary);
        let proof = &created.extra["data"]["merge"];
        assert_eq!(
            (&proof["method"], &proof["created"], &proof["verified_via"]),
            (&json!("direct_push"), &json!(true), &json!("github_api"))
        );
        let side = move_idea("c.txt", "three");
        let merged = land(Some(&side));
        assert!(merged.ok, "{}", merged.summary);
        let proof = &merged.extra["data"]["merge"];
        assert_eq!(
            (
                &proof["method"],
                &proof["base_head"],
                &proof["head"],
                &proof["verified_via"]
            ),
            (&json!("idea_merge"), &json!(side), &json!(head), &json!("github_api"))
        );
        assert!(proof.get("pr_number").is_none());
        let conflict = move_idea("b.txt", "not two");
        let moved = land(Some(&conflict));
        assert!(!moved.ok);
        assert_eq!(moved.extra["error"], "destination_changed", "{}", moved.summary);
        assert_eq!(moved.extra["data"]["destination"]["target_head"], json!(conflict));

        vcs(
            repo.path(),
            &["push", "-q", "--force", "origin", &format!("{base}:refs/heads/{IDEA}")],
        );
        let spec = job(
            &head,
            &base,
            "main",
            json!({"publish_mode": "idea_pull_request", "publication_branch": IDEA,
                   "pull_request": {"title": "Add login", "body": "Adds the login page."},
                   "idea_lease": base, "pr_auto_merge": false}),
        );
        let mut spec = spec;
        spec["project_config"]["idea_branches"] = json!({IDEA: {}});
        let finish_spec = spec.clone();
        let opened = execute(&host, &Job::from_claim(spec).expect("a claimed job"), &|_, _| {});
        assert!(opened.ok, "{}", opened.summary);
        let proof = &opened.extra["data"]["merge"];
        assert_eq!(
            (
                &proof["method"],
                &proof["merged"],
                &proof["checks"],
                &proof["source_branch"],
                &proof["verified_via"]
            ),
            (
                &json!("idea_pull_request"),
                &json!(false),
                &json!("passed"),
                &json!(IDEA),
                &json!("github_api")
            )
        );
        assert_eq!(proof["pr_url"], "https://github.com/acme/demo/pull/1");
        assert_eq!(forge.state()["repos"][REPO]["pulls"][0]["title"], "Add login");
        // IDEAS-FIX-01 (3): the worker's own merge finds the destination moved past what the tested head contains:
        // nothing merges, and the moved destination is reported although the idea's own pull request is open.
        let at = repo.path();
        vcs(at, &["checkout", "-q", "--detach", &base]);
        std::fs::write(at.join("d.txt"), "four").expect("write");
        vcs(at, &["add", "-A"]);
        vcs(at, &["commit", "-q", "-m", "main moved"]);
        let main = vcs(at, &["rev-parse", "HEAD"]);
        vcs(at, &["push", "-q", "origin", &format!("{main}:refs/heads/main")]);
        vcs(at, &["checkout", "-q", "--detach", &head]);
        let mut auto = finish_spec;
        auto["pr_auto_merge"] = json!(true);
        auto["project_config"]["merge_branches"] = json!(["main", "release"]);
        let auto_spec = auto.clone();
        let moved = execute(&host, &Job::from_claim(auto).expect("a claimed job"), &|_, _| {});
        assert!(!moved.ok);
        assert_eq!(moved.extra["error"], "destination_changed", "{}", moved.summary);
        assert_eq!(moved.extra["data"]["destination"]["target_head"], json!(main));
        assert!(
            !forge.mutations().iter().any(|m| m.path.ends_with("/merge")),
            "nothing merged"
        );
        // IDEAS-FIX-03 (2): the stopped publication reports the idea's open pull request as GitHub shows it.
        let shown = &moved.extra["data"]["idea_pull_request"];
        assert_eq!(
            (&shown["pr_number"], &shown["state"], &shown["verified_via"]),
            (&json!(1), &json!("open"), &json!("github_api"))
        );
        assert!(shown.get("auto_merge").is_none());
        // IDEAS-FIX-05: it also names the head it left the idea branch at, read back from GitHub: the tested head.
        assert_eq!(
            (&shown["head"], &shown["source_branch"], &shown["target_branch"]),
            (&json!(head), &json!(IDEA), &json!("main"))
        );
        assert!(
            !forge.requests().iter().any(|r| r.path.contains("graphql")),
            "GitHub's auto-merge is never asked for"
        );
        // A finish publication that pushed nothing (the idea branch holds another card's commit) names no head.
        let other = move_idea("e.txt", "five");
        // A new attempt has its own evidence: the moved-target receipt of the one above is not in it.
        std::fs::remove_file(host.evidence.join(MOVED_RECEIPT)).expect("the receipt of the attempt above");
        let mut refused = auto_spec.clone();
        refused["pr_auto_merge"] = json!(false);
        let stopped = execute(&host, &Job::from_claim(refused).expect("a claimed job"), &|_, _| {});
        assert!(
            !stopped.ok && stopped.summary.contains("never replaced"),
            "{}",
            stopped.summary
        );
        let shown = &stopped.extra["data"]["idea_pull_request"];
        assert_eq!(shown["pr_number"], json!(1), "{shown}");
        assert!(shown.get("head").is_none(), "{shown}");
        assert_ne!(other, head);
    }
}
