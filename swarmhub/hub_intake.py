"""Read-only intake of existing Agent Hub work into externally managed cards.

The agent hub remains authoritative. Imported cards never create runs, leases, models,
merges or deployments. Only an owner-enrolled exact project mapping admits data.
"""
from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import json
import math
import posixpath
import re
import threading
import time

from .adapters import redact, run_process
from .board import get_board
from .config import identifier, commands
from .store import now, uid

MAX_BYTES = 4 * 1024 * 1024
MAX_ROWS = 10000
STATUS_KEY = "hub_intake:status"
EXTERNAL_REASON = "Managed by the original Agent Hub session. Update or finish the task there; Kordlet observes it without launching duplicate work."
STATUSES = {"queued", "active", "blocked", "failed", "done", "completed", "cancelled"}
STAGES = {"plan", "implement", "test", "review"}


class IntakeError(ValueError):
    pass


def _date(value):
    if not isinstance(value, str) or len(value) > 80:
        raise ValueError("Invalid hub timestamp")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        if parsed.tzinfo is None:
            raise ValueError("Hub timestamps require a timezone")
        return parsed.astimezone(timezone.utc)
    except (ValueError, OverflowError):
        raise ValueError("Invalid hub timestamp") from None


def _text(value, limit):
    if not isinstance(value, str):
        return ""
    value = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", value[:limit * 2])
    value = re.sub(r"[\x00-\x08\x0b-\x1f\x7f]", "", value)
    value = re.sub(r"-----BEGIN [^-]*PRIVATE KEY-----.*?(?:-----END [^-]*PRIVATE KEY-----|$)", "[redacted private key]", value, flags=re.S)
    return redact(value)[:limit]


def _ref(value, limit=200):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9_./:-]{1," + str(limit) + "}", value):
        return None
    if value.startswith(("http:", "https:")):
        return None
    return value


def _settings(controller):
    value = controller.config.get("hub_intake", {})
    if not isinstance(value, dict) or not isinstance(value.get("enabled", False), bool):
        raise IntakeError("invalid_configuration")
    if not value.get("enabled", False):
        return None
    command = value.get("command")
    try:
        commands([command])
        if any(arg in {"transcripts", "send", "claim", "complete", "release", "task-create", "task-update",
                       "resource-acquire", "resource-release", "heartbeat", "register", "ack"} for arg in command):
            raise ValueError("The prefix may not contain a hub action")
        since = _date(value.get("since"))
        project_map = value.get("project_map", {})
        auto_map = value.get("auto_map_projects", False)
        if (not isinstance(auto_map, bool) or not isinstance(project_map, dict) or len(project_map) > 100
                or not project_map and not auto_map):
            raise ValueError("Exact mappings or explicit automatic mapping opt-in are required")
        for source, target in project_map.items():
            if not isinstance(source, str) or not 1 <= len(source) <= 4096 or any(ord(char) < 32 for char in source):
                raise ValueError("Invalid hub project mapping")
            identifier(target, "mapped project")
        interval = value.get("interval_s", 30)
        timeout = value.get("timeout_s", 20)
        maximum = value.get("max_tasks_per_poll", 50)
        for number in (interval, timeout, maximum):
            if isinstance(number, bool) or not isinstance(number, (int, float)) or not math.isfinite(number):
                raise ValueError("Invalid intake bound")
        return {"command": list(command), "since": since, "project_map": dict(project_map),
                "auto_map_projects": auto_map, "interval_s": min(3600, max(15, interval)), "timeout_s": min(25, max(1, timeout)),
                "maximum": min(100, max(1, int(maximum)))}
    except (ValueError, TypeError, KeyError, OverflowError):
        raise IntakeError("invalid_configuration") from None


