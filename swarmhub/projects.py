"""Owner-managed, verify-only GitHub projects and private worker enrollment.

Repository metadata is read using the operator's existing gh login. API clients
cannot supply credentials, filesystem roots or publication policy.
"""
from __future__ import annotations

import base64
from contextlib import contextmanager
from copy import deepcopy
import hashlib
import json
import re
import shlex
import shutil
import subprocess
import time
from urllib.parse import quote, urlsplit

from .config import identifier
from .github_api import branch_name
from .store import now

_KEY = "managed_projects"
_HARNESS = {"codex", "claude"}
_CREATE = {"github_repo", "name", "planner_harness", "test_command", "worker_ids", "idempotency_key"}
_EDIT = _CREATE - {"github_repo"}


@contextmanager
def _locked(c):
    # Heartbeat/register callers already hold the controller transaction.
    with c.lock:
        if c.store.db.in_transaction:
            yield
        else:
            with c.store.transaction():
                yield


def normalize_repo(value):
    if not isinstance(value, str) or len(value) > 240 or any(ord(ch) <= 32 for ch in value):
        raise ValueError("Use a GitHub owner/repository or HTTPS repository URL")
    if value.startswith("github.com/"):
        value = "https://" + value
    if value.startswith("git@github.com:"):
        value = value.removeprefix("git@github.com:")
    if value.startswith("https://"):
        parsed = urlsplit(value)
        if (parsed.hostname != "github.com" or parsed.username or parsed.password or parsed.port
                or parsed.query or parsed.fragment):
            raise ValueError("Use a credential-free github.com repository URL")
        value = parsed.path.removeprefix("/").removesuffix("/")
    value = value.removesuffix(".git")
    if (not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,99}/[A-Za-z0-9][A-Za-z0-9_.-]{0,99}", value)
            or any(part in {".", ".."} for part in value.split("/"))):
        raise ValueError("Use a GitHub owner/repository or HTTPS repository URL")
    return value


def _text(value, name, limit=120):
    if not isinstance(value, str) or not value.strip() or len(value) > limit or any(ord(ch) < 32 for ch in value):
        raise ValueError("Invalid " + name)
    return value.strip()


def _command(value):
    if value is None or value == "":
        return "", []
    text = _text(value, "verification command", 2000)
    try:
        argv = shlex.split(text)
    except ValueError:
        raise ValueError("Use one verification command with quoted arguments") from None
    if (not argv or len(argv) > 100 or any(item in {";", "&&", "||", "|", ">", ">>", "<", "&"} for item in argv)
            or any(ch in text for ch in ("\x00", "\r", "\n")) or "=" in argv[0]
            or argv[0].startswith("-")):
        raise ValueError("Use one executable and its arguments; shell pipelines are not supported")
    # Portable interpreter marker resolved by each worker's trusted runtime.
    if argv[0] in {"python", "python3"}:
        argv[0] = "@python"
    return text, [argv]


def _cli(c):
    configured = c.config.get("project_management", {}).get("github_cli")
    if configured is None:
        configured = c.config.get("github_connections", {}).get("default", {}).get("github_cli", "gh")
    if not isinstance(configured, str) or not configured or "\x00" in configured:
        return None
    return shutil.which(configured)


class _Unavailable(Exception):
    pass


def _read(binary, path):
    if not binary:
        raise _Unavailable("GitHub CLI is unavailable on the controller; configure its existing repository read login")
    try:
        result = subprocess.run([binary, "api", "--hostname", "github.com", path],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=12, check=False)
        if result.returncode:
            raise _Unavailable("GitHub repository read failed; check its name and the controller's existing gh login and access")
        if len(result.stdout) > 2 * 1024 * 1024:
            raise _Unavailable("GitHub metadata exceeded the response limit")
        return json.loads(result.stdout)
    except (OSError, subprocess.SubprocessError, ValueError):
        raise _Unavailable("GitHub metadata is unavailable; check the controller's existing repository read access") from None


