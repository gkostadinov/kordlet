"""Read-only GitHub branch observations from a worker's existing CLI login."""
from __future__ import annotations
from datetime import datetime, timezone
import json
import re
import shutil
import subprocess


def collect(projects: dict) -> dict:
    observations = {}
    for project_id, project in projects.items():
        repo = project.get("github_repo")
        if not project.get("github_metadata", False) or not isinstance(repo, str) or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
            continue
        binary = shutil.which(project.get("github_cli", "gh"))
        if not binary:
            continue
        def read(path):
            result = subprocess.run([binary, "api", path], capture_output=True, timeout=10, stdin=subprocess.DEVNULL)
            if result.returncode or len(result.stdout) > 2 * 1024 * 1024:
                raise ValueError("GitHub metadata unavailable")
            return json.loads(result.stdout)
        try:
            metadata = read("repos/" + repo)
            default = metadata["default_branch"]
            branches = []
            for page in range(1, 6):
                values = read(f"repos/{repo}/branches?per_page=100&page={page}")
                if not isinstance(values, list):
                    raise ValueError("Invalid branches")
                branches.extend({"name": item["name"], "protected": bool(item.get("protected"))} for item in values)
                if len(values) < 100:
                    break
            observations[project_id] = {"repo": repo, "default_branch": default, "branches": branches[:500],
                "truncated": len(values) == 100 and page == 5, "observed_at": datetime.now(timezone.utc).isoformat()}
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
            # No stderr/authentication material leaves this read-only adapter.
            continue
    return observations
