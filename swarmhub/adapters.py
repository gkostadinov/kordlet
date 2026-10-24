"""Bounded subprocess adapters for locally authenticated agent harnesses.

No shell command strings or model-supplied command options are executed here.
Provider streams are parsed in memory; only normalized events and final results
leave the adapter. Raw tool arguments and tool output are never published.
"""
from __future__ import annotations

import json
from copy import deepcopy
from functools import lru_cache
import os
from pathlib import Path
import queue
import re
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
JOB_ENV_LIMITS = {"KORDLET_EVIDENCE_DIR": 4096, "KORDLET_BASE_COMMIT": 128,
                  "KORDLET_JOB_ID": 96, "KORDLET_RUN_ID": 96}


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


def build_command(harness: str, settings: dict, cwd: Path, stage: str) -> list[str]:
    if harness not in ("codex", "claude"):
        raise ValueError("Unsupported harness")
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
        return command + args + ["-"]
    command = [binary, "-p", "--output-format", "stream-json", "--verbose"]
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


def run_harness(harness: str, settings: dict, prompt: str, cwd: Path, stage: str,
                timeout_s: float = 1800, on_event: Callable | None = None,
                cancelled: Callable[[], bool] | None = None,
                secrets: tuple[str, ...] = ()) -> dict:
    # A UI policy update applies to the next job, never to an in-flight command
    # or the receipt describing that command's effective permissions.
    settings = deepcopy(settings)
    secrets = tuple(secrets) + _environment_secrets()
    final = ""
    session_id = None
    usage: dict = {}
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
    from .session_links import command_persistent, valid_session_id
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
                    final = str(item.get("text", ""))[:80001 if stage in {"plan", "brainstorm"} else MAX_SUMMARY_CHARS]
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
                final = str(event.get("result", ""))[:80001 if stage in {"plan", "brainstorm"} else MAX_SUMMARY_CHARS]
                usage = event.get("usage", {})
                if isinstance(event.get("total_cost_usd"), (int, float)):
                    usage = dict(usage, total_cost_usd=event["total_cost_usd"])
                if isinstance(event.get("structured_output"), dict):
                    structured = event["structured_output"]
                    final = json.dumps(structured, ensure_ascii=False)[:80001 if stage in {"plan", "brainstorm"} else MAX_SUMMARY_CHARS]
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
        now = time.monotonic()
        if on_event and (now - last_progress > 2 or kind in ("turn.completed", "turn.failed", "result")):
            # Event type is enough for progress; never forward raw tool output.
            safe_kind = re.sub(r"[^a-zA-Z0-9_.-]", "", kind)[:80]
            on_event("progress", {"harness": harness, "event_type": safe_kind, "events_seen": event_count})
            last_progress = now
    try:
        environment = _job_environment(settings, stage)
        command = build_command(harness, settings, Path(cwd), stage)
        persistent = command_persistent(harness, command)
        outcome = run_process(command, Path(cwd), stdin=prompt, timeout_s=timeout_s,
                              on_line=line_received, env=environment,
                              completed=lambda: finished,
                              cancelled=(lambda: evidence_tool_used or bool(cancelled and cancelled())) if stage == "evidence_answer" else cancelled)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        detail = _diagnostic(str(error), source="process_start", secrets=secrets)
        return {"ok": False, "summary": "Agent process could not start.",
                "error": "process_start_failed", "session_persistent": False,
                "data": {"harness": harness, "failure": detail}}
    terminal_cleanup = outcome["error"] == "completed_cleanup"
    ok = (outcome["returncode"] == 0 or terminal_cleanup) and finished and not failed and outcome["error"] in (None, "completed_cleanup") and bool(final.strip())
    summary = ("Structured planning response" if stage in {"plan", "brainstorm"} and ok else redact(final, secrets)[:MAX_SUMMARY_CHARS]) if final else "Agent returned no final result."
    result = {"ok": ok, "summary": summary, "session_id": session_id, "session_persistent": persistent,
              "usage": usage if isinstance(usage, dict) else {},
              "data": {"harness": harness, "duration_s": outcome["duration_s"], "events_seen": event_count,
                       "permission_mode": effective_permission_mode(harness, settings.get("permission_mode"), stage)}}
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