def _suggest(binary, repo, default):
    """Read bounded manifest data, never execute repository content."""
    try:
        suffix = "?ref=" + quote(default, safe="")
        listing = _read(binary, "repos/" + repo + "/contents/" + suffix)
        if not isinstance(listing, list):
            return None
        names = {item.get("name"): item.get("type") for item in listing[:1000] if isinstance(item, dict)}
        if names.get("package.json") == "file":
            item = _read(binary, "repos/" + repo + "/contents/package.json" + suffix)
            if isinstance(item, dict) and item.get("encoding") == "base64" and isinstance(item.get("content"), str) and len(item["content"]) <= 200000:
                package = json.loads(base64.b64decode(item["content"], validate=False))
                if isinstance(package, dict) and isinstance(package.get("scripts"), dict) and package["scripts"].get("test"):
                    script = package["scripts"]["test"]
                    if isinstance(script, str) and "no test specified" not in script.lower():
                        return "npm test"
        if names.get("Cargo.toml") == "file":
            return "cargo test"
        if names.get("tests") == "dir" and any(name in names for name in ("pyproject.toml", "setup.py", "setup.cfg")):
            # pytest projects need their declared runner, never assume unittest.
            return None
    except (_Unavailable, ValueError, TypeError):
        pass
    return None


def preview(c, body):
    if not isinstance(body, dict) or set(body) != {"github_repo"}:
        raise ValueError("Preview accepts only github_repo")
    repo = normalize_repo(body["github_repo"])
    binary = _cli(c)
    result = {"github_repo": repo, "name": repo.split("/")[1], "default_branch": None,
              "branches": [], "available": False}
    try:
        metadata = _read(binary, "repos/" + repo)
        if not isinstance(metadata, dict) or normalize_repo(metadata.get("full_name")).casefold() != repo.casefold():
            raise _Unavailable("GitHub repository identity changed; use its current owner/repository")
        repo = normalize_repo(metadata["full_name"])
        default = branch_name(metadata.get("default_branch"))
        branches = []
        truncated = False
        for page in range(1, 6):
            rows = _read(binary, f"repos/{repo}/branches?per_page=100&page={page}")
            if not isinstance(rows, list):
                raise _Unavailable("GitHub returned invalid branch metadata")
            for row in rows:
                if not isinstance(row, dict) or not isinstance(row.get("protected"), bool):
                    raise _Unavailable("GitHub returned invalid branch metadata")
                branches.append({"name": branch_name(row.get("name")), "protected": row["protected"]})
            if len(rows) < 100:
                break
            truncated = page == 5
        if default not in {item["name"] for item in branches}:
            raise _Unavailable("Repository default branch is absent or empty; create its first commit before connecting")
        result.update(github_repo=repo, name=_text(metadata.get("name", repo.split("/")[1]), "repository name"),
                      default_branch=default, branches=branches[:500], available=True, source="github_cli", truncated=truncated)
        suggestion = _suggest(binary, repo, default)
        if suggestion:
            result["suggested_test_command"] = suggestion
    except (_Unavailable, ValueError, TypeError) as error:
        result["reason"] = str(error) if isinstance(error, _Unavailable) else "GitHub returned invalid repository metadata"
    return result


def _nodes(c):
    nodes = {item["id"]: item for item in c.store.all("nodes")}
    workers = {item["id"]: item for item in c.store.all("workers")}
    known = set(nodes) | set(workers) | set(c.config.get("worker_tokens", {}))
    return nodes, workers, known


def _selection(c, value=None):
    nodes, workers, known = _nodes(c)
    if value is None:
        return sorted(key for key, worker in workers.items() if key in known and not nodes.get(key, {}).get("revoked")
                      and nodes.get(key, {}).get("enabled", True) and time.time() - worker.get("last_seen", 0) < 45)
    if (not isinstance(value, list) or len(value) > 64 or any(not isinstance(item, str) for item in value)
            or len(set(value)) != len(value)):
        raise ValueError("Select enrolled worker IDs")
    selected = []
    for worker_id in value:
        identifier(worker_id, "worker id")
        if worker_id not in known or nodes.get(worker_id, {}).get("revoked"):
            raise ValueError("Worker is unknown or revoked; select an enrolled node")
        selected.append(worker_id)
    return sorted(selected)


