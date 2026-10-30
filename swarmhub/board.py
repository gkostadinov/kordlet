"""Persistent Kanban cards backed by explicit, evidence-bound workflow lanes."""
from __future__ import annotations
import json
import time
import hashlib
import re
from datetime import datetime, timezone

from .config import identifier
from .github_api import GitHubAPI, branch_name
from .store import now, uid

LANES = ["backlog", "plan", "implement", "test", "review", "done"]
COMPLETION_ACTIONS = {"verify": 0, "merge": 1, "deploy": 2}


def completion_action(project):
    """Trusted project policy only; a card request cannot escalate publication."""
    action = project.get("completion_action", "deploy" if project.get("auto_deploy") else "merge")
    if action not in COMPLETION_ACTIONS:
        raise ValueError("completion_action must be verify, merge or deploy")
    return action


def get_board(controller):
    existing = getattr(controller, "_board_manager", None)
    return existing if existing else BoardManager(controller)


class BoardManager:
    def __init__(self, controller):
        self.c = controller
        self._branches = {}
        self._auto_checked = {}
        with self.c.store.lock:
            self.c.store.db.execute("CREATE TABLE IF NOT EXISTS board_cards(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL)")
            self.c.store.db.execute("CREATE TABLE IF NOT EXISTS board_submissions(id TEXT PRIMARY KEY,card_id TEXT NOT NULL,digest TEXT NOT NULL)")
            self.c.store.db.execute("CREATE INDEX IF NOT EXISTS board_run_events ON events(run_id,kind,id)")
        controller._board_manager = self

    def _raw(self, card_id):
        identifier(card_id, "card id")
        row = self.c.store.db.execute("SELECT data FROM board_cards WHERE id=?", (card_id,)).fetchone()
        if not row:
            raise KeyError("Unknown card")
        from .task_management import apply_lifecycle
        return apply_lifecycle(self.c, json.loads(row[0]))

    def _put(self, card):
        from .task_management import apply_lifecycle
        card = apply_lifecycle(self.c, card)
        card["updated_at"] = now()
        self.c.store.db.execute("INSERT INTO board_cards VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
                               (card["id"], card["project"], json.dumps(card, allow_nan=False)))

    def _dependency_reason(self, card):
        dependencies = card.get("depends_on_cards", [])
        if not dependencies:
            return None
        if not isinstance(dependencies, list) or len(dependencies) > 12 or len(set(dependencies)) != len(dependencies):
            return "Card dependencies require source reconciliation"
        proofs = []
        for card_id in dependencies:
            try: prior = self._raw(card_id)
            except (ValueError, KeyError): return "A prerequisite card is unavailable"
            if prior.get("deleted_at"):
                return "Prerequisite card is in Trash: " + prior["title"][:180]
            if prior.get("restore_paused"):
                return "Prerequisite card was restored paused; explicitly restart it first: " + prior["title"][:180]
            if (prior["project"] != card["project"] or prior.get("origin", {}).get("draft_id") != card.get("origin", {}).get("draft_id")
                    or prior.get("managed_externally") or prior["id"] == card["id"]):
                return "Prerequisite scope requires owner reconciliation"
            run = self.c.store.get("runs", prior.get("run_id") or "")
            if prior.get("lane") != "done" or not prior.get("completion") or not run or run.get("status") != "completed":
                return "Waiting for prerequisite card to finish: " + prior["title"][:180]
            if card.get("completion_action") in {"merge", "deploy"}:
                if prior["completion"].get("action") not in {"merge", "deploy"} or prior.get("target_branch") != card.get("target_branch"):
                    return "Publishing dependent work requires every prerequisite to be merged into the same target branch"
            try:
                from .followups import verified_source
                source = verified_source(self.c, run)
                proofs.append(source)
                if card.get("completion_action") in {"merge", "deploy"}:
                    merge_job = self.c.store.get("jobs", run.get("merge_job_id") or run.get("completion", {}).get("merge_job_id") or "")
                    receipt = (merge_job or {}).get("result", {}).get("data", {}).get("merge", {})
                    if (not merge_job or merge_job.get("run_id") != source.get("source_run_id", run["id"]) or merge_job.get("status") != "succeeded"
                            or receipt.get("merged") is not True or receipt.get("head") != source["head"]
                            or receipt.get("target_branch") != card.get("target_branch") or receipt.get("verified_via") != "github_api"
                            or not re.fullmatch(r"[a-f0-9]{40}", str(receipt.get("merge_commit", "")))):
                        return "Prerequisite merge lacks exact GitHub commit proof; reconcile source first"
            except (ValueError, KeyError, TypeError, OSError):
                return "Prerequisite source proof is missing; reconcile its exact test and review checkpoint"
        if card.get("completion_action") == "verify" and (len({proof["base_commit"] for proof in proofs}) != 1
                or len({json.dumps(proof["source_context"], sort_keys=True) for proof in proofs}) != 1):
            return "Verified prerequisites have different bases or branches; integrate their sources before continuing"
        return None

    def _commit_brainstorm(self, draft, context):
        """Caller holds the owner commit transaction; no card starts here."""
        from .brainstorm import validate_plan
        plan = validate_plan(draft["plan"], draft["brain_harness"])
        p = self.c.project(draft["project"])
        if p.get("history_only") and draft["autopilot"]:
            raise ValueError("Connect source and checks before automatic work")
        action = completion_action(p)
        if action == "deploy" and context.get("deploy") is not True:
            action = "merge" if context.get("merge") is True else "verify"
        if action == "merge" and context.get("merge") is not True:
            action = "verify"
        target = draft.get("target_branch") or (p.get("default_target_branch", p.get("default_branch")) if p.get("merge_enabled") else None)
        if target: target = branch_name(target)
        ids = {task["id"]: uid("card") for task in plan["tasks"]}
        cards = []
        for task in plan["tasks"]:
            description = task["prompt"]
            if task["acceptance_criteria"]:
                description += "\n\nAcceptance criteria:\n" + "\n".join("- " + item for item in task["acceptance_criteria"])
            card = {"id": ids[task["id"]], "project": draft["project"], "title": task["title"], "description": description,
                "lane": "backlog", "assignee": self._assignee(draft["project"], {"harness": draft["brain_harness"]}),
                "assignment_explicit": False, "target_branch": target, "completion_action": action,
                "autopilot": draft["autopilot"], "ci_autofix": draft.get("ci_autofix", p.get("ci_autofix", True)), "run_id": None, "revision": 0, "created_at": now(), "updated_at": now(),
                "created_by": str(context.get("actor", "owner"))[:120],
                "terminal_permissions": {"merge": context.get("merge") is True, "deploy": context.get("deploy") is True},
                "origin": {"source": "brainstorm", "draft_id": draft["id"], "task_id": task["id"], "revision": draft["revision"]},
                "approved_plan_task": dict(task), "depends_on_cards": [ids[dep] for dep in task["depends_on"]]}
            self._put(card); cards.append(card)
            self.c.store.event("card.created", {"card_id": card["id"], "project": card["project"], "brainstorm_id": draft["id"]})
        return cards

    def _prepare_dependencies(self, card, run, planner):
        if not card.get("depends_on_cards"):
            return
        reason = self._dependency_reason(card)
        if reason: raise ValueError(reason)
        from .followups import verified_source, _copy_bundle
        sources = []
        for card_id in card["depends_on_cards"]:
            prior_card = self._raw(card_id)
            prior = self.c.store.get("runs", prior_card["run_id"])
            source = verified_source(self.c, prior, verify_bytes=True)
            sources.append((prior, source))
        if card["completion_action"] in {"merge", "deploy"}:
            from .source_sync import select_source
            context = select_source(self.c.project(run["project"]), run)
            if not context or context["branch"] != card.get("target_branch"):
                raise ValueError("Publishing dependent work requires enrolled target-branch synchronization")
            ancestors = []
            for prior, source in sources:
                merge = self.c.store.get("jobs", prior.get("merge_job_id") or prior.get("completion", {}).get("merge_job_id") or "")
                proof = (merge or {}).get("result", {}).get("data", {}).get("merge", {})
                commit = proof.get("merge_commit")
                if (not merge or merge.get("run_id") != source.get("source_run_id", prior["id"]) or merge.get("status") != "succeeded"
                        or proof.get("merged") is not True or proof.get("head") != source["head"]
                        or proof.get("target_branch") != card["target_branch"] or proof.get("verified_via") != "github_api"
                        or not isinstance(commit, str) or not re.fullmatch(r"[a-f0-9]{40}", commit)):
                    raise ValueError("Prerequisite merge lacks its exact GitHub commit proof; reconcile source first")
                ancestors.append(commit)
            run["required_ancestor_commits"] = list(dict.fromkeys(ancestors))
        else:
            bases = {source["base_commit"] for _, source in sources}
            contexts = {json.dumps(source["source_context"], sort_keys=True) for _, source in sources}
            if len(bases) != 1 or len(contexts) != 1:
                raise ValueError("Verified prerequisites have different bases or branches; integrate their sources before continuing")
            context = sources[0][1]["source_context"]
            if context is not None:
                if run.get("source_context") != context:
                    raise ValueError("Verified prerequisite branch differs from the dependent card source")
                run["source_context"] = context
            elif run.get("source_context") is not None:
                raise ValueError("Verified prerequisite source enrollment differs")
            run["base_commit"] = next(iter(bases))
            bundles = [_copy_bundle(self.c, prior, run, planner, source["bundle"]) for prior, source in sources if source["bundle"]]
            run["prerequisite_seed"] = {"bundles": bundles, "heads": list(dict.fromkeys(source["head"] for _, source in sources)),
                                        "card_ids": list(card["depends_on_cards"])}
        self.c.store.put("runs", run)
        if card.pop("dependency_preflight_error", None): self._put(card)

    def _verified_reason(self, run):
        if not run or run.get("status") != "verified" or not run.get("verified_commit"):
            return "Trusted tests and independent review must verify the exact source first"
        test = self.c.store.get("jobs", run.get("tested_job_id", ""))
        review = self.c.store.get("jobs", run.get("review_job_id", ""))
        if (not test or not review or test["status"] != "succeeded" or review["status"] != "succeeded"
                or test["run_id"] != run["id"] or review["run_id"] != run["id"]
                or test.get("result", {}).get("data", {}).get("git", {}).get("head") != run["verified_commit"]
                or review.get("result", {}).get("data", {}).get("git", {}).get("head") != run["verified_commit"]):
            return "Exact test and review receipts are missing for this source"
        return None

    def _policy_reason(self, card):
        # Legacy cards retain their original merge-only meaning. New configuration
        # may restrict a card, but can never silently increase its terminal action.
        action = card.get("completion_action", "merge")
        current = completion_action(self.c.project(card["project"]))
        if COMPLETION_ACTIONS[action] > COMPLETION_ACTIONS[current]:
            return "Project completion policy now restricts this card; create a new task under the current policy"
        return None

    def _merge_reason(self, card, run):
        project = self.c.project(card["project"])
        if project.get("merge_policy") == "never":
            return "This project's isolation policy forbids merging"
        if card.get("terminal_permissions", {}).get("merge", True) is not True:
            return "This card was not authorized for merging"
        if not project.get("merge_enabled") or not project.get("merge_commands"):
            return "Merge execution is not enrolled for this project"
        if not card.get("target_branch"):
            return "A real target branch is not configured yet"
        reason = self._verified_reason(run)
        if reason:
            return reason
        if card["target_branch"] not in project.get("merge_branches", []):
            return "Target branch is outside the project's enrolled merge branches"
        return None

    def _deploy_reason(self, card):
        project = self.c.project(card["project"])
        if card.get("terminal_permissions", {}).get("deploy", True) is not True:
            return "This card was not authorized for deployment"
        if (not project.get("auto_deploy") or not project.get("deploy_commands")
                or not project.get("health_url") or not project.get("health_commit_field")):
            return "Deployment requires enrolled commands and a revision-bound health check"
        return self._policy_reason(card)

    def _completion_reason(self, card, run):
        reason = self._policy_reason(card) or self._verified_reason(run)
        if reason:
            return reason
        action = card.get("completion_action", "merge")
        if action == "verify":
            return None
        reason = self._merge_reason(card, run)
        if reason:
            return reason
        return self._deploy_reason(card) if action == "deploy" else None

    def _complete(self, run, card, summary, evidence):
        run["completion"] = evidence
        self.c._finish_run(run, "completed", summary)
        card.update(lane="done", completion=evidence, requested_lane=None)
        self._put(card)
        self.c.store.event("card.completed", {"card_id": card["id"], **evidence}, run["id"])
        from .environments import after_completion
        after_completion(self.c, run)

    def _verify(self, run, card):
        reason = self._completion_reason(card, run)
        if reason:
            raise ValueError(reason)
        self._complete(run, card, "Exact source passed trusted tests and independent review. Verification-only task; no merge or deployment was requested.",
                       {"action": "verify", "head": run["verified_commit"], "test_job_id": run["tested_job_id"],
                        "review_job_id": run["review_job_id"], "completed_at": now()})

    def _deploy(self, run, card, merge_job):
        reason = self._deploy_reason(card)
        if reason:
            self.c._finish_run(run, "blocked", "Source merged, but deployment cannot proceed: " + reason)
            return
        job = self.c._job(run, "deploy", "Deploy the exact tested, reviewed and merged source using only enrolled commands, then verify the deployed revision and health.",
                          depends_on=[merge_job["id"]])
        self._state(run, "deploying", "Verified merge recorded; deploying the exact source and checking health", "review")

    def _public(self, card):
        from .task_management import apply_lifecycle
        card = apply_lifecycle(self.c, dict(card))
        card.setdefault("completion_action", "merge")
        card.setdefault("ci_autofix", self.c.project(card["project"]).get("ci_autofix", True))
        if card.get("deleted_at") or card.get("restore_paused"):
            reason = "This task is in Trash. Restore it before requesting work." if card.get("deleted_at") else "Restored paused. Restart this card explicitly to create new work."
            card.update(autopilot=False, queued_for_auto=False, available_transitions=[] if card.get("deleted_at") or card.get("managed_externally") else ["plan"],
                transition_blocked={lane: reason for lane in LANES if lane != "plan" or card.get("deleted_at")},
                followup_actions={kind: {"available": False, "reason": reason} for kind in ("task", "merge")},
                retry={"available": False, "reason": reason}, active_jobs=[], mutation_blocked=reason,
                status="deleted" if card.get("deleted_at") else "restored_paused")
            if card.get("followup"): card["followup"] = {**card["followup"], "available": False, "reason": reason}
            return card
        if card.get("managed_externally"):
            from .hub_intake import EXTERNAL_REASON
            followup = self.c.store.setting("history_followup:" + card["id"], {})
            if followup.get("run_id"):
                discussion = self.c.store.get("runs", followup["run_id"]) or {}
                if (discussion.get("kind") == "session_history" and discussion.get("project") == card["project"]
                        and discussion.get("source_card_id") == card["id"]):
                    card["followup"] = followup
            if card.get("origin", {}).get("source") == "session_history":
                from .session_history import HISTORY_REASON
                EXTERNAL_REASON = HISTORY_REASON
            card.update(read_only=True, autopilot=False, queued_for_auto=False, run_id=None,
                        available_transitions=[], mutation_blocked=EXTERNAL_REASON,
                        transition_blocked={lane: EXTERNAL_REASON for lane in LANES}, active_jobs=[],
                        dispatch_at=None, first_action_at=None, current_stage_dispatched_at=None,
                        current_stage_started_at=None, started_at=None)
            return card
        card.setdefault("completion_action", "merge")
        run = self.c.store.get("runs", card["run_id"]) if card.get("run_id") else None
        card["status"] = run.get("status", "idle") if run else "idle"
        card["queued_for_auto"] = bool(card.get("autopilot") and not run)
        if card["queued_for_auto"]:
            card["status"] = "queued"
        card["summary"] = run.get("summary", "") if run else ""
        card["source_context"] = dict(run["source_context"]) if run and run.get("source_context") else None
        if run:
            from .followups import actions, refresh_actions
            refresh_actions(self.c, run["id"])
            run = self.c.store.get("runs", run["id"])
            card["followup_actions"] = actions(self.c, run)
            if isinstance(run.get("publication"), dict):
                card["publication"] = dict(run["publication"])
        if run and isinstance(run.get("recovery"), dict):
            card["recovery"] = dict(run["recovery"])
        if run and isinstance(run.get("ci_recovery"), dict):
            card["ci_recovery"] = dict(run["ci_recovery"])
        if run and (run.get("deployments") or run.get("approvals")):
            card["deployments"] = run.get("deployments", [])[-6:]
            card["deployment"] = run.get("deployment")
            card["pending_approvals"] = [a for a in run.get("approvals", []) if a.get("status") == "pending"]
        card["dispatch_at"] = None
        card["first_action_at"] = None
        card["current_stage_dispatched_at"] = None
        card["current_stage_started_at"] = None
        card["active_jobs"] = []
        if run:
            jobs = self.c.store.all("jobs", run["id"])
            dispatched = [job["started_at"] for job in jobs if job.get("started_at")]
            card["dispatch_at"] = min(dispatched) if dispatched else None
            actions = self.c.store.db.execute(
                "SELECT created_at,data FROM events WHERE run_id=? AND kind IN ('worker.session.started','worker.command.started') ORDER BY id",
                (run["id"],)).fetchall()
            card["first_action_at"] = actions[0]["created_at"] if actions else None
            current_stage = {"planning": "plan", "implementing": "implement", "testing": "test",
                             "reviewing": "review", "merging": "merge", "deploying": "deploy"}.get(card["status"])
            active = [job for job in jobs if job["status"] in {"queued", "running"}
                      and job.get("cycle", 0) == run.get("cycle", 0) and job["stage"] == current_stage]
            card["active_jobs"] = [{key: job.get(key) for key in ("id", "stage", "status", "worker_id", "harness", "started_at")}
                                   for job in active]
            running = {job["id"]: job for job in active if job["status"] == "running" and job.get("started_at")}
            card["current_stage_dispatched_at"] = min((job["started_at"] for job in running.values()), default=None)
            for action in actions:
                data = json.loads(action["data"])
                job = running.get(data.get("job_id"))
                if job and data.get("worker_id") == job.get("worker_id") and action["created_at"] >= job["started_at"]:
                    card["current_stage_started_at"] = action["created_at"]
                    break
        card["started_at"] = card["first_action_at"]
        status = card["status"]
        transitions = []
        if not run:
            transitions = ["plan"]
        elif status in {"failed", "blocked", "cancelled"}:
            transitions = ["backlog", "plan"]
            if status == "failed" and card["lane"] in {"implement", "test", "review"}:
                transitions.append(card["lane"])
        elif status == "planned":
            transitions = ["backlog", "plan", "implement"]
        elif status == "implemented":
            transitions = ["backlog", "plan", "test"]
        elif status == "tested":
            transitions = ["backlog", "plan", "review"]
        elif status == "verified":
            transitions = ["backlog", "plan"]
            reason = self._completion_reason(card, run)
            if reason:
                card["transition_blocked"] = {"done": reason}
            else:
                transitions.append("done")
        card["available_transitions"] = transitions
        card["retry"] = self.c.retry_advice(run) if run else {"available": False, "reason": "This card has not started"}
        if self.c.project(card["project"]).get("history_only"):
            card["available_transitions"] = []
            card["transition_blocked"] = {lane: "Connect source and verification checks before starting agent work" for lane in LANES}
        if not run or card.get("depends_on_cards") and card.get("lane") != "done":
            dependency_reason = self._dependency_reason(card)
            if dependency_reason:
                card.update(status="waiting_dependencies", available_transitions=[], dependency_blocked_reason=dependency_reason)
                card["transition_blocked"] = {"plan": dependency_reason}
            elif card.get("dependency_preflight_error"):
                card.update(status="blocked", dependency_blocked_reason=card["dependency_preflight_error"], available_transitions=["plan"])
        from .attention import for_card
        card["attention"] = for_card(self.c, card, run)
        return card

    def card(self, card_id):
        with self.c.lock, self.c.store.transaction():
            return self._public(self._raw(card_id))

    def board(self, project=None, *, cursor=None, limit=100, allowed_projects=None, include_history=True, search=None):
        if project:
            self.c.project(project)
        if isinstance(limit, str) and re.fullmatch(r"[0-9]{1,3}", limit):
            limit = int(limit)
        if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= 100:
            raise ValueError("Board page limit must be 1–100")
        if cursor is None:
            offset = 0
        elif isinstance(cursor, str) and re.fullmatch(r"[0-9]{1,7}", cursor) and int(cursor) <= 1000000:
            offset = int(cursor)
        else:
            raise ValueError("Invalid board history cursor")
        if not isinstance(include_history, bool):
            raise ValueError("History visibility must be boolean")
        if search is not None and (not isinstance(search, str) or len(search) > 200 or any(ord(c) < 32 for c in search)):
            raise ValueError("Board search must contain at most 200 printable characters")
        query = (search or "").strip().casefold()
        with self.c.lock, self.c.store.transaction():
            rows = self.c.store.db.execute("SELECT data FROM board_cards ORDER BY rowid DESC").fetchall()
            from .projects import archived_projects
            from .private_history import kordlet_workspace
            archived = archived_projects(self.c)
            cards = []
            for row in rows:
                from .task_management import apply_lifecycle
                card = apply_lifecycle(self.c, json.loads(row[0]))
                if card.get("deleted_at") or card["project"] in archived:
                    continue
                if card.get("origin", {}).get("source") == "session_history" and kordlet_workspace(card["origin"].get("project_path", "")):
                    continue
                if project and card["project"] != project or allowed_projects is not None and card["project"] not in allowed_projects:
                    continue
                if query:
                    origin = card.get("origin", {})
                    haystack = " ".join(str(value or "") for value in [card.get("title"), card.get("description"),
                        card.get("assignee", {}).get("harness"), *[origin.get(key) for key in ("provider", "tool", "machine", "thread_id", "project_path")]])
                    if query not in haystack.casefold():
                        continue
                cards.append(self._public(card))
            cards.sort(key=lambda card: card.get("external_reported_at") or card.get("created_at") or "", reverse=True)
            history = [card for card in cards if card.get("origin", {}).get("source") == "session_history"]
            current = [card for card in cards if card.get("origin", {}).get("source") != "session_history"]
            page = history[offset:offset + limit] if include_history else []
            next_cursor = (str(offset + len(page)) if offset + len(page) < len(history) else None) if include_history else ("0" if history else None)
            from .brainstorm import get_brainstorms
            drafts = get_brainstorms(self.c).list(project, allowed_projects)["drafts"]
            if query:
                drafts = [draft for draft in drafts if query in (draft["title"] + " " + draft["messages"][0]["text"]).casefold()]
            drafts = [{**{key: draft[key] for key in ("id", "draft_id", "project", "title", "type", "lane", "brain_harness", "status", "revision",
                "autopilot", "target_branch", "can_commit", "commit_blocked_reason", "created_at", "updated_at", "active_job", "attention") if key in draft},
                "task_count": len((draft.get("plan") or {}).get("tasks", []))} for draft in drafts if draft["status"] != "committed"]
            return {"cards": current + page, "brainstorms": drafts, "lanes": LANES, "total": len(cards),
                    "history_total": len(history), "next_cursor": next_cursor}

    def _assignee(self, project, value):
        settings = self.c.project(project)
        value = value or {"harness": settings.get("planner_harness", "codex")}
        if not isinstance(value, dict) or set(value) - {"harness", "worker_id"}:
            raise ValueError("Invalid card agent assignment")
        harness = value.get("harness", settings.get("planner_harness", "codex"))
        if harness not in settings.get("allowed_harnesses", ["codex", "claude"]):
            raise ValueError("Card agent is not allowed for this project")
        result = {"harness": harness}
        if value.get("worker_id"):
            worker_id = identifier(value["worker_id"], "assigned worker")
            worker = self.c.store.get("workers", worker_id)
            if worker and (project not in worker["projects"] or harness not in worker["harnesses"]):
                raise ValueError("Assigned worker does not support this project and agent")
            result["worker_id"] = worker_id
        return result

    def create_card(self, body):
        projects = self.c.config.get("projects", {})
        project = body.get("project") or self.c.config.get("default_project") or (next(iter(projects)) if len(projects) == 1 else None)
        self.c.project(project)
        from .projects import archived_projects
        if project in archived_projects(self.c):
            raise ValueError("This project is deleted; restore it from Trash first")
        description = body.get("description", body.get("idea", body.get("title", "")))
        if not isinstance(description, str) or not 1 <= len(description.strip()) <= 20000:
            raise ValueError("Describe the task in 1–20000 characters")
        title = body.get("title") or description.strip().splitlines()[0][:120]
        if not isinstance(title, str) or not 1 <= len(title.strip()) <= 240:
            raise ValueError("Card title must contain 1–240 characters")
        if not description.strip().startswith(title.strip()) and len(description.strip()) + len(title.strip()) + 2 > 20000:
            raise ValueError("Combined task title and description exceed 20000 characters")
        lane = body.get("lane", "backlog")
        if lane not in {"backlog", "plan"}:
            raise ValueError("New cards start in Backlog or Plan")
        autopilot = body.get("autopilot", True)
        if not isinstance(autopilot, bool):
            raise ValueError("autopilot must be boolean")
        start_immediately = body.get("start_immediately", True)
        if not isinstance(start_immediately, bool):
            raise ValueError("start_immediately must be boolean")
        settings = self.c.project(project)
        ci_autofix = body.get("ci_autofix", settings.get("ci_autofix", True))
        if not isinstance(ci_autofix, bool):
            raise ValueError("ci_autofix must be boolean")
        if settings.get("history_only") and (autopilot or lane != "backlog" or body.get("external_plan") is not None):
            raise ValueError("Imported projects accept manual To do drafts until source and verification checks are connected")
        action = completion_action(settings)
        external = body.get("external_plan")
        base_commit = body.get("base_commit")
        if external is not None:
            from .controller import validate_plan
            if not isinstance(external, dict) or not isinstance(base_commit, str) or not re.fullmatch(r"[0-9a-f]{40}", base_commit):
                raise ValueError("External card plans require a valid base commit and plan")
            validate_plan(external, settings.get("allowed_harnesses", ["codex", "claude"]))
        target = body.get("target_branch") or (settings.get("default_target_branch", settings.get("default_branch")) if settings.get("merge_enabled") or settings.get("auto_merge") else None)
        if target:
            target = branch_name(target)
        request_id = body.get("idempotency_key")
        if request_id is not None and (not isinstance(request_id, str) or not 1 <= len(request_id) <= 160):
            raise ValueError("Invalid card idempotency key")
        digest_fields = [project, title.strip(), description.strip(), body.get("assignee"), target, autopilot, start_immediately, lane, external, base_commit]
        # Preserve pre-upgrade request identities when the caller did not send
        # the new optional policy. A changed project default is not a new input.
        if "ci_autofix" in body: digest_fields.append({"ci_autofix": ci_autofix})
        digest = hashlib.sha256(json.dumps(digest_fields, sort_keys=True).encode()).hexdigest()
        with self.c.lock, self.c.store.transaction():
            if request_id:
                prior = self.c.store.db.execute("SELECT card_id,digest FROM board_submissions WHERE id=?", (request_id,)).fetchone()
                if prior:
                    if prior["digest"] != digest:
                        from .controller import Conflict
                        raise Conflict("Card idempotency key was used for a different task")
                    return self._public(self._raw(prior["card_id"]))
            card = {"id": uid("card"), "project": project, "title": title.strip(), "description": description.strip(),
                    "lane": "backlog", "assignee": self._assignee(project, body.get("assignee")), "target_branch": target or None,
                    "assignment_explicit": body.get("assignee") is not None, "completion_action": action,
                    "autopilot": autopilot, "ci_autofix": ci_autofix, "run_id": None, "revision": 0, "created_at": now(), "updated_at": now()}
            card["created_by"] = str(body.get("_actor", "internal"))[:120]
            card["terminal_permissions"] = body.get("_terminal_permissions", {"merge": True, "deploy": True})
            if external is not None:
                card.update(external_plan=external, base_commit=base_commit)
            self._put(card)
            if request_id:
                self.c.store.db.execute("INSERT INTO board_submissions VALUES(?,?,?)", (request_id, card["id"], digest))
            self.c.store.event("card.created", {"card_id": card["id"], "project": project})
        if start_immediately and (autopilot or lane == "plan"):
            return self.move_card(card["id"], {"lane": "plan"})
        return self.card(card["id"])

    def update_card(self, card_id, body):
        if not isinstance(body, dict) or set(body) - {"title", "description", "assignee", "target_branch", "autopilot", "ci_autofix"}:
            raise ValueError("Unsupported card fields")
        with self.c.lock, self.c.store.transaction():
            card = self._raw(card_id)
            if card.get("deleted_at") or card.get("restore_paused"):
                raise ValueError("Restore and explicitly restart the task before editing it")
            if card.get("managed_externally"):
                from .hub_intake import EXTERNAL_REASON
                raise ValueError(EXTERNAL_REASON)
            if self.c.project(card["project"]).get("history_only") and body.get("autopilot"):
                raise ValueError("Connect source and verification checks before enabling automatic work")
            jobs = self.c.store.all("jobs", card["run_id"]) if card.get("run_id") else []
            if set(body) - {"autopilot", "ci_autofix"} and any(job["status"] in {"running", "queued"} for job in jobs):
                raise ValueError("Wait for active card work before changing its assignment or scope")
            if card["lane"] == "done":
                raise ValueError("Completed cards are immutable; create a follow-up card")
            if any(key in body for key in ("title", "description")) and card.get("run_id"):
                raise ValueError("Move the card to Backlog before changing its task scope")
            for key, limit in (("title", 240), ("description", 20000)):
                if key in body:
                    if not isinstance(body[key], str) or not 1 <= len(body[key].strip()) <= limit:
                        raise ValueError("Invalid card " + key)
                    card[key] = body[key].strip()
            if "assignee" in body:
                card["assignee"] = self._assignee(card["project"], body["assignee"])
                card["assignment_explicit"] = True
            if "target_branch" in body:
                card["target_branch"] = branch_name(body["target_branch"]) if body["target_branch"] else None
            if "autopilot" in body:
                if not isinstance(body["autopilot"], bool):
                    raise ValueError("autopilot must be boolean")
                card["autopilot"] = body["autopilot"]
            if "ci_autofix" in body:
                if not isinstance(body["ci_autofix"], bool): raise ValueError("ci_autofix must be boolean")
                card["ci_autofix"] = body["ci_autofix"]
            self._auto_checked.pop(card_id, None)
            if card.get("run_id"):
                run = self.c.store.get("runs", card["run_id"])
                run.update(assignee=card["assignee"], autopilot=card["autopilot"], target_branch=card["target_branch"], ci_autofix=card.get("ci_autofix", True))
                self.c.store.put("runs", run)
            self._put(card)
            return self._public(card)

    def _assign(self, job, card, *, review=False):
        requirements = dict(job.get("requirements", {}))
        worker = card["assignee"].get("worker_id")
        if worker and not review:
            requirements["worker_id"] = worker
        job["requirements"] = requirements
        self.c.store.put("jobs", job)
        return job

    def _state(self, run, status, summary, lane=None):
        run.update(status=status, summary=summary[:12000], updated_at=now())
        self.c.store.put("runs", run)
        self._auto_checked.pop(run["card_id"], None)
        card = self._raw(run["card_id"])
        if lane:
            card["lane"] = lane
        card["requested_lane"] = run.get("requested_lane")
        self._put(card)
        return card

    def _implement(self, run, card):
        from .controller import validate_plan
        tasks = validate_plan(run["plan"], self.c.project(run["project"]).get("allowed_harnesses", ["codex", "claude"]))
        mapping = {task["id"]: uid("job") for task in tasks}
        for task in tasks:
            harness = card["assignee"]["harness"] if card.get("assignment_explicit") else task["harness"]
            job = self.c._job(run, "implement", task["prompt"], title=task["title"], harness=harness,
                              job_id=mapping[task["id"]], depends_on=[mapping[dep] for dep in task.get("depends_on", [])],
                              requirements=task.get("requirements", {}))
            self._assign(job, card)
        self._state(run, "implementing", "Implementing the approved card plan", "implement")

    def _test(self, run, card):
        if not self.c.project(run["project"]).get("test_commands"):
            raise ValueError("Trusted test commands are not enrolled")
        jobs = self.c.store.all("jobs", run["id"])
        implementations = [job for job in jobs if job["stage"] == "implement" and job["cycle"] == run["cycle"]]
        job = self.c._job(run, "test", "Run the enrolled trusted tests against this card's exact combined implementation.", depends_on=[item["id"] for item in implementations])
        self._assign(job, card)
        self._state(run, "testing", "Running trusted tests for the card", "test")

    def _review(self, run, card):
        project = self.c.project(run["project"])
        harness = project.get("review_harness", "claude" if card["assignee"]["harness"] == "codex" else "codex")
        if harness not in project.get("allowed_harnesses", ["codex", "claude"]):
            harness = card["assignee"]["harness"]
        prompt = ("Independently review the exact tested card snapshot, original task, repository rules and test evidence. "
            "Do not modify files or merge. Return ONLY JSON {\"approved\":boolean,\"summary\":string}. " + self.c._review_brief(run)
            + "\nTask:\n" + run["idea"])
        from .ci_recovery import carried_review
        approved = carried_review(self.c, run)
        if approved:
            # The destination moved without touching this change; another review would race the branch again.
            job = self.c._job(run, "review", prompt, harness=harness, depends_on=[run["tested_job_id"]])
            summary = ("The destination moved without touching this change: it is line-for-line the change that review "
                       + approved["id"] + " approved, so that approval carries over. Trusted tests passed on the updated code.")
            job.update(status="succeeded", completed_at=now(), carried_review_job_id=approved["id"],
                       result={"ok": True, "summary": json.dumps({"approved": True, "summary": summary}),
                               "data": {"git": {"base_commit": run["base_commit"], "head": run["tested_commit"]}}})
            self.c.store.put("jobs", job)
            self.c.store.event("review.carried", {"job_id": job["id"], "approved_job_id": approved["id"]}, run["id"])
            advance_lane(self.c, run, job)
            return
        job = self.c._job(run, "review", prompt, harness=harness, depends_on=[run["tested_job_id"]])
        self._assign(job, card, review=True)
        self._state(run, "reviewing", "Independent review of the tested card snapshot", "review")

    def _merge(self, run, card):
        reason = self._merge_reason(card, run)
        if reason:
            raise ValueError(reason)
        job = self.c._job(run, "merge", "Merge only this exact tested and independently reviewed head into the card's requested branch using enrolled commands and normal PR protection. Never bypass protection.", depends_on=[run["review_job_id"]])
        job["target_branch"] = card["target_branch"]
        job["requirements"] = dict(job.get("requirements", {}))
        merge_worker = self.c.project(run["project"]).get("merge_worker")
        if merge_worker:
            job["requirements"]["worker_id"] = merge_worker
        self.c.store.put("jobs", job)
        run["target_branch"] = card["target_branch"]
        run["requested_lane"] = "done"
        self._state(run, "merging", "Merging the verified card into " + card["target_branch"], "review")

    def move_card(self, card_id, body):
        from .controller import Conflict
        lane = body.get("lane") if isinstance(body, dict) else None
        if lane not in LANES:
            raise ValueError("Unknown board lane")
        # External metadata reads must not hold the controller transaction/lease lock.
        before = self.card(card_id)
        if before.get("deleted_at"):
            raise Conflict("This task is in Trash. Restore it first.")
        if before.get("managed_externally"):
            from .hub_intake import EXTERNAL_REASON
            raise Conflict(EXTERNAL_REASON)
        if (before["lane"] == lane and before["status"] in {"planning", "implementing", "testing", "reviewing", "completed"}) or (lane == "done" and before.get("requested_lane") == "done" and before["status"] in {"merging", "deploying"}):
            return before
        branches = self.branches(before["project"]) if lane == "done" and before["completion_action"] != "verify" else None
        with self.c.lock:
            card = self.card(card_id)
            if lane not in card["available_transitions"]:
                raise Conflict(card.get("transition_blocked", {}).get(lane, "Card is not ready for that lane"))
            if lane == "plan":
                if card.get("run_id"):
                    self.c.cancel(card["run_id"])
                    with self.c.store.transaction():
                        old = self._raw(card_id)
                        old.setdefault("run_history", []).append(old["run_id"])
                        old["run_id"] = None; old["revision"] += 1
                        self._put(old)
                    card = self.card(card_id)
                if card.get("restore_paused"):
                    from .task_management import lifecycle
                    with self.c.store.transaction():
                        state = lifecycle(self.c, card_id); state["restore_paused"] = False
                        self.c.store.set_setting("task_lifecycle:" + card_id, state)
                        raw = self._raw(card_id)
                        raw.pop("completion", None); raw.pop("merge", None); self._put(raw)
                    card = self.card(card_id)
                context = {"card_id": card_id, "assignee": card["assignee"], "autopilot": card["autopilot"], "ci_autofix": card.get("ci_autofix", True), "target_branch": card["target_branch"], "completion_action": card["completion_action"], "terminal_permissions": card.get("terminal_permissions", {})}
                idea = card["description"] if card["description"].startswith(card["title"]) else card["title"] + "\n\n" + card["description"]
                try:
                    run = self.c.submit({"project": card["project"], "idea": idea,
                        "source": "kanban:" + card_id, "brain_harness": card["assignee"]["harness"], "external_plan": card.get("external_plan"), "base_commit": card.get("base_commit"),
                        "idempotency_key": card_id + ":plan:" + str(card["revision"])}, lane_context=context)
                except (ValueError, OSError) as error:
                    if card.get("depends_on_cards"):
                        with self.c.store.transaction():
                            raw = self._raw(card_id)
                            raw["dependency_preflight_error"] = str(error)[:400]
                            self._put(raw)
                    raise
                with self.c.store.transaction():
                    raw = self._raw(card_id)  # submit linked the run atomically and may already have advanced an external plan.
                    for job in self.c.store.all("jobs", run["id"]):
                        if job["status"] == "queued":
                            self._assign(job, raw)
                return self.card(card_id)
            if lane == "backlog":
                if card.get("run_id"):
                    self.c.cancel(card["run_id"])
                with self.c.store.transaction():
                    raw = self._raw(card_id)
                    raw.setdefault("run_history", []).append(raw["run_id"])
                    raw.update(run_id=None, lane="backlog", requested_lane=None, revision=raw["revision"] + 1)
                    self._put(raw)
                return self.card(card_id)
            with self.c.store.transaction():
                raw = self._raw(card_id)
                run = self.c.store.get("runs", raw["run_id"])
                run["requested_lane"] = lane
                if lane == "implement":
                    if run["status"] == "failed":
                        run["cycle"] += 1
                    self._implement(run, raw)
                elif lane == "test":
                    self._test(run, raw)
                elif lane == "review":
                    self._review(run, raw)
                elif lane == "done":
                    if raw.get("completion_action", "merge") == "verify":
                        self._verify(run, raw)
                    else:
                        if not branches["available"] or raw["target_branch"] not in {branch["name"] for branch in branches["branches"]}:
                            raise ValueError("Requested target branch could not be verified through GitHub")
                        reason = self._completion_reason(raw, run)
                        if reason:
                            raise ValueError(reason)
                        self._merge(run, raw)
            return self.card(card_id)

    def branches(self, project):
        settings = self.c.project(project)
        cached = self._branches.get(project)
        if cached and time.monotonic() - cached[0] < 30:
            if cached[1].get("source") != "worker_github_api" or (datetime.now(timezone.utc) - datetime.fromisoformat(cached[1]["observed_at"].replace("Z", "+00:00"))).total_seconds() <= 300:
                return cached[1]
        result = None
        if settings.get("github_token_file"):
            result = GitHubAPI(settings).branches()
        if not result or not result["available"]:
            with self.c.store.lock:
                observation = self.c.store.setting("github:" + project)
            try:
                if not isinstance(observation, dict) or observation.get("repo") != settings.get("github_repo"):
                    raise ValueError("Repository cache mismatch")
                age = (datetime.now(timezone.utc) - datetime.fromisoformat(observation["observed_at"].replace("Z", "+00:00"))).total_seconds()
                if not -60 <= age <= 300 or not isinstance(observation["branches"], list) or len(observation["branches"]) > 1000:
                    raise ValueError("Stale branch cache")
                branches = []
                for item in observation["branches"]:
                    if not isinstance(item, dict) or not isinstance(item.get("protected"), bool):
                        raise ValueError("Invalid cached branch metadata")
                    branches.append({"name": branch_name(item["name"]), "protected": item["protected"]})
                default = observation.get("default_branch")
                if default:
                    default = branch_name(default)
                result = {"available": True, "branches": branches, "default_branch": default,
                          "observed_at": observation["observed_at"], "source": "worker_github_api"}
            except (ValueError, KeyError, TypeError, AttributeError):
                if not result:
                    result = GitHubAPI(settings).branches()
        self._branches[project] = (time.monotonic(), result)
        return result

    def tick(self):
        # Polling this hook is safe: transitions are checked again under the lock,
        # and unconfigured merging stays verified rather than becoming fake Done.
        for card in self.board()["cards"]:
            if card.get("managed_externally") or not card["autopilot"] or time.monotonic() - self._auto_checked.get(card["id"], 0) < 30:
                continue
            next_lane = {"queued": "plan", "planned": "implement", "implemented": "test", "tested": "review", "verified": "done"}.get(card["status"])
            if not next_lane:
                continue
            if next_lane == "plan":
                workers = self.c.snapshot()["workers"]
                if not any(worker.get("online") and worker.get("enabled") and worker.get("active_jobs", 0) < worker.get("capacity", 1)
                    and card["project"] in worker["projects"] and card["assignee"]["harness"] in worker["harnesses"]
                    and (not card["assignee"].get("worker_id") or card["assignee"]["worker_id"] == worker["id"]) for worker in workers):
                    continue
            self._auto_checked[card["id"]] = time.monotonic()
            try:
                if next_lane == "done":
                    project = self.c.project(card["project"])
                    action = card.get("completion_action", "merge")
                    if action != "verify" and not project.get("auto_merge"):
                        continue
                    if action != "verify" and not card.get("target_branch"):
                        default = self.branches(card["project"]).get("default_branch")
                        if default:
                            self.update_card(card["id"], {"target_branch": default})
                self.move_card(card["id"], {"lane": next_lane})
            except (ValueError, KeyError):
                pass


