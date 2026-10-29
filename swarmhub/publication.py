"""Owner-authorized, target-based integration followed by normal PR publication."""
import hashlib
import json
import re
import time
from urllib.parse import quote

from .github_api import GitHubAPI, branch_name


def direct_push_allowed(project, target):
    """Owner rule (2026-10-29): only the default branch merges through a PR; other enrolled branches take the verified head directly."""
    default = project.get("default_branch")
    return (project.get("direct_push") is True and isinstance(default, str) and bool(default)
            and isinstance(target, str) and target != default and target in project.get("merge_branches", []))


def merge_proof_verified(project, proof):
    """GitHub confirmed this merge: a merged PR, or an enrolled direct fast-forward of a non-default branch."""
    if not isinstance(proof, dict) or proof.get("verified_via") != "github_api":
        return False
    if proof.get("method") == "direct_push":
        return (direct_push_allowed(project, proof.get("target_branch")) and "pr_number" not in proof
                and isinstance(proof.get("head"), str) and proof.get("merge_commit") == proof["head"])
    number = proof.get("pr_number")
    return (not isinstance(number, bool) and isinstance(number, int) and number > 0
            and proof.get("pr_url") == "https://github.com/" + str(project.get("github_repo", "")) + "/pull/" + str(number))


def reconcile(c, run_id, body):
    """Owner-only read-first recovery of one known PR, never general replay."""
    from .controller import Conflict, identifier
    identifier(run_id, "run id")
    if not isinstance(body, dict) or set(body) != {"job_id", "pr_number", "idempotency_key"}:
        raise ValueError("Publication reconciliation requires job_id, pr_number and idempotency_key")
    job_id = identifier(body.get("job_id"), "job id")
    number = body.get("pr_number")
    key = body.get("idempotency_key")
    if isinstance(number, bool) or not isinstance(number, int) or not 1 <= number <= 2**31 - 1:
        raise ValueError("A valid pull request number is required")
    if not isinstance(key, str) or not 1 <= len(key.strip()) <= 160 or any(ord(ch) < 32 for ch in key):
        raise ValueError("A bounded idempotency_key is required")
    receipt_key = "publication-reconcile:" + hashlib.sha256(key.encode()).hexdigest()
    digest = hashlib.sha256(json.dumps([run_id, job_id, number]).encode()).hexdigest()

    def checkpoint():
        prior = c.store.setting(receipt_key)
        if prior:
            if prior["digest"] != digest:
                raise Conflict("Reconciliation key was already used for another publication")
            return prior["response"], None
        run = c.store.get("runs", run_id)
        job = c.store.get("jobs", job_id)
        if not run or not job or job.get("run_id") != run_id:
            raise KeyError("Unknown run job")
        if (job.get("stage") != "merge" or job.get("status") not in {"failed", "lost", "blocked"}
                or run.get("status") not in {"failed", "blocked"}
                or job.get("cycle", 0) != run.get("cycle", 0)
                or any(item.get("status") in {"running", "queued"} for item in c.store.all("jobs", run_id))):
            raise Conflict("Only an inactive failed publication can be reconciled")
        workspace = c._workspace(job, run)
        project = c.project(run["project"])
        state = {"run_id": run_id, "job_id": job_id, "attempt": job.get("attempt"),
                 "cycle": run.get("cycle", 0), "result_hash": job.get("result_hash"),
                 "head": workspace.get("expected_commit"), "base": run.get("base_commit"),
                 "target": job.get("target_branch"), "repo": project.get("github_repo"),
                 "project": run["project"]}
        if not all(isinstance(state[field], str) and re.fullmatch(r"[a-f0-9]{40}", state[field]) for field in ("head", "base")):
            raise Conflict("Exact verified publication source is unavailable")
        return None, state

    with c.lock:
        response, expected = checkpoint()
        if response:
            return response
        project = dict(c.project(expected["project"]))
    # No HTTP call or credential access while holding the state/writer lock.
    observed_at = time.time()
    github = GitHubAPI(project)
    row = github._read("/pulls/" + str(number))
    canonical = "https://github.com/" + str(expected["repo"]) + "/pull/" + str(number)
    source = "codex/kordlet/" + run_id
    if (not isinstance(row, dict) or row.get("number") != number or row.get("html_url") != canonical
            or row.get("head", {}).get("sha") != expected["head"] or row.get("head", {}).get("ref") != source
            or row.get("head", {}).get("repo", {}).get("full_name", "").casefold() != str(expected["repo"]).casefold()
            or row.get("base", {}).get("ref") != expected["target"]
            or row.get("base", {}).get("repo", {}).get("full_name", "").casefold() != str(expected["repo"]).casefold()):
        raise Conflict("The known PR does not match this exact publication")
    merged = row.get("merged") is True
    if merged:
        if not re.fullmatch(r"[a-f0-9]{40}", str(row.get("merge_commit_sha", ""))):
            raise Conflict("Merged publication identity is unavailable")
    elif row.get("merged") is not False or row.get("state") != "open" or row.get("draft") is True:
        raise Conflict("Publication is not a known open or merged PR")
    else:
        target = github._read("/branches/" + quote(expected["target"], safe=""))
        if target.get("name") != expected["target"] or target.get("commit", {}).get("sha") != expected["base"]:
            raise Conflict("Destination changed; integrate and retest before publication")
    result = {"ok": False, "error": "publication_pending", "summary": "Owner reconciled the known PR; verifying its publication outcome",
              "data": {"git": {"base_commit": expected["base"], "head": expected["head"]},
                       "publication_pending": {"pending": True, "pr_number": number, "pr_url": canonical,
                           "head": expected["head"], "target_branch": expected["target"],
                           "phase": "reconciling", "reconciled_via": "github_api", "confirmed_merged": merged}}}
    with c.lock, c.store.transaction():
        response, current = checkpoint()
        if response:
            return response
        if current != expected or not 0 <= time.time() - observed_at <= 60:
            raise Conflict("Publication changed during reconciliation; inspect it again")
        run = c.store.get("runs", run_id)
        job = c.store.get("jobs", job_id)
        if not c._publication_wait(run, job, result, operator=True):
            raise Conflict("Publication cannot safely resume under current enrollment and checks")
        response = {"ok": True, "run_id": run_id, "job_id": job_id, "pr_number": number,
                    "status": "merging", "next_attempt": job["attempt"] + 1}
        c.store.set_setting(receipt_key, {"digest": digest, "response": response})
        c.store.event("publication.reconciled", {"job_id": job_id, "pr_number": number, "actor": "operator"}, run_id)
        return response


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


