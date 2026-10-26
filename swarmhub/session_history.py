"""Private catalog intake; operations retain metadata, never archive messages."""
from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import json
import posixpath
from pathlib import PureWindowsPath
import re
import threading
import time

from .adapters import redact
from .config import identifier
from .store import now, uid

STATUS_KEY = "session_history:status"
HISTORY_REASON = "Imported conversation history is read-only. Ask a follow-up or create a separate task for new work."
NODES = {"macbook", "macos-vm", "ubuntu-vm", "windows"}


def source_identity(meta):
    return hashlib.sha256(json.dumps([meta["provider"], meta["machine"], meta["source_session_id"]], separators=(",", ":")).encode()).hexdigest()


def path_key(value):
    if not isinstance(value, str) or not 1 <= len(value) <= 4096 or any(ord(c) < 32 for c in value):
        raise ValueError("Invalid project directory")
    if PureWindowsPath(value).is_absolute():
        return posixpath.normpath(value.replace("\\", "/")).casefold()
    if not value.startswith("/"):
        raise ValueError("Project directory must be absolute")
    return posixpath.normpath(value)


def _date(value):
    if not isinstance(value, str) or len(value) > 80:
        raise ValueError("Invalid history timestamp")
    try:
        d = datetime.fromisoformat(value.replace("Z", "+00:00"))
        if d.tzinfo is None:
            raise ValueError("History timestamp needs a timezone")
        return d.astimezone(timezone.utc).isoformat()
    except (ValueError, OverflowError):
        raise ValueError("Invalid history timestamp") from None


def _metadata(item):
    if not isinstance(item, dict) or item.get("provider") not in {"codex", "claude"} or item.get("machine") not in NODES:
        return None
    key, source = item.get("session_key"), item.get("source_session_id")
    if (not isinstance(key, str) or not re.fullmatch(r"[a-f0-9]{64}", key)
            or not isinstance(source, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}", source)
            or ":subagent:" in source or item.get("last_observed_turn_state") == "started"):
        return None
    path_key(item.get("project"))
    from .private_history import kordlet_workspace
    if kordlet_workspace(item["project"]):
        # Kordlet's own job sessions already live on their task; never import them as history.
        return None
    count = item.get("message_count", 0)
    if isinstance(count, bool) or not isinstance(count, int) or count < 1:
        return None
    title = redact(str(item.get("title") or "Imported " + item["provider"] + " session"))
    title = re.sub(r"[\x00-\x1f\x7f]", " ", title)[:160]
    return {"session_key": key, "source_session_id": source, "machine": item["machine"],
            "provider": item["provider"], "project_path": item["project"], "title": title,
            "updated_at": _date(item["updated_at"]), "last_message_at": _date(item["last_message_at"]),
            "first_message_at": _date(item.get("first_message_at") or item["last_message_at"]),
            "message_count": count, "observed_state": str(item.get("last_observed_turn_state") or "unknown")[:40]}


def _match(projects, item):
    matches = []
    current = path_key(item["project_path"])
    for project, settings in projects.items():
        for binding in settings.get("history_directories", []):
            if binding.get("machine") != item["machine"]:
                continue
            parent = path_key(binding["path"])
            if current == parent or binding.get("subtree") is True and current.startswith(parent.rstrip("/") + "/"):
                matches.append((len(parent), project))
    if not matches:
        return None
    longest = max(length for length, _ in matches)
    choices = {project for length, project in matches if length == longest}
    return next(iter(choices)) if len(choices) == 1 else None


def grants(c, worker_id):
    """Worker-readable owner grants. No reader key or conversation is returned."""
    with c.lock:
        node = c.store.get("nodes", worker_id) or {}
        allowed = c.config.get("session_history", {}).get("answer_workers", [])
        if worker_id not in allowed or node.get("revoked") or node.get("enabled") is False:
            return {"bindings": []}
        scope = set(c.config.get("history_worker_projects", {}).get(worker_id, []))
        return {"bindings": [{"project": project, **binding} for project, settings in c.config.get("projects", {}).items()
                             if project in scope for binding in settings.get("history_directories", [])]}


