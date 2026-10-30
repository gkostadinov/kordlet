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


_RESETS = re.compile(r"\bresets? (?:at |on )?([^.;·()\n]{1,40}?(?: ?\([^)\n]{1,40}\))?)(?=$|[.;·)\n]|\s+[A-Z])", re.I)
_LIMIT_WORDS = ("usage limit", "session limit", "weekly limit", "hit your limit", "rate limit", "quota")


def cause(job) -> dict:
    """What stopped one job: ``kind``, a short ``title`` and plain ``text``.

    Kind "findings" means the code needs changes; every other kind is about the
    machine, account or step, so retrying (or fixing that machine) is the answer.
    """
    result = (job or {}).get("result") or {}
    summary, failure = str(result.get("summary") or ""), (result.get("data") or {}).get("failure") or {}
    machine = (job or {}).get("machine") or (job or {}).get("worker_id") or "the worker"
    harness = {"codex": "Codex", "claude": "Claude"}.get((job or {}).get("harness"), "The agent")
    reason, category = failure.get("reason") or result.get("error") or "", failure.get("category") or ""
    message = str(failure.get("message") or "") + " " + summary
    low = message.lower()
    if reason == "disk_full" or "no space left on device" in low:
        return {"kind": "disk", "title": machine + " ran out of disk space",
                "text": f"{machine} ran out of disk space while preparing this step, so it never ran. Nothing is wrong with the code. "
                        "Free space on that machine, then retry; a retry can also go to another machine."}
    seconds = (result.get("data") or {}).get("duration_s")
    after = f" after {round(seconds)} s" if isinstance(seconds, (int, float)) and not isinstance(seconds, bool) else ""
    if result.get("error") == "output_limit":
        return {"kind": "output", "title": f"{harness} was cut off on {machine}",
                "text": f"The worker on {machine} stopped {harness}{after} because its session streamed more output than the worker allows. "
                        "Nothing is wrong with the code. Retrying runs the step again."}
    if result.get("error") == "timeout" and reason != "lease_expired":
        return {"kind": "timeout", "title": STAGE.get((job or {}).get("stage"), "The step") + " ran out of time",
                "text": f"{harness} on {machine} didn't finish within the step's time limit{after}. Retrying continues in a fresh session; "
                        "if it keeps running out of time, split the step into smaller ones."}
    if category == "quota" or category == "provider" and any(word in low for word in _LIMIT_WORDS):
        reset = _RESETS.search(str(failure.get("message") or "")) or _RESETS.search(summary)
        when = f" The limit resets {reset.group(1).strip()}." if reset else ""
        return {"kind": "quota", "title": harness + " hit its usage limit",
                "text": f"{harness} on {machine} hit its usage limit, so the step stopped. Nothing is wrong with the code.{when} "
                        "Retrying now hands it to another agent or machine where one is available."}
    if summary.startswith("Hub ") or reason == "authority_required" and "hub" in summary.lower():
        return {"kind": "hub", "title": "Project lock unavailable",
                "text": f"The worker on {machine} couldn't take its project lock on the shared agent hub. That happens when an earlier job "
                        "on that machine was interrupted. Workers now release stale locks when they restart, so retrying is safe."}
    if category in {"authentication", "model"}:
        return {"kind": category, "title": harness + " isn't available on " + machine,
                "text": f"{harness} on {machine} isn't available ({category}). Sign in or check the account on that machine, or retry so another machine takes it."}
    if category in {"network", "runtime", "sandbox"}:
        return {"kind": category, "title": f"{category.capitalize()} problem on {machine}",
                "text": f"{harness} on {machine} stopped because of a {category} problem, not because of the code: {_first(summary, 200)}"}
    if reason == "lease_expired" or "lease expired" in summary.lower():
        return {"kind": "lease", "title": machine + " stopped reporting",
                "text": f"The worker on {machine} stopped reporting while it ran this step (for example it restarted). Retrying runs it again in a fresh checkout."}
    if reason == "cancelled" or "interrupted: cancelled" in low:
        return {"kind": "cancelled", "title": "Step cancelled", "text": "This step was cancelled before it finished. Retrying runs it again."}
    if "no final result" in low:
        return {"kind": "agent", "title": harness + " stopped without finishing",
                "text": f"{harness} on {machine} ended without a final answer, for example because its session was cut off. Retrying runs the step again."}
    if category == "dependency":
        return {"kind": "dependency", "title": "Dependency install failed on " + machine,
                "text": "Installing the project's dependencies failed on " + machine + ": " + _first(summary, 200)}
    if category in {"configuration", "authority"} and (job or {}).get("stage") in {"review", "test"}:
        return {"kind": "other", "title": STAGE[job["stage"]] + " couldn't run", "text": _first(summary) or "This step did not finish."}
    if (job or {}).get("stage") == "merge" and (reason == "destination_changed" or "Destination changed; integrate and retest" in summary):
        target = (job or {}).get("target_branch") or "The destination branch"
        return {"kind": "destination", "title": target + " moved before the merge",
                "text": f"Tests and review passed, but {target} moved on after this change was tested, so nothing was merged. "
                        f"Bringing it up to date applies the change to the newer {target}, then tests and reviews it again before merging."}
    if (job or {}).get("stage") == "review" and (reason == "review_verdict_unreadable" or summary.startswith("Invalid worker evidence:")):
        return {"kind": "agent", "title": "Couldn't read the review's verdict",
                "text": f"{harness} on {machine} finished the review without an approve-or-change verdict Kordlet could read, "
                        "so its findings were not used. Nothing is wrong with the code. Retrying reviews it again."}
    if (job or {}).get("stage") == "review":
        return {"kind": "findings", "title": "Review asked for changes", "text": "The independent review asked for changes: " + _first(summary)}
    if (job or {}).get("stage") == "test":
        return {"kind": "findings", "title": "Tests failed", "text": "The trusted tests failed: " + _first(summary)}
    if reason == "invalid_plan":
        return {"kind": "plan", "title": "The plan wasn't usable", "text": "The planner's task list wasn't valid: " + (_first(summary, 200) or "no details.")}
    return {"kind": "other", "title": None, "text": _first(summary) or "This step did not finish."}


