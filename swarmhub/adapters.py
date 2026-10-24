"""Bounded subprocess adapters for locally authenticated agent harnesses.

No shell command strings or model-supplied command options are executed here.
Provider streams are parsed in memory. Final results, coarse progress and the
owner's live transcript (docs/live.md) leave the adapter; every transcript
string is credential-redacted and size-bounded before it is published.
"""
from __future__ import annotations

import json
from collections import OrderedDict
from copy import deepcopy
from functools import lru_cache
import math
import os
from pathlib import Path
import queue
import re
import shlex
import shutil
import signal
import subprocess
import sys
import threading
import time
from typing import Callable

from .worker_modes import effective_permission_mode, validate_permission_mode
from .execution_settings import validate_model, validate_reasoning_effort

MAX_STREAM_BYTES = 8 * 1024 * 1024
MAX_LINE_BYTES = 1024 * 1024
MAX_SUMMARY_CHARS = 24000
TERMINAL_GRACE_SECONDS = 4.0
PROGRESS_INTERVAL_S = 10.0
JOB_ENV_LIMITS = {"KORDLET_EVIDENCE_DIR": 4096, "KORDLET_BASE_COMMIT": 128,
                  "KORDLET_JOB_ID": 96, "KORDLET_RUN_ID": 96}
TEXT_CHARS, OUTPUT_CHARS, INPUT_CHARS, TITLE_CHARS, LIST_ITEMS = 16000, 8000, 4000, 240, 100
MAX_STEERING_TURNS = 10
STEER_TEXT_CHARS = 8000
# Context-only answers, brainstorming and trusted commands are never resumed.
STEERABLE_STAGES = frozenset({"implement", "plan", "review", "answer"})
_STEER_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,119}")


def redact(value: str, secrets: tuple[str, ...] = ()) -> str:
    """Remove common credentials and explicit local secrets from published text."""
    text = str(value)
    for secret in sorted((s for s in secrets if len(s) >= 6), key=len, reverse=True):
        text = text.replace(secret, "[redacted]")
    text = re.sub(r"(?i)(authorization\s*[:=]\s*bearer\s+)[^\s\"']+", r"\1[redacted]", text)
    text = re.sub(r"\b(?:(?:sk-|ts_live_|ts_test_)[A-Za-z0-9_-]{12,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b", "[redacted]", text)
    text = re.sub(r"(?i)([\w-]*(?:api[_-]?key|access[_-]?token|password|secret)[\w-]*[\"']?\s*[:=]\s*[\"']?)[^\s\"',}]+", r"\1[redacted]", text)
    # Do not expose authenticated URLs even if the model repeats one.
    text = re.sub(r"(https?://)[^/@\s:]+:[^/@\s]+@", r"\1[redacted]@", text)
    text = re.sub(r"(?i)(bearer\s+)[A-Za-z0-9._~+/-]{8,}", r"\1[redacted]", text)
    text = re.sub(r"(https?://[^\s\"'<>?]+)\?[^\s\"'<>]*", r"\1?[redacted]", text)
    return text


def _diagnostic(message, *, source, secrets=()):
    """Publish only bounded error fields, never the surrounding provider stream."""
    if not isinstance(message, str) or not message.strip():
        return None
    provider_code = None
    # Some CLI versions wrap the HTTP error JSON inside error.message. Read only
    # its documented message/code fields; never publish the entire response.
    for _ in range(2):
        try:
            wrapper = json.loads(message)
        except (ValueError, TypeError):
            break
        error = wrapper.get("error", wrapper) if isinstance(wrapper, dict) else None
        if not isinstance(error, dict) or not isinstance(error.get("message"), str):
            break
        code = error.get("code", error.get("type"))
        if code in {"model_not_found", "invalid_request_error", "authentication_error", "permission_error",
                    "rate_limit_error", "overloaded_error", "api_error", "server_error"}:
            provider_code = code
        message = error["message"]
    message = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", message[:4000])
    message = " ".join(redact(message, secrets).split())[:700]
    low = message.lower()
    category = "provider"
    for name, terms in (
        ("authentication", ("unauthorized", "not logged in", "authentication", "authenticate", "oauth", "login required", "please log in", "invalid api key", "401", "keychain")),
        ("quota", ("rate limit", "rate_limit", "usage limit", "quota", "429")),
        ("model", ("model not found", "unsupported model", "model is not supported", "model does not exist", "invalid model", "model_not_found")),
        ("sandbox", ("sandbox", "operation not permitted", "permission denied", "permissiondenied")),
        ("network", ("connection", "connect error", "network", "dns", "proxy", "certificate", "tls", "stream disconnected", "streamdisconnected", "timed out", "fetch failed")),
        ("runtime", ("no such file", "not found", "dyld", "exec format", "cannot find module", "bad cpu", "runtime", "fatal")),
    ):
        if any(term in low for term in terms):
            category = name
            break
    result = {"category": category, "message": message, "source": source}
    if provider_code:
        result["provider_code"] = provider_code
    return result


def _environment_secrets() -> tuple[str, ...]:
    return tuple(value for key, value in os.environ.items()
                 if re.search(r"KEY|TOKEN|PASSWORD|SECRET", key, re.I) and len(value) >= 6)


def resolve_binary(harness: str, settings: dict) -> str:
    binary = settings.get("binary")
    if not binary and harness == "codex" and sys.platform == "darwin":
        bundled = Path("/Applications/Codex.app/Contents/Resources/codex")
        if bundled.is_file() and os.access(bundled, os.X_OK):
            binary = str(bundled)
    binary = binary or harness
    resolved = shutil.which(str(binary))
    if not resolved:
        raise ValueError(f"{harness} executable unavailable; configure its binary path")
    return resolved


EVIDENCE_CODEX_FEATURES = (
    "shell_tool", "unified_exec", "apps", "plugins", "hooks", "multi_agent",
    "browser_use", "computer_use", "in_app_browser", "image_generation",
    "memories", "workspace_dependencies", "code_mode_host", "code_mode",
    "goals", "request_permissions_tool", "tool_suggest", "enable_mcp_apps",
)

# Source inspection keeps the read-only shell and mandatory code-mode host;
# global integrations and delegation cannot bypass explicit draft commitment.
BRAINSTORM_CODEX_FEATURES = tuple(feature for feature in EVIDENCE_CODEX_FEATURES
    if feature not in {"shell_tool", "unified_exec", "code_mode_host", "code_mode"})


@lru_cache(maxsize=16)
def _brainstorm_capabilities(harness, binary, modified):
    argv = [binary, "exec", "--help"] if harness == "codex" else [binary, "--help"]
    result = subprocess.run(argv, capture_output=True, text=True, timeout=10)
    required = (("--ignore-user-config", "--strict-config", "--disable") if harness == "codex" else
                ("--tools", "--allowedTools", "--strict-mcp-config", "--mcp-config", "--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands", "--json-schema"))
    if result.returncode or any(flag not in result.stdout[:60000] for flag in required):
        raise ValueError("Installed harness cannot isolate read-only brainstorming integrations")
    if harness == "codex":
        features = subprocess.run([binary, "features", "list"], capture_output=True, text=True, timeout=10)
        names = {line.split()[0] for line in features.stdout[:60000].splitlines() if line.split()}
        if features.returncode or not set(BRAINSTORM_CODEX_FEATURES) <= names:
            raise ValueError("Installed Codex lacks required brainstorming isolation features")
    return True


