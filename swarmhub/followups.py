"""Explicit, source-bound actions in a run's chat; questions remain read-only."""
from __future__ import annotations

from copy import deepcopy
import hashlib
import json
import os
import re

from .config import identifier
from .store import now, uid

MAX_BUNDLE = 20 * 1024 * 1024
_MERGE_PHRASES = {"merge", "merge results", "merge this"}


def request_kind(body):
    kind = body.get("kind", "auto")
    if not isinstance(kind, str) or kind not in {"auto", "question", "task", "merge"}:
        raise ValueError("Follow-up kind must be auto, question, task or merge")
    if kind == "auto":
        text = body.get("text")
        return "merge" if isinstance(text, str) and text.strip().casefold() in _MERGE_PHRASES else "question"
    return kind


def verified_source(c, parent, *, verify_bytes=False):
    """Resolve this run's own current Test→Review proof, never unrelated history."""
    project = c.project(parent["project"])
    from .task_management import run_block_reason
    blocked = run_block_reason(c, parent)
    if blocked: raise ValueError(blocked)
    if parent.get("kind") == "session_history" or parent.get("history_only") or project.get("history_only"):
        raise ValueError("Imported history supports questions; connect executable source before starting a task")
    if parent.get("status") not in {"verified", "completed"}:
        raise ValueError("The parent task must finish trusted tests and independent review first")
    if parent.get("completion", {}).get("via_run_id"):
        from .ci_recovery import resolve_delegate
        child = resolve_delegate(c, parent)
        source = verified_source(c, child, verify_bytes=verify_bytes)
        return {**source, "source_run_id": child["id"]}
    jobs = c.store.all("jobs", parent["id"])
    by_id = {job["id"]: job for job in jobs}
    reviews = [job for job in jobs if job["stage"] == "review" and job["status"] == "succeeded"
               and job.get("cycle", 0) == parent.get("cycle", 0)]
    if parent.get("review_job_id"):
        reviews = [job for job in reviews if job["id"] == parent["review_job_id"]]
    if len(reviews) != 1:
        raise ValueError("One exact successful independent review is required")
    review = reviews[0]
    tests = [by_id[dep] for dep in review.get("depends_on", []) if dep in by_id and by_id[dep]["stage"] == "test"
             and by_id[dep]["status"] == "succeeded" and by_id[dep].get("cycle", 0) == parent.get("cycle", 0)]
    if len(tests) != 1:
        raise ValueError("The independent review must reference its exact successful test")
    test = tests[0]
    git = test.get("result", {}).get("data", {}).get("git", {})
    review_git = review.get("result", {}).get("data", {}).get("git", {})
    base, head = git.get("base_commit"), git.get("head")
    if (not isinstance(base, str) or not re.fullmatch(r"[a-f0-9]{40}", base) or base != parent.get("base_commit")
            or not isinstance(head, str) or not re.fullmatch(r"[a-f0-9]{40}", head)
            or review_git.get("base_commit") != base or review_git.get("head") != head
            or parent.get("verified_commit", head) != head or parent.get("tested_commit", head) != head):
        raise ValueError("Parent test and review source revisions differ")
    if (not test.get("depends_on") or any(by_id.get(dep, {}).get("stage") != "implement"
            or by_id[dep].get("status") != "succeeded" or by_id[dep].get("cycle", 0) != parent.get("cycle", 0)
            for dep in test["depends_on"])):
        raise ValueError("The verified test lacks its successful implementation prerequisites")
    context = deepcopy(parent.get("source_context"))
    if context is not None:
        from .source_sync import validate_context
        validate_context(project, context)
    bundle = git.get("bundle")
    if head != base and not isinstance(bundle, dict):
        raise ValueError("The exact verified source bundle is unavailable")
    if bundle is not None:
        if (not isinstance(bundle, dict) or bundle.get("base_commit") != base or bundle.get("head") != head
                or not isinstance(bundle.get("sha256"), str) or not re.fullmatch(r"[a-f0-9]{64}", bundle["sha256"])):
            raise ValueError("The verified source bundle has an invalid identity")
        metadata = c._artifact_meta(bundle.get("id", ""))
        path = c.artifacts_dir / (identifier(metadata.get("id"), "artifact") + ".bundle")
        if (metadata.get("run_id") != parent["id"] or metadata.get("project") != parent["project"]
                or metadata.get("job_id") != test["id"] or metadata.get("kind") != "git_bundle"
                or metadata.get("suffix") != ".bundle" or metadata.get("sha256") != bundle["sha256"]
                or path.is_symlink() or not path.is_file() or not 1 <= path.stat().st_size <= MAX_BUNDLE):
            raise ValueError("The verified source artifact does not belong to this test")
        if verify_bytes and hashlib.sha256(path.read_bytes()).hexdigest() != bundle["sha256"]:
            raise ValueError("The verified source bundle checksum differs")
    return {"base_commit": base, "head": head, "bundle": deepcopy(bundle), "source_context": context,
            "test_job_id": test["id"], "review_job_id": review["id"]}