def explain(job, run=None) -> str:
    """Plain-language cause for a failed or blocked job."""
    return cause(job)["text"]


def _recovery_text(run):
    recovery = run.get("recovery") or {}
    code = recovery.get("reason_code") or ""
    if code == "elapsed_budget_exhausted":
        return "Automatic recovery ran out of its time budget, so it stopped retrying."
    if code == "cost_budget_exhausted":
        spent, limit = recovery.get("observed_cost_usd"), recovery.get("cost_limit_usd")
        amount = f"about ${spent:.2f} of its ${limit:g} cost limit" if isinstance(spent, (int, float)) and isinstance(limit, (int, float)) \
            else "its cost limit"
        return f"This task's agents have used {amount} (pay-per-use API charges), so automatic recovery stopped."
    if code == "infrastructure_budget_exhausted":
        return "Automatic recovery used up its retry budget, so it stopped."
    if code == "publication_reconciliation_required":
        return "A merge or deploy was attempted, so Kordlet won't retry automatically. Check GitHub or the environment first."
    if code == "recovery_configuration_or_checkpoint_invalid":
        detail = recovery.get("detail")
        return ("Automatic recovery couldn't check this step's saved progress" + (f" ({detail.rstrip('.')})" if detail else "")
                + ", so it stopped instead of retrying.")
    if code == "no_worker_or_failure_progress":
        return "Every machine that could take this step failed the same way, so automatic recovery stopped."
    if code in {"eligible_worker_unavailable", "eligible_worker_wait_budget_exhausted"}:
        return "No machine that can run this step was free, so automatic recovery stopped waiting."
    if code == "recovery_target_unavailable":
        return "Kordlet tried to hand the step to another machine, but none that can run it was free, so it paused the task."
    return ""


