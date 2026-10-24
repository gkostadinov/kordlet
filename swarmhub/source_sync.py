"""Enrolled GitHub branch selection and bounded, read-only source synchronization."""
from __future__ import annotations

import hashlib
import re
from urllib.parse import urlsplit

from .config import ConfigError
from .github_api import branch_name


def _repo(value):
    if (not isinstance(value, str) or len(value) > 200
            or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", value)
            or any(part in {".", ".."} for part in value.split("/"))):
        raise ConfigError("Source synchronization requires a trusted github_repo")
    return value


def policy(project):
    value = project.get("source_sync")
    if value is None:
        return None
    if not isinstance(value, dict) or set(value) - {"remote", "branches", "default_branch"}:
        raise ConfigError("Invalid enrolled source sync policy")
    repo = _repo(project.get("github_repo"))
    remote = value.get("remote", "origin")
    if (not isinstance(remote, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", remote)
            or remote in {".", ".."}):
        raise ConfigError("Source sync remote must be an enrolled remote name")
    branches = value.get("branches")
    if not isinstance(branches, list) or not 1 <= len(branches) <= 100:
        raise ConfigError("Source sync requires an explicit branch allowlist")
    branches = list(dict.fromkeys(branch_name(branch) for branch in branches))
    default = value.get("default_branch", project.get("default_branch"))
    if default is None and len(branches) == 1:
        default = branches[0]
    if default is not None and branch_name(default) not in branches:
        raise ConfigError("Source sync default branch is not enrolled")
    return {"github_repo": repo, "remote": remote, "branches": branches, "default_branch": default}


def select_source(project, run):
    """Freeze a user-selected allowed branch; subsequent stages retain it."""
    settings = policy(project)
    previous = run.get("source_context")
    if settings is None:
        if previous is not None:
            raise ConfigError("Source sync enrollment was removed from an active run")
        return None
    if previous is not None:
        validate_context(project, previous)
        # The initial destination selects the planning source. Once frozen,
        # source and merge destination are independent: changing the latter
        # must never replace the saved base or strand an existing checkpoint.
        return dict(previous)
    branch = run.get("target_branch") or settings["default_branch"]
    if branch is None:
        raise ConfigError("Select an enrolled source branch or configure its trusted default")
    branch = branch_name(branch)
    if branch not in settings["branches"]:
        raise ConfigError("Selected source branch is outside the enrolled branch allowlist")
    return {"github_repo": settings["github_repo"], "branch": branch}


def validate_context(project, context):
    settings = policy(project)
    if settings is None:
        raise ConfigError("This worker has no enrolled source sync policy")
    if (not isinstance(context, dict) or set(context) != {"github_repo", "branch"}
            or _repo(context.get("github_repo")).casefold() != settings["github_repo"].casefold()
            or branch_name(context.get("branch")) not in settings["branches"]):
        raise ConfigError("Requested source is outside this worker's enrollment")
    return settings


def _remote_repo(value):
    """Recognize only credential-free canonical GitHub SSH/HTTPS URLs."""
    if not isinstance(value, str) or any(ord(c) <= 32 for c in value):
        return None
    match = re.fullmatch(r"git@github\.com:([^?#]+)", value)
    if match:
        path = match[1]
    else:
        try:
            parsed = urlsplit(value)
            if parsed.query or parsed.fragment or parsed.password or parsed.hostname != "github.com":
                return None
            if parsed.scheme == "https" and parsed.username is None and parsed.port is None:
                path = parsed.path.lstrip("/")
            elif parsed.scheme == "ssh" and parsed.username == "git" and parsed.port in (None, 22):
                path = parsed.path.lstrip("/")
            else:
                return None
        except ValueError:
            return None
    if path.endswith(".git"):
        path = path[:-4]
    try:
        return _repo(path).casefold()
    except ConfigError:
        return None


def synchronize(git, root, local, context, base, run_id):
    """Fetch only an enrolled branch; keep the primary working tree untouched.

    The controller's pinned base is never replaced with another worker's HEAD.
    A branch that moved forward can supply it; a force-pushed/unrelated history
    cannot silently change the task's source and is rejected.
    """
    settings = validate_context(local, context)
    if base is not None and (not isinstance(base, str) or not re.fullmatch(r"[a-f0-9]{40}", base)):
        raise ConfigError("Invalid pinned source commit")
    result = git(root, "remote", "get-url", "--all", settings["remote"], check=False)
    urls = result.stdout.splitlines()
    if result.returncode or len(urls) != 1 or _remote_repo(urls[0]) != settings["github_repo"].casefold():
        raise ConfigError("Enrolled source remote does not match the trusted GitHub repository")
    branch = context["branch"]
    ref = "refs/kordlet/source/" + hashlib.sha256((str(run_id) + "\0" + settings["github_repo"] + "\0" + branch).encode()).hexdigest()
    # All options are fixed. The remote comes only from private enrollment, and
    # the branch passed validation and both controller/worker allowlists.
    common = ("-c", "credential.interactive=false", "-c", "core.askPass=", "-c", "http.followRedirects=false")
    shallow = git(root, "rev-parse", "--is-shallow-repository", check=False)
    if shallow.returncode or shallow.stdout.strip() not in {"true", "false"}:
        raise ConfigError("Cannot determine enrolled repository history completeness")
    history = ("--unshallow",) if shallow.stdout.strip() == "true" else ()
    result = git(root, *common, "fetch", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head",
                 "--no-auto-maintenance", *history, "--", settings["remote"], "+refs/heads/" + branch + ":" + ref,
                 timeout=60, check=False)
    if result.returncode:
        raise ConfigError("Trusted source fetch failed; check this worker's existing Git access")
    fetched = git(root, "rev-parse", "--verify", ref + "^{commit}", check=False)
    head = fetched.stdout.strip()
    if fetched.returncode or not re.fullmatch(r"[a-f0-9]{40}", head):
        raise ConfigError("Trusted source fetch did not return a commit")
    if base is None:
        return head
    if git(root, "cat-file", "-e", base + "^{commit}", check=False).returncode:
        raise ConfigError("Pinned source commit is unavailable from the fetched allowed branch")
    if git(root, "merge-base", "--is-ancestor", base, head, check=False).returncode:
        raise ConfigError("Pinned source commit is outside the fetched allowed branch; replan after reconciliation")
    return base