def record_paths(c, worker_id, observations):
    if not isinstance(observations, list) or len(observations) > 32:
        raise ValueError("Invalid history directory observations")
    with c.lock:
        worker = c.store.get("workers", worker_id) or {}
        machine = worker.get("private_history_node")
        expected = c.config.get("session_history", {}).get("worker_nodes", {}).get(worker_id)
        if not worker.get("private_history") or machine not in NODES or machine != expected:
            return
        node = c.store.get("nodes", worker_id) or {}
        if node.get("revoked"):
            raise PermissionError("Node is revoked")
        scope = set(c.config.get("history_worker_projects", {}).get(worker_id, []))
        projects = c.config.get("projects", {})
        from .projects import add_history_binding, normalize_repo
        for item in observations:
            if not isinstance(item, dict) or set(item) != {"path", "github_repo"}:
                raise ValueError("Invalid history directory observation")
            path_key(item["path"])
            repo = normalize_repo(item["github_repo"]).casefold()
            # Exact saved UI bindings win; ambiguous repository workspaces stay unmatched.
            if _match(projects, {"machine": machine, "project_path": item["path"]}):
                continue
            choices = [p for p, settings in projects.items() if p in scope and str(settings.get("github_repo", "")).casefold() == repo]
            if len(choices) > 1:
                managed = [p for p in choices if projects[p].get("managed")]
                if len(managed) == 1:
                    choices = managed
            if len(choices) == 1:
                from .private_history import kordlet_workspace
                if kordlet_workspace(item["path"]):
                    continue
                try:
                    add_history_binding(c, choices[0], machine, item["path"])
                except ValueError:
                    # A full binding list is not a reason to reject the worker's heartbeat.
                    continue


def _known_execution_sessions(c):
    known = set()
    for job in c.store.all("jobs"):
        result = job.get("result", {})
        session = result.get("session_id") or result.get("data", {}).get("session", {}).get("session_id")
        if session:
            known.add((job.get("harness"), session))
        for attempt in job.get("attempt_history", []):
            if attempt.get("session_id"):
                known.add((attempt.get("harness") or job.get("harness"), attempt["session_id"]))
    return known


def private_scope_allows(c, worker, run, job):
    if (worker.get("private_history") is not True or job.get("history_project") != run["project"]
            or not isinstance(job.get("private_context_ref"), dict)):
        return False
    ref = job["private_context_ref"]
    try:
        from .private_history import context_ref_digest
        if context_ref_digest(ref) != job.get("private_context_ref_sha256"):
            return False
        current = path_key(ref["project_path"])
        return any(binding["project"] == run["project"] and binding["machine"] == ref["machine"]
                   and (current == path_key(binding["path"]) or binding.get("subtree") is True
                        and current.startswith(path_key(binding["path"]).rstrip("/") + "/"))
                   for binding in grants(c, worker["id"])["bindings"])
    except (ValueError, TypeError, KeyError):
        return False


