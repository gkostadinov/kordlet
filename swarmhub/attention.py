"""What needs the owner, in plain words, with the exact actions that resolve it.

Cards and brainstorm drafts carry an `attention` object so every client shows the
fix next to the problem. Actions either name an API call (`method`, `path`,
`body`; clients add an `idempotency_key`) or a local `client` action.
"""
from __future__ import annotations

import re

STAGE = {"plan": "Planning", "implement": "Implementation", "test": "Tests", "review": "Review", "merge": "Merge",
         "deploy": "Deploy", "answer": "Answer", "brainstorm": "Planning round"}


def _first(text, limit=320):
    text = re.sub(r"\s+", " ", str(text or "")).strip()
    text = re.sub(r"^Reviewed (exact )?tested (head|snapshot) [0-9a-f]{7,64}\.\s*", "", text)
    return text if len(text) <= limit else text[:limit - 1].rstrip() + "…"


def explain(job, run=None) -> str:
    """Plain-language cause for a failed or blocked job."""
    result = (job or {}).get("result") or {}
    summary, failure = str(result.get("summary") or ""), (result.get("data") or {}).get("failure") or {}
    machine = (job or {}).get("machine") or (job or {}).get("worker_id") or "the worker"
    harness = {"codex": "Codex", "claude": "Claude"}.get((job or {}).get("harness"), "The agent")
    reason, category = failure.get("reason") or result.get("error") or "", failure.get("category") or ""
    if summary.startswith("Hub ") or reason == "authority_required" and "hub" in summary.lower():
        return (f"The worker on {machine} couldn't take its project lock on the shared agent hub. That happens when an earlier job "
                "on that machine was interrupted. Workers now release stale locks when they restart, so retrying is safe.")
    if category in {"authentication", "quota", "model"}:
        return f"{harness} on {machine} isn't available ({category}). Sign in or check the account on that machine, or retry so another machine takes it."
    if category in {"network", "runtime", "sandbox"}:
        return f"{harness} on {machine} stopped because of a {category} problem, not because of the code: {_first(summary, 200)}"
    if reason == "lease_expired" or "lease expired" in summary.lower():
        return f"The worker on {machine} stopped reporting while it ran this step (for example it restarted). Retrying runs it again in a fresh checkout."
    if (job or {}).get("stage") == "review":
        return "The independent review asked for changes: " + _first(summary)
    if (job or {}).get("stage") == "test":
        return "The trusted tests failed: " + _first(summary)
    if category == "dependency":
        return "Installing the project's dependencies failed on " + machine + ": " + _first(summary, 200)
    return _first(summary) or "This step did not finish."


def _recovery_text(run):
    recovery = run.get("recovery") or {}
    code = recovery.get("reason_code") or ""
    if code == "elapsed_budget_exhausted":
        return "Automatic recovery ran out of its time budget, so it stopped retrying."
    if code in {"cost_budget_exhausted", "infrastructure_budget_exhausted"}:
        return "Automatic recovery used up its retry budget, so it stopped."
    if code == "publication_reconciliation_required":
        return "A merge or deploy was attempted, so Kordlet won't retry automatically. Check GitHub or the environment first."
    return ""


