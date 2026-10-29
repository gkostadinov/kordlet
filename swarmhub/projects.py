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
from pathlib import PurePosixPath, PureWindowsPath
import re
import shlex
import shutil
import subprocess
import time
from urllib.parse import quote, urlsplit

from .config import identifier
from .github_api import branch_name
from .procs import NO_WINDOW
from .store import now

_KEY = "managed_projects"
_CATALOG = "project_catalog"
_BINDINGS = "project_history_bindings"
_SOURCES = "project_catalog_sources"
_ARCHIVED = "archived_projects"
_HARNESS = {"codex", "claude"}
_CREATE = {"github_repo", "name", "planner_harness", "test_command", "worker_ids", "idempotency_key", "auto_install_dependencies", "publication"}
_EDIT = (_CREATE - {"github_repo"}) | {"direct_push"}


def _publication(c, project, value):
    """Owner selects policy; commands and private worker paths stay enrolled locally."""
    if not isinstance(value, dict) or set(value) - {"mode", "branches", "worker_id", "protection"}:
        raise ValueError("Publication accepts a mode, enrolled branches and worker")
    mode = value.get("mode")
    if not isinstance(mode, str) or mode not in {"verify", "manual_merge", "auto_merge"}:
        raise ValueError("Choose verification or merge into the task branch")
    if mode == "verify":
        project.update(completion_action="verify", merge_policy="never", merge_enabled=False, auto_merge=False,
                       merge_commands=[], merge_branches=[], publication={"mode": "verify"})
        project.pop("merge_worker", None); project.pop("default_target_branch", None)
        return
    selected = project.get("selected_workers", [])
    workers = {w["id"]: w for w in c.store.all("workers")}
    enrolled = project.get("source_sync", {}).get("branches", [])
    explicit_branches = value.get("branches") if "branches" in value else None
    if explicit_branches is not None:
        if not isinstance(explicit_branches, list) or not 1 <= len(explicit_branches) <= 100:
            raise ValueError("Select at least one enrolled destination branch")
        explicit_branches = list(dict.fromkeys(branch_name(item) for item in explicit_branches))
        if not set(explicit_branches) <= set(enrolled):
            raise ValueError("Merge destinations must be enrolled source branches")
    elif "branches" in value:
        raise ValueError("Select at least one enrolled destination branch")
    protection = value.get("protection")
    if protection is not None and (not isinstance(protection, str) or protection not in {"strict", "repository"}):
        raise ValueError("Unknown repository protection policy")
    expected_policy = ("protected_pr" if protection == "strict" else "pull_request") if protection is not None else project.get("merge_policy")
    if expected_policy not in {"protected_pr", "pull_request"}:
        expected_policy = None
    explicit_worker = value.get("worker_id")
    if explicit_worker is not None and (not isinstance(explicit_worker, str) or explicit_worker not in selected):
        raise ValueError("Choose an enrolled publication worker")
    preferred = explicit_worker or project.get("merge_worker")
    candidates = [explicit_worker] if explicit_worker else list(dict.fromkeys(([preferred] if preferred in selected else []) + selected))
    from .management import publication_scope
    chosen = None
    for worker_id in candidates:
        worker = workers.get(worker_id, {})
        if not c._node_allows(worker_id) or time.time() - worker.get("last_seen", 0) >= 45:
            continue
        scope = publication_scope(worker, project.get("github_repo"), expected_policy)
        if not scope:
            continue
        allowed = [branch for branch in enrolled if branch in scope["branches"]]
        if explicit_branches is not None:
            if not set(explicit_branches) <= set(allowed):
                continue
            branches = explicit_branches
        else:
            prior = project.get("merge_branches") or allowed
            branches = [branch for branch in prior if branch in allowed]
        if branches:
            chosen = (worker_id, scope["policy"], branches)
            break
    if chosen is None:
        raise ValueError("No fresh selected worker is privately authorized to publish this repository, destination and policy")
    worker_id, policy, branches = chosen
    protection = "strict" if policy == "protected_pr" else "repository"
    project.update(completion_action="merge", merge_policy=policy,
                   merge_enabled=True, auto_merge=mode == "auto_merge", merge_worker=worker_id,
                   merge_commands=[["@adapter:github-merge"]], merge_branches=branches,
                   default_target_branch=project.get("default_target_branch") if project.get("default_target_branch") in branches else branches[0],
                   publication={"mode": mode, "worker_id": worker_id, "branches": branches, "protection": protection})
    project["authorization"] = "Owner authorized implementation, trusted verification and normal GitHub PR merging into the explicitly enrolled destination branches. Never bypass repository rules or deploy without separate enrollment."


