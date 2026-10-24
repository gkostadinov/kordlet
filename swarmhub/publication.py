"""Owner-authorized, target-based integration followed by normal PR publication."""
import hashlib
import re
import time
from urllib.parse import quote

from .github_api import GitHubAPI, branch_name


def _existing(c, parent, target, head, request=None):
    kind = (request or {}).get("kind", "merge")
    task_digest = hashlib.sha256(request["text"].encode()).hexdigest() if request and kind == "task" else None
    return next((run for run in reversed(c.store.all("runs"))
                 if run.get("continuation", {}).get("source_run_id") == parent["id"]
                 and run["continuation"].get("source_head") == head
                 and run["continuation"].get("seed_mode") == "integration"
                 and run.get("target_branch") == target
                 and run["continuation"].get("action_kind", "merge") == kind
                 and (kind != "task" or run["continuation"].get("task_digest") == task_digest)
                 and run.get("status") not in {"failed", "blocked", "cancelled"}), None)


def merge_readiness(c, parent):
    from .followups import verified_source
    source = verified_source(c, parent)
    project = c.project(parent["project"])
    target = parent.get("target_branch") or project.get("default_target_branch")
    result = {"available": False, "source_head": source["head"], "target_branch": target}
    if (project.get("merge_enabled") is not True or project.get("merge_policy") not in {"pull_request", "protected_pr"}
            or project.get("merge_commands") != [["@adapter:github-merge"]]):
        return {**result, "reason": "Verified only; enable Merge into task branch in project settings to publish results"}
    if not target or branch_name(target) not in project.get("merge_branches", []):
        return {**result, "reason": "Choose an enrolled destination branch before merging"}
    if target not in project.get("source_sync", {}).get("branches", []):
        return {**result, "reason": "The destination branch is outside enrolled source synchronization"}
    publisher = project.get("merge_worker")
    worker = c.store.get("workers", publisher or "")
    from .management import publication_scope
    scope = publication_scope(worker or {}, project.get("github_repo"), project.get("merge_policy"))
    if (not worker or time.time() - worker.get("last_seen", 0) > 45
            or "github-pr-merge-v1" not in worker.get("capabilities", [])
            or not scope or target not in scope["branches"]
            or parent["project"] not in worker.get("projects", []) or not c._node_allows(publisher, parent["project"])):
        return {**result, "reason": "Waiting for the enrolled GitHub publication worker"}
    existing = _existing(c, parent, target, source["head"])
    return {**result, "available": True, **({"existing_run_id": existing["id"]} if existing else {})}


def prepare_merge_followup(c, parent, request, context):
    """Read remote metadata outside SQLite transactions; it grants no authority."""
    if context.get("merge") is not True:
        raise PermissionError("Merge authority is required")
    from .followups import verified_source
    readiness = merge_readiness(c, parent)
    if not readiness["available"]:
        raise ValueError(readiness["reason"])
    source = verified_source(c, parent, verify_bytes=True)
    target = readiness["target_branch"]
    existing = _existing(c, parent, target, source["head"], request)
    if existing:
        return {"parent_id": parent["id"], "source_head": source["head"], "target_branch": target,
                "existing_run_id": existing["id"], "observed_at": time.time()}
    branch = GitHubAPI(c.project(parent["project"]))._read("/branches/" + quote(target, safe=""))
    head = branch.get("commit", {}).get("sha") if isinstance(branch, dict) else None
    if not isinstance(head, str) or not re.fullmatch(r"[a-f0-9]{40}", head) or branch.get("name") != target:
        raise ValueError("The current destination revision could not be verified")
    return {"parent_id": parent["id"], "source_head": source["head"], "target_branch": target,
            "base_commit": head, "observed_at": time.time()}


def start_merge_followup(c, parent, request, context):
    """Create a new integration task; the original completion stays immutable."""
    from .followups import verified_source, create_child
    if context.get("merge") is not True:
        raise PermissionError("Merge authority is required")
    ready = merge_readiness(c, parent)
    if not ready["available"]:
        raise ValueError(ready["reason"])
    source = verified_source(c, parent, verify_bytes=True)
    prepared = context.get("_publication_preflight", {})
    if (prepared.get("parent_id") != parent["id"] or prepared.get("source_head") != source["head"]
            or prepared.get("target_branch") != ready["target_branch"]
            or not 0 <= time.time() - prepared.get("observed_at", 0) <= 60):
        raise ValueError("Merge preparation changed; prepare the exact source and destination again")
    existing = _existing(c, parent, ready["target_branch"], source["head"], request)
    if existing:
        return {"run_id": existing["id"], "card_id": existing["card_id"], "source_run_id": parent["id"],
                "source_head": source["head"], "target_branch": ready["target_branch"],
                "status": "completed" if existing["status"] == "completed" else "running"}
    project = c.project(parent["project"])
    harness = parent.get("brain_harness", project.get("planner_harness", "codex"))
    prompt = ("Integrate only the previously verified task's change into the current destination branch. "
        "The worker applies the exact prior base-to-verified-head delta onto the current target base before you start. "
        "Read repository instructions; resolve integration conflicts while preserving newer destination work. "
        "Do not merge old branch history, weaken tests, push, merge a PR or deploy. Trusted tests, independent review "
        "and the enrolled publisher follow automatically. Keep the scope to the original request.\nOriginal request:\n"
        + parent["idea"][:9000])
    if request["kind"] == "task":
        prompt += "\n\nAfter preserving the prior verified result, implement this NEW human follow-up within its project scope:\n" + request["text"][:12000]
    plan = {"summary": "Integrate verified results into " + ready["target_branch"], "tasks": [
        {"id": "integrate-results", "title": "Integrate the verified change into the task branch", "prompt": prompt,
         "harness": harness, "depends_on": []}]}
    child_request = ({**request, "text": "Merge verified results into " + ready["target_branch"] + ".\n\n" + parent["idea"][:9000]}
                     if request["kind"] == "merge" else request)
    result = create_child(c, parent, child_request, context, base_commit=prepared["base_commit"],
        source_context={"github_repo": project["github_repo"], "branch": ready["target_branch"]},
        source_head=source["head"], source_bundle=source["bundle"], seed_mode="integration", external_plan=plan,
        completion_action="merge", target_branch=ready["target_branch"])
    child = c.store.get("runs", result["run_id"])
    child["publication_requested"] = True
    child["publication_title"] = (request["text"] if request["kind"] == "task" else parent["idea"]).splitlines()[0][:180]
    child["continuation"]["action_kind"] = request["kind"]
    if request["kind"] == "task":
        child["continuation"]["task_digest"] = hashlib.sha256(request["text"].encode()).hexdigest()
    c.store.put("runs", child)
    return {**result, "status": "queued"}


def start_task_followup(c, parent, request, context):
    if request.get("kind") != "task":
        raise ValueError("A new task is required")
    return start_merge_followup(c, parent, request, context)
