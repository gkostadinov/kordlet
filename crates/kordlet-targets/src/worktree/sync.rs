//! Enrolled GitHub branch selection, bounded read-only source synchronisation, repository identity, and the
//! worker-private source clones of managed projects.
//!
//! The remote comes only from private enrollment, and the branch passed validation and both the controller's and
//! the worker's allowlists; only that branch is fetched, into a private ref, and the primary working tree is never
//! touched. In a worker-private managed clone (never checked out) the clone's own branch then follows the fetched
//! head, so the project's warm-worktree mirror never serves a stale `origin/<branch>`. The controller's pinned base
//! is never replaced with another worker's head.
//!
//! Ported from `swarmhub/source_sync.py`, `swarmhub/managed_worker_projects.py` (the clone, ownership marker and
//! status reasons) and `repo_identity` (`swarmhub/worker.py:64-90`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use kordlet_types::failure::FailureCode;
use serde::{Deserialize, Serialize};
use url::Url;

use super::bundle::sha256_hex;
use super::checkout::{Git, ProjectSpec, checkout_failed, is_identifier, is_revision};

fn config_error(detail: &str) -> FailureCode {
    checkout_failed(detail)
}

// ------------------------------------------------------------------------------------------------------ identity

fn is_repo_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// `owner/repo` of a trusted GitHub repository: two parts of letters, digits, `_`, `.` and `-`, at most 200 bytes.
pub fn is_repo_name(value: &str) -> bool {
    value.len() <= 200 && value.split('/').count() == 2 && value.split('/').all(is_repo_part)
}

/// `host/owner/repo`, lower case, for https, ssh and scp-style remotes; credentials and `.git` are dropped.
pub fn repo_identity(url: &str) -> Option<String> {
    let text = url.trim();
    if text.is_empty() || text.len() > 2048 {
        return None;
    }
    let (host, path) = if let Some(scp) = scp_parts(text) {
        scp
    } else {
        let parsed = Url::parse(text).ok()?;
        if !matches!(parsed.scheme(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let host = parsed.host_str()?.to_lowercase();
        if !host.contains('.') {
            return None;
        }
        (host, parsed.path().to_string())
    };
    let mut parts: Vec<String> = path
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(last) = parts.last_mut()
        && let Some(stripped) = last.strip_suffix(".git")
    {
        *last = stripped.to_string();
    }
    let valid = |part: &String| {
        part != "."
            && part != ".."
            && !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-'))
    };
    if parts.len() < 2 || !parts.iter().all(valid) {
        return None;
    }
    Some(format!("{host}/{}", parts.join("/")).to_lowercase())
}

/// `[user@]host.tld:path` where the path does not start with `//` and holds no whitespace.
fn scp_parts(text: &str) -> Option<(String, String)> {
    let (left, path) = text.split_once(':')?;
    if path.is_empty() || path.starts_with("//") || path.chars().any(char::is_whitespace) {
        return None;
    }
    let host = match left.rsplit_once('@') {
        Some((user, host)) => {
            if user.is_empty()
                || !user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return None;
            }
            host
        }
        None => left,
    };
    let labels: Vec<&str> = host.split('.').collect();
    let valid = labels.len() >= 2
        && labels
            .iter()
            .all(|label| !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    valid.then(|| (host.to_lowercase(), path.to_string()))
}

/// Recognises only credential-free canonical GitHub SSH or HTTPS URLs; the lower-case `owner/repo` they name.
pub fn remote_repo(value: &str) -> Option<String> {
    if value.chars().any(|c| (c as u32) <= 32) {
        return None;
    }
    let path = if let Some(rest) = value.strip_prefix("git@github.com:") {
        if rest.is_empty() || rest.contains(['?', '#']) {
            return None;
        }
        rest.to_string()
    } else {
        let parsed = Url::parse(value).ok()?;
        if parsed.query().is_some() || parsed.fragment().is_some() || parsed.password().is_some() {
            return None;
        }
        if parsed.host_str() != Some("github.com") {
            return None;
        }
        match parsed.scheme() {
            "https" if parsed.username().is_empty() && parsed.port().is_none() => {}
            "ssh" if parsed.username() == "git" && matches!(parsed.port(), None | Some(22)) => {}
            _ => return None,
        }
        parsed.path().trim_start_matches('/').to_string()
    };
    let path = path.strip_suffix(".git").unwrap_or(&path);
    is_repo_name(path).then(|| path.to_lowercase())
}

/// A branch name safe to put in a refspec: Git's rules for what a ref may not contain, plus a length cap.
pub fn branch_name(value: &str) -> Result<&str, FailureCode> {
    let bad = value.is_empty()
        || value.len() > 240
        || value.starts_with(['-', '/', '.'])
        || value.ends_with(['/', '.'])
        || value.ends_with(".lock")
        || value
            .chars()
            .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || value.contains("..")
        || value.contains("@{")
        || value.contains("//")
        || value == "@"
        || value
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with(".lock"));
    if bad {
        Err(config_error("Invalid target branch"))
    } else {
        Ok(value)
    }
}

// ------------------------------------------------------------------------------------------------------ policy

/// The `source_sync` enrollment of a project, as configured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSyncSpec {
    #[serde(default)]
    pub remote: Option<String>,
    #[serde(default)]
    pub branches: Vec<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
}

