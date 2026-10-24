#!/usr/bin/env python3
"""Trusted, opt-in GitHub PR publication adapter. Never execute from model text."""
from __future__ import annotations
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import quote, urlencode


class MergeBlocked(RuntimeError):
    pass


def run(argv, *, data=None):
    try:
        result = subprocess.run(argv, input=data, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                timeout=60, check=False)
    except (OSError, subprocess.SubprocessError):
        raise MergeBlocked("Command outcome is uncertain; inspect private receipt before retrying") from None
    if result.returncode:
        raise MergeBlocked("GitHub or Git rejected the operation; normal repository protection remains authoritative")
    if len(result.stdout) > 2 * 1024 * 1024:
        raise MergeBlocked("Operation response exceeded its bound")
    return result.stdout


class GitHubMerge:
    def __init__(self, environment=None, *, require_protection=True):
        self.env = os.environ if environment is None else environment
        self.require_protection = require_protection
        self.repo = self.env.get("KORDLET_GITHUB_REPO", "")
        self.head = self.env.get("KORDLET_EXPECTED_COMMIT", "")
        self.base = self.env.get("KORDLET_BASE_COMMIT", "")
        self.target = self.env.get("KORDLET_TARGET_BRANCH", "")
        self.run_id = self.env.get("KORDLET_RUN_ID", "")
        self.title = " ".join(str(self.env.get("KORDLET_TASK_TITLE", "Kordlet implementation")).split())[:180]
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", self.repo) or any(p in {".", ".."} for p in self.repo.split("/")):
            raise MergeBlocked("A trusted GitHub repository is required")
        if not all(re.fullmatch(r"[a-f0-9]{40}", value) for value in (self.head, self.base)):
            raise MergeBlocked("Exact tested head and base are required")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,95}", self.run_id):
            raise MergeBlocked("Invalid durable run identifier")
        if not self.target or run(["git", "check-ref-format", "--branch", self.target]).decode().strip() != self.target:
            raise MergeBlocked("Invalid enrolled destination branch")
        self.source = "codex/kordlet/" + self.run_id
        self.prefix = "repos/" + self.repo
        self.evidence = Path(self.env.get("KORDLET_EVIDENCE_DIR", ""))
        if not self.evidence.is_absolute() or not self.evidence.is_dir() or self.evidence.is_symlink():
            raise MergeBlocked("A private worker evidence directory is required")

    def api(self, suffix, body=None, method=None):
        argv = ["gh", "api", "--hostname", "github.com", "--method", method or ("POST" if body is not None else "GET"),
                self.prefix + suffix]
        if body is not None:
            argv += ["--input", "-"]
        try:
            return json.loads(run(argv, data=json.dumps(body).encode() if body is not None else None))
        except (ValueError, TypeError):
            raise MergeBlocked("GitHub returned an invalid response") from None

    def receipt(self, name, value):
        target = self.evidence / name
        temporary = target.with_suffix(".tmp")
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as stream:
            json.dump(value, stream); stream.flush(); os.fsync(stream.fileno())
        os.replace(temporary, target)

    def checked_target(self):
        branch = self.api("/branches/" + quote(self.target, safe=""))
        if branch.get("commit", {}).get("sha") != self.base:
            raise MergeBlocked("Destination changed; integrate and retest before publication")
        if not self.require_protection:
            # The normal PR merge API enforces the repository's own rules. This
            # mode never adds an admin/bypass flag or changes branch settings.
            return branch
        if not branch.get("protected"):
            raise MergeBlocked("Destination lacks the enrolled strict protection policy")
        protection = self.api("/branches/" + quote(self.target, safe="") + "/protection")
        checks = protection.get("required_status_checks") or {}
        if (checks.get("strict") is not True or not (checks.get("contexts") or checks.get("checks"))
                or protection.get("enforce_admins", {}).get("enabled") is not True
                or protection.get("allow_force_pushes", {}).get("enabled") is True):
            raise MergeBlocked("Require strict status checks, administrator enforcement and disabled force pushes")
        return branch

    def publish(self, *, dry_run=False, wait_seconds=600):
        if run(["git", "rev-parse", "HEAD"]).decode().strip() != self.head or run(["git", "status", "--porcelain", "--untracked-files=no"]).strip():
            raise MergeBlocked("Working source differs from the exact tested snapshot")
        self.checked_target()
        tree = run(["git", "rev-parse", self.head + "^{tree}"]).decode().strip()
        if dry_run:
            return {"dry_run": True, "repository": self.repo, "target_branch": self.target, "head": self.head, "source_branch": self.source}
        # Fixed repository URL and create-only refspec; never force/update an existing ref.
        query = urlencode({"state": "all", "head": self.repo.split("/")[0] + ":" + self.source, "base": self.target})
        existing = self.api("/pulls?" + query)
        if not isinstance(existing, list) or len(existing) > 1:
            raise MergeBlocked("Ambiguous prior PR; inspect before retrying")
        if existing:
            pr = existing[0]
        else:
            # A push failure may mean the exact branch already exists; inspect it, never overwrite it.
            try:
                run(["git", "-c", "credential.interactive=false", "-c", "http.followRedirects=false",
                     "-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential",
                     "push", "--porcelain", "--force-with-lease=refs/heads/" + self.source + ":",
                     "https://github.com/" + self.repo + ".git", self.head + ":refs/heads/" + self.source])
            except MergeBlocked:
                remote = self.api("/git/ref/heads/" + quote(self.source, safe="/"))
                if remote.get("object", {}).get("sha") != self.head:
                    raise MergeBlocked("Publication branch is occupied by different source") from None
            self.receipt("merge-progress.json", {"head": self.head, "source_branch": self.source, "phase": "pushed"})
            pr = self.api("/pulls", {"title": self.title,
                                     "body": self.title + ".\n\nThe implementation was integrated into " + self.target +
                                     " and passed the enrolled verification commands and independent review.\n\nVerified head: " + self.head + ".\nKordlet run: " + self.run_id,
                                     "head": self.source, "base": self.target})
        number = pr.get("number")
        if isinstance(number, bool) or not isinstance(number, int) or number <= 0:
            raise MergeBlocked("Missing pull request identity")
        self.receipt("merge-progress.json", {"head": self.head, "pr_number": number, "phase": "pr_created"})
        deadline = time.monotonic() + wait_seconds
        while True:
            row = self.api("/pulls/" + str(number))
            if row.get("head", {}).get("sha") != self.head or row.get("base", {}).get("ref") != self.target:
                raise MergeBlocked("Pull request source or destination changed")
            if row.get("merged") is True:
                merged = row
                break
            self.checked_target()
            # GitHub evaluates required checks/reviews; neither admin nor bypass switches exist here.
            if row.get("mergeable") is True and row.get("mergeable_state") == "clean":
                self.api("/pulls/" + str(number) + "/merge", {"sha": self.head, "merge_method": "merge"}, "PUT")
                # Read actual state after mutation. Lost/ambiguous responses never imply success.
                merged = self.api("/pulls/" + str(number))
                break
            if time.monotonic() >= deadline:
                raise MergeBlocked("PR remains pending normal checks/reviews; it has not been marked Done")
            time.sleep(min(10, max(0, deadline - time.monotonic())))
        if merged.get("merged") is not True or not re.fullmatch(r"[a-f0-9]{40}", str(merged.get("merge_commit_sha", ""))):
            raise MergeBlocked("GitHub has not confirmed the completed merge")
        if merged.get("head", {}).get("sha") != self.head or merged.get("base", {}).get("ref") != self.target:
            raise MergeBlocked("The final merged source or destination differs; inspect publication")
        commit = self.api("/git/commits/" + merged["merge_commit_sha"])
        if commit.get("tree", {}).get("sha") != tree:
            raise MergeBlocked("Merged tree differs from tested source; publication needs operator inspection")
        receipt = {"merged": True, "target_branch": self.target, "head": self.head, "pr_number": number,
                   "pr_url": "https://github.com/" + self.repo + "/pull/" + str(number), "merge_commit": merged["merge_commit_sha"], "tree": tree}
        self.receipt("merge-result.json", receipt)
        return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--wait-seconds", type=int, default=600)
    parser.add_argument("--allow-unprotected", action="store_true", help="Use the repository's normal PR rules without requiring extra classic protection")
    args = parser.parse_args()
    if not 0 <= args.wait_seconds <= 3600:
        parser.error("wait-seconds must be 0–3600")
    try:
        result = GitHubMerge(require_protection=not args.allow_unprotected).publish(dry_run=args.dry_run, wait_seconds=args.wait_seconds)
        print(json.dumps(result))
    except MergeBlocked as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