@lru_cache(maxsize=16)
def _evidence_capabilities(harness, binary, modified):
    """Probe help/features only; unsupported isolation fails before any model call."""
    argv = [binary, "exec", "--help"] if harness == "codex" else [binary, "--help"]
    help_result = subprocess.run(argv, capture_output=True, text=True, timeout=10)
    help_text = help_result.stdout[:60000]
    required = (("--ignore-user-config", "--ignore-rules", "--ephemeral", "--strict-config", "--disable")
                if harness == "codex" else ("--tools", "--strict-mcp-config", "--mcp-config", "--safe-mode",
                    "--restricted", "--no-chrome", "--disable-slash-commands", "--no-session-persistence"))
    if help_result.returncode or any(flag not in help_text for flag in required):
        raise ValueError("Installed harness does not support context-only evidence isolation")
    if harness == "codex":
        features = subprocess.run([binary, "features", "list"], capture_output=True, text=True, timeout=10)
        names = {line.split()[0] for line in features.stdout[:60000].splitlines() if line.split()}
        if features.returncode or not set(EVIDENCE_CODEX_FEATURES) <= names:
            raise ValueError("Installed Codex lacks required evidence isolation features")
    return True


def evidence_supported(harness, settings):
    try:
        # This private capability opt-out must precede any binary/help probing.
        # Only an explicit boolean true (or the default) permits the existing
        # isolation checks; malformed values cannot enable context access.
        if settings.get("context_only_enabled", True) is not True:
            return False
        if settings.get("enabled", True) is False or settings.get("args"):
            return False
        binary = resolve_binary(harness, settings)
        return _evidence_capabilities(harness, binary, Path(binary).stat().st_mtime_ns)
    except (ValueError, OSError, subprocess.SubprocessError):
        return False


def session_label(title, stage) -> str:
    """A printable, bounded display name for Claude's /resume picker."""
    clean = lambda value: "".join(c for c in " ".join(str(value or "").split()) if c.isprintable())
    suffix = " · " + clean(stage)[:24]
    return ("Kordlet " + clean(title))[:80 - len(suffix)].rstrip() + suffix


@lru_cache(maxsize=16)
def _claude_names_sessions(binary, modified):
    try:
        result = subprocess.run([binary, "--help"], capture_output=True, text=True, timeout=10, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.SubprocessError):
        return False
    return result.returncode == 0 and re.search(r"(?m)^\s*-n, --name\b", result.stdout[:60000]) is not None


def build_command(harness: str, settings: dict, cwd: Path, stage: str, resume: str | None = None) -> list[str]:
    """Managed argv for one turn; ``resume`` continues that provider session."""
    if harness not in ("codex", "claude"):
        raise ValueError("Unsupported harness")
    if resume is not None:
        from .session_links import valid_session_id
        if stage not in STEERABLE_STAGES or not valid_session_id(resume):
            raise ValueError("Only a provider session of a steerable stage can be resumed")
    if settings.get("enabled", True) is False:
        raise ValueError("Harness executor is disabled in local enrollment")
    binary = resolve_binary(harness, settings)
    args = settings.get("args", [])
    if not isinstance(args, list) or not all(isinstance(a, str) and a and "\x00" not in a for a in args):
        raise ValueError("Harness args must be an argv list")
    forbidden = ("danger", "bypass", "permission", "sandbox", "--full-auto", "--ask-for-approval", "--approval", "--model", "--effort", "--reasoning",
                 "--cd", "--config", "--output", "--tools", "--allowed", "--add-dir", "--mcp", "--settings", "--system-prompt")
    if any((a.startswith(("-c", "-C", "-o", "-s", "-a", "-m")) and not a.startswith("--"))
           or any(word in a.lower() for word in forbidden) for a in args):
        raise ValueError("Harness args conflict with managed execution settings or stage isolation; use permission_mode, model and reasoning_effort fields instead of override flags")
    evidence_only = stage == "evidence_answer"
    if evidence_only and not evidence_supported(harness, settings):
        raise ValueError("Installed harness cannot safely answer from evidence without tools")
    brainstorming = stage == "brainstorm"
    if brainstorming:
        if args:
            raise ValueError("Brainstorm isolation does not accept additional harness arguments")
        _brainstorm_capabilities(harness, binary, Path(binary).stat().st_mtime_ns)
    read_only = stage in ("plan", "review", "answer", "evidence_answer", "brainstorm")
    mode = effective_permission_mode(harness, settings.get("permission_mode"), stage)
    model = validate_model(settings.get("model"))
    reasoning = validate_reasoning_effort(harness, settings.get("reasoning_effort"))
    if harness == "codex":
        command = [binary, "exec", "--json", "--color", "never", "--skip-git-repo-check"]
        if mode == "full_access":
            command += ["--dangerously-bypass-approvals-and-sandbox"]
        else:
            command += ["--sandbox", "read-only" if mode == "read_only" else "workspace-write",
                        "-c", 'approval_policy="never"']
        command += ["-C", str(cwd)]
        if evidence_only:
            command += ["--ignore-user-config", "--ignore-rules", "--ephemeral", "--strict-config"]
            for feature in EVIDENCE_CODEX_FEATURES:
                command += ["--disable", feature]
            command += ["-c", "mcp_servers={}", "-c", 'web_search="disabled"',
                        "-c", "skills.bundled.enabled=false", "-c", "skills.include_instructions=false"]
        elif brainstorming:
            command += ["--ignore-user-config", "--strict-config"]
            for feature in BRAINSTORM_CODEX_FEATURES:
                command += ["--disable", feature]
            command += ["-c", "mcp_servers={}", "-c", 'web_search="disabled"',
                        "-c", "skills.bundled.enabled=false", "-c", "skills.include_instructions=false"]
        if model:
            command += ["--model", model]
        if reasoning:
            command += ["-c", "model_reasoning_effort=" + json.dumps(reasoning)]
        # codex exec resume rejects --sandbox/-C/--color after the subcommand;
        # every managed option therefore stays on the parent exec command.
        return command + args + (["resume", resume, "-"] if resume else ["-"])
    command = [binary, "-p", *(["--resume", resume] if resume else []), "--output-format", "stream-json", "--verbose"]
    if mode != "default":
        command += ["--permission-mode", {"plan": "plan", "bypass_permissions": "bypassPermissions", "accept_edits": "acceptEdits"}[mode]]
    if evidence_only:
        command += ["--tools", "", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
                    "--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands", "--no-session-persistence"]
    elif read_only:
        command += ["--tools", "Read,Grep,Glob", "--allowedTools", "Read,Grep,Glob"]
        if stage == "plan":
            command += ["--json-schema", json.dumps(_plan_schema(), separators=(",", ":"))]
        if brainstorming:
            from .brainstorm import response_schema
            command += ["--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
                        "--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands",
                        "--json-schema", json.dumps(response_schema(), separators=(",", ":"))]
    elif settings.get("allowed_tools"):
        allowed = settings["allowed_tools"]
        if not isinstance(allowed, list) or not all(isinstance(a, str) for a in allowed):
            raise ValueError("allowed_tools must be an array")
        command += ["--allowedTools", ",".join(allowed)]
    if model:
        command += ["--model", model]
    if reasoning:
        command += ["--effort", reasoning]
    title = settings.get("_session_name")
    # Worker-owned job title, added after user-arg validation; resumed turns keep the name.
    if (isinstance(title, str) and title.strip() and not evidence_only and not resume
            and _claude_names_sessions(binary, Path(binary).stat().st_mtime_ns)):
        command += ["-n", session_label(title, stage)]
    return command + args


