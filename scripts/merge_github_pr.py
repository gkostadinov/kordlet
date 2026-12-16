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
import queue
import threading
from urllib.parse import quote, urlencode


class MergeBlocked(RuntimeError):
    pass


class ChecksFailed(MergeBlocked):
    def __init__(self, checks):
        super().__init__("Known repository checks failed")
        self.checks = checks


def safe_excerpt(value):
    """Small, untrusted diagnostic windows; raw job logs are never persisted."""
    text = str(value)
    for key, secret in os.environ.items():
        if re.search(r"TOKEN|KEY|SECRET|PASSWORD", key, re.I) and len(secret) >= 6:
            text = text.replace(secret, "[redacted]")
    text = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", text)
    text = re.sub(r"(?i)(authorization\s*[:=]\s*|bearer\s+|(?:api[_-]?key|access[_-]?token|password|secret)\s*[:=]\s*)\S+", r"\1[redacted]", text)
    text = re.sub(r"\b(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+|sk-[A-Za-z0-9_-]{12,})\b", "[redacted]", text)
    text = re.sub(r"https?://[^\s\"'<>]+", "[URL omitted]", text)
    return re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]", "", text)


def error_windows(raw, maximum=12000):
    lines = safe_excerpt(raw).splitlines()
    selected = set()
    pattern = re.compile(r"(?i)\b(?:FAILED|FAILURE|panicked|panic|assertion|assert|Traceback|exception|error(?:\b|\[))")
    for index, line in enumerate(lines):
        if pattern.search(line): selected.update(range(max(0, index - 4), min(len(lines), index + 9)))
    return "\n".join(lines[index][:1600] for index in sorted(selected))[:maximum]


