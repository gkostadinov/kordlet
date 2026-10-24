"""Bounded operational facts for read-only questions and concise status replies."""
from __future__ import annotations

from collections import Counter
import json
import math
import re

from .adapters import redact


def _text(value, limit=240):
    if not isinstance(value, str):
        return None
    return re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]", "", redact(value))[:limit]


def _fields(value, fields, limit=120):
    if not isinstance(value, dict): return {}
    result = {}
    for key in fields:
        item = value.get(key)
        if isinstance(item, str): result[key] = _text(item, limit)
        elif isinstance(item, bool): result[key] = item
        elif isinstance(item, int) and abs(item) <= 2**53: result[key] = item
        elif isinstance(item, float) and math.isfinite(item): result[key] = item
    return result


def _publication_wait(run):
    value = run.get("publication_wait")
    if not isinstance(value, dict) or value.get("status") not in {"waiting", "running", "completed", "needs_owner"}:
        return {}
    result = _fields(value, ("status", "job_id", "pr_number", "not_before", "attempt", "limit"), 120)
    result["summary"] = _text(value.get("summary", ""), 400)
    return result


def _ci_recovery(run):
    value = run.get("ci_recovery")
    if not isinstance(value, dict) or value.get("status") not in {"queued", "running", "waiting", "recovered", "needs_owner"}:
        return {}
    result = _fields(value, ("status", "reason_code", "run_id", "job_id"), 120)
    result["summary"] = _text(value.get("summary", ""), 400)
    for key in ("attempt", "limit"):
        number = value.get(key)
        if isinstance(number, int) and not isinstance(number, bool) and 0 <= number <= 1000000:
            result[key] = number
    if isinstance(value.get("requires_owner"), bool): result["requires_owner"] = value["requires_owner"]
    return result


def _completion(value):
    return _fields(value, ("action", "head", "target_branch", "test_job_id", "review_job_id", "merge_job_id", "deploy_job_id",
                           "via_run_id", "source_head", "reason"))


def _delegated_facts(c, run):
    from .ci_recovery import resolve_delegate
    child = resolve_delegate(c, run)
    if not child: raise ValueError("Missing delegated completion")
    checks = _workflow_facts(c, child, completed_receipts=True)["latest_checks"]
    if any(checks.get(stage, {}).get("controller_validated") is not True for stage in ("test", "review")):
        raise ValueError("Delegated check receipts are not valid")
    return {**_fields(child, ("id", "status", "verified_commit")), "latest_checks": checks}


def _stage_facts(c, run, job):
    result = _fields(job, ("id", "stage", "status", "worker_id", "machine", "harness", "attempt"), 120)
    pending = job.get("publication_pending")
    repo = c.config.get("projects", {}).get(run["project"], {}).get("github_repo") or run.get("source_context", {}).get("github_repo")
    if isinstance(pending, dict) and job.get("stage") == "merge":
        number = pending.get("pr_number")
        if (isinstance(repo, str) and re.fullmatch(r"[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}", repo)
                and isinstance(number, int) and not isinstance(number, bool) and 0 < number <= 2**31 - 1
                and pending.get("pr_url") == "https://github.com/" + repo + "/pull/" + str(number)
                and isinstance(pending.get("head"), str) and re.fullmatch(r"[a-f0-9]{40}", pending["head"])
                and pending["head"] == run.get("verified_commit")
                and pending.get("target_branch") == run.get("target_branch")):
            result["publication_pending"] = _fields(pending, ("pending", "pr_number", "pr_url", "head", "target_branch", "phase"), 320)
            result["publication_polling"] = _fields(job.get("publication_polling"), ("polls",))
            if pending.get("pending") is True and job.get("status") == "queued":
                result["execution_state"] = "waiting_for_github_checks_after_prior_publication_attempt"
    return result