def _plan_schema():
    """Native provider format only; controller admits harnesses and task DAGs."""
    key = {"type": "string", "pattern": "^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$"}
    requirements = {"type": "object", "additionalProperties": False, "properties": {
        "worker_id": key, "machines": {"type": "array", "items": key, "maxItems": 12},
        "capabilities": {"type": "array", "items": key, "maxItems": 12}}}
    task = {"type": "object", "additionalProperties": False,
        "properties": {"id": key, "title": {"type": "string", "minLength": 1, "maxLength": 240},
            "prompt": {"type": "string", "minLength": 1, "maxLength": 12000},
            "harness": {"enum": ["codex", "claude"]},
            "depends_on": {"type": "array", "items": key, "maxItems": 12}, "requirements": requirements},
        "required": ["id", "title", "prompt", "harness", "depends_on"]}
    return {"type": "object", "additionalProperties": False,
        "properties": {"summary": {"type": "string", "maxLength": 2000},
            "tasks": {"type": "array", "items": task, "minItems": 1, "maxItems": 12}},
        "required": ["summary", "tasks"]}


def _posix_processes():
    """Read identities and ancestry only; never arguments or environments."""
    try:
        result = subprocess.run(["ps", "-axo", "pid=,ppid=,pgid=,stat=,lstart="],
                                capture_output=True, text=True, timeout=2)
        if result.returncode or len(result.stdout) > 2 * 1024 * 1024:
            return None
        rows = {}
        for line in result.stdout.splitlines()[:16384]:
            fields = line.split(None, 4)
            if len(fields) == 5:
                try:
                    rows[int(fields[0])] = (int(fields[1]), int(fields[2]), fields[3], fields[4].strip())
                except ValueError:
                    continue
        return rows
    except (OSError, subprocess.SubprocessError):
        return None


def _descendants(pid, rows):
    rows = rows or {}
    owned = {pid}
    # The process owns this newly created group. While its unreaped identity
    # remains in ps, group members are attributable even after reparenting.
    if pid in rows:
        owned.update(child for child, row in rows.items() if row[1] == pid)
    for _ in range(32):
        children = {child for child, row in rows.items() if row[0] in owned}
        if children <= owned:
            break
        owned.update(children)
        if len(owned) > 1024:
            break
    return {child: rows[child] for child in sorted(owned - {pid})[:1024] if child in rows}


def _stop_process(process: subprocess.Popen, descendants=None) -> bool:
    """Stop this child and identity-checked descendants, including new groups."""
    known = dict(descendants or {})
    identity_reads_ok = True
    if os.name != "nt":
        rows = _posix_processes()
        identity_reads_ok = rows is not None
        known.update(_descendants(process.pid, rows))
    def signal_descendants(sig):
        nonlocal identity_reads_ok
        rows = _posix_processes()
        if rows is None:
            identity_reads_ok = False
            return []
        live = []
        for pid, original in known.items():
            current = rows.get(pid)
            # Birth identity fences PID reuse; zombies cannot retain pipes.
            if current and current[3] == original[3] and not current[2].startswith("Z"):
                live.append(pid)
                if sig is not None:
                    try:
                        os.kill(pid, sig)
                    except ProcessLookupError:
                        pass
                    except OSError:
                        continue
        return live
    if os.name != "nt":
        signal_descendants(signal.SIGTERM)
    try:
        if os.name == "nt" and process.poll() is None:
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        elif os.name != "nt" and process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
    except (OSError, subprocess.SubprocessError):
        if process.poll() is None:
            process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        try:
            if os.name != "nt":
                os.killpg(process.pid, signal.SIGKILL)
            else:
                process.kill()
        except OSError:
            pass
        process.wait(timeout=3)
    if os.name != "nt" and signal_descendants(None):
        # Descendants may have created their own sessions, outside killpg(pid).
        signal_descendants(signal.SIGKILL)
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline:
            if not signal_descendants(None):
                break
            time.sleep(0.05)
        return not signal_descendants(None) and identity_reads_ok
    return identity_reads_ok