/// A validated `source_sync` enrollment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePolicy {
    pub github_repo: String,
    pub remote: String,
    pub branches: Vec<String>,
    pub default_branch: Option<String>,
}

/// The branch a run froze as its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceContext {
    pub github_repo: String,
    pub branch: String,
}

fn trusted_repo(value: Option<&str>) -> Result<&str, FailureCode> {
    match value {
        Some(repo) if is_repo_name(repo) => Ok(repo),
        _ => Err(config_error("Source synchronization requires a trusted github_repo")),
    }
}

/// Validates the enrollment: a trusted repository, a remote name, an explicit branch allowlist of 1 to 100 and a
/// default inside it. None when the project has no source sync.
pub fn policy(project: &ProjectSpec) -> Result<Option<SourcePolicy>, FailureCode> {
    let Some(spec) = &project.source_sync else {
        return Ok(None);
    };
    let repo = trusted_repo(project.github_repo.as_deref())?;
    let remote = spec.remote.as_deref().unwrap_or("origin");
    let remote_ok =
        remote.len() <= 64 && is_identifier(remote) && remote != "." && remote != ".." && !remote.starts_with('.');
    if !remote_ok {
        return Err(config_error("Source sync remote must be an enrolled remote name"));
    }
    if spec.branches.is_empty() || spec.branches.len() > 100 {
        return Err(config_error("Source sync requires an explicit branch allowlist"));
    }
    let mut branches: Vec<String> = Vec::new();
    for branch in &spec.branches {
        let branch = branch_name(branch)?.to_string();
        if !branches.contains(&branch) {
            branches.push(branch);
        }
    }
    let mut default = spec.default_branch.clone().or_else(|| project.default_branch.clone());
    if default.is_none() && branches.len() == 1 {
        default = Some(branches[0].clone());
    }
    if let Some(default) = &default
        && !branches.iter().any(|b| b == branch_name(default).unwrap_or(""))
    {
        return Err(config_error("Source sync default branch is not enrolled"));
    }
    Ok(Some(SourcePolicy {
        github_repo: repo.to_string(),
        remote: remote.to_string(),
        branches,
        default_branch: default,
    }))
}