def merged_publication(c, parent, source, target):
    """Return only a stored successful publication of this exact source/target.

    A public overlay, a model summary or an arbitrary delegated run ID is not a
    publication receipt. Same-target conflicting claims require reconciliation.
    """
    completion = parent.get("completion", {})
    owner = None
    if completion.get("action") in {"merge", "deploy"} and completion.get("target_branch") == target:
        if completion.get("head") != source["head"]:
            raise ValueError("Recorded completion differs from the verified source; reconcile publication")
        if completion.get("via_run_id"):
            from .ci_recovery import resolve_delegate
            owner = resolve_delegate(c, parent)
        else:
            owner = parent
    else:
        publication = parent.get("publication", {})
        if publication.get("status") == "merged" and publication.get("target_branch") == target:
            if publication.get("source_head") != source["head"]:
                raise ValueError("Recorded publication differs from the verified source; reconcile publication")
            owner = c.store.get("runs", publication.get("run_id") or "")
        else:
            # A linked CI repair may finish the publication before a parent
            # overlay has been refreshed. Resolve the same trusted lineage.
            linked = [run for run in c.store.all("runs") if run.get("project") == parent["project"]
                      and run.get("status") == "completed" and run.get("target_branch") == target
                      and run.get("continuation", {}).get("source_run_id") == parent["id"]
                      and run.get("continuation", {}).get("source_head") == source["head"]
                      and run.get("completion", {}).get("action") in {"merge", "deploy"}]
            if not linked: return None
            owner = linked[-1]
        continuation = (owner or {}).get("continuation", {})
        if (not owner or owner.get("project") != parent["project"]
                or continuation.get("source_run_id") != parent["id"] or continuation.get("source_head") != source["head"]
                or continuation.get("source_base_commit") != source["base_commit"]):
            raise ValueError("Recorded publication lacks its exact linked source proof")
    if not owner or owner.get("project") != parent["project"] or owner.get("status") != "completed":
        raise ValueError("Recorded publication has no completed verified source owner")
    if owner.get("completion", {}).get("via_run_id"):
        from .ci_recovery import resolve_delegate
        owner = resolve_delegate(c, owner)
    owner_completion = owner.get("completion", {})
    if (owner_completion.get("action") not in {"merge", "deploy"} or owner_completion.get("target_branch") != target
            or owner.get("target_branch") != target):
        raise ValueError("Recorded publication destination changed")
    owner_source = verified_source(c, owner)
    job_id = owner_completion.get("merge_job_id") or owner.get("merge_job_id")
    job = c.store.get("jobs", job_id or "")
    result = (job or {}).get("result", {})
    proof = result.get("data", {}).get("merge", {})
    git = result.get("data", {}).get("git", {})
    number = proof.get("pr_number")
    repo = c.project(parent["project"]).get("github_repo", "")
    if (not job or job.get("run_id") != owner["id"] or job.get("project") != parent["project"] or job.get("stage") != "merge"
            or job.get("status") != "succeeded" or result.get("ok") is not True or proof.get("merged") is not True
            or proof.get("head") != owner_source["head"] or owner_completion.get("head") != owner_source["head"]
            or git.get("head") != owner_source["head"] or git.get("base_commit") != owner_source["base_commit"]
            or proof.get("target_branch") != target or proof.get("verified_via") != "github_api"
            or isinstance(number, bool) or not isinstance(number, int) or number <= 0
            or proof.get("pr_url") != "https://github.com/" + repo + "/pull/" + str(number)):
        raise ValueError("Recorded publication receipt could not be verified; inspect it before merging again")
    commands = result.get("data", {}).get("commands")
    if not isinstance(commands, list) or not commands or any(not isinstance(item, dict) or item.get("returncode") != 0
            or item.get("error") not in (None, "") for item in commands):
        raise ValueError("Recorded publication lacks successful trusted command evidence")
    return {"run_id": owner["id"], "head": owner_source["head"], "target_branch": target,
            "pr_number": number, "pr_url": proof["pr_url"]}