def _project_id(repo):
    slug = re.sub(r"[^a-z0-9]+", "-", repo.casefold()).strip("-")[:70]
    return "repo-" + slug + "-" + hashlib.sha256(repo.casefold().encode()).hexdigest()[:8]


def _receipt(c, key, digest):
    value = c.store.setting("project_request:" + hashlib.sha256(key.encode()).hexdigest())
    if value and value["digest"] != digest:
        from .controller import Conflict
        raise Conflict("This idempotency key was already used for different project settings")
    return value


def _grant(c, project_id, old, selected):
    nodes, workers, known = _nodes(c)
    allowlists = c.config.setdefault("worker_projects", {})
    for worker_id in set(old) | set(selected):
        node = nodes.get(worker_id, {})
        if worker_id not in known or node.get("revoked"):
            continue
        existing = set(node.get("projects", allowlists.get(worker_id, workers.get(worker_id, {}).get("projects", []))))
        configured = set(allowlists.get(worker_id, existing))
        if worker_id in selected:
            existing.add(project_id)
            configured.add(project_id)
        else:
            existing.discard(project_id)
            configured.discard(project_id)
        node = {**node, "id": worker_id, "projects": sorted(existing)}
        c.store.put("nodes", node)
        allowlists[worker_id] = sorted(configured)


def initialize(c):
    """Restore owner settings after process restart without reviving revoked nodes."""
    with _locked(c):
        definitions = c.store.setting(_KEY, {})
        for project_id, project in definitions.items():
            current = c.config.setdefault("projects", {}).get(project_id)
            if current is not None and not current.get("managed"):
                raise ValueError("Managed project ID conflicts with operator configuration")
            c.config["projects"][project_id] = deepcopy(project)
            _grant(c, project_id, [], project.get("selected_workers", []))


def _busy(c, project_id):
    return any(job.get("project") == project_id and job.get("status") == "running" for job in c.store.all("jobs"))


def create(c, body):
    if not isinstance(body, dict) or set(body) - _CREATE or "github_repo" not in body:
        raise ValueError("Project accepts only repository, name, lead, verification command and selected workers")
    repo = normalize_repo(body["github_repo"])
    key = _text(body.get("idempotency_key"), "idempotency key", 200)
    normalized = {**body, "github_repo": repo.casefold()}
    digest = hashlib.sha256(json.dumps(normalized, sort_keys=True).encode()).hexdigest()
    with _locked(c):
        saved = _receipt(c, key, digest)
        if saved:
            return {"project": _public(c, saved["project_id"], c.config["projects"][saved["project_id"]]), "created": False}
    metadata = preview(c, {"github_repo": repo})
    if not metadata["available"]:
        raise ValueError(metadata["reason"])
    repo = metadata["github_repo"]
    name = _text(body.get("name", metadata["name"]), "project name")
    planner = body.get("planner_harness", "codex")
    if not isinstance(planner, str) or planner not in _HARNESS:
        raise ValueError("Choose Codex or Claude as lead")
    command, argv = _command(body.get("test_command", ""))
    project_id = _project_id(repo)
    with _locked(c):
        saved = _receipt(c, key, digest)
        if saved:
            return {"project": _public(c, saved["project_id"], c.config["projects"][saved["project_id"]]), "created": False}
        definitions = c.store.setting(_KEY, {})
        if project_id in c.config.get("projects", {}) or any(p.get("github_repo", "").casefold() == repo.casefold() for p in definitions.values()):
            from .controller import Conflict
            raise Conflict("This repository already has a project; edit that project instead")
        selected = _selection(c, body.get("worker_ids"))
        branches = [metadata["default_branch"]] + [item["name"] for item in metadata["branches"] if item["name"] != metadata["default_branch"]]
        project = {"name": name, "managed": True, "github_repo": repo, "default_branch": metadata["default_branch"],
            "planner_harness": planner, "allowed_harnesses": ["codex", "claude"], "review_harness": planner,
            "completion_action": "verify", "merge_policy": "never", "merge_enabled": False, "auto_merge": False,
            "auto_deploy": False, "authorization": "Owner connected this GitHub repository for implementation and verification only; publication is not authorized.",
            "test_command": command, "test_commands": argv, "selected_workers": selected, "github_metadata": True,
            "source_sync": {"remote": "origin", "branches": branches[:100], "default_branch": metadata["default_branch"]},
            "created_at": now(), "updated_at": now()}
        definitions[project_id] = project
        c.store.set_setting(_KEY, definitions)
        c.store.set_setting("project_request:" + hashlib.sha256(key.encode()).hexdigest(), {"digest": digest, "project_id": project_id})
        c.config.setdefault("projects", {})[project_id] = deepcopy(project)
        _grant(c, project_id, [], selected)
        # Real metadata can immediately populate branch pickers without another call.
        c.store.set_setting("github:" + project_id, {"repo": repo, "default_branch": metadata["default_branch"],
            "branches": metadata["branches"], "observed_at": now(), "truncated": metadata.get("truncated", False)})
        c.store.event("project.created", {"project_id": project_id, "github_repo": repo, "selected_workers": selected})
        return {"project": _public(c, project_id, project), "created": True}