@contextmanager
def _locked(c):
    # Heartbeat/register callers already hold the controller transaction.
    with c.lock:
        if c.store.db.in_transaction:
            yield
        else:
            with c.store.transaction():
                yield


@contextmanager
def _catalog_locked(c):
    # SQLite rolls back a rejected batch; restore its in-memory policy overlay
    # as well, including node allowlists changed while adding bindings.
    with c.lock:
        snapshots = {key: deepcopy(c.config.get(key, {})) for key in ("projects", "worker_projects", "history_worker_projects")}
        present = {key for key in snapshots if key in c.config}
        try:
            with _locked(c):
                yield
        except BaseException:
            for key, value in snapshots.items():
                if key in present:
                    c.config[key] = value
                else:
                    c.config.pop(key, None)
            raise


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
    if not isinstance(value, str) or len(value) > 12000:
        raise ValueError("Verification commands must contain at most 12000 characters")
    text = value.replace("\r\n", "\n")
    if any((ord(ch) < 32 and ch != "\n") or 127 <= ord(ch) <= 159 for ch in text):
        raise ValueError("Verification commands cannot contain control characters")
    lines = [line for line in text.split("\n") if line.strip()]
    if len(lines) > 30:
        raise ValueError("Use at most 30 verification commands, one per line")
    normalized, commands = [], []
    for index, line in enumerate(lines, 1):
        if len(line) > 2000:
            raise ValueError("Verification command " + str(index) + " exceeds 2000 characters")
        line = line.strip()
        try:
            argv = shlex.split(line)
        except ValueError:
            raise ValueError("Verification command " + str(index) + " has invalid quoted arguments") from None
        if (not argv or len(argv) > 100 or any(item in {";", "&&", "||", "|", ">", ">>", "<", "&"} for item in argv)
                or "=" in argv[0] or argv[0].startswith("-")):
            raise ValueError("Use one executable and its arguments per line; shell pipelines are not supported")
        # Portable interpreter marker resolved by each worker's trusted runtime.
        if argv[0] in {"python", "python3"}:
            argv[0] = "@python"
        normalized.append(line)
        commands.append(argv)
    return "\n".join(normalized), commands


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
        result = subprocess.run([binary, "api", "--hostname", "github.com", path], creationflags=NO_WINDOW,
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
            project.setdefault("auto_install_dependencies", True)
            project.setdefault("evidence_globs", ["*.png", "*.json"])
            current = c.config.setdefault("projects", {}).get(project_id)
            if current is not None and not current.get("managed"):
                raise ValueError("Managed project ID conflicts with operator configuration")
            c.config["projects"][project_id] = deepcopy(project)
            if project_id not in archived_projects(c):
                _grant(c, project_id, [], project.get("selected_workers", []))
        if definitions:
            c.store.set_setting(_KEY, definitions)
        for project_id, project in c.store.setting(_CATALOG, {}).items():
            current = c.config.setdefault("projects", {}).get(project_id)
            if current is not None and not current.get("catalog"):
                raise ValueError("Catalog project ID conflicts with operator configuration")
            c.config["projects"][project_id] = deepcopy(project)
        from .private_history import kordlet_workspace
        stored = c.store.setting(_BINDINGS, {})
        cleaned = {project_id: [item for item in bindings if not kordlet_workspace(item.get("path", ""))] for project_id, bindings in stored.items()}
        if cleaned != stored:
            # Earlier workers recorded Kordlet's own job worktrees as owner history folders.
            c.store.set_setting(_BINDINGS, cleaned)
        for project_id, bindings in cleaned.items():
            if project_id in c.config.get("projects", {}):
                c.config["projects"][project_id]["history_directories"] = deepcopy(bindings)
        _grant_history(c, None)
        for project_id, project in c.config.get("projects", {}).items():
            if project.get("managed") or project.get("history_directories"):
                _grant_history(c, project_id)


def _directory(machine, path):
    machine = identifier(machine, "history machine")
    if (not isinstance(path, str) or not 1 <= len(path) <= 4096
            or any(ord(char) < 32 or ord(char) == 127 for char in path)
            or re.match(r"^[A-Za-z][A-Za-z0-9+.-]*://", path)
            or path.startswith(("\\\\?\\", "\\\\.\\", "//?/", "//./"))):
        raise ValueError("History directory must be an absolute POSIX or Windows path")
    windows = PureWindowsPath(path).is_absolute()
    parts = re.split(r"[\\/]", path) if windows else path.split("/")
    if any(part in {".", ".."} for part in parts):
        raise ValueError("History directory cannot contain relative path components")
    if windows:
        value = PureWindowsPath(path)
        if value.drive.startswith("\\\\") and any(char in value.drive for char in '<>:"|?*@'):
            raise ValueError("History network paths must not contain credentials or device syntax")
        if any(any(char in '<>:"|?*' for char in part) for part in value.parts[1:]):
            raise ValueError("Invalid Windows history directory")
        normalized = str(value)
    elif PurePosixPath(path).is_absolute():
        normalized = str(PurePosixPath(path))
    else:
        raise ValueError("History directory must be absolute on its source machine")
    # Filesystem roots are not project directory mappings.
    if normalized == "/" or windows and len(PureWindowsPath(normalized).parts) < 2:
        raise ValueError("Select a project directory, not a filesystem root")
    return {"machine": machine, "path": normalized, "subtree": False}


def _binding_key(binding):
    path = binding["path"]
    if PureWindowsPath(path).is_absolute():
        path = str(PureWindowsPath(path)).casefold()
    return binding["machine"], path


def _grant_history(c, project_id):
    # Private history access is a distinct permission. Neither catalog imports
    # nor managed-project bindings may expand code execution node allowlists.
    selected = c.config.get("session_history", {}).get("answer_workers", [])
    if not isinstance(selected, list) or len(selected) > 100:
        raise ValueError("History answer workers must be a bounded owner configuration")
    for worker in selected:
        identifier(worker, "history answer worker")
    nodes, _, known = _nodes(c)
    allowed = {worker for worker in selected if worker in known and not nodes.get(worker, {}).get("revoked")}
    stored = c.store.setting("history_worker_projects", {})
    configured = c.config.get("history_worker_projects", {})
    scopes = {}
    for worker in sorted(allowed):
        projects = set()
        for source in (stored, configured):
            entries = source.get(worker, [])
            if not isinstance(entries, list) or any(not isinstance(value, str) for value in entries):
                raise ValueError("Invalid private history project scopes")
            projects.update(value for value in entries if value in c.config.get("projects", {}))
        if project_id is not None:
            projects.add(project_id)
        if projects:
            scopes[worker] = sorted(projects)
    c.store.set_setting("history_worker_projects", scopes)
    c.config["history_worker_projects"] = deepcopy(scopes)


def add_history_binding(c, project_id, machine, path):
    """Persist an exact, private history mapping without granting execution."""
    identifier(project_id, "project")
    binding = _directory(machine, path)
    with _catalog_locked(c):
        project = c.config.get("projects", {}).get(project_id)
        if project is None:
            raise ValueError("History project is not enrolled")
        stored = c.store.setting(_BINDINGS, {})
        bindings = deepcopy(project.get("history_directories", []))
        for item in stored.get(project_id, []):
            if _binding_key(item) not in {_binding_key(value) for value in bindings}:
                bindings.append(item)
        key = _binding_key(binding)
        if key not in {_binding_key(item) for item in bindings}:
            if len(bindings) >= 100:
                raise ValueError("History directory limit reached for this project")
            bindings.append(binding)
        stored[project_id] = bindings
        c.store.set_setting(_BINDINGS, stored)
        # Read the latest definition while holding the controller lock. A history
        # import must not replace a concurrently edited verification policy.
        for setting in (_KEY, _CATALOG):
            definitions = c.store.setting(setting, {})
            if project_id in definitions:
                definitions[project_id]["history_directories"] = deepcopy(bindings)
                c.store.set_setting(setting, definitions)
        project["history_directories"] = deepcopy(bindings)
        _grant_history(c, project_id)
    return binding


def _catalog_entry(value):
    allowed = {"source_id", "name", "machine", "path", "github_repo"}
    if not isinstance(value, dict) or set(value) - allowed or not {"source_id", "name", "machine", "path"} <= set(value):
        raise ValueError("Catalog entries accept only source_id, name, machine, path and optional github_repo")
    source_id = value["source_id"]
    if not isinstance(source_id, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,199}", source_id):
        raise ValueError("Invalid catalog source ID")
    binding = _directory(value["machine"], value["path"])
    repo = value.get("github_repo")
    if repo is not None:
        repo = normalize_repo(repo)
    return {"source_id": source_id, "name": _text(value["name"], "catalog project name"),
            "machine": binding["machine"], "path": binding["path"], "github_repo": repo}


def import_catalog(c, body):
    """Import owner-reviewed Codex project metadata; never read or clone source."""
    if not isinstance(body, dict) or set(body) - {"entries", "idempotency_key"}:
        raise ValueError("Catalog import accepts entries and optional idempotency_key")
    values = body.get("entries")
    if not isinstance(values, list) or not 1 <= len(values) <= 100:
        raise ValueError("Catalog import requires 1–100 reviewed project entries")
    entries = [_catalog_entry(value) for value in values]
    if len({entry["source_id"] for entry in entries}) != len(entries):
        raise ValueError("Catalog source IDs must be unique in one import")
    key = _text(body["idempotency_key"], "idempotency key", 200) if "idempotency_key" in body else None
    receipt_key = "catalog_request:" + hashlib.sha256(key.encode()).hexdigest() if key else None
    digest = hashlib.sha256(json.dumps(sorted(entries, key=lambda entry: entry["source_id"]), sort_keys=True).encode()).hexdigest()
    with _catalog_locked(c):
        prior = c.store.setting(receipt_key) if receipt_key else None
        if prior:
            if prior["digest"] != digest:
                from .controller import Conflict
                raise Conflict("Catalog idempotency key was already used with different entries")
            return {**prior["counts"], "projects": [_public(c, project_id, c.config["projects"][project_id]) for project_id in prior["project_ids"]]}
        catalog = c.store.setting(_CATALOG, {})
        sources = c.store.setting(_SOURCES, {})
        counts = {"imported": 0, "updated": 0, "reused": 0}
        project_ids = []
        for entry in entries:
            source_id = entry["source_id"]
            if source_id not in sources and len(sources) >= 1000:
                raise ValueError("Catalog source alias limit reached")
            binding = {key: entry[key] for key in ("machine", "path")}
            binding["subtree"] = False
            project_id = sources.get(source_id)
            if project_id is not None and project_id not in c.config.get("projects", {}):
                raise ValueError("Catalog source mapping references a missing project")
            if project_id is None:
                matches = []
                for candidate_id, candidate in c.config.get("projects", {}).items():
                    same_name = candidate.get("name", candidate_id).casefold() == entry["name"].casefold()
                    same_repo = entry["github_repo"] and str(candidate.get("github_repo") or "").casefold() == entry["github_repo"].casefold()
                    same_directory = _binding_key(binding) in {_binding_key(item) for item in candidate.get("history_directories", [])}
                    if same_name and (candidate.get("managed") is True and same_repo or same_directory):
                        matches.append(candidate_id)
                if len(matches) == 1:
                    project_id = matches[0]
                    counts["reused"] += 1
                else:
                    project_id = "catalog-" + hashlib.sha256(source_id.encode()).hexdigest()[:24]
                    if project_id in c.config.get("projects", {}):
                        raise ValueError("Catalog project ID conflicts with an existing project")
                    if len(catalog) >= 1000:
                        raise ValueError("Catalog project limit reached")
                    definition = {"name": entry["name"], "catalog": True, "managed": False, "history_only": True,
                        "github_repo": entry["github_repo"], "planner_harness": "codex", "allowed_harnesses": ["codex", "claude"],
                        "completion_action": "verify", "merge_policy": "never", "merge_enabled": False, "auto_merge": False,
                        "auto_deploy": False, "test_command": "", "test_commands": [], "merge_commands": [], "deploy_commands": [],
                        "authorization": "Owner imported existing project metadata for history and context-only questions. New implementation, source execution and publication are not authorized.",
                        "history_directories": [], "created_at": now(), "updated_at": now()}
                    catalog[project_id] = definition
                    c.config.setdefault("projects", {})[project_id] = deepcopy(definition)
                    c.store.set_setting(_CATALOG, catalog)
                    counts["imported"] += 1
            project = c.config["projects"][project_id]
            known_repo = project.get("github_repo")
            if known_repo and entry["github_repo"] and known_repo.casefold() != entry["github_repo"].casefold():
                from .controller import Conflict
                raise Conflict("Catalog source repository changed; review a separate project mapping")
            before = deepcopy(project)
            if project.get("catalog"):
                project["name"] = entry["name"]
                if not known_repo and entry["github_repo"]:
                    project["github_repo"] = entry["github_repo"]
            add_history_binding(c, project_id, entry["machine"], entry["path"])
            if project.get("catalog"):
                if project != before:
                    counts["updated"] += source_id in sources
                    project["updated_at"] = now()
                # add_history_binding may have updated other catalog definitions.
                catalog = c.store.setting(_CATALOG, {})
                catalog[project_id] = deepcopy(project)
                c.store.set_setting(_CATALOG, catalog)
            sources[source_id] = project_id
            if project_id not in project_ids:
                project_ids.append(project_id)
        c.store.set_setting(_SOURCES, sources)
        c.store.event("project.catalog_imported", {**counts, "project_ids": project_ids})
        if receipt_key:
            c.store.set_setting(receipt_key, {"digest": digest, "counts": counts, "project_ids": project_ids})
        return {**counts, "projects": [_public(c, project_id, c.config["projects"][project_id]) for project_id in project_ids]}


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
    auto_install = body.get("auto_install_dependencies", True)
    if not isinstance(auto_install, bool):
        raise ValueError("Automatic dependency setup must be boolean")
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
            "auto_install_dependencies": auto_install, "evidence_globs": ["*.png", "*.json"],
            "source_sync": {"remote": "origin", "branches": branches[:100], "default_branch": metadata["default_branch"]},
            "created_at": now(), "updated_at": now()}
        if "publication" in body:
            _publication(c, project, body["publication"])
        definitions[project_id] = project
        c.store.set_setting(_KEY, definitions)
        c.store.set_setting("project_request:" + hashlib.sha256(key.encode()).hexdigest(), {"digest": digest, "project_id": project_id})
        c.config.setdefault("projects", {})[project_id] = deepcopy(project)
        _grant(c, project_id, [], selected)
        _grant_history(c, project_id)
        # Real metadata can immediately populate branch pickers without another call.
        c.store.set_setting("github:" + project_id, {"repo": repo, "default_branch": metadata["default_branch"],
            "branches": metadata["branches"], "observed_at": now(), "truncated": metadata.get("truncated", False)})
        c.store.event("project.created", {"project_id": project_id, "github_repo": repo, "selected_workers": selected})
        return {"project": _public(c, project_id, project), "created": True}