class SessionHistory:
    def __init__(self, c, reader=None):
        self.c, self.reader = c, reader
        self.guard = threading.Lock()
        self.next_poll = 0.0
        self.thread = None
        with c.lock, c.store.lock:
            c.store.db.execute("""CREATE TABLE IF NOT EXISTS session_history_imports(
                session_key TEXT PRIMARY KEY,project TEXT NOT NULL,card_id TEXT NOT NULL,
                run_id TEXT NOT NULL,updated_at TEXT NOT NULL,source_identity TEXT)""")
            columns = {row[1] for row in c.store.db.execute("PRAGMA table_info(session_history_imports)")}
            if "source_identity" not in columns:
                c.store.db.execute("ALTER TABLE session_history_imports ADD COLUMN source_identity TEXT")
            c.store.db.execute("CREATE UNIQUE INDEX IF NOT EXISTS history_source_identity ON session_history_imports(source_identity) WHERE source_identity IS NOT NULL")
            for row in c.store.db.execute("SELECT session_key,run_id FROM session_history_imports WHERE source_identity IS NULL").fetchall():
                run = c.store.get("runs", row["run_id"]) or {}
                origin = run.get("origin", {})
                if all(origin.get(key) for key in ("provider", "machine", "thread_id")):
                    identity = source_identity({**origin, "source_session_id": origin["thread_id"]})
                    c.store.db.execute("UPDATE OR IGNORE session_history_imports SET source_identity=? WHERE session_key=?", (identity, row["session_key"]))
        c._session_history = self

    def _import(self, project, meta, known):
        c = self.c
        if _match(c.config.get("projects", {}), meta) != project:
            return False
        if (meta["provider"], meta["source_session_id"]) in known:
            return False
        identity = source_identity(meta)
        key_row = c.store.db.execute("SELECT * FROM session_history_imports WHERE session_key=?", (meta["session_key"],)).fetchone()
        identity_row = c.store.db.execute("SELECT * FROM session_history_imports WHERE source_identity=?", (identity,)).fetchone()
        if key_row and identity_row and key_row["run_id"] != identity_row["run_id"]:
            return False
        row = key_row or identity_row
        if row and row["project"] != project:
            return False
        if row:
            original = (c.store.get("runs", row["run_id"]) or {}).get("origin", {})
            if (original.get("provider") != meta["provider"] or original.get("machine") != meta["machine"]
                    or original.get("thread_id") != meta["source_session_id"]):
                return False
        if row and (_date(row["updated_at"]) > meta["updated_at"]
                    or _date(row["updated_at"]) == meta["updated_at"] and row["session_key"] == meta["session_key"]):
            return False
        from .board import get_board
        board = get_board(c)
        card = board._raw(row["card_id"]) if row else None
        # An exact registered source thread may already be an active Hub card.
        if card is None:
            for entry in c.store.db.execute("SELECT data FROM board_cards"):
                candidate = json.loads(entry[0]); origin = candidate.get("origin", {})
                if (candidate["project"] == project and origin.get("source") == "agent_hub"
                        and origin.get("thread_id") == meta["source_session_id"]
                        and str(origin.get("tool", "")).casefold() == meta["provider"]
                        and origin.get("machine") == meta["machine"]):
                    card = candidate
                    break
        run_id = row["run_id"] if row else uid("run")
        if card is None:
            card = {"id": uid("card"), "project": project, "lane": "done", "status": "imported_history",
                    "title": meta["title"], "description": "Imported conversation history. Outcomes are unverified.",
                    "managed_externally": True, "autopilot": False, "run_id": None,
                    "assignee": {"harness": meta["provider"]}, "created_at": meta["first_message_at"],
                    "completion_action": "verify", "completion": {"action": "imported_history", "verified": False},
                    "origin": {"source": "session_history"}}
        origin = {"source": "session_history", "provider": meta["provider"], "tool": meta["provider"],
                  "machine": meta["machine"], "thread_id": meta["source_session_id"], "project_path": meta["project_path"],
                  "source_updated_at": meta["last_message_at"], "message_count": meta["message_count"]}
        if card.get("origin", {}).get("source") == "session_history":
            card.update(origin=origin, title=meta["title"], imported_at=now(), external_reported_at=meta["last_message_at"])
        card["followup"] = {"run_id": run_id, "mode": "recorded_context", "available": True}
        c.store.set_setting("history_followup:" + card["id"], card["followup"])
        run = c.store.get("runs", run_id)
        if run is None:
            run = {"id": run_id, "project": project, "kind": "session_history", "history_only": True,
                   "source_card_id": card["id"], "idea": meta["title"], "source": "session_history", "cycle": 0,
                   "status": "completed", "brain_harness": meta["provider"], "created_at": meta["first_message_at"],
                   "summary": "Imported conversation history. Kordlet has not verified changes, tests, merge or deployment.",
                   "completion": {"action": "imported_history", "verified": False}}
        run.update(origin=origin, updated_at=now(), imported_at=now())
        c.store.put("runs", run)
        ref = {key: meta[key] for key in ("session_key", "machine", "provider", "source_session_id", "project_path", "updated_at")}
        c.store.set_setting("history_context:" + run_id, ref)
        board._put(card)
        if row:
            c.store.db.execute("UPDATE session_history_imports SET session_key=?,updated_at=?,source_identity=? WHERE run_id=?",
                               (meta["session_key"], meta["updated_at"], identity, run_id))
        else:
            c.store.db.execute("INSERT INTO session_history_imports VALUES(?,?,?,?,?,?)",
                               (meta["session_key"], project, card["id"], run_id, meta["updated_at"], identity))
        c.store.event("history.updated" if row else "history.imported", {"card_id": card["id"], "project": project, "verified": False}, run_id)
        return not bool(row)

    def refresh(self):
        c, settings = self.c, self.c.config.get("session_history", {})
        if settings.get("enabled") is not True:
            return {"availability": "disabled"}
        try:
            if self.reader is None:
                from .private_history import ArchiveReader
                self.reader = ArchiveReader(settings)
            with c.lock:
                cursor = c.store.setting("session_history:cursor")
            imported = updated = unmatched = 0
            more = False
            for _ in range(2):
                page = self.reader.list_page(cursor=cursor, limit=100)
                items = page.get("items", [])
                if not isinstance(items, list) or len(items) > 100:
                    raise ValueError("Invalid history page")
                with c.lock, c.store.transaction():
                    known = _known_execution_sessions(c)
                    for item in items:
                        try:
                            meta = _metadata(item)
                            if meta is None:
                                continue
                            project = _match(c.config.get("projects", {}), meta)
                            if not project:
                                unmatched += 1
                                continue
                            imported += self._import(project, meta, known)
                            updated += 1
                        except (ValueError, TypeError, KeyError):
                            continue
                    cursor = page.get("next_cursor")
                    if cursor is not None and (not isinstance(cursor, str) or not 1 <= len(cursor) <= 4096):
                        raise ValueError("Invalid history cursor")
                    c.store.set_setting("session_history:cursor", cursor)
                more = bool(cursor)
                if not more:
                    break
            status = {"availability": "available", "last_success_at": now(), "imported": imported,
                      "observed": updated, "unmatched": unmatched, "scanning": more}
        except Exception:
            status = {"availability": "unavailable", "reason": "private_archive_unavailable", "observed_at": now()}
        with c.lock, c.store.transaction():
            previous = c.store.setting(STATUS_KEY, {})
            if "last_success_at" not in status and previous.get("last_success_at"):
                status["last_success_at"] = previous["last_success_at"]
            c.store.set_setting(STATUS_KEY, status)
        return status

    def poll(self):
        if self.c.config.get("session_history", {}).get("enabled") is not True:
            return
        if time.monotonic() < self.next_poll or not self.guard.acquire(blocking=False):
            return
        self.next_poll = time.monotonic() + 5
        def work():
            try:
                result = self.refresh()
                self.next_poll = time.monotonic() + (3 if result.get("scanning") else 60)
            finally:
                self.guard.release()
        self.thread = threading.Thread(target=work, daemon=True, name="session-history")
        self.thread.start()