def update(c, project_id, body):
    identifier(project_id, "project")
    if not isinstance(body, dict) or not body or set(body) - _EDIT:
        raise ValueError("Edit accepts only name, lead, verification command and selected workers; repository and publication policy are immutable")
    key = _text(body["idempotency_key"], "idempotency key", 200) if "idempotency_key" in body else None
    digest = hashlib.sha256(json.dumps({"project_id": project_id, **body}, sort_keys=True).encode()).hexdigest()
    with _locked(c):
        definitions = c.store.setting(_KEY, {})
        if project_id not in definitions:
            raise ValueError("Only owner-managed GitHub projects can be edited here")
        if key:
            saved = _receipt(c, key, digest)
            if saved:
                return {"project": _public(c, project_id, c.config["projects"][project_id])}
        if _busy(c, project_id):
            from .controller import Conflict
            raise Conflict("Wait for this project's active jobs to finish before editing its setup")
        project = deepcopy(definitions[project_id])
        if "name" in body:
            project["name"] = _text(body["name"], "project name")
        if "planner_harness" in body:
            if not isinstance(body["planner_harness"], str) or body["planner_harness"] not in _HARNESS:
                raise ValueError("Choose Codex or Claude as lead")
            project["planner_harness"] = project["review_harness"] = body["planner_harness"]
        if "test_command" in body:
            project["test_command"], project["test_commands"] = _command(body["test_command"])
        old = project.get("selected_workers", [])
        if "worker_ids" in body:
            project["selected_workers"] = _selection(c, body["worker_ids"])
        project["updated_at"] = now()
        definitions[project_id] = project
        c.store.set_setting(_KEY, definitions)
        if key:
            c.store.set_setting("project_request:" + hashlib.sha256(key.encode()).hexdigest(), {"digest": digest, "project_id": project_id})
        c.config["projects"][project_id] = deepcopy(project)
        _grant(c, project_id, old, project.get("selected_workers", []))
        c.store.event("project.updated", {"project_id": project_id, "selected_workers": project.get("selected_workers", [])})
        return {"project": _public(c, project_id, project)}


def record_worker_status(c, worker_id, observations):
    identifier(worker_id, "worker id")
    if not isinstance(observations, dict) or len(observations) > 100:
        raise ValueError("Invalid managed project enrollment status")
    with _locked(c):
        node = c.store.get("nodes", worker_id) or {}
        if node.get("revoked"):
            raise PermissionError("Node is revoked")
        clean = {}
        definitions = c.store.setting(_KEY, {})
        for project_id, item in observations.items():
            if project_id not in definitions or worker_id not in definitions[project_id].get("selected_workers", []):
                # Enrollment can be removed between a worker poll and heartbeat.
                # Stale metadata grants no scope and must not kill its daemon.
                continue
            if not isinstance(item, dict) or set(item) - {"status", "reason"} or item.get("status") not in {"connecting", "ready", "error"}:
                raise ValueError("Invalid managed project enrollment status")
            reason = item.get("reason", "")
            if not isinstance(reason, str) or not re.fullmatch(r"[A-Za-z0-9_.-]{0,80}", reason):
                raise ValueError("Enrollment reason must be a bounded status code")
            clean[project_id] = {"status": item["status"], "reason": reason, "observed_at": now()}
        c.store.set_setting("project_enrollment:" + worker_id, clean)