def run_process(argv: list[str], cwd: Path, *, stdin: str = "", timeout_s: float = 1800,
                on_line: Callable[[str, str], None] | None = None,
                cancelled: Callable[[], bool] | None = None,
                completed: Callable[[], bool] | None = None,
                env: dict | None = None, max_bytes: int = MAX_STREAM_BYTES) -> dict:
    """Stream a trusted argv without a shell; terminate its whole process group."""
    if not argv or not all(isinstance(a, str) and "\0" not in a for a in argv):
        raise ValueError("Command must be a nonempty argv list")
    options = {"start_new_session": True} if os.name != "nt" else {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    start = time.monotonic()
    process = subprocess.Popen(argv, cwd=str(cwd), stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                               env=env, **options)
    lines: queue.Queue = queue.Queue(maxsize=100)
    def read_stream(name, stream):
        try:
            while True:
                chunk = stream.readline(MAX_LINE_BYTES + 1)
                if not chunk:
                    break
                lines.put((name, chunk))
        finally:
            stream.close()
            lines.put((name, None))
    def write_input():
        try:
            process.stdin.write(stdin.encode("utf-8"))
            process.stdin.close()
        except (BrokenPipeError, OSError, ValueError):
            pass
    for name, stream in (("stdout", process.stdout), ("stderr", process.stderr)):
        threading.Thread(target=read_stream, args=(name, stream), daemon=True).start()
    threading.Thread(target=write_input, daemon=True).start()
    closed = 0
    total = 0
    reason = None
    completed_at = None
    descendants = {}
    try:
        while closed < 2 or process.poll() is None:
            if cancelled and cancelled():
                reason = "cancelled"
                break
            current_time = time.monotonic()
            if current_time - start > timeout_s:
                reason = "timeout"
                break
            if completed and completed():
                if completed_at is None:
                    completed_at = current_time
                    if os.name != "nt":
                        descendants.update(_descendants(process.pid, _posix_processes()))
                elif current_time - completed_at >= TERMINAL_GRACE_SECONDS:
                    reason = "completed_cleanup"
                    break
            try:
                name, chunk = lines.get(timeout=0.1)
            except queue.Empty:
                continue
            if chunk is None:
                closed += 1
                continue
            total += len(chunk)
            if total > max_bytes or len(chunk) > MAX_LINE_BYTES:
                reason = "output_limit"
                break
            if on_line:
                on_line(name, chunk.decode("utf-8", errors="replace").rstrip("\r\n"))
        # Cancellation wins even if EOF and process exit happened together.
        if cancelled and cancelled():
            reason = "cancelled"
        if reason:
            prior_exit = None
            if reason == "completed_cleanup":
                if os.name != "nt":
                    descendants.update(_descendants(process.pid, _posix_processes()))
                prior_exit = process.poll()
            clean = _stop_process(process, descendants)
            if reason == "completed_cleanup" and not clean:
                reason = "completed_cleanup_failed"
            elif reason == "completed_cleanup" and prior_exit not in (None, 0):
                reason = "exit_" + str(prior_exit)
            if cancelled and cancelled():
                reason = "cancelled"
            elif reason == "completed_cleanup" and time.monotonic() - start > timeout_s:
                reason = "timeout"
    finally:
        if process.poll() is None:
            _stop_process(process, descendants)
    return {"returncode": process.returncode, "error": reason,
            "duration_s": round(time.monotonic() - start, 3), "output_bytes": total}


def _job_environment(settings: dict, stage: str) -> dict | None:
    """Pass worker-owned artifact metadata without accepting general env overrides."""
    runtime = settings.get("_runtime_path")
    if runtime is not None:
        if (stage != "implement" or not isinstance(runtime, list) or len(runtime) > 8
                or any(not isinstance(value, str) or not Path(value).is_absolute() or not Path(value).is_dir()
                       or len(value) > 4096 or any(ord(c) < 32 or ord(c) == 127 for c in value) for value in runtime)):
            raise ValueError("Invalid internal implementation runtime path")
    if "_job_env" not in settings and runtime is None:
        return None
    metadata = settings.get("_job_env", {})
    if stage != "implement":
        raise ValueError("Job environment metadata is only available during implementation")
    if (not isinstance(metadata, dict) or not set(metadata) <= JOB_ENV_LIMITS.keys()
            or any(not isinstance(value, str) or not value.strip()
                   or len(value) > JOB_ENV_LIMITS[key]
                   or any(ord(character) < 32 or ord(character) == 127 for character in value)
                   for key, value in metadata.items())):
        raise ValueError("Invalid implementation job environment metadata")
    environment = {**os.environ, **metadata}
    if runtime:
        environment["PATH"] = os.pathsep.join([*dict.fromkeys(runtime), environment.get("PATH", "")])
    return environment


def clip(value, limit: int, secrets: tuple[str, ...] = (), *, tail: bool = False) -> str:
    """Redact a bounded window first, so truncation never splits a match."""
    text = value if isinstance(value, str) else "" if value is None else str(value)
    window = text[-(limit + 2048):] if tail else text[:limit + 2048]
    window = redact(window, secrets)
    if len(window) <= limit:
        return window
    return "…" + window[-(limit - 1):] if tail else window[:limit - 1] + "…"


def one_line(value, secrets: tuple[str, ...] = (), limit: int = TITLE_CHARS) -> str:
    return clip(" ".join(str(value or "")[:limit * 4].split()), limit, secrets)


def entry_id(value) -> str | None:
    if not isinstance(value, (str, int)) or isinstance(value, bool):
        return None
    text = re.sub(r"[^A-Za-z0-9_.:-]", "_", str(value))[:160]
    return text or None


def normalize_steer(raw) -> dict | None:
    """Accept only a bounded owner steer; ids fence duplicates and argv stays fixed."""
    if not isinstance(raw, dict) or not isinstance(raw.get("id"), str) or not _STEER_ID.fullmatch(raw["id"]):
        return None
    text = raw.get("text")
    if not isinstance(text, str) or not text.strip():
        return None
    mode = raw.get("mode")
    return {"id": raw["id"], "text": text.strip()[:STEER_TEXT_CHARS], "mode": mode if mode in ("queue", "interrupt") else "queue"}


def steer_entry(steer: dict, turn: int, secrets: tuple[str, ...] = (), reason: str | None = None) -> dict:
    """Ack (``user``) or rejection (``system``) entry for one steer, per docs/live.md."""
    entry = {"id": "steer-" + steer["id"], "kind": "user" if reason is None else "system", "ts": round(time.time(), 3),
             "turn": turn, "steer_id": steer["id"]}
    if reason is None:
        entry["text"] = clip(steer["text"], TEXT_CHARS, secrets)
    else:
        entry.update(status="error", text="Steering unavailable: " + reason)
    return entry


def usage_fields(value, cost=None) -> dict:
    """Numeric usage counters only; provider metadata stays out of the transcript."""
    result = {}
    for key, number in (value.items() if isinstance(value, dict) else ()):
        if (isinstance(key, str) and re.fullmatch(r"[A-Za-z0-9_]{1,64}", key) and isinstance(number, (int, float))
                and not isinstance(number, bool) and math.isfinite(number) and 0 <= number < 10**15 and len(result) < 16):
            result[key] = number
    if isinstance(cost, (int, float)) and not isinstance(cost, bool) and math.isfinite(cost) and 0 <= cost < 10**9:
        result["total_cost_usd"] = cost
    return result


def _sum_usage(total: dict, turn: dict) -> dict:
    if not total:
        return dict(turn) if isinstance(turn, dict) else {}
    result = {**total, **(turn if isinstance(turn, dict) else {})}
    for key, value in usage_fields(total).items():
        extra = usage_fields(turn).get(key, 0)
        result[key] = round(value + extra, 6) if isinstance(value + extra, float) else value + extra
    return result


def transcript_state(secrets: tuple[str, ...] = (), cwd=None, turn: int = 0) -> dict:
    """Bounded per-job normalizer memory: open tools and per-message block counts."""
    return {"turn": turn, "secrets": tuple(secrets), "cwd": str(cwd) if cwd else None,
            "tools": OrderedDict(), "blocks": OrderedDict(), "last_text": "", "serial": 0}


def _remember(mapping: OrderedDict, key, value, limit=512):
    mapping[key] = value
    mapping.move_to_end(key)
    while len(mapping) > limit:
        mapping.popitem(last=False)


def _entry(state, kind, identifier, **fields) -> dict:
    entry = {"id": identifier, "kind": kind, "ts": round(time.time(), 3), "turn": state["turn"]}
    entry.update((key, value) for key, value in fields.items() if value not in (None, "", [], {}))
    return entry


def _serial(state, prefix) -> str:
    state["serial"] += 1
    return prefix + "-" + str(state["turn"]) + "-" + str(state["serial"])


def _relative(path, state) -> str:
    text = str(path)
    root = state.get("cwd")
    if root and text.startswith(root.rstrip("/\\") + ("\\" if "\\" in root else "/")):
        return text[len(root.rstrip("/\\")) + 1:]
    return text


def _shell_title(command) -> str:
    if isinstance(command, list):
        command = " ".join(str(part) for part in command[:64])
    if not isinstance(command, str):
        return ""
    try:
        argv = shlex.split(command[:8000])
    except ValueError:
        return command
    # Codex wraps commands as `/bin/zsh -lc '<script>'`; show the script.
    if len(argv) == 3 and Path(argv[0]).name in {"bash", "zsh", "sh"} and argv[1] in {"-lc", "-c"}:
        return argv[2]
    return command


def _tool_title(name, payload, state) -> str:
    value = None
    if isinstance(payload, dict):
        low = name.lower()
        if low in {"bash", "shell", "exec_command", "local_shell", "bashoutput"}:
            value = _shell_title(payload.get("command", payload.get("cmd")))
        elif name in {"Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "NotebookRead"}:
            value = payload.get("file_path") or payload.get("notebook_path") or payload.get("path")
            value = _relative(value, state) if isinstance(value, str) else None
        elif name in {"Grep", "Glob"} or low in {"grep", "glob"}:
            value = payload.get("pattern")
        elif name in {"WebFetch", "WebSearch"} or low in {"webfetch", "websearch", "web_search"}:
            value = payload.get("url") or payload.get("query")
        elif name in {"Task", "Agent"}:
            value = payload.get("description") or payload.get("subagent_type")
        if not isinstance(value, str) or not value.strip():
            value = next((item for item in list(payload.values())[:32]
                          if isinstance(item, str) and 0 < len(item.strip()) <= 200), None)
    elif isinstance(payload, str):
        value = payload
    return one_line(value or name, state["secrets"])


def _json_text(value) -> str:
    if isinstance(value, str):
        return value
    try:
        return json.dumps(value, ensure_ascii=False, default=str)[:INPUT_CHARS + 4096]
    except (TypeError, ValueError):
        return ""


def _result_text(content) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, dict):
        content = [content]
    if not isinstance(content, list):
        return ""
    parts = []
    for item in content[:64]:
        if isinstance(item, dict) and isinstance(item.get("text"), str):
            parts.append(item["text"])
        elif isinstance(item, dict) and item.get("type") == "image":
            parts.append("[image]")
    return "\n".join(parts)


def _files(changes, state) -> list:
    files = []
    for change in (changes if isinstance(changes, list) else [])[:LIST_ITEMS]:
        if isinstance(change, dict) and isinstance(change.get("path"), str):
            kind = change.get("kind", change.get("change"))
            kind = kind.get("type") if isinstance(kind, dict) else kind
            files.append({"path": clip(_relative(change["path"], state), 1000, state["secrets"]),
                          "change": kind if kind in {"add", "update", "delete"} else "update"})
    return files


def _tool_start(state, identifier, name, payload, *, status="running") -> dict:
    secrets = state["secrets"]
    name = one_line(name, secrets, 80) or "tool"
    entry = _entry(state, "tool", identifier, status=status,
                   tool={"name": name, "title": _tool_title(name, payload, state), "input": clip(_json_text(payload), INPUT_CHARS, secrets)})
    if isinstance(payload, dict):
        path = payload.get("file_path") or payload.get("notebook_path")
        if name in {"Edit", "Write", "MultiEdit", "NotebookEdit"} and isinstance(path, str):
            entry["files"] = _files([{"path": path, "kind": "add" if name == "Write" else "update"}], state)
        todos = payload.get("todos")
        if isinstance(todos, list):
            entry["kind"] = "todo"
            entry["items"] = [{"text": one_line(item.get("content", item.get("text", "")), secrets, 500),
                               "done": item.get("status") == "completed" or item.get("completed") is True}
                              for item in todos[:LIST_ITEMS] if isinstance(item, dict)]
            entry["tool"]["title"] = str(sum(item["done"] for item in entry["items"])) + "/" + str(len(entry["items"])) + " todos done"
    _remember(state["tools"], identifier, entry)
    return entry


def _tool_finish(state, identifier, output, *, error=False, detail=None) -> dict:
    prior = state["tools"].get(identifier)
    entry = dict(prior) if prior else _entry(state, "tool", identifier, tool={"name": "tool", "title": "tool"})
    entry.update(ts=round(time.time(), 3), status="error" if error else "ok")
    text = clip(output, OUTPUT_CHARS, state["secrets"], tail=True)
    if text:
        entry["output"] = text
    if isinstance(detail, dict) and entry.get("files") and detail.get("type") in {"create", "update"}:
        entry["files"] = [dict(item, change="add" if detail["type"] == "create" else "update") for item in entry["files"]]
    _remember(state["tools"], identifier, entry)
    return entry


def _claude_entries(event, state) -> list:
    kind, secrets, turn = event.get("type"), state["secrets"], state["turn"]
    from .session_links import valid_session_id
    if kind == "system":
        if event.get("subtype") == "init":
            session = event.get("session_id") if valid_session_id(event.get("session_id")) else None
            parts = ["Claude session " + (session + " " if session else "") + ("resumed" if turn else "started")]
            for label, key in (("model", "model"), ("permissions", "permissionMode"), ("version", "claude_code_version")):
                if isinstance(event.get(key), str) and event[key].strip():
                    parts.append(label + " " + event[key])
            return [_entry(state, "system", "init-" + str(turn), text=one_line(" · ".join(parts), secrets, 1000), status="ok")]
        if event.get("subtype") == "compact_boundary":
            return [_entry(state, "system", _serial(state, "compact"), text="Conversation context compacted")]
        return []
    if kind in ("assistant", "user"):
        message = event.get("message")
        content = message.get("content") if isinstance(message, dict) else None
        if isinstance(content, str):
            content = [{"type": "text", "text": content}]
        if not isinstance(content, list):
            return []
        entries = []
        if kind == "user":
            for block in content[:64]:
                if isinstance(block, dict) and block.get("type") == "tool_result":
                    identifier = entry_id(block.get("tool_use_id"))
                    if identifier:
                        entries.append(_tool_finish(state, identifier, _result_text(block.get("content")),
                                                    error=block.get("is_error") is True, detail=event.get("tool_use_result")))
            return entries
        message_id = entry_id(message.get("id")) or entry_id(event.get("uuid")) or _serial(state, "message")
        # stream-json repeats one message id with one content block per event.
        base = state["blocks"].get(message_id, 0)
        for offset, block in enumerate(content[:64]):
            if not isinstance(block, dict):
                continue
            block_type, identifier = block.get("type"), message_id + ":" + str(base + offset)
            if block_type == "text" and isinstance(block.get("text"), str) and block["text"].strip():
                state["last_text"] = block["text"][-TEXT_CHARS - 2048:]
                entries.append(_entry(state, "message", identifier, text=clip(block["text"], TEXT_CHARS, secrets)))
            elif block_type == "thinking" and isinstance(block.get("thinking"), str) and block["thinking"].strip():
                entries.append(_entry(state, "reasoning", identifier, text=clip(block["thinking"], TEXT_CHARS, secrets)))
            elif block_type in ("tool_use", "server_tool_use"):
                tool = entry_id(block.get("id")) or identifier
                entries.append(_tool_start(state, tool, block.get("name"), block.get("input")))
        _remember(state["blocks"], message_id, base + len(content), 256)
        return entries
    if kind == "result":
        error = bool(event.get("is_error")) or event.get("subtype") not in (None, "success")
        text = event.get("result")
        if isinstance(event.get("structured_output"), (dict, list)):
            text = _json_text(event["structured_output"])
        errors = event.get("errors")
        if error and isinstance(errors, list):
            text = next((item for item in errors[:8] if isinstance(item, str) and item.strip()), text)
        return [_entry(state, "result", "result-" + str(turn), text=clip(text, TEXT_CHARS, secrets),
                       usage=usage_fields(event.get("usage"), event.get("total_cost_usd")), status="error" if error else "ok")]
    if kind == "error":
        error = event.get("error", event)
        message = error.get("message") if isinstance(error, dict) else error
        return [_entry(state, "error", _serial(state, "error"), text=clip(message, TEXT_CHARS, secrets), status="error")]
    return []


def _codex_entries(event, state) -> list:
    kind, secrets, turn = event.get("type"), state["secrets"], state["turn"]
    from .session_links import valid_session_id
    if kind == "thread.started":
        session = event.get("thread_id") if valid_session_id(event.get("thread_id")) else None
        text = "Codex session " + (session + " " if session else "") + ("resumed" if turn else "started")
        return [_entry(state, "system", "init-" + str(turn), text=text, status="ok")]
    if kind in ("item.started", "item.updated", "item.completed"):
        item = event.get("item")
        if not isinstance(item, dict):
            return []
        raw = entry_id(item.get("id")) or _serial(state, "item")
        # Codex restarts item ids (item_0, ...) on every resumed turn.
        identifier = raw if turn == 0 else "t" + str(turn) + ":" + raw
        done, item_type, status = kind == "item.completed", item.get("type"), item.get("status")
        settled = "error" if status in {"failed", "declined", "error"} else "ok" if done or status == "completed" else "running"
        if item_type in ("agent_message", "reasoning"):
            text = item.get("text")
            if not isinstance(text, str) or not text.strip():
                return []
            if item_type == "agent_message" and done:
                state["last_text"] = text[-TEXT_CHARS - 2048:]
            return [_entry(state, "message" if item_type == "agent_message" else "reasoning", identifier,
                           text=clip(text, TEXT_CHARS, secrets))]
        if item_type == "todo_list":
            items = [{"text": one_line(entry.get("text", ""), secrets, 500), "done": entry.get("completed") is True}
                     for entry in (item.get("items") if isinstance(item.get("items"), list) else [])[:LIST_ITEMS] if isinstance(entry, dict)]
            return [_entry(state, "todo", identifier, items=items, status=settled)]
        if item_type == "error":
            # Item errors are non-fatal warnings (e.g. ignored config keys);
            # fatal failures arrive as top-level error / turn.failed events.
            return [_entry(state, "system", identifier, text=clip(item.get("message"), TEXT_CHARS, secrets), status="error")]
        if item_type == "command_execution":
            command = item.get("command")
            exit_code = item.get("exit_code")
            if not isinstance(exit_code, int) or isinstance(exit_code, bool):
                exit_code = None
            if settled == "ok" and exit_code not in (None, 0):
                settled = "error"
            return [_entry(state, "tool", identifier, status=settled, exit_code=exit_code,
                           tool={"name": "shell", "title": one_line(_shell_title(command), secrets),
                                 "input": clip(_json_text(command), INPUT_CHARS, secrets)},
                           output=clip(item.get("aggregated_output"), OUTPUT_CHARS, secrets, tail=True))]
        if item_type == "file_change":
            files = _files(item.get("changes"), state)
            title = (files[0]["path"] + (" +" + str(len(files) - 1) + " more" if len(files) > 1 else "")) if files else "file change"
            return [_entry(state, "tool", identifier, status=settled, files=files,
                           tool={"name": "edit", "title": one_line(title, secrets),
                                 "input": clip(_json_text(files), INPUT_CHARS, secrets)})]
        if item_type == "mcp_tool_call":
            name = one_line(str(item.get("server", "mcp")) + "." + str(item.get("tool", "tool")), secrets, 120)
            arguments = item.get("arguments")
            if isinstance(arguments, str):
                try:
                    arguments = json.loads(arguments[:INPUT_CHARS + 4096])
                except ValueError:
                    pass
            result, error = item.get("result"), item.get("error")
            output = (error.get("message") if isinstance(error, dict) else error) if error else (
                _result_text(result.get("content")) or _json_text(result.get("structured_content") or "")
                if isinstance(result, dict) else _json_text(result or ""))
            entry = _entry(state, "tool", identifier, status="error" if error else settled,
                           tool={"name": name, "title": _tool_title(name, arguments, state),
                                 "input": clip(_json_text(arguments if arguments is not None else ""), INPUT_CHARS, secrets)},
                           output=clip(output, OUTPUT_CHARS, secrets, tail=True))
            return [entry]
        if item_type == "web_search":
            query = item.get("query")
            return [_entry(state, "tool", identifier, status=settled,
                           tool={"name": "web_search", "title": one_line(query or "web search", secrets),
                                 "input": clip(_json_text(query or ""), INPUT_CHARS, secrets)})]
        payload = {key: value for key, value in item.items() if key not in {"id", "type", "status"}}
        name = one_line(item_type or "item", secrets, 80)
        return [_entry(state, "tool", identifier, status=settled,
                       tool={"name": name, "title": _tool_title(name, payload, state), "input": clip(_json_text(payload), INPUT_CHARS, secrets)})]
    if kind == "turn.completed":
        return [_entry(state, "result", "result-" + str(turn), text=clip(state["last_text"], TEXT_CHARS, secrets),
                       usage=usage_fields(event.get("usage")), status="ok")]
    if kind in ("turn.failed", "error"):
        error = event.get("error", event)
        message = error.get("message") if isinstance(error, dict) else error
        identifier = "error-" + str(turn) if kind == "turn.failed" else _serial(state, "error")
        return [_entry(state, "error", identifier, text=clip(message, TEXT_CHARS, secrets), status="error")]
    return []


def transcript_entries(harness: str, event: dict, state: dict) -> list[dict]:
    """Map one parsed Claude stream-json / Codex exec --json event to upsertable entries.

    Pure apart from ``state`` (see transcript_state); every string is redacted
    and bounded per docs/live.md. Malformed provider events yield no entries.
    """
    if harness not in ("codex", "claude") or not isinstance(event, dict):
        return []
    try:
        return (_codex_entries if harness == "codex" else _claude_entries)(event, state)
    except (AttributeError, KeyError, TypeError, ValueError):
        return []


def _steer_prompt(batch: list[dict], stage: str, interrupted: bool) -> str:
    lead = ("The owner interrupted your previous turn with the message below." if interrupted else
            "The owner sent the message below after your previous turn.")
    text = lead + " Continue this same job within its original scope and rules.\n\n" + "\n\n".join(item["text"] for item in batch)
    if stage in {"plan", "review"}:
        text += "\n\nYour final answer must still use the original required JSON format for this " + stage + " stage."
    return text


def run_harness(harness: str, settings: dict, prompt: str, cwd: Path, stage: str,
                timeout_s: float = 1800, on_event: Callable | None = None,
                cancelled: Callable[[], bool] | None = None,
                secrets: tuple[str, ...] = (), steering: Callable[[], list] | None = None) -> dict:
    """Run one harness stage; ``steering`` returns newly arrived owner steers.

    ``interrupt`` steers stop the running turn (process-group terminate, not a
    cancellation) and resume the provider session; ``queue`` steers resume it
    after a successful turn. The last turn supplies the final result.
    """
    # A UI policy update applies to the next job, never to an in-flight command
    # or the receipt describing that command's effective permissions.
    settings = deepcopy(settings)
    secrets = tuple(secrets) + _environment_secrets()
    final_limit = 80001 if stage in {"plan", "brainstorm"} else MAX_SUMMARY_CHARS
    final = ""
    session_id = None
    usage: dict = {}
    total_usage: dict = {}
    finished = False
    failed = False
    event_count = 0
    last_progress = 0.0
    structured = None
    diagnostic = None
    stderr_diagnostic = None
    session_announced = False
    returned_model = None
    account_observations = []
    evidence_tool_used = False
    transcript = transcript_state(secrets, cwd)
    pending: list[dict] = []
    seen: set = set()
    interrupt = False
    last_poll = 0.0
    steering_turns = 0
    started = time.monotonic()
    from .session_links import command_persistent, valid_session_id
    def publish(entry):
        if on_event and entry:
            on_event("transcript", entry)
    def remaining():
        return timeout_s - (time.monotonic() - started)
    def poll_steering(force=False):
        nonlocal last_poll, interrupt
        current = time.monotonic()
        if steering is None or not force and current - last_poll < 0.2:
            return
        last_poll = current
        try:
            arrived = steering() or []
        except Exception:
            arrived = []
        for raw in list(arrived)[:32] if isinstance(arrived, (list, tuple)) else []:
            item = normalize_steer(raw)
            if item is None or item["id"] in seen:
                continue
            seen.add(item["id"])
            reason = (None if stage in STEERABLE_STAGES else "context-only answers cannot be steered"
                      if stage == "evidence_answer" else "the " + stage + " stage cannot be steered")
            if reason is None and steering_turns >= MAX_STEERING_TURNS:
                reason = "this job reached the limit of " + str(MAX_STEERING_TURNS) + " steering turns"
            if reason:
                publish(steer_entry(item, transcript["turn"], secrets, reason))
                continue
            pending.append(item)
            interrupt = interrupt or item["mode"] == "interrupt"
    def stop_turn():
        if cancelled and cancelled():
            return True
        if stage == "evidence_answer":
            return evidence_tool_used
        poll_steering()
        # Interrupt only a live, resumable turn with time left for its successor.
        return interrupt and not finished and valid_session_id(session_id) and remaining() > 30
    def line_received(channel, line):
        nonlocal final, session_id, usage, finished, failed, event_count, last_progress, structured
        nonlocal diagnostic, stderr_diagnostic, session_announced
        nonlocal account_observations, evidence_tool_used, returned_model
        if channel != "stdout":
            # Only recognizable runtime failures qualify as stderr diagnostics;
            # arbitrary stderr may contain tool output or private source content.
            candidate = _diagnostic(line, source="stderr", secrets=secrets)
            if candidate and candidate["category"] != "provider":
                stderr_diagnostic = candidate
            return
        try:
            event = json.loads(line)
        except (ValueError, TypeError):
            return
        if not isinstance(event, dict):
            return
        kind = str(event.get("type", "unknown"))
        if (harness == "claude" and kind == "system" and event.get("subtype") == "init"
                or harness == "codex" and kind in {"thread.started", "turn.started", "turn.completed"}):
            try:
                candidate_model = validate_model(event.get("model"))
                if candidate_model:
                    returned_model = candidate_model
            except ValueError:
                pass
        if stage == "evidence_answer":
            item = event.get("item", {})
            contents = event.get("message", {}).get("content", []) if isinstance(event.get("message"), dict) else []
            block = event.get("content_block", {})
            unexpected = (harness == "codex" and kind in {"item.started", "item.completed"}
                          and isinstance(item, dict) and item.get("type") not in {"agent_message", "reasoning"})
            unexpected = unexpected or (harness == "claude" and (
                kind == "system" and event.get("subtype") == "init" and bool(event.get("tools"))
                or isinstance(block, dict) and block.get("type") == "tool_use"
                or isinstance(contents, list) and any(isinstance(part, dict) and part.get("type") == "tool_use" for part in contents)))
            if unexpected:
                evidence_tool_used = True
                failed = True
                diagnostic = {"category": "runtime", "message": "Context-only harness exposed or attempted a tool; answer rejected", "source": "isolation"}
                return
        event_count += 1
        started_session = None
        if harness == "codex":
            if kind == "thread.started":
                candidate_session = event.get("thread_id")
                if valid_session_id(candidate_session):
                    session_id = candidate_session
                    started_session = session_id
            if kind == "item.completed":
                item = event.get("item", {})
                if isinstance(item, dict) and item.get("type") == "agent_message":
                    final = str(item.get("text", ""))[:final_limit]
            if kind == "turn.completed":
                finished = True
                usage = event.get("usage", {})
            if kind in ("turn.failed", "error"):
                failed = True
                error = event.get("error", event)
                if isinstance(error, dict):
                    candidate = _diagnostic(error.get("message"), source=kind, secrets=secrets)
                    if candidate:
                        diagnostic = candidate
        else:
            if kind == "rate_limit_event" and settings.get("usage_enabled", True) is not False:
                from .usage import merge_account_observations, normalize_claude_rate_limit
                account_observations = merge_account_observations(account_observations, [normalize_claude_rate_limit(event)])
            if valid_session_id(event.get("session_id")):
                session_id = event["session_id"]
                if kind == "system" and event.get("subtype") == "init":
                    started_session = session_id
            if kind == "result":
                finished = True
                failed = bool(event.get("is_error")) or event.get("subtype") not in (None, "success")
                final = str(event.get("result", ""))[:final_limit]
                usage = event.get("usage", {})
                if isinstance(event.get("total_cost_usd"), (int, float)):
                    usage = dict(usage, total_cost_usd=event["total_cost_usd"])
                if isinstance(event.get("structured_output"), dict):
                    structured = event["structured_output"]
                    final = json.dumps(structured, ensure_ascii=False)[:final_limit]
                if failed:
                    errors = event.get("errors", [])
                    message = next((item for item in errors[:8] if isinstance(item, str) and item.strip()), None) if isinstance(errors, list) else None
                    diagnostic = _diagnostic(message or event.get("result"), source="result", secrets=secrets) or diagnostic
            elif kind == "error":
                failed = True
                error = event.get("error", event)
                if isinstance(error, dict):
                    diagnostic = _diagnostic(error.get("message"), source="error", secrets=secrets) or diagnostic
        if (on_event and not session_announced and isinstance(started_session, str)
                and re.fullmatch(r"[A-Za-z0-9_.:-]{1,160}", started_session)):
            on_event("session.started", {"harness": harness, "session_id": started_session})
            session_announced = True
        if on_event:
            for entry in transcript_entries(harness, event, transcript):
                on_event("transcript", entry)
        now = time.monotonic()
        if on_event and (now - last_progress > PROGRESS_INTERVAL_S or kind in ("turn.completed", "turn.failed", "result")):
            # Coarse liveness for the event log; content travels in the transcript.
            safe_kind = re.sub(r"[^a-zA-Z0-9_.-]", "", kind)[:80]
            on_event("progress", {"harness": harness, "event_type": safe_kind, "events_seen": event_count})
            last_progress = now
    turn_prompt, resume, persistent = prompt, None, False
    while True:
        final, finished, failed, structured, usage, interrupt = "", False, False, None, {}, False
        diagnostic = stderr_diagnostic = None
        try:
            environment = _job_environment(settings, stage)
            command = build_command(harness, settings, Path(cwd), stage, **({"resume": resume} if resume else {}))
            if resume is None:
                persistent = command_persistent(harness, command)
            outcome = run_process(command, Path(cwd), stdin=turn_prompt, timeout_s=max(0.1, remaining()),
                                  on_line=line_received, env=environment,
                                  completed=lambda: finished, cancelled=stop_turn)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            detail = _diagnostic(str(error), source="process_start", secrets=secrets)
            if resume is None:
                return {"ok": False, "summary": "Agent process could not start.",
                        "error": "process_start_failed", "session_persistent": False,
                        "data": {"harness": harness, "failure": detail}}
            failed = True
            diagnostic = detail or {"category": "runtime", "message": "Steering turn could not start", "source": "process_start"}
            outcome = {"returncode": None, "error": "resume_failed", "duration_s": 0, "output_bytes": 0}
            break
        total_usage = _sum_usage(total_usage, usage if isinstance(usage, dict) else {})
        owner_cancelled = bool(cancelled and cancelled())
        interrupted = interrupt and outcome["error"] == "cancelled" and not owner_cancelled
        turn_ok = (outcome["returncode"] == 0 or outcome["error"] == "completed_cleanup") and finished and not failed and outcome["error"] in (None, "completed_cleanup")
        poll_steering(force=True)
        if not pending:
            break
        reason = ("the job was cancelled" if owner_cancelled else
                  "the agent turn did not finish successfully" if not interrupted and not turn_ok else
                  "no provider session to resume" if not valid_session_id(session_id) else
                  "not enough job time remains for another turn" if remaining() < 30 else None)
        if reason:
            for item in pending:
                publish(steer_entry(item, transcript["turn"], secrets, reason))
            pending.clear()
            break
        steering_turns += 1
        transcript["turn"] = steering_turns
        batch = list(pending)
        pending.clear()
        turn_prompt, resume = _steer_prompt(batch, stage, interrupted), session_id
        for item in batch:
            publish(steer_entry(item, steering_turns, secrets))
    usage = total_usage
    terminal_cleanup = outcome["error"] == "completed_cleanup"
    ok = (outcome["returncode"] == 0 or terminal_cleanup) and finished and not failed and outcome["error"] in (None, "completed_cleanup") and bool(final.strip())
    summary = ("Structured planning response" if stage in {"plan", "brainstorm"} and ok else redact(final, secrets)[:MAX_SUMMARY_CHARS]) if final else "Agent returned no final result."
    result = {"ok": ok, "summary": summary, "session_id": session_id, "session_persistent": persistent,
              "usage": usage if isinstance(usage, dict) else {},
              "data": {"harness": harness, "duration_s": round(time.monotonic() - started, 3), "events_seen": event_count,
                       "permission_mode": effective_permission_mode(harness, settings.get("permission_mode"), stage)}}
    if steering is not None:
        result["data"]["steering_turns"] = steering_turns
    if stage in {"plan", "brainstorm"} and ok:
        from .brainstorm import decode_response, ResponseFormatError
        try:
            def safe(item):
                if isinstance(item, dict): return {key: safe(value) for key, value in item.items()}
                if isinstance(item, list): return [safe(value) for value in item]
                return redact(item, secrets) if isinstance(item, str) else item
            value = decode_response(safe(decode_response(structured if structured is not None else final)))
            if stage == "brainstorm":
                result["data"]["brainstorm"] = value
                result["summary"] = value.get("summary", "Structured planning response")[:8000] if isinstance(value.get("summary"), str) else "Structured planning response"
            elif (not set(value) - {"summary", "tasks"} and isinstance(value.get("tasks"), list)
                    and 1 <= len(value["tasks"]) <= 12 and isinstance(value.get("summary"), str)
                    and len(value["summary"]) <= 2000):
                result["data"].update(summary=value["summary"], tasks=value["tasks"])
                result["summary"] = value["summary"] or "Structured implementation plan"
            else:
                result["summary"] = "The planner did not return a valid structured task plan."
        except ResponseFormatError:
            # The controller classifies this only after independently checking
            # read-only source evidence. Do not publish raw malformed output.
            result["summary"] = "The main brain did not return a valid structured planning response." if stage == "brainstorm" else "The planner did not return a valid structured task plan."
    if terminal_cleanup:
        result["data"]["completion_cleanup"] = "terminal_result"
    if stage != "evidence_answer":
        result["data"]["requested_permission_mode"] = validate_permission_mode(harness, settings.get("permission_mode"))
    if settings.get("model") is not None:
        result["data"]["requested_model"] = validate_model(settings["model"])
    if settings.get("reasoning_effort") is not None:
        result["data"]["requested_reasoning_effort"] = validate_reasoning_effort(harness, settings["reasoning_effort"])
    if returned_model:
        result["data"]["returned_model"] = returned_model
    if account_observations:
        result["account_observations"] = account_observations
    if not ok:
        result["error"] = (outcome["error"] if not terminal_cleanup else None) or ("agent_failed" if failed else "incomplete_agent_stream" if not finished else f"exit_{outcome['returncode']}")
        detail = diagnostic or stderr_diagnostic
        if detail:
            result["data"]["failure"] = detail
            result["summary"] = "Agent failed (" + detail["category"] + "): " + detail["message"]
    return result