def update(c, project_id, body):
    identifier(project_id, "project")
    if not isinstance(body, dict) or not body or set(body) - _EDIT:
        raise ValueError("Edit accepts project settings and enrolled publication policy; repository identity and private commands are immutable")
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
        # How a finished task is published changes nothing a running step uses.
        if _busy(c, project_id) and set(body) - {"direct_push", "idempotency_key"}:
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
        if "auto_install_dependencies" in body:
            if not isinstance(body["auto_install_dependencies"], bool):
                raise ValueError("Automatic dependency setup must be boolean")
            project["auto_install_dependencies"] = body["auto_install_dependencies"]
        old = project.get("selected_workers", [])
        if "worker_ids" in body:
            project["selected_workers"] = _selection(c, body["worker_ids"])
        if "publication" in body:
            _publication(c, project, body["publication"])
        if "direct_push" in body:
            # Merge into enrolled non-default branches without a PR; the default branch always uses one.
            if not isinstance(body["direct_push"], bool):
                raise ValueError("Direct push must be boolean")
            project["direct_push"] = body["direct_push"]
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
    catalog = project.get("catalog") is True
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
    if catalog:
        status, message = "needs_source", "History ready; connect repository and checks to start new work"
    elif not managed:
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
    mode = project.get("publication", {}).get("mode", "auto_merge" if project.get("auto_merge") else "manual_merge" if project.get("merge_enabled") else "verify")
    publication = {"mode": mode, "status": "ready", **({"direct_push": True} if project.get("direct_push") is True else {})}
    if mode in {"manual_merge", "auto_merge"}:
        from .management import publication_scope
        publisher = project.get("merge_worker")
        worker = workers.get(publisher, {})
        scope = publication_scope(worker, project.get("github_repo"), project.get("merge_policy"))
        branches = project.get("merge_branches", [])
        if (publisher not in selected or not c._node_allows(publisher, project_id)
                or time.time() - worker.get("last_seen", 0) >= 45 or project_id not in worker.get("projects", [])
                or not scope or not branches or not set(branches) <= set(scope["branches"])
                or not set(branches) <= set(project.get("source_sync", {}).get("branches", []))):
            publication.update(status="needs_worker", reason="Waiting for a fresh selected publisher authorized for this repository, destination branches and protection policy")
    return {"id": project_id, "name": project.get("name", project_id), "managed": managed,
        "catalog": catalog, "history_only": project.get("history_only") is True,
        "kind": "catalog" if catalog else "managed" if managed else "fixture" if not project.get("github_repo") else "operator",
        "github_repo": project.get("github_repo"), "default_branch": project.get("default_branch"),
        "planner_harness": project.get("planner_harness", "codex"), "allowed_harnesses": project.get("allowed_harnesses", ["codex", "claude"]),
        "completion_action": project.get("completion_action", "deploy" if project.get("auto_deploy") else "merge"),
        "auto_deploy": bool(project.get("auto_deploy")), "selected_workers": list(selected),
        "publication": publication,
        "auto_install_dependencies": bool(project.get("auto_install_dependencies", managed)),
        **({"evidence_globs": list(project.get("evidence_globs", ["*.png", "*.json"]))} if managed else {}),
        "test_command": project.get("test_command", ""), "readiness": {"status": status, "message": message, "workers": details}}