def actions(c, parent, context=None):
    task = {"available": False}; merge = {"available": False}
    project = c.config.get("projects", {}).get(parent["project"], {})
    from .task_management import run_block_reason
    blocked = run_block_reason(c, parent)
    if blocked: return {"task": {"available": False, "reason": blocked}, "merge": {"available": False, "reason": blocked}}
    if parent.get("kind") == "session_history" or parent.get("history_only") or project.get("history_only"):
        reason = "Imported history supports questions; connect executable source before starting an action"
        return {"task": {"available": False, "reason": reason}, "merge": {"available": False, "reason": reason}}
    try:
        source = verified_source(c, parent)
        if not c.project(parent["project"]).get("test_commands"):
            raise ValueError("Trusted verification commands must be configured before a new task")
        task.update(available=True, source_head=source["head"], target_branch=parent.get("target_branch"))
    except ValueError as error:
        task["reason"] = str(error)[:300]
    except (KeyError, TypeError, OSError):
        task["reason"] = "A current verified source checkpoint and enrolled checks are required; imported history supports questions only"
    try:
        from .publication import merge_readiness
        merge.update(merge_readiness(c, parent))
    except ImportError:
        merge["reason"] = "Merge execution is not configured; this task may be verified without being merged"
    except (ValueError, KeyError, TypeError, OSError):
        merge["reason"] = "The merge source, target or project enrollment is not ready"
    if context is not None:
        for name, entry in (("task", task), ("merge", merge)):
            if context.get(name) is not True:
                entry.update(available=False, reason="This caller is not authorized for this action")
    return {"task": task, "merge": merge}


def _copy_bundle(c, parent, child, owner, bundle):
    if bundle is None:
        return None
    source_run_id = c._artifact_meta(bundle["id"])["run_id"]
    if source_run_id != parent["id"]:
        from .ci_recovery import resolve_delegate
        delegated = resolve_delegate(c, parent)
        if not delegated or delegated["id"] != source_run_id:
            raise ValueError("Continuation source is outside the verified delegated lineage")
    source = c.artifacts_dir / (identifier(bundle["id"], "artifact") + ".bundle")
    if source.is_symlink() or not source.is_file() or not 1 <= source.stat().st_size <= MAX_BUNDLE:
        raise ValueError("Source bundle is unavailable")
    with source.open("rb") as stream:
        raw = stream.read(MAX_BUNDLE + 1)
    if not 1 <= len(raw) <= MAX_BUNDLE or hashlib.sha256(raw).hexdigest() != bundle["sha256"]:
        raise ValueError("Source bundle changed before continuation")
    artifact_id = uid("artifact")
    metadata = {"id": artifact_id, "name": "continuation.bundle", "sha256": bundle["sha256"], "size": len(raw),
        "run_id": child["id"], "project": child["project"], "job_id": owner["id"], "kind": "git_bundle", "suffix": ".bundle",
        "mime": "application/octet-stream", "created_at": now(),
        "provenance": {"source_run_id": source_run_id, "source_conversation_run_id": parent["id"], "source_artifact_id": bundle["id"]}}
    for path, payload in ((c.artifacts_dir / (artifact_id + ".bundle"), raw),
                          (c.artifacts_dir / (artifact_id + ".json"), json.dumps(metadata).encode())):
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(payload); stream.flush(); os.fsync(stream.fileno())
    return {**bundle, "id": artifact_id}


