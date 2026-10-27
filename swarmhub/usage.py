"""Read account quota observations through supported harness interfaces only."""
from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import json
import math
import os
import queue
import re
import signal
import subprocess
import threading
import time

from .adapters import resolve_binary
from .procs import NO_WINDOW

MAX_OUTPUT = 256 * 1024
TIMEOUT = 15
ACCOUNT_FRESHNESS_S = 900


def _now():
    return datetime.now(timezone.utc).isoformat()


def _unavailable(provider, reason):
    return {"provider": provider, "observed_at": _now(), "availability": "unavailable", "reason": reason}


def _kill(process):
    try:
        # A collector may exit while a descendant still owns stdout. Its private
        # process group must also be stopped, otherwise closing the reader can hang.
        if os.name == "posix":
            os.killpg(process.pid, signal.SIGKILL)
        elif process.poll() is None:
            process.kill()
    except (OSError, ProcessLookupError):
        pass
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        pass


def _spawn(command, interactive=False):
    return subprocess.Popen(command, creationflags=NO_WINDOW, stdin=subprocess.PIPE if interactive else subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            start_new_session=os.name == "posix")


def _codex_rate_limits(settings):
    binary = resolve_binary("codex", settings)
    process = _spawn([binary, "app-server", "--listen", "stdio://"], interactive=True)
    messages = queue.Queue(maxsize=64)
    failed = threading.Event()

    def read():
        total = 0
        try:
            while True:
                line = process.stdout.readline(MAX_OUTPUT + 1)
                if not line:
                    return
                total += len(line)
                if total > MAX_OUTPUT:
                    failed.set()
                    return
                try:
                    messages.put_nowait(json.loads(line))
                except (ValueError, queue.Full):
                    failed.set()
                    return
        except (OSError, ValueError):
            failed.set()

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    deadline = time.monotonic() + TIMEOUT

    def send(value):
        process.stdin.write((json.dumps(value) + "\n").encode("utf-8"))
        process.stdin.flush()

    def receive(request_id):
        while time.monotonic() < deadline and not failed.is_set():
            try:
                message = messages.get(timeout=min(.2, max(.001, deadline - time.monotonic())))
            except queue.Empty:
                if process.poll() is not None:
                    raise ValueError("Account reader exited")
                continue
            if not isinstance(message, dict):
                raise ValueError("Malformed account response")
            if message.get("id") == request_id:
                if "error" in message or not isinstance(message.get("result"), dict):
                    raise ValueError("Account quota unavailable")
                return message["result"]
            # Never satisfy provider requests for credentials, approvals or tools.
            if "id" in message and "method" in message:
                send({"id": message["id"], "error": {"code": -32601, "message": "Read-only quota client"}})
        raise ValueError("Account quota read timed out")

    try:
        send({"id": 0, "method": "initialize", "params": {"clientInfo": {
            "name": "swarmhub_quota", "title": "Swarm Hub quota observation", "version": "0.1.0"}}})
        receive(0)
        send({"method": "initialized", "params": {}})
        send({"id": 1, "method": "account/rateLimits/read"})
        return receive(1)
    finally:
        if process.stdin:
            process.stdin.close()
        _kill(process)
        reader.join(timeout=.5)
        if process.stdout:
            process.stdout.close()


def _command(command):
    if not isinstance(command, list) or not command or len(command) > 50 or any(
        not isinstance(arg, str) or not arg or len(arg) > 2048 or "\x00" in arg for arg in command
    ):
        raise ValueError("Invalid configured usage command")
    process = _spawn(command)
    result = []
    def read():
        try:
            result.append(process.stdout.read(MAX_OUTPUT + 1))
            if len(result[0]) > MAX_OUTPUT:
                _kill(process)
        except (OSError, ValueError):
            pass
    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        process.wait(timeout=TIMEOUT)
        reader.join(timeout=.5)
        if process.returncode or not result or len(result[0]) > MAX_OUTPUT:
            raise ValueError("Configured quota reader failed")
        value = json.loads(result[0])
        if not isinstance(value, dict):
            raise ValueError("Malformed quota observation")
        return value
    finally:
        _kill(process)
        reader.join(timeout=.5)
        process.stdout.close()


