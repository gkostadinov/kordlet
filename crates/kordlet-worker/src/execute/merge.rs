//! The merge stage: what a worker enforces before it publishes a verified result, and how it confirms the publication.
//!
//! Before anything touches a remote, the worker's own enrollment and the controller's must agree: the enrolled commands,
//! the merge policy and repository, the destination branch, a pending publication's identity, and whether a direct push
//! to a non-default branch is enrolled in both. A publication then runs through the GitHub adapter
//! (`kordlet_targets::forge`), and the worker re-reads what GitHub says with its own read credential before it reports a
//! merge: a helper's receipt alone proves nothing. A destination that moved before anything was pushed is reported as
//! `destination_changed` once GitHub confirms it, so the controller can integrate the newer destination and retest.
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
//! and `--wait-seconds`, are read from it); the independent re-verification of failed check rows that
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
use kordlet_targets::forge::merge::{Evidence, MOVED_RECEIPT, MergeSpec, Publication, PublishOptions, RESULT_RECEIPT};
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
    let enrolled_branch = |target: &str| {
        local
            .get("merge_branches")
            .and_then(Value::as_array)
            .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(target)))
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
    // Both enrollments must allow pushing straight to a non-default branch; a known PR keeps its PR flow.
    let default_branch = text(local, "default_branch");
    let direct = local.get("direct_push") == Some(&Value::Bool(true))
        && remote.get("direct_push") == Some(&Value::Bool(true))
        && default_branch.is_some()
        && default_branch == text(remote, "default_branch")
        && Some(target) != default_branch
        && !truthy(job.get("publication_pending"));
    Ok(Plan {
        flags: HelperFlags::read(&commands),
        commands,
        target: target.to_string(),
        head: head.to_string(),
        base: text(workspace, "base_commit").unwrap_or_default().to_string(),
        repo: repo.map(str::to_string),
        protected_policy: protected,
        direct,
        default_branch: default_branch.map(str::to_string),
        anchor,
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
    if plan.direct {
        put("KORDLET_MERGE_METHOD", "direct".to_string());
        put(
            "KORDLET_DEFAULT_BRANCH",
            plan.default_branch.clone().unwrap_or_default(),
        );
    }
    env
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
    match published {
        Err(blocked) => Ok(blocked_result(
            &plan,
            &blocked,
            &job.spec,
            &reader,
            &evidence_dir,
            &repo,
        )),
        Ok(Publication::DryRun(value)) => Ok(result(
            true,
            &format!("Trusted merge adapter completed for {}.", plan.target),
            None,
            json!({"commands": [merge_command_record(&plan, 0, None)], "merge": value}),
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
                json!({"commands": [merge_command_record(&plan, 0, None)], "merge": merged}),
            ))
        }
        Ok(Publication::Pending(pending)) => {
            confirm_open_pr(
                &reader,
                pending.pr_number,
                &plan,
                "GitHub did not confirm the exact open pending pull request",
            )?;
            let mut data = json!({"commands": [merge_command_record(&plan, 0, None)],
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
                &reader,
                failure.pr_number,
                &plan,
                "CI changed with an unverified source or destination; reconcile publication",
            )?;
            let mut data = json!({"commands": [merge_command_record(&plan, 0, None)],
                "failure": failure_extra("publication", "ci_failed")});
            data["ci_failure"] = serde_json::to_value(&failure).unwrap_or(Value::Null);
            Ok(result(
                false,
                "GitHub confirmed failed CI on the exact open PR; bounded diagnosis is recorded for enrolled recovery.",
                Some("ci_failed"),
                data,
            ))
        }
    }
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
    out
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
    let source = format!("codex/kordlet/{}", text(job, "run_id").unwrap_or_default());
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
    let valid = branch.get("name").and_then(Value::as_str) == Some(plan.target.as_str())
        && current
            .is_some_and(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        && current != Some(plan.base.as_str())
        && pulls == json!([]);
    if !valid {
        return;
    }
    out.extra.insert("error".into(), json!("destination_changed"));
    out.summary = format!(
        "{} moved on after this change was tested, so nothing was published.",
        plan.target
    );
    if let Some(Value::Object(data)) = out.extra.get_mut("data") {
        data.insert(
            "destination".into(),
            json!({"target_branch": plan.target, "target_head": current, "verified_via": "github_api"}),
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
        fn local_enrollment(&self, _: &Job) -> Option<Value> {
            Some(local())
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
    }
}