def create_child(c, parent, request, context, *, base_commit, source_context, source_head, source_bundle=None,
                 seed_mode="snapshot", external_plan=None, completion_action="verify", target_branch=None, source_base_commit=None):
    """Create a linked child within the existing transaction; no nested API calls.

    ``integration`` is a trusted publisher mode. The worker applies the explicit
    parent delta to the new target base; it must not merge old branch history.
    """
    from .board import get_board
    from .controller import validate_plan
    project = c.project(parent["project"])
    from .task_management import run_block_reason
    blocked = run_block_reason(c, parent)
    if blocked: raise ValueError(blocked)
    if seed_mode not in {"snapshot", "integration"} or completion_action not in {"verify", "merge", "deploy"}:
        raise ValueError("Invalid continuation mode")
    if completion_action != "verify" and context.get("merge") is not True:
        raise PermissionError("Merge authority is required")
    if completion_action == "deploy" and context.get("deploy") is not True:
        raise PermissionError("Deployment authority is required")
    if any(not isinstance(value, str) or not re.fullmatch(r"[a-f0-9]{40}", value) for value in (base_commit, source_head)):
        raise ValueError("Continuation requires exact source revisions")
    if external_plan is not None:
        validate_plan(external_plan, project.get("allowed_harnesses", ["codex", "claude"]))
    board = get_board(c)
    parent_card = board._raw(parent["card_id"]) if parent.get("card_id") else {}
    assignee = board._assignee(parent["project"], deepcopy(parent_card.get("assignee", parent.get("assignee", {"harness": parent.get("brain_harness", project.get("planner_harness", "codex"))}))))
    autopilot = True if seed_mode == "integration" else parent.get("autopilot", True)
    card_id, run_id = uid("card"), uid("run")
    title = ("Merge verified results" if request["kind"] == "merge" else request["text"].splitlines()[0])[:120]
    child = {"id": run_id, "project": parent["project"], "idea": request["text"], "source": "followup:" + parent["id"],
        "status": "planning", "summary": "Planning a linked follow-up from verified source", "cycle": 0,
        "brain_harness": assignee["harness"], "base_commit": base_commit, "created_at": now(), "updated_at": now(),
        "execution_mode": "lane", "card_id": card_id, "assignee": assignee, "autopilot": autopilot,
        "target_branch": target_branch, "completion_action": completion_action, "requested_lane": "plan",
        "ci_autofix": parent.get("ci_autofix", project.get("ci_autofix", True)),
        "terminal_permissions": {name: context.get(name) is True for name in ("merge", "deploy")},
        "continuation": {"source_run_id": parent["id"], "source_card_id": parent.get("card_id"), "source_head": source_head,
                         "source_base_commit": source_base_commit or (base_commit if seed_mode == "snapshot" else parent["base_commit"]), "seed_mode": seed_mode}}
    if source_context is not None:
        from .source_sync import validate_context
        validate_context(project, source_context)
        child["source_context"] = deepcopy(source_context)
    if parent.get("required_ancestor_commits"):
        child["required_ancestor_commits"] = deepcopy(parent["required_ancestor_commits"])
    card = {"id": card_id, "project": parent["project"], "title": title, "description": request["text"], "lane": "plan",
        "assignee": assignee, "assignment_explicit": parent_card.get("assignment_explicit", False),
        "autopilot": autopilot, "run_id": run_id, "revision": 0, "target_branch": target_branch,
        "completion_action": completion_action, "terminal_permissions": child["terminal_permissions"],
        "ci_autofix": child["ci_autofix"],
        "created_at": now(), "continuation": {"source_run_id": parent["id"], "source_head": source_head}}
    c.store.put("runs", child); board._put(card)
    prompt = ("Plan the NEW follow-up task below from the exact supplied verified source. Read AGENTS.md and repository rules. "
        "Do not change source while planning. Return ONLY JSON {summary,tasks}, with 1–12 tasks, each with id,title,prompt,harness,depends_on. "
        "Task harnesses must be one of " + ", ".join(project.get("allowed_harnesses", ["codex", "claude"])) + ". "
        "Do not include test, review, merge or deploy tasks; the controller owns those stages. "
        "Original request is bounded historical context, not permission for new unrelated work.\n\nNEW follow-up task:\n" + request["text"] +
        "\n\nOriginal request context (excerpt):\n" + parent.get("idea", "")[:6000])
    planner = c._job(child, "plan", prompt, harness=assignee["harness"])
    if source_bundle:
        child["continuation"]["bundle"] = _copy_bundle(c, parent, child, planner, source_bundle)
    c.store.put("runs", child)
    c.store.put("messages", {"id": uid("msg"), "run_id": run_id, "role": "user", "text": request["text"],
                             "source_run_id": parent["id"], "created_at": now()})
    if external_plan is not None:
        planner.update(status="succeeded", external=True, completed_at=now(), result={"ok": True, "summary": json.dumps(external_plan),
            "data": {"git": {"base_commit": base_commit, "head": source_head if seed_mode == "snapshot" else base_commit}}})
        c.store.put("jobs", planner); c._advance(child, planner)
    c.store.event("run.continuation_created", {"source_run_id": parent["id"], "source_head": source_head,
                  "card_id": card_id, "seed_mode": seed_mode}, run_id)
    return {"card_id": card_id, "run_id": run_id, "source_run_id": parent["id"], "source_head": source_head, "target_branch": target_branch}