def for_card(c, card, run) -> dict | None:
    """Attention for a board card; None when nothing needs the owner."""
    if card.get("deleted_at") or card.get("read_only"):
        return None
    card_path = "/api/v1/cards/" + card["id"]
    approvals = [a for a in (run or {}).get("approvals", []) if a.get("status") == "pending"]
    if approvals:
        approval = approvals[0]
        path = f"/api/v1/runs/{run['id']}/approvals/{approval['id']}"
        return {"level": "warning", "title": approval["environment"].title() + " deploy is waiting for you",
                "explanation": f"Staging is healthy. Approve to deploy `{str(approval.get('head'))[:12]}` to {approval['environment']}.",
                "actions": [{"id": "approve", "label": "Approve " + approval["environment"] + " deploy", "primary": True,
                             "method": "POST", "path": path, "body": {"decision": "approve"}},
                            {"id": "decline", "label": "Decline", "method": "POST", "path": path, "body": {"decision": "reject"}}]}
    if not run or run.get("status") not in {"blocked", "failed"}:
        if card.get("status") == "waiting_dependencies":
            return {"level": "info", "title": "Waiting for earlier tasks", "explanation": "This task starts when the tasks it depends on are done.",
                    "actions": [{"id": "edit", "label": "Edit task", "client": "edit-task"}]}
        return None
    jobs = c.store.all("jobs", run["id"])
    advice = c.retry_advice(run)
    failed = c.store.get("jobs", advice.get("job_id") or (run.get("recovery") or {}).get("job_id") or "") or next(
        (j for j in sorted(jobs, key=lambda j: j.get("completed_at") or "", reverse=True) if j.get("status") in {"failed", "blocked", "lost"}), None)
    stage = (failed or {}).get("stage") or card.get("lane")
    explanation = " ".join(x for x in (explain(failed, run) if failed else _first(run.get("summary")), _recovery_text(run)) if x)
    actions = []
    if advice.get("available"):
        actions.append({"id": "retry", "label": "Retry " + STAGE.get(advice.get("stage"), "stage").lower(), "primary": True,
                        "method": "POST", "path": f"/api/v1/runs/{run['id']}/retry", "body": {"job_id": advice["job_id"]}})
    if failed and failed.get("stage") in {"test", "review"} and failed.get("status") in {"failed", "blocked"} and failed.get("attempt", 0) >= 1 \
            and failed.get("cycle", 0) == run.get("cycle", 0) and not any(j["status"] in {"running", "queued"} and j["stage"] != "answer" for j in jobs):
        actions.append({"id": "repair", "label": "Fix the " + ("review findings" if failed["stage"] == "review" else "failing tests"),
                        "primary": not actions, "method": "POST", "path": f"/api/v1/runs/{run['id']}/repair", "body": {"job_id": failed["id"]},
                        "input": {"name": "instructions", "label": "Anything the agent should know? (optional)", "multiline": True}})
    if "plan" in (card.get("available_transitions") or []):
        actions.append({"id": "restart", "label": "Start over with a new plan", "primary": not actions, "method": "POST",
                        "path": card_path + "/move", "body": {"lane": "plan"},
                        "confirm": "Kordlet plans this task again from scratch. Earlier attempts stay in the history."})
    actions.append({"id": "open-agents", "label": "See what the agent did", "client": "open-agents"})
    actions.append({"id": "edit", "label": "Edit task", "client": "edit-task"})
    if not advice.get("available") and advice.get("reason") and not any(a["id"] in {"repair", "restart"} for a in actions):
        explanation += " Retry isn't available: " + advice["reason"].rstrip(".") + "."
    actions.append({"id": "delete", "label": "Delete task", "client": "delete-task", "danger": True})
    return {"level": "error", "title": STAGE.get(stage, "This task") + (" stopped" if run["status"] == "blocked" else " failed"),
            "explanation": explanation, "detail": _first(run.get("summary"), 2000), "job_id": (failed or {}).get("id"), "actions": actions}


def for_draft(manager, draft, public) -> dict | None:
    """Attention for a brainstorm draft, using its public projection."""
    if draft.get("deleted_at") or public.get("status") == "committed":
        return None
    path = "/api/v1/brainstorms/" + draft["id"]
    revision = public.get("revision")
    if public.get("status") == "blocked":
        job = manager.c.store.get("jobs", (public.get("retry") or {}).get("job_id") or "")
        actions = []
        if (public.get("retry") or {}).get("available"):
            actions.append({"id": "retry", "label": "Retry this round", "primary": True, "method": "POST", "path": path + "/retry", "body": {"revision": revision}})
        actions.append({"id": "reply", "label": "Send a new message", "client": "focus-composer", "primary": not actions})
        actions.append({"id": "delete", "label": "Delete brainstorm", "client": "delete-brainstorm", "danger": True})
        reason = (public.get("retry") or {}).get("reason")
        return {"level": "error", "title": "The last planning round failed",
                "explanation": (explain(job) if job else "The planning round did not finish.") + (" Retry isn't available: " + reason + "." if reason and not actions[0]["id"] == "retry" else ""),
                "actions": actions}
    unanswered = [q for q in public.get("questions", []) if q.get("required") and not (public.get("answers") or {}).get(q["id"])]
    active = (public.get("active_job") or {}).get("status") in {"queued", "running"}
    if active:
        return {"level": "info", "title": "The lead agent is working on this round", "explanation": "Its reply appears here when it finishes.", "actions": []}
    if unanswered:
        return {"level": "warning", "title": f"{len(unanswered)} question{'s' if len(unanswered) != 1 else ''} need{'s' if len(unanswered) == 1 else ''} your answer",
                "explanation": "Answer them to let the lead agent finish the plan.",
                "actions": [{"id": "answer", "label": f"Answer {len(unanswered)} question{'s' if len(unanswered) != 1 else ''}", "primary": True, "client": "scroll-questions"}]}
    tasks = len((public.get("plan") or {}).get("tasks", []))
    if public.get("can_commit"):
        return {"level": "info", "title": f"Plan ready: {tasks} task{'s' if tasks != 1 else ''}",
                "explanation": "Review or edit the plan, then add it to To do. Nothing runs before you do.",
                "actions": [{"id": "commit", "label": f"Add {tasks} task{'s' if tasks != 1 else ''} to To do", "primary": True, "method": "POST",
                             "path": path + "/commit", "body": {"revision": revision}},
                            {"id": "edit-plan", "label": "Edit plan", "client": "edit-plan"}]}
    if public.get("commit_blocked_reason"):
        return {"level": "info", "title": "Not ready to add yet", "explanation": public["commit_blocked_reason"] + ".",
                "actions": [{"id": "reply", "label": "Reply to the lead agent", "client": "focus-composer", "primary": True}]}
    return None