def _public(c, project_id, project):
    managed = project.get("managed") is True
    selected = project.get("selected_workers", []) if managed else []
    nodes, workers, _ = _nodes(c)
    details = []
    for worker_id in selected:
        worker, node = workers.get(worker_id, {}), nodes.get(worker_id, {})
        enabled = node.get("enabled", True) and not node.get("revoked", False)
        online = enabled and time.time() - worker.get("last_seen", 0) < 45
        report = c.store.setting("project_enrollment:" + worker_id, {}).get(project_id, {})
        advertised = project_id in worker.get("projects", [])
        ready = online and advertised and bool(set(worker.get("harnesses", [])) & _HARNESS)
        if not ready and report.get("status") == "ready" and "hub-unavailable" in worker.get("capabilities", []):
            report = {"status": "error", "reason": "hub_unavailable"}
        details.append({"id": worker_id, "online": bool(online), "enabled": bool(enabled), "ready": bool(ready),
                        "status": "ready" if ready else report.get("status", "connecting"), "reason": report.get("reason", "")})
    if not managed:
        status, message = "ready", "Operator-managed project"
        if not project.get("github_repo"):
            message = "Operator-managed fixture/history; connect a GitHub repository with Add project to discover real branches"
    elif not selected:
        status, message = "needs_workers", "Select at least one enrolled worker in Edit project"
    elif not project.get("test_commands"):
        status, message = "needs_checks", "Add the repository's verification command in Edit project before starting implementation"
    elif any(item["ready"] for item in details):
        status, message = "ready", "Repository and verification command are available on an enrolled worker"
    elif not any(item["enabled"] for item in details):
        status, message = "needs_workers", "Selected workers are disabled or revoked; select an enabled worker"
    else:
        status, message = "connecting", "Waiting for a selected worker to connect the repository using its existing GitHub access"
        if any(item.get("reason") == "hub_unavailable" for item in details):
            message = "Selected workers are waiting for their required Agent Hub connection"
        elif any(item["status"] == "error" for item in details):
            message = "A worker could not connect the repository; check its existing GitHub access or select another worker"
    return {"id": project_id, "name": project.get("name", project_id), "managed": managed,
        "kind": "managed" if managed else "fixture" if not project.get("github_repo") else "operator",
        "github_repo": project.get("github_repo"), "default_branch": project.get("default_branch"),
        "planner_harness": project.get("planner_harness", "codex"), "allowed_harnesses": project.get("allowed_harnesses", ["codex", "claude"]),
        "completion_action": project.get("completion_action", "deploy" if project.get("auto_deploy") else "merge"),
        "auto_deploy": bool(project.get("auto_deploy")), "selected_workers": list(selected),
        "test_command": project.get("test_command", ""), "readiness": {"status": status, "message": message, "workers": details}}


def list_projects(c):
    with _locked(c):
        return {"projects": [_public(c, key, project) for key, project in c.config.get("projects", {}).items()]}


def manifests(c, worker_id):
    identifier(worker_id, "worker id")
    with _locked(c):
        nodes, _, known = _nodes(c)
        node = nodes.get(worker_id, {})
        if worker_id not in known or node.get("revoked"):
            raise PermissionError("Worker is not enrolled")
        output = []
        fields = {"name", "managed", "github_repo", "default_branch", "authorization", "completion_action", "merge_policy",
                  "merge_enabled", "auto_deploy", "auto_merge", "allowed_harnesses", "planner_harness", "review_harness",
                  "test_commands", "github_metadata", "source_sync"}
        for project_id, project in c.store.setting(_KEY, {}).items():
            if worker_id in project.get("selected_workers", []) and project_id in node.get("projects", []):
                output.append({"id": project_id, **{key: deepcopy(value) for key, value in project.items() if key in fields}})
        version = hashlib.sha256(json.dumps(output, sort_keys=True).encode()).hexdigest()
        return {"projects": output, "version": version}