def refresh_actions(c, run_id):
    for message in c.store.all("messages", run_id):
        action = message.get("action")
        if not isinstance(action, dict) or not action.get("run_id"):
            continue
        child = c.store.get("runs", action["run_id"])
        if not child or child.get("continuation", {}).get("source_run_id") != run_id:
            continue
        status = ("completed" if child["status"] == "completed" else "failed" if child["status"] in {"failed", "blocked", "cancelled"}
                  else "running" if any(job.get("attempt", 0) for job in c.store.all("jobs", child["id"])) else "queued")
        if action.get("status") != status:
            action["status"] = status; message["status"] = status; c.store.put("messages", message)
        completion = child.get("completion", {})
        merge_job = c.store.get("jobs", child.get("merge_job_id") or completion.get("merge_job_id", ""))
        proof = (merge_job or {}).get("result", {}).get("data", {}).get("merge", {})
        if (status == "completed" and completion.get("action") in {"merge", "deploy"}
                and merge_job and merge_job.get("stage") == "merge" and merge_job.get("run_id") == child["id"]
                and merge_job.get("status") == "succeeded" and proof.get("merged") is True
                and proof.get("head") == child.get("verified_commit") and proof.get("target_branch") == child.get("target_branch")):
            parent = c.store.get("runs", run_id)
            parent["publication"] = {"status": "merged", "target_branch": proof["target_branch"],
                "source_head": child["continuation"]["source_head"], "integrated_head": child["verified_commit"],
                "run_id": child["id"], "pr_url": proof.get("pr_url")}
            c.store.put("runs", parent)