def job_log(repo, job_id, maximum=20 * 1024 * 1024):
    """Bound the gh-owned HTTP stream; no headers, download URLs or stderr."""
    process = subprocess.Popen(["gh", "api", "--hostname", "github.com", "--method", "GET",
        "repos/" + repo + "/actions/jobs/" + str(job_id) + "/logs"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    chunks = queue.Queue(maxsize=4); stopped = threading.Event()
    def reader():
        while not stopped.is_set():
            chunk = process.stdout.read(65536)
            while not stopped.is_set():
                try: chunks.put(chunk, timeout=0.1); break
                except queue.Full: pass
            if not chunk: break
    thread = threading.Thread(target=reader, daemon=True); thread.start()
    raw = bytearray(); deadline = time.monotonic() + 60
    try:
        while time.monotonic() < deadline:
            try: chunk = chunks.get(timeout=min(0.2, max(0.01, deadline - time.monotonic())))
            except queue.Empty: continue
            if not chunk:
                if process.wait(timeout=2): raise MergeBlocked("CI job logs are unavailable")
                return bytes(raw).decode("utf-8", "replace")
            if len(raw) + len(chunk) > maximum: raise MergeBlocked("CI job logs exceed the bounded read")
            raw.extend(chunk)
        raise MergeBlocked("CI job log read timed out")
    finally:
        stopped.set()
        if process.poll() is None: process.kill()
        process.wait(timeout=5); thread.join(timeout=1)
        process.stdout.close()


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
        self.ci_autofix = self.env.get("KORDLET_CI_AUTOFIX", "0") == "1"
        # Owner rule: only the default branch merges through a PR; other enrolled branches take the tested head directly.
        self.direct = self.env.get("KORDLET_MERGE_METHOD", "") == "direct"
        self.default_branch = self.env.get("KORDLET_DEFAULT_BRANCH", "")
        if self.direct and (not self.default_branch or self.default_branch == self.env.get("KORDLET_TARGET_BRANCH", "") or self.expected_pr is not None):
            raise MergeBlocked("The default branch and known pull requests are merged only through a pull request")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", self.repo) or any(p in {".", ".."} for p in self.repo.split("/")):
            raise MergeBlocked("A trusted GitHub repository is required")
        if not all(re.fullmatch(r"[a-f0-9]{40}", value) for value in (self.head, self.base)):
            raise MergeBlocked("Exact tested head and base are required")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,95}", self.run_id):
            raise MergeBlocked("Invalid durable run identifier")
        if not self.target or run(["git", "check-ref-format", "--branch", self.target]).decode().strip() != self.target:
            raise MergeBlocked("Invalid enrolled destination branch")
        # EMPTY-TARGET-PR-01: open (or find) the pull request and merge nothing.
        mode = self.env.get("KORDLET_PUBLISH_MODE", "")
        if mode not in ("", "pull_request_only"):
            raise MergeBlocked("Unknown publication mode")
        self.pull_request_only = mode == "pull_request_only"
        if self.pull_request_only and self.direct:
            raise MergeBlocked("A pull-request-only publication never pushes to its destination")
        # PR-BRANCH-NAME-01: the run's readable source branch when the worker names one, else the run's own branch.
        run_source = "codex/kordlet/" + self.run_id
        source = self.env.get("KORDLET_SOURCE_BRANCH", "")
        if not source:
            self.source = run_source
        elif source == run_source or len(source) <= 64 and re.fullmatch(r"kordlet/[a-z0-9]+(?:-[a-z0-9]+)*", source):
            self.source = source
        else:
            raise MergeBlocked("Invalid publication source branch")
        if self.source == self.target:
            raise MergeBlocked("Invalid publication source branch")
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

    def checked_target(self, unpublished=False, protection=True):
        branch = self.api("/branches/" + quote(self.target, safe=""))
        current = branch.get("commit", {}).get("sha")
        if current != self.base:
            if unpublished and isinstance(current, str) and re.fullmatch(r"[a-f0-9]{40}", current):
                # Nothing was pushed yet, so the controller may integrate the newer destination and retest.
                self.receipt("merge-destination-moved.json", {"target_branch": self.target, "target_head": current,
                              "tested_base": self.base, "head": self.head, "source_branch": self.source})
            raise MergeBlocked("Destination changed; integrate and retest before publication")
        if not self.require_protection or not protection:
            # The normal PR merge API (or GitHub's push rules) enforces the repository's own rules.
            # This mode never adds an admin/bypass flag or changes branch settings.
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
        failed = []
        terminal = None
        repairable = True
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
                    terminal = "A repository status check failed; publication needs attention"
                    repairable = False
                for item in items:
                    if not isinstance(item, dict):
                        raise MergeBlocked("Invalid repository check metadata")
                    if kind == "checks":
                        if item.get("head_sha") != self.head:
                            raise MergeBlocked("Repository check belongs to different source")
                        status, conclusion = item.get("status"), item.get("conclusion")
                        if conclusion in {"failure", "cancelled", "action_required", "timed_out", "stale"}:
                            terminal = "A repository check failed or was cancelled; publication needs attention"
                            if conclusion != "failure": repairable = False
                            if conclusion == "failure" and status == "completed":
                                number = item.get("id")
                                if isinstance(number, int) and not isinstance(number, bool) and number > 0:
                                    failed.append(item)
                                    match = re.fullmatch(r"https://github\.com/" + re.escape(self.repo) + r"/actions/runs/([1-9][0-9]*)/job/([1-9][0-9]*)", str(item.get("details_url", "")), re.I)
                                    if match:
                                        workflow = self.api("/actions/runs/" + match[1])
                                        if workflow.get("id") != int(match[1]) or workflow.get("head_sha") != self.head:
                                            raise MergeBlocked("CI workflow identity differs from the verified source")
                                        if workflow.get("status") in {"queued", "in_progress", "waiting", "requested", "pending"}:
                                            waiting = True
                                        elif workflow.get("status") == "completed" and workflow.get("conclusion") == "success":
                                            # A superseding successful rerun can race the
                                            # latest check list. Reobserve; do not repair it.
                                            waiting = True
                                        elif workflow.get("status") != "completed":
                                            raise MergeBlocked("CI workflow outcome is unknown")
                            continue
                        if status in {"queued", "in_progress", "waiting", "requested", "pending"}:
                            waiting = True
                        elif status != "completed" or conclusion not in {"success", "neutral", "skipped"}:
                            raise MergeBlocked("Repository check outcome is unknown; inspect publication")
                    else:
                        status = item.get("state")
                        if status in {"error", "failure"}:
                            terminal = "A repository status check failed; publication needs attention"
                            repairable = False
                            continue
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
        if waiting:
            return True
        if terminal:
            if self.ci_autofix and repairable and failed:
                raise ChecksFailed(failed[:8])
            raise MergeBlocked(terminal)
        return waiting or bool(reviewers or teams) or row.get("mergeable") is None and row.get("mergeable_state") in {None, "unknown"}

    def ci_failed(self, number, checks):
        """Read-only diagnosis of a known open PR; never issues a merge/rerun."""
        row = self.api("/pulls/" + str(number)); self.checked_pr(number, row)
        if (row.get("merged") is not False or row.get("state") != "open" or row.get("draft") is True
                or row.get("head", {}).get("ref") != self.source
                or any(row.get(side, {}).get("repo", {}).get("full_name", "").casefold() != self.repo.casefold() for side in ("head", "base"))):
            raise MergeBlocked("CI recovery requires the exact known open unmerged PR")
        branch = self.api("/branches/" + quote(self.target, safe=""))
        target_head = branch.get("commit", {}).get("sha")
        if branch.get("name") != self.target or not isinstance(target_head, str) or not re.fullmatch(r"[a-f0-9]{40}", target_head):
            raise MergeBlocked("CI recovery destination identity is unavailable")
        records = []; diagnostics = []; remaining = 12000; logs_remaining = 20 * 1024 * 1024
        for item in checks:
            check_id = item["id"]
            check = self.api("/check-runs/" + str(check_id))
            if check.get("id") != check_id or check.get("head_sha") != self.head or check.get("status") != "completed" or check.get("conclusion") != "failure":
                raise MergeBlocked("CI check changed while collecting diagnosis")
            record = {"id": check_id, "name": safe_excerpt(check.get("name", "Failed check"))[:160], "conclusion": "failure"}
            excerpts = []
            output = check.get("output") or {}
            if isinstance(output, dict):
                excerpts.extend(str(output.get(field) or "")[:4000] for field in ("summary", "text"))
            try:
                annotations = self.api("/check-runs/" + str(check_id) + "/annotations?per_page=20&page=1")
                if isinstance(annotations, list) and len(annotations) <= 20:
                    excerpts.extend(str(annotation.get("message", ""))[:1000] for annotation in annotations if isinstance(annotation, dict))
            except MergeBlocked: pass
            snippet = error_windows("\n".join(excerpts), min(4000, remaining))
            match = re.fullmatch(r"https://github\.com/" + re.escape(self.repo) + r"/actions/runs/([1-9][0-9]*)/job/([1-9][0-9]*)", str(check.get("details_url", "")), re.I)
            if match and logs_remaining > 0 and remaining > 0:
                run_id, job_id = int(match[1]), int(match[2])
                job = self.api("/actions/jobs/" + str(job_id))
                check_url = "https://api.github.com/repos/" + self.repo + "/check-runs/" + str(check_id)
                if (job.get("id") != job_id or job.get("run_id") != run_id or job.get("head_sha") != self.head
                        or job.get("status") != "completed" or job.get("conclusion") != "failure"
                        or str(job.get("check_run_url", "")).casefold() != check_url.casefold()):
                    raise MergeBlocked("CI log job does not match the failed check and verified source")
                record.update(run_id=run_id, job_id=job_id)
                try:
                    raw = job_log(self.repo, job_id, logs_remaining)
                    logs_remaining -= len(raw.encode("utf-8", "replace"))
                    snippet = error_windows(raw, remaining) or snippet
                except (OSError, subprocess.SubprocessError, MergeBlocked):
                    pass
                finally:
                    # A failed bounded stream may already have consumed the
                    # full allowance. Never start a second raw log download.
                    logs_remaining = 0
            if snippet and remaining > 0:
                snippet = safe_excerpt(snippet)[:remaining]; remaining -= len(snippet)
                diagnostics.append({"check_id": check_id, "text": snippet})
            records.append(record)
        current = self.api("/pulls/" + str(number)); self.checked_pr(number, current)
        if current.get("merged") is not False or current.get("state") != "open":
            raise MergeBlocked("PR outcome changed during CI diagnosis; reconcile publication")
        receipt = {"failed": True, "pr_number": number, "pr_url": "https://github.com/" + self.repo + "/pull/" + str(number),
            "head": self.head, "target_branch": self.target, "target_head": target_head, "source_branch": self.source,
            "checks": records, "diagnostics": diagnostics, "observed_at": time.time()}
        self.receipt("merge-ci-failed.json", receipt)
        return receipt

    def push_direct(self, tree):
        """Fast-forward the destination to the exact tested head, with no pull request.

        Nothing is forced: GitHub refuses a push that is not a fast-forward and still
        applies the branch's own rules. A destination that moved is reported, never merged.
        """
        self.checked_target(unpublished=True, protection=False)
        run(["git", "merge-base", "--is-ancestor", self.base, self.head])
        self.receipt("merge-progress.json", {"head": self.head, "target_branch": self.target, "phase": "pushing_direct"})
        try:
            run(["git", "-c", "credential.interactive=false", "-c", "http.followRedirects=false",
                 "-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential",
                 "push", "--porcelain", "https://github.com/" + self.repo + ".git", self.head + ":refs/heads/" + self.target])
        except MergeBlocked:
            self.checked_target(unpublished=True, protection=False)  # moved meanwhile: reported as such
            raise
        if self.api("/branches/" + quote(self.target, safe="")).get("commit", {}).get("sha") != self.head:
            raise MergeBlocked("GitHub has not confirmed the pushed destination; inspect publication")
        receipt = {"merged": True, "target_branch": self.target, "head": self.head, "method": "direct_push",
                   "merge_commit": self.head, "tree": tree}
        self.receipt("merge-result.json", receipt)
        return receipt

    def open_pull_request(self, protection=True):
        self.checked_target(unpublished=True, protection=protection)
        # Fixed repository URL and create-only refspec; never force/update an existing ref.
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
        if self.pull_request_only:
            body = (self.title + ".\n\nThe implementation was integrated with " + self.target +
                    " and passed the enrolled verification commands and independent review. Kordlet opened this pull request"
                    " and merged nothing: review and merge it here.\n\nVerified head: " + self.head + ".\nKordlet run: " + self.run_id)
        else:
            body = (self.title + ".\n\nThe implementation was integrated into " + self.target +
                    " and passed the enrolled verification commands and independent review.\n\nVerified head: " + self.head + ".\nKordlet run: " + self.run_id)
        return self.api("/pulls", {"title": self.title, "body": body, "head": self.source, "base": self.target})

    def open_only(self, existing):
        """EMPTY-TARGET-PR-01: push the tested head to the source branch, open its pull request (or find the open one) and
        merge nothing. Nothing merges, so the destination's protection is not required; it must still be the tested base."""
        pr = existing[0] if existing else self.open_pull_request(protection=False)
        number = pr.get("number")
        if isinstance(number, bool) or not isinstance(number, int) or number <= 0:
            raise MergeBlocked("Missing pull request identity")
        self.receipt("merge-progress.json", {"head": self.head, "pr_number": number, "phase": "pr_created"})
        row = self.api("/pulls/" + str(number))
        self.checked_pr(number, row)
        if row.get("merged") is not False or row.get("state") != "open" or row.get("head", {}).get("ref") != self.source:
            raise MergeBlocked("The pull request is not open from the exact tested head; inspect publication")
        receipt = {"pull_request_opened": True, "merged": False, "method": "pull_request_only", "target_branch": self.target,
                   "head": self.head, "source_branch": self.source, "pr_number": number,
                   "pr_url": "https://github.com/" + self.repo + "/pull/" + str(number)}
        self.receipt("merge-result.json", receipt)
        pending = self.evidence / "merge-pending.json"
        if pending.is_file() and not pending.is_symlink():
            pending.unlink()
        return receipt

    def publish(self, *, dry_run=False, wait_seconds=600, defer_pending=False):
        if run(["git", "rev-parse", "HEAD"]).decode().strip() != self.head or run(["git", "status", "--porcelain", "--untracked-files=no"]).strip():
            raise MergeBlocked("Working source differs from the exact tested snapshot")
        tree = run(["git", "rev-parse", self.head + "^{tree}"]).decode().strip()
        if dry_run:
            self.checked_target()
            return {"dry_run": True, "repository": self.repo, "target_branch": self.target, "head": self.head, "source_branch": self.source}
        if self.direct:
            return self.push_direct(tree)
        query = urlencode({"state": "all", "head": self.repo.split("/")[0] + ":" + self.source, "base": self.target})
        if self.expected_pr is not None:
            recorded = self.api("/pulls/" + str(self.expected_pr))
            self.checked_pr(self.expected_pr, recorded)
            existing = [recorded]
        else:
            existing = self.api("/pulls?" + query)
        if not isinstance(existing, list) or len(existing) > 1:
            raise MergeBlocked("Ambiguous prior PR; inspect before retrying")
        if self.pull_request_only:
            return self.open_only(existing)
        pr = existing[0] if existing else self.open_pull_request()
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
            if defer_pending and (row.get("merged") is not False or row.get("state") != "open" or row.get("draft") is True):
                raise MergeBlocked("Pull request is not an exact open publication request")
            try:
                waiting = self.checks_waiting(row) if defer_pending else False
            except ChecksFailed as failure:
                return self.ci_failed(number, failure.checks)
            self.checked_target()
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