def _number(value, low, high):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value) or not low <= value <= high:
        raise ValueError("Invalid quota metric")
    return value


def _window(name, value, standardized=False):
    if not isinstance(value, dict):
        return None
    keys = ("used_percent", "reset_at", "window_minutes") if standardized else ("usedPercent", "resetsAt", "windowDurationMins")
    try:
        used = _number(value.get(keys[0]), 0, 100)
        reset = value.get(keys[1])
        minutes = value.get(keys[2])
        if reset is not None:
            reset = _number(reset, 0, 10 ** 12)
        if minutes is not None:
            minutes = _number(minutes, 1, 10 ** 8)
        return {"name": name, "used_percent": used, "reset_at": reset, "window_minutes": minutes}
    except ValueError:
        return None


def _pseudonym(provider, value):
    return "acct-" + hashlib.sha256((provider + "\0" + str(value)).encode("utf-8")).hexdigest()[:16]


def normalize_codex(value):
    if not isinstance(value, dict):
        return _unavailable("codex", "invalid_account_response")
    buckets = value.get("rateLimitsByLimitId")
    if not isinstance(buckets, dict) or not buckets:
        buckets = {"codex": value.get("rateLimits")}
    limits = []
    for name, bucket in list(buckets.items())[:16]:
        if not isinstance(bucket, dict):
            continue
        # Bucket IDs have a narrow operational vocabulary, never account names.
        label = name if isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_.-]{1,80}", name) else "bucket"
        for slot in ("primary", "secondary"):
            parsed = _window(label + ":" + slot, bucket.get(slot))
            if parsed:
                limits.append(parsed)
    if not limits:
        return _unavailable("codex", "rate_limits_not_returned")
    observation = {"provider": "codex", "observed_at": _now(), "availability": "available", "limits": limits, "source": "supported_reader"}
    if isinstance(value.get("accountId"), str) and value["accountId"]:
        observation["account_ref"] = _pseudonym("codex", value["accountId"])
    return observation


def normalize_claude_rate_limit(event):
    """Normalize the official SDKRateLimitEvent, with no account/auth reads.

    SDK RateLimitInfo specifies utilization as a 0..1 fraction and resetsAt as
    Unix seconds. Status alone does not reveal a percentage. Unknown fields,
    including the raw provider payload, never leave this function.
    """
    unavailable = _unavailable("claude", "rate_limit_utilization_not_returned")
    unavailable["source"] = "harness_stream"
    if not isinstance(event, dict) or event.get("type") != "rate_limit_event":
        unavailable["reason"] = "invalid_rate_limit_event"
        return unavailable
    info = event.get("rate_limit_info")
    if not isinstance(info, dict) or info.get("status") not in {"allowed", "allowed_warning", "rejected"}:
        unavailable["reason"] = "invalid_rate_limit_event"
        return unavailable
    name = info.get("rateLimitType")
    if name not in {"five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet", "seven_day_overage_included", "overage"}:
        unavailable["reason"] = "rate_limit_window_not_returned"
        return unavailable
    try:
        utilization = _number(info.get("utilization"), 0, 1)
        reset = info.get("resetsAt")
        if reset is not None:
            reset = _number(reset, 0, 10 ** 12)
    except ValueError:
        return unavailable
    minutes = 300 if name == "five_hour" else 10080 if name.startswith("seven_day") else None
    return {"provider": "claude", "observed_at": _now(), "availability": "available", "source": "harness_stream",
            "limits": [{"name": name, "used_percent": round(utilization * 100, 6),
                        "reset_at": reset, "window_minutes": minutes}]}