def _progress(run, jobs, stage, stopped):
    """Where the stage's steps stand, for the status line under the title."""
    same = [job for job in jobs if job.get("stage") == stage and job.get("cycle", 0) == run.get("cycle", 0)]
    ids = {job["id"] for job in stopped}
    return {"total": len(same), "stopped": sum(job["id"] in ids for job in same),
            "finished": sum(job.get("status") == "succeeded" for job in same),
            "running": sum(job.get("status") == "running" for job in same),
            "waiting": sum(job.get("status") in {"queued", "cancelled"} and not job.get("attempt") and job["id"] not in ids for job in same)}


def _plural(count, one, many):
    return f"{count} {one if count == 1 else many}"


def _detail(run, stopped):
    """Technical details: what each stopped step reported and what recovery decided."""
    lines = []
    for job in stopped:
        result = job.get("result") or {}
        what = result.get("error") or ((result.get("data") or {}).get("failure") or {}).get("reason") or job.get("status")
        where = ", ".join(str(x) for x in (job.get("machine") or job.get("worker_id"), job.get("harness"),
                                          "attempt " + str(job.get("attempt", 0))) if x)
        lines.append(f"{job.get('title') or STAGE.get(job.get('stage'), 'Step')}: {what} ({where})")
    recovery = run.get("recovery") or {}
    if recovery.get("reason_code"):
        lines.append("Recovery: " + recovery["reason_code"] + (" — " + recovery["summary"] if recovery.get("summary") else ""))
    elif run.get("summary"):
        lines.append(_first(run["summary"], 1000))
    return "\n".join(lines)


def _stopped(run, jobs, failed):
    """Every stopped step of the current cycle, the one retry advice names first."""
    cycle = run.get("cycle", 0)
    stopped = [job for job in jobs if job.get("status") in {"failed", "blocked", "lost"} and job.get("stage") != "answer"
               and job.get("cycle", 0) == cycle]
    stopped.sort(key=lambda job: (job["id"] != (failed or {}).get("id"), job.get("completed_at") or ""))
    return stopped or ([failed] if failed else [])


def _held_prerequisite(c, card):
    """The earlier task, direct or further up the chain, that is in Trash or restored paused, so nothing ever starts this one."""
    from .board import get_board
    board, seen, queue = get_board(c), {card["id"]}, list(card.get("depends_on_cards") or [])
    while queue:
        card_id = queue.pop(0)
        if card_id in seen:
            continue
        seen.add(card_id)
        try:
            prior = board._raw(card_id)
        except (KeyError, ValueError):
            continue
        if prior.get("deleted_at") or prior.get("restore_paused"):
            return prior
        if prior.get("lane") != "done":
            queue.extend(prior.get("depends_on_cards") or [])
    return None


