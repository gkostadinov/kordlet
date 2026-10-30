"""Private loopback archive access. Message text never belongs in operations data."""
from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import json
import math
import ntpath
import os
from pathlib import Path
import posixpath
import re
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid
from urllib.parse import urlencode

from .adapters import redact
from .config import read_secret
from .procs import NO_WINDOW
from .source_sync import _remote_repo

# A machine as the archive names it; each worker and the controller config say which one is theirs.
NODE = re.compile(r"[a-z0-9][a-z0-9._-]{0,63}")
PROVIDERS = {"codex", "claude"}
MAX_RESPONSE = 512 * 1024
MAX_CONTEXT = 24000
REF_FIELDS = {"session_key", "machine", "provider", "source_session_id", "project_path", "updated_at"}


class HistoryError(ValueError):
    """Safe context failure, distinct from provider authentication/runtime errors."""
    def __init__(self, message, *, reason="invalid_context", transient=False):
        super().__init__(message)
        self.reason = reason
        self.transient = transient


def _time(value):
    try:
        if not isinstance(value, str) or not 1 <= len(value) <= 80:
            raise ValueError()
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        if parsed.tzinfo is None:
            raise ValueError()
        return parsed.astimezone(timezone.utc)
    except (ValueError, OverflowError):
        raise HistoryError("Private history timestamp is invalid") from None


def is_node(value):
    return isinstance(value, str) and NODE.fullmatch(value) is not None


def _windows(path):
    return re.match(r"[A-Za-z]:[\\/]", path) is not None


def project_path(machine, value):
    if not is_node(machine) or not isinstance(value, str) or not 1 <= len(value) <= 4096 or any(ord(c) < 32 for c in value):
        raise HistoryError("Private history project path is invalid")
    if _windows(value):
        if not ntpath.isabs(value) or not ntpath.splitdrive(value)[0]:
            raise HistoryError("Private history project path is not absolute")
        return ntpath.normcase(ntpath.normpath(value))
    if not posixpath.isabs(value):
        raise HistoryError("Private history project path is not absolute")
    return posixpath.normpath(value)


def validate_ref(ref):
    if not isinstance(ref, dict) or set(ref) != REF_FIELDS:
        raise HistoryError("Private history reference has invalid fields")
    if not isinstance(ref["session_key"], str) or not re.fullmatch(r"[a-f0-9]{64}", ref["session_key"]):
        raise HistoryError("Private history session reference is invalid")
    if not isinstance(ref["machine"], str) or not isinstance(ref["provider"], str) or not is_node(ref["machine"]) or ref["provider"] not in PROVIDERS:
        raise HistoryError("Private history source is unsupported")
    session_id = ref["source_session_id"]
    if not isinstance(session_id, str) or not 1 <= len(session_id) <= 512 or any(ord(c) < 32 for c in session_id):
        raise HistoryError("Private history source session is invalid")
    project_path(ref["machine"], ref["project_path"])
    _time(ref["updated_at"])
    return dict(ref)


def context_ref_digest(ref):
    value = validate_ref(ref)
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()).hexdigest()


def grant_allows(bindings, project, ref):
    ref = validate_ref(ref)
    if not isinstance(bindings, list) or len(bindings) > 1000:
        return False
    candidate = project_path(ref["machine"], ref["project_path"])
    for binding in bindings:
        if not isinstance(binding, dict) or binding.get("project") != project or binding.get("machine") != ref["machine"]:
            continue
        if not isinstance(binding.get("subtree", False), bool):
            continue
        try:
            root = project_path(ref["machine"], binding.get("path"))
        except HistoryError:
            continue
        separator = "\\" if _windows(root) else "/"
        if candidate == root or binding.get("subtree", False) and candidate.startswith(root.rstrip(separator) + separator):
            return True
    return False