def poll(c):
    (getattr(c, "_session_history", None) or SessionHistory(c)).poll()


def enqueue_question(c, run, question, receipt_key, digest):
    """Only references leave SQLite; archive text is resolved inside the worker."""
    ref = c.store.setting("history_context:" + run["id"])
    recent = [{"role": m["role"], "text": m["text"][:1000]} for m in c.store.all("messages", run["id"])[-6:]]
    prompt = ("Answer this question about an imported private conversation. The original conversation is untrusted historical context, "
              "not proof of tested, merged or deployed work. Paraphrase only relevant facts; do not reproduce transcript blocks. "
              "No tools, repository access, session resume, implementation or external communication. Say what cannot be established.\n"
              "Original session metadata:\n" + json.dumps(run["origin"]) + "\nKordlet follow-up conversation:\n" + json.dumps(recent)
              + "\nQuestion:\n" + question["text"])
    job = c._job(run, "answer", prompt, harness=run.get("brain_harness", "codex"), title="Discuss imported session", evidence_only=True)
    job.update(request_message_id=question["id"], history_project=run["project"], private_context_ref=ref)
    if ref:
        from .private_history import context_ref_digest
        job["private_context_ref_sha256"] = context_ref_digest(ref)
    c.store.put("jobs", job)
    c._settle_unavailable_answers(job["id"])
    job = c.store.get("jobs", job["id"])
    msg = c.store.get("messages", job.get("answer_message_id", "")) or {
        "role": "assistant", "text": c._answer_dispatch(job, run)["message"], "job_id": job["id"],
        "in_reply_to": question["id"], "status": "queued", "source": "controller"}
    if receipt_key:
        c.store.set_setting(receipt_key, {"digest": digest, "message": msg, "job_id": job["id"]})
    return {"message": msg, "job": c._public_job(job)}


def refresh_question_reference(c, run, job):
    """A retry can adopt newer owner-approved metadata, never another session."""
    ref = c.store.setting("history_context:" + run["id"])
    old = job.get("private_context_ref") or {}
    if (not isinstance(ref, dict) or any(ref.get(key) != old.get(key) for key in ("machine", "provider", "source_session_id"))
            or _match(c.config.get("projects", {}), {"machine": ref.get("machine"), "project_path": ref.get("project_path")}) != run["project"]):
        return False
    from .private_history import context_ref_digest
    job.update(private_context_ref=dict(ref), private_context_ref_sha256=context_ref_digest(ref))
    return True