def merge_account_observations(previous, incoming, *, now_s=None, freshness_s=ACCOUNT_FRESHNESS_S):
    """Keep a genuine fresh reading when an idle collector cannot read it.

    A read failure never refreshes the age of an earlier success. Cached limits
    expire after fifteen minutes, or at their reported reset, whichever is first.
    The returned timestamps make that freshness explicit to the controller.
    """
    current = time.time() if now_s is None else now_s
    def parsed(item):
        if not isinstance(item, dict) or item.get("provider") not in {"codex", "claude"}:
            return None
        if item.get("availability") not in {"available", "unavailable"}:
            return None
        result = dict(item)
        try:
            observed = datetime.fromisoformat(item["observed_at"].replace("Z", "+00:00")).timestamp()
        except (ValueError, TypeError, KeyError, AttributeError, OverflowError):
            return None
        if observed > current + 60:
            return None
        expiry = observed + freshness_s
        if item["availability"] == "available":
            limits = item.get("limits")
            if not isinstance(limits, list) or not limits:
                return None
            for limit in limits:
                if not isinstance(limit, dict):
                    return None
                reset = limit.get("reset_at")
                if isinstance(reset, (float, int)) and not isinstance(reset, bool) and math.isfinite(reset):
                    expiry = min(expiry, reset)
            if current >= expiry:
                result = _unavailable(item["provider"], "cached_account_observation_expired")
                result["observed_at"] = datetime.fromtimestamp(current, timezone.utc).isoformat()
                result["last_observed_at"] = item["observed_at"]
                result["source"] = item.get("source", "supported_reader")
                return result
            result["fresh_until"] = datetime.fromtimestamp(expiry, timezone.utc).isoformat()
        return result
    merged = {}
    for item in list(previous or [])[:8]:
        value = parsed(item)
        if value:
            merged[value["provider"]] = value
    for item in list(incoming or [])[:8]:
        value = parsed(item)
        if not value:
            continue
        old = merged.get(value["provider"])
        if (value["availability"] == "unavailable" and old and old["availability"] == "available"
                and value.get("reason") not in {"collection_disabled", "login_required", "executor_disabled"}):
            continue
        if old and old["availability"] == value["availability"] == "available":
            if datetime.fromisoformat(value["observed_at"].replace("Z", "+00:00")) < datetime.fromisoformat(old["observed_at"].replace("Z", "+00:00")):
                continue
        merged[value["provider"]] = value
    return [merged[name] for name in ("codex", "claude") if name in merged]


def _normalize_command(provider, value):
    if value.get("availability") != "available" or not isinstance(value.get("limits"), list):
        return _unavailable(provider, "configured_collector_unavailable")
    limits = []
    for item in value["limits"][:32]:
        if not isinstance(item, dict):
            continue
        name = item.get("name", "window")
        name = name if isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_.:-]{1,80}", name) else "window"
        parsed = _window(name, item, standardized=True)
        if parsed:
            limits.append(parsed)
    if not limits:
        return _unavailable(provider, "configured_collector_returned_no_limits")
    observation = {"provider": provider, "observed_at": _now(), "availability": "available", "limits": limits, "source": "configured_reader"}
    if isinstance(value.get("account_ref"), str) and value["account_ref"]:
        observation["account_ref"] = _pseudonym(provider, value["account_ref"])
    return observation


def collect(harnesses: dict) -> list[dict]:
    """Collect configured accounts, without reading session logs/auth files or running turns."""
    harnesses = harnesses.get("harnesses", harnesses)
    observations = []
    for provider in ("codex", "claude"):
        if provider not in harnesses:
            continue
        settings = harnesses[provider]
        if not isinstance(settings, dict):
            observations.append(_unavailable(provider, "invalid_harness_settings"))
            continue
        if settings.get("usage_enabled", True) is False:
            observations.append(_unavailable(provider, "collection_disabled"))
            continue
        if settings.get("enabled", True) is False:
            reason = "login_required" if settings.get("unavailable_reason") == "login_required" else "executor_disabled"
            observations.append(_unavailable(provider, reason))
            continue
        try:
            if settings.get("usage_command"):
                observation = _normalize_command(provider, _command(settings["usage_command"]))
            elif provider == "codex":
                observation = normalize_codex(_codex_rate_limits(settings))
            else:
                observation = _unavailable(provider, "no_supported_account_reader_configured")
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
            observation = _unavailable(provider, "account_reader_unavailable")
        observations.append(observation)
    return observations
