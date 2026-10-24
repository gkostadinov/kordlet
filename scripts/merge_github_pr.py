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
        expected_pr = self.env.get("KORDLET_PUBLICATION_PR_NUMBER", "")
        if not isinstance(expected_pr, str) or expected_pr and not re.fullmatch(r"[1-9][0-9]{0,11}", expected_pr):
            raise MergeBlocked("Invalid trusted pending pull request identity")
        self.expected_pr = int(expected_pr) if expected_pr else None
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

    def checked_pr(self, number, row):
        head = row.get("head") if isinstance(row, dict) else None
        base = row.get("base") if isinstance(row, dict) else None
        if (not isinstance(head, dict) or not isinstance(base, dict) or head.get("sha") != self.head
                or base.get("ref") != self.target or row.get("number", number) != number):
            raise MergeBlocked("Pull request source or destination changed")
        if self.expected_pr is not None and (isinstance(row.get("number"), bool) or row.get("number") != self.expected_pr):
            raise MergeBlocked("Recorded pull request identity is missing or changed")
        if (head.get("ref", self.source) != self.source
                or self.expected_pr is not None and head.get("ref") != self.source):
            raise MergeBlocked("Pull request repository or source branch changed")
        for side in (head, base):
            repo = side.get("repo", None if self.expected_pr is not None else {"full_name": self.repo})
            if not isinstance(repo, dict) or not isinstance(repo.get("full_name"), str) or repo["full_name"].casefold() != self.repo.casefold():
                raise MergeBlocked("Pull request repository or source branch changed")

    def checks_waiting(self, row):
        """Bounded read-only observations; a terminal failure never means waiting."""
        waiting = False
        for kind, suffix, field in (("checks", "/check-runs?filter=latest", "check_runs"), ("statuses", "/status?", "statuses")):
            seen = 0
            expected_total = None
            for page in range(1, 6):
                response = self.api("/commits/" + self.head + suffix + ("&" if kind == "checks" else "") + "per_page=100&page=" + str(page))
                total = response.get("total_count") if isinstance(response, dict) else None
                items = response.get(field) if isinstance(response, dict) else None
                if (isinstance(total, bool) or not isinstance(total, int) or not 0 <= total <= 500
                        or not isinstance(items, list) or len(items) > 100 or seen + len(items) > total
                        or expected_total is not None and total != expected_total):
                    raise MergeBlocked("Check metadata is unavailable or exceeds the bounded poll")
                expected_total = total
                if kind == "statuses" and (response.get("state") not in {"pending", "success", "failure", "error"}
                                           or response.get("sha", self.head) != self.head):
                    raise MergeBlocked("Repository status metadata is unknown or belongs to different source")
                if kind == "statuses" and response.get("state") in {"failure", "error"}:
                    raise MergeBlocked("A repository status check failed; publication needs attention")
                for item in items:
                    if not isinstance(item, dict):
                        raise MergeBlocked("Invalid repository check metadata")
                    if kind == "checks":
                        if item.get("head_sha") != self.head:
                            raise MergeBlocked("Repository check belongs to different source")
                        status, conclusion = item.get("status"), item.get("conclusion")
                        if conclusion in {"failure", "cancelled", "action_required", "timed_out", "stale"}:
                            raise MergeBlocked("A repository check failed or was cancelled; publication needs attention")
                        if status in {"queued", "in_progress", "waiting", "requested", "pending"}:
                            waiting = True
                        elif status != "completed" or conclusion not in {"success", "neutral", "skipped"}:
                            raise MergeBlocked("Repository check outcome is unknown; inspect publication")
                    else:
                        status = item.get("state")
                        if status in {"error", "failure"}:
                            raise MergeBlocked("A repository status check failed; publication needs attention")
                        if status == "pending": waiting = True
                        elif status != "success":
                            raise MergeBlocked("Repository status outcome is unknown; inspect publication")
                seen += len(items)
                if seen >= total:
                    break
                if not items or page == 5:
                    raise MergeBlocked("Repository check pagination was incomplete; inspect publication")
        reviewers = row.get("requested_reviewers", [])
        teams = row.get("requested_teams", [])
        if not isinstance(reviewers, list) or not isinstance(teams, list):
            raise MergeBlocked("Repository review state is unknown")
        return waiting or bool(reviewers or teams) or row.get("mergeable") is None and row.get("mergeable_state") in {None, "unknown"}

    def publish(self, *, dry_run=False, wait_seconds=600, defer_pending=False):
        if run(["git", "rev-parse", "HEAD"]).decode().strip() != self.head or run(["git", "status", "--porcelain", "--untracked-files=no"]).strip():
            raise MergeBlocked("Working source differs from the exact tested snapshot")
        tree = run(["git", "rev-parse", self.head + "^{tree}"]).decode().strip()
        if dry_run:
            self.checked_target()
            return {"dry_run": True, "repository": self.repo, "target_branch": self.target, "head": self.head, "source_branch": self.source}
        # Fixed repository URL and create-only refspec; never force/update an existing ref.
        query = urlencode({"state": "all", "head": self.repo.split("/")[0] + ":" + self.source, "base": self.target})
        if self.expected_pr is not None:
            recorded = self.api("/pulls/" + str(self.expected_pr))
            self.checked_pr(self.expected_pr, recorded)
            existing = [recorded]
        else:
            existing = self.api("/pulls?" + query)
        if not isinstance(existing, list) or len(existing) > 1:
            raise MergeBlocked("Ambiguous prior PR; inspect before retrying")
        if existing:
            pr = existing[0]
        else:
            self.checked_target()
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
            self.checked_pr(number, row)
            if row.get("merged") is True:
                merged = row
                break
            if row.get("state") == "closed":
                raise MergeBlocked("Pull request was closed without merging; inspect publication")
            self.checked_target()
            if defer_pending and (row.get("merged") is not False or row.get("state") != "open" or row.get("draft") is True):
                raise MergeBlocked("Pull request is not an exact open publication request")
            waiting = self.checks_waiting(row) if defer_pending else False
            # A newly created PR can briefly look clean before workflows register.
            # Persist its identity first; only a later anchored poll may publish it.
            if defer_pending and self.expected_pr is None:
                waiting = True
            # GitHub evaluates required checks/reviews; neither admin nor bypass switches exist here.
            if row.get("mergeable") is True and row.get("mergeable_state") == "clean" and not waiting:
                self.api("/pulls/" + str(number) + "/merge", {"sha": self.head, "merge_method": "merge"}, "PUT")
                # Read actual state after mutation. Lost/ambiguous responses never imply success.
                merged = self.api("/pulls/" + str(number))
                break
            if time.monotonic() >= deadline:
                if (defer_pending and row.get("merged") is False and row.get("state") == "open"
                        and row.get("draft") is not True and row.get("mergeable_state") in {None, "unknown", "blocked", "unstable", "behind", "clean"}
                        and waiting):
                    pending = {"pending": True, "pr_number": number,
                               "pr_url": "https://github.com/" + self.repo + "/pull/" + str(number),
                               "head": self.head, "target_branch": self.target, "phase": "waiting_checks"}
                    self.receipt("merge-pending.json", pending)
                    return pending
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
        pending = self.evidence / "merge-pending.json"
        if pending.is_file() and not pending.is_symlink():
            pending.unlink()
        return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--wait-seconds", type=int, default=600)
    parser.add_argument("--allow-unprotected", action="store_true", help="Use the repository's normal PR rules without requiring extra classic protection")
    parser.add_argument("--defer-pending", action="store_true", help="Record an exact open PR waiting on normal checks/reviews for durable later polling")
    args = parser.parse_args()
    if not 0 <= args.wait_seconds <= 3600:
        parser.error("wait-seconds must be 0–3600")
    try:
        result = GitHubMerge(require_protection=not args.allow_unprotected).publish(dry_run=args.dry_run, wait_seconds=args.wait_seconds,
                                                                               defer_pending=args.defer_pending)
        print(json.dumps(result))
    except MergeBlocked as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