def advance_lane(controller, run, job):
    if run.get("execution_mode") != "lane":
        return False
    from .controller import single_step, structured
    board = get_board(controller)
    card = board._raw(run["card_id"])
    if card.get("deleted_at") or card.get("restore_paused"):
        return True
    stage = job["stage"]
    if stage == "plan":
        plan = single_step(structured(job["result"]), controller.project(run["project"]))
        run.update(plan=plan, base_commit=job["result"]["data"]["git"]["base_commit"])
        board._state(run, "planned", str(plan.get("summary", "Plan ready")), "plan")
        if run.get("autopilot"):
            board._implement(run, card)
    elif stage == "implement":
        jobs = controller.store.all("jobs", run["id"])
        if all(item["status"] == "succeeded" for item in jobs if item["stage"] == "implement" and item["cycle"] == run["cycle"]):
            board._state(run, "implemented", "Implementation ready for trusted tests", "implement")
            if (run.get("autopilot") or run.get("requested_lane") in {"test", "review"}) and controller.project(run["project"]).get("test_commands"):
                board._test(run, card)
    elif stage == "test":
        run.update(tested_commit=job["result"]["data"]["git"]["head"], tested_job_id=job["id"])
        board._state(run, "tested", "Trusted tests passed; independent review is next", "test")
        if run.get("autopilot") or run.get("requested_lane") == "review":
            board._review(run, card)
    elif stage == "review":
        run.update(verified_commit=run["tested_commit"], review_job_id=job["id"])
        board._state(run, "verified", "Tests and independent review passed. " + structured(job["result"]).get("summary", ""), "review")
        if run.get("autopilot") and card.get("completion_action", "merge") == "verify":
            board._verify(run, board._raw(card["id"]))
    elif stage == "merge":
        proof = job["result"].get("data", {}).get("merge", {})
        if proof.get("merged") is not True or proof.get("target_branch") != card["target_branch"] or proof.get("head") != run.get("verified_commit"):
            controller._finish_run(run, "blocked", "Merge completion lacks exact target/head evidence; inspect before retrying")
        else:
            card["merge"] = proof; board._put(card)
            run["merge_job_id"] = job["id"]
            if card.get("completion_action", "merge") == "deploy":
                board._deploy(run, card, job)
            else:
                board._complete(run, card, "Verified source merged into " + card["target_branch"],
                                {"action": "merge", "head": run["verified_commit"], "target_branch": card["target_branch"],
                                 "merge_job_id": job["id"], "completed_at": now()})
    elif stage == "deploy":
        health = job["result"].get("data", {}).get("health", {})
        project = controller.project(run["project"])
        if (card.get("completion_action", "merge") != "deploy" or not card.get("merge")
                or health.get("ok") is not True or health.get("url") != project.get("health_url")
                or health.get("revision") != run.get("verified_commit")):
            controller._finish_run(run, "blocked", "Deployment completion lacks exact source and healthy-revision evidence")
        else:
            board._complete(run, card, "Exact source was tested, reviewed, merged and deployed. Revision-bound health check passed.",
                            {"action": "deploy", "head": run["verified_commit"], "target_branch": card["target_branch"],
                             "merge_job_id": run["merge_job_id"], "deploy_job_id": job["id"], "health": health, "completed_at": now()})
    elif stage == "answer":
        return False
    return True