def merge_readiness(c, parent, *, allow_existing=False):
    from .followups import verified_source, merged_publication
    source = verified_source(c, parent)
    project = c.project(parent["project"])
    target = parent.get("target_branch") or project.get("default_target_branch")
    result = {"available": False, "source_head": source["head"], "target_branch": target}
    try:
        published = merged_publication(c, parent, source, target)
    except (ValueError, TypeError, KeyError, OSError):
        return {**result, "reason": "Recorded publication could not be verified; reconcile it before another merge"}
    if published and not allow_existing:
        return {**result, "reason": "This exact verified result is already merged into " + target,
                "already_merged": True, "publication": published}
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
    from .followups import verified_source, merged_publication
    readiness = merge_readiness(c, parent, allow_existing=request.get("kind") == "task")
    if not readiness["available"]:
        raise ValueError(readiness["reason"])
    source = verified_source(c, parent, verify_bytes=True)
    target = readiness["target_branch"]
    existing = _existing(c, parent, target, source["head"], request)
    if existing:
        return {"parent_id": parent["id"], "source_head": source["head"], "target_branch": target,
                "existing_run_id": existing["id"], "observed_at": time.time()}
    github = GitHubAPI(c.project(parent["project"]))
    branch = github._read("/branches/" + quote(target, safe=""))
    head = branch.get("commit", {}).get("sha") if isinstance(branch, dict) else None
    if not isinstance(head, str) or not re.fullmatch(r"[a-f0-9]{40}", head) or branch.get("name") != target:
        raise ValueError("The current destination revision could not be verified")
    published = merged_publication(c, parent, source, target)
    integrated = published["head"] if published else None
    already_present = False
    if isinstance(integrated, str) and re.fullmatch(r"[a-f0-9]{40}", integrated):
        comparison = github._read("/compare/" + integrated + "..." + head)
        already_present = (comparison.get("status") in {"ahead", "identical"}
                           and comparison.get("merge_base_commit", {}).get("sha") == integrated)
    return {"parent_id": parent["id"], "source_head": source["head"], "target_branch": target,
            "base_commit": head, "already_integrated": already_present, "observed_at": time.time()}


def start_merge_followup(c, parent, request, context):
    """Create a new integration task; the original completion stays immutable."""
    from .followups import verified_source, create_child
    if context.get("merge") is not True:
        raise PermissionError("Merge authority is required")
    ready = merge_readiness(c, parent, allow_existing=request.get("kind") == "task")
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
        completion_action="merge", target_branch=ready["target_branch"], source_base_commit=source["base_commit"])
    child = c.store.get("runs", result["run_id"])
    child["publication_requested"] = True
    child["publication_title"] = (request["text"] if request["kind"] == "task" else parent["idea"]).splitlines()[0][:180]
    child["continuation"]["action_kind"] = request["kind"]
    child["continuation"]["already_integrated"] = prepared.get("already_integrated") is True
    if request["kind"] == "task":
        child["continuation"]["task_digest"] = hashlib.sha256(request["text"].encode()).hexdigest()
    c.store.put("runs", child)
    return {**result, "status": "queued"}


def start_task_followup(c, parent, request, context):
    if request.get("kind") != "task":
        raise ValueError("A new task is required")
    return start_merge_followup(c, parent, request, context)