/// Freezes a user-selected allowed branch; later stages retain it. Once frozen, source and merge destination are
/// independent: changing the destination never replaces the saved base.
pub fn select_source(
    project: &ProjectSpec,
    previous: Option<&SourceContext>,
    target_branch: Option<&str>,
) -> Result<Option<SourceContext>, FailureCode> {
    let Some(settings) = policy(project)? else {
        return if previous.is_some() {
            Err(config_error("Source sync enrollment was removed from an active run"))
        } else {
            Ok(None)
        };
    };
    if let Some(previous) = previous {
        validate_context(project, previous)?;
        return Ok(Some(previous.clone()));
    }
    let Some(branch) = target_branch.or(settings.default_branch.as_deref()) else {
        return Err(config_error(
            "Select an enrolled source branch or configure its trusted default",
        ));
    };
    let branch = branch_name(branch)?;
    if !settings.branches.iter().any(|b| b == branch) {
        return Err(config_error(
            "Selected source branch is outside the enrolled branch allowlist",
        ));
    }
    Ok(Some(SourceContext {
        github_repo: settings.github_repo,
        branch: branch.to_string(),
    }))
}

/// Checks a context against this worker's own enrollment.
pub fn validate_context(project: &ProjectSpec, context: &SourceContext) -> Result<SourcePolicy, FailureCode> {
    let Some(settings) = policy(project)? else {
        return Err(config_error("This worker has no enrolled source sync policy"));
    };
    let repo_ok = trusted_repo(Some(&context.github_repo))
        .is_ok_and(|repo| repo.to_lowercase() == settings.github_repo.to_lowercase());
    let branch_ok = branch_name(&context.branch).is_ok_and(|b| settings.branches.iter().any(|allowed| allowed == b));
    if !repo_ok || !branch_ok {
        return Err(config_error("Requested source is outside this worker's enrollment"));
    }
    Ok(settings)
}

// ------------------------------------------------------------------------------------------------------ fetch

/// Fetches only the enrolled branch into a private ref and returns the base: the pinned one when it is on the
/// fetched branch, the branch head when nothing is pinned. A force-pushed or unrelated history is rejected.
pub fn synchronize(
    git: &Git,
    root: &Path,
    project: &ProjectSpec,
    context: &SourceContext,
    base: Option<&str>,
    run_id: &str,
) -> Result<String, FailureCode> {
    let settings = validate_context(project, context)?;
    if let Some(base) = base
        && !is_revision(base)
    {
        return Err(config_error("Invalid pinned source commit"));
    }
    let urls = git.try_git(root, &["remote", "get-url", "--all", &settings.remote])?;
    let listed = urls.lines();
    if !urls.ok()
        || listed.len() != 1
        || remote_repo(&listed[0]).as_deref() != Some(settings.github_repo.to_lowercase().as_str())
    {
        return Err(config_error(
            "Enrolled source remote does not match the trusted GitHub repository",
        ));
    }
    let branch = &context.branch;
    let reference = format!(
        "refs/kordlet/source/{}",
        sha256_hex(format!("{run_id}\0{}\0{branch}", settings.github_repo).as_bytes())
    );
    let shallow = git.try_git(root, &["rev-parse", "--is-shallow-repository"])?;
    if !shallow.ok() || !matches!(shallow.text(), "true" | "false") {
        return Err(config_error(
            "Cannot determine enrolled repository history completeness",
        ));
    }
    let refspec = format!("+refs/heads/{branch}:{reference}");
    let mut args = vec![
        "-c",
        "credential.interactive=false",
        "-c",
        "core.askPass=",
        "-c",
        "http.followRedirects=false",
        "fetch",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        "--no-auto-maintenance",
    ];
    if shallow.text() == "true" {
        args.push("--unshallow");
    }
    args.extend(["--", &settings.remote, &refspec]);
    if !git.run_unchecked(root, &args, Duration::from_secs(60))?.ok() {
        return Err(config_error(
            "Trusted source fetch failed; check this worker's existing Git access",
        ));
    }
    let fetched = git.try_git(root, &["rev-parse", "--verify", &format!("{reference}^{{commit}}")])?;
    let head = fetched.text().to_string();
    if !fetched.ok() || !is_revision(&head) {
        return Err(config_error("Trusted source fetch did not return a commit"));
    }
    let Some(base) = base else {
        follow_in_managed_clone(git, root, project, &settings.github_repo, branch, &head);
        return Ok(head);
    };
    if !git
        .try_git(root, &["cat-file", "-e", &format!("{base}^{{commit}}")])?
        .ok()
    {
        return Err(config_error(
            "Pinned source commit is unavailable from the fetched allowed branch",
        ));
    }
    if !git.is_ancestor(root, base, &head)? {
        return Err(config_error(
            "Pinned source commit is outside the fetched allowed branch; replan after reconciliation",
        ));
    }
    follow_in_managed_clone(git, root, project, &settings.github_repo, branch, &head);
    Ok(base.to_string())
}