def archived_projects(c) -> dict:
    """Projects the owner deleted: hidden everywhere, withheld from workers, restorable from Trash."""
    value = c.store.setting(_ARCHIVED, {})
    return value if isinstance(value, dict) else {}


def archive(c, project_id, body=None):
    identifier(project_id, "project")
    from .controller import Conflict, TERMINAL
    with _locked(c):
        if project_id not in c.config.get("projects", {}):
            raise KeyError("Unknown project")
        archived = archived_projects(c)
        if project_id not in archived:
            if _busy(c, project_id):
                raise Conflict("Agents are still working on this project; cancel or finish its tasks first")
            active = [run for run in c.store.all("runs") if run.get("project") == project_id and run.get("status") not in TERMINAL
                      and run.get("kind") not in {"session_history", "workspace", "brainstorm"}]
            if active:
                raise Conflict(f"{len(active)} task{'s are' if len(active) != 1 else ' is'} still in progress in this project; cancel or finish {'them' if len(active) != 1 else 'it'} first")
            archived[project_id] = {"archived_at": now(), "name": c.config["projects"][project_id].get("name", project_id)}
            c.store.set_setting(_ARCHIVED, archived)
            definitions = c.store.setting(_KEY, {})
            if project_id in definitions:
                # Workers drop the project from their managed checkouts on the next sync.
                _grant(c, project_id, definitions[project_id].get("selected_workers", []), [])
            c.store.event("project.archived", {"project_id": project_id})
        return {"project": {**_public(c, project_id, c.config["projects"][project_id]), "archived_at": archived[project_id]["archived_at"]}}