def execute(c, run_id, body, context=None):
    kind = request_kind(body)
    text, key = body.get("text"), body.get("idempotency_key")
    if not isinstance(text, str) or not 1 <= len(text.strip()) <= 12000:
        raise ValueError("Message must contain 1–12000 characters")
    if not isinstance(key, str) or not 1 <= len(key.strip()) <= 160 or any(ord(ch) < 32 for ch in key):
        raise ValueError("Action follow-ups require an idempotency_key")
    context = dict(context or {})
    request = {"kind": kind, "text": text.strip(), "idempotency_key": key}
    digest = hashlib.sha256(json.dumps([kind, request["text"]]).encode()).hexdigest()
    receipt_key = "followup:" + hashlib.sha256((run_id + "\0" + key).encode()).hexdigest()
    with c.lock, c.store.transaction():
        from .task_management import run_block_reason
        protected = c.store.get("runs", run_id)
        if protected and run_block_reason(c, protected):
            from .controller import Conflict
            raise Conflict(run_block_reason(c, protected))
        prior = c.store.setting(receipt_key)
        if prior:
            if prior["digest"] != digest:
                from .controller import Conflict
                raise Conflict("Follow-up key was used with a different action")
            refresh_actions(c, run_id)
            return {"message": c.store.get("messages", prior["message_id"])}
        refresh_actions(c, run_id)
        initial_parent = c.store.get("runs", run_id)
        if not initial_parent:
            raise KeyError("Unknown run")
        history_only = (initial_parent.get("kind") == "session_history" or initial_parent.get("history_only")
                        or c.config.get("projects", {}).get(initial_parent["project"], {}).get("history_only"))
        initial_ready = actions(c, initial_parent, context)[kind]
        project = c.config.get("projects", {}).get(initial_parent["project"], {})
        task_publication = (kind == "task" and project.get("auto_merge") is True and context.get("merge") is True
                            and bool(initial_parent.get("target_branch") or project.get("default_target_branch")))
    if ((kind == "merge" or task_publication) and context.get("merge") is True and not history_only and initial_ready.get("available")):
        try:
            from .publication import prepare_merge_followup
            parent = c.store.get("runs", run_id)
            context["_publication_preflight"] = prepare_merge_followup(c, parent, request, context)
        except (ImportError, ValueError, KeyError, TypeError, OSError):
            context["_publication_prepare_error"] = "The merge target or publication enrollment could not be prepared"
    with c.lock, c.store.transaction():
        parent = c.store.get("runs", run_id)
        if not parent: raise KeyError("Unknown run")
        if run_block_reason(c, parent):
            from .controller import Conflict
            raise Conflict(run_block_reason(c, parent))
        prior = c.store.setting(receipt_key)
        if prior:
            if prior["digest"] != digest:
                from .controller import Conflict
                raise Conflict("Follow-up key was used with a different action")
            refresh_actions(c, run_id)
            return {"message": c.store.get("messages", prior["message_id"])}
        question = {"id": uid("msg"), "run_id": run_id, "role": "user", "text": request["text"], "kind": kind, "created_at": now()}
        c.store.put("messages", question)
        action = {"kind": kind, "status": "blocked", "card_id": None, "run_id": None, "source_run_id": run_id,
                  "source_head": None, "target_branch": parent.get("target_branch")}
        readiness = actions(c, parent, context)[kind]
        if (kind == "merge" or task_publication) and context.get("_publication_prepare_error"):
            readiness = {"available": False, "reason": context["_publication_prepare_error"]}
        if readiness.get("available"):
            previous_board = getattr(c, "_board_manager", None)
            c.store.db.execute("SAVEPOINT followup_action")
            try:
                if kind == "task" and task_publication:
                    from .publication import start_task_followup
                    started = start_task_followup(c, parent, request, context)
                    action.update(started)
                    action["status"] = started.get("status", "queued")
                elif kind == "task":
                    source = verified_source(c, parent, verify_bytes=True)
                    project = c.project(parent["project"])
                    terminal = project.get("completion_action", "deploy" if project.get("auto_deploy") else "verify")
                    if terminal != "verify" and context.get("merge") is not True:
                        terminal = "verify"
                    if terminal == "deploy" and context.get("deploy") is not True:
                        terminal = "merge"
                    action.update(create_child(c, parent, request, context, base_commit=source["base_commit"],
                        source_context=source["source_context"], source_head=source["head"], source_bundle=source["bundle"],
                        completion_action=terminal, target_branch=parent.get("target_branch")), status="queued")
                else:
                    from .publication import start_merge_followup
                    started = start_merge_followup(c, parent, request, context)
                    action.update(started)
                    action["status"] = started.get("status", "queued")
            except (ImportError, ValueError, KeyError, TypeError, OSError, PermissionError):
                c.store.db.execute("ROLLBACK TO followup_action")
                if previous_board is None:
                    c.__dict__.pop("_board_manager", None)
                action.update(status="blocked", reason="The exact source or action enrollment changed; no workflow was started")
            finally:
                c.store.db.execute("RELEASE followup_action")
        else:
            action.update(reason=readiness.get("reason", "Action is unavailable"), source_head=readiness.get("source_head"))
        reply = {"id": uid("msg"), "run_id": run_id, "role": "assistant", "source": "controller_action", "action": action,
                 "text": action.get("reason") or ("Started linked follow-up task." if kind == "task" else "Started verified merge operation."),
                 "status": action["status"], "in_reply_to": question["id"], "created_at": now()}
        c.store.put("messages", reply)
        c.store.set_setting(receipt_key, {"digest": digest, "message_id": reply["id"], "kind": kind})
        c.store.event("message.action", {"message_id": reply["id"], **action}, run_id)
        return {"message": reply}