/// In a worker-private managed clone (never checked out, marked as ours for `github_repo`), points the clone's own
/// `branch` at the fetched `head` after a sync that succeeded. The project's warm-worktree mirror fetches the clone's
/// branches as its `origin/*`, so a clone branch left where the clone was made would show a job a stale or unrelated
/// `origin/<branch>` after the repository moved on or had its history rewritten. An owner's own checkout is never
/// changed. The branch never moves back to a head it already holds (a sync that fetched earlier than another), the
/// move applies only if the branch did not change meanwhile, and a move that cannot be made is a warning, never the
/// job's failure: the job's own base comes from the private ref.
fn follow_in_managed_clone(git: &Git, root: &Path, project: &ProjectSpec, github_repo: &str, branch: &str, head: &str) {
    if !project.managed || !marked_for(root, github_repo) {
        return;
    }
    let name = format!("refs/heads/{branch}");
    let current = match git.try_git(
        root,
        &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")],
    ) {
        Ok(found) if found.ok() && is_revision(found.text()) => Some(found.text().to_string()),
        Ok(_) => None,
        Err(_) => return,
    };
    let old = match &current {
        Some(current) if current == head || git.is_ancestor(root, head, current).unwrap_or(true) => return,
        Some(current) => current.clone(),
        // No branch yet: create it only if it still does not exist.
        None => "0".repeat(head.len()),
    };
    let moved = git
        .try_git(
            root,
            &[
                "update-ref",
                "-m",
                "kordlet: follow the enrolled branch",
                &name,
                head,
                &old,
            ],
        )
        .is_ok_and(|out| out.ok());
    if !moved {
        tracing::warn!(branch, "the managed source's branch was not moved to the fetched head");
    }
}

/// Whether `root` is a managed clone this worker made for `github_repo`: a real `.git` directory (not a link) holding
/// our ownership marker that names that repository.
fn marked_for(root: &Path, github_repo: &str) -> bool {
    let git_dir = root.join(".git");
    let marker = git_dir.join(OWNER_MARKER);
    if !std::fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir())
        || !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file())
    {
        return false;
    }
    std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|value| {
            value["github_repo"]
                .as_str()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(github_repo))
        })
}

// ------------------------------------------------------------------------------------------------------ managed

/// The name of the marker inside a managed clone's `.git` that says this worker made it.
pub const OWNER_MARKER: &str = "kordlet-owner.json";

/// Why a managed source could not be provisioned; only these reasons are ever shown, never Git's own output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManagedError {
    #[error("repository_access_required")]
    AccessRequired,
    #[error("repository_remote_mismatch")]
    RemoteMismatch,
    #[error("managed_source_conflict")]
    SourceConflict,
    #[error("repository_connection_failed")]
    ConnectionFailed,
}

/// `<sources>/<project>`: where a managed project's private clone lives.
pub fn managed_path(sources: &Path, project: &str) -> Result<PathBuf, FailureCode> {
    if !is_identifier(project) {
        return Err(config_error("Invalid project"));
    }
    Ok(sources.join(project))
}