def _current_receipts(c, run, jobs, *, completed_receipts=False):
    checks = {}
    for stage in ("test", "review"):
        group = [job for job in jobs if job.get("stage") == stage]
        if not group:
            continue
        job = group[-1]
        receipt = _fields(job, ("id", "status", "attempt"), 120)
        data = job.get("result", {}).get("data", {})
        git = data.get("git", {})
        head = git.get("head")
        if isinstance(head, str) and re.fullmatch(r"[a-f0-9]{40}", head):
            receipt["head"] = head
        expected = run.get("verified_commit") or run.get("tested_commit")
        reference = run.get("tested_job_id" if stage == "test" else "review_job_id")
        validated = (job.get("status") == "succeeded" and job.get("result", {}).get("ok") is True
                     and bool(expected) and head == expected and git.get("base_commit") == run.get("base_commit")
                     and reference in (None, job["id"]))
        receipt["controller_validated"] = validated
        if validated and stage == "test":
            # A completed publication remains historical fact when the owner
            # later changes configured checks. Its successful controller receipt
            # is bound to this exact Test→Review chain by resolve_delegate.
            if not completed_receipts:
                try:
                    c._check_evidence(job, job["result"])
                except (ValueError, TypeError, KeyError):
                    receipt["controller_validated"] = False
                    checks[stage] = receipt
                    continue
            commands = data.get("commands")
            if isinstance(commands, list) and 1 <= len(commands) <= 64 and all(
                    isinstance(item, dict) and isinstance(item.get("returncode"), int)
                    and not isinstance(item["returncode"], bool) and item["returncode"] == 0 for item in commands):
                receipt["commands"] = {"count": len(commands), "exit_codes": [item["returncode"] for item in commands]}
                if completed_receipts: receipt["validation_basis"] = "completed_controller_receipt"
            else:
                receipt["controller_validated"] = False
        elif validated:
            from .controller import structured
            try:
                if structured(job["result"]).get("approved") is True:
                    receipt["approved"] = True
                else:
                    receipt["controller_validated"] = False
            except (ValueError, TypeError, KeyError):
                receipt["controller_validated"] = False
        checks[stage] = receipt
    return checks


def _workflow_facts(c, run, *, completed_receipts=False):
    jobs = [job for job in c.store.all("jobs", run["id"]) if job.get("stage") != "answer"
            and job.get("run_id") == run["id"] and job.get("project") == run["project"]
            and job.get("cycle", 0) == run.get("cycle", 0)]
    result = {"latest_checks": _current_receipts(c, run, jobs, completed_receipts=completed_receipts)}
    active = [job for job in jobs if job.get("status") in {"running", "queued"}]
    if active:
        result["current_stage"] = _stage_facts(c, run, next((job for job in active if job["status"] == "running"), active[0]))
    failed = [job for job in jobs if job.get("status") in {"failed", "blocked", "lost"}]
    if failed:
        job = failed[-1]
        failure = job.get("result", {})
        result["latest_failure"] = {**_fields(job, ("id", "stage", "status", "attempt"), 120),
            "summary": _text(failure.get("summary", ""), 400),
            **_fields(failure.get("data", {}).get("failure"), ("category", "reason"), 120)}
    return result


def linked_actions(c, run):
    records = {}
    for message in c.store.all("messages", run["id"]):
        action = message.get("action")
        if (message.get("source") != "controller_action" or not isinstance(action, dict)
                or action.get("kind") not in {"task", "merge"} or action.get("source_run_id") != run["id"]):
            continue
        record = _fields(action, ("kind", "status", "card_id", "run_id", "source_run_id", "source_head", "target_branch", "reason"))
        record["message_id"] = message["id"]
        child = c.store.get("runs", action.get("run_id", ""))
        if child and child.get("project") == run["project"] and child.get("continuation", {}).get("source_run_id") == run["id"]:
            record["child_status"] = child["status"]
            record["child_summary"] = _text(child.get("summary", ""), 400)
            record["source_context"] = _fields(child.get("source_context"), ("github_repo", "branch"))
            record.update(_fields(child, ("base_commit", "tested_commit", "verified_commit")))
            record["child_completion"] = _completion(child.get("completion"))
            if record["child_completion"].get("via_run_id"):
                record["child_completion"]["delegation_validated"] = False
                try:
                    record["delegated_run"] = _delegated_facts(c, child)
                    record["child_completion"]["delegation_validated"] = True
                except (ValueError, KeyError, TypeError, OSError):
                    pass
            record["ci_recovery"] = _ci_recovery(child)
            record["publication_wait"] = _publication_wait(child)
            record.update(_workflow_facts(c, child))
        elif action.get("run_id"):
            continue
        key = action.get("run_id") or message["id"]
        previous = records.pop(key, {})
        record["request_count"] = previous.get("request_count", 0) + 1
        records[key] = record
    return list(records.values())