def _waiting(c, card):
    held = _held_prerequisite(c, card)
    delete = {"id": "delete", "label": "Delete task", "client": "delete-task", "danger": True}
    if not held:
        return {"level": "info", "title": "Waiting for earlier tasks", "explanation": "This task starts when the tasks it depends on are done.",
                "actions": [{"id": "edit", "label": "Edit task", "client": "edit-task"}]}
    title, path = _first(held.get("title"), 120), "/api/v1/cards/" + held["id"]
    direct = held["id"] in (card.get("depends_on_cards") or [])
    builds = "This task builds on " if direct else "This task waits on a task that builds on "
    if held.get("deleted_at"):
        return {"level": "warning", "title": "An earlier task is in Trash",
                "explanation": builds + f"“{title}”, which is in Trash, so it can't start. Restore that task and restart it, or delete this one too.",
                "actions": [{"id": "restore-prerequisite", "label": "Restore the earlier task", "primary": True, "method": "POST",
                             "path": path + "/restore", "body": {}, "success": "Restored paused; restart it to continue"}, delete]}
    return {"level": "warning", "title": "An earlier task is paused",
            "explanation": builds + f"“{title}”, which came back from Trash paused, so it can't start. Restart that task to continue.",
            "actions": [{"id": "restart-prerequisite", "label": "Restart the earlier task", "primary": True, "method": "POST",
                         "path": path + "/move", "body": {"lane": "plan"}}, delete]}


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
    linked = (run or {}).get("ci_recovery") or {}
    if run and run.get("status") == "blocked" and linked.get("status") in {"queued", "running"}:
        # A linked task carries this one forward; nothing waits on the owner.
        updating = linked.get("reason_code") == "destination_update"
        return {"level": "info", "title": "Bringing the change up to date" if updating else "Repairing failed CI",
                "explanation": _first(linked.get("summary") or run.get("summary")),
                "actions": [{"id": "open-agents", "label": "See what the agent did", "client": "open-agents"}]}
    if (run and run.get("status") == "blocked" and linked.get("status") == "needs_owner" and linked.get("run_id") not in {None, run["id"]}
            and linked.get("reason_code") in {"destination_update_stopped", "ci_repair_stopped", "ci_existing_repair"}):
        # The linked task's own card shows its stop and the action that continues it: one problem, one entry under Needs you.
        updating = linked.get("reason_code") == "destination_update_stopped"
        return {"level": "info", "title": "The update task stopped" if updating else "The CI repair task stopped",
                "explanation": "A linked task carries this change forward; its own card says why it stopped and how to continue it. "
                               + _first(linked.get("summary")),
                "actions": [{"id": "open-agents", "label": "See what the agent did", "client": "open-agents"}]}
    if not run or run.get("status") not in {"blocked", "failed"}:
        if card.get("status") == "waiting_dependencies":
            return _waiting(c, card)
        return None
    jobs = c.store.all("jobs", run["id"])
    advice = c.retry_advice(run)
    failed = c.store.get("jobs", advice.get("job_id") or (run.get("recovery") or {}).get("job_id") or "") or next(
        (j for j in sorted(jobs, key=lambda j: j.get("completed_at") or "", reverse=True) if j.get("status") in {"failed", "blocked", "lost"}), None)
    stage = (failed or {}).get("stage") or card.get("lane")
    stopped = _stopped(run, jobs, failed)
    causes = [{**cause(job), "job_id": job["id"], "stage": job.get("stage"), "step": job.get("title") or STAGE.get(job.get("stage"), "Step"),
               "machine": job.get("machine") or job.get("worker_id")} for job in stopped]
    kinds = {item["kind"] for item in causes}
    shared = causes[0] if causes and len(kinds) == 1 and causes[0]["title"] else None
    progress = _progress(run, jobs, stage, stopped)
    if len(causes) > 1:
        finished = progress["finished"]
        explanation = (f"{len(causes)} of {progress['total']} {STAGE.get(stage, 'task').lower()} steps stopped. "
                       + (f"{finished} finished and {'is' if finished == 1 else 'are'} kept" if finished else "None finished yet") + ".")
    elif causes and progress["total"] > 1:
        explanation = f"“{_first(causes[0]['step'], 90)}” stopped. " + causes[0]["text"]
    else:
        explanation = causes[0]["text"] if causes else _first(run.get("summary"))
    # What happens to the rest of the stage, so a paused task with running steps reads as what it is.
    after = []
    if progress["running"]:
        after.append(_plural(progress["running"], "other step is still running and finishes on its own",
                             "other steps are still running and finish on their own"))
    if progress["waiting"]:
        after.append(_plural(progress["waiting"], "step hasn't", "steps haven't") + " started yet"
                     + (" and start when you retry" if advice.get("available") else ""))
    rest = "; ".join(after)
    from .ci_recovery import stopped_by_moved_destination
    merges = sorted((j for j in jobs if j["stage"] == "merge" and j.get("cycle", 0) == run.get("cycle", 0)), key=lambda j: j.get("created_at") or "")
    moved_job = merges[-1] if merges and stopped_by_moved_destination(run, merges[-1]) else None
    moved = moved_job is not None
    explanation = " ".join(x for x in (explanation, "" if moved else _recovery_text(run), (rest[:1].upper() + rest[1:] + ".") if rest else "") if x)
    actions = []
    if moved:
        actions.append({"id": "update-destination", "label": "Bring up to date and merge", "primary": True, "method": "POST",
                        "path": f"/api/v1/runs/{run['id']}/update-destination", "body": {"job_id": moved_job["id"]}})
    # Findings need a fix, not the same check again, so fixing them is the suggested step.
    repairable = bool(failed and failed.get("stage") in {"test", "review"} and failed.get("status") in {"failed", "blocked"}
                      and failed.get("attempt", 0) >= 1 and cause(failed)["kind"] == "findings" and failed.get("cycle", 0) == run.get("cycle", 0)
                      and not any(j["status"] in {"running", "queued"} and j["stage"] != "answer" for j in jobs))
    if repairable:
        actions.append({"id": "repair", "label": "Fix the " + ("review findings" if failed["stage"] == "review" else "failing tests"),
                        "primary": not actions, "method": "POST", "path": f"/api/v1/runs/{run['id']}/repair", "body": {"job_id": failed["id"]},
                        "input": {"name": "instructions", "label": "Anything the agent should know? (optional)", "multiline": True}})
    if advice.get("available"):
        count = len(advice.get("job_ids") or [advice["job_id"]])
        label = (f"Retry {count} stopped steps" if count > 1 else "Retry this step" if progress["total"] > 1
                 else "Retry " + STAGE.get(advice.get("stage"), "stage").lower())
        actions.append({"id": "retry", "label": label,
                        "primary": not repairable and not moved, "method": "POST", "path": f"/api/v1/runs/{run['id']}/retry", "body": {"job_id": advice["job_id"]}})
    if "disk" in kinds or kinds & {"authentication", "model", "runtime", "sandbox"}:
        actions.append({"id": "open-machines", "label": "Check machines", "client": "open-machines"})
    has_primary = any(a.get("primary") for a in actions)
    actions.append({"id": "open-agents", "label": "See what the agent did", "client": "open-agents", "primary": not has_primary})
    # Starting over discards finished steps, so it is never the suggested next step.
    if "plan" in (card.get("available_transitions") or []):
        actions.append({"id": "restart", "label": "Start over with a new plan", "method": "POST",
                        "path": card_path + "/move", "body": {"lane": "plan"},
                        "confirm": "Kordlet plans this task again from scratch, discarding the steps that already finished. Earlier attempts stay in the history."})
    actions.append({"id": "edit", "label": "Edit task", "client": "edit-task"})
    if not advice.get("available") and advice.get("reason") and not moved:
        reason = advice["reason"].rstrip(".")
        explanation += (" Retry becomes available when the running steps finish." if reason == "Wait for active jobs to finish"
                        else " Retry isn't available: " + reason + ".")
    actions.append({"id": "delete", "label": "Delete task", "client": "delete-task", "danger": True})
    title = (shared["title"] if shared else f"{len(causes)} steps stopped" if len(causes) > 1
             else f"1 of {progress['total']} steps stopped" if progress["total"] > 1
             else STAGE.get(stage, "This task") + (" stopped" if run["status"] == "blocked" else " failed"))
    attention = {"level": "error", "title": title, "explanation": explanation, "detail": _detail(run, stopped) or _first(run.get("summary"), 2000),
                 "job_id": (failed or {}).get("id"), "actions": actions}
    if progress["total"] > 1:
        attention["progress"] = {key: progress[key] for key in ("total", "stopped", "finished", "running", "waiting")}
    if len(causes) > 1:
        attention["causes"] = [{key: item[key] for key in ("job_id", "stage", "step", "machine", "title", "text")} for item in causes]
    return attention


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