/// Whether `path` is a clone this worker made for this project and repository: a real (not symlinked) directory
/// with a real `.git` directory whose marker names both.
pub fn is_owned(path: &Path, project: &str, github_repo: &str) -> bool {
    let dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let marker = path.join(".git").join(OWNER_MARKER);
    if !dir(path) || !dir(&path.join(".git")) || !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()) {
        return false;
    }
    std::fs::read_to_string(&marker)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|value| value == serde_json::json!({"project": project, "github_repo": github_repo}))
}

/// Clones the project's repository without a checkout into `<sources>/<project>`, verifies that its origin is the
/// trusted repository, marks it as ours and moves it into place. An existing clone is left alone when it is ours
/// and refused otherwise. Retained sources are never deleted here.
pub fn provision(git: &Git, sources: &Path, project: &str, github_repo: &str) -> Result<(), ManagedError> {
    provision_from(
        git,
        sources,
        project,
        github_repo,
        &format!("https://github.com/{github_repo}.git"),
    )
}

pub(crate) fn provision_from(
    git: &Git,
    sources: &Path,
    project: &str,
    github_repo: &str,
    clone_url: &str,
) -> Result<(), ManagedError> {
    let target = managed_path(sources, project).map_err(|_| ManagedError::SourceConflict)?;
    if std::fs::symlink_metadata(&target).is_ok() {
        return if is_owned(&target, project, github_repo) {
            Ok(())
        } else {
            Err(ManagedError::SourceConflict)
        };
    }
    std::fs::create_dir_all(sources).map_err(|_| ManagedError::ConnectionFailed)?;
    if std::fs::symlink_metadata(sources).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(ManagedError::SourceConflict);
    }
    let temporary = sources.join(format!(
        ".provision-{}-{}",
        std::process::id(),
        kordlet_proc::continuous_us()
    ));
    let outcome = clone_into(git, sources, &temporary, project, github_repo, clone_url, &target);
    if std::fs::symlink_metadata(&temporary).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&temporary);
    }
    outcome
}