def run_facts(c, run):
    facts = _fields(run, ("id", "project", "status", "brain_harness", "base_commit", "tested_commit", "verified_commit",
                          "target_branch", "completion_action"))
    facts["source_context"] = _fields(run.get("source_context"), ("github_repo", "branch"))
    facts["completion"] = _completion(run.get("completion"))
    if isinstance(run.get("completion", {}).get("health"), dict):
        facts["completion"]["health"] = _fields(run["completion"]["health"], ("ok", "revision", "status"))
    facts["publication"] = _fields(run.get("publication"), ("status", "target_branch", "source_head", "integrated_head", "run_id", "pr_url"))
    facts["publication_wait"] = _publication_wait(run)
    facts["ci_recovery"] = _ci_recovery(run)
    facts.update(_workflow_facts(c, run))
    if facts["completion"].get("via_run_id"):
        # A public child ID is not authority. Resolve the private completion
        # receipt, lineage and exact checked/published source before describing it.
        facts["completion"]["delegation_validated"] = False
        try:
            facts["delegated_run"] = _delegated_facts(c, run)
            facts["completion"]["delegation_validated"] = True
        except (ValueError, KeyError, TypeError, OSError):
            pass
        if not facts["completion"]["delegation_validated"]:
            facts["publication"] = {}
    facts["idea"] = _text(run.get("idea", ""), 4000)
    facts["summary"] = _text(run.get("summary", ""), 1200)
    links = linked_actions(c, run)
    facts["linked_actions"] = links[-4:]
    facts["omitted_linked_actions"] = max(0, len(links) - 4)
    for key in ("idea", "summary"):
        while len(json.dumps(facts, ensure_ascii=False)) > 8000 and facts[key]:
            facts[key] = facts[key][:len(facts[key]) // 2]
    while len(json.dumps(facts, ensure_ascii=False)) > 8000 and len(facts["linked_actions"]) > 1:
        facts["linked_actions"].pop(0); facts["omitted_linked_actions"] += 1
    if len(json.dumps(facts, ensure_ascii=False)) > 8000:
        facts["idea"] = facts["summary"] = ""
        for action in facts["linked_actions"]:
            action.pop("child_summary", None)
            action.pop("reason", None)
        # These are descriptions, not revision/check/PR identities.
        for owner in [facts, *facts["linked_actions"]]:
            owner.get("latest_failure", {}).pop("summary", None)
            owner.get("publication_wait", {}).pop("summary", None)
            owner.get("ci_recovery", {}).pop("summary", None)
    if len(json.dumps(facts, ensure_ascii=False)) > 8000:
        # Preserve the latest operational proof when unusually long historical
        # labels exceed the remaining budget. No raw output is a fallback.
        keep = ("id", "project", "status", "source_context", "target_branch", "verified_commit", "completion_action",
                "publication", "publication_wait", "ci_recovery", "delegated_run", "latest_checks", "current_stage", "latest_failure")
        compact = {key: facts[key] for key in keep if key in facts}
        compact["completion"] = facts["completion"]
        compact["linked_actions"] = [{key: action[key] for key in (
            "kind", "status", "run_id", "child_status", "source_context", "source_head", "target_branch",
            "publication_wait", "ci_recovery", "current_stage", "latest_checks", "latest_failure", "request_count") if key in action}
            for action in facts["linked_actions"][-1:]]
        compact["fact_sections_omitted_for_size"] = True
        compact["omitted_linked_actions"] = facts["omitted_linked_actions"]
        facts = compact
    return facts


def current_jobs(c, run):
    """Current source cycle only; superseded plans/repairs are counted separately."""
    jobs = c.store.all("jobs", run["id"])
    current = [job for job in jobs if job["stage"] != "answer" and job.get("cycle", 0) == run.get("cycle", 0)]
    selected = [job for job in current if job["stage"] == "implement"][-12:]
    for stage in ("plan", "test", "review", "merge", "deploy"):
        group = [job for job in current if job["stage"] == stage]
        if group: selected.append(group[-1])
    order = {"plan": 0, "implement": 1, "test": 2, "review": 3, "merge": 4, "deploy": 5}
    selected.sort(key=lambda job: (order.get(job["stage"], 9), job.get("created_at", "")))
    selected_ids = {job["id"] for job in selected}
    history = [job for job in jobs if job["stage"] != "answer" and job["id"] not in selected_ids]
    return selected, {"jobs": len(history), "failed_jobs": sum(job["status"] in {"failed", "blocked", "lost"} for job in history),
                      "stages": dict(Counter(job["stage"] for job in history)),
                      "prior_attempts": sum(len(job.get("attempt_history", [])) for job in jobs if job["stage"] != "answer")}


def _wait_text(value):
    wait = value.get("publication_wait", {})
    phase = value.get("current_stage", {})
    anchor = phase.get("publication_pending", {})
    number = anchor.get("pr_number", wait.get("pr_number"))
    if wait.get("status") not in {"waiting", "running"} or isinstance(number, bool) or not isinstance(number, int) or number <= 0:
        return []
    attempt = phase.get("attempt", wait.get("attempt"))
    prefix = "Checking GitHub PR #" if phase.get("status") == "running" else "Waiting for GitHub checks on PR #"
    line = prefix + str(number)
    if isinstance(attempt, int) and not isinstance(attempt, bool) and attempt > 0:
        line += " after merge attempt " + str(attempt)
    lines = [line + "."]
    for stage, receipt in value.get("latest_checks", {}).items():
        if receipt.get("controller_validated") is not True:
            continue
        if stage == "test" and receipt.get("commands"):
            commands = receipt["commands"]
            lines.append("Verified Test: " + str(commands["count"]) + " trusted commands passed; exits " +
                         ",".join(str(code) for code in commands["exit_codes"]) + ".")
        elif stage == "review" and receipt.get("approved") is True:
            lines.append("Verified Review: approved for exact source " + receipt.get("head", "unrecorded") + ".")
    return lines


def status_text(c, run, *, detailed=False):
    facts = run_facts(c, run)
    lines = []
    publication = facts["publication"]
    links = facts["linked_actions"]
    completion, ci = facts["completion"], facts["ci_recovery"]
    delegated = bool(completion.get("via_run_id"))
    if delegated:
        if completion.get("delegation_validated") is True:
            lines.append("CI repair completed and merged into " + completion.get("target_branch", "the recorded target") +
                         ("; the published revision was deployed." if completion.get("action") == "deploy" else "."))
            lines.append("Published source: " + completion["head"])
            lines.append("Verified and published by repair run: " + facts["delegated_run"]["id"])
            lines.append("Original verified source (unchanged): " + facts.get("verified_commit", "unrecorded"))
            if publication.get("pr_url"): lines.append("GitHub PR: " + publication["pr_url"])
        else:
            lines.append("CI repair completion needs verification; no confirmed delegated publication proof is available.")
    elif ci:
        label = {"queued": "CI repair queued", "running": "CI repair running", "waiting": "CI repair waiting",
                 "recovered": "CI repair recovered", "needs_owner": "CI repair needs owner attention"}[ci["status"]]
        if "attempt" in ci and ci.get("limit", 0) > 0:
            label += " (attempt " + str(ci["attempt"]) + " of " + str(ci["limit"]) + ")"
        lines.append(label + ".")
        if ci.get("summary"): lines.append(ci["summary"])
        if ci.get("run_id"): lines.append("Repair run: " + ci["run_id"])
        lines.append("No confirmed CI repair publication is recorded yet.")
    elif publication.get("status") == "merged":
        lines.append("Merged into " + publication.get("target_branch", "the recorded target") + ".")
        lines.append("Published source: " + str(publication.get("integrated_head", "unrecorded")))
        if publication.get("pr_url"): lines.append("GitHub PR: " + publication["pr_url"])
    elif links:
        latest = links[-1]
        lines.append(("Merge follow-up" if latest["kind"] == "merge" else "Task follow-up") + ": " + latest.get("status", "unrecorded") +
                     (" for " + latest["target_branch"] if latest.get("target_branch") else "") + ".")
        if latest.get("current_stage"):
            phase = latest["current_stage"]
            lines.append("Current linked stage: " + phase.get("stage", "unknown") + " — " + phase.get("status", "unknown"))
        lines.extend(_wait_text(latest))
        if latest.get("source_context", {}).get("branch"):
            lines.append("Linked source branch: " + latest["source_context"]["branch"])
        if latest.get("latest_failure", {}).get("summary"):
            lines.append("Latest linked stage failure: " + latest["latest_failure"]["summary"])
        if latest.get("reason"): lines.append("Action status: " + latest["reason"])
        lines.append("No confirmed merge receipt is recorded for this source yet.")
    elif facts["completion"].get("action") == "merge" or facts["completion"].get("action") == "deploy":
        lines.append("Original completion: " + facts["completion"]["action"] +
                     (" into " + facts["completion"]["target_branch"] if facts["completion"].get("target_branch") else ""))
    if not links and not ci and not delegated:
        lines.extend(_wait_text(facts))
    if not delegated and facts["source_context"].get("branch"):
        lines.append(("Original source branch: " if links else "Source branch: ") + facts["source_context"]["branch"])
    if not delegated and facts.get("target_branch"): lines.append("Configured target branch: " + facts["target_branch"])
    if facts["completion"].get("action") == "verify":
        lines.append("Original task completion: verified; that historical receipt did not publish changes.")
    if not ci and not delegated:
        lines.extend(["Original workflow status: " + run["status"], "Original result: " + (facts.get("summary") or "No summary recorded.")])
    if detailed:
        if completion.get("delegation_validated") is True:
            lines.extend(["", "Repair run verification receipts for published source " + completion["head"] + ":"])
            for stage, receipt in facts["delegated_run"]["latest_checks"].items():
                if receipt.get("controller_validated") is True:
                    lines.append("- " + stage + ": " + receipt["id"] + " | source " + receipt["head"])
            for stage in ("merge", "deploy"):
                if completion.get(stage + "_job_id"):
                    lines.append("- " + stage + ": " + completion[stage + "_job_id"])
        jobs, history = current_jobs(c, run)
        lines.extend(["", ("Original run source cycle " if delegated else "Current source cycle ") + str(run.get("cycle", 0)) +
                      (" receipts (separate from the repair's verification):" if delegated else " receipts:")])
        for job in jobs:
            data = job.get("result", {}).get("data", {})
            git = data.get("git", {})
            worker = c.store.get("workers", job.get("worker_id") or "") or {}
            pieces = [job["stage"] + ": " + job["status"]]
            if job.get("worker_id"): pieces.append("worker " + job["worker_id"])
            if job.get("harness"): pieces.append("harness " + job["harness"])
            machine = job.get("machine") or worker.get("machine")
            if machine: pieces.append("machine " + machine)
            if git.get("head"): pieces.append("source " + git["head"])
            commands = data.get("commands")
            if isinstance(commands, list):
                pieces.append(str(len(commands)) + " trusted commands; exits " + ",".join(str(record.get("returncode")) for record in commands[:30] if isinstance(record, dict)))
            lines.append("- " + " | ".join(pieces))
            if job["stage"] != "plan" and job.get("result", {}).get("summary"):
                lines.append("  Stage summary (agent description): " + (_text(job["result"]["summary"], 350) or ""))
        lines.extend(["", "Historical receipts omitted: " + str(history["jobs"]) + " jobs, " + str(history["failed_jobs"]) +
                      " failed/blocked jobs, " + str(history["prior_attempts"]) + " prior attempts. Full history remains in Details/events."])
        for action in links:
            lines.append("Linked " + action["kind"] + ": " + action.get("status", "unknown") + " | run " + str(action.get("run_id", "not started")))
        if publication.get("source_head"): lines.append("Original verified source included in publication: " + publication["source_head"])
    return "\n".join(lines)[:12000]
