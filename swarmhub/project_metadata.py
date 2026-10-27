"""Read-only GitHub branch observations from a worker's existing CLI login."""
from __future__ import annotations
from datetime import datetime, timezone
import json
import re
import shutil
import subprocess

from .github_api import branch_name
from .procs import NO_WINDOW


def collect(projects: dict) -> dict:
    observations = {}
    for project_id, project in projects.items():
        repo = project.get("github_repo")
        if (not project.get("github_metadata", False) or not isinstance(repo, str)
                or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo)
                or any(part in {".", ".."} for part in repo.split("/"))):
            continue
        configured = project.get("github_cli", "gh")
        if not isinstance(configured, str) or not configured or "\0" in configured:
            continue
        binary = shutil.which(configured)
        if not binary:
            continue
        def read(path):
            result = subprocess.run([binary, "api", "--hostname", "github.com", path], creationflags=NO_WINDOW, capture_output=True, timeout=10, stdin=subprocess.DEVNULL)
            if result.returncode or len(result.stdout) > 2 * 1024 * 1024:
                raise ValueError("GitHub metadata unavailable")
            return json.loads(result.stdout)
        try:
            metadata = read("repos/" + repo)
            default = branch_name(metadata["default_branch"])
            branches = []
            for page in range(1, 6):
                values = read(f"repos/{repo}/branches?per_page=100&page={page}")
                if not isinstance(values, list):
                    raise ValueError("Invalid branches")
                for item in values:
                    if not isinstance(item, dict) or not isinstance(item.get("protected"), bool):
                        raise ValueError("Invalid branch metadata")
                    branches.append({"name": branch_name(item.get("name")), "protected": item["protected"]})
                if len(values) < 100:
                    break
            observations[project_id] = {"repo": repo, "default_branch": default, "branches": branches[:500],
                "truncated": len(values) == 100 and page == 5, "observed_at": datetime.now(timezone.utc).isoformat()}
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
            # No stderr/authentication material leaves this read-only adapter.
            continue
    return observations
