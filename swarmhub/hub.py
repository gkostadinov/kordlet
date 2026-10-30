"""Bridge to an existing agent hub, which stays authoritative, through its bounded launcher."""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import uuid
from contextlib import contextmanager

from .procs import NO_WINDOW, console_python


class HubError(RuntimeError):
    """A hub operation failed; mutations can have an unknown outcome and are never retried."""


@contextmanager
def _receipt_lock(path):
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(str(path) + ".lock", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        if os.name == "nt":
            import msvcrt
            os.write(fd, b"0"); os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    except OSError:
        raise HubError("Hub registration receipt is busy or unavailable; no mutation retried") from None
    finally:
        os.close(fd)


def _save_receipt(path, value):
    temporary = path.with_name(path.name + "." + uuid.uuid4().hex + ".tmp")
    fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            json.dump(value, stream); stream.flush(); os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def _identifier(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,159}", value):
        raise ValueError("Invalid hub agent ID")
    return value


def _bounded(value, limit):
    if not isinstance(value, str) or not value or len(value) > limit or "\x00" in value:
        raise ValueError("Invalid hub field")
    return value


class HubBridge:
    def __init__(self, launcher, agent_id=None):
        self.launcher = str(Path(launcher).expanduser().resolve())
        self.agent_id = _identifier(agent_id) if agent_id else None
        self._owned = set()

    def _run(self, *args):
        # No shell, arbitrary command templates, retries, or transcript access.
        try:
            process = subprocess.run([console_python(), self.launcher, *args], creationflags=NO_WINDOW, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                     encoding="utf-8", timeout=25, check=False)
        except (OSError, UnicodeError, subprocess.TimeoutExpired):
            raise HubError("Hub unavailable; operation outcome may be unknown. Inspect before retrying.") from None
        if process.returncode:
            text = (process.stderr or "").lower()
            category = "access denied" if "operation not permitted" in text or "permission denied" in text or "permissionerror" in text else "transport unavailable" if "timed out" in text or "connection" in text else "command rejected"
            raise HubError("Hub " + category + "; no automatic mutation retry. Inspect hub state before retrying.")
        if len(process.stdout) > 4 * 1024 * 1024:
            raise HubError("Hub response exceeded the bridge limit")
        try:
            result = json.loads(process.stdout)
        except (ValueError, UnicodeError):
            raise HubError("Hub returned invalid JSON; inspect state before retrying mutations.") from None
        if not isinstance(result, (dict, list)) or isinstance(result, dict) and "error" in result:
            raise HubError("Hub returned an invalid response")
        return result

    def _agent(self):
        if not self.agent_id:
            raise HubError("Register a unique hub session before modifying shared state")
        return self.agent_id

    def snapshot(self):
        agents = self._run("agents")
        tasks = self._run("tasks")
        if not isinstance(agents, list) or not isinstance(tasks, list):
            raise HubError("Invalid hub discovery response")
        def compact(rows, keys, limit):
            output = []
            for row in rows:
                if not isinstance(row, dict):
                    continue
                item = {key: row[key][:320] if isinstance(row[key], str) else row[key]
                        for key in keys if key in row and isinstance(row[key], (str, int, float, bool, type(None)))}
                output.append(item)
                if len(output) >= limit:
                    break
            return output
        active = [row for row in agents if isinstance(row, dict) and row.get("recent") is True]
        open_tasks = [row for row in tasks if isinstance(row, dict) and row.get("status") not in ("done", "cancelled")]
        return {"agents": compact(active, ("id", "machine", "tool", "status", "recent", "heartbeat_at", "heartbeat_age_seconds", "project"), 100),
                "tasks": compact(open_tasks, ("id", "title", "project", "status", "owner", "assigned_to", "updated_at"), 100)}

    def register(self, project, thread):
        if self.agent_id:
            raise HubError("Bridge already has a session; do not register it twice")
        result = self._run("register", "--tool", "swarmhub", "--project", _bounded(project, 4096), "--thread", _bounded(thread, 200))
        if not isinstance(result, dict):
            raise HubError("Invalid hub registration response")
        self.agent_id = _identifier(result.get("id"))
        return self.agent_id

    def register_persistent(self, project, thread, receipt_path):
        """Prepare one intent, reconcile it read-only, and publish at most once.

        A lost response is never permission to register again. The exact intended
        agent ID and thread are durable before publication, so a restart can find
        the already-published registration without creating another session.
        """
        project, thread = _bounded(project, 4096), _bounded(thread, 200)
        path = Path(receipt_path).expanduser().absolute()
        with _receipt_lock(path):
            if path.exists():
                if path.is_symlink() or path.stat().st_size > 16384 or os.name == "posix" and path.stat().st_mode & 0o077:
                    raise HubError("Hub registration receipt must be a private regular file")
                record = json.loads(path.read_text(encoding="utf-8"))
                if record.get("version") != 1 or record.get("project") != project or record.get("phase") not in {"prepared", "intent", "confirmed"}:
                    raise HubError("Hub registration receipt requires inspection")
                thread = _bounded(record.get("thread"), 200)
            else:
                record = {"version": 1, "project": project, "thread": thread,
                          "agent_id": self.agent_id or "kordlet-" + uuid.uuid4().hex,
                          "phase": "confirmed" if self.agent_id else "prepared"}
                _save_receipt(path, record)
            intended = _identifier(record.get("agent_id"))
            self._run("protocol")
            agents = self._run("agents")
            if not isinstance(agents, list):
                raise HubError("Hub registration discovery returned an invalid response")
            matching = [row for row in agents if isinstance(row, dict) and (row.get("id") == intended or
                        row.get("thread") == thread and row.get("project") == project and row.get("tool") == "swarmhub")]
            if len(matching) > 1:
                raise HubError("Multiple hub registrations match this intent; inspect without retrying")
            if matching:
                if matching[0].get("id") != intended:
                    raise HubError("Hub registration identity does not match its durable intent")
                record["phase"] = "confirmed"; _save_receipt(path, record)
                self.agent_id = intended
                return intended
            if record["phase"] == "confirmed":
                # Registry listing can lag SMB publication. Heartbeat performs a
                # direct-open validation; it never creates a new registration.
                self.agent_id = intended
                return intended
            if record["phase"] == "intent":
                raise HubError("Hub registration outcome is unconfirmed; read-only reconciliation required before any retry")
            record["phase"] = "intent"; _save_receipt(path, record)
            result = self._run("register", "--agent", intended, "--tool", "swarmhub", "--project", project, "--thread", thread)
            if not isinstance(result, dict) or result.get("id") != intended or result.get("thread") != thread or result.get("project") != project:
                raise HubError("Hub registration was not confirmed; reconcile the stored intent without retrying")
            record["phase"] = "confirmed"; _save_receipt(path, record)
            self.agent_id = intended
            return intended

    def heartbeat(self, status="active"):
        if status not in ("active", "idle", "offline"):
            raise ValueError("Invalid hub status")
        result = self._run("heartbeat", "--agent", self._agent(), "--status", status)
        if not isinstance(result, dict) or result.get("agent") != self.agent_id:
            raise HubError("Hub heartbeat response did not match the session")
        return result

    def acquire(self, resource, task=None):
        resource = _bounded(resource, 512)
        args = ["resource-acquire", "--agent", self._agent(), "--resource", resource]
        if task:
            args.extend(["--task", _identifier(task)])
        result = self._run(*args)
        if not isinstance(result, dict) or result.get("resource") != resource or result.get("agent") != self.agent_id:
            raise HubError("Hub lock response did not confirm ownership")
        self._owned.add(resource)
        return result

    def release(self, resource):
        resource = _bounded(resource, 512)
        result = self._run("resource-release", "--agent", self._agent(), "--resource", resource)
        if not isinstance(result, dict) or result.get("released") != resource:
            raise HubError("Hub response did not confirm lock release")
        self._owned.discard(resource)
        return result

    def publish(self, topic, text):
        topic = _bounded(topic, 120)
        text = _bounded(text, 4000)
        # Summary handoffs only. The caller must not send transcript bodies or secrets.
        if re.search(r"(?i)(?:\bbearer\s+\S+|-----BEGIN [^-]*PRIVATE KEY|(?:api[_-]?key|password|secret|token)\s*[=:]\s*\S+)", text):
            raise ValueError("Hub handoff appears to contain a credential")
        result = self._run("send", "--agent", self._agent(), "--to", "all", "--topic", topic, "--text", text)
        if not isinstance(result, dict) or result.get("sender") != self.agent_id or not result.get("id"):
            raise HubError("Hub did not confirm handoff publication; inspect before retrying")
        return {key: result[key] for key in ("id", "at", "topic") if key in result}