def _project_target(source, settings, projects):
    """Map data only, with explicit mapping precedence and no fuzzy guesses."""
    if source in settings["project_map"]:
        target = settings["project_map"][source]
        return (target, None) if projects.get(target, {}).get("managed") else (None, "unmatched")
    if not settings["auto_map_projects"]:
        return None, "unmatched"
    if not isinstance(source, str) or not 1 <= len(source) <= 4096 or any(ord(char) < 32 for char in source):
        return None, "unmatched"
    # URLs, credentials and query strings are never source identity shortcuts.
    if "://" in source or any(char in source for char in "?@#"):
        return None, "unmatched"
    candidates = [(project_id, project.get("github_repo")) for project_id, project in projects.items()
                  if project.get("managed") is True and isinstance(project.get("github_repo"), str)
                  and re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", project["github_repo"])]
    canonical = [project_id for project_id, repo in candidates if source.casefold() == repo.casefold()]
    if canonical:
        return (canonical[0], None) if len(canonical) == 1 else (None, "ambiguous")
    if re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", source.rstrip("/")):
        return None, "unmatched"  # A different canonical repository is not a basename alias.
    normalized = posixpath.normpath(source.replace("\\", "/"))
    basename = posixpath.basename(normalized).casefold()
    if basename in {"", ".", ".."} or not re.fullmatch(r"[a-z0-9_.-]+", basename):
        return None, "unmatched"
    matches = [project_id for project_id, repo in candidates if repo.rsplit("/", 1)[1].casefold() == basename]
    return (matches[0], None) if len(matches) == 1 else (None, "ambiguous" if matches else "unmatched")


class HubIntake:
    def __init__(self, controller):
        self.c = controller
        self.guard = threading.Lock()
        self.next_poll = 0.0
        self.thread = None
        with self.c.lock, self.c.store.lock:
            self.c.store.db.execute("""CREATE TABLE IF NOT EXISTS hub_intake_origins(
                task_id TEXT PRIMARY KEY,card_id TEXT NOT NULL,project TEXT NOT NULL,
                source_updated_at TEXT NOT NULL,fingerprint TEXT NOT NULL,imported_at TEXT NOT NULL)""")
        controller._hub_intake = self

    def _read(self, settings, action):
        if action not in {"tasks", "agents"}:
            raise IntakeError("forbidden_read")
        chunks = []
        length = 0
        def line(channel, value):
            nonlocal length
            if channel == "stdout":
                length += len(value.encode("utf-8")) + 1
                if length <= MAX_BYTES:
                    chunks.append(value)
        try:
            result = run_process([*settings["command"], action], self.c.artifacts_dir.parent,
                timeout_s=settings["timeout_s"], on_line=line, max_bytes=MAX_BYTES)
            if result["returncode"] or result["error"]:
                raise IntakeError("hub_unavailable")
            if length > MAX_BYTES:
                raise IntakeError("response_limit")
            value = json.loads("\n".join(chunks))
            if not isinstance(value, list) or len(value) > MAX_ROWS:
                raise IntakeError("invalid_response")
            return value
        except IntakeError:
            raise
        except (OSError, ValueError, TypeError):
            raise IntakeError("hub_unavailable") from None

    def _record_status(self, availability, **fields):
        with self.c.lock, self.c.store.transaction():
            previous = self.c.store.setting(STATUS_KEY, {})
            status = {"enabled": True, "availability": availability, "observed_at": now(), **fields}
            if availability == "available":
                status["last_success_at"] = status["observed_at"]
            elif previous.get("last_success_at"):
                status["last_success_at"] = previous["last_success_at"]
            self.c.store.set_setting(STATUS_KEY, status)
            if (availability, fields.get("reason")) != (previous.get("availability"), previous.get("reason")):
                self.c.store.event("hub_intake." + availability, {"reason": fields.get("reason")})
            return status

    @staticmethod
    def _normalize(task, agents, project, previous=None):
        task_id = identifier(task.get("id"), "hub task")
        if not task_id.startswith("task-") or task.get("status") not in STATUSES:
            raise ValueError("Unknown hub task shape")
        source_updated = _date(task.get("updated_at", task.get("created_at")))
        created = _date(task.get("created_at"))
        agent_id = _ref(task.get("owner") or task.get("created_by"), 160)
        agent = agents.get(agent_id, {})
        creator_id = _ref(task.get("created_by"), 160)
        creator_tool = str(agents.get(creator_id, {}).get("tool", "")).lower()
        source = task.get("origin", {})
        source = source.get("source") if isinstance(source, dict) else source
        tool = _text(agent.get("tool"), 80)
        if (creator_tool.startswith(("swarmhub", "kordlet")) or (creator_id or "").startswith("kordlet-")
                or tool.lower().startswith(("swarmhub", "kordlet")) or (agent_id or "").startswith("kordlet-")
                or str(task.get("project", "")).casefold() in {"swarmhub", "kordlet"}
                or isinstance(source, str) and source in {"swarmhub", "kordlet"}):
            return None
        progress = _text(task.get("note", ""), 4000)
        first, _, rest = progress.partition("\n")
        match = re.fullmatch(r"Stage: (plan|implement|test|review)", first)
        stage = match[1] if match else None
        if match:
            progress = rest
        source_status = task["status"]
        if source_status == "queued":
            lane, status, stage = "backlog", "idle", None
        elif source_status in {"done", "completed"}:
            lane, status = "done", "externally_reported"
            stage = stage or (previous or {}).get("external_stage")
        elif source_status == "active":
            lane = stage or (previous or {}).get("external_stage") or "implement"
            stage = lane
            status = {"plan": "planning", "implement": "implementing", "test": "testing", "review": "reviewing"}[lane]
        else:
            stage = stage or (previous or {}).get("external_stage") or "implement"
            lane, status = stage, source_status
        claim = task.get("claim") if isinstance(task.get("claim"), dict) else {}
        machine = _ref(claim.get("machine") or agent.get("machine"), 160)
        origin = {"source": "agent_hub", "task_id": task_id, "agent_id": agent_id, "machine": machine,
                  "tool": tool or None, "thread_id": _ref(agent.get("thread")),
                  "task_reference": "tasks/" + task_id + "/task.json",
                  "task_show_argv": ["task-show", "--task", task_id]}
        harness = "codex" if tool in {"codex", "codex-subagent"} else "claude" if tool in {"claude", "claude-code", "claude-subagent"} else None
        card = {"project": project, "title": _text(task.get("title"), 240).strip() or "External Agent Hub task",
                "description": _text(task.get("description"), 12000), "lane": lane, "status": status,
                "assignee": {"harness": harness} if harness else {}, "autopilot": False, "run_id": None,
                "target_branch": None, "completion_action": "verify", "revision": 0, "origin": origin,
                "managed_externally": True, "read_only": True, "external_status": source_status,
                "external_stage": stage, "external_progress": progress, "external_reported_at": source_updated.isoformat(),
                "summary": ("Externally reported completion; Kordlet has not verified this work. " if lane == "done" else
                            "External Agent Hub progress; managed by the original session. ") + progress[:3000],
                "created_at": created.isoformat(), "created_by": "agent_hub_intake",
                "terminal_permissions": {"merge": False, "deploy": False}}
        if lane == "done":
            card["completion"] = {"action": "externally_reported", "verified": False, "reported_at": source_updated.isoformat()}
        return card

    def refresh(self):
        """Bounded synchronous read, called by poll's background thread or tests."""
        try:
            settings = _settings(self.c)
            if settings is None:
                return {"enabled": False, "availability": "disabled"}
            # These are the only agent hub operations. They run outside controller and
            # SQLite locks, and are fixed read-only commands with no shell.
            tasks = self._read(settings, "tasks")
            agent_rows = self._read(settings, "agents")
            agents = {row["id"]: row for row in agent_rows if isinstance(row, dict) and isinstance(row.get("id"), str)}
            with self.c.lock:
                projects = {key: dict(value) for key, value in self.c.config.get("projects", {}).items()}
            candidates = []
            unmatched = ambiguous = 0
            for task in tasks:
                if not isinstance(task, dict) or not isinstance(task.get("project"), str):
                    continue
                try:
                    if _date(task.get("updated_at", task.get("created_at"))) < settings["since"]:
                        continue
                    target, reason = _project_target(task["project"], settings, projects)
                    if not target:
                        ambiguous += reason == "ambiguous"
                        unmatched += reason == "unmatched"
                        continue
                    candidates.append((task, target))
                except ValueError:
                    continue
            # Oldest first prevents a busy stream of new tasks starving history;
            # unchanged rows do not consume the bounded import budget.
            candidates.sort(key=lambda item: item[0].get("updated_at", item[0].get("created_at", "")))
            imported = updated = skipped = 0
            board = get_board(self.c)
            with self.c.lock, self.c.store.transaction():
                for task, project in candidates:
                    if imported + updated >= settings["maximum"]:
                        break
                    if not self.c.config.get("projects", {}).get(project, {}).get("managed"):
                        skipped += 1
                        continue
                    try:
                        task_id = identifier(task.get("id"), "hub task")
                        origin = self.c.store.db.execute("SELECT * FROM hub_intake_origins WHERE task_id=?", (task_id,)).fetchone()
                        previous = board._raw(origin["card_id"]) if origin else None
                        card = self._normalize(task, agents, project, previous)
                        if card is None or origin and (origin["project"] != project or _date(card["external_reported_at"]) < _date(origin["source_updated_at"])):
                            skipped += 1
                            continue
                        fingerprint = hashlib.sha256(json.dumps(card, sort_keys=True).encode()).hexdigest()
                        if origin and origin["fingerprint"] == fingerprint:
                            continue
                        card["id"] = origin["card_id"] if origin else uid("card")
                        board._put(card)
                        self.c.store.db.execute("""INSERT INTO hub_intake_origins VALUES(?,?,?,?,?,?)
                            ON CONFLICT(task_id) DO UPDATE SET source_updated_at=excluded.source_updated_at,fingerprint=excluded.fingerprint""",
                            (task["id"], card["id"], project, card["external_reported_at"], fingerprint, now()))
                        self.c.store.event("card.external_updated" if origin else "card.external_imported",
                            {"card_id": card["id"], "task_id": task["id"], "lane": card["lane"], "external_status": card["external_status"], "verified": False})
                        updated += bool(origin)
                        imported += not bool(origin)
                    except (ValueError, KeyError, TypeError):
                        skipped += 1
            return self._record_status("available", imported=imported, updated=updated, skipped=skipped,
                                       unmatched=unmatched, ambiguous=ambiguous)
        except IntakeError as exc:
            return self._record_status("unavailable", reason=str(exc))
        except Exception:
            # Operational metadata never contains raw CLI output, paths or tokens.
            return self._record_status("unavailable", reason="intake_failed")

    def poll(self):
        try:
            settings = _settings(self.c)
        except IntakeError:
            return self._record_status("unavailable", reason="invalid_configuration")
        if settings is None:
            return {"enabled": False, "availability": "disabled"}
        if time.monotonic() < self.next_poll or not self.guard.acquire(blocking=False):
            return {"enabled": True, "availability": "pending"}
        self.next_poll = time.monotonic() + settings["interval_s"]
        def work():
            try:
                self.refresh()
            finally:
                self.guard.release()
        self.thread = threading.Thread(target=work, name="hub-intake", daemon=True)
        self.thread.start()
        return {"enabled": True, "availability": "pending"}


def poll(controller):
    """Maintenance hook: start a read without blocking controller request work."""
    intake = getattr(controller, "_hub_intake", None) or HubIntake(controller)
    return intake.poll()
