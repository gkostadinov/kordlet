"""Bounded operational facts for read-only questions and concise status replies."""
from __future__ import annotations

from collections import Counter
import json
import re

from .adapters import redact


def _text(value, limit=240):
    if not isinstance(value, str):
        return None
    return re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]", "", redact(value))[:limit]


def _fields(value, fields, limit=240):
    if not isinstance(value, dict): return {}
    result = {}
    for key in fields:
        item = value.get(key)
        if isinstance(item, str): result[key] = _text(item, limit)
        elif isinstance(item, bool): result[key] = item
        elif isinstance(item, (int, float)): result[key] = item
    return result


def linked_actions(c, run):
    records = []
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
            record["source_context"] = _fields(child.get("source_context"), ("github_repo", "branch"))
            record.update(_fields(child, ("base_commit", "tested_commit", "verified_commit")))
            record["child_completion"] = _fields(child.get("completion"), ("action", "head", "target_branch", "merge_job_id", "deploy_job_id"))
            stages = [job for job in c.store.all("jobs", child["id"]) if job["stage"] != "answer"
                      and job.get("cycle", 0) == child.get("cycle", 0)]
            active = [job for job in stages if job["status"] in {"running", "queued"}]
            if active:
                record["current_stage"] = _fields(active[0], ("id", "stage", "status", "worker_id", "machine", "harness"))
        elif action.get("run_id"):
            continue
        records.append(record)
    return records


def run_facts(c, run):
    facts = _fields(run, ("id", "project", "status", "brain_harness", "base_commit", "tested_commit", "verified_commit",
                          "target_branch", "completion_action"))
    facts["source_context"] = _fields(run.get("source_context"), ("github_repo", "branch"))
    facts["completion"] = _fields(run.get("completion"), ("action", "head", "target_branch", "test_job_id", "review_job_id", "merge_job_id", "deploy_job_id"))
    if isinstance(run.get("completion", {}).get("health"), dict):
        facts["completion"]["health"] = _fields(run["completion"]["health"], ("ok", "revision", "status"))
    facts["publication"] = _fields(run.get("publication"), ("status", "target_branch", "source_head", "integrated_head", "run_id", "pr_url"))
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


def status_text(c, run, *, detailed=False):
    facts = run_facts(c, run)
    lines = []
    publication = facts["publication"]
    links = facts["linked_actions"]
    if publication.get("status") == "merged":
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
        if latest.get("reason"): lines.append("Action status: " + latest["reason"])
        lines.append("No confirmed merge receipt is recorded for this source yet.")
    elif facts["completion"].get("action") == "merge" or facts["completion"].get("action") == "deploy":
        lines.append("Original completion: " + facts["completion"]["action"] +
                     (" into " + facts["completion"]["target_branch"] if facts["completion"].get("target_branch") else ""))
    if facts["source_context"].get("branch"): lines.append("Source branch: " + facts["source_context"]["branch"])
    if facts.get("target_branch"): lines.append("Configured target branch: " + facts["target_branch"])
    if facts["completion"].get("action") == "verify":
        lines.append("Original task completion: verified; that historical receipt did not publish changes.")
    lines.extend(["Original workflow status: " + run["status"], "Original result: " + (facts.get("summary") or "No summary recorded.")])
    if detailed:
        jobs, history = current_jobs(c, run)
        lines.extend(["", "Current source cycle " + str(run.get("cycle", 0)) + " receipts:"])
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
