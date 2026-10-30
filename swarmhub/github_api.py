"""Bounded read-only GitHub metadata; credential values never leave this adapter."""
from __future__ import annotations
import json
import re
import subprocess
import urllib.error
import urllib.request

from .config import read_secret
from .procs import NO_WINDOW


class GitHubUnavailable(ValueError):
    pass


class GitHubNotFound(GitHubUnavailable):
    """GitHub answered 404, e.g. for a commit that was never pushed."""


def branch_name(value):
    if not isinstance(value, str) or not 1 <= len(value) <= 240 or value.startswith(("-", "/", ".")) or value.endswith(("/", ".", ".lock")):
        raise ValueError("Invalid target branch")
    if any(ord(c) <= 32 or ord(c) == 127 or c in "~^:?*[\\" for c in value) or ".." in value or "@{" in value or "//" in value or value == "@":
        raise ValueError("Invalid target branch")
    if any(part.startswith(".") or part.endswith(".lock") for part in value.split("/")):
        raise ValueError("Invalid target branch")
    return value


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class GitHubAPI:
    def __init__(self, project):
        self.repo = project.get("github_repo")
        self.token_file = project.get("github_token_file")
        self.gh_binary = project.get("github_cli", "gh")
        self.use_cli = project.get("github_cli_fallback", True)
        self.opener = urllib.request.build_opener(_NoRedirect())

    def _read(self, suffix):
        if not isinstance(self.repo, str) or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", self.repo) or any(part in {".", ".."} for part in self.repo.split("/")):
            raise GitHubUnavailable("GitHub repository is not configured")
        path = "repos/" + self.repo + suffix
        try:
            if self.token_file:
                token = read_secret(self.token_file)
                request = urllib.request.Request("https://api.github.com/" + path, headers={"Authorization": "Bearer " + token,
                    "Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "Kordlet/0.1"})
                with self.opener.open(request, timeout=12) as response:
                    raw = response.read(1024 * 1024 + 1)
            elif self.use_cli:
                result = subprocess.run([self.gh_binary, "api", "--hostname", "github.com", path], creationflags=NO_WINDOW, stdin=subprocess.DEVNULL,
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=15, check=False)
                if result.returncode:
                    try:
                        missing = json.loads(result.stdout[:4096]).get("status") == "404"
                    except (ValueError, AttributeError):
                        missing = False
                    raise (GitHubNotFound if missing else GitHubUnavailable)("GitHub metadata is unavailable; check the configured read access")
                raw = result.stdout
            else:
                request = urllib.request.Request("https://api.github.com/" + path, headers={"Accept": "application/vnd.github+json", "User-Agent": "Kordlet/0.1"})
                with self.opener.open(request, timeout=12) as response:
                    raw = response.read(1024 * 1024 + 1)
            if len(raw) > 1024 * 1024:
                raise GitHubUnavailable("GitHub metadata exceeded the response limit")
            return json.loads(raw)
        except GitHubUnavailable:
            raise
        except urllib.error.HTTPError as error:
            error.close()
            raise (GitHubNotFound if error.code == 404 else GitHubUnavailable)("GitHub metadata is unavailable; check repository access") from None
        except (OSError, ValueError, subprocess.SubprocessError, urllib.error.URLError):
            raise GitHubUnavailable("GitHub metadata is unavailable; check configured read access") from None

    def branches(self):
        output = []
        try:
            for page in range(1, 11):
                rows = self._read("/branches?per_page=100&page=" + str(page))
                if not isinstance(rows, list):
                    raise GitHubUnavailable("GitHub returned an invalid branch list")
                for item in rows:
                    if not isinstance(item, dict) or not isinstance(item.get("protected"), bool):
                        raise GitHubUnavailable("GitHub returned invalid branch metadata")
                    output.append({"name": branch_name(item.get("name")), "protected": item["protected"]})
                if len(rows) < 100:
                    return {"available": True, "branches": output, "default_branch": self.default_branch()}
            return {"available": True, "branches": output, "default_branch": self.default_branch(), "truncated": True}
        except (GitHubUnavailable, ValueError):
            return {"available": False, "branches": [], "reason": "Configure trusted github_repo and repository read access; no branches were fabricated"}

    def default_branch(self):
        try:
            metadata = self._read("")
            return branch_name(metadata.get("default_branch")) if isinstance(metadata, dict) else None
        except (ValueError, GitHubUnavailable):
            return None

    def pushed_branch(self, target_branch, tested_commit):
        """The destination now contains the exact tested head (a later push may already sit on top of it)."""
        from urllib.parse import quote
        if not isinstance(tested_commit, str) or not re.fullmatch(r"[a-f0-9]{40}", tested_commit):
            raise ValueError("Invalid tested commit")
        row = self._read("/compare/" + tested_commit + "..." + quote(branch_name(target_branch), safe=""))
        if not isinstance(row, dict) or row.get("status") not in {"identical", "ahead"} or row.get("behind_by") != 0:
            raise GitHubUnavailable("The destination does not contain the exact tested head")
        return {"merged": True, "target_branch": target_branch, "head": tested_commit, "method": "direct_push", "merge_commit": tested_commit}

    def merged_pull_request(self, number, target_branch, tested_commit):
        if isinstance(number, bool) or not isinstance(number, int) or number <= 0:
            raise ValueError("Invalid pull request number")
        row = self._read("/pulls/" + str(number))
        if (not isinstance(row, dict) or row.get("merged") is not True or row.get("base", {}).get("ref") != branch_name(target_branch)
                or row.get("head", {}).get("sha") != tested_commit):
            raise GitHubUnavailable("Pull request is not merged from the exact tested head into the requested branch")
        return {"merged": True, "target_branch": target_branch, "head": tested_commit, "pr_number": number,
                "pr_url": "https://github.com/" + self.repo + "/pull/" + str(number)}
