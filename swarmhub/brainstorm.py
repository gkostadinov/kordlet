"""One read-only main-brain conversation; only owner commit creates Todo work."""
from __future__ import annotations

from copy import deepcopy
import hashlib
import json
import re
import time

from .config import identifier
from .github_api import branch_name
from .store import now, uid

BRAINSTORM_WAIT_SECONDS = 15 * 60
BRAINSTORM_RETRY_BACKOFF = 15
MAX_RESPONSE_CHARS = 80000
FORMAT_CORRECTION = ("\nResponse format correction: the previous read-only round did not produce a valid JSON response. "
    "Return exactly the requested JSON object through the structured output schema. No introductory prose, Markdown, "
    "code fences or commentary outside the object. Preserve the existing human request, answers and read-only boundaries.")


class ResponseFormatError(ValueError):
    """Transport shape is invalid; source/authority checks are separate."""


def response_schema():
    """Provider-native syntax contract; controller still validates DAG and question identity."""
    def text(maximum, minimum=0): return {"type": "string", "minLength": minimum, "maxLength": maximum}
    def obj(properties, required): return {"type": "object", "properties": properties, "required": required, "additionalProperties": False}
    key = {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"}
    option = obj({"id": key, "label": text(240, 1), "description": text(500)}, ["id", "label", "description"])
    question = obj({"id": key, "prompt": text(2000, 1), "type": {"enum": ["text", "single_choice", "multi_choice"]},
        "required": {"type": "boolean"}, "options": {"type": "array", "items": option, "maxItems": 12}},
        ["id", "prompt", "type", "required", "options"])
    task = obj({"id": key, "title": text(240, 1), "prompt": text(12000, 1),
        "depends_on": {"type": "array", "items": key, "maxItems": 12},
        "acceptance_criteria": {"type": "array", "items": text(500, 1), "maxItems": 8}},
        ["id", "title", "prompt", "depends_on", "acceptance_criteria"])
    plan = obj({"summary": text(2000), "tasks": {"type": "array", "items": task, "minItems": 1, "maxItems": 12}}, ["summary", "tasks"])
    return obj({"summary": text(8000, 1), "questions": {"type": "array", "items": question, "maxItems": 12},
        "plan": {"anyOf": [plan, {"type": "null"}]}}, ["summary", "questions", "plan"])


def decode_response(value):
    """Accept an object or one exact JSON document/fence, never prose extraction."""
    if isinstance(value, str):
        if len(value) > MAX_RESPONSE_CHARS: raise ResponseFormatError("Structured planning response exceeds its bound")
        raw = value.strip()
        if raw.startswith("```"):
            match = re.fullmatch(r"```(?:json)?[ \t]*\r?\n([\s\S]*?)\r?\n```", raw)
            if not match: raise ResponseFormatError("Expected one complete JSON object")
            raw = match[1]
        def unique(pairs):
            result = {}
            for key, item in pairs:
                if key in result: raise ValueError("Duplicate JSON key")
                result[key] = item
            return result
        try: value = json.loads(raw, object_pairs_hook=unique)
        except (ValueError, RecursionError): raise ResponseFormatError("Expected one complete JSON object") from None
    if not isinstance(value, dict): raise ResponseFormatError("Expected a JSON object")
    try: size = len(json.dumps(value, ensure_ascii=True, allow_nan=False))
    except (ValueError, TypeError, RecursionError): raise ResponseFormatError("Invalid JSON object") from None
    if size > MAX_RESPONSE_CHARS: raise ResponseFormatError("Structured planning response exceeds its bound")
    return value


def _text(value, name, maximum, *, empty=False):
    if not isinstance(value, str) or len(value) > maximum or (not empty and not value.strip()) or "\0" in value:
        raise ValueError("Invalid " + name)
    return value.strip()


def validate_plan(value, harness):
    if not isinstance(value, dict) or set(value) - {"summary", "tasks"}:
        raise ValueError("Brainstorm plan requires summary and tasks")
    summary = _text(value.get("summary", ""), "plan summary", 2000, empty=True)
    tasks = value.get("tasks")
    if not isinstance(tasks, list) or not 1 <= len(tasks) <= 12:
        raise ValueError("Plan requires 1–12 tasks")
    result = []
    for task in tasks:
        if not isinstance(task, dict) or set(task) - {"id", "title", "prompt", "depends_on", "acceptance_criteria", "harness"}:
            raise ValueError("Invalid brainstorm task fields")
        if task.get("harness", harness) != harness:
            raise ValueError("Brainstorm tasks use the selected main brain; assign agents on the resulting cards")
        criteria = task.get("acceptance_criteria", [])
        if not isinstance(criteria, list) or len(criteria) > 8:
            raise ValueError("Acceptance criteria require at most 8 entries")
        result.append({"id": identifier(task.get("id"), "task id"),
            "title": _text(task.get("title"), "task title", 240),
            "prompt": _text(task.get("prompt"), "task prompt", 12000),
            "depends_on": task.get("depends_on", []),
            "acceptance_criteria": [_text(item, "acceptance criterion", 500) for item in criteria]})
    from .controller import validate_plan as validate_dag
    validate_dag({"tasks": [{**task, "harness": harness} for task in result]}, [harness])
    plan = {"summary": summary, "tasks": result}
    if len(json.dumps(plan, ensure_ascii=False)) > 60000:
        raise ValueError("Brainstorm plan is too large")
    return plan


def validate_questions(value):
    if not isinstance(value, list) or len(value) > 12:
        raise ValueError("At most 12 clarification questions are supported")
    result = []; seen = set()
    for item in value:
        if not isinstance(item, dict) or set(item) - {"id", "prompt", "type", "options", "required"}:
            raise ValueError("Invalid clarification question fields")
        key = identifier(item.get("id"), "question id")
        kind = item.get("type", "text"); required = item.get("required", True)
        if key in seen or kind not in {"text", "single_choice", "multi_choice"} or not isinstance(required, bool):
            raise ValueError("Invalid clarification question")
        seen.add(key)
        options = item.get("options", [])
        if not isinstance(options, list) or len(options) > 12 or (kind != "text" and len(options) < 2) or (kind == "text" and options):
            raise ValueError("Choice questions require 2–12 options")
        normalized = []; option_ids = set()
        for option in options:
            if not isinstance(option, dict) or set(option) - {"id", "label", "description"}:
                raise ValueError("Invalid question option")
            option_id = identifier(option.get("id"), "option id")
            if option_id in option_ids: raise ValueError("Duplicate question option")
            option_ids.add(option_id)
            normalized.append({"id": option_id, "label": _text(option.get("label"), "option label", 240),
                "description": _text(option.get("description", ""), "option description", 500, empty=True)})
        result.append({"id": key, "prompt": _text(item.get("prompt"), "question prompt", 2000),
                       "type": kind, "required": required, "options": normalized})
    return result


def _answers(questions, values):
    if not isinstance(values, dict): raise ValueError("Answers must be a question-to-answer object")
    by_id = {item["id"]: item for item in questions}
    if set(values) - set(by_id): raise ValueError("Answer refers to an unknown question")
    result = {}
    for key, value in values.items():
        question = by_id[key]
        if question["type"] == "text":
            result[key] = _text(value, "question answer", 4000, empty=True)
        elif question["type"] == "single_choice":
            if not isinstance(value, str) or value not in {option["id"] for option in question["options"]}: raise ValueError("Choose an offered option")
            result[key] = value
        else:
            if not isinstance(value, list) or len(value) > 12 or any(not isinstance(item, str) for item in value) or len(set(value)) != len(value):
                raise ValueError("Invalid multiple-choice answer")
            if not set(value) <= {option["id"] for option in question["options"]}: raise ValueError("Choose offered options")
            result[key] = value
    return result


def get_brainstorms(c):
    manager = getattr(c, "_brainstorm_manager", None)
    return manager if manager else BrainstormManager(c)


class BrainstormManager:
    def __init__(self, c):
        self.c = c
        with c.store.lock:
            c.store.db.execute("CREATE TABLE IF NOT EXISTS brainstorm_drafts(id TEXT PRIMARY KEY,project TEXT NOT NULL,data TEXT NOT NULL)")
            c.store.db.execute("CREATE TABLE IF NOT EXISTS brainstorm_requests(id TEXT PRIMARY KEY,digest TEXT NOT NULL,data TEXT NOT NULL)")
        c._brainstorm_manager = self

    def _raw(self, draft_id):
        identifier(draft_id, "brainstorm id")
        row = self.c.store.db.execute("SELECT data FROM brainstorm_drafts WHERE id=?", (draft_id,)).fetchone()
        if not row: raise KeyError("Unknown brainstorm")
        return json.loads(row[0])

    def _put(self, draft):
        draft["updated_at"] = now()
        self.c.store.db.execute("INSERT INTO brainstorm_drafts VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            (draft["id"], draft["project"], json.dumps(draft, allow_nan=False)))

    def _ready_reason(self, draft):
        if draft.get("status") == "committed": return "This plan was already added to To do"
        job = self.c.store.get("jobs", draft.get("active_job_id") or "")
        if job and job.get("status") in {"queued", "running"}: return "Wait for the main brain to finish this round"
        if draft.get("status") == "blocked": return "Retry the failed planning round or send a new message"
        for question in draft.get("questions", []):
            if question["required"] and not draft.get("answers", {}).get(question["id"]): return "Answer all required clarification questions first"
        if not draft.get("plan"): return "Ask the main brain for a task plan first"
        try: validate_plan(draft["plan"], draft["brain_harness"])
        except ValueError: return "Save a valid task plan before adding it to To do"
        return None

    def _public(self, draft):
        result = {key: deepcopy(draft[key]) for key in ("id", "project", "title", "brain_harness", "status", "revision",
            "messages", "questions", "answers", "plan", "brain_run_id", "active_job_id", "created_cards", "autopilot",
            "target_branch", "ci_autofix", "created_at", "updated_at") if key in draft}
        result.update(lane="brainstorm", type="brainstorm", draft_id=draft["id"],
                      can_commit=self._ready_reason(draft) is None, commit_blocked_reason=self._ready_reason(draft))
        job = self.c.store.get("jobs", draft.get("active_job_id") or "")
        if job:
            result["active_job"] = {key: job.get(key) for key in ("id", "status", "worker_id", "machine", "harness", "attempt", "started_at", "provider_started_at", "recovery_not_before", "brainstorm_wait_deadline", "brainstorm_retry_reason")}
            result["active_job"]["max_attempts"] = min(3, job["max_attempts"])
        failed = self._failed_round(draft)
        reason = self._retry_reason(draft, failed)
        result["retry"] = {"available": reason is None, "job_id": failed["id"] if failed else None}
        if reason: result["retry"]["reason"] = reason
        if draft.get("status") == "blocked" and failed:
            error = failed.get("result", {}).get("error")
            result["failure"] = {"reason_code": "structured_response_invalid" if error == "brainstorm_response_format" else "planning_schema_invalid" if error == "brainstorm_response_invalid" else "planning_round_failed",
                "summary": "The main brain returned an invalid planning response. Retry this round." if failed.get("result", {}).get("error") in {"brainstorm_response_format", "brainstorm_response_invalid"}
                    else "The planning round did not finish. Review the status details or retry this round.", "job_id": failed["id"]}
        result["session_continuity"] = "Durable main-brain conversation; individual provider sessions are recorded per round"
        result.setdefault("ci_autofix", self.c.project(draft["project"]).get("ci_autofix", True))
        if draft.get("deleted_at"):
            result["deleted_at"] = draft["deleted_at"]
        from .brainstorm_followups import project
        result = project(self, draft, result)
        from .attention import for_draft
        result["attention"] = for_draft(self, draft, result)
        return result

    def get(self, draft_id):
        with self.c.lock: return self._public(self._raw(draft_id))

    def list(self, project=None, allowed_projects=None, deleted=False):
        with self.c.lock:
            if project: self.c.project(project)
            from .projects import archived_projects
            archived = archived_projects(self.c)
            rows = self.c.store.db.execute("SELECT data FROM brainstorm_drafts ORDER BY rowid DESC").fetchall()
            drafts = [json.loads(row[0]) for row in rows]
            return {"drafts": [self._public(item) for item in drafts if (not project or item["project"] == project)
                               and (allowed_projects is None or item["project"] in allowed_projects)
                               and bool(item.get("deleted_at")) == deleted and item["project"] not in archived]}

    def delete(self, draft_id, body, action_context=None):
        """Owner-only: hide a brainstorm and stop its running round. Restorable from Trash."""
        if not isinstance(action_context, dict) or action_context.get("owner") is not True:
            raise PermissionError("Only the owner may delete a brainstorm")
        with self.c.lock, self.c.store.transaction():
            draft = self._raw(draft_id)
            if not draft.get("deleted_at"):
                job = self.c.store.get("jobs", draft.get("active_job_id") or "")
                if job and job.get("status") in {"queued", "running"}:
                    job["status"] = "cancelled"
                    job.update(completed_at=now(), result={"ok": False, "summary": "Brainstorm deleted by the owner", "error": "cancelled"})
                    self.c.store.put("jobs", job)
                draft.update(deleted_at=now(), status=draft.get("status") if draft.get("status") != "thinking" else "blocked")
                self._put(draft)
                self.c.store.event("brainstorm.deleted", {"draft_id": draft_id}, draft.get("brain_run_id"))
            return {"draft": self._public(draft)}

    def restore(self, draft_id, body, action_context=None):
        if not isinstance(action_context, dict) or action_context.get("owner") is not True:
            raise PermissionError("Only the owner may restore a brainstorm")
        with self.c.lock, self.c.store.transaction():
            draft = self._raw(draft_id)
            if draft.pop("deleted_at", None):
                self._put(draft)
                self.c.store.event("brainstorm.restored", {"draft_id": draft_id}, draft.get("brain_run_id"))
            return {"draft": self._public(draft)}

    def _request(self, operation, draft_id, body):
        from .controller import Conflict
        key = _text(body.get("idempotency_key"), "idempotency key", 160)
        request_id = hashlib.sha256((operation + "\0" + draft_id + "\0" + key).encode()).hexdigest()
        digest = hashlib.sha256(json.dumps(body, sort_keys=True, allow_nan=False).encode()).hexdigest()
        prior = self.c.store.db.execute("SELECT digest,data FROM brainstorm_requests WHERE id=?", (request_id,)).fetchone()
        if prior and prior["digest"] != digest: raise Conflict("Brainstorm key was used for another request")
        return request_id, digest, json.loads(prior["data"]) if prior else None

    def _receipt(self, request_id, digest, response):
        self.c.store.db.execute("INSERT INTO brainstorm_requests VALUES(?,?,?)", (request_id, digest, json.dumps(response, allow_nan=False)))

    def _editable(self, draft, body):
        from .controller import Conflict
        if not isinstance(body.get("revision"), int) or isinstance(body.get("revision"), bool) or body["revision"] != draft["revision"]:
            raise Conflict("Brainstorm changed; refresh before saving")
        if draft["status"] == "committed": raise Conflict("Committed brainstorms are immutable")
        active = self.c.store.get("jobs", draft.get("active_job_id") or "")
        if active and active["status"] in {"queued", "running"}: raise Conflict("Wait for the current main-brain round")

    def _queue(self, draft):
        draft.pop("failed_job_id", None)
        run = self.c.store.get("runs", draft["brain_run_id"])
        latest = draft["messages"][-1]
        snapshot = {"idea": draft["messages"][0]["text"], "latest_message": latest.get("text", ""),
            "messages": [{key: message[key] for key in ("role", "text", "answers") if key in message}
                         for message in draft["messages"][-7:-1]],
            "questions": draft["questions"], "answers": draft["answers"], "plan": draft["plan"]}
        original = deepcopy(snapshot)
        def clip(value, limit, field=None):
            if isinstance(value, dict): return {key: clip(item, limit, key) for key, item in value.items()}
            if isinstance(value, list): return [clip(item, limit, field) for item in value]
            if isinstance(value, str) and field not in {"id", "depends_on", "latest_message", "role", "type"}:
                return value[:limit]
            return value
        for limit in (4000, 1600, 600, 200):
            snapshot = clip(original, limit)
            snapshot["context_truncated"] = snapshot != original
            if len(json.dumps(snapshot, ensure_ascii=False)) <= 26000: break
        else:
            raise ValueError("Main-brain context exceeds its bound; shorten the plan or answers before sending")
        prompt = ("You are the sole main brain in a brainstorming conversation. Only inspect and reason; never implement, edit source, "
            "run tests, merge or deploy. Ask concrete clarification questions when needed and develop an editable task plan. "
            "Answer the latest human message. Existing answers remain authoritative unless the human changes them. "
            "Do not delegate to agents. Ask at most3 NEW questions per round, only for material ambiguities; suggest defaults from known project settings. "
            "A clear idea can have a ready plan without any forced questions. Inspect only bounded relevant source files, never an exhaustive audit. "
            "Plan feature work, not the workflow's own implementation/test/review stages unless those stages are themselves the human's requested deliverable. "
            "Each task becomes its own card, implemented, tested, reviewed and merged on its own, so make every task a complete change "
            "worth shipping by itself. Prefer one task per feature: never split a feature into layers (backend, UI, docs) or steps that "
            "wait for each other; the implementing agent runs its own subagents in parallel. "
            "No implementation is authorized before the owner explicitly adds the approved plan to To do. "
            "The latest_message is complete; context_truncated means earlier descriptions were shortened. Never invent omitted facts. "
            "Return ONLY JSON {\"summary\":string,\"questions\":[{\"id\":string,\"prompt\":string,\"type\":\"text|single_choice|multi_choice\","
            "\"required\":boolean,\"options\":[{\"id\":string,\"label\":string,\"description\":string}]}],"
            "\"plan\":{\"summary\":string,\"tasks\":[{\"id\":string,\"title\":string,\"prompt\":string,\"depends_on\":[string],"
            "\"acceptance_criteria\":[string]}]}|null}. Use at most12 questions and12 tasks. "
            "Keep completed clarification questions with stable IDs so their answers remain bound.\nConversation:\n" + json.dumps(snapshot, ensure_ascii=False))
        run.update(status="brainstorming", summary="Main brain is preparing the next planning round", updated_at=now())
        self.c.store.put("runs", run)
        job = self.c._job(run, "brainstorm", prompt, harness=draft["brain_harness"])
        job.update(brainstorm_id=draft["id"], brainstorm_revision=draft["revision"],
                   brainstorm_wait_deadline=time.time() + BRAINSTORM_WAIT_SECONDS)
        if draft.get("brain_worker_id"): job["brainstorm_preferred_worker"] = draft["brain_worker_id"]
        self.c.store.put("jobs", job)
        draft.update(active_job_id=job["id"], status="thinking")

    def create(self, body, action_context=None):
        if not isinstance(body, dict) or set(body) - {"project", "idea", "title", "brain_harness", "target_branch", "autopilot", "ci_autofix", "idempotency_key"}:
            raise ValueError("Unsupported brainstorm fields")
        project = identifier(body.get("project"), "project"); settings = self.c.project(project)
        from .projects import archived_projects
        if project in archived_projects(self.c): raise ValueError("This project is deleted; restore it from Trash first")
        idea = _text(body.get("idea"), "brainstorm idea", 12000)
        harness = body.get("brain_harness") or settings.get("planner_harness", "codex")
        if harness not in settings.get("allowed_harnesses", ["codex", "claude"]): raise ValueError("Main brain is not enrolled")
        autopilot = body.get("autopilot", False)
        if not isinstance(autopilot, bool): raise ValueError("autopilot must be boolean")
        ci_autofix = body.get("ci_autofix", settings.get("ci_autofix", True))
        if not isinstance(ci_autofix, bool): raise ValueError("ci_autofix must be boolean")
        target = body.get("target_branch")
        if target: target = branch_name(target)
        from .source_sync import select_source
        select_source(settings, {"target_branch": target})
        with self.c.lock, self.c.store.transaction():
            key, digest, prior = self._request("create", project, body)
            if prior: return prior
            draft_id = uid("brainstorm"); run_id = uid("run")
            draft = {"id": draft_id, "project": project, "title": _text(body.get("title") or idea.splitlines()[0][:120], "brainstorm title", 240),
                "brain_harness": harness, "autopilot": autopilot, "ci_autofix": ci_autofix, "target_branch": target, "revision": 0, "status": "thinking",
                "messages": [{"id": uid("message"), "role": "user", "text": idea, "created_at": now()}],
                "questions": [], "answers": {}, "plan": None, "brain_run_id": run_id, "active_job_id": None,
                "created_cards": [], "created_at": now(), "updated_at": now()}
            run = {"id": run_id, "project": project, "kind": "brainstorm", "execution_mode": "brainstorm", "brainstorm_id": draft_id,
                "status": "brainstorming", "idea": idea, "brain_harness": harness, "cycle": 0, "base_commit": None,
                "target_branch": target, "terminal_permissions": {"merge": False, "deploy": False}, "completion_action": "verify",
                "summary": "Brainstorming only; no implementation has been authorized", "created_at": now(), "updated_at": now()}
            self.c.store.put("runs", run); self._queue(draft); self._put(draft)
            response = self._public(draft); self._receipt(key, digest, response)
            self.c.store.event("brainstorm.created", {"draft_id": draft_id, "brain_harness": harness}, run_id)
            return response

    def message(self, draft_id, body):
        if not isinstance(body, dict) or set(body) - {"text", "answers", "revision", "idempotency_key"}:
            raise ValueError("Unsupported brainstorm message fields")
        text = _text(body.get("text", ""), "brainstorm message", 12000, empty=True)
        with self.c.lock, self.c.store.transaction():
            key, digest, prior = self._request("message", draft_id, body)
            if prior: return prior
            draft = self._raw(draft_id)
            if draft.get("status") == "committed":
                from .controller import Conflict
                if type(body.get("revision")) is not int or body["revision"] != draft["revision"]:
                    raise Conflict("Conversation changed; refresh before replying")
                if body.get("answers"): raise ValueError("The approved plan and answers are immutable; ask a read-only question")
                from .brainstorm_followups import queue
                draft = queue(self, draft, text) or draft
                self._put(draft)
                response = self._public(draft); self._receipt(key, digest, response)
                return response
            self._editable(draft, body)
            answers = _answers(draft["questions"], body.get("answers", {}))
            if not text and not answers: raise ValueError("Enter a message or answer a question")
            if len(draft["messages"]) >= 48: raise ValueError("This conversation reached its round limit; start a new brainstorm")
            draft["answers"].update(answers)
            draft["messages"].append({"id": uid("message"), "role": "user", "text": text, "answers": answers, "created_at": now()})
            draft["revision"] += 1
            self._queue(draft); self._put(draft)
            response = self._public(draft); self._receipt(key, digest, response)
            return response

    def update(self, draft_id, body):
        if not isinstance(body, dict) or set(body) - {"plan", "title", "target_branch", "autopilot", "ci_autofix", "revision", "idempotency_key"}:
            raise ValueError("Unsupported brainstorm settings")
        with self.c.lock, self.c.store.transaction():
            key, digest, prior = self._request("update", draft_id, body)
            if prior: return prior
            draft = self._raw(draft_id); self._editable(draft, body)
            if "plan" in body:
                draft["plan"] = validate_plan(body["plan"], draft["brain_harness"]) if body["plan"] is not None else None
                draft["status"] = "needs_plan"
            if "title" in body: draft["title"] = _text(body["title"], "title", 240)
            if "autopilot" in body:
                if not isinstance(body["autopilot"], bool): raise ValueError("autopilot must be boolean")
                draft["autopilot"] = body["autopilot"]
            if "ci_autofix" in body:
                if not isinstance(body["ci_autofix"], bool): raise ValueError("ci_autofix must be boolean")
                draft["ci_autofix"] = body["ci_autofix"]
            if "target_branch" in body:
                draft["target_branch"] = branch_name(body["target_branch"]) if body["target_branch"] else None
                from .source_sync import select_source
                select_source(self.c.project(draft["project"]), {"target_branch": draft["target_branch"]})
            draft["revision"] += 1
            draft["status"] = "ready" if self._ready_reason(draft) is None else "needs_answers" if draft["questions"] else "needs_plan"
            self._put(draft); response = self._public(draft); self._receipt(key, digest, response)
            return response

    def validate_response(self, draft, result):
        value = result.get("data", {}).get("brainstorm")
        value = decode_response(result["summary"] if value is None else value)
        if not isinstance(value, dict) or set(value) - {"summary", "questions", "plan"}: raise ValueError("Invalid main-brain structured response")
        questions = validate_questions(value.get("questions", []))
        old_questions = {question["id"]: question for question in draft["questions"]}
        if len([question for question in questions if question["id"] not in old_questions]) > 3:
            raise ValueError("Ask at most three new clarification questions per round")
        for question in questions:
            if question["id"] in old_questions and question != old_questions[question["id"]]:
                raise ValueError("A changed clarification must use a new question id")
        new_ids = {question["id"] for question in questions}
        questions = validate_questions([question for question in draft["questions"] if question["id"] not in new_ids] + questions)
        plan = validate_plan(value["plan"], draft["brain_harness"]) if value.get("plan") is not None else None
        from .adapters import redact
        summary = redact(_text(value.get("summary"), "brain response", 8000))
        return summary, questions, plan

    def complete(self, run, job):
        draft = self._raw(run["brainstorm_id"])
        if draft.get("active_job_id") != job["id"] or draft["revision"] != job.get("brainstorm_revision"):
            return
        result = job["result"]
        summary, questions, plan = self.validate_response(draft, result)
        retained = {}
        for question in questions:
            if question["id"] in draft["answers"]:
                try: retained.update(_answers([question], {question["id"]: draft["answers"][question["id"]]}))
                except ValueError: pass
        draft.update(questions=questions, answers=retained, plan=plan, active_job_id=None)
        message = {"id": uid("message"), "role": "assistant", "text": summary, "created_at": now(),
                   "job_id": job["id"], "worker_id": job.get("worker_id"), "session_id": result.get("session_id")}
        draft["messages"].append(message); draft["revision"] += 1
        if job.get("worker_id"): draft["brain_worker_id"] = job["worker_id"]
        draft["status"] = "ready" if self._ready_reason(draft) is None else "needs_answers" if questions else "needs_plan"
        git = result.get("data", {}).get("git", {})
        run.update(status="brainstorm_ready", base_commit=run.get("base_commit") or git.get("base_commit"), summary=summary, updated_at=now())
        self.c.store.put("runs", run); self._put(draft)
        self.c.store.event("brainstorm.round_completed", {"draft_id": draft["id"], "revision": draft["revision"], "questions": len(questions)}, run["id"])

    def failure(self, run, job):
        draft = self._raw(run["brainstorm_id"])
        if (draft.get("active_job_id") != job["id"] or draft["revision"] != job.get("brainstorm_revision")
                or run.get("status") == "cancelled" or draft.get("status") == "committed"): return
        if self._retry_infrastructure(run, job, draft): return
        draft.update(active_job_id=None, status="blocked", revision=draft["revision"] + 1, failed_job_id=job["id"])
        draft.pop("brain_worker_id", None)
        from .adapters import redact
        summary = redact(job.get("result", {}).get("summary", "The main-brain round did not finish"))[:1000]
        draft["messages"].append({"id": uid("message"), "role": "system", "source": "controller", "text": summary,
            "status": "failed", "job_id": job["id"], "created_at": now()})
        self._put(draft)
        run.update(status="blocked", summary=summary, updated_at=now()); self.c.store.put("runs", run)

    def _retry_infrastructure(self, run, job, draft):
        """Repeat only an unchanged read-only round with the chosen provider."""
        from .recovery import classify_failure
        policy = self.c.project(run["project"]).get("recovery", {})
        if isinstance(policy, dict) and policy.get("enabled") is False: return False
        if (job.get("stage") != "brainstorm" or run.get("kind") != "brainstorm"
                or job.get("run_id") != run["id"] or job.get("project") != draft["project"]
                or job.get("brainstorm_revision") != draft["revision"]
                or job.get("harness") != draft["brain_harness"]
                or job.get("attempt", 0) >= min(3, job.get("max_attempts", 1))
                or job.get("brainstorm_wait_deadline", 0) <= time.time()
                or self.c._work_block_reason(run)):
            return False
        format_retry = (job.get("result", {}).get("error") == "brainstorm_response_format"
                        and job.get("brainstorm_format_validated") is True
                        and job.get("brainstorm_format_repairs", 0) < 1)
        classification = classify_failure(job)
        safe = {"authentication", "quota", "model", "network", "runtime", "sandbox", "lease"}
        typed = classification.get("failure_kind") in safe
        timeout = job.get("result", {}).get("error") == "timeout" and classification.get("reason") == "timeout"
        if not format_retry and (classification.get("category") != "infrastructure" or not (typed or timeout)): return False
        self.c._retry(run, job, "brainstorm_format" if format_retry else "brainstorm_infrastructure", preserve_harness=True)
        if job.get("status") != "queued": return False
        if format_retry:
            job["brainstorm_format_repairs"] = job.get("brainstorm_format_repairs", 0) + 1
            job.setdefault("brainstorm_original_prompt", job["prompt"])
            job["prompt"] = job["brainstorm_original_prompt"] + FORMAT_CORRECTION
        job["recovery_not_before"] = time.time() + BRAINSTORM_RETRY_BACKOFF
        job["brainstorm_retry_reason"] = "structured_response_invalid" if format_retry else classification["reason"]
        job.pop("provider_started_at", None)
        job.pop("brainstorm_preferred_worker", None)
        self.c.store.put("jobs", job)
        run.update(status="brainstorming", summary="The main brain returned an invalid response format; retrying this read-only planning round once" if format_retry else "The selected main brain is temporarily unavailable; retrying the same planning round on an eligible machine", updated_at=now())
        self.c.store.put("runs", run)
        self.c.store.event("brainstorm.retry_queued", {"draft_id": draft["id"], "job_id": job["id"], "harness": draft["brain_harness"],
            "attempt": job["attempt"], "limit": min(3, job["max_attempts"]), "not_before": job["recovery_not_before"],
            "deadline": job["brainstorm_wait_deadline"], "reason": job["brainstorm_retry_reason"]}, run["id"])
        return True

    def _failed_round(self, draft):
        jobs = [job for job in self.c.store.all("jobs", draft["brain_run_id"])
                if job.get("stage") == "brainstorm" and job.get("brainstorm_id") == draft["id"]]
        return max(jobs, key=lambda job: job.get("created_at", ""), default=None)

    def _retry_reason(self, draft, job):
        if draft.get("status") != "blocked": return "Only a failed planning round can be retried"
        if len(draft.get("messages", [])) >= 48: return "This conversation reached its round limit; start a new brainstorm"
        if not job or job.get("status") not in {"failed", "blocked", "lost"}: return "No failed planning round is available"
        run = self.c.store.get("runs", draft["brain_run_id"])
        if not run or run.get("status") == "cancelled" or self.c._work_block_reason(run): return "This conversation is no longer available for planning"
        failure = job.get("result", {}).get("data", {}).get("failure", {})
        legacy_format = job.get("result", {}).get("summary") == "Invalid worker evidence: Expecting value: line 1 column 1 (char 0)"
        if (job.get("harness") != draft["brain_harness"] or job.get("result", {}).get("error") == "readonly_modified"
                or failure.get("category") in {"integrity", "authority"}
                or job.get("result", {}).get("summary", "").startswith("Invalid worker evidence:") and not legacy_format):
            return "Source or authority evidence requires owner investigation before another round"
        return None

    def retry(self, draft_id, body, action_context=None):
        if not isinstance(body, dict) or set(body) != {"revision", "idempotency_key"}: raise ValueError("Retry requires revision and idempotency_key")
        if not isinstance(action_context, dict) or action_context.get("owner") is not True:
            raise PermissionError("Only the owner may explicitly retry a failed planning round")
        from .controller import Conflict
        with self.c.lock, self.c.store.transaction():
            key, digest, prior = self._request("retry", draft_id, body)
            if prior: return prior
            draft = self._raw(draft_id); self._editable(draft, body)
            job = self._failed_round(draft); reason = self._retry_reason(draft, job)
            if reason: raise Conflict(reason)
            run = self.c.store.get("runs", draft["brain_run_id"])
            previous = job
            prompt = previous.get("brainstorm_original_prompt", previous["prompt"])
            # Explicit owner intent starts a new bounded round; the old attempt
            # ledger and its source evidence remain immutable.
            job = self.c._job(run, "brainstorm", prompt, harness=draft["brain_harness"],
                workspace_source={"source_context": previous.get("source_context")} if previous.get("source_context") else None)
            draft.update(revision=draft["revision"] + 1, active_job_id=job["id"], status="thinking")
            draft.pop("failed_job_id", None)
            job.update(brainstorm_id=draft["id"], brainstorm_revision=draft["revision"],
                       brainstorm_wait_deadline=time.time() + BRAINSTORM_WAIT_SECONDS,
                       brainstorm_retry_reason="explicit_retry", retry_of_job_id=previous["id"])
            self.c.store.put("jobs", job)
            run.update(status="brainstorming", summary="Retrying the same read-only planning round", updated_at=now())
            self.c.store.put("runs", run); self._put(draft)
            response = self._public(draft); self._receipt(key, digest, response)
            self.c.store.event("brainstorm.round_retry_requested", {"draft_id": draft_id, "job_id": job["id"],
                "revision": draft["revision"], "retry_of_job_id": previous["id"], "attempt": job["attempt"], "limit": min(3, job["max_attempts"])}, run["id"])
            return response

    def commit(self, draft_id, body, action_context=None):
        if not isinstance(body, dict) or set(body) != {"revision", "idempotency_key"}: raise ValueError("Commit requires revision and idempotency_key")
        if not isinstance(action_context, dict) or action_context.get("owner") is not True:
            raise PermissionError("Only an explicit owner action may add a brainstorm plan to To do")
        from .board import get_board
        board = get_board(self.c)
        with self.c.lock, self.c.store.transaction():
            key, digest, prior = self._request("commit", draft_id, body)
            if prior: return prior
            draft = self._raw(draft_id); self._editable(draft, body)
            reason = self._ready_reason(draft)
            if reason: raise ValueError(reason)
            cards = board._commit_brainstorm(draft, action_context)
            draft.update(status="committed", created_cards=[card["id"] for card in cards], revision=draft["revision"] + 1)
            self._put(draft)
            response = {"draft": self._public(draft), "created_cards": [board._public(card) for card in cards]}
            self._receipt(key, digest, response)
            self.c.store.event("brainstorm.committed", {"draft_id": draft_id, "card_ids": draft["created_cards"]}, draft["brain_run_id"])
            return response