def restore(c, project_id, body=None):
    identifier(project_id, "project")
    with _locked(c):
        archived = archived_projects(c)
        if archived.pop(project_id, None) is not None:
            c.store.set_setting(_ARCHIVED, archived)
            definitions = c.store.setting(_KEY, {})
            if project_id in definitions:
                _grant(c, project_id, [], definitions[project_id].get("selected_workers", []))
            c.store.event("project.restored", {"project_id": project_id})
        if project_id not in c.config.get("projects", {}):
            raise KeyError("Unknown project")
        return {"project": _public(c, project_id, c.config["projects"][project_id])}


def list_projects(c, archived=False):
    with _locked(c):
        hidden = archived_projects(c)
        return {"projects": [{**_public(c, key, project), **({"archived_at": hidden[key]["archived_at"]} if key in hidden else {})}
                             for key, project in c.config.get("projects", {}).items() if (key in hidden) == archived]}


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
                  "test_commands", "github_metadata", "source_sync", "auto_install_dependencies", "evidence_globs",
                  "merge_commands", "merge_branches", "merge_worker", "default_target_branch", "direct_push"}
        hidden = archived_projects(c)
        for project_id, project in c.store.setting(_KEY, {}).items():
            if worker_id in project.get("selected_workers", []) and project_id in node.get("projects", []) and project_id not in hidden:
                output.append({"id": project_id, **{key: deepcopy(value) for key, value in project.items() if key in fields}})
        version = hashlib.sha256(json.dumps(output, sort_keys=True).encode()).hexdigest()
        return {"projects": output, "version": version}