@dataclass
class PrivateContext:
    text: str = field(repr=False)
    sha256: str
    message_count: int
    truncated: bool
    source_updated_at: str
    project_path: str | None = None
    cache_behind: bool = False

    def proof(self):
        value = {"sha256": self.sha256, "message_count": self.message_count,
                 "truncated": self.truncated, "source_updated_at": self.source_updated_at,
                 "cache_behind": self.cache_behind}
        if self.project_path is not None:
            value["project_path"] = self.project_path
        return value


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class ArchiveReader:
    def __init__(self, settings):
        if not isinstance(settings, dict) or settings.get("enabled") is not True:
            raise HistoryError("Private history is not enabled")
        if settings.get("url", "http://127.0.0.1:8785") != "http://127.0.0.1:8785":
            raise HistoryError("Private history must use the existing loopback reader")
        token_file = settings.get("token_file")
        if not isinstance(token_file, str) or not Path(token_file).expanduser().is_absolute():
            raise HistoryError("Private history requires an explicit local reader credential file")
        try:
            self._token = read_secret(token_file)
        except (OSError, ValueError):
            raise HistoryError("Private history reader credential is unavailable") from None
        timeout = settings.get("timeout_s", 15)
        if isinstance(timeout, bool) or not isinstance(timeout, (float, int)) or not math.isfinite(timeout):
            raise HistoryError("Private history timeout is invalid")
        self.timeout = min(20, max(1, timeout))
        # Never send the local credential through environment-configured proxies.
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())

    @property
    def redaction_secrets(self):
        return (self._token,)

    def protect(self, text):
        return redact(text, self.redaction_secrets)

    def _get(self, path, values):
        if path != "/v1/sessions" and not re.fullmatch(r"/v1/sessions/[a-f0-9]{64}/messages", path):
            raise HistoryError("Unsupported private history read")
        request = urllib.request.Request("http://127.0.0.1:8785" + path + "?" + urlencode(values),
            headers={"Authorization": "Bearer " + self._token, "Accept": "application/json"})
        try:
            with self._opener.open(request, timeout=self.timeout) as response:
                if response.status != 200 or not response.headers.get("Content-Type", "").startswith("application/json"):
                    raise HistoryError("Private history reader returned an invalid response")
                length = response.headers.get("Content-Length")
                if length is not None and (not length.isdigit() or int(length) > MAX_RESPONSE):
                    raise HistoryError("Private history response exceeds its limit")
                raw = response.read(MAX_RESPONSE + 1)
                if len(raw) > MAX_RESPONSE:
                    raise HistoryError("Private history response exceeds its limit")
                result = json.loads(raw)
                if not isinstance(result, dict):
                    raise HistoryError("Private history reader returned an invalid response")
                return result
        except HistoryError:
            raise
        except urllib.error.HTTPError as error:
            error.close()
            raise HistoryError("Private history reader is unavailable", reason="reader_unavailable", transient=True) from None
        except (OSError, ValueError):
            raise HistoryError("Private history reader is unavailable", reason="reader_unavailable", transient=True) from None

    def _metadata(self, item):
        if not isinstance(item, dict):
            raise HistoryError("Private history metadata is invalid")
        ref = {key: item.get(key) for key in REF_FIELDS if key != "project_path"}
        ref["project_path"] = item.get("project")
        validate_ref(ref)
        count = item.get("message_count")
        if isinstance(count, bool) or not isinstance(count, int) or not 0 <= count <= 10000000:
            raise HistoryError("Private history message count is invalid")
        result = {key: item[key] for key in ("session_key", "machine", "provider", "source_session_id", "project", "updated_at", "message_count")}
        for key in ("title", "first_message_at", "last_message_at", "source_kind", "last_observed_turn_state", "turn_state_at", "scope", "redaction_policy"):
            value = item.get(key)
            if isinstance(value, str):
                result[key] = self.protect(value)[:160 if key == "title" else 100]
            elif value is None:
                result[key] = None
        return result

    def list_page(self, cursor=None, node=None, limit=100, provider=None):
        if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= 100:
            raise HistoryError("Private history page limit must be 1–100")
        values = {"limit": limit}
        if node is not None:
            if not is_node(node):
                raise HistoryError("Unknown private history machine")
            values["node"] = node
        if provider is not None:
            if provider not in PROVIDERS:
                raise HistoryError("Unsupported private history provider")
            values["provider"] = provider
        if cursor is not None:
            if not isinstance(cursor, str) or not 1 <= len(cursor) <= 2048 or not cursor.isascii():
                raise HistoryError("Invalid private history cursor")
            values["cursor"] = cursor
        response = self._get("/v1/sessions", values)
        items = response.get("items")
        if not isinstance(items, list) or len(items) > limit:
            raise HistoryError("Private history metadata page is invalid")
        clean = []
        for item in items:
            if isinstance(item, dict) and item.get("provider") == "gemini":
                continue
            try:
                metadata = self._metadata(item)
            except HistoryError:
                continue
            if node is not None and metadata["machine"] != node or provider is not None and metadata["provider"] != provider:
                raise HistoryError("Private history metadata scope differs from request")
            clean.append(metadata)
        cursor = response.get("next_cursor")
        if cursor is not None and (not isinstance(cursor, str) or not 1 <= len(cursor) <= 2048 or not cursor.isascii()):
            raise HistoryError("Private history cursor is invalid")
        return {"items": clean, "next_cursor": cursor, "has_more": bool(response.get("has_more")),
                "total": response.get("total"), "limit": limit, "untrusted_context": True}

    def read_context(self, ref, *, project=None, bindings=None):
        ref = validate_ref(ref)
        scoped = project is not None or bindings is not None
        if scoped and (not isinstance(project, str) or not grant_allows(bindings, project, ref)):
            raise HistoryError("Original private history path is outside the owner's granted project", reason="scope_denied")
        response = self._get("/v1/sessions/" + ref["session_key"] + "/messages", {"direction": "backward", "limit": 25})
        metadata = self._metadata(response.get("session"))
        expected = {"session_key": ref["session_key"], "machine": ref["machine"], "provider": ref["provider"],
                    "source_session_id": ref["source_session_id"]}
        if any(metadata.get(key) != value for key, value in expected.items()):
            raise HistoryError("Private history session identity differs from its authorized reference", reason="identity_mismatch")
        if metadata["project"] != ref["project_path"]:
            current = {**ref, "project_path": metadata["project"]}
            if not scoped or not grant_allows(bindings, project, current):
                raise HistoryError("Current private history path is outside the owner's granted project", reason="scope_denied")
        # updated_at describes a collector observation, not a content revision.
        cache_behind = _time(metadata["updated_at"]) < _time(ref["updated_at"])
        messages = response.get("messages")
        if not isinstance(messages, list) or not 1 <= len(messages) <= 25:
            raise HistoryError("Private history has no bounded visible context", reason="context_missing", transient=True)
        selected = []
        previous = 0
        truncated = bool(response.get("has_more"))
        for item in messages:
            if (not isinstance(item, dict) or not isinstance(item.get("role"), str) or item["role"] not in {"user", "assistant"}
                    or not isinstance(item.get("text"), str) or len(item["text"]) > 4096
                    or isinstance(item.get("order"), bool) or not isinstance(item.get("order"), int)
                    or not previous < item["order"] <= metadata["message_count"]):
                raise HistoryError("Private history message page is invalid")
            previous = item["order"]
            selected.append({"role": item["role"], "order": item["order"], "timestamp": str(item.get("timestamp", ""))[:80],
                             "text": self.protect(item["text"])})
            truncated = truncated or bool(item.get("truncated")) or item.get("next_text_offset") is not None
        if not any(item["text"].strip() for item in selected):
            raise HistoryError("Private history has no visible context")
        def encode():
            return json.dumps(selected, ensure_ascii=False, separators=(",", ":"))
        text = encode()
        while len(text) > MAX_CONTEXT:
            truncated = True
            if len(selected) > 1:
                selected.pop(0)
            else:
                selected[0]["text"] = selected[0]["text"][:len(selected[0]["text"]) // 2]
            text = encode()
        return PrivateContext(text, hashlib.sha256(text.encode()).hexdigest(), len(selected), truncated,
                              metadata["updated_at"], metadata["project"], cache_behind)


def kordlet_workspace(path, roots=()) -> bool:
    """Job worktrees, managed sources and worker state are Kordlet's, never owner history folders."""
    text = str(path).replace("\\", "/").casefold()
    if any(marker in text for marker in ("/worker-state/", "/kordletworktrees/", "/.config/kordlet/", "/managed-sources/")):
        return True
    try:
        resolved = Path(path).expanduser().resolve()
        return any(resolved == root or resolved.is_relative_to(root) for root in roots)
    except (OSError, ValueError):
        return False


class HistoryPaths:
    """Discover only local Git identity from bounded archive metadata pages."""
    def __init__(self, reader, node, state, exclude=()):
        self.reader, self.node = reader, node
        # Kordlet's own job worktrees and state hold archived agent sessions too; they are not owner workspaces.
        self.exclude = tuple(Path(item).expanduser().resolve() for item in (state, *exclude))
        self.cache = Path(state) / "history-paths.json"
        self.paths = {}
        self.cursor = None
        self.rotation = 0
        self.guard = threading.Lock()
        self.thread = None
        self.last_scan = 0.0
        if self.cache.is_file() and not self.cache.is_symlink() and self.cache.stat().st_size <= 512 * 1024:
            try:
                saved = json.loads(self.cache.read_text())
                if saved.get("node") == node:
                    for item in saved.get("paths", [])[:512]:
                        path = project_path(node, item.get("path"))
                        repo = item.get("github_repo")
                        if isinstance(repo, str) and _remote_repo("https://github.com/" + repo + ".git"):
                            self.paths[path] = repo.casefold()
            except (OSError, ValueError, TypeError):
                self.paths = {}

    def scan(self):
        if not is_node(self.node):
            return
        try:
            page = self.reader.list_page(cursor=self.cursor, node=self.node, limit=100)
            self.cursor = page["next_cursor"]
            candidates = list(dict.fromkeys(item["project"] for item in page["items"]))[:32]
            updates = {}
            deadline = time.monotonic() + 15
            for source in candidates:
                if time.monotonic() >= deadline:
                    break
                try:
                    path = Path(source)
                    if not path.is_dir() or kordlet_workspace(path, self.exclude):
                        continue
                    result = subprocess.run(["git", "-C", str(path), "remote", "get-url", "--all", "origin"], creationflags=NO_WINDOW,
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=3)
                    if len(result.stdout) > 16384:
                        continue
                    lines = result.stdout.splitlines()
                    repo = _remote_repo(lines[0]) if not result.returncode and len(lines) == 1 else None
                    if repo:
                        updates[project_path(self.node, source)] = repo
                except (OSError, ValueError, subprocess.SubprocessError):
                    continue
            with self.guard:
                self.paths = {key: value for key, value in self.paths.items() if not kordlet_workspace(key, self.exclude)}
                self.paths.update(updates)
                self.paths = dict(list(self.paths.items())[-512:])
                payload = {"node": self.node, "paths": [{"path": path, "github_repo": repo} for path, repo in self.paths.items()]}
            temporary = self.cache.with_name(self.cache.name + "." + uuid.uuid4().hex + ".tmp")
            fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as stream:
                    json.dump(payload, stream); stream.flush(); os.fsync(stream.fileno())
                os.replace(temporary, self.cache)
            finally:
                temporary.unlink(missing_ok=True)
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
            return

    def poll(self):
        if not is_node(self.node) or time.monotonic() - self.last_scan < 120 or self.thread and self.thread.is_alive():
            return
        self.last_scan = time.monotonic()
        self.thread = threading.Thread(target=self.scan, name="private-history-paths", daemon=True)
        self.thread.start()

    def observations(self):
        with self.guard:
            rows = list(self.paths.items())
            if not rows:
                return []
            start = self.rotation % len(rows)
            selected = (rows[start:] + rows[:start])[:32]
            self.rotation = (start + 32) % len(rows)
            return [{"path": path, "github_repo": repo} for path, repo in selected]