fn clone_into(
    git: &Git,
    sources: &Path,
    temporary: &Path,
    project: &str,
    github_repo: &str,
    clone_url: &str,
    target: &Path,
) -> Result<(), ManagedError> {
    let args = [
        "-c",
        "credential.interactive=false",
        "-c",
        "http.followRedirects=false",
        "clone",
        "--no-checkout",
        "--",
        clone_url,
        &super::checkout::path_arg(temporary),
    ];
    let cloned = git
        .run_unchecked(sources, &args, Duration::from_secs(180))
        .map_err(|_| ManagedError::ConnectionFailed)?;
    if !cloned.ok() {
        return Err(ManagedError::AccessRequired);
    }
    let origin = git
        .run_unchecked(
            temporary,
            &["remote", "get-url", "--all", "origin"],
            Duration::from_secs(15),
        )
        .map_err(|_| ManagedError::ConnectionFailed)?;
    if !origin.ok() || remote_repo(origin.text()).as_deref() != Some(github_repo.to_lowercase().as_str()) {
        return Err(ManagedError::RemoteMismatch);
    }
    let marker_dir = temporary.join(".git");
    if !std::fs::symlink_metadata(&marker_dir).is_ok_and(|m| m.is_dir()) {
        return Err(ManagedError::SourceConflict);
    }
    let marker = serde_json::json!({"project": project, "github_repo": github_repo}).to_string();
    std::fs::write(marker_dir.join(OWNER_MARKER), marker).map_err(|_| ManagedError::ConnectionFailed)?;
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(ManagedError::SourceConflict);
    }
    std::fs::rename(temporary, target).map_err(|_| ManagedError::ConnectionFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(branches: &[&str], default: Option<&str>) -> ProjectSpec {
        ProjectSpec {
            root: PathBuf::from("/nonexistent"),
            github_repo: Some("Acme/Demo".into()),
            source_sync: Some(SourceSyncSpec {
                remote: None,
                branches: branches.iter().map(|b| b.to_string()).collect(),
                default_branch: default.map(str::to_string),
            }),
            ..ProjectSpec::default()
        }
    }

    #[test]
    fn identities_drop_credentials_and_suffixes_and_refuse_odd_hosts() {
        for url in [
            "https://user:token@GitHub.com/Acme/Demo.git",
            "git@github.com:acme/demo.git",
            "ssh://git@github.com:22/acme/demo",
        ] {
            assert_eq!(repo_identity(url).as_deref(), Some("github.com/acme/demo"), "{url}");
        }
        assert_eq!(repo_identity("https://localhost/acme/demo"), None);
        assert_eq!(repo_identity("https://github.com/acme"), None);
        assert_eq!(repo_identity("ftp://github.com/acme/demo"), None);
        assert_eq!(
            remote_repo("https://github.com/Acme/Demo.git").as_deref(),
            Some("acme/demo")
        );
        assert_eq!(remote_repo("https://user@github.com/acme/demo"), None);
        assert_eq!(remote_repo("https://github.com/acme/demo?x=1"), None);
        assert_eq!(remote_repo("https://example.com/acme/demo"), None);
    }

    #[test]
    fn only_an_enrolled_branch_can_be_frozen_and_a_frozen_one_is_kept() {
        let enrolled = project(&["main", "release/1"], Some("main"));
        let chosen = select_source(&enrolled, None, Some("release/1")).unwrap().unwrap();
        assert_eq!(chosen.branch, "release/1");
        assert!(select_source(&enrolled, None, Some("other")).is_err());
        assert!(select_source(&enrolled, None, Some("../main")).is_err());
        // Once frozen, a different destination does not replace the source.
        let kept = select_source(&enrolled, Some(&chosen), Some("main")).unwrap().unwrap();
        assert_eq!(kept, chosen);
        let outside = SourceContext {
            github_repo: "acme/demo".into(),
            branch: "other".into(),
        };
        assert!(validate_context(&enrolled, &outside).is_err());
        assert!(select_source(&project(&["a", "b"], None), None, None).is_err());
        assert!(policy(&project(&["main"], Some("dev"))).is_err());
    }

    #[test]
    fn a_managed_clone_whose_origin_is_not_the_trusted_repository_is_refused_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let sources = dir.path().join("managed");
        let origin = kordlet_testkit::fixture_repo::FixtureRepo::create(
            &dir.path().join("fixture"),
            &kordlet_testkit::fixture_repo::RepoSpec {
                name: "demo".into(),
                branch: "main".into(),
                files: Default::default(),
                commits: vec![],
            },
        )
        .unwrap();
        let git = Git::new(dir.path());
        let url = origin.origin().to_string_lossy().into_owned();
        let error = provision_from(&git, &sources, "demo", "acme/demo", &url).unwrap_err();
        assert_eq!(error, ManagedError::RemoteMismatch);
        assert!(!sources.join("demo").exists());
        assert_eq!(
            std::fs::read_dir(&sources).unwrap().count(),
            0,
            "the temporary clone was removed"
        );
        // A directory that is not ours is a conflict; one with our marker is left alone.
        std::fs::create_dir_all(sources.join("demo").join(".git")).unwrap();
        assert_eq!(
            provision_from(&git, &sources, "demo", "acme/demo", &url).unwrap_err(),
            ManagedError::SourceConflict
        );
        std::fs::write(
            sources.join("demo").join(".git").join(OWNER_MARKER),
            r#"{"project":"demo","github_repo":"acme/demo"}"#,
        )
        .unwrap();
        assert!(is_owned(&sources.join("demo"), "demo", "acme/demo"));
        provision_from(&git, &sources, "demo", "acme/demo", &url).unwrap();
    }
}
